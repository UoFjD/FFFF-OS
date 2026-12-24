`timescale 1ps/1ps

// Randomized dual-clock queue harness.  The writer and reader run in their
// respective clock domains; a shared expected ring stores a snapshot of the
// modeled slot bytes at publish time.  Resets are applied to the DUT and the
// model counters in each domain; block-RAM contents are intentionally not
// reset, matching eth_packet_queue_mtu1500.
module eth_queue_harness #(
    parameter int META_WIDTH = 16,
    parameter bit WITH_BYTE_ENABLE = 1'b0,
    parameter int ID = 0
) (
    input  logic        wr_clk,
    input  logic        rd_clk,
    input  logic        wr_reset,
    input  logic        rd_reset,
    input  logic        wr_enable,
    input  logic        rd_enable,
    input  logic [31:0] seed_in,
    output logic [31:0] errors_out,
    output logic [31:0] pushes_out,
    output logic [31:0] pops_out,
    output logic        available_out
);
    logic        wr, push;
    logic [7:0]  wr_mask, wr_addr;
    logic [63:0] wr_data;
    logic [META_WIDTH-1:0] wr_meta;
    logic        space;
    logic [3:0]  wr_free;

    logic        rd, pop;
    logic [7:0]  rd_addr;
    logic [63:0] rd_data;
    logic [META_WIDTH-1:0] rd_meta;
    logic        available;
    logic [3:0]  rd_count;

    eth_packet_queue_mtu1500 #(
        .META_WIDTH       (META_WIDTH),
        .REGISTER_SPACE   (1'b1),
        .WITH_BYTE_ENABLE (WITH_BYTE_ENABLE)
    ) u_q (
        .wr_clk    (wr_clk),
        .wr_reset  (wr_reset),
        .wr        (wr),
        .wr_mask   (wr_mask),
        .push      (push),
        .wr_addr   (wr_addr),
        .wr_data   (wr_data),
        .wr_meta   (wr_meta),
        .space     (space),
        .wr_free   (wr_free),
        .rd_clk    (rd_clk),
        .rd_reset  (rd_reset),
        .rd        (rd),
        .pop       (pop),
        .rd_addr   (rd_addr),
        .rd_data   (rd_data),
        .rd_meta   (rd_meta),
        .available (available),
        .rd_count  (rd_count)
    );

    assign available_out = available;

    int errors = 0;
    int push_count = 0;
    int pop_count = 0;
    assign errors_out = errors;
    assign pushes_out = push_count;
    assign pops_out = pop_count;

    int exp_wr = 0;
    int exp_rd = 0;
    logic [META_WIDTH-1:0] exp_meta [0:15];
    int exp_words [0:15];
    byte unsigned exp_bytes [0:15][0:2047];
    byte unsigned exp_tail [0:15][0:7];

    byte unsigned ram_model [0:16383];
    bit occupied [0:7];
    int slot_m = 0;
    int rslot_m = 0;
    int partial_writes = 0;
    int full_stalls = 0;
    int wrap_count = 0;
    int meta_checks = 0;

    function automatic logic [31:0] lfsr_next(input logic [31:0] x);
        return (x >> 1) ^ (x[0] ? 32'h8020_0003 : 32'h0000_0000);
    endfunction

    initial begin : ram_init
        for (int i = 0; i < 16384; i++) ram_model[i] = 8'h00;
        for (int i = 0; i < 16; i++) begin
            exp_meta[i]  = '0;
            exp_words[i] = 0;
        end
        for (int i = 0; i < 8; i++) occupied[i] = 1'b0;
    end

    // ---------------------------------------------------------------------
    // Writer domain
    // ---------------------------------------------------------------------
    initial begin : writer_proc
        int action;       // 0 none, 1 write, 2 push
        int wstate;       // 0 idle, 1 frame in progress
        int words, widx, writes_left;
        int gap;
        int frame_cnt;
        logic [31:0] lfsr;
        logic [META_WIDTH-1:0] fmeta;
        logic [63:0] a_wdata;
        logic [7:0]  a_mask;
        logic [7:0]  a_addr;
        logic [META_WIDTH-1:0] a_meta;
        logic [31:0] tmp;

        wr = 0; push = 0; wr_mask = 0; wr_addr = 0; wr_data = 0; wr_meta = '0;
        action = 0; wstate = 0; words = 0; widx = 0; writes_left = 0;
        gap = 0; frame_cnt = 0;
        lfsr = seed_in ^ (32'h1357_9BDF + ID * 32'h9E37_79B9);
        if (lfsr == 0) lfsr = 32'h1;

        forever begin
            @(negedge wr_clk);
            wr = 0; push = 0; wr_mask = 0; wr_addr = 0; wr_data = 0; wr_meta = '0;
            if (!wr_reset && wr_enable) begin
                if (action == 0) begin
                    if (gap > 0) begin
                        gap--;
                    end else begin
                        if (wstate == 0 && !space && wr_enable) begin
                            full_stalls++;
                        end
                        if (wstate == 0 && space) begin
                            frame_cnt++;
                            if ((frame_cnt % 47) == 0) words = 256;
                            else begin
                                tmp = lfsr_next(lfsr);
                                lfsr = tmp;
                                words = 1 + int'(tmp[3:0]);
                            end
                            widx = 0;
                            tmp = lfsr_next(lfsr);
                            lfsr = tmp;
                            writes_left = (WITH_BYTE_ENABLE && (tmp[1:0] == 2'b00)) ? 2 : 1;
                            fmeta = META_WIDTH'(lfsr);
                            wstate = 1;
                        end
                        if (wstate == 1) begin
                            if (widx < words) begin
                                tmp = lfsr_next(lfsr);
                                lfsr = tmp;
                                a_wdata = {lfsr, lfsr ^ 32'hA5A5_5A5A};
                                tmp = lfsr_next(lfsr);
                                lfsr = tmp;
                                if (WITH_BYTE_ENABLE) begin
                                    a_mask = (tmp[7:0] == 8'h00) ? 8'h01 : tmp[7:0];
                                end else begin
                                    a_mask = 8'hFF;
                                end
                                a_addr = widx[7:0];
                                a_meta = fmeta;
                                wr = 1;
                                wr_addr = a_addr;
                                wr_data = a_wdata;
                                wr_mask = a_mask;
                                wr_meta = a_meta;
                                action = 1;
                            end else begin
                                a_meta = fmeta;
                                wr_meta = a_meta;
                                push = 1;
                                action = 2;
                            end
                        end
                    end
                end
            end
            @(posedge wr_clk);
            if (wr_reset) begin
                slot_m = 0;
                for (int i = 0; i < 8; i++) occupied[i] = 1'b0;
                exp_wr = 0;
                action = 0;
                wstate = 0;
                words = 0;
                widx = 0;
                writes_left = 0;
                gap = 0;
            end else begin
                // Compare our model pointer with the DUT pre-edge pointer
                if (u_q.wptr[2:0] !== slot_m[2:0]) begin
                    errors++;
                    $display("FAIL [q%0d wr_slot_mismatch] model=%0d dut=%0d t=%0t",
                             ID, slot_m, u_q.wptr[2:0], $time);
                end
                if (action == 1) begin
                    if (occupied[slot_m]) begin
                        errors++;
                        $display("FAIL [q%0d write_occupied_slot] slot=%0d t=%0t", ID, slot_m, $time);
                    end
                    if (WITH_BYTE_ENABLE && (wr_mask != 8'hFF))
                        partial_writes++;
                    for (int b = 0; b < 8; b++) begin
                        if (!WITH_BYTE_ENABLE || wr_mask[b])
                            ram_model[slot_m * 2048 + int'(wr_addr) * 8 + b] = wr_data[8*b +: 8];
                    end
                    if (writes_left > 1) begin
                        writes_left--;
                    end else begin
                        widx++;
                        tmp = lfsr_next(lfsr);
                        lfsr = tmp;
                        writes_left = (WITH_BYTE_ENABLE && (tmp[1:0] == 2'b00)) ? 2 : 1;
                    end
                    action = 0;
                end else if (action == 2) begin
                    if (!space) begin
                        errors++;
                        $display("FAIL [q%0d push_without_space] t=%0t", ID, $time);
                    end else begin
                        automatic int idx = exp_wr & 15;
                        exp_meta[idx] = wr_meta;
                        exp_words[idx] = words;
                        for (int i = 0; i < words * 8; i++)
                            exp_bytes[idx][i] = ram_model[slot_m * 2048 + i];
                        if (words < 256) begin
                            for (int b = 0; b < 8; b++)
                                exp_tail[idx][b] = ram_model[slot_m * 2048 + 255 * 8 + b];
                        end
                        occupied[slot_m] = 1'b1;
                        if (slot_m == 7) wrap_count++;
                        exp_wr++;
                        push_count++;
                        slot_m = (slot_m + 1) & 7;
                        tmp = lfsr_next(lfsr);
                        lfsr = tmp;
                        gap = int'(tmp[1:0]);
                        wstate = 0;
                        widx = 0;
                        action = 0;
                    end
                end
            end
        end
    end

    // ---------------------------------------------------------------------
    // Reader domain
    // ---------------------------------------------------------------------
    initial begin : reader_proc
        int rstate;        // 0 idle, 1 reading data
        int exp_idx;
        int rw_words;
        int total_reads;
        int read_idx;
        int issued_addr;
        logic rd_pending;
        logic pop_pending;
        int idle_delay;
        logic [31:0] lfsr;
        logic [31:0] tmp;
        logic [7:0] exp_byte;
        logic bad;

        rd = 0; pop = 0; rd_addr = 0;
        rstate = 0; exp_idx = 0; rw_words = 0; total_reads = 0; read_idx = 0;
        issued_addr = 0; rd_pending = 0; pop_pending = 0; idle_delay = 0;
        lfsr = seed_in ^ (32'h2468_ACE0 + ID * 32'h85EB_CA6B);
        if (lfsr == 0) lfsr = 32'h1;

        forever begin
            @(negedge rd_clk);
            rd = 0; pop = 0; rd_addr = 0;
            if (rd_reset) begin
                exp_rd = 0;
                rslot_m = 0;
                rstate = 0;
                rd_pending = 0;
                pop_pending = 0;
                idle_delay = 0;
            end else begin
                if (pop_pending) begin
                    // The pop pulse was sampled by the DUT on the preceding posedge.
                    occupied[rslot_m] = 1'b0;
                    exp_rd++;
                    pop_count++;
                    rslot_m = (rslot_m + 1) & 7;
                    pop_pending = 0;
                end
                if (u_q.rptr[2:0] !== rslot_m[2:0]) begin
                    errors++;
                    $display("FAIL [q%0d rd_slot_mismatch] model=%0d dut=%0d t=%0t",
                             ID, rslot_m, u_q.rptr[2:0], $time);
                end
                if (rd_pending) begin
                    bad = 1'b0;
                    for (int b = 0; b < 8; b++) begin
                        if (issued_addr < rw_words)
                            exp_byte = exp_bytes[exp_idx][issued_addr * 8 + b];
                        else
                            exp_byte = exp_tail[exp_idx][b];
                        if (rd_data[8*b +: 8] !== exp_byte) bad = 1'b1;
                    end
                    if (bad) begin
                        errors++;
                        $display("FAIL [q%0d read_data] frame=%0d addr=%0d got=%h t=%0t",
                                 ID, exp_idx, issued_addr, rd_data, $time);
                    end
                    rd_pending = 0;
                    if (read_idx + 1 < total_reads) begin
                        read_idx++;
                        issued_addr = (read_idx < rw_words) ? read_idx : 255;
                        rd = 1;
                        rd_addr = issued_addr[7:0];
                        rd_pending = 1;
                    end else begin
                        if (!available) begin
                            errors++;
                            $display("FAIL [q%0d pop_without_available] t=%0t", ID, $time);
                        end else begin
                            pop = 1;
                            pop_pending = 1;
                            rstate = 0;
                        end
                    end
                end
                if (!rd_pending && !pop_pending && rstate == 0) begin
                    if (rd_enable && available) begin
                        if (idle_delay > 0) begin
                            idle_delay--;
                        end else begin
                            tmp = lfsr_next(lfsr);
                            lfsr = tmp;
                            // Occasionally delay one head frame to exercise
                            // full/empty transitions and backpressure.
                            if (tmp[1:0] == 2'b00) begin
                                idle_delay = int'(tmp[4:2]);
                            end else if (exp_rd >= exp_wr) begin
                                errors++;
                                $display("FAIL [q%0d phantom_available] exp_rd=%0d exp_wr=%0d t=%0t",
                                         ID, exp_rd, exp_wr, $time);
                            end else begin
                                exp_idx = exp_rd & 15;
                                meta_checks++;
                                if (rd_meta !== exp_meta[exp_idx]) begin
                                    errors++;
                                    $display("FAIL [q%0d read_meta] got=%h exp=%h t=%0t",
                                             ID, rd_meta, exp_meta[exp_idx], $time);
                                end
                                rw_words = exp_words[exp_idx];
                                total_reads = rw_words + ((rw_words < 256) ? 1 : 0);
                                read_idx = 0;
                                issued_addr = 0;
                                rd = 1;
                                rd_addr = 8'd0;
                                rd_pending = 1;
                                rstate = 1;
                            end
                        end
                    end
                end
            end
        end
    end
endmodule

module eth_queue_cdc_tb;
    int cpu_half_ps = 5500;
    int eth_half_ps = 10000;
    int cpu_phase_ps = 0;
    int eth_phase_ps = 0;
    int seed = 32'h4242_1234;
    int phase_cycles = 2500;

    logic cpu_clk = 1'b0;
    logic eth_clk = 1'b0;
    initial begin
        void'($value$plusargs("CPU_HALF_PS=%d", cpu_half_ps));
        void'($value$plusargs("ETH_HALF_PS=%d", eth_half_ps));
        void'($value$plusargs("CPU_PHASE_PS=%d", cpu_phase_ps));
        void'($value$plusargs("ETH_PHASE_PS=%d", eth_phase_ps));
        void'($value$plusargs("SEED=%d", seed));
        void'($value$plusargs("PHASE_CYCLES=%d", phase_cycles));
        if (cpu_phase_ps > 0) #(cpu_phase_ps);
        forever #(cpu_half_ps) cpu_clk = ~cpu_clk;
    end
    initial begin
        #1;
        if (eth_phase_ps > 0) #(eth_phase_ps);
        forever #(eth_half_ps) eth_clk = ~eth_clk;
    end

    logic cpu_reset = 1'b1;
    logic eth_reset = 1'b1;
    logic tx_wr_en = 1'b0, tx_rd_en = 1'b0;
    logic rx_wr_en = 1'b0, rx_rd_en = 1'b0;

    logic [31:0] tx_errors, tx_pushes, tx_pops;
    logic [31:0] rx_errors, rx_pushes, rx_pops;
    logic tx_available, rx_available;

    eth_queue_harness #(
        .META_WIDTH(62),
        .WITH_BYTE_ENABLE(1'b1),
        .ID(0)
    ) u_tx (
        .wr_clk        (cpu_clk),
        .rd_clk        (eth_clk),
        .wr_reset      (cpu_reset),
        .rd_reset      (eth_reset),
        .wr_enable     (tx_wr_en),
        .rd_enable     (tx_rd_en),
        .seed_in       (seed),
        .errors_out    (tx_errors),
        .pushes_out    (tx_pushes),
        .pops_out      (tx_pops),
        .available_out (tx_available)
    );

    eth_queue_harness #(
        .META_WIDTH(16),
        .WITH_BYTE_ENABLE(1'b0),
        .ID(1)
    ) u_rx (
        .wr_clk        (eth_clk),
        .rd_clk        (cpu_clk),
        .wr_reset      (eth_reset),
        .rd_reset      (cpu_reset),
        .wr_enable     (rx_wr_en),
        .rd_enable     (rx_rd_en),
        .seed_in       (seed ^ 32'h0102_0304),
        .errors_out    (rx_errors),
        .pushes_out    (rx_pushes),
        .pops_out      (rx_pops),
        .available_out (rx_available)
    );

    int errors = 0;

    task automatic set_enables(input logic all_en);
        tx_wr_en = all_en; tx_rd_en = all_en;
        rx_wr_en = all_en; rx_rd_en = all_en;
    endtask

    task automatic both_cycles(input int n);
        fork
            begin repeat (n) @(posedge cpu_clk); end
            begin repeat (n) @(posedge eth_clk); end
        join
    endtask

    task automatic assert_both_resets;
        fork
            begin @(negedge cpu_clk); cpu_reset = 1'b1; end
            begin @(negedge eth_clk); eth_reset = 1'b1; end
        join
        both_cycles(8);
    endtask

    task automatic release_cpu_reset;
        @(negedge cpu_clk);
        cpu_reset = 1'b0;
    endtask

    task automatic release_eth_reset;
        @(negedge eth_clk);
        eth_reset = 1'b0;
    endtask

    task automatic pause_and_reset;
        set_enables(1'b0);
        both_cycles(80);
        assert_both_resets();
    endtask

    initial begin
        // Initial reset and first random concurrent traffic phase.
        both_cycles(8);
        release_cpu_reset();
        release_eth_reset();
        both_cycles(8);
        set_enables(1'b1);
        both_cycles(phase_cycles);
        pause_and_reset();
        if (tx_pushes != 0 || rx_pushes != 0 || tx_pops != 0 || rx_pops != 0) begin
            // Counters are counts, not reset, so this is informational only.
        end

        // Release CPU side first: TX writer may fill the queue while its ETH
        // reader is still held in reset; RX reader sees empty until its writer
        // comes out of reset.
        tx_wr_en = 1'b1;
        rx_rd_en = 1'b1;
        release_cpu_reset();
        both_cycles(200);
        tx_rd_en = 1'b1;
        rx_wr_en = 1'b1;
        release_eth_reset();
        both_cycles(400);
        set_enables(1'b1);
        both_cycles(phase_cycles);
        pause_and_reset();

        // Release ETH side first: RX writer fills while its CPU reader is held
        // in reset; TX reader sees empty until its CPU writer is released.
        rx_wr_en = 1'b1;
        tx_rd_en = 1'b1;
        release_eth_reset();
        both_cycles(200);
        rx_rd_en = 1'b1;
        tx_wr_en = 1'b1;
        release_cpu_reset();
        both_cycles(400);
        set_enables(1'b1);
        both_cycles(phase_cycles);

        // Drain both queues with writers stopped.
        tx_wr_en = 1'b0;
        rx_wr_en = 1'b0;
        tx_rd_en = 1'b1;
        rx_rd_en = 1'b1;
        begin : drain
            int n;
            n = 0;
            while (n < 20000 && (tx_available || rx_available ||
                                 (u_tx.exp_wr != u_tx.exp_rd) ||
                                 (u_rx.exp_wr != u_rx.exp_rd))) begin
                @(posedge cpu_clk);
                n++;
            end
            if (n >= 20000) begin
                errors++;
                $display("FAIL [drain_timeout] tx_avail=%b rx_avail=%b tx_out=%0d rx_out=%0d",
                         tx_available, rx_available,
                         u_tx.exp_wr - u_tx.exp_rd, u_rx.exp_wr - u_rx.exp_rd);
            end
        end
        both_cycles(40);

        errors += int'(tx_errors) + int'(rx_errors);
        if (tx_pushes < 32 || rx_pushes < 32) begin
            errors++;
            $display("FAIL [insufficient_traffic] tx_pushes=%0d rx_pushes=%0d",
                     tx_pushes, rx_pushes);
        end
        $display("ETH_QUEUE_CDC_TB tx_push=%0d tx_pop=%0d rx_push=%0d rx_pop=%0d errors=%0d",
                 tx_pushes, tx_pops, rx_pushes, rx_pops, errors);
        $display("COVERAGE tx partial=%0d full_stall=%0d wrap=%0d meta=%0d | rx partial=%0d full_stall=%0d wrap=%0d meta=%0d",
                 u_tx.partial_writes, u_tx.full_stalls, u_tx.wrap_count, u_tx.meta_checks,
                 u_rx.partial_writes, u_rx.full_stalls, u_rx.wrap_count, u_rx.meta_checks);
        if (errors != 0)
            $fatal(1, "ETH_QUEUE_CDC_TB FAILED with %0d error(s)", errors);
        $display("ETH_QUEUE_CDC_TB ALL PASSED");
        $finish;
    end

    initial begin
        #10_000_000_000;
        $fatal(1, "ETH_QUEUE_CDC_TB timeout");
    end
endmodule
