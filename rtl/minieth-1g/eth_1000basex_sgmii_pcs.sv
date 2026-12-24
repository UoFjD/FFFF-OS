// IEEE 802.3 Clause 36 / Clause 37 + Cisco SGMII (ENG-46158) 1000BASE-X/SGMII PCS
// Sits above Artix-7 GTPE2_CHANNEL (hard 8B/10B, /K28.5/ alignment, /I2/ clock correction)
// + gtp_sgmii_bridge.sv in the single 125 MHz clock domain.
//
// Runtime-selectable modes (pcs_mode):
//   2'b00: SGMII 1000M MAC-side Auto-Negotiation (default for Cisco GLC-T / Marvell 88E1111)
//   2'b01: 1000BASE-X IEEE 802.3 Clause 37 Auto-Negotiation
//   2'b10: Force Link Up (AN bypass; immediately active on rx_syncstatus; ideal for
//          PMA serial loopback self-test or GLC-T HWCFG_MODE=1100 no-AN 1000BASE-X)
module eth_1000basex_sgmii_pcs #(
    parameter int AN_TIMER_SGMII = 200_000,   // 1.6 ms @ 125 MHz (Cisco SGMII spec)
    parameter int AN_TIMER_1000X = 1_250_000  // 10.0 ms @ 125 MHz (IEEE 802.3 Cl.37)
) (
    input  logic        clk,                  // 125 MHz tx_std_clkout
    input  logic        rst_n,                // Synchronized active-low reset

    // Control (synchronous to clk)
    input  logic [1:0]  pcs_mode,
    input  logic        an_restart,
    input  logic        cnt_clear,

    // GMII-like TX interface (from diagnostic generator / MAC)
    input  logic        gmii_tx_en,
    input  logic [7:0]  gmii_tx_d,
    output logic        gmii_tx_ready,        // 1 when PCS accepts a new frame start (/S/ even align)
    output logic        gmii_tx_ce,           // Byte-step enable: 1 always at 1000M, 1-of-10 at 100M

    // GMII-like RX interface (to diagnostic monitor / MAC)
    output logic        gmii_rx_dv,
    output logic        gmii_rx_er,
    output logic [7:0]  gmii_rx_d,
    output logic        gmii_rx_ce,           // Byte-step enable: 1 always at 1000M, center-of-10 at 100M

    // Transceiver 8B/10B interface (Artix-7 GTPE2_CHANNEL + gtp_sgmii_bridge)
    output logic [7:0]  phy_tx_data,
    output logic        phy_tx_datak,
    input  logic [7:0]  phy_rx_data,
    input  logic        phy_rx_datak,
    input  logic        phy_rx_syncstatus,
    input  logic        phy_rx_errdetect,
    input  logic        phy_rx_disperr,

    // Status & error counters
    output logic        pcs_link_up,
    output logic        sgmii_100m,           // 1 when SGMII negotiated 100 Mbps (partner[11:10]==2'b01)
    output logic        an_complete,
    output logic [2:0]  an_state,
    output logic [15:0] rx_partner_ability,
    output logic [15:0] rx_code_err_cnt,
    output logic [15:0] rx_disp_err_cnt
);

    // IEEE 802.3 Clause 36 K-codes & ordered-set data bytes
    localparam logic [7:0] K28_5 = 8'hBC; // Comma /K28.5/
    localparam logic [7:0] K27_7 = 8'hFB; // /S/ Start of Packet
    localparam logic [7:0] K29_7 = 8'hFD; // /T/ End of Packet
    localparam logic [7:0] K23_7 = 8'hF7; // /R/ Carrier Extend

    localparam logic [7:0] D5_6  = 8'hC5; // /I1/ second byte (RD neutral -> /K28.5/+/D5.6/ flips RD)
    localparam logic [7:0] D16_2 = 8'h50; // /I2/ second byte (RD flip -> /K28.5/+/D16.2/ keeps RD-)
    localparam logic [7:0] D21_5 = 8'hB5; // /C1/ second byte
    localparam logic [7:0] D2_2  = 8'h42; // /C2/ second byte

    // IEEE 802.3 8B/10B running-disparity flip masks (verified against Table 36-1a/b)
    localparam logic [31:0] FLIP_5B_MASK = 32'hE981_8117;
    localparam logic [7:0]  FLIP_3B_MASK = 8'h91;

    function automatic logic cg_flips_rd(input logic [7:0] d, input logic k);
        if (k) begin
            // Among Clause 36 K-codes, /K28.5/ flips RD; /S/, /T/, /R/, /V/ are RD-neutral
            cg_flips_rd = (d == K28_5);
        end else begin
            cg_flips_rd = FLIP_5B_MASK[d[4:0]] ^ FLIP_3B_MASK[d[7:5]];
        end
    endfunction

    // =========================================================================
    // 1. RX Ordered-Set & Frame Decoder (Clause 36)
    // =========================================================================
    typedef enum logic [2:0] {
        RX_IDLE   = 3'd0,
        RX_K28_5  = 3'd1,
        RX_CFG_LO = 3'd2,
        RX_CFG_HI = 3'd3,
        RX_FRAME  = 3'd4
    } rx_os_t;

    rx_os_t      rx_os;
    logic        rx_cfg_valid;
    logic [15:0] rx_cfg_word;
    logic [7:0]  rx_cfg_lo_r;
    logic        rx_idle_pulse;
    logic        rx_sfd_seen;
    logic [3:0]  rx_rep_cnt;
    logic        rx_frame_er_lat;

    wire rx_sym_err = phy_rx_errdetect || phy_rx_disperr;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rx_os           <= RX_IDLE;
            rx_cfg_valid    <= 1'b0;
            rx_cfg_word     <= 16'h0000;
            rx_cfg_lo_r     <= 8'h00;
            rx_idle_pulse   <= 1'b0;
            rx_sfd_seen     <= 1'b0;
            rx_rep_cnt      <= 4'd0;
            rx_frame_er_lat <= 1'b0;
            gmii_rx_dv      <= 1'b0;
            gmii_rx_er      <= 1'b0;
            gmii_rx_d       <= 8'h00;
            gmii_rx_ce      <= 1'b1;
            rx_code_err_cnt <= 16'h0000;
            rx_disp_err_cnt <= 16'h0000;
        end else begin
            rx_cfg_valid  <= 1'b0;
            rx_idle_pulse <= 1'b0;

            if (cnt_clear) begin
                rx_code_err_cnt <= 16'h0000;
                rx_disp_err_cnt <= 16'h0000;
            end else if (phy_rx_syncstatus) begin
                if (phy_rx_errdetect && (rx_code_err_cnt != 16'hFFFF))
                    rx_code_err_cnt <= rx_code_err_cnt + 1'b1;
                if (phy_rx_disperr && (rx_disp_err_cnt != 16'hFFFF))
                    rx_disp_err_cnt <= rx_disp_err_cnt + 1'b1;
            end

            if (!phy_rx_syncstatus) begin
                rx_os           <= RX_IDLE;
                rx_sfd_seen     <= 1'b0;
                rx_rep_cnt      <= 4'd0;
                rx_frame_er_lat <= 1'b0;
                gmii_rx_dv      <= 1'b0;
                gmii_rx_er      <= 1'b0;
                gmii_rx_d       <= 8'h00;
                gmii_rx_ce      <= 1'b1;
            end else begin
                case (rx_os)
                    RX_IDLE: begin
                        gmii_rx_dv      <= 1'b0;
                        gmii_rx_er      <= 1'b0;
                        gmii_rx_ce      <= 1'b1;
                        rx_sfd_seen     <= 1'b0;
                        rx_rep_cnt      <= 4'd0;
                        rx_frame_er_lat <= 1'b0;
                        if (!rx_sym_err && phy_rx_datak && (phy_rx_data == K28_5)) begin
                            rx_os <= RX_K28_5;
                        end else if (!rx_sym_err && phy_rx_datak && (phy_rx_data == K27_7) && pcs_link_up) begin
                            // /S/ replaces first 0x55 preamble octet per Clause 36.2.4.12
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b0;
                            gmii_rx_d  <= 8'h55;
                            gmii_rx_ce <= 1'b1;
                            rx_os      <= RX_FRAME;
                        end
                    end

                    RX_K28_5: begin
                        gmii_rx_dv      <= 1'b0;
                        gmii_rx_er      <= 1'b0;
                        gmii_rx_ce      <= 1'b1;
                        rx_sfd_seen     <= 1'b0;
                        rx_rep_cnt      <= 4'd0;
                        rx_frame_er_lat <= 1'b0;
                        if (!rx_sym_err && !phy_rx_datak && ((phy_rx_data == D21_5) || (phy_rx_data == D2_2))) begin
                            rx_os <= RX_CFG_LO;
                        end else if (!rx_sym_err && !phy_rx_datak && ((phy_rx_data == D5_6) || (phy_rx_data == D16_2))) begin
                            rx_idle_pulse <= 1'b1;
                            rx_os         <= RX_IDLE;
                        end else if (!rx_sym_err && phy_rx_datak && (phy_rx_data == K28_5)) begin
                            rx_os <= RX_K28_5;
                        end else if (!rx_sym_err && phy_rx_datak && (phy_rx_data == K27_7) && pcs_link_up) begin
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b0;
                            gmii_rx_d  <= 8'h55;
                            gmii_rx_ce <= 1'b1;
                            rx_os      <= RX_FRAME;
                        end else begin
                            rx_os <= RX_IDLE;
                        end
                    end

                    RX_CFG_LO: begin
                        gmii_rx_ce <= 1'b1;
                        if (!rx_sym_err && !phy_rx_datak) begin
                            rx_cfg_lo_r <= phy_rx_data;
                            rx_os       <= RX_CFG_HI;
                        end else begin
                            rx_os <= RX_IDLE;
                        end
                    end

                    RX_CFG_HI: begin
                        gmii_rx_ce <= 1'b1;
                        if (!rx_sym_err && !phy_rx_datak) begin
                            rx_cfg_word  <= {phy_rx_data, rx_cfg_lo_r};
                            rx_cfg_valid <= 1'b1;
                        end
                        rx_os <= RX_IDLE;
                    end

                    RX_FRAME: begin
                        if (rx_sym_err) begin
                            gmii_rx_dv      <= 1'b1;
                            gmii_rx_er      <= 1'b1;
                            gmii_rx_d       <= 8'h00;
                            gmii_rx_ce      <= 1'b1;
                            rx_frame_er_lat <= 1'b1;
                        end else if (phy_rx_datak) begin
                            if ((phy_rx_data == K29_7) || (phy_rx_data == K23_7)) begin
                                // /T/ or /R/ terminates frame cleanly
                                gmii_rx_dv <= 1'b0;
                                gmii_rx_er <= 1'b0;
                                gmii_rx_ce <= 1'b1;
                                rx_os      <= RX_IDLE;
                            end else if (phy_rx_data == K28_5) begin
                                // Premature comma terminates frame with error
                                gmii_rx_dv <= 1'b0;
                                gmii_rx_er <= 1'b1;
                                gmii_rx_ce <= 1'b1;
                                rx_os      <= RX_K28_5;
                            end else begin
                                // /V/ or unexpected K-code -> GMII error
                                gmii_rx_dv      <= 1'b1;
                                gmii_rx_er      <= 1'b1;
                                gmii_rx_d       <= phy_rx_data;
                                gmii_rx_ce      <= 1'b1;
                                rx_frame_er_lat <= 1'b1;
                            end
                        end else if (!sgmii_100m) begin
                            // 1000 Mbps: 1 octet per 125 MHz clock
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b0;
                            gmii_rx_d  <= phy_rx_data;
                            gmii_rx_ce <= 1'b1;
                        end else begin
                            // 100 Mbps SGMII (ENG-46158): 10x byte repetition.
                            // Lock modulo-10 phase to first 0xD5 (SFD) and sample dead center (cnt == 4).
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= rx_frame_er_lat;
                            gmii_rx_d  <= phy_rx_data;
                            if (!rx_sfd_seen) begin
                                if (phy_rx_data == 8'hD5) begin
                                    rx_sfd_seen <= 1'b1;
                                    rx_rep_cnt  <= 4'd1;
                                end
                                gmii_rx_ce <= 1'b0;
                            end else begin
                                gmii_rx_ce <= (rx_rep_cnt == 4'd4);
                                rx_rep_cnt <= (rx_rep_cnt == 4'd9) ? 4'd0 : (rx_rep_cnt + 4'd1);
                            end
                        end
                    end

                    default: begin
                        rx_os      <= RX_IDLE;
                        gmii_rx_ce <= 1'b1;
                    end
                endcase
            end
        end
    end

    // =========================================================================
    // 2. Auto-Negotiation FSM (Cisco SGMII MAC side & IEEE 802.3 Clause 37)
    // =========================================================================
    localparam logic [2:0] AN_ENABLE         = 3'd0;
    localparam logic [2:0] AN_ABILITY_DETECT = 3'd1;
    localparam logic [2:0] AN_ACK_DETECT     = 3'd2;
    localparam logic [2:0] AN_COMPLETE_ACK   = 3'd3;
    localparam logic [2:0] AN_IDLE_DETECT    = 3'd4;
    localparam logic [2:0] AN_LINK_OK        = 3'd5;

    localparam int TIMER_MAX = (AN_TIMER_1000X > AN_TIMER_SGMII) ? AN_TIMER_1000X : AN_TIMER_SGMII;
    localparam int TIMER_W   = (TIMER_MAX > 1) ? $clog2(TIMER_MAX + 2) : 2;

    logic [2:0]         an_st;
    logic [TIMER_W-1:0] link_timer;
    logic [15:0]        last_cfg_word;
    logic [1:0]         cfg_match_cnt;
    logic [1:0]         idle_match_cnt;
    logic [1:0]         pcs_mode_prev;

    logic               tx_cfg_mode;   // 1 = send /C1/C2/, 0 = send /I/ or Data
    logic [15:0]        tx_cfg_word;

    wire [TIMER_W-1:0] active_timer_load = (pcs_mode == 2'b00)
                                           ? AN_TIMER_SGMII[TIMER_W-1:0]
                                           : AN_TIMER_1000X[TIMER_W-1:0];

    wire [15:0] ability_word = (pcs_mode == 2'b00) ? 16'h0001 : 16'h0020;
    wire [15:0] ack_word     = (pcs_mode == 2'b00) ? 16'h4001 : 16'h4020;

    assign an_state    = an_st;
    assign pcs_link_up = (an_st == AN_LINK_OK) && phy_rx_syncstatus;
    assign an_complete = (an_st == AN_LINK_OK);
    assign sgmii_100m  = (pcs_mode == 2'b00) && (rx_partner_ability[11:10] == 2'b01);

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            an_st              <= AN_ENABLE;
            link_timer         <= AN_TIMER_SGMII[TIMER_W-1:0];
            last_cfg_word      <= 16'h0000;
            cfg_match_cnt      <= 2'd0;
            idle_match_cnt     <= 2'd0;
            rx_partner_ability <= 16'h0000;
            pcs_mode_prev      <= 2'b00;
            tx_cfg_mode        <= 1'b1;
            tx_cfg_word        <= 16'h0000;
        end else begin
            pcs_mode_prev <= pcs_mode;

            if (!phy_rx_syncstatus || an_restart || (pcs_mode != pcs_mode_prev)) begin
                an_st          <= AN_ENABLE;
                link_timer     <= active_timer_load;
                cfg_match_cnt  <= 2'd0;
                idle_match_cnt <= 2'd0;
                if (pcs_mode == 2'b10) begin
                    tx_cfg_mode <= 1'b0;
                    tx_cfg_word <= 16'h0000;
                end else begin
                    tx_cfg_mode <= 1'b1;
                    tx_cfg_word <= 16'h0000;
                end
            end else begin
                case (an_st)
                    AN_ENABLE: begin
                        if (pcs_mode == 2'b10) begin
                            // Force Link Up (AN bypass)
                            tx_cfg_mode <= 1'b0;
                            an_st       <= AN_LINK_OK;
                        end else begin
                            tx_cfg_mode <= 1'b1;
                            tx_cfg_word <= 16'h0000; // Break link with /C/ 0x0000
                            if (link_timer == '0) begin
                                tx_cfg_word   <= ability_word;
                                cfg_match_cnt <= 2'd0;
                                an_st         <= AN_ABILITY_DETECT;
                            end else begin
                                link_timer <= link_timer - 1'b1;
                            end
                        end
                    end

                    AN_ABILITY_DETECT: begin
                        tx_cfg_mode <= 1'b1;
                        tx_cfg_word <= ability_word;
                        if (rx_cfg_valid && (rx_cfg_word != 16'h0000)) begin
                            // Compare ignoring ACK bit [14]
                            if ((rx_cfg_word & 16'hBFFF) == (last_cfg_word & 16'hBFFF)) begin
                                if (cfg_match_cnt == 2'd2) begin
                                    rx_partner_ability <= rx_cfg_word;
                                    tx_cfg_word        <= ack_word;
                                    cfg_match_cnt      <= 2'd0;
                                    an_st              <= AN_ACK_DETECT;
                                end else begin
                                    cfg_match_cnt <= cfg_match_cnt + 1'b1;
                                end
                            end else begin
                                last_cfg_word <= rx_cfg_word;
                                cfg_match_cnt <= 2'd1;
                            end
                        end
                    end

                    AN_ACK_DETECT: begin
                        tx_cfg_mode <= 1'b1;
                        tx_cfg_word <= ack_word;
                        if (rx_cfg_valid) begin
                            if (rx_cfg_word == 16'h0000) begin
                                // Partner restarted AN
                                link_timer <= active_timer_load;
                                an_st      <= AN_ENABLE;
                            end else if (rx_cfg_word[14]) begin
                                if (rx_cfg_word == last_cfg_word) begin
                                    if (cfg_match_cnt == 2'd2) begin
                                        rx_partner_ability <= rx_cfg_word;
                                        link_timer         <= active_timer_load;
                                        cfg_match_cnt      <= 2'd0;
                                        an_st              <= AN_COMPLETE_ACK;
                                    end else begin
                                        cfg_match_cnt <= cfg_match_cnt + 1'b1;
                                    end
                                end else begin
                                    last_cfg_word <= rx_cfg_word;
                                    cfg_match_cnt <= 2'd1;
                                end
                            end
                        end
                    end

                    AN_COMPLETE_ACK: begin
                        tx_cfg_mode <= 1'b1;
                        tx_cfg_word <= ack_word;
                        if (link_timer == '0) begin
                            tx_cfg_mode    <= 1'b0;
                            idle_match_cnt <= 2'd0;
                            link_timer     <= active_timer_load;
                            an_st          <= AN_IDLE_DETECT;
                        end else begin
                            link_timer <= link_timer - 1'b1;
                        end
                    end

                    AN_IDLE_DETECT: begin
                        tx_cfg_mode <= 1'b0;
                        if (rx_idle_pulse && (idle_match_cnt < 2'd3)) begin
                            idle_match_cnt <= idle_match_cnt + 1'b1;
                        end
                        if (link_timer != '0) begin
                            link_timer <= link_timer - 1'b1;
                        end else if (idle_match_cnt >= 2'd3) begin
                            cfg_match_cnt <= 2'd0;
                            an_st         <= AN_LINK_OK;
                        end
                    end

                    AN_LINK_OK: begin
                        tx_cfg_mode <= 1'b0;
                        if (pcs_mode != 2'b10) begin
                            // If partner resumes /C/ ordered sets (e.g. copper link change),
                            // re-enter AN cleanly.
                            if (rx_cfg_valid) begin
                                if (cfg_match_cnt == 2'd2) begin
                                    link_timer    <= active_timer_load;
                                    cfg_match_cnt <= 2'd0;
                                    an_st         <= AN_ENABLE;
                                end else begin
                                    cfg_match_cnt <= cfg_match_cnt + 1'b1;
                                end
                            end else if (rx_idle_pulse) begin
                                cfg_match_cnt <= 2'd0;
                            end
                        end
                    end

                    default: an_st <= AN_ENABLE;
                endcase
            end
        end
    end

    // =========================================================================
    // 3. TX Ordered-Set & Clause 36 Frame Encoder (with exact RD tracking)
    // =========================================================================
    typedef enum logic [2:0] {
        TX_IDLE_K  = 3'd0,
        TX_IDLE_D  = 3'd1,
        TX_CFG_B1  = 3'd2,
        TX_CFG_B2  = 3'd3,
        TX_CFG_B3  = 3'd4,
        TX_PKT     = 3'd5,
        TX_EPD_R1  = 3'd6,
        TX_EPD_R2  = 3'd7
    } tx_st_t;

    tx_st_t      tx_st;
    logic        even_cg;      // 0 = even code-group boundary, 1 = odd
    logic        rd_pos;       // 0 = RD-, 1 = RD+ (Stratix V 8B/10B encoder resets to RD-)
    logic        cfg_toggle;   // 0 = /C1/ (D21.5), 1 = /C2/ (D2.2)
    logic        idle_use_i1;  // 1 = send /D5.6/ (I1), 0 = send /D16.2/ (I2)
    logic [15:0] tx_cfg_lat;
    logic [3:0]  tx_rep_cnt;   // 0..9 byte-replication counter for 100M SGMII

    // Ready to accept start-of-frame only on even code-group boundary in TX_IDLE_K while LINK_OK
    assign gmii_tx_ready = pcs_link_up && !tx_cfg_mode && (tx_st == TX_IDLE_K) && !even_cg;
    wire   tx_sop_fire   = gmii_tx_ready && gmii_tx_en;
    assign gmii_tx_ce    = (!sgmii_100m) || (!tx_sop_fire && (tx_rep_cnt == 4'd9));

    logic [7:0] next_tx_data;
    logic       next_tx_datak;

    always_comb begin
        next_tx_data  = K28_5;
        next_tx_datak = 1'b1;
        case (tx_st)
            TX_IDLE_K: begin
                if (tx_cfg_mode) begin
                    next_tx_data  = K28_5;
                    next_tx_datak = 1'b1;
                end else if (pcs_link_up && gmii_tx_en && !even_cg) begin
                    // /S/ replaces first preamble octet on even code-group boundary
                    next_tx_data  = K27_7;
                    next_tx_datak = 1'b1;
                end else begin
                    // Emit /K28.5/; if current RD is RD+, follow with /D5.6/ (/I1/)
                    // to restore RD- for subsequent /I2/ pairs.
                    next_tx_data  = K28_5;
                    next_tx_datak = 1'b1;
                end
            end

            TX_IDLE_D: begin
                next_tx_data  = idle_use_i1 ? D5_6 : D16_2;
                next_tx_datak = 1'b0;
            end

            TX_CFG_B1: begin
                next_tx_data  = cfg_toggle ? D2_2 : D21_5;
                next_tx_datak = 1'b0;
            end

            TX_CFG_B2: begin
                next_tx_data  = tx_cfg_lat[7:0];
                next_tx_datak = 1'b0;
            end

            TX_CFG_B3: begin
                next_tx_data  = tx_cfg_lat[15:8];
                next_tx_datak = 1'b0;
            end

            TX_PKT: begin
                if (gmii_tx_en && pcs_link_up) begin
                    next_tx_data  = gmii_tx_d;
                    next_tx_datak = 1'b0;
                end else begin
                    // End of packet -> /T/ (K29.7)
                    next_tx_data  = K29_7;
                    next_tx_datak = 1'b1;
                end
            end

            TX_EPD_R1: begin
                // Always follow /T/ with /R/ (K23.7).
                next_tx_data  = K23_7;
                next_tx_datak = 1'b1;
            end

            TX_EPD_R2: begin
                next_tx_data  = K23_7;
                next_tx_datak = 1'b1;
            end

            default: begin
                next_tx_data  = K28_5;
                next_tx_datak = 1'b1;
            end
        endcase
    end

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            tx_st        <= TX_IDLE_K;
            even_cg      <= 1'b0;
            rd_pos       <= 1'b0;
            cfg_toggle   <= 1'b0;
            idle_use_i1  <= 1'b0;
            tx_cfg_lat   <= 16'h0000;
            tx_rep_cnt   <= 4'd0;
            phy_tx_data  <= D5_6;
            phy_tx_datak <= 1'b0;
        end else begin
            even_cg <= ~even_cg;

            if (tx_sop_fire) begin
                tx_rep_cnt <= 4'd1; // /S/ is copy #0 of preamble byte 0
            end else begin
                tx_rep_cnt <= (tx_rep_cnt == 4'd9) ? 4'd0 : (tx_rep_cnt + 4'd1);
            end

            case (tx_st)
                TX_IDLE_K: begin
                    if (tx_cfg_mode) begin
                        tx_cfg_lat <= tx_cfg_word;
                        tx_st      <= TX_CFG_B1;
                    end else if (pcs_link_up && gmii_tx_en && !even_cg) begin
                        tx_st <= TX_PKT;
                    end else begin
                        idle_use_i1 <= rd_pos;
                        tx_st       <= TX_IDLE_D;
                    end
                end

                TX_IDLE_D: begin
                    tx_st <= TX_IDLE_K;
                end

                TX_CFG_B1: begin
                    cfg_toggle <= ~cfg_toggle;
                    tx_st      <= TX_CFG_B2;
                end

                TX_CFG_B2: begin
                    tx_st <= TX_CFG_B3;
                end

                TX_CFG_B3: begin
                    tx_st <= TX_IDLE_K;
                end

                TX_PKT: begin
                    if (!(gmii_tx_en && pcs_link_up)) begin
                        tx_st <= TX_EPD_R1;
                    end
                end

                TX_EPD_R1: begin
                    // If /R/ lands on even_cg==0 (so /T/ was odd), emit one more /R/
                    // so the next /I/ starts on an even boundary.
                    tx_st <= (!even_cg) ? TX_EPD_R2 : TX_IDLE_K;
                end

                TX_EPD_R2: begin
                    tx_st <= TX_IDLE_K;
                end

                default: begin
                    tx_st <= TX_IDLE_D;
                end
            endcase

            phy_tx_data  <= next_tx_data;
            phy_tx_datak <= next_tx_datak;
            rd_pos       <= rd_pos ^ cg_flips_rd(next_tx_data, next_tx_datak);
        end
    end

endmodule
