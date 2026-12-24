`timescale 1ns/1ps
module ffff_sdp_ram_be_tb;
    localparam int DEPTH      = 512;
    localparam int ADDR_WIDTH = 9;
    localparam int BYTE_COUNT = 8;

    reg                     clk;
    reg                     wr_en;
    reg  [ADDR_WIDTH-1:0]   wr_addr;
    reg  [BYTE_COUNT*8-1:0] wr_data;
    reg  [BYTE_COUNT-1:0]   wr_mask;
    reg                     rd_en;
    reg  [ADDR_WIDTH-1:0]   rd_addr;
    wire [BYTE_COUNT*8-1:0] rd_data;

    initial begin
        clk = 1'b0;
        forever #5 clk = ~clk;
    end

    ffff_sdp_ram_be #(
        .DEPTH(DEPTH),
        .ADDR_WIDTH(ADDR_WIDTH),
        .BYTE_COUNT(BYTE_COUNT)
    ) dut (
        .clk(clk),
        .wr_en(wr_en),
        .wr_addr(wr_addr),
        .wr_data(wr_data),
        .wr_mask(wr_mask),
        .rd_en(rd_en),
        .rd_addr(rd_addr),
        .rd_data(rd_data)
    );

    logic [63:0] model [0:DEPTH-1];
    int i, b, iter;
    logic [63:0] exp, val;
    logic [7:0] mask;
    logic [31:0] rng;

    function automatic logic [31:0] next_rng(input logic [31:0] s);
        return {s[30:0], s[31] ^ s[21] ^ s[1] ^ s[0]};
    endfunction

    task automatic do_write(input logic [8:0] a, input logic [63:0] d, input logic [7:0] m, input logic en);
        begin
            @(negedge clk);
            wr_en   = en;
            wr_addr = a;
            wr_data = d;
            wr_mask = m;
            rd_en   = 1'b0;
            @(posedge clk);
            if (en) begin
                for (int k = 0; k < 8; k++) begin
                    if (m[k]) model[a][k*8 +: 8] = d[k*8 +: 8];
                end
            end
            @(negedge clk);
            wr_en = 1'b0;
        end
    endtask

    task automatic do_read_check(input logic [8:0] a, input logic [63:0] expected, input string label);
        begin
            @(negedge clk);
            wr_en   = 1'b0;
            rd_en   = 1'b1;
            rd_addr = a;
            @(posedge clk);
            #1;
            if (rd_data !== expected) begin
                $fatal(1, "%s addr=%0d expected=%016h got=%016h", label, a, expected, rd_data);
            end
            @(negedge clk);
            rd_en = 1'b0;
        end
    endtask

    initial begin
        wr_en   = 1'b0;
        wr_addr = '0;
        wr_data = '0;
        wr_mask = '0;
        rd_en   = 1'b0;
        rd_addr = '0;
        rng     = 32'h1357_9BDF;
        // 1. Fill all 512 entries with full 8-byte writes
        for (i = 0; i < DEPTH; i++) begin
            val = {32'hA500_0000 ^ (i * 32'h0101_0101), 32'h5A00_0000 ^ (i * 32'h0001_0003)};
            do_write(i[8:0], val, 8'hFF, 1'b1);
        end
        for (i = 0; i < DEPTH; i++) begin
            do_read_check(i[8:0], model[i], "full_fill");
        end

        // 2. Single-byte masked writes across every byte lane
        for (b = 0; b < 8; b++) begin
            mask = 8'd1 << b;
            val = {8{8'hC0 + b[7:0]}};
            do_write(9'd37, val, mask, 1'b1);
            do_read_check(9'd37, model[37], "single_byte");
        end

        // 3. Multi-byte masks + zero mask + wr_en=0 suppression
        do_write(9'd128, 64'hDEAD_BEEF_CAFE_BABE, 8'b1010_0101, 1'b1);
        do_read_check(9'd128, model[128], "multi_byte");
        do_write(9'd128, 64'h0000_0000_0000_0000, 8'h00, 1'b1);
        do_read_check(9'd128, model[128], "zero_mask");
        do_write(9'd128, 64'hFFFF_FFFF_FFFF_FFFF, 8'hFF, 1'b0);
        do_read_check(9'd128, model[128], "wr_en_low");

        // 4. rd_en=0 must hold previous rd_data even when rd_addr changes
        exp = model[128];
        @(negedge clk);
        rd_en = 1'b0;
        rd_addr = 9'd0;
        @(posedge clk);
        #1;
        if (rd_data !== exp) $fatal(1, "rd_en_hold expected=%016h got=%016h", exp, rd_data);

        // 5. Simultaneous read and partial write to different addresses
        @(negedge clk);
        wr_en   = 1'b1;
        wr_addr = 9'd255;
        wr_data = 64'h1122_3344_5566_7788;
        wr_mask = 8'b0011_1100;
        rd_en   = 1'b1;
        rd_addr = 9'd128;
        @(posedge clk);
        for (int k = 0; k < 8; k++) begin
            if (wr_mask[k]) model[255][k*8 +: 8] = wr_data[k*8 +: 8];
        end
        #1;
        if (rd_data !== model[128]) $fatal(1, "simul_rw read mismatch: got=%016h", rd_data);
        @(negedge clk);
        wr_en = 1'b0;
        rd_en = 1'b0;
        do_read_check(9'd255, model[255], "simul_rw_verify_write");

        // 6. Same-address mixed-port partial write + simultaneous read (OLD_DATA contract)
        do_write(9'd77, 64'h0123_4567_89AB_CDEF, 8'hFF, 1'b1);
        exp = model[77];
        @(negedge clk);
        wr_en   = 1'b1;
        wr_addr = 9'd77;
        wr_data = 64'hF0E1_D2C3_B4A5_9687;
        wr_mask = 8'b0000_0001;
        rd_en   = 1'b1;
        rd_addr = 9'd77;
        @(posedge clk);
        model[77][7:0] = 8'h87;
        #1;
        if (rd_data !== exp)
            $fatal(1, "same_addr_old_data expected=%016h got=%016h", exp, rd_data);

        // 7. Back-to-back read & partial write with zero idle cycles
        @(negedge clk);
        wr_en   = 1'b1;
        wr_addr = 9'd78;
        wr_data = 64'hCAFE_BABE_DEAD_BEEF;
        wr_mask = 8'b1100_0011;
        rd_en   = 1'b1;
        rd_addr = 9'd77;
        @(posedge clk);
        for (int k = 0; k < 8; k++) begin
            if (wr_mask[k]) model[78][k*8 +: 8] = wr_data[k*8 +: 8];
        end
        #1;
        if (rd_data !== model[77])
            $fatal(1, "b2b_after_partial expected=%016h got=%016h", model[77], rd_data);

        // 8. rd_en=0 holds previous rd_data even while writing the previously read address (77)
        exp = model[77];
        @(negedge clk);
        wr_en   = 1'b1;
        wr_addr = 9'd77;
        wr_data = 64'hAAAA_BBBB_CCCC_DDDD;
        wr_mask = 8'hFF;
        rd_en   = 1'b0;
        rd_addr = 9'd77;
        @(posedge clk);
        model[77] = 64'hAAAA_BBBB_CCCC_DDDD;
        #1;
        if (rd_data !== exp)
            $fatal(1, "rd_en_hold_same_addr_write expected=%016h got=%016h", exp, rd_data);
        @(negedge clk);
        wr_en = 1'b0;
        do_read_check(9'd77, model[77], "after_hold_verify_77");
        do_read_check(9'd78, model[78], "after_b2b_verify_78");

        // 9. Randomized stress: 2000 cycles of random byte-masked writes, reads, and same-addr collisions
        exp = rd_data;
        for (iter = 0; iter < 2000; iter++) begin
            logic [8:0] wa, ra;
            logic [63:0] wd;
            logic [7:0] wm;
            logic we, re;
            rng = next_rng(rng); wa = rng[8:0];
            rng = next_rng(rng); ra = (iter % 4 == 0) ? wa : rng[8:0];
            rng = next_rng(rng); wd[31:0]  = rng;
            rng = next_rng(rng); wd[63:32] = rng;
            rng = next_rng(rng); wm = rng[7:0]; we = rng[8]; re = rng[9];

            @(negedge clk);
            wr_en   = we;
            wr_addr = wa;
            wr_data = wd;
            wr_mask = wm;
            rd_en   = re;
            rd_addr = ra;
            if (re) exp = model[ra]; // READ_FIRST / OLD_DATA
            @(posedge clk);
            if (we) begin
                for (int k = 0; k < 8; k++) begin
                    if (wm[k]) model[wa][k*8 +: 8] = wd[k*8 +: 8];
                end
            end
            #1;
            if (rd_data !== exp)
                $fatal(1, "rand iter=%0d wa=%0d ra=%0d we=%0d re=%0d exp=%016h got=%016h",
                       iter, wa, ra, we, re, exp, rd_data);
        end

        $display("PASS ffff_sdp_ram_be full sweep, byte masks, OLD_DATA collision, rd_en hold, b2b, and 2000-cycle random stress");
        $finish;
    end
endmodule
