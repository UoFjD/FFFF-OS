`timescale 1ns/1ps

// IEEE 802.3 Clause 36 RX Synchronization Bridge between Artix-7 GTPE2_CHANNEL
// (hard 8B/10B, /K28.5/ comma alignment, /I2/ elastic buffer clock correction)
// and eth_1000basex_sgmii_pcs.
//
// Implements IEEE 802.3 Figure 36-9 synchronization state machine:
//   - Acquires sync after 3 valid /K28.5/ commas followed by valid data symbols.
//   - Maintains sync across isolated single symbol errors via 4-level good-cg hysteresis.
//   - Drops sync immediately if GTP loses byte alignment or 4 consecutive/unrecovered errors occur.
module gtp_sgmii_bridge (
    input  logic       clk,               // 125 MHz GTP TXOUTCLK / RXUSRCLK2
    input  logic       rst_n,

    // From Artix-7 GTPE2_CHANNEL (1-byte 8B/10B interface)
    input  logic [7:0] gtp_rx_data,
    input  logic       gtp_rx_charisk,
    input  logic       gtp_rx_notintable,
    input  logic       gtp_rx_disperr,
    input  logic       gtp_rx_byteisaligned,

    // To eth_1000basex_sgmii_pcs
    output logic [7:0] phy_rx_data,
    output logic       phy_rx_datak,
    output logic       phy_rx_syncstatus,
    output logic       phy_rx_errdetect,
    output logic       phy_rx_disperr
);
    localparam logic [7:0] K28_5 = 8'hBC;

    typedef enum logic [3:0] {
        ST_LOSS_OF_SYNC  = 4'd0,
        ST_COMMA_1       = 4'd1,
        ST_ACQUIRE_1     = 4'd2,
        ST_COMMA_2       = 4'd3,
        ST_ACQUIRE_2     = 4'd4,
        ST_COMMA_3       = 4'd5,
        ST_SYNC_ACQ_1    = 4'd6,
        ST_SYNC_ACQ_2    = 4'd7,
        ST_SYNC_ACQ_3    = 4'd8,
        ST_SYNC_ACQ_4    = 4'd9
    } sync_state_t;

    sync_state_t st;
    logic [1:0]  good_cgs;

    wire cg_bad   = gtp_rx_notintable || gtp_rx_disperr || !gtp_rx_byteisaligned;
    wire is_comma = !cg_bad && gtp_rx_charisk && (gtp_rx_data == K28_5);
    wire is_data  = !cg_bad && !gtp_rx_charisk;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            st                <= ST_LOSS_OF_SYNC;
            good_cgs          <= 2'd0;
            phy_rx_data       <= 8'h00;
            phy_rx_datak      <= 1'b0;
            phy_rx_syncstatus <= 1'b0;
            phy_rx_errdetect  <= 1'b0;
            phy_rx_disperr    <= 1'b0;
        end else begin
            phy_rx_data      <= gtp_rx_data;
            phy_rx_datak     <= gtp_rx_charisk;
            phy_rx_errdetect <= gtp_rx_notintable;
            phy_rx_disperr   <= gtp_rx_disperr;

            if (!gtp_rx_byteisaligned) begin
                st                <= ST_LOSS_OF_SYNC;
                good_cgs          <= 2'd0;
                phy_rx_syncstatus <= 1'b0;
            end else begin
                case (st)
                    ST_LOSS_OF_SYNC: begin
                        phy_rx_syncstatus <= 1'b0;
                        good_cgs          <= 2'd0;
                        if (is_comma) st <= ST_COMMA_1;
                    end
                    ST_COMMA_1: begin
                        if (is_data)       st <= ST_ACQUIRE_1;
                        else if (cg_bad)   st <= ST_LOSS_OF_SYNC;
                        else if (is_comma) st <= ST_COMMA_1;
                        else               st <= ST_LOSS_OF_SYNC;
                    end
                    ST_ACQUIRE_1: begin
                        if (is_comma)    st <= ST_COMMA_2;
                        else if (cg_bad) st <= ST_LOSS_OF_SYNC;
                    end
                    ST_COMMA_2: begin
                        if (is_data)       st <= ST_ACQUIRE_2;
                        else if (is_comma) st <= ST_COMMA_1;
                        else               st <= ST_LOSS_OF_SYNC;
                    end
                    ST_ACQUIRE_2: begin
                        if (is_comma)    st <= ST_COMMA_3;
                        else if (cg_bad) st <= ST_LOSS_OF_SYNC;
                    end
                    ST_COMMA_3: begin
                        if (is_data) begin
                            st                <= ST_SYNC_ACQ_1;
                            phy_rx_syncstatus <= 1'b1;
                            good_cgs          <= 2'd0;
                        end else if (is_comma) begin
                            st <= ST_COMMA_1;
                        end else begin
                            st <= ST_LOSS_OF_SYNC;
                        end
                    end
                    ST_SYNC_ACQ_1: begin
                        phy_rx_syncstatus <= 1'b1;
                        good_cgs          <= 2'd0;
                        if (cg_bad) st <= ST_SYNC_ACQ_2;
                    end
                    ST_SYNC_ACQ_2: begin
                        phy_rx_syncstatus <= 1'b1;
                        if (cg_bad) begin
                            good_cgs <= 2'd0;
                            st       <= ST_SYNC_ACQ_3;
                        end else if (good_cgs == 2'd3) begin
                            good_cgs <= 2'd0;
                            st       <= ST_SYNC_ACQ_1;
                        end else begin
                            good_cgs <= good_cgs + 2'd1;
                        end
                    end
                    ST_SYNC_ACQ_3: begin
                        phy_rx_syncstatus <= 1'b1;
                        if (cg_bad) begin
                            good_cgs <= 2'd0;
                            st       <= ST_SYNC_ACQ_4;
                        end else if (good_cgs == 2'd3) begin
                            good_cgs <= 2'd0;
                            st       <= ST_SYNC_ACQ_2;
                        end else begin
                            good_cgs <= good_cgs + 2'd1;
                        end
                    end
                    ST_SYNC_ACQ_4: begin
                        if (cg_bad) begin
                            phy_rx_syncstatus <= 1'b0;
                            good_cgs          <= 2'd0;
                            st                <= ST_LOSS_OF_SYNC;
                        end else if (good_cgs == 2'd3) begin
                            good_cgs <= 2'd0;
                            st       <= ST_SYNC_ACQ_3;
                        end else begin
                            good_cgs <= good_cgs + 2'd1;
                        end
                    end
                    default: begin
                        st                <= ST_LOSS_OF_SYNC;
                        phy_rx_syncstatus <= 1'b0;
                    end
                endcase
            end
        end
    end
endmodule
