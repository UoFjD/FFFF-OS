// Diagnostic Ethernet TX Broadcast Frame Generator + RX CRC32 Frame Monitor
// Runs in the 125 MHz tx_std_clkout domain alongside eth_1000basex_sgmii_pcs.
//
// TX Frame (82 bytes on wire including 4B IEEE 802.3 FCS, well within MTU 1500):
//   - Preamble (7x 0x55) + SFD (0xD5)  [first 0x55 replaced by /S/ in PCS]
//   - Dst MAC   : FF:FF:FF:FF:FF:FF (broadcast -> immediately captured by tcpdump)
//   - Src MAC   : 02:46:46:46:46:01 (locally administered "FFFF" + 01)
//   - EtherType : 0x0800 (IPv4)
//   - IPv4 Hdr  : 20B, Src 100.64.250.2 -> Dst 255.255.255.255, Proto 17 (UDP),
//                 Total Len 64, ID 0x1234, DF=1, TTL=64, verified Checksum 0xCA36
//   - UDP Hdr   : 8B, Src Port 46460 (0xB57C), Dst Port 46460 (0xB57C),
//                 Len 44 (0x002C), Checksum 0x0000 (optional in IPv4)
//   - Payload   : 36B: "MINIETH1G_SPV5__" (16B) + tx_seq(4B) + rx_good(4B)
//                 + live_status(4B) + uptime_ticks(4B) + 0xCAFEBABE(4B)
//   - FCS       : 4B hardware-computed IEEE 802.3 CRC32 (MSB-reflected LSB-first)
module eth_diag_gen_mon #(
    parameter int TX_INTERVAL_CYCLES = 12_500_000  // ~100 ms @ 125 MHz
) (
    input  logic        clk,
    input  logic        rst_n,

    // Control (synchronous to clk)
    input  logic        tx_gen_en,
    input  logic        tx_oneshot,
    input  logic        cnt_clear,
    input  logic        pcs_link_up,
    input  logic [31:0] live_status_word,

    // GMII-like TX to PCS
    output logic        gmii_tx_en,
    output logic [7:0]  gmii_tx_d,
    input  logic        gmii_tx_ready,
    input  logic        gmii_tx_ce,
    input  logic        sgmii_100m,

    // GMII-like RX from PCS
    input  logic        gmii_rx_dv,
    input  logic        gmii_rx_er,
    input  logic [7:0]  gmii_rx_d,
    input  logic        gmii_rx_ce,

    // Activity pulses (1-cycle pulses for LED stretchers)
    output logic        tx_frame_pulse,
    output logic        rx_good_pulse,

    // Statistics & last-RX metadata
    output logic [31:0] tx_frames,
    output logic [31:0] tx_bytes,
    output logic [31:0] rx_good_frames,
    output logic [31:0] rx_bad_crc_frames,
    output logic [31:0] rx_err_frames,
    output logic [31:0] rx_bytes,
    output logic [15:0] rx_last_len,
    output logic [15:0] rx_last_ethertype,
    output logic [47:0] rx_last_src_mac
);

    localparam int HDR_PAYLOAD_LEN = 78; // 14 Eth + 20 IPv4 + 8 UDP + 36 Payload
    localparam int WIRE_FRAME_LEN  = 82; // 78 + 4 FCS
    localparam int INTV_W          = (TX_INTERVAL_CYCLES > 1) ? $clog2(TX_INTERVAL_CYCLES + 2) : 2;
    // IEEE 802.3 CRC32 residue before final inversion when stepping over DA..FCS
    localparam logic [31:0] CRC32_RESIDUE = 32'hDEBB_20E3;

    // Free-running 32-bit cycle counter (upper bits give uptime ticks)
    logic [31:0] uptime_cnt;
    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) uptime_cnt <= 32'h0;
        else        uptime_cnt <= uptime_cnt + 1'b1;
    end

    // =========================================================================
    // 1. TX Broadcast Frame Generator
    // =========================================================================
    typedef enum logic [2:0] {
        TXG_IDLE     = 3'd0,
        TXG_WAIT_RDY = 3'd1,
        TXG_PREAMBLE = 3'd2,
        TXG_DATA     = 3'd3,
        TXG_FCS      = 3'd4,
        TXG_IPG      = 3'd5
    } txg_t;

    txg_t              txg_st;
    logic [INTV_W-1:0] intv_cnt;
    logic [6:0]        tx_idx;
    logic [3:0]        ipg_cnt;
    logic [31:0]       tx_crc;
    logic [31:0]       tx_crc_next;
    logic [7:0]        tx_payload_byte;
    logic [31:0]       snap_seq;
    logic [31:0]       snap_rx_good;
    logic [31:0]       snap_status;
    logic [31:0]       snap_uptime;
    logic              oneshot_pend;

    // Byte ROM + dynamic snapshot fields for bytes 0..77 (DA..Payload)
    always_comb begin
        case (tx_idx)
            // Ethernet Header (14B)
            7'd0, 7'd1, 7'd2, 7'd3, 7'd4, 7'd5: tx_payload_byte = 8'hFF; // Dst MAC
            7'd6:  tx_payload_byte = 8'h02; // Src MAC 02:46:46:46:46:01
            7'd7:  tx_payload_byte = 8'h46;
            7'd8:  tx_payload_byte = 8'h46;
            7'd9:  tx_payload_byte = 8'h46;
            7'd10: tx_payload_byte = 8'h46;
            7'd11: tx_payload_byte = 8'h01;
            7'd12: tx_payload_byte = 8'h08; // EtherType 0x0800 (IPv4)
            7'd13: tx_payload_byte = 8'h00;

            // IPv4 Header (20B): 100.64.250.2 -> 255.255.255.255, UDP, len=64, csum=0xCA36
            7'd14: tx_payload_byte = 8'h45;
            7'd15: tx_payload_byte = 8'h00;
            7'd16: tx_payload_byte = 8'h00;
            7'd17: tx_payload_byte = 8'h40;
            7'd18: tx_payload_byte = 8'h12;
            7'd19: tx_payload_byte = 8'h34;
            7'd20: tx_payload_byte = 8'h40;
            7'd21: tx_payload_byte = 8'h00;
            7'd22: tx_payload_byte = 8'h40;
            7'd23: tx_payload_byte = 8'h11; // Proto 17 = UDP
            7'd24: tx_payload_byte = 8'hCA; // Verified RFC 791 header checksum
            7'd25: tx_payload_byte = 8'h36;
            7'd26: tx_payload_byte = 8'd100; // Src IP 100.64.250.2
            7'd27: tx_payload_byte = 8'd64;
            7'd28: tx_payload_byte = 8'd250;
            7'd29: tx_payload_byte = 8'd2;
            7'd30, 7'd31, 7'd32, 7'd33: tx_payload_byte = 8'hFF; // Dst IP 255.255.255.255

            // UDP Header (8B): port 46460 -> 46460, len=44, csum=0
            7'd34: tx_payload_byte = 8'hB5;
            7'd35: tx_payload_byte = 8'h7C;
            7'd36: tx_payload_byte = 8'hB5;
            7'd37: tx_payload_byte = 8'h7C;
            7'd38: tx_payload_byte = 8'h00;
            7'd39: tx_payload_byte = 8'h2C;
            7'd40: tx_payload_byte = 8'h00;
            7'd41: tx_payload_byte = 8'h00;

            // Payload (36B): "MINIETH1G_SPV5__"
            7'd42: tx_payload_byte = 8'h4D; // 'M'
            7'd43: tx_payload_byte = 8'h49; // 'I'
            7'd44: tx_payload_byte = 8'h4E; // 'N'
            7'd45: tx_payload_byte = 8'h49; // 'I'
            7'd46: tx_payload_byte = 8'h45; // 'E'
            7'd47: tx_payload_byte = 8'h54; // 'T'
            7'd48: tx_payload_byte = 8'h48; // 'H'
            7'd49: tx_payload_byte = 8'h31; // '1'
            7'd50: tx_payload_byte = 8'h47; // 'G'
            7'd51: tx_payload_byte = 8'h5F; // '_'
            7'd52: tx_payload_byte = 8'h53; // 'S'
            7'd53: tx_payload_byte = 8'h50; // 'P'
            7'd54: tx_payload_byte = 8'h56; // 'V'
            7'd55: tx_payload_byte = 8'h35; // '5'
            7'd56: tx_payload_byte = 8'h5F; // '_'
            7'd57: tx_payload_byte = 8'h5F; // '_'

            // Dynamic telemetry fields (big-endian for clean tcpdump/hex reading)
            7'd58: tx_payload_byte = snap_seq[31:24];
            7'd59: tx_payload_byte = snap_seq[23:16];
            7'd60: tx_payload_byte = snap_seq[15:8];
            7'd61: tx_payload_byte = snap_seq[7:0];

            7'd62: tx_payload_byte = snap_rx_good[31:24];
            7'd63: tx_payload_byte = snap_rx_good[23:16];
            7'd64: tx_payload_byte = snap_rx_good[15:8];
            7'd65: tx_payload_byte = snap_rx_good[7:0];

            7'd66: tx_payload_byte = snap_status[31:24];
            7'd67: tx_payload_byte = snap_status[23:16];
            7'd68: tx_payload_byte = snap_status[15:8];
            7'd69: tx_payload_byte = snap_status[7:0];

            7'd70: tx_payload_byte = snap_uptime[31:24];
            7'd71: tx_payload_byte = snap_uptime[23:16];
            7'd72: tx_payload_byte = snap_uptime[15:8];
            7'd73: tx_payload_byte = snap_uptime[7:0];

            // Tail marker 0xCAFEBABE
            7'd74: tx_payload_byte = 8'hCA;
            7'd75: tx_payload_byte = 8'hFE;
            7'd76: tx_payload_byte = 8'hBA;
            7'd77: tx_payload_byte = 8'hBE;

            default: tx_payload_byte = 8'h00;
        endcase
    end

    eth_crc32_step u_tx_crc (
        .crc_in  (tx_crc),
        .data_in (tx_payload_byte),
        .crc_out (tx_crc_next)
    );

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            txg_st         <= TXG_IDLE;
            intv_cnt       <= TX_INTERVAL_CYCLES[INTV_W-1:0] - 1'b1;
            tx_idx         <= 7'd0;
            ipg_cnt        <= 4'd0;
            tx_crc         <= 32'hFFFF_FFFF;
            snap_seq       <= 32'h0;
            snap_rx_good   <= 32'h0;
            snap_status    <= 32'h0;
            snap_uptime    <= 32'h0;
            oneshot_pend   <= 1'b0;
            gmii_tx_en     <= 1'b0;
            gmii_tx_d      <= 8'h00;
            tx_frame_pulse <= 1'b0;
            tx_frames      <= 32'h0;
            tx_bytes       <= 32'h0;
        end else begin
            tx_frame_pulse <= 1'b0;

            if (tx_oneshot) begin
                oneshot_pend <= 1'b1;
            end

            if (cnt_clear) begin
                tx_frames <= 32'h0;
                tx_bytes  <= 32'h0;
            end

            // Periodic interval timer (only ticks while link is up & generator enabled)
            if (!pcs_link_up || !tx_gen_en) begin
                intv_cnt <= TX_INTERVAL_CYCLES[INTV_W-1:0] - 1'b1;
            end else if (txg_st == TXG_IDLE) begin
                if (intv_cnt != '0)
                    intv_cnt <= intv_cnt - 1'b1;
            end

            case (txg_st)
                TXG_IDLE: begin
                    gmii_tx_en <= 1'b0;
                    gmii_tx_d  <= 8'h00;
                    if (pcs_link_up && (oneshot_pend || (tx_gen_en && (intv_cnt == '0)))) begin
                        oneshot_pend <= 1'b0;
                        intv_cnt     <= TX_INTERVAL_CYCLES[INTV_W-1:0] - 1'b1;
                        snap_seq     <= tx_frames + 32'd1;
                        snap_rx_good <= rx_good_frames;
                        snap_status  <= live_status_word;
                        snap_uptime  <= uptime_cnt;
                        tx_crc       <= 32'hFFFF_FFFF;
                        tx_idx       <= 7'd0;
                        txg_st       <= TXG_WAIT_RDY;
                    end
                end

                TXG_WAIT_RDY: begin
                    if (!pcs_link_up) begin
                        gmii_tx_en <= 1'b0;
                        txg_st     <= TXG_IDLE;
                    end else begin
                        // Assert gmii_tx_en = 1 with first preamble byte 0x55;
                        // advance on the exact cycle PCS consumes /S/ (gmii_tx_en && gmii_tx_ready).
                        gmii_tx_en <= 1'b1;
                        gmii_tx_d  <= 8'h55;
                        if (gmii_tx_en && gmii_tx_ready) begin
                            tx_idx <= sgmii_100m ? 7'd0 : 7'd1;
                            txg_st <= TXG_PREAMBLE;
                        end
                    end
                end

                TXG_PREAMBLE: begin
                    if (!pcs_link_up) begin
                        gmii_tx_en <= 1'b0;
                        txg_st     <= TXG_IDLE;
                    end else if (gmii_tx_ce) begin
                        gmii_tx_en <= 1'b1;
                        if (tx_idx == 7'd6) begin
                            gmii_tx_d <= 8'hD5; // SFD
                            tx_idx    <= 7'd0;
                            txg_st    <= TXG_DATA;
                        end else begin
                            gmii_tx_d <= 8'h55;
                            tx_idx    <= tx_idx + 1'b1;
                        end
                    end
                end

                TXG_DATA: begin
                    if (!pcs_link_up) begin
                        gmii_tx_en <= 1'b0;
                        txg_st     <= TXG_IDLE;
                    end else if (gmii_tx_ce) begin
                        gmii_tx_en <= 1'b1;
                        gmii_tx_d  <= tx_payload_byte;
                        tx_crc     <= tx_crc_next;
                        if (tx_idx == 7'(HDR_PAYLOAD_LEN - 1)) begin
                            tx_idx <= 7'd0;
                            txg_st <= TXG_FCS;
                        end else begin
                            tx_idx <= tx_idx + 1'b1;
                        end
                    end
                end

                TXG_FCS: begin
                    if (!pcs_link_up) begin
                        gmii_tx_en <= 1'b0;
                        txg_st     <= TXG_IDLE;
                    end else if (gmii_tx_ce) begin
                        gmii_tx_en <= 1'b1;
                        case (tx_idx[1:0])
                            2'd0: gmii_tx_d <= ~tx_crc[7:0];
                            2'd1: gmii_tx_d <= ~tx_crc[15:8];
                            2'd2: gmii_tx_d <= ~tx_crc[23:16];
                            2'd3: gmii_tx_d <= ~tx_crc[31:24];
                        endcase
                        if (tx_idx[1:0] == 2'd3) begin
                            ipg_cnt        <= 4'd15; // >= 12B IPG + /T/R/[R]
                            tx_frame_pulse <= 1'b1;
                            if (!cnt_clear) begin
                                tx_frames <= tx_frames + 32'd1;
                                tx_bytes  <= tx_bytes + WIRE_FRAME_LEN[31:0];
                            end
                            txg_st <= TXG_IPG;
                        end else begin
                            tx_idx <= tx_idx + 1'b1;
                        end
                    end
                end

                TXG_IPG: begin
                    if (gmii_tx_en) begin
                        if (!pcs_link_up || gmii_tx_ce) begin
                            gmii_tx_en <= 1'b0;
                            gmii_tx_d  <= 8'h00;
                        end
                    end else if (gmii_tx_ce) begin
                        if (ipg_cnt == 4'd0)
                            txg_st <= TXG_IDLE;
                        else
                            ipg_cnt <= ipg_cnt - 1'b1;
                    end
                end

                default: txg_st <= TXG_IDLE;
            endcase
        end
    end

    // =========================================================================
    // 2. RX Frame Monitor & IEEE 802.3 CRC32 Checker
    // =========================================================================
    typedef enum logic [1:0] {
        RXM_IDLE     = 2'd0,
        RXM_PREAMBLE = 2'd1,
        RXM_FRAME    = 2'd2
    } rxm_t;

    rxm_t        rxm_st;
    logic [31:0] rx_crc;
    logic [31:0] rx_crc_next;
    logic [15:0] rx_len_cnt;
    logic        rx_had_err;
    logic [47:0] rx_src_mac_tmp;
    logic [15:0] rx_etype_tmp;

    eth_crc32_step u_rx_crc (
        .crc_in  (rx_crc),
        .data_in (gmii_rx_d),
        .crc_out (rx_crc_next)
    );

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rxm_st            <= RXM_IDLE;
            rx_crc            <= 32'hFFFF_FFFF;
            rx_len_cnt        <= 16'd0;
            rx_had_err        <= 1'b0;
            rx_src_mac_tmp    <= 48'h0;
            rx_etype_tmp      <= 16'h0;
            rx_good_pulse     <= 1'b0;
            rx_good_frames    <= 32'h0;
            rx_bad_crc_frames <= 32'h0;
            rx_err_frames     <= 32'h0;
            rx_bytes          <= 32'h0;
            rx_last_len       <= 16'h0;
            rx_last_ethertype <= 16'h0;
            rx_last_src_mac   <= 48'h0;
        end else begin
            rx_good_pulse <= 1'b0;

            if (cnt_clear) begin
                rx_good_frames    <= 32'h0;
                rx_bad_crc_frames <= 32'h0;
                rx_err_frames     <= 32'h0;
                rx_bytes          <= 32'h0;
                rx_last_len       <= 16'h0;
                rx_last_ethertype <= 16'h0;
                rx_last_src_mac   <= 48'h0;
            end

            case (rxm_st)
                RXM_IDLE: begin
                    if (gmii_rx_dv && gmii_rx_ce) begin
                        rx_crc         <= 32'hFFFF_FFFF;
                        rx_len_cnt     <= 16'd0;
                        rx_had_err     <= gmii_rx_er;
                        rx_src_mac_tmp <= 48'h0;
                        rx_etype_tmp   <= 16'h0;
                        if (!gmii_rx_er && (gmii_rx_d == 8'hD5))
                            rxm_st <= RXM_FRAME;
                        else
                            rxm_st <= RXM_PREAMBLE;
                    end
                end

                RXM_PREAMBLE: begin
                    if (!gmii_rx_dv) begin
                        if (rx_had_err && !cnt_clear)
                            rx_err_frames <= rx_err_frames + 32'd1;
                        rxm_st <= RXM_IDLE;
                    end else if (gmii_rx_ce) begin
                        if (gmii_rx_er)
                            rx_had_err <= 1'b1;
                        if (!gmii_rx_er && (gmii_rx_d == 8'hD5)) begin
                            rx_crc     <= 32'hFFFF_FFFF;
                            rx_len_cnt <= 16'd0;
                            rxm_st     <= RXM_FRAME;
                        end
                    end
                end

                RXM_FRAME: begin
                    if (gmii_rx_dv) begin
                        if (gmii_rx_ce) begin
                            if (gmii_rx_er)
                                rx_had_err <= 1'b1;
                            rx_crc <= rx_crc_next;
                            if (rx_len_cnt != 16'hFFFF)
                                rx_len_cnt <= rx_len_cnt + 16'd1;

                            // Capture Src MAC (bytes 6..11) and EtherType (bytes 12..13)
                            case (rx_len_cnt)
                                16'd6:  rx_src_mac_tmp[47:40] <= gmii_rx_d;
                                16'd7:  rx_src_mac_tmp[39:32] <= gmii_rx_d;
                                16'd8:  rx_src_mac_tmp[31:24] <= gmii_rx_d;
                                16'd9:  rx_src_mac_tmp[23:16] <= gmii_rx_d;
                                16'd10: rx_src_mac_tmp[15:8]  <= gmii_rx_d;
                                16'd11: rx_src_mac_tmp[7:0]   <= gmii_rx_d;
                                16'd12: rx_etype_tmp[15:8]    <= gmii_rx_d;
                                16'd13: rx_etype_tmp[7:0]     <= gmii_rx_d;
                                default: ;
                            endcase
                        end
                    end else begin
                        // End of frame: classify result
                        if (!cnt_clear) begin
                            if (rx_had_err || gmii_rx_er || (rx_len_cnt < 16'd64) || (rx_len_cnt > 16'd1522)) begin
                                rx_err_frames <= rx_err_frames + 32'd1;
                            end else if (rx_crc == CRC32_RESIDUE) begin
                                rx_good_frames    <= rx_good_frames + 32'd1;
                                rx_bytes          <= rx_bytes + {16'h0, rx_len_cnt};
                                rx_last_len       <= rx_len_cnt;
                                rx_last_ethertype <= rx_etype_tmp;
                                rx_last_src_mac   <= rx_src_mac_tmp;
                                rx_good_pulse     <= 1'b1;
                            end else begin
                                rx_bad_crc_frames <= rx_bad_crc_frames + 32'd1;
                            end
                        end
                        rxm_st <= RXM_IDLE;
                    end
                end

                default: rxm_st <= RXM_IDLE;
            endcase
        end
    end

endmodule
