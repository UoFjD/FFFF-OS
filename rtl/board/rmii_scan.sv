// Bank 16 passive monitor. UART 115200 8N1, one line per 10,000,000 samples.
// Each XDC-ordered field is six hex digits of rising edges then six of high time.
module rmii_scan(input wire sys_clk_100m, input wire [48:0] pins,
                 output wire eth_refclk, output wire uart_txd);
    reg div = 0;
    always @(posedge sys_clk_100m) div <= ~div;
    ODDR #(.DDR_CLK_EDGE("SAME_EDGE")) ref_out(.C(sys_clk_100m), .D1(div), .D2(div), .CE(1'b1),
                 .R(1'b0), .S(1'b0), .Q(eth_refclk));
    (* ASYNC_REG="TRUE" *) reg [48:0] meta, sync;
    reg [48:0] prev;
    reg [23:0] rises[0:48], highs[0:48], samples = 0;
    reg [47:0] snapshot[0:48];
    wire last = samples == 9999999;
    always @(posedge sys_clk_100m) begin
        meta <= pins;
        sync <= meta;
        prev <= sync;
        samples <= last ? 0 : samples+1;
        for (int i=0; i<49; i++) begin
            if (last) begin
                snapshot[i] <= {rises[i]+{23'b0,sync[i]&~prev[i]}, highs[i]+{23'b0,sync[i]}};
                rises[i] <= 0;
                highs[i] <= 0;
            end else begin
                rises[i] <= rises[i]+(sync[i]&~prev[i]);
                highs[i] <= highs[i]+sync[i];
            end
        end
    end

    reg [5:0] index = 49;
    reg [3:0] pos = 13, bits_left = 0;
    reg [9:0] shifter = '1, baud = 0;
    reg [47:0] word_q;
    wire [3:0] digit = word_q[47:44];
    wire [7:0] ch = pos < 12 ? (digit < 10 ? 8'd48+digit : 8'd55+digit)
                             : (index==48 ? 8'd10 : 8'd32);
    assign uart_txd = shifter[0];
    always @(posedge sys_clk_100m) begin
        if (last) index <= 0;
        else if (baud != 0) baud <= baud-1;
        else if (bits_left != 0) begin
            baud <= 867;
            shifter <= {1'b1,shifter[9:1]};
            bits_left <= bits_left-1;
        end else if (index < 49) begin
            if (pos == 13) begin
                word_q <= snapshot[index];
                pos <= 0;
            end else begin
                shifter <= {1'b1,ch,1'b0};
                bits_left <= 9;
                baud <= 867;
                word_q <= word_q << 4;
                pos <= pos+1;
                if (pos==12) index <= index+1;
            end
        end
    end
endmodule
