`timescale 1ps/1ps

// Stress and directed regression for eth_cdc independent-domain resets.
// Checks four-phase ready/valid handshakes, stable/whole-word payload delivery
// (no torn snapshots), Liveness after resets and arbitrary clock ratios/phases.
module eth_cdc_tb;
    localparam logic [31:0] RESET_VALUE = 32'hA5A5_5A5A;

    int s_half_ps = 5500;
    int d_half_ps = 10000;
    int s_phase_ps = 0;
    int d_phase_ps = 0;
    int seed = 32'h1234_5678;
    int random_cycles = 2500;

    logic s_clk = 1'b0;
    logic d_clk = 1'b0;
    initial begin
        void'($value$plusargs("S_HALF_PS=%d", s_half_ps));
        void'($value$plusargs("D_HALF_PS=%d", d_half_ps));
        void'($value$plusargs("S_PHASE_PS=%d", s_phase_ps));
        void'($value$plusargs("D_PHASE_PS=%d", d_phase_ps));
        void'($value$plusargs("SEED=%d", seed));
        void'($value$plusargs("RANDOM_CYCLES=%d", random_cycles));
        if (s_phase_ps > 0) #(s_phase_ps);
        forever #(s_half_ps) s_clk = ~s_clk;
    end
    initial begin
        #1;
        if (d_phase_ps > 0) #(d_phase_ps);
        forever #(d_half_ps) d_clk = ~d_clk;
    end

    logic        s_reset;
    logic        s_valid;
    logic [31:0] s_data;
    logic        s_ready;
    logic        d_reset;
    logic [31:0] d_data;
    logic        d_ready_dummy;

    eth_cdc #(.WIDTH(32), .RESET_VALUE(RESET_VALUE)) dut (
        .s_clk   (s_clk),
        .s_reset (s_reset),
        .s_valid (s_valid),
        .s_data  (s_data),
        .s_ready (s_ready),
        .d_clk   (d_clk),
        .d_reset (d_reset),
        .d_data  (d_data)
    );

    int errors = 0;
    int accepts = 0;
    logic [31:0] hist [0:65535];
    logic [31:0] prev_d = RESET_VALUE;
    bit monitoring = 1'b0;

    always @(posedge s_clk) begin
        if (!s_reset && s_valid && s_ready) begin
            if (accepts < 65536) hist[accepts] = s_data;
            accepts++;
        end
    end

    task automatic record_d_change;
        bit found;
        found = 1'b0;
        if (d_data === RESET_VALUE) begin
            found = 1'b1;
        end else begin
            for (int i = 0; i < accepts && i < 65536; i++) begin
                if (hist[i] === d_data) begin
                    found = 1'b1;
                    break;
                end
            end
        end
        if (!found) begin
            errors++;
            $display("FAIL [torn/wrong snapshot] d_data=%h accepted=%0d t=%0t",
                     d_data, accepts, $time);
        end
    endtask

    always @(negedge d_clk) begin
        if (monitoring && (d_data !== prev_d)) begin
            record_d_change();
            prev_d = d_data;
        end else begin
            prev_d = d_data;
        end
    end

    task automatic fail(input string msg);
        errors++;
        $display("FAIL [%s] t=%0t s_reset=%b d_reset=%b s_valid=%b s_ready=%b d_data=%h",
                 msg, $time, s_reset, d_reset, s_valid, s_ready, d_data);
    endtask

    task automatic wait_s_ready(input int max_cycles, input string tag);
        int n;
        n = 0;
        while (n < max_cycles && !s_ready) begin
            @(negedge s_clk);
            n++;
        end
        if (!s_ready) fail({tag, "_ready_timeout"});
    endtask

    task automatic wait_d_value(input logic [31:0] val, input int max_cycles, input string tag);
        int n;
        n = 0;
        while (n < max_cycles && d_data !== val) begin
            @(negedge d_clk);
            n++;
        end
        if (d_data !== val) begin
            errors++;
            $display("FAIL [%s] expected d_data=%h got=%h after %0d d-clk",
                     tag, val, d_data, n);
        end
    endtask

    task automatic accept_only(input logic [31:0] val, input int max_cycles, input string tag);
        int n;
        n = 0;
        @(negedge s_clk);
        s_valid = 1'b1;
        s_data  = val;
        while (n < max_cycles) begin
            @(posedge s_clk);
            if (s_ready) break;
            n++;
        end
        if (n >= max_cycles) begin
            fail({tag, "_accept_timeout"});
        end
        @(negedge s_clk);
        s_valid = 1'b0;
    endtask

    task automatic send_value(input logic [31:0] val, input int max_cycles, input string tag);
        accept_only(val, max_cycles, tag);
        wait_d_value(val, max_cycles, tag);
        wait_s_ready(max_cycles, tag);
    endtask

    task automatic pulse_s_reset(input int hold_cycles);
        @(negedge s_clk);
        s_reset = 1'b1;
        repeat (hold_cycles) @(negedge s_clk);
        s_reset = 1'b0;
    endtask

    task automatic pulse_d_reset(input int hold_cycles);
        @(negedge d_clk);
        d_reset = 1'b1;
        repeat (hold_cycles) @(negedge d_clk);
        d_reset = 1'b0;
    endtask

    // Random source/reset driver state
    bit rand_done = 1'b0;

    initial begin
        int unsigned val;
        int n;
        s_reset = 1'b1;
        d_reset = 1'b1;
        s_valid = 1'b0;
        s_data  = 32'd0;

        repeat (8) @(negedge s_clk);
        repeat (6) @(negedge d_clk);
        if (d_data !== RESET_VALUE) fail("reset_value");
        s_reset = 1'b0;
        d_reset = 1'b0;
        monitoring = 1'b1;

        wait_s_ready(500, "initial");
        send_value(32'h1111_0001, 500, "initial_send1");
        send_value(32'h2222_0002, 500, "initial_send2");
        send_value(32'h3333_0003, 500, "initial_send3");

        // Source reset while idle must preserve d_data and resync cleanly.
        pulse_s_reset(1);
        wait_s_ready(500, "source_reset_idle");
        if (d_data !== 32'h3333_0003) fail("source_reset_idle_changed_data");
        send_value(32'h4444_0004, 500, "after_source_reset_idle");

        // Source reset while a request is in flight, then send fresh payload.
        accept_only(32'h5555_0005, 800, "source_reset_inflight_accept");
        s_reset = 1'b1;
        repeat (3) @(negedge s_clk);
        s_reset = 1'b0;
        wait_s_ready(800, "source_reset_inflight");
        send_value(32'h6666_0006, 800, "after_source_reset_inflight");

        // Source reset with valid held high through reset.
        @(negedge s_clk);
        s_reset = 1'b1;
        s_valid = 1'b1;
        s_data  = 32'h7777_0007;
        repeat (4) @(negedge s_clk);
        s_reset = 1'b0;
        n = 0;
        while (n < 800) begin
            @(posedge s_clk);
            if (s_ready) break;
            n++;
        end
        if (n >= 800) fail("source_reset_valid_held");
        @(negedge s_clk);
        s_valid = 1'b0;
        wait_d_value(32'h7777_0007, 800, "source_reset_valid_held_data");

        // Destination reset while idle clears output and resumes.
        pulse_d_reset(2);
        wait_d_value(RESET_VALUE, 50, "dest_reset_value");
        send_value(32'h8888_0008, 800, "after_dest_reset_idle");

        // Destination reset while a source request is pending.  Hold d_reset
        // while the source accepts the payload, then release and expect it to
        // be captured without losing the pending request.
        @(negedge d_clk);
        d_reset = 1'b1;
        accept_only(32'h9999_0009, 800, "dest_reset_inflight_accept");
        repeat (4) @(negedge d_clk);
        d_reset = 1'b0;
        wait_d_value(32'h9999_0009, 1200, "dest_reset_inflight");
        wait_s_ready(1200, "dest_reset_inflight_ready");

        // Destination reset held long while source accepts then waits.
        @(negedge d_clk);
        d_reset = 1'b1;
        accept_only(32'hAAAA_000A, 800, "long_dest_reset_accept");
        repeat (30) @(negedge d_clk);
        d_reset = 1'b0;
        wait_d_value(32'hAAAA_000A, 1200, "long_dest_reset_deliver");
        wait_s_ready(1200, "long_dest_reset_ready");

        // Repeated back-to-back source resets during handshake
        send_value(32'hBBBB_000B, 800, "pre_repeated_source_reset");
        @(negedge s_clk);
        s_reset = 1'b1;
        repeat (2) @(negedge s_clk);
        s_reset = 1'b0;
        @(negedge s_clk);
        s_reset = 1'b1;
        repeat (1) @(negedge s_clk);
        s_reset = 1'b0;
        wait_s_ready(1200, "repeated_source_reset");
        send_value(32'hCCCC_000C, 1200, "post_repeated_source_reset");

        // Overlapping source+destination reset.
        @(negedge s_clk);
        s_reset = 1'b1;
        d_reset = 1'b1;
        repeat (3) @(negedge d_clk);
        d_reset = 1'b0;
        repeat (2) @(negedge s_clk);
        s_reset = 1'b0;
        wait_s_ready(1200, "overlap_reset");
        send_value(32'hDDDD_000D, 1200, "post_overlap_reset");

        // ------------------------------------------------------------------
        // Randomized resets with live statistics-style stream (s_valid=1,
        // s_data changing every source clock).  The d-side monitor checks
        // every d_data change was an accepted whole word or RESET_VALUE.
        // ------------------------------------------------------------------
        fork
            begin : random_source
                int unsigned lfsr;
                int cycle;
                int s_rst_left;
                lfsr = seed ^ 32'h9E37_79B9;
                s_rst_left = 0;
                for (cycle = 0; cycle < random_cycles; cycle++) begin
                    @(negedge s_clk);
                    lfsr = (lfsr >> 1) ^ (-(lfsr & 32'd1) & 32'h8020_0003);
                    val = 32'hC0DE_0000 | ({16'd0, cycle[15:0]} ^ {16'd0, lfsr[15:0]});
                    s_data = val;
                    s_valid = (lfsr[3:0] != 4'h0); // mostly valid, some bubbles
                    if (s_rst_left > 0) begin
                        s_reset = 1'b1;
                        s_rst_left--;
                    end else begin
                        s_reset = 1'b0;
                        if ((lfsr[7:0] < 8'd10)) begin
                            s_reset = 1'b1;
                            s_rst_left = int'(lfsr[10:8]) & 3;
                        end
                    end
                end
                @(negedge s_clk);
                s_reset = 1'b0;
                s_valid = 1'b0;
            end
            begin : random_dest
                int unsigned lfsr;
                int cycle;
                int d_rst_left;
                lfsr = (seed ^ 32'h5BD1_E995) | 32'd1;
                d_rst_left = 0;
                for (cycle = 0; cycle < random_cycles; cycle++) begin
                    @(negedge d_clk);
                    lfsr = (lfsr >> 1) ^ (-(lfsr & 32'd1) & 32'h8020_0003);
                    if (d_rst_left > 0) begin
                        d_reset = 1'b1;
                        d_rst_left--;
                    end else begin
                        d_reset = 1'b0;
                        if (lfsr[7:0] < 8'd8) begin
                            d_reset = 1'b1;
                            d_rst_left = int'(lfsr[9:8]) & 1;
                        end
                    end
                end
                @(negedge d_clk);
                d_reset = 1'b0;
            end
        join

        // Liveness after random stress: no resets, accept final value.
        s_reset = 1'b0;
        d_reset = 1'b0;
        accept_only(32'hF00D_F00D, 2000, "post_random_accept");
        wait_d_value(32'hF00D_F00D, 2000, "post_random_deliver");
        wait_s_ready(2000, "post_random_ready");

        $display("ETH_CDC_TB accepts=%0d errors=%0d", accepts, errors);
        if (errors != 0)
            $fatal(1, "ETH_CDC_TB FAILED with %0d error(s)", errors);
        $display("ETH_CDC_TB ALL PASSED");
        $finish;
    end

    initial begin
        #2_000_000_000; // 200 us simulation guard
        $fatal(1, "ETH_CDC_TB timeout");
    end
endmodule
