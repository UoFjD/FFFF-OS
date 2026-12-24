`timescale 1ns/1ps
// Decode actual MDC and open-drain MDIO pins, independently of the master FSM.
module lan8720a_init_tb;
    bit clk, reset, slave_low;
    always #5 clk = ~clk;
    wire mdc, mdio_low, done, identified, reset_ok;
    wire mdio = !(mdio_low || slave_low);
    lan8720a_init #(.SETTLE(12), .RECOVERY(20), .DIV(3)) dut (
        .clk, .reset, .mdio_i(mdio), .mdc, .mdio_low, .done, .identified, .reset_ok
    );

    task automatic transfer(input bit wr, input logic [4:0] regno, input logic [15:0] data);
        logic [45:0] header;
        for (int i=45; i>=0; i--) begin
            @(posedge mdc);
            header[i] = mdio;
        end
        if (header !== {32'hffff_ffff,2'b01,wr ? 2'b01 : 2'b10,5'd1,regno})
            $fatal(1, "bad Clause 22 header %h",header);
        for (int i=17; i>=0; i--) begin
            @(negedge mdc);
            if (!wr) slave_low = (i==16) || (i<16 && !data[i]);
            @(posedge mdc);
            if (!wr && mdio_low) $fatal(1,"MDIO contention");
            if (wr && mdio !== (i==17 || (i<16 && data[i])))
                $fatal(1,"bad BMCR write bit %d",i);
        end
        @(negedge mdc);
        slave_low = 0;
    endtask

    task automatic run(input logic [15:0] hi, lo, bmcr, input bit matched, ok);
        @(negedge clk); reset = 1;
        repeat (4) @(negedge clk);
        reset = 0;
        transfer(0,2,hi);
        transfer(0,3,lo);
        if (matched) begin
            transfer(1,0,16'h8000);
            transfer(0,0,bmcr);
        end
        repeat (30) begin
            @(negedge clk);
            if (mdc || mdio_low) $fatal(1,"unexpected extra PHY transaction");
        end
        if (!done || identified != matched || reset_ok != ok)
            $fatal(1,"incorrect completion flags");
        $display("PASS PHY ID=%h%h matched=%b reset_ok=%b",hi,lo,identified,reset_ok);
    endtask

    initial begin
        run(16'h0007,16'hc0f1,16'h3100,1,1);
        run(16'hffff,16'hffff,0,0,0);
        run(16'h0007,16'hc0f2,0,0,0);
        run(16'h0007,16'hc0f1,16'h8000,1,0);
        $finish;
    end
    initial #1000000 $fatal(1,"PHY startup stalled");
endmodule
