`timescale 1ps/1ps

// Auto-failing regression for the Ethernet configuration/statistics CDC paths.
// Reproduces reset and speed corner cases and
// covers reset-during-handshake, update-during-reset, same-config reset, short
// and repeated reset pulses, long PHY reset, one-shot event non-replay, and
// reverse statistics mailbox recovery.
module eth_minisys_cdc_tb;
    int cpu_half_ps = 5500;  // 90.909 MHz default
    int eth_half_ps = 10000; // 50 MHz default
    int cpu_phase_ps = 0;
    int eth_phase_ps = 0;

    logic cpu_clk = 1'b0;
    logic eth_clk = 1'b0;
    initial begin
        void'($value$plusargs("CPU_HALF_PS=%d", cpu_half_ps));
        void'($value$plusargs("ETH_HALF_PS=%d", eth_half_ps));
        void'($value$plusargs("CPU_PHASE_PS=%d", cpu_phase_ps));
        void'($value$plusargs("ETH_PHASE_PS=%d", eth_phase_ps));
        if (cpu_phase_ps > 0) #(cpu_phase_ps);
        forever #(cpu_half_ps) cpu_clk = ~cpu_clk;
    end
    initial begin
        #1;
        if (eth_phase_ps > 0) #(eth_phase_ps);
        forever #(eth_half_ps) eth_clk = ~eth_clk;
    end

    logic        cpu_reset, eth_async_reset;
    logic        mmio_valid, mmio_write;
    logic [15:0] mmio_addr;
    logic [63:0] mmio_wdata, mmio_rdata;
    logic [7:0]  mmio_wmask;
    logic        mmio_rvalid, irq;
    logic        rmii_tx_en;
    logic [1:0]  rmii_txd;
    logic        mdc, mdio_o, mdio_t, mdio_i;

    // RMII 100M loopback for the statistics traffic test
    eth_minisys_top #(.MDIO_CLK_DIV(2)) dut (
        .cpu_clk         (cpu_clk),
        .cpu_reset       (cpu_reset),
        .mmio_valid      (mmio_valid),
        .mmio_write      (mmio_write),
        .mmio_addr       (mmio_addr),
        .mmio_wdata      (mmio_wdata),
        .mmio_wmask      (mmio_wmask),
        .mmio_rdata      (mmio_rdata),
        .mmio_rvalid     (mmio_rvalid),
        .irq             (irq),
        .eth_clk         (eth_clk),
        .eth_async_reset (eth_async_reset),
        .rmii_tx_en      (rmii_tx_en),
        .rmii_txd        (rmii_txd),
        .rmii_crs_dv     (rmii_tx_en),
        .rmii_rxd        (rmii_txd),
        .rmii_rx_er      (1'b0),
        .mdc             (mdc),
        .mdio_o          (mdio_o),
        .mdio_t          (mdio_t),
        .mdio_i          (mdio_i)
    );

    int errors = 0;
    int checks = 0;

    task automatic idle_bus;
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
        mmio_addr  = 16'd0;
        mmio_wdata = 64'd0;
        mmio_wmask = 8'd0;
    endtask

    task automatic mmio_wr32(input logic [15:0] addr, input logic [31:0] data);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b1;
        mmio_addr  = addr;
        mmio_wdata = addr[2] ? {data, 32'd0} : {32'd0, data};
        mmio_wmask = addr[2] ? 8'hF0 : 8'h0F;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
    endtask

    task automatic mmio_wr64(input logic [15:0] addr, input logic [63:0] data, input logic [7:0] mask);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b1;
        mmio_addr  = addr;
        mmio_wdata = data;
        mmio_wmask = mask;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
    endtask

    task automatic mmio_rd32(input logic [15:0] addr, output logic [31:0] data);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b0;
        mmio_addr  = addr;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        data = addr[2] ? mmio_rdata[63:32] : mmio_rdata[31:0];
    endtask

    task automatic hard_reset;
        idle_bus();
        cpu_reset       = 1'b1;
        eth_async_reset = 1'b1;
        repeat (8) @(negedge cpu_clk);
        repeat (4) @(negedge eth_clk);
        cpu_reset       = 1'b0;
        eth_async_reset = 1'b0;
        // Let the reset-time configuration transfer finish before the test
        // starts driving its own handshake/reset timing.
        for (int n = 0; n < 4000; n++) begin
            @(posedge cpu_clk);
            if (dut.cfg_eth == dut.cfg_cpu && !dut.cfg_dirty && dut.cfg_cdc_ready)
                break;
        end
    endtask

    task automatic check_cfg(input string tag, input int max_cycles);
        int n = 0;
        while (n < max_cycles && !(dut.cfg_eth == dut.cfg_cpu && !dut.cfg_dirty && dut.cfg_cdc_ready)) begin
            @(posedge cpu_clk);
            n++;
        end
        checks++;
        if (!(dut.cfg_eth == dut.cfg_cpu && !dut.cfg_dirty && dut.cfg_cdc_ready)) begin
            errors++;
            $display("FAIL [%s] cfg_cpu=%h cfg_eth=%h dirty=%b ready=%b req=%b ack=%b (after %0d cycles)",
                     tag, dut.cfg_cpu, dut.cfg_eth, dut.cfg_dirty, dut.cfg_cdc_ready,
                     dut.u_cfg_cdc.req, dut.u_cfg_cdc.ack, n);
        end else begin
            $display("PASS [%s] cfg_eth=%h", tag, dut.cfg_eth);
        end
    endtask

    task automatic soft_reset_pulse(input int hold_cycles);
        mmio_wr32(16'h0000, 32'h0000_0001);
        repeat (hold_cycles) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0000);
    endtask

    // Assert ETH reset immediately after an eth_clk edge and update MAC_LO
    // directly on the next CPU edge.  Used to hit the req=ack=1 reset state.
    task automatic reset_race_write(input logic [31:0] mac);
        @(posedge eth_clk);
        #100;
        eth_async_reset = 1'b1;
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b1;
        mmio_addr  = 16'h0010;
        mmio_wdata = {32'd0, mac};
        mmio_wmask = 8'h0F;
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
        repeat (24) @(negedge cpu_clk);
        eth_async_reset = 1'b0;
    endtask

    task automatic send_loopback_frame(input int len, input logic [7:0] seed);
        logic [63:0] w;
        int words = (len + 7) / 8;
        for (int i = 0; i < words; i++) begin
            for (int b = 0; b < 8; b++) begin
                int idx = i * 8 + b;
                if (idx < 6)        w[b*8 +: 8] = 8'hFF;
                else if (idx < 12)  w[b*8 +: 8] = 8'(idx + 8'h40);
                else                w[b*8 +: 8] = 8'(seed + idx);
            end
            if (i == 0) begin
                mmio_wr64(16'h1000, w, 8'h0F);
                mmio_wr64(16'h1000, w, 8'hF0);
            end else begin
                mmio_wr64(16'h1000 + 16'(i * 8), w, 8'hFF);
            end
        end
        mmio_wr32(16'h0018, {18'd0, len[13:0]});
        mmio_wr32(16'h0020, 32'd1);
    endtask

    logic [31:0] rd;

    initial begin
        idle_bus();
        cpu_reset       = 1'b1;
        eth_async_reset = 1'b1;
        mdio_i          = 1'b1;

        // ------------------------------------------------------------------
        // 1. Reference reset_tb sequence (auto-fail instead of print FAIL)
        // ------------------------------------------------------------------
        hard_reset();
        check_cfg("reset_default", 4000);
        mmio_wr32(16'h0010, 32'h4646_4602);
        check_cfg("reset_mac_write", 4000);
        soft_reset_pulse(64);
        check_cfg("reset_after_soft_reset", 4000);

        // ------------------------------------------------------------------
        // 2. Reference speed_tb sequence (10M select then CTRL 5 -> 4)
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'h4646_4602);
        mmio_wr32(16'h0014, 32'h0000_0200);
        check_cfg("speed_mac_write", 4000);
        mmio_wr32(16'h0000, 32'h0000_0004);
        check_cfg("speed_select_10m", 4000);
        mmio_wr32(16'h0000, 32'h0000_0005);
        repeat (64) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0004);
        check_cfg("speed_after_soft_reset", 4000);

        // ------------------------------------------------------------------
        // 3. Reset asserted immediately followed by a CSR update
        //    (hits req=ack=1 idle parity on the original toggle mailbox)
        // ------------------------------------------------------------------
        hard_reset();
        check_cfg("parity1_default", 4000);
        @(negedge cpu_clk);
        eth_async_reset = 1'b1;
        mmio_wr32(16'h0010, 32'hA1B2_C3D4);
        repeat (20) @(negedge cpu_clk);
        eth_async_reset = 1'b0;
        check_cfg("parity1_update_during_reset", 4000);

        // ------------------------------------------------------------------
        // 3b. Explicit req=ack=1 reset state: the original toggle mailbox sits
        //     at req=ack=1 on odd transfer counts; the four-phase mailbox is
        //     held at req=ack=1 while waiting for ack_sync deassertion.
        // ------------------------------------------------------------------
        hard_reset();
        begin : parity_eq1
            automatic int n = 0;
            if (dut.u_cfg_cdc.req === 1'b1 && dut.u_cfg_cdc.ack === 1'b1) begin
                reset_race_write(32'h5A5A_A5A5);
            end else begin
                mmio_wr32(16'h0010, 32'h0F0F_F0F0);
                while (n < 200 && !(dut.u_cfg_cdc.req === 1'b1 && dut.u_cfg_cdc.ack === 1'b1)) begin
                    @(posedge cpu_clk);
                    n++;
                end
                if (n >= 200) begin
                    errors++;
                    $display("FAIL [parity_eq1_not_reached]");
                end
                reset_race_write(32'h5A5A_A5A5);
            end
        end
        check_cfg("parity_eq1_reset_update", 4000);

        // ------------------------------------------------------------------
        // 4. Soft reset in the middle of a config handshake
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'h1122_3344);
        mmio_wr32(16'h0014, 32'h0000_5566);
        mmio_wr32(16'h0000, 32'h0000_0001);
        repeat (2) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0000);
        check_cfg("mid_handshake_soft_reset", 4000);

        // ------------------------------------------------------------------
        // 5. Same config reset (no CSR rewrite after reset)
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'h0BAD_F00D);
        check_cfg("same_config_pre", 4000);
        soft_reset_pulse(16);
        check_cfg("same_config_reset", 4000);

        // ------------------------------------------------------------------
        // 6. One-cycle soft reset pulse
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0014, 32'h0000_7788);
        check_cfg("short_pulse_pre", 4000);
        mmio_wr32(16'h0000, 32'h0000_0001);
        mmio_wr32(16'h0000, 32'h0000_0000);
        check_cfg("short_pulse_soft_reset", 4000);

        // ------------------------------------------------------------------
        // 7. Very short asynchronous PHY reset pulse (stretched by eth_rst_sync)
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'hCAFE_BABE);
        check_cfg("short_async_pre", 4000);
        #2000;
        eth_async_reset = 1'b1;
        #2000;
        eth_async_reset = 1'b0;
        check_cfg("short_async_reset", 4000);

        // ------------------------------------------------------------------
        // 8. Consecutive resets with updates between them
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'h0102_0304);
        check_cfg("consecutive_pre", 4000);
        soft_reset_pulse(2);
        mmio_wr32(16'h0014, 32'h0000_090A);
        soft_reset_pulse(1);
        mmio_wr32(16'h0000, 32'h0000_0004);
        soft_reset_pulse(3);
        mmio_wr32(16'h0010, 32'h5566_7788);
        check_cfg("consecutive_final", 6000);

        // ------------------------------------------------------------------
        // 9. Long PHY power-up reset with CSR updates while held
        // ------------------------------------------------------------------
        hard_reset();
        @(negedge cpu_clk);
        eth_async_reset = 1'b1;
        repeat (4) @(negedge cpu_clk);
        mmio_wr32(16'h0010, 32'hDEAD_BEEF);
        mmio_wr32(16'h0014, 32'h0000_1234);
        repeat (200) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0004);
        repeat (2000) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0005);
        repeat (20) @(negedge cpu_clk);
        mmio_wr32(16'h0000, 32'h0000_0004);
        repeat (20) @(negedge cpu_clk);
        eth_async_reset = 1'b0;
        check_cfg("long_phy_reset", 6000);

        // ------------------------------------------------------------------
        // 10. One-shot clear/restart events must not be replayed on recovery
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0010, 32'h1357_2468);
        check_cfg("oneshot_pre", 4000);
        // Deliver both one-shot bits, then clear them and let them settle
        mmio_wr32(16'h0000, 32'h0000_0030);
        check_cfg("oneshot_set", 4000);
        if (dut.cfg_eth[52:51] !== 2'b11) begin
            errors++;
            $display("FAIL [oneshot_set_bits] cfg_eth=%h", dut.cfg_eth);
        end
        mmio_wr32(16'h0000, 32'h0000_0000);
        check_cfg("oneshot_clear", 4000);
        if (dut.cfg_eth[52:51] !== 2'b00) begin
            errors++;
            $display("FAIL [oneshot_clear_bits] cfg_eth=%h", dut.cfg_eth);
        end
        // Reset after the one-shot bits were cleared: the live config must be
        // restored, and the old event bits must never come back.
        soft_reset_pulse(8);
        begin : watch_no_oneshot
            bit saw_event;
            saw_event = 1'b0;
            fork
                begin
                    for (int i = 0; i < 4000; i++) begin
                        @(posedge cpu_clk);
                        if (dut.cfg_eth[52:51] !== 2'b00) saw_event = 1'b1;
                    end
                end
                begin
                    // Main monitor thread ends once config settles
                    check_cfg("oneshot_no_replay", 4000);
                end
            join_any
            disable fork;
            if (saw_event) begin
                errors++;
                $display("FAIL [oneshot_no_replay_stale_event] cfg_eth=%h", dut.cfg_eth);
            end
        end
        // Clear one-shot bits while a reset is already active
        mmio_wr32(16'h0000, 32'h0000_0030);
        check_cfg("oneshot_set2", 4000);
        @(negedge cpu_clk);
        eth_async_reset = 1'b1;
        mmio_wr32(16'h0000, 32'h0000_0000);
        repeat (16) @(negedge cpu_clk);
        eth_async_reset = 1'b0;
        check_cfg("oneshot_clear_during_reset", 5000);
        if (dut.cfg_eth[52:51] !== 2'b00) begin
            errors++;
            $display("FAIL [oneshot_clear_during_reset_bits] cfg_eth=%h", dut.cfg_eth);
        end

        // ------------------------------------------------------------------
        // 11. Reverse statistics mailbox: fresh snapshot after ETH reset
        // ------------------------------------------------------------------
        hard_reset();
        mmio_wr32(16'h0000, 32'h0000_0002); // promisc, 100M
        check_cfg("stats_pre", 4000);
        send_loopback_frame(64, 8'h5A);
        begin : wait_tx1
            automatic int n = 0;
            rd = 32'd0;
            while (n < 4000 && rd < 32'd1) begin
                mmio_rd32(16'h0040, rd);
                n++;
            end
            if (rd < 32'd1) begin
                errors++;
                $display("FAIL [stats_tx_before_reset] STAT_TX_FRAMES=%0d after %0d polls", rd, n);
            end else begin
                $display("PASS [stats_tx_before_reset] STAT_TX_FRAMES=%0d", rd);
            end
        end
        soft_reset_pulse(16);
        check_cfg("stats_after_reset_cfg", 4000);
        // Fresh stats snapshot must not retain the pre-reset frame count
        begin : wait_stats_zero
            automatic int n = 0;
            automatic bit bad;
            bad = 1'b1;
            for (n = 0; n < 2000; n++) begin
                mmio_rd32(16'h0040, rd);
                if (rd == 32'd0) begin
                    bad = 1'b0;
                    break;
                end
                repeat (2) @(posedge cpu_clk);
            end
            if (bad) begin
                errors++;
                $display("FAIL [stats_fresh_zero] STAT_TX_FRAMES=%0d after reset", rd);
            end else begin
                $display("PASS [stats_fresh_zero]");
            end
        end
        send_loopback_frame(64, 8'hA5);
        begin : wait_tx_after
            automatic int n = 0;
            rd = 32'd0;
            while (n < 4000 && rd != 32'd1) begin
                mmio_rd32(16'h0040, rd);
                n++;
            end
            if (rd != 32'd1) begin
                errors++;
                $display("FAIL [stats_tx_after_reset] STAT_TX_FRAMES=%0d after %0d polls", rd, n);
            end else begin
                $display("PASS [stats_tx_after_reset] STAT_TX_FRAMES=%0d", rd);
            end
        end

        $display("ETH_MINISYS_CDC_TB checks=%0d errors=%0d", checks, errors);
        if (errors != 0)
            $fatal(1, "ETH_MINISYS_CDC_TB FAILED with %0d error(s)", errors);
        $display("ETH_MINISYS_CDC_TB ALL PASSED");
        $finish;
    end

    initial begin
        #5_000_000_000; // 5 ms simulation guard
        $fatal(1, "ETH_MINISYS_CDC_TB timeout");
    end
endmodule
