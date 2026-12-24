`timescale 1ns/1ps

// RMII v1.2 (50 MHz REF_CLK, 100 Mbps / 10 Mbps) <-> eth_mac byte-enable GMII bridge.
// Designed for SMSC/Microchip LAN8720A on EDK-A7-Minisys-IV3.2-100T (Bank 16).
//
// Interface contract with eth_mac.sv:
// - Runs entirely in the 50 MHz RMII clock domain (`clk`).
// - Drives `sgmii_100m = 1'b1` so eth_mac starts TX_PREAMBLE at tx_count = 0 (emitting all
//   8 preamble/SFD bytes 7x 0x55 + 0xD5) and paces every byte using `gmii_tx_ce`.
// - TX path: asserts `gmii_tx_ready` & `gmii_tx_ce` once per byte (every 4 cycles @ 100M,
//   every 40 cycles @ 10M), serializes each byte LSB-first as 4 dibits (`[1:0]..[7:6]`)
//   to registered `rmii_tx_en` / `rmii_txd[1:0]`.
// - RX path: registers `rmii_crs_dv`, `rmii_rxd`, `rmii_rx_er`; locks byte alignment on
//   the RMII SFD terminal dibit `2'b11` after preamble `2'b01` (immune to PHY preamble
//   nibbles/dibits being added or shrunk); packs 4 LSB-first dibits per byte; and handles
//   the RMII v1.2 25 MHz `CRS_DV` toggling tail cleanly at end-of-frame.
module eth_rmii_bridge (
    input  logic       clk,           // 50 MHz RMII reference clock
    input  logic       reset,         // Synchronous active-high reset
    input  logic       speed_10m,     // 0 = 100 Mbps (default), 1 = 10 Mbps

    // eth_mac byte-enable GMII side (50 MHz domain)
    input  logic       gmii_tx_en,
    input  logic [7:0] gmii_tx_d,
    output logic       gmii_tx_ready,
    output logic       gmii_tx_ce,
    output logic       gmii_rx_dv,
    output logic       gmii_rx_er,
    output logic [7:0] gmii_rx_d,
    output logic       gmii_rx_ce,
    output logic       mac_100m_mode, // Always 1 -> eth_mac TX_PREAMBLE starts at tx_count=0

    // RMII dibits. The board wrapper owns the phase-shifted input IOBs.
    output logic       rmii_tx_en,
    output logic [1:0] rmii_txd,
    input  logic       rmii_crs_dv,
    input  logic [1:0] rmii_rxd,
    input  logic       rmii_rx_er
);
    assign mac_100m_mode = 1'b1;

    // -------------------------------------------------------------------------
    // TX path: byte-enable GMII -> 50 MHz RMII dibits (LSB-first)
    // -------------------------------------------------------------------------
    logic [3:0] tx_sub_cnt;   // 0 in 100M mode; 0..9 in 10M mode
    logic [1:0] tx_dibit;     // 0..3 within each byte
    logic       tx_active;

    wire tx_dibit_last = speed_10m ? (tx_sub_cnt == 4'd9) : 1'b1;
    wire tx_byte_tick  = (tx_dibit == 2'd3) && tx_dibit_last;

    assign gmii_tx_ce    = tx_byte_tick;
    assign gmii_tx_ready = tx_byte_tick;

    logic [1:0] tx_cur_dibit;
    always_comb begin
        case (tx_dibit)
            2'd0:    tx_cur_dibit = gmii_tx_d[1:0];
            2'd1:    tx_cur_dibit = gmii_tx_d[3:2];
            2'd2:    tx_cur_dibit = gmii_tx_d[5:4];
            default: tx_cur_dibit = gmii_tx_d[7:6];
        endcase
    end

    always_ff @(posedge clk) begin
        if (reset) begin
            tx_sub_cnt <= 4'd0;
            tx_dibit   <= 2'd0;
            tx_active  <= 1'b0;
            rmii_tx_en <= 1'b0;
            rmii_txd   <= 2'b00;
        end else begin
            // Advance dibit / sub-cycle pacing counters
            if (tx_dibit_last) begin
                tx_sub_cnt <= 4'd0;
                tx_dibit   <= tx_dibit + 2'd1;
            end else begin
                tx_sub_cnt <= tx_sub_cnt + 4'd1;
            end

            if (!tx_active) begin
                rmii_tx_en <= 1'b0;
                rmii_txd   <= 2'b00;
                // eth_mac TX_IDLE asserts gmii_tx_en on tx_byte_tick (tx_ready=1) and
                // transitions to TX_PREAMBLE (tx_count=0) on the next clock edge.
                if (gmii_tx_en && tx_byte_tick) begin
                    tx_active <= 1'b1;
                end
            end else begin
                if (gmii_tx_en) begin
                    rmii_tx_en <= 1'b1;
                    rmii_txd   <= tx_cur_dibit;
                end else begin
                    rmii_tx_en <= 1'b0;
                    rmii_txd   <= 2'b00;
                    tx_active  <= 1'b0;
                end
            end
        end
    end

    // -------------------------------------------------------------------------
    // RX path: 50 MHz RMII -> SFD-aligned byte-enable GMII
    // -------------------------------------------------------------------------
    logic       crs_dv_r;
    logic [1:0] rxd_r;
    logic       rx_er_r;

    always_ff @(posedge clk) begin
        if (reset) begin
            crs_dv_r <= 1'b0;
            rxd_r    <= 2'b00;
            rx_er_r  <= 1'b0;
        end else begin
            crs_dv_r <= rmii_crs_dv;
            rxd_r    <= rmii_rxd;
            rx_er_r  <= rmii_rx_er;
        end
    end

    typedef enum logic [2:0] {
        RX_IDLE,
        RX_PREAMBLE,
        RX_DATA,
        RX_DROP_WAIT,
        RX_EOF_WAIT
    } rx_state_t;

    rx_state_t  rx_st;
    logic [3:0] rx_sub_cnt;  // 10M sample divider (sample at mid-dibit)
    logic [1:0] rx_dibit;    // 0..3 within byte
    logic [5:0] rx_shift;    // Accumulated dibits 0..2
    logic       rx_er_acc;   // Sticky RX_ER within current byte
    logic       eof_low_seen;

    wire rx_sample = speed_10m ? (rx_sub_cnt == 4'd4) : 1'b1;

    always_ff @(posedge clk) begin
        if (reset) begin
            rx_st        <= RX_IDLE;
            rx_sub_cnt   <= 4'd0;
            rx_dibit     <= 2'd0;
            rx_shift     <= 6'd0;
            rx_er_acc    <= 1'b0;
            eof_low_seen <= 1'b0;
            gmii_rx_dv   <= 1'b0;
            gmii_rx_er   <= 1'b0;
            gmii_rx_d    <= 8'd0;
            gmii_rx_ce   <= 1'b0;
        end else begin
            gmii_rx_ce <= 1'b0;

            case (rx_st)
                RX_IDLE: begin
                    gmii_rx_dv   <= 1'b0;
                    gmii_rx_er   <= 1'b0;
                    rx_sub_cnt   <= 4'd0;
                    eof_low_seen <= 1'b0;
                    // Wait for active carrier AND first preamble dibit 2'b01
                    if (crs_dv_r && rxd_r == 2'b01) begin
                        rx_st      <= RX_PREAMBLE;
                        rx_sub_cnt <= speed_10m ? 4'd1 : 4'd0;
                        // Emit initial preamble byte 0x55 so eth_mac enters RX_PREAMBLE
                        gmii_rx_dv <= 1'b1;
                        gmii_rx_er <= rx_er_r;
                        gmii_rx_d  <= 8'h55;
                        gmii_rx_ce <= 1'b1;
                    end
                end

                RX_PREAMBLE: begin
                    if (speed_10m) begin
                        rx_sub_cnt <= (rx_sub_cnt == 4'd9) ? 4'd0 : (rx_sub_cnt + 4'd1);
                    end
                    if (rx_sample) begin
                        if (!crs_dv_r) begin
                            // Carrier dropped before SFD
                            gmii_rx_dv   <= 1'b0;
                            gmii_rx_er   <= 1'b0;
                            eof_low_seen <= 1'b1;
                            rx_st        <= RX_EOF_WAIT;
                        end else if (rx_er_r) begin
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b1;
                            gmii_rx_ce <= 1'b1;
                            rx_st      <= RX_DROP_WAIT;
                        end else if (rxd_r == 2'b11) begin
                            // SFD terminal dibit found -> emit 0xD5 and lock byte alignment!
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b0;
                            gmii_rx_d  <= 8'hD5;
                            gmii_rx_ce <= 1'b1;
                            rx_dibit   <= 2'd0;
                            rx_shift   <= 6'd0;
                            rx_er_acc  <= 1'b0;
                            rx_st      <= RX_DATA;
                        end else if (rxd_r == 2'b01) begin
                            // Stay in preamble; keep gmii_rx_dv=1, gmii_rx_ce=0
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b0;
                        end else begin
                            // Corrupted preamble dibit (2'b00 or 2'b10)
                            gmii_rx_dv <= 1'b1;
                            gmii_rx_er <= 1'b1;
                            gmii_rx_ce <= 1'b1;
                            rx_st      <= RX_DROP_WAIT;
                        end
                    end
                end

                RX_DATA: begin
                    if (speed_10m) begin
                        rx_sub_cnt <= (rx_sub_cnt == 4'd9) ? 4'd0 : (rx_sub_cnt + 4'd1);
                    end
                    if (rx_sample) begin
                        if (!crs_dv_r) begin
                            // RMII v1.2 end-of-frame: first CRS_DV=0 terminates RX_DV.
                            // Clear gmii_rx_er on EOF so eth_mac evaluates valid_frame cleanly.
                            gmii_rx_dv   <= 1'b0;
                            gmii_rx_er   <= 1'b0;
                            eof_low_seen <= 1'b0;
                            rx_st        <= RX_EOF_WAIT;
                        end else begin
                            case (rx_dibit)
                                2'd0: begin
                                    rx_shift[1:0] <= rxd_r;
                                    rx_er_acc     <= rx_er_r;
                                    rx_dibit      <= 2'd1;
                                end
                                2'd1: begin
                                    rx_shift[3:2] <= rxd_r;
                                    rx_er_acc     <= rx_er_acc || rx_er_r;
                                    rx_dibit      <= 2'd2;
                                end
                                2'd2: begin
                                    rx_shift[5:4] <= rxd_r;
                                    rx_er_acc     <= rx_er_acc || rx_er_r;
                                    rx_dibit      <= 2'd3;
                                end
                                default: begin
                                    gmii_rx_dv <= 1'b1;
                                    gmii_rx_d  <= {rxd_r, rx_shift};
                                    gmii_rx_er <= rx_er_acc || rx_er_r;
                                    gmii_rx_ce <= 1'b1;
                                    rx_dibit   <= 2'd0;
                                    rx_er_acc  <= 1'b0;
                                end
                            endcase
                        end
                    end
                end

                RX_DROP_WAIT: begin
                    if (speed_10m) begin
                        rx_sub_cnt <= (rx_sub_cnt == 4'd9) ? 4'd0 : (rx_sub_cnt + 4'd1);
                    end
                    if (rx_sample && !crs_dv_r) begin
                        gmii_rx_dv   <= 1'b0;
                        gmii_rx_er   <= 1'b0;
                        eof_low_seen <= 1'b0;
                        rx_st        <= RX_EOF_WAIT;
                    end
                end

                // Wait for 2 consecutive sampled CRS_DV=0 cycles so 25 MHz EOF toggling
                // (0, 1, 0, 1...) never re-triggers RX_IDLE.
                RX_EOF_WAIT: begin
                    gmii_rx_dv <= 1'b0;
                    gmii_rx_er <= 1'b0;
                    if (speed_10m) begin
                        rx_sub_cnt <= (rx_sub_cnt == 4'd9) ? 4'd0 : (rx_sub_cnt + 4'd1);
                    end
                    if (rx_sample) begin
                        if (!crs_dv_r) begin
                            if (eof_low_seen) begin
                                rx_st <= RX_IDLE;
                            end else begin
                                eof_low_seen <= 1'b1;
                            end
                        end else begin
                            eof_low_seen <= 1'b0;
                        end
                    end
                end

                default: rx_st <= RX_IDLE;
            endcase
        end
    end
endmodule
