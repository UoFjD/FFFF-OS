`timescale 1ns/1ps

// Test-only IP/core stubs for minisys_board_top Verilator self-check.
// The production board control logic, minisys_soc_top, spi_autoboot_a7,
// lan8720a_init and eth_mdio are compiled unchanged from rtl/.
// Clock/reset/VIO/AXI signals are exposed through *_i registers so the
// testbench can generate independent clocks, wrong phases and VIO commits.

module clk_wiz_minisys (
    input  logic clk_in1,
    input  logic reset,
    output logic locked,
    output logic clk_out1,
    output logic clk_out2,
    output logic clk_out3,
    output logic clk_out4,
    output logic clk_out5
);
    logic locked_i = 1'b0;
    logic c1_i = 1'b0, c2_i = 1'b0, c3_i = 1'b0, c4_i = 1'b0, c5_i = 1'b0;
    assign locked   = locked_i;
    assign clk_out1 = c1_i;
    assign clk_out2 = c2_i;
    assign clk_out3 = c3_i;
    assign clk_out4 = c4_i;
    assign clk_out5 = c5_i;
endmodule

module boot_vio (
    input  logic        clk,
    input  logic [31:0] probe_in0,
    output logic [2:0]  probe_out0
);
    logic [2:0] probe_out0_i = 3'b000;
    assign probe_out0 = probe_out0_i;
endmodule

module ODDR (
    input  logic C,
    input  logic CE,
    input  logic D1,
    input  logic D2,
    input  logic R,
    input  logic S,
    output logic Q
);
    // Transparent test model of the forwarded RMII reference clock.
    assign Q = CE ? (C ? D2 : D1) : 1'b0;
endmodule

module jtag_axi_ddr (
    input  logic        aclk,
    input  logic        aresetn,
    output logic        m_axi_awid,
    output logic [31:0] m_axi_awaddr,
    output logic [7:0]  m_axi_awlen,
    output logic [2:0]  m_axi_awsize,
    output logic [1:0]  m_axi_awburst,
    output logic        m_axi_awlock,
    output logic [3:0]  m_axi_awcache,
    output logic [2:0]  m_axi_awprot,
    output logic [3:0]  m_axi_awqos,
    output logic        m_axi_awvalid,
    input  logic        m_axi_awready,
    output logic [63:0] m_axi_wdata,
    output logic [7:0]  m_axi_wstrb,
    output logic        m_axi_wlast,
    output logic        m_axi_wvalid,
    input  logic        m_axi_wready,
    input  logic        m_axi_bid,
    input  logic [1:0]  m_axi_bresp,
    input  logic        m_axi_bvalid,
    output logic        m_axi_bready,
    output logic        m_axi_arid,
    output logic [31:0] m_axi_araddr,
    output logic [7:0]  m_axi_arlen,
    output logic [2:0]  m_axi_arsize,
    output logic [1:0]  m_axi_arburst,
    output logic        m_axi_arlock,
    output logic [3:0]  m_axi_arcache,
    output logic [2:0]  m_axi_arprot,
    output logic [3:0]  m_axi_arqos,
    output logic        m_axi_arvalid,
    input  logic        m_axi_arready,
    input  logic        m_axi_rid,
    input  logic [63:0] m_axi_rdata,
    input  logic [1:0]  m_axi_rresp,
    input  logic        m_axi_rlast,
    input  logic        m_axi_rvalid,
    output logic        m_axi_rready
);
    logic        awid_i = 0, awlock_i = 0, awvalid_i = 0, wlast_i = 0, wvalid_i = 0, bready_i = 0;
    logic [31:0] awaddr_i = 0, araddr_i = 0;
    logic [7:0]  awlen_i = 0, wstrb_i = 0, arlen_i = 0;
    logic [2:0]  awsize_i = 0, awprot_i = 0, arsize_i = 0, arprot_i = 0;
    logic [1:0]  awburst_i = 0, arburst_i = 0;
    logic [3:0]  awcache_i = 0, awqos_i = 0, arcache_i = 0, arqos_i = 0;
    logic [63:0] wdata_i = 0;
    logic        arid_i = 0, arlock_i = 0, arvalid_i = 0, rready_i = 0;

    assign m_axi_awid    = awid_i;
    assign m_axi_awaddr  = awaddr_i;
    assign m_axi_awlen   = awlen_i;
    assign m_axi_awsize  = awsize_i;
    assign m_axi_awburst = awburst_i;
    assign m_axi_awlock  = awlock_i;
    assign m_axi_awcache = awcache_i;
    assign m_axi_awprot  = awprot_i;
    assign m_axi_awqos   = awqos_i;
    assign m_axi_awvalid = awvalid_i;
    assign m_axi_wdata   = wdata_i;
    assign m_axi_wstrb   = wstrb_i;
    assign m_axi_wlast   = wlast_i;
    assign m_axi_wvalid  = wvalid_i;
    assign m_axi_bready  = bready_i;
    assign m_axi_arid    = arid_i;
    assign m_axi_araddr  = araddr_i;
    assign m_axi_arlen   = arlen_i;
    assign m_axi_arsize  = arsize_i;
    assign m_axi_arburst = arburst_i;
    assign m_axi_arlock  = arlock_i;
    assign m_axi_arcache = arcache_i;
    assign m_axi_arprot  = arprot_i;
    assign m_axi_arqos   = arqos_i;
    assign m_axi_arvalid = arvalid_i;
    assign m_axi_rready  = rready_i;
endmodule

module mig_ddr3_1v5 (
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
    output logic [0:0]  ddr3_odt,

    output logic        ui_clk,
    output logic        ui_clk_sync_rst,
    output logic        mmcm_locked,
    output logic        init_calib_complete,
    input  logic        aresetn,
    output logic [11:0] device_temp,
    input  logic        app_sr_req,
    input  logic        app_ref_req,
    input  logic        app_zq_req,
    output logic        app_sr_active,
    output logic        app_ref_ack,
    output logic        app_zq_ack,

    input  logic [2:0]  s_axi_awid,
    input  logic [28:0] s_axi_awaddr,
    input  logic [7:0]  s_axi_awlen,
    input  logic [2:0]  s_axi_awsize,
    input  logic [1:0]  s_axi_awburst,
    input  logic [0:0]  s_axi_awlock,
    input  logic [3:0]  s_axi_awcache,
    input  logic [2:0]  s_axi_awprot,
    input  logic [3:0]  s_axi_awqos,
    input  logic        s_axi_awvalid,
    output logic        s_axi_awready,
    input  logic [63:0] s_axi_wdata,
    input  logic [7:0]  s_axi_wstrb,
    input  logic        s_axi_wlast,
    input  logic        s_axi_wvalid,
    output logic        s_axi_wready,
    output logic [2:0]  s_axi_bid,
    output logic [1:0]  s_axi_bresp,
    output logic        s_axi_bvalid,
    input  logic        s_axi_bready,
    input  logic [2:0]  s_axi_arid,
    input  logic [28:0] s_axi_araddr,
    input  logic [7:0]  s_axi_arlen,
    input  logic [2:0]  s_axi_arsize,
    input  logic [1:0]  s_axi_arburst,
    input  logic [0:0]  s_axi_arlock,
    input  logic [3:0]  s_axi_arcache,
    input  logic [2:0]  s_axi_arprot,
    input  logic [3:0]  s_axi_arqos,
    input  logic        s_axi_arvalid,
    output logic        s_axi_arready,
    output logic [2:0]  s_axi_rid,
    output logic [63:0] s_axi_rdata,
    output logic [1:0]  s_axi_rresp,
    output logic        s_axi_rlast,
    output logic        s_axi_rvalid,
    input  logic        s_axi_rready,

    input  logic        sys_clk_i,
    input  logic        clk_ref_i,
    input  logic        sys_rst
);
    logic        ui_clk_i = 1'b0;
    logic        ui_rst_i = 1'b1;
    logic        mmcm_locked_i = 1'b0;
    logic        calib_i = 1'b0;
    logic        awready_i = 1'b1, wready_i = 1'b1, bvalid_i = 1'b0;
    logic        arready_i = 1'b1, rvalid_i = 1'b0, rlast_i = 1'b0;
    logic [2:0]  bid_i = 3'd0, rid_i = 3'd0;
    logic [1:0]  bresp_i = 2'b00, rresp_i = 2'b00;
    logic [63:0] rdata_i = 64'd0;

    assign ddr3_addr = 15'd0;
    assign ddr3_ba = 3'd0;
    assign ddr3_cas_n = 1'b1;
    assign ddr3_ck_n = 1'b1;
    assign ddr3_ck_p = 1'b0;
    assign ddr3_cke = 1'b0;
    assign ddr3_ras_n = 1'b1;
    assign ddr3_reset_n = 1'b0;
    assign ddr3_we_n = 1'b1;
    assign ddr3_cs_n = 1'b1;
    assign ddr3_dm = 2'b00;
    assign ddr3_odt = 1'b0;
    assign ddr3_dq = 16'hzzzz;
    assign ddr3_dqs_n = 2'bzz;
    assign ddr3_dqs_p = 2'bzz;

    assign ui_clk = ui_clk_i;
    assign ui_clk_sync_rst = ui_rst_i;
    assign mmcm_locked = mmcm_locked_i;
    assign init_calib_complete = calib_i;
    assign device_temp = 12'd0;
    assign app_sr_active = 1'b0;
    assign app_ref_ack = 1'b0;
    assign app_zq_ack = 1'b0;

    assign s_axi_awready = awready_i;
    assign s_axi_wready = wready_i;
    assign s_axi_bid = bid_i;
    assign s_axi_bresp = bresp_i;
    assign s_axi_bvalid = bvalid_i;
    assign s_axi_arready = arready_i;
    assign s_axi_rid = rid_i;
    assign s_axi_rdata = rdata_i;
    assign s_axi_rresp = rresp_i;
    assign s_axi_rlast = rlast_i;
    assign s_axi_rvalid = rvalid_i;
endmodule

// Test-only MinisysSoC core stub.  minisys_soc_top and the board wrapper are
// the real production modules; the NaxRiscv core and peripherals are covered
// by make soc-sim / boot-sim / phy-init-sim.
module MinisysSoC (
    output wire          io_uart_txd,
    input  wire          io_uart_rxd,
    input  wire [7:0]    io_sys_status,
    output wire [23:0]   io_led,
    input  wire          io_eth_clk,
    input  wire          io_eth_async_reset,
    output wire          io_rmii_tx_en,
    output wire [1:0]    io_rmii_txd,
    input  wire          io_rmii_crs_dv,
    input  wire [1:0]    io_rmii_rxd,
    input  wire          io_rmii_rx_er,
    output wire          io_mdc,
    output wire          io_mdio_o,
    output wire          io_mdio_t,
    input  wire          io_mdio_i,
    input  wire          clk,
    input  wire          reset,
    output wire          m_axi_ddr_awvalid,
    input  wire          m_axi_ddr_awready,
    output wire [28:0]   m_axi_ddr_awaddr,
    output wire [2:0]    m_axi_ddr_awid,
    output wire [7:0]    m_axi_ddr_awlen,
    output wire [2:0]    m_axi_ddr_awsize,
    output wire [1:0]    m_axi_ddr_awburst,
    output wire          m_axi_ddr_awallStrb,
    output wire          m_axi_ddr_wvalid,
    input  wire          m_axi_ddr_wready,
    output wire [63:0]   m_axi_ddr_wdata,
    output wire [7:0]    m_axi_ddr_wstrb,
    output wire          m_axi_ddr_wlast,
    input  wire          m_axi_ddr_bvalid,
    output wire          m_axi_ddr_bready,
    input  wire [2:0]    m_axi_ddr_bid,
    input  wire [1:0]    m_axi_ddr_bresp,
    output wire          m_axi_ddr_arvalid,
    input  wire          m_axi_ddr_arready,
    output wire [28:0]   m_axi_ddr_araddr,
    output wire [2:0]    m_axi_ddr_arid,
    output wire [7:0]    m_axi_ddr_arlen,
    output wire [2:0]    m_axi_ddr_arsize,
    output wire [1:0]    m_axi_ddr_arburst,
    input  wire          m_axi_ddr_rvalid,
    output wire          m_axi_ddr_rready,
    input  wire [63:0]   m_axi_ddr_rdata,
    input  wire [2:0]    m_axi_ddr_rid,
    input  wire [1:0]    m_axi_ddr_rresp,
    input  wire          m_axi_ddr_rlast
);
    logic [23:0] led_i = 24'h000000;
    logic        cpu_awvalid_i = 1'b0;
    logic [28:0] cpu_awaddr_i = 29'd0;
    logic [2:0]  cpu_awid_i = 3'd0;
    logic        cpu_arvalid_i = 1'b0;
    logic [28:0] cpu_araddr_i = 29'd0;
    logic [2:0]  cpu_arid_i = 3'd0;

    assign io_uart_txd = 1'b1;
    assign io_led = led_i;
    assign io_rmii_tx_en = 1'b0;
    assign io_rmii_txd = 2'b00;
    assign io_mdc = 1'b0;
    assign io_mdio_o = 1'b1;
    assign io_mdio_t = 1'b1;

    assign m_axi_ddr_awvalid = !reset && cpu_awvalid_i;
    assign m_axi_ddr_awaddr = cpu_awaddr_i;
    assign m_axi_ddr_awid = cpu_awid_i;
    assign m_axi_ddr_awlen = 8'd0;
    assign m_axi_ddr_awsize = 3'd3;
    assign m_axi_ddr_awburst = 2'b01;
    assign m_axi_ddr_awallStrb = 1'b0;
    assign m_axi_ddr_wvalid = 1'b0;
    assign m_axi_ddr_wdata = 64'd0;
    assign m_axi_ddr_wstrb = 8'd0;
    assign m_axi_ddr_wlast = 1'b0;
    assign m_axi_ddr_bready = 1'b0;
    assign m_axi_ddr_arvalid = !reset && cpu_arvalid_i;
    assign m_axi_ddr_araddr = cpu_araddr_i;
    assign m_axi_ddr_arid = cpu_arid_i;
    assign m_axi_ddr_arlen = 8'd0;
    assign m_axi_ddr_arsize = 3'd3;
    assign m_axi_ddr_arburst = 2'b01;
    assign m_axi_ddr_rready = 1'b0;
endmodule
