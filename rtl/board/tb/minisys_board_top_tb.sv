`timescale 1ns/1ps

// Board-level Verilator self-check for the real production rtl/board/minisys_board_top.sv.
// Vendor IP blocks (clk_wiz, MIG, VIO, JTAG-AXI), ODDR and the NaxRiscv SoC core
// are test-only stubs in board_ip_stubs.sv.  minisys_soc_top, spi_autoboot_a7,
// lan8720a_init and eth_mdio are compiled from the real RTL.  The PHY startup
// counters are preloaded by the testbench only to shorten simulation; the
// production state machine and parameters are unchanged.
module minisys_board_top_tb;
    // -------------------------------------------------------------------------
    // Clocks and board pins
    // -------------------------------------------------------------------------
    logic sys_clk_100m = 1'b0;
    always #5 sys_clk_100m = ~sys_clk_100m; // 100 MHz Y18

    logic        btn_p20 = 1'b0;
    logic [23:0] sw = 24'd0;
    wire  [23:0] led;
    logic        uart_rxd = 1'b1;
    wire         uart_txd;

    wire qspi_cs_n, qspi_mosi, qspi_wp_n, qspi_hold_n;
    logic qspi_miso = 1'b1; // absent/floating flash reads 0xFF

    wire eth_refclk, eth_mdc, eth_tx_en;
    wire [1:0] eth_txd;
    tri1 eth_mdio;
    logic eth_crs_dv = 1'b0, eth_rx_er = 1'b0;
    logic [1:0] eth_rxd = 2'b00;

    wire [14:0] ddr3_addr;
    wire [2:0]  ddr3_ba;
    wire        ddr3_cas_n, ddr3_ras_n, ddr3_reset_n, ddr3_we_n;
    wire [0:0]  ddr3_ck_n, ddr3_ck_p, ddr3_cke, ddr3_cs_n, ddr3_odt;
    tri  [15:0] ddr3_dq;
    tri  [1:0]  ddr3_dqs_n, ddr3_dqs_p;
    wire [1:0]  ddr3_dm;

    minisys_board_top dut (
        .sys_clk_100m (sys_clk_100m),
        .btn_p20      (btn_p20),
        .sw           (sw),
        .led          (led),
        .uart_rxd     (uart_rxd),
        .uart_txd     (uart_txd),
        .qspi_cs_n    (qspi_cs_n),
        .qspi_mosi    (qspi_mosi),
        .qspi_miso    (qspi_miso),
        .qspi_wp_n    (qspi_wp_n),
        .qspi_hold_n  (qspi_hold_n),
        .eth_refclk   (eth_refclk),
        .eth_mdc      (eth_mdc),
        .eth_tx_en    (eth_tx_en),
        .eth_txd      (eth_txd),
        .eth_mdio     (eth_mdio),
        .eth_crs_dv   (eth_crs_dv),
        .eth_rx_er    (eth_rx_er),
        .eth_rxd      (eth_rxd),
        .ddr3_addr    (ddr3_addr),
        .ddr3_ba      (ddr3_ba),
        .ddr3_cas_n   (ddr3_cas_n),
        .ddr3_ck_n    (ddr3_ck_n),
        .ddr3_ck_p    (ddr3_ck_p),
        .ddr3_cke     (ddr3_cke),
        .ddr3_ras_n   (ddr3_ras_n),
        .ddr3_reset_n (ddr3_reset_n),
        .ddr3_we_n    (ddr3_we_n),
        .ddr3_dq      (ddr3_dq),
        .ddr3_dqs_n   (ddr3_dqs_n),
        .ddr3_dqs_p   (ddr3_dqs_p),
        .ddr3_cs_n    (ddr3_cs_n),
        .ddr3_dm      (ddr3_dm),
        .ddr3_odt     (ddr3_odt)
    );

    // -------------------------------------------------------------------------
    // Independent clock generation (stub clk_wiz / MIG ui_clk)
    // -------------------------------------------------------------------------
    integer cpu_phase_ps;
    logic cpu_clk_en = 1'b1;

    initial begin
        if (!$value$plusargs("CPU_PHASE_PS=%d", cpu_phase_ps)) cpu_phase_ps = 3700;
        #0.0;
        forever #2.578125 dut.u_clk_wiz.c1_i = ~dut.u_clk_wiz.c1_i; // 193.939 MHz MIG system
    end
    initial begin
        #0.7;
        forever #2.5 dut.u_clk_wiz.c5_i = ~dut.u_clk_wiz.c5_i; // 200 MHz MIG IDELAYCTRL ref
    end
    initial begin
        #1.1;
        forever #5.0 dut.u_clk_wiz.c2_i = ~dut.u_clk_wiz.c2_i; // 100 MHz debug
    end
    initial begin
        #2.3;
        forever #10.0 dut.u_clk_wiz.c3_i = ~dut.u_clk_wiz.c3_i; // 50 MHz eth
    end
    initial begin
        #12.5;
        forever #10.0 dut.u_clk_wiz.c4_i = ~dut.u_clk_wiz.c4_i; // 50 MHz 225 deg
    end
    initial begin
        #(cpu_phase_ps / 1000.0);
        forever begin
            #5.5; // 90.909 MHz MIG UI (11 ns)
            if (cpu_clk_en) dut.u_mig_ddr3.ui_clk_i = ~dut.u_mig_ddr3.ui_clk_i;
        end
    end

    // -------------------------------------------------------------------------
    // Test-only MDIO PHY slave (LAN8720A ID 0007:C0F1, BMCR reset value 3100)
    // -------------------------------------------------------------------------
    logic phy_low = 1'b0;
    assign eth_mdio = phy_low ? 1'b0 : 1'bz;

    logic [6:0]  phy_ones = 7'd0;
    logic        phy_in_frame = 1'b0;
    logic [5:0]  phy_next_idx = 6'd0; // next frame bit index (32..63)
    logic [1:0]  phy_op = 2'b00;
    logic [4:0]  phy_addr = 5'd0, phy_reg = 5'd0;

    function automatic logic [15:0] phy_read_data(input logic [4:0] r);
        case (r)
            5'd0:    phy_read_data = 16'h3100;
            5'd2:    phy_read_data = 16'h0007;
            5'd3:    phy_read_data = 16'hC0F1;
            default: phy_read_data = 16'h0000;
        endcase
    endfunction

    wire [15:0] phy_rdata = phy_read_data(phy_reg);

    // Sample master-driven header bits on MDC rising edges; drive read TA/data
    // on the preceding falling edge so the master samples stable data.
    always @(posedge eth_mdc) begin
        if (dut.cpu_reset) begin
            phy_ones <= 7'd0;
            phy_in_frame <= 1'b0;
            phy_next_idx <= 6'd0;
            phy_op <= 2'b00;
            phy_addr <= 5'd0;
            phy_reg <= 5'd0;
        end else if (!phy_in_frame) begin
            if (eth_mdio === 1'b1) begin
                if (phy_ones != 7'd127) phy_ones <= phy_ones + 7'd1;
            end else if (phy_ones >= 7'd32) begin
                phy_in_frame <= 1'b1;
                phy_next_idx <= 6'd33;
                phy_ones <= 7'd0;
                phy_op <= 2'b00;
                phy_addr <= 5'd0;
                phy_reg <= 5'd0;
            end else begin
                phy_ones <= 7'd0;
            end
        end else begin
            case (phy_next_idx)
                6'd34: phy_op[1] <= eth_mdio;
                6'd35: phy_op[0] <= eth_mdio;
                6'd36, 6'd37, 6'd38, 6'd39, 6'd40:
                       phy_addr <= {phy_addr[3:0], eth_mdio};
                6'd41, 6'd42, 6'd43, 6'd44, 6'd45:
                       phy_reg <= {phy_reg[3:0], eth_mdio};
                default: ;
            endcase
            if (phy_next_idx == 6'd63) begin
                phy_in_frame <= 1'b0;
                phy_next_idx <= 6'd0;
            end else begin
                phy_next_idx <= phy_next_idx + 6'd1;
            end
        end
    end

    always @(negedge eth_mdc) begin
        if (dut.cpu_reset || !phy_in_frame) begin
            phy_low <= 1'b0;
        end else if (phy_op == 2'b10) begin
            if (phy_next_idx == 6'd47)
                phy_low <= 1'b1; // read TA0 = 0
            else if (phy_next_idx >= 6'd48 && phy_next_idx <= 6'd63)
                phy_low <= ~phy_rdata[15 - (phy_next_idx - 6'd48)];
            else
                phy_low <= 1'b0;
        end else begin
            phy_low <= 1'b0;
        end
    end

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------
    int failures = 0;
    int checks = 0;

    task automatic check(input logic cond, input string msg);
        checks++;
        if (!cond) begin
            failures++;
            $display("FAIL: %s (t=%0t)", msg, $time);
        end
    endtask

    task automatic wait_cpu(input int n);
        repeat (n) @(posedge dut.u_mig_ddr3.ui_clk_i);
    endtask

    task automatic wait_dbg(input int n);
        repeat (n) @(posedge dut.u_clk_wiz.c2_i);
    endtask

    task automatic vio_write(input logic [2:0] value);
        @(negedge dut.u_clk_wiz.c2_i);
        dut.u_boot_vio.probe_out0_i = value;
        @(posedge dut.u_clk_wiz.c2_i);
    endtask

    function automatic logic [31:0] status_word();
        status_word = dut.u_boot_vio.probe_in0;
    endfunction

    task automatic wait_status(input logic [31:0] mask, input logic [31:0] value,
                               input int max_dbg, input string msg);
        int i;
        for (i = 0; i < max_dbg; i++) begin
            @(posedge dut.u_clk_wiz.c2_i);
            if ((status_word() & mask) == value) return;
        end
        failures++;
        $display("FAIL: timeout waiting %s, status=%08h mask=%08h exp=%08h (t=%0t)",
                 msg, status_word(), mask, value, $time);
    endtask

    task automatic wait_phy_done(input int max_cpu, input string msg);
        int i;
        for (i = 0; i < max_cpu; i++) begin
            @(posedge dut.u_mig_ddr3.ui_clk_i);
            // Test-only simulation acceleration: jump the real production
            // lan8720a_init startup counters near their terminal value.
            if (dut.u_phy_init.state == 3'd0 && dut.u_phy_init.count < 26'd49_999_990)
                dut.u_phy_init.count = 26'd49_999_990;
            if (dut.u_phy_init.state == 3'd4 && dut.u_phy_init.count < 26'd4_999_990)
                dut.u_phy_init.count = 26'd4_999_990;
            if (dut.u_phy_init.busy && dut.u_phy_init.master.div_cnt < 8'd199)
                dut.u_phy_init.master.div_cnt = 8'd199;
            if (dut.phy_done) return;
        end
        failures++;
        $display("FAIL: timeout waiting %s (t=%0t) phy state=%0d cnt=%0d op=%0d id=%b ok=%b done=%b busy=%b mdc=%b mdio=%b",
                 msg, $time, dut.u_phy_init.state, dut.u_phy_init.count, dut.u_phy_init.op,
                 dut.u_phy_init.identified, dut.u_phy_init.reset_ok, dut.phy_done,
                 dut.u_phy_init.busy, eth_mdc, eth_mdio);
    endtask

    task automatic release_board_reset();
        // Model MIG lock/calibration completing after reset.
        dut.u_clk_wiz.locked_i = 1'b1;
        dut.u_mig_ddr3.mmcm_locked_i = 1'b1;
        dut.u_mig_ddr3.ui_rst_i = 1'b0;
        dut.u_mig_ddr3.calib_i = 1'b1;
    endtask

    task automatic do_board_reset(input logic [23:0] sw_val,
                                  input logic [2:0] vio_val,
                                  input logic [23:0] led_val);
        // Assert both asynchronous sources briefly, then release all together.
        btn_p20 = 1'b1;
        dut.u_clk_wiz.locked_i = 1'b0;
        dut.u_mig_ddr3.mmcm_locked_i = 1'b0;
        dut.u_mig_ddr3.ui_rst_i = 1'b1;
        dut.u_mig_ddr3.calib_i = 1'b0;
        sw = sw_val;
        vio_write(vio_val);
        dut.u_soc_top.u_soc.led_i = led_val;
        wait_cpu(6);
        btn_p20 = 1'b0;
        release_board_reset();
        wait_cpu(4);
        // wait for reset release and control settle
        wait_cpu(12);
        wait_phy_done(20000, "PHY init done");
        wait_cpu(12);
    endtask

    // -------------------------------------------------------------------------
    // Main test sequence
    // -------------------------------------------------------------------------
    int i;
    int edge_count;
    logic [31:0] st;
    logic [23:0] pat_a, pat_b;
    int torn;

    initial begin
        // Default stub state
        dut.u_clk_wiz.locked_i = 1'b0;
        dut.u_mig_ddr3.mmcm_locked_i = 1'b0;
        dut.u_mig_ddr3.ui_rst_i = 1'b1;
        dut.u_mig_ddr3.calib_i = 1'b0;
        dut.u_boot_vio.probe_out0_i = 3'b000;
        dut.u_soc_top.u_soc.led_i = 24'hA5_5A3C;
        wait_cpu(4);

        $display("INFO: phase offset %0d ps", cpu_phase_ps);

        // =====================================================================
        // T1: power-on auto boot, status bit positions, PHY clock continuity
        // =====================================================================
        $display("T1: auto boot and status bit mapping");
        // Check async reset assertion before release
        check(dut.cpu_reset === 1'b1, "reset asserted while locked=0");
        check(dut.soc_hold === 1'b1, "SoC held in reset while locked=0");
        check(dut.eth_refclk !== 1'bx, "eth_refclk driven during reset");
        edge_count = 0;
        fork
            begin
                repeat (20) @(posedge dut.u_clk_wiz.c3_i) edge_count++;
            end
            begin
                // count eth_refclk edges over the same window
                repeat (20) @(posedge eth_refclk) ;
            end
        join_any
        disable fork;
        check(edge_count >= 15, "eth_clk keeps running through reset");

        release_board_reset();
        wait_cpu(12);
        wait_phy_done(20000, "PHY init in auto boot");
        wait_cpu(12);

        check(dut.jtag_mode === 1'b0, "auto mode jtag_mode=0");
        check(dut.jtag_bus_own === 1'b0, "auto mode JTAG bus not owned");
        check(dut.soc_hold === 1'b0, "auto mode SoC reset released");
        check(dut.u_soc_top.jtag_override === 1'b0, "auto mode jtag_override=0");
        check(dut.u_soc_top.reset === 1'b0, "auto mode SoC top reset low");
        check(dut.u_soc_top.u_autoboot.overridden === 1'b0, "auto boot not overridden");
        check(dut.u_soc_top.eth_async_reset === 1'b0, "auto RUN releases ETH async reset");

        // Let the absent-flash SPI read finish so the boot status LED is stable.
        i = 0;
        while (dut.u_soc_top.autoboot_busy && i < 40000) begin
            @(posedge dut.u_mig_ddr3.ui_clk_i);
            i++;
        end
        wait_cpu(12);
        wait_dbg(30);
        // expected status low byte: phy_ok/phy_id/phy_done + locked + calib
        wait_status(32'h0000_00FF, 32'h0000_00E3, 60, "auto status bit mapping");
        st = status_word();
        check(st[31:8] == dut.led, "status[31:8] = LED");
        check(st[7] == 1'b1, "status[7] = phy_ok");
        check(st[6] == 1'b1, "status[6] = phy_id");
        check(st[5] == 1'b1, "status[5] = phy_done");
        check(st[4] == 1'b0, "status[4] = jtag_mode");
        check(st[3] == 1'b0, "status[3] = jtag_bus_own");
        check(st[2] == 1'b0, "status[2] = cpu_reset");
        check(st[1] == 1'b1, "status[1] = mig_mmcm_locked");
        check(st[0] == 1'b1, "status[0] = ddr_calib_done");

        // =====================================================================
        // T2: status observable latency
        // =====================================================================
        $display("T2: status observable latency");
        @(negedge dut.u_mig_ddr3.ui_clk_i);
        dut.u_mig_ddr3.calib_i = 1'b0;
        i = 0;
        while (status_word()[0] != 1'b0 && i < 60) begin
            @(posedge dut.u_clk_wiz.c2_i);
            i++;
        end
        check(i < 30, "status calib=0 observable within bounded latency");
        @(negedge dut.u_mig_ddr3.ui_clk_i);
        dut.u_mig_ddr3.calib_i = 1'b1;
        i = 0;
        while (status_word()[0] != 1'b1 && i < 60) begin
            @(posedge dut.u_clk_wiz.c2_i);
            i++;
        end
        check(i < 30, "status calib=1 observable within bounded latency");
        $display("INFO: status update latency ~ %0d debug clocks", i);

        // =====================================================================
        // T3: async assert / sync release, button/VIO overlap, lock loss,
        //     stopped cpu_clk (no reset-release loop)
        // =====================================================================
        $display("T3: reset overlap, lock loss, stopped clock");
        // Assert button while running
        btn_p20 = 1'b1;
        #1;
        check(dut.cpu_reset === 1'b1, "button asserts cpu_reset asynchronously");
        check(dut.soc_hold === 1'b1, "button asserts soc_hold");
        check(dut.u_soc_top.eth_async_reset === 1'b1, "reset asserts ETH async reset");
        // PHY clock continues through reset
        edge_count = 0;
        fork
            begin
                repeat (10) @(posedge eth_refclk) edge_count++;
            end
            begin
                repeat (10) @(posedge dut.u_clk_wiz.c3_i) ;
            end
        join_any
        disable fork;
        check(edge_count >= 8, "eth_refclk continues during button reset");

        // Overlap VIO reset while button held
        vio_write(3'b100);
        wait_cpu(8);
        btn_p20 = 1'b0;
        wait_cpu(10);
        check(dut.cpu_reset === 1'b1, "reset stays asserted while VIO reset overlaps");
        // Release VIO reset; measure sync release 4 cpu_clk edges
        vio_write(3'b000);
        release_board_reset();
        i = 0;
        while (dut.cpu_reset === 1'b1 && i < 20) begin
            @(posedge dut.u_mig_ddr3.ui_clk_i);
            i++;
        end
        check(i >= 4 && i <= 6, "reset releases after ~4 cpu_clk edges");
        wait_cpu(12);
        wait_phy_done(20000, "PHY init after overlap reset");

        // Lock loss (MIG mmcm_locked and clk_locked)
        dut.u_mig_ddr3.mmcm_locked_i = 1'b0;
        #1;
        check(dut.cpu_reset === 1'b1, "MIG lock loss asserts cpu_reset");
        wait_cpu(4);
        dut.u_mig_ddr3.mmcm_locked_i = 1'b1;
        wait_cpu(10);
        check(dut.cpu_reset === 1'b0, "cpu_reset releases after MIG relock");

        dut.u_clk_wiz.locked_i = 1'b0;
        #1;
        check(dut.cpu_reset === 1'b1, "clk_wiz lock loss asserts cpu_reset");
        wait_cpu(4);
        dut.u_clk_wiz.locked_i = 1'b1;
        wait_cpu(10);
        check(dut.cpu_reset === 1'b0, "cpu_reset releases after clk_wiz relock");

        // Stop cpu_clk while reset asserted; reset must stay asserted and
        // release only after clock resumes (no clock-dependent reset loop).
        btn_p20 = 1'b1;
        #1;
        check(dut.cpu_reset === 1'b1, "reset asserted before stopping cpu_clk");
        cpu_clk_en = 1'b0;
        #200;
        check(dut.cpu_reset === 1'b1, "reset remains asserted while cpu_clk stopped");
        check(dut.u_soc_top.eth_async_reset === 1'b1, "ETH reset asserts without cpu_clk");
        btn_p20 = 1'b0;
        #100;
        check(dut.cpu_reset === 1'b1, "reset cannot release while cpu_clk stopped");
        cpu_clk_en = 1'b1;
        wait_cpu(10);
        check(dut.cpu_reset === 1'b0, "reset releases after cpu_clk resumes");
        wait_cpu(12);
        wait_phy_done(20000, "PHY init after stopped clock");

        // =====================================================================
        // T4: manual SW0/SW2 JTAG load, GO bounce, ownership, re-enter load
        // =====================================================================
        $display("T4: manual JTAG load/run and GO behavior");
        do_board_reset(24'h000001, 3'b000, 24'h11_22_33); // SW0=1, SW2=0
        check(dut.jtag_mode === 1'b1, "manual reset samples SW0=1");
        check(dut.jtag_bus_own === 1'b1, "manual mode owns DDR");
        check(dut.soc_hold === 1'b1, "manual mode holds SoC reset");
        check(dut.u_soc_top.jtag_override === 1'b1, "manual mode jtag_override=1");
        check(dut.u_soc_top.eth_async_reset === 1'b1, "manual LOAD holds ETH reset");
        wait_status(32'h0000_00FF, {24'h0, 8'hFB}, 60, "manual LOAD status low bits");
        check(status_word()[4] == 1'b1 && status_word()[3] == 1'b1,
              "manual LOAD status jtag_mode/jtag_bus_own");

        // Drive both masters; verify MIG sees JTAG while in LOAD
        dut.u_jtag_axi.awvalid_i = 1'b1;
        dut.u_jtag_axi.awaddr_i  = 32'h1234_5678;
        dut.u_jtag_axi.awid_i    = 1'b1;
        dut.u_soc_top.u_soc.cpu_awvalid_i = 1'b1;
        dut.u_soc_top.u_soc.cpu_awaddr_i  = 29'h0AAA_AAAA;
        dut.u_soc_top.u_soc.cpu_awid_i    = 3'b101;
        wait_cpu(2);
        check(dut.u_mig_ddr3.s_axi_awvalid === 1'b1, "LOAD: MIG awvalid active");
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h1234_5678, "LOAD: MIG sees JTAG addr");
        check(dut.u_mig_ddr3.s_axi_awid === 3'b001, "LOAD: MIG sees JTAG id");

        // GO short glitches/bounce must not release or change ownership
        for (i = 0; i < 6; i++) begin
            @(negedge dut.u_mig_ddr3.ui_clk_i);
            sw[2] = 1'b1;
            wait_cpu(1 + (i % 2));
            @(negedge dut.u_mig_ddr3.ui_clk_i);
            sw[2] = 1'b0;
            wait_cpu(2);
        end
        check(dut.jtag_bus_own === 1'b1, "GO bounce keeps JTAG ownership");
        check(dut.released === 1'b0, "GO bounce does not release");
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h1234_5678, "GO bounce keeps JTAG addr");

        // Stable GO low (already) then stable high releases after filter
        @(negedge dut.u_mig_ddr3.ui_clk_i);
        sw[2] = 1'b1;
        wait_cpu(12);
        check(dut.jtag_bus_own === 1'b0, "stable GO releases JTAG ownership");
        check(dut.soc_hold === 1'b0, "stable GO releases SoC reset");
        check(dut.u_soc_top.jtag_override === 1'b1, "jtag_override stays latched");
        check(dut.u_soc_top.eth_async_reset === 1'b0, "manual RUN releases ETH reset");
        wait_status(32'h0000_0030, 32'h0000_0030, 80, "RUN status after JTAG release");
        // Wait for autoboot override to release SoC CPU and MIG to see SoC master
        wait_cpu(12);
        check(dut.u_soc_top.cpu_released === 1'b1, "JTAG override releases SoC CPU");
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h0AAA_AAAA, "RUN: MIG sees SoC addr");
        check(dut.u_mig_ddr3.s_axi_awid === 3'b101, "RUN: MIG sees SoC id");

        // GO bounce after release must not re-enter load or steal DDR
        for (i = 0; i < 8; i++) begin
            @(negedge dut.u_mig_ddr3.ui_clk_i);
            sw[2] = ~sw[2];
            wait_cpu(1 + (i % 3));
        end
        check(dut.jtag_bus_own === 1'b0, "post-release GO bounce keeps SoC ownership");
        check(dut.soc_hold === 1'b0, "post-release GO bounce keeps SoC out of reset");
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h0AAA_AAAA, "post-release MIG still SoC");

        // Multi-bit status snapshot test in RUN mode (LED = stub soc_led)
        pat_a = 24'h12_34_56;
        pat_b = 24'hED_CB_A9;
        torn = 0;
        @(negedge dut.u_mig_ddr3.ui_clk_i);
        dut.u_soc_top.u_soc.led_i = pat_b;
        dut.u_phy_init.identified = 1'b0;
        wait_dbg(30);
        wait_status(32'hFFFF_FF40, {24'hED_CB_A9, 8'h00}, 60, "status initial pattern");
        fork
            begin
                for (i = 0; i < 120; i++) begin
                    @(negedge dut.u_mig_ddr3.ui_clk_i);
                    if (i[0]) begin
                        dut.u_soc_top.u_soc.led_i = pat_a;
                        dut.u_phy_init.identified = 1'b1;
                    end else begin
                        dut.u_soc_top.u_soc.led_i = pat_b;
                        dut.u_phy_init.identified = 1'b0;
                    end
                end
            end
            begin
                repeat (220) begin
                    @(posedge dut.u_clk_wiz.c2_i);
                    st = status_word();
                    if (!((st[31:8] == pat_a && st[6] == 1'b1) ||
                          (st[31:8] == pat_b && st[6] == 1'b0)))
                        torn++;
                end
            end
        join
        check(torn == 0, "status snapshot never torn between LED and phy_id");
        @(negedge dut.u_mig_ddr3.ui_clk_i);
        dut.u_soc_top.u_soc.led_i = 24'h44_55_66;
        dut.u_phy_init.identified = 1'b1;
        wait_dbg(30);
        wait_status(32'hFFFF_FF00, {24'h44_55_66, 8'h00}, 60, "status LED restored");

        // Reset re-enters load mode (SW0=1, SW2=0)
        do_board_reset(24'h000001, 3'b000, 24'h44_55_66);
        check(dut.jtag_bus_own === 1'b1, "reset re-enters JTAG LOAD");
        check(dut.jtag_mode === 1'b1, "reset re-samples JTAG mode");

        // GO stuck high at reset must not mis-release; requires low then high
        do_board_reset(24'h000005, 3'b000, 24'h77_88_99); // SW0=1, SW2=1
        check(dut.jtag_mode === 1'b1, "GO-high reset still samples JTAG mode");
        check(dut.jtag_bus_own === 1'b1, "GO-high reset stays in LOAD");
        wait_cpu(30);
        check(dut.jtag_bus_own === 1'b1 && dut.released === 1'b0,
              "GO stuck high at reset does not release");
        sw[2] = 1'b0;
        wait_cpu(10);
        check(dut.jtag_bus_own === 1'b1, "GO low arms without releasing");
        sw[2] = 1'b1;
        wait_cpu(12);
        check(dut.jtag_bus_own === 1'b0, "GO low->high releases");

        // =====================================================================
        // T5: VIO 5 -> 1 -> 3 JTAG flow
        // =====================================================================
        $display("T5: VIO 5->1->3 JTAG flow");
        // Return to auto boot state, then use VIO flow like jtag_load_ddr.tcl
        do_board_reset(24'h000000, 3'b000, 24'h00_00_01);
        check(dut.jtag_mode === 1'b0 && dut.jtag_bus_own === 1'b0, "auto baseline before VIO");
        wait_status(32'h0000_00FF, {24'h0, 8'hE3}, 60, "auto baseline status");

        // VIO 5: system reset + JTAG boot, GO low. Model MIG losing lock/calib.
        dut.u_clk_wiz.locked_i = 1'b1;
        dut.u_mig_ddr3.mmcm_locked_i = 1'b0;
        dut.u_mig_ddr3.ui_rst_i = 1'b1;
        dut.u_mig_ddr3.calib_i = 1'b0;
        vio_write(3'b101);
        #1;
        check(dut.cpu_reset === 1'b1, "VIO 5 asserts system reset");
        check(dut.u_mig_ddr3.sys_rst === 1'b1, "VIO 5 resets MIG");
        wait_cpu(8);
        // VIO 1: release system reset, keep JTAG boot, GO low
        dut.u_mig_ddr3.mmcm_locked_i = 1'b1;
        dut.u_mig_ddr3.ui_rst_i = 1'b0;
        dut.u_mig_ddr3.calib_i = 1'b1;
        vio_write(3'b001);
        wait_cpu(20);
        wait_phy_done(20000, "PHY init in VIO flow");
        wait_cpu(12);
        check(dut.jtag_mode === 1'b1, "VIO flow latches JTAG mode");
        check(dut.jtag_bus_own === 1'b1, "VIO flow enters LOAD");
        check(dut.soc_hold === 1'b1, "VIO flow holds SoC reset in LOAD");
        check(dut.u_soc_top.eth_async_reset === 1'b1, "VIO LOAD holds ETH reset");
        wait_status(32'h0000_003F, 32'h0000_003B, 80, "VIO 1 status low6=0x3b");

        // VIO 3: GO high, keep JTAG boot
        dut.u_jtag_axi.awvalid_i = 1'b1;
        dut.u_jtag_axi.awaddr_i  = 32'h0000_1000;
        dut.u_jtag_axi.awid_i    = 1'b0;
        dut.u_soc_top.u_soc.cpu_awvalid_i = 1'b1;
        dut.u_soc_top.u_soc.cpu_awaddr_i  = 29'h0000_2000;
        dut.u_soc_top.u_soc.cpu_awid_i    = 3'b010;
        wait_cpu(2);
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h0000_1000, "VIO LOAD JTAG owns MIG");
        vio_write(3'b011);
        wait_cpu(16);
        check(dut.jtag_bus_own === 1'b0, "VIO 3 releases JTAG ownership");
        check(dut.soc_hold === 1'b0, "VIO 3 releases SoC reset");
        check(dut.jtag_mode === 1'b1, "VIO 3 keeps jtag_mode latched");
        check(dut.u_soc_top.eth_async_reset === 1'b0, "VIO RUN releases ETH reset");
        wait_status(32'h0000_003F, 32'h0000_0033, 80, "VIO 3 status low6=0x33");
        wait_cpu(12);
        check(dut.u_mig_ddr3.s_axi_awaddr === 29'h0000_2000, "VIO RUN SoC owns MIG");

        // VIO GO bounce after release must not re-enter LOAD
        for (i = 0; i < 8; i++) begin
            vio_write(i[0] ? 3'b011 : 3'b001);
            wait_dbg(1);
        end
        vio_write(3'b001);
        wait_cpu(8);
        check(dut.jtag_bus_own === 1'b0 && dut.soc_hold === 1'b0,
              "VIO GO bounce after release does not re-enter LOAD");

        // =====================================================================
        // T6: VIO reset release while debug clock continues; status during reset
        // =====================================================================
        $display("T6: status during VIO reset and debug clock continuity");
        dut.u_mig_ddr3.mmcm_locked_i = 1'b0;
        dut.u_mig_ddr3.ui_rst_i = 1'b1;
        dut.u_mig_ddr3.calib_i = 1'b0;
        vio_write(3'b100);
        wait_dbg(10);
        check(dut.cpu_reset === 1'b1, "VIO reset holds cpu_reset");
        check(dut.u_soc_top.eth_async_reset === 1'b1, "VIO reset asserts ETH reset");
        wait_status(32'h0000_0004, 32'h0000_0004, 80, "status reports cpu_reset=1");
        // VIO writes still work while MIG is reset because debug_clk is free-running
        dut.u_mig_ddr3.mmcm_locked_i = 1'b1;
        dut.u_mig_ddr3.ui_rst_i = 1'b0;
        dut.u_mig_ddr3.calib_i = 1'b1;
        vio_write(3'b000);
        wait_cpu(16);
        check(dut.cpu_reset === 1'b0, "VIO reset release restores cpu_reset");
        wait_status(32'h0000_0004, 32'h0000_0000, 80, "status reports cpu_reset=0");

        // ---------------------------------------------------------------------
        $display("CHECK SUMMARY: %0d checks, %0d failures", checks, failures);
        if (failures != 0) $fatal(1, "minisys_board_top_tb FAILED");
        $display("PASS: minisys_board_top_tb");
        $finish;
    end

    initial #2000000 $fatal(1, "minisys_board_top_tb timeout");
endmodule
