`timescale 1ns/1ps

// Complete Board-Level Top Wrapper for EDK-A7-Minisys-IV3.2-100T (xc7a100tfgg484-1).
// The CPU, SPI loader, JTAG AXI and MIG slave share ui_clk (90.909 MHz).
// P20 active-high reset. Sample sw[0] at reset: 1 = load DDR via JTAG.
// Raise sw[2] after all debug transactions finish. Reset to re-enter load mode.
// VIO bits: [2] system reset, [1] run, [0] JTAG boot (ORed with switches).
module minisys_board_top #(
    parameter logic [23:0] TOC_FLASH_ADDR   = 24'h40_0000,
    parameter logic [24:0] FLASH_SIZE_BYTES = 25'h100_0000
) (
    input  logic        sys_clk_100m,   // Y18 100 MHz
    input  logic        btn_p20,        // P20 reset button
    input  logic [23:0] sw,             // 24 DIP switches
    output logic [23:0] led,            // 24 board LEDs

    input  logic        uart_rxd,       // Y19
    output logic        uart_txd,       // V18

    // QSPI Flash (Bank 14; CCLK via STARTUPE2 inside spi_autoboot_a7)
    output logic        qspi_cs_n,      // T19
    output logic        qspi_mosi,      // P22
    input  logic        qspi_miso,      // R22
    output logic        qspi_wp_n,      // P21
    output logic        qspi_hold_n,    // R21

    // Bank 16 IV3.2 LAN8720A, PHY address 1.
    output wire         eth_refclk, eth_mdc, eth_tx_en,
    output wire [1:0]   eth_txd,
    inout  wire         eth_mdio,
    input  wire         eth_crs_dv, eth_rx_er,
    input  wire [1:0]   eth_rxd,

    // 512 MiB x16 DDR3 pins (Banks 34 & 35)
    output logic [14:0] ddr3_addr,
    output logic [2:0]  ddr3_ba,
    output logic        ddr3_cas_n,
    output logic [0:0]  ddr3_ck_n,
    output logic [0:0]  ddr3_ck_p,
    output logic [0:0]  ddr3_cke,
    output logic        ddr3_ras_n,
    output logic        ddr3_reset_n,
    output logic        ddr3_we_n,
    inout  wire  [15:0] ddr3_dq,
    inout  wire  [1:0]  ddr3_dqs_n,
    inout  wire  [1:0]  ddr3_dqs_p,
    output logic [0:0]  ddr3_cs_n,
    output logic [1:0]  ddr3_dm,
    output logic [0:0]  ddr3_odt
);
    // -------------------------------------------------------------------------
    // 1. Clocks & Reset Tree
    // -------------------------------------------------------------------------
    wire cpu_clk, debug_clk, mig_sys_clk, mig_ref_clk, eth_clk, rx_clk, clk_locked;
    wire [2:0] debug_control;
    wire ext_rst_active = btn_p20 || debug_control[2];
    clk_wiz_minisys u_clk_wiz (
        .clk_in1(sys_clk_100m), .reset(1'b0), .locked(clk_locked),
        .clk_out1(mig_sys_clk), .clk_out2(debug_clk), .clk_out3(eth_clk), .clk_out4(rx_clk),
        .clk_out5(mig_ref_clk)
    );
    // PHY clock must keep running through a system reset.
    ODDR refout (.C(eth_clk), .CE(1'b1), .D1(1'b0), .D2(1'b1),
                 .Q(eth_refclk), .R(1'b0), .S(1'b0));
    // Capture 2.5 ns after the next forwarded rising edge (225 degrees).
    (* IOB = "TRUE" *) logic [3:0] rx_sample;
    always_ff @(posedge rx_clk) rx_sample <= {eth_rx_er, eth_crs_dv, eth_rxd};

    wire mig_ui_sync_rst;
    wire mig_mmcm_locked;
    wire ddr_calib_done;

    // Asynchronous assert, synchronous release in cpu_clk domain.  The reset
    // sources may overlap (button + VIO, lock loss during reset, etc.); release
    // requires every source inactive for four cpu_clk edges.  The release path
    // only uses cpu_clk, which is supplied by the MIG PLL after lock; it never
    // depends on a clock held in reset by this reset.
    (* ASYNC_REG = "TRUE" *) logic [3:0] cpu_rst_pipe;
    wire raw_sys_rst = ext_rst_active || !clk_locked || !mig_mmcm_locked || mig_ui_sync_rst;
    always_ff @(posedge cpu_clk or posedge raw_sys_rst) begin
        if (raw_sys_rst) cpu_rst_pipe <= 4'hF;
        else             cpu_rst_pipe <= {cpu_rst_pipe[2:0], 1'b0};
    end
    wire cpu_reset = cpu_rst_pipe[3];

    // Status handshake (declared here because the ack synchronizer shares the
    // false-pathed ctrl_meta vector).  status_ack lives in debug_clk domain.
    logic status_ack;

    // Separate first-stage synchronizers for external switches and VIO control.
    // No combinational logic is allowed before the first flop: SW and VIO are
    // merged only after the second stage, in the cpu_clk domain.
    //   [0] sw[0]       JTAG boot select
    //   [1] sw[2]       GO / release
    //   [2] VIO [0]     JTAG boot select
    //   [3] VIO [1]     GO / release
    //   [4] status_ack  debug -> cpu status handshake
    // The vector name keeps all first-stage flops under the existing board XDC
    // false-path pattern ctrl_meta_reg* (no XDC edits).
    (* ASYNC_REG = "TRUE" *) logic [4:0] ctrl_meta;
    (* ASYNC_REG = "TRUE" *) logic [4:0] ctrl_sync;
    wire jtag_boot_req = ctrl_sync[0] | ctrl_sync[2];
    wire go_req        = ctrl_sync[1] | ctrl_sync[3];

    // Control sequencing.  jtag_mode is sampled only after the synchronizers
    // have settled following reset release, then latched until the next reset.
    // GO must be stably low before it is armed and stably high before release;
    // a GO stuck high at reset or a short bounce cannot release JTAG ownership.
    // Once RUN is entered, GO transitions are ignored (one-way ownership).
    logic [3:0] go_hist;
    logic go_armed;
    logic jtag_mode, released;
    typedef enum logic [1:0] {CTRL_RESET, CTRL_SETTLE, CTRL_LOAD, CTRL_RUN} ctrl_state_t;
    ctrl_state_t ctrl_state;
    logic [2:0] ctrl_settle_cnt;
    wire go_stable_low  = ~|go_hist;
    wire go_stable_high =  &go_hist;
    wire jtag_bus_own   = jtag_mode && !released && !cpu_reset;
    wire soc_hold       = cpu_reset || (ctrl_state != CTRL_RUN);

    always_ff @(posedge cpu_clk) begin
        // First stage: direct sampling from each source domain.
        ctrl_meta[0] <= sw[0];
        ctrl_meta[1] <= sw[2];
        ctrl_meta[2] <= debug_control[0];
        ctrl_meta[3] <= debug_control[1];
        ctrl_meta[4] <= status_ack;
        // Second stage in cpu_clk, then merge the two domains in-domain.
        ctrl_sync <= ctrl_meta;
        go_hist <= {go_hist[2:0], go_req};

        if (cpu_reset) begin
            ctrl_state <= CTRL_RESET;
            ctrl_settle_cnt <= 3'd0;
            jtag_mode <= 1'b0;
            released <= 1'b0;
            go_armed <= 1'b0;
        end else case (ctrl_state)
            CTRL_RESET: begin
                ctrl_settle_cnt <= 3'd0;
                jtag_mode <= 1'b0;
                released <= 1'b0;
                go_armed <= 1'b0;
                ctrl_state <= CTRL_SETTLE;
            end
            CTRL_SETTLE: begin
                // Four additional cpu_clk edges after the 4-flop reset release
                // guarantee the 2-FF control synchronizers have settled before
                // latching the JTAG boot mode.
                if (ctrl_settle_cnt == 3'd3) begin
                    jtag_mode <= jtag_boot_req;
                    released <= 1'b0;
                    go_armed <= 1'b0;
                    ctrl_state <= jtag_boot_req ? CTRL_LOAD : CTRL_RUN;
                end else begin
                    ctrl_settle_cnt <= ctrl_settle_cnt + 3'd1;
                end
            end
            CTRL_LOAD: begin
                if (go_stable_low) go_armed <= 1'b1;
                if (go_armed && go_stable_high && ddr_calib_done) begin
                    released <= 1'b1;
                    ctrl_state <= CTRL_RUN;
                end
            end
            CTRL_RUN: begin
                // Ownership is one-way until the next reset; GO bounce or a
                // later switch change never re-enters load mode or steals DDR.
            end
            default: ctrl_state <= CTRL_RESET;
        endcase
    end

    wire phy_done, phy_id, phy_ok, init_mdc, init_low;
    lan8720a_init u_phy_init (
        .clk(cpu_clk), .reset(cpu_reset), .mdio_i(eth_mdio),
        .mdc(init_mdc), .mdio_low(init_low), .done(phy_done),
        .identified(phy_id), .reset_ok(phy_ok)
    );

    // VIO runs from a free-running clock even while MIG is held in reset.
    // Status is registered at the source in cpu_clk, then transferred as one
    // atomic snapshot with a request/acknowledge toggle handshake.  The payload
    // stays stable until the debug domain has captured it, so all 32 bits always
    // belong to the same cpu_clk sample.  status_sync keeps its name for the
    // JTAG probe (*status_sync*) and its bit positions are unchanged:
    //   [31:8] led[23:0], [7] phy_ok, [6] phy_id, [5] phy_done,
    //   [4] jtag_mode, [3] jtag_bus_own, [2] cpu_reset,
    //   [1] mig_mmcm_locked, [0] ddr_calib_done.
    wire [31:0] status_payload = {led, phy_ok, phy_id, phy_done, jtag_mode,
                                  jtag_bus_own, cpu_reset, mig_mmcm_locked, ddr_calib_done};
    logic [31:0] status_src;
    logic status_req;
    (* ASYNC_REG = "TRUE" *) logic [32:0] status_meta;
    (* ASYNC_REG = "TRUE" *) logic [32:0] status_meta_sync;
    logic [31:0] status_sync;
    logic [1:0] status_settle;

    always_ff @(posedge cpu_clk) begin
        if (status_req == ctrl_sync[4]) begin
            status_src <= status_payload;
            status_req <= ~status_req;
        end
    end
    always_ff @(posedge debug_clk) begin
        status_meta <= {status_req, status_src};
        status_meta_sync <= status_meta;
        if (status_ack == status_meta_sync[32]) begin
            status_settle <= 2'd0;
        end else if (status_settle == 2'd2) begin
            status_sync <= status_meta_sync[31:0];
            status_ack <= status_meta_sync[32];
            status_settle <= 2'd0;
        end else begin
            status_settle <= status_settle + 2'd1;
        end
    end
    boot_vio u_boot_vio (.clk(debug_clk), .probe_in0(status_sync), .probe_out0(debug_control));

    // 2. MinisysSoC Top (64K/16w NaxRiscv + spi_autoboot_a7 + UART + ETH)
    // -------------------------------------------------------------------------
    wire        soc_awvalid, soc_awready, soc_wvalid, soc_wready, soc_wlast;
    wire [28:0] soc_awaddr, soc_araddr;
    wire [2:0]  soc_awid, soc_bid, soc_arid, soc_rid;
    wire [7:0]  soc_awlen, soc_arlen, soc_wstrb;
    wire [2:0]  soc_awsize, soc_arsize;
    wire [1:0]  soc_awburst, soc_arburst, soc_bresp, soc_rresp;
    wire [0:0]  soc_awlock  = 1'b0;
    wire [0:0]  soc_arlock  = 1'b0;
    wire [3:0]  soc_awcache = 4'b0011;
    wire [3:0]  soc_arcache = 4'b0011;
    wire [2:0]  soc_awprot  = 3'b000;
    wire [2:0]  soc_arprot  = 3'b000;
    wire [3:0]  soc_awqos   = 4'b0000;
    wire [3:0]  soc_arqos   = 4'b0000;
    wire [63:0] soc_wdata, soc_rdata;
    wire        soc_bvalid, soc_bready, soc_arvalid, soc_arready, soc_rvalid, soc_rready, soc_rlast;

    wire        spi_sck_unused, spi_cs_n_i, spi_mosi_i, spi_wp_n_i, spi_hold_n_i, spi_oe_n_i;
    wire eth_mdio_o, eth_mdio_t, soc_mdc;

    minisys_soc_top #(
        .TOC_FLASH_ADDR   (TOC_FLASH_ADDR),
        .FLASH_SIZE_BYTES (FLASH_SIZE_BYTES),
        .USE_STARTUPE2    (1'b1)
    ) u_soc_top (
        .clk                  (cpu_clk),
        .reset                (soc_hold),
        .ddr_calib_done       (ddr_calib_done),
        .phy_status           ({phy_ok,phy_id,phy_done}),
        .jtag_override        (jtag_mode),
        .m_axi_ddr_awvalid    (soc_awvalid),
        .m_axi_ddr_awready    (soc_awready),
        .m_axi_ddr_awaddr     (soc_awaddr),
        .m_axi_ddr_awid       (soc_awid),
        .m_axi_ddr_awlen      (soc_awlen),
        .m_axi_ddr_awsize     (soc_awsize),
        .m_axi_ddr_awburst    (soc_awburst),
        .m_axi_ddr_wvalid     (soc_wvalid),
        .m_axi_ddr_wready     (soc_wready),
        .m_axi_ddr_wdata      (soc_wdata),
        .m_axi_ddr_wstrb      (soc_wstrb),
        .m_axi_ddr_wlast      (soc_wlast),
        .m_axi_ddr_bvalid     (soc_bvalid),
        .m_axi_ddr_bready     (soc_bready),
        .m_axi_ddr_bid        (soc_bid),
        .m_axi_ddr_bresp      (soc_bresp),
        .m_axi_ddr_arvalid    (soc_arvalid),
        .m_axi_ddr_arready    (soc_arready),
        .m_axi_ddr_araddr     (soc_araddr),
        .m_axi_ddr_arid       (soc_arid),
        .m_axi_ddr_arlen      (soc_arlen),
        .m_axi_ddr_arsize     (soc_arsize),
        .m_axi_ddr_arburst    (soc_arburst),
        .m_axi_ddr_rvalid     (soc_rvalid),
        .m_axi_ddr_rready     (soc_rready),
        .m_axi_ddr_rdata      (soc_rdata),
        .m_axi_ddr_rid        (soc_rid),
        .m_axi_ddr_rresp      (soc_rresp),
        .m_axi_ddr_rlast      (soc_rlast),

        .spi_sck_o            (spi_sck_unused),
        .spi_cs_n             (spi_cs_n_i),
        .spi_mosi             (spi_mosi_i),
        .spi_miso             (qspi_miso),
        .spi_wp_n             (spi_wp_n_i),
        .spi_hold_n           (spi_hold_n_i),
        .spi_oe_n             (spi_oe_n_i),

        .uart_txd             (uart_txd),
        .uart_rxd             (uart_rxd),
        .led                  (led),

        .eth_clk              (eth_clk),
        .eth_async_reset      (soc_hold || !phy_done),
        .rmii_tx_en           (eth_tx_en),
        .rmii_txd             (eth_txd),
        .rmii_crs_dv          (rx_sample[2]),
        .rmii_rxd             (rx_sample[1:0]),
        .rmii_rx_er           (rx_sample[3]),
        .mdc                  (soc_mdc),
        .mdio_o               (eth_mdio_o),
        .mdio_t               (eth_mdio_t),
        .mdio_i               (eth_mdio)
    );

    assign qspi_cs_n   = spi_oe_n_i ? 1'b1 : spi_cs_n_i;
    assign qspi_mosi   = spi_mosi_i;
    assign qspi_wp_n   = spi_wp_n_i;
    assign qspi_hold_n = spi_hold_n_i;
    assign eth_mdc = phy_done ? soc_mdc : init_mdc;
    assign eth_mdio = (phy_done ? (!eth_mdio_t && !eth_mdio_o) : init_low) ? 1'b0 : 1'bz;

    // -------------------------------------------------------------------------
    // 3. JTAG-to-AXI 64-bit Master (fast DDR3 loader when sw[0]=1 && sw[2]=0)
    // -------------------------------------------------------------------------
    wire        jtag_awvalid, jtag_awready, jtag_wvalid, jtag_wready, jtag_wlast;
    wire [31:0] jtag_awaddr, jtag_araddr;
    wire [0:0]  jtag_awid, jtag_bid, jtag_arid, jtag_rid;
    wire [7:0]  jtag_awlen, jtag_arlen, jtag_wstrb;
    wire [2:0]  jtag_awsize, jtag_arsize, jtag_awprot, jtag_arprot;
    wire [1:0]  jtag_awburst, jtag_arburst, jtag_bresp, jtag_rresp;
    wire [3:0]  jtag_awcache, jtag_arcache, jtag_awqos, jtag_arqos;
    wire        jtag_awlock, jtag_arlock;
    wire [63:0] jtag_wdata, jtag_rdata;
    wire        jtag_bvalid, jtag_bready, jtag_arvalid, jtag_arready, jtag_rvalid, jtag_rready, jtag_rlast;

    jtag_axi_ddr u_jtag_axi (
        .aclk          (cpu_clk),
        .aresetn       (!cpu_reset),
        .m_axi_awid    (jtag_awid),
        .m_axi_awaddr  (jtag_awaddr),
        .m_axi_awlen   (jtag_awlen),
        .m_axi_awsize  (jtag_awsize),
        .m_axi_awburst (jtag_awburst),
        .m_axi_awlock  (jtag_awlock),
        .m_axi_awcache (jtag_awcache),
        .m_axi_awprot  (jtag_awprot),
        .m_axi_awqos   (jtag_awqos),
        .m_axi_awvalid (jtag_awvalid),
        .m_axi_awready (jtag_awready),
        .m_axi_wdata   (jtag_wdata),
        .m_axi_wstrb   (jtag_wstrb),
        .m_axi_wlast   (jtag_wlast),
        .m_axi_wvalid  (jtag_wvalid),
        .m_axi_wready  (jtag_wready),
        .m_axi_bid     (jtag_bid),
        .m_axi_bresp   (jtag_bresp),
        .m_axi_bvalid  (jtag_bvalid),
        .m_axi_bready  (jtag_bready),
        .m_axi_arid    (jtag_arid),
        .m_axi_araddr  (jtag_araddr),
        .m_axi_arlen   (jtag_arlen),
        .m_axi_arsize  (jtag_arsize),
        .m_axi_arburst (jtag_arburst),
        .m_axi_arlock  (jtag_arlock),
        .m_axi_arcache (jtag_arcache),
        .m_axi_arprot  (jtag_arprot),
        .m_axi_arqos   (jtag_arqos),
        .m_axi_arvalid (jtag_arvalid),
        .m_axi_arready (jtag_arready),
        .m_axi_rid     (jtag_rid),
        .m_axi_rdata   (jtag_rdata),
        .m_axi_rresp   (jtag_rresp),
        .m_axi_rlast   (jtag_rlast),
        .m_axi_rvalid  (jtag_rvalid),
        .m_axi_rready  (jtag_rready)
    );

    // Static 2:1 AXI4 mux in cpu_clk domain: JTAG owns DDR3 while jtag_bus_own==1, else SoC
    wire        mig_awvalid = jtag_bus_own ? jtag_awvalid : soc_awvalid;
    wire        mig_awready;
    wire [28:0] mig_awaddr  = jtag_bus_own ? jtag_awaddr[28:0] : soc_awaddr;
    wire [2:0]  mig_awid    = jtag_bus_own ? {2'b00, jtag_awid} : soc_awid;
    wire [7:0]  mig_awlen   = jtag_bus_own ? jtag_awlen   : soc_awlen;
    wire [2:0]  mig_awsize  = jtag_bus_own ? jtag_awsize  : soc_awsize;
    wire [1:0]  mig_awburst = jtag_bus_own ? jtag_awburst : soc_awburst;
    wire [0:0]  mig_awlock  = jtag_bus_own ? jtag_awlock  : soc_awlock;
    wire [3:0]  mig_awcache = jtag_bus_own ? jtag_awcache : soc_awcache;
    wire [2:0]  mig_awprot  = jtag_bus_own ? jtag_awprot  : soc_awprot;
    wire [3:0]  mig_awqos   = jtag_bus_own ? jtag_awqos   : soc_awqos;
    wire        mig_wvalid  = jtag_bus_own ? jtag_wvalid  : soc_wvalid;
    wire        mig_wready;
    wire [63:0] mig_wdata   = jtag_bus_own ? jtag_wdata   : soc_wdata;
    wire [7:0]  mig_wstrb   = jtag_bus_own ? jtag_wstrb   : soc_wstrb;
    wire        mig_wlast   = jtag_bus_own ? jtag_wlast   : soc_wlast;
    wire        mig_bvalid;
    wire        mig_bready  = jtag_bus_own ? jtag_bready  : soc_bready;
    wire [2:0]  mig_bid;
    wire [1:0]  mig_bresp;
    wire        mig_arvalid = jtag_bus_own ? jtag_arvalid : soc_arvalid;
    wire        mig_arready;
    wire [28:0] mig_araddr  = jtag_bus_own ? jtag_araddr[28:0] : soc_araddr;
    wire [2:0]  mig_arid    = jtag_bus_own ? {2'b00, jtag_arid} : soc_arid;
    wire [7:0]  mig_arlen   = jtag_bus_own ? jtag_arlen   : soc_arlen;
    wire [2:0]  mig_arsize  = jtag_bus_own ? jtag_arsize  : soc_arsize;
    wire [1:0]  mig_arburst = jtag_bus_own ? jtag_arburst : soc_arburst;
    wire [0:0]  mig_arlock  = jtag_bus_own ? jtag_arlock  : soc_arlock;
    wire [3:0]  mig_arcache = jtag_bus_own ? jtag_arcache : soc_arcache;
    wire [2:0]  mig_arprot  = jtag_bus_own ? jtag_arprot  : soc_arprot;
    wire [3:0]  mig_arqos   = jtag_bus_own ? jtag_arqos   : soc_arqos;
    wire        mig_rvalid;
    wire        mig_rready  = jtag_bus_own ? jtag_rready  : soc_rready;
    wire [63:0] mig_rdata;
    wire [2:0]  mig_rid;
    wire [1:0]  mig_rresp;
    wire        mig_rlast;

    assign jtag_awready =  jtag_bus_own && mig_awready;
    assign soc_awready  = !jtag_bus_own && mig_awready;
    assign jtag_wready  =  jtag_bus_own && mig_wready;
    assign soc_wready   = !jtag_bus_own && mig_wready;
    assign jtag_bvalid  =  jtag_bus_own && mig_bvalid;
    assign soc_bvalid   = !jtag_bus_own && mig_bvalid;
    assign jtag_bid     = mig_bid[0];
    assign soc_bid      = mig_bid;
    assign jtag_bresp   = mig_bresp;
    assign soc_bresp    = mig_bresp;
    assign jtag_arready =  jtag_bus_own && mig_arready;
    assign soc_arready  = !jtag_bus_own && mig_arready;
    assign jtag_rvalid  =  jtag_bus_own && mig_rvalid;
    assign soc_rvalid   = !jtag_bus_own && mig_rvalid;
    assign jtag_rdata   = mig_rdata;
    assign soc_rdata    = mig_rdata;
    assign jtag_rid     = mig_rid[0];
    assign soc_rid      = mig_rid;
    assign jtag_rresp   = mig_rresp;
    assign soc_rresp    = mig_rresp;
    assign jtag_rlast   = mig_rlast;
    assign soc_rlast    = mig_rlast;

    // -------------------------------------------------------------------------
    // 4. 512 MiB x16 DDR3-727, 1.5 V. No asynchronous AXI bridge.
    mig_ddr3_1v5 u_mig_ddr3 (
        .ddr3_addr           (ddr3_addr),
        .ddr3_ba             (ddr3_ba),
        .ddr3_cas_n          (ddr3_cas_n),
        .ddr3_ck_n           (ddr3_ck_n),
        .ddr3_ck_p           (ddr3_ck_p),
        .ddr3_cke            (ddr3_cke),
        .ddr3_ras_n          (ddr3_ras_n),
        .ddr3_reset_n        (ddr3_reset_n),
        .ddr3_we_n           (ddr3_we_n),
        .ddr3_dq             (ddr3_dq),
        .ddr3_dqs_n          (ddr3_dqs_n),
        .ddr3_dqs_p          (ddr3_dqs_p),
        .init_calib_complete (ddr_calib_done),
        .ddr3_cs_n           (ddr3_cs_n),
        .ddr3_dm             (ddr3_dm),
        .ddr3_odt            (ddr3_odt),

        .ui_clk              (cpu_clk),
        .ui_clk_sync_rst     (mig_ui_sync_rst),
        .mmcm_locked         (mig_mmcm_locked),
        .aresetn             (!mig_ui_sync_rst),
        .device_temp        (),
        .app_sr_req          (1'b0),
        .app_ref_req         (1'b0),
        .app_zq_req          (1'b0),
        .app_sr_active       (),
        .app_ref_ack         (),
        .app_zq_ack          (),

        .s_axi_awid          (mig_awid),
        .s_axi_awaddr        (mig_awaddr),
        .s_axi_awlen         (mig_awlen),
        .s_axi_awsize        (mig_awsize),
        .s_axi_awburst       (mig_awburst),
        .s_axi_awlock        (mig_awlock),
        .s_axi_awcache       (mig_awcache),
        .s_axi_awprot        (mig_awprot),
        .s_axi_awqos         (mig_awqos),
        .s_axi_awvalid       (mig_awvalid),
        .s_axi_awready       (mig_awready),
        .s_axi_wdata         (mig_wdata),
        .s_axi_wstrb         (mig_wstrb),
        .s_axi_wlast         (mig_wlast),
        .s_axi_wvalid        (mig_wvalid),
        .s_axi_wready        (mig_wready),
        .s_axi_bid           (mig_bid),
        .s_axi_bresp         (mig_bresp),
        .s_axi_bvalid        (mig_bvalid),
        .s_axi_bready        (mig_bready),
        .s_axi_arid          (mig_arid),
        .s_axi_araddr        (mig_araddr),
        .s_axi_arlen         (mig_arlen),
        .s_axi_arsize        (mig_arsize),
        .s_axi_arburst       (mig_arburst),
        .s_axi_arlock        (mig_arlock),
        .s_axi_arcache       (mig_arcache),
        .s_axi_arprot        (mig_arprot),
        .s_axi_arqos         (mig_arqos),
        .s_axi_arvalid       (mig_arvalid),
        .s_axi_arready       (mig_arready),
        .s_axi_rid           (mig_rid),
        .s_axi_rdata         (mig_rdata),
        .s_axi_rresp         (mig_rresp),
        .s_axi_rlast         (mig_rlast),
        .s_axi_rvalid        (mig_rvalid),
        .s_axi_rready        (mig_rready),

        .sys_clk_i           (mig_sys_clk),   // 193.939 MHz MIG system clock
        .clk_ref_i           (mig_ref_clk),   // 200 MHz IDELAYCTRL reference
        .sys_rst             (!clk_locked || ext_rst_active)
    );
endmodule
