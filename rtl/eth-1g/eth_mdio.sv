`timescale 1ns/1ps

// IEEE 802.3 Clause 22 MDIO master (MDC <= 2.5 MHz @ 100 MHz clk with CLK_DIV = 25).
// Uses separate mdio_o / mdio_t (1 = high-Z input) / mdio_i for FPGA IOBUF binding.
module eth_mdio #(
    parameter int CLK_DIV = 25 // Half-period in clk cycles: 100 MHz / (2*25) = 2.0 MHz MDC
) (
    input  logic        clk,
    input  logic        reset,
    input  logic        start,
    input  logic        is_write,
    input  logic [4:0]  phy_addr,
    input  logic [4:0]  reg_addr,
    input  logic [15:0] wdata,
    output logic [15:0] rdata,
    output logic        busy,
    output logic        mdc,
    output logic        mdio_o,
    output logic        mdio_t,   // 1 = tri-state (read), 0 = drive mdio_o
    input  logic        mdio_i
);
    localparam int DIV_W = (CLK_DIV > 1) ? $clog2(CLK_DIV) : 1;

    logic [DIV_W-1:0] div_cnt;
    logic [5:0]       bit_idx;   // 0..63 (32 preamble + 32 frame bits)
    logic             wr_lat;
    logic [31:0]      tx_frame;
    logic [15:0]      rx_shift;
    logic             active;

    assign busy = active;

    always_ff @(posedge clk) begin
        if (reset) begin
            active   <= 1'b0;
            mdc      <= 1'b0;
            mdio_o   <= 1'b1;
            mdio_t   <= 1'b1;
            div_cnt  <= '0;
            bit_idx  <= 6'd0;
            wr_lat   <= 1'b0;
            tx_frame <= 32'hFFFF_FFFF;
            rx_shift <= 16'd0;
            rdata    <= 16'd0;
        end else if (!active) begin
            mdc    <= 1'b0;
            mdio_o <= 1'b1;
            mdio_t <= 1'b1;
            if (start) begin
                active   <= 1'b1;
                wr_lat   <= is_write;
                // Clause 22 frame: ST(01) | OP(01=WR, 10=RD) | PHYAD[4:0] | REGAD[4:0] | TA(10/ZZ) | DATA[15:0]
                tx_frame <= {2'b01, is_write ? 2'b01 : 2'b10, phy_addr, reg_addr, 2'b10, wdata};
                rx_shift <= 16'd0;
                bit_idx  <= 6'd0;
                div_cnt  <= '0;
                mdio_o   <= 1'b1; // First preamble bit
                mdio_t   <= 1'b0;
            end
        end else begin
            if (div_cnt != DIV_W'(CLK_DIV - 1)) begin
                div_cnt <= div_cnt + 1'b1;
            end else begin
                div_cnt <= '0;
                mdc     <= ~mdc;

                if (!mdc) begin
                    // Rising edge of MDC: sample MDIO during read data phase (bits 48..63)
                    if (!wr_lat && bit_idx >= 6'd48) begin
                        rx_shift <= {rx_shift[14:0], mdio_i};
                    end
                end else begin
                    // Falling edge of MDC: advance to next bit and drive MDIO
                    if (bit_idx == 6'd63) begin
                        active <= 1'b0;
                        mdio_t <= 1'b1;
                        mdio_o <= 1'b1;
                        if (!wr_lat) begin
                            rdata <= rx_shift;
                        end
                    end else begin
                        logic [5:0] nxt;
                        nxt     = bit_idx + 6'd1;
                        bit_idx <= nxt;
                        if (nxt < 6'd32) begin
                            // 32-bit preamble of 1s
                            mdio_t <= 1'b0;
                            mdio_o <= 1'b1;
                        end else if (nxt < 6'd46) begin
                            // ST + OP + PHYAD + REGAD (14 bits: tx_frame[31:18])
                            mdio_t <= 1'b0;
                            mdio_o <= tx_frame[5'(6'd63 - nxt)];
                        end else if (wr_lat) begin
                            // Write TA(10) + DATA(16)
                            mdio_t <= 1'b0;
                            mdio_o <= tx_frame[5'(6'd63 - nxt)];
                        end else begin
                            // Read TA(Z0) + DATA(16): release bus
                            mdio_t <= 1'b1;
                            mdio_o <= 1'b1;
                        end
                    end
                end
            end
        end
    end
endmodule
