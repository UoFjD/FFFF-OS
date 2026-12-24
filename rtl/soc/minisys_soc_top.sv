`timescale 1ns/1ps

// Board-ready top-level SoC integration wrapper for EDK-A7-Minisys-IV3.2-100T (XC7A100T).
// Binds:
//   - MinisysSoC (64K/16w NaxRiscv + TileLink + 64-bit CLINT + PLIC + UART + SysCtrl + Ethernet MTU1500)
//   - spi_autoboot_a7 (Artix-7 STARTUPE2 + FFSP v1 + IEEE CRC32 cold-boot loader)
//   - CPU reset gate (holds MinisysSoC in reset until DDR3 cal_success + FFSP CRC32 pass, or jtag_override)
//   - 2:1 AXI4 DDR3 bus mux (boot master while CPU held in reset; CPU AXI4 master once released)
//
// DDR3 and CPU run on the same 90.909 MHz MIG UI clock.
module minisys_soc_top #(
    parameter logic [23:0] TOC_FLASH_ADDR   = 24'h40_0000,
    parameter logic [24:0] FLASH_SIZE_BYTES = 25'h100_0000,
    parameter bit          USE_STARTUPE2    = 1'b1
) (
    input  logic        clk,              // 90.909 MHz system / CPU clock
    input  logic        reset,            // Synchronous active-high system reset
    input  logic        ddr_calib_done,   // MIG init_calib_complete
    input  logic [2:0]  phy_status,       // {reset verified, ID match, init complete}
    input  logic        jtag_override,

    // QSPI Flash pins (Bank 14)
    output logic        spi_sck_o,
    output logic        spi_cs_n,
    output logic        spi_mosi,
    input  logic        spi_miso,
    output logic        spi_wp_n,
    output logic        spi_hold_n,
    output logic        spi_oe_n,

    // UART pins
    output logic        uart_txd,
    input  logic        uart_rxd,

    // 24-bit Board LEDs
    output logic [23:0] led,

    // 50 MHz Ethernet RMII + MDIO (SMSC LAN8720A)
    input  logic        eth_clk,
    input  logic        eth_async_reset,
    output logic        rmii_tx_en,
    output logic [1:0]  rmii_txd,
    input  logic        rmii_crs_dv,
    input  logic [1:0]  rmii_rxd,
    input  logic        rmii_rx_er,
    output logic        mdc,
    output logic        mdio_o,
    output logic        mdio_t,
    input  logic        mdio_i,

    // 64-bit AXI4 DDR3 master port -> Vivado 7-Series MIG (29-bit 512 MiB offset 0x0000_0000..0x1FFF_FFFF)
    output logic        m_axi_ddr_awvalid,
    input  logic        m_axi_ddr_awready,
    output logic [28:0] m_axi_ddr_awaddr,
    output logic [2:0]  m_axi_ddr_awid,
    output logic [7:0]  m_axi_ddr_awlen,
    output logic [2:0]  m_axi_ddr_awsize,
    output logic [1:0]  m_axi_ddr_awburst,
    output logic        m_axi_ddr_wvalid,
    input  logic        m_axi_ddr_wready,
    output logic [63:0] m_axi_ddr_wdata,
    output logic [7:0]  m_axi_ddr_wstrb,
    output logic        m_axi_ddr_wlast,
    input  logic        m_axi_ddr_bvalid,
    output logic        m_axi_ddr_bready,
    input  logic [2:0]  m_axi_ddr_bid,
    input  logic [1:0]  m_axi_ddr_bresp,
    output logic        m_axi_ddr_arvalid,
    input  logic        m_axi_ddr_arready,
    output logic [28:0] m_axi_ddr_araddr,
    output logic [2:0]  m_axi_ddr_arid,
    output logic [7:0]  m_axi_ddr_arlen,
    output logic [2:0]  m_axi_ddr_arsize,
    output logic [1:0]  m_axi_ddr_arburst,
    input  logic        m_axi_ddr_rvalid,
    output logic        m_axi_ddr_rready,
    input  logic [63:0] m_axi_ddr_rdata,
    input  logic [2:0]  m_axi_ddr_rid,
    input  logic [1:0]  m_axi_ddr_rresp,
    input  logic        m_axi_ddr_rlast
);
    // -------------------------------------------------------------------------
    // Hardware SPI Autoboot (FFSP v1 + IEEE CRC32)
    // -------------------------------------------------------------------------
    logic        boot_awvalid, boot_awready;
    logic [31:0] boot_awaddr;
    logic [7:0]  boot_awlen;
    logic [2:0]  boot_awsize;
    logic [1:0]  boot_awburst;
    logic        boot_wvalid, boot_wready, boot_wlast;
    logic [63:0] boot_wdata;
    logic [7:0]  boot_wstrb;
    logic        boot_bvalid, boot_bready;
    logic [1:0]  boot_bresp;

    logic autoboot_cpu_release, autoboot_busy, autoboot_done;
    logic autoboot_bad_magic, autoboot_crc_fail, autoboot_overridden;

    spi_autoboot_a7 #(
        .TOC_FLASH_ADDR   (TOC_FLASH_ADDR),
        .FLASH_SIZE_BYTES (FLASH_SIZE_BYTES),
        .USE_STARTUPE2    (USE_STARTUPE2)
    ) u_autoboot (
        .clk                  (clk),
        .reset                (reset),
        .mem_clk              (clk),
        .mem_reset_n          (!reset),
        .cal_success          (ddr_calib_done),
        .cal_fail             (1'b0),
        .jtag_override        (jtag_override),
        .spi_sck_o            (spi_sck_o),
        .spi_cs_n             (spi_cs_n),
        .spi_mosi             (spi_mosi),
        .spi_miso             (spi_miso),
        .spi_wp_n             (spi_wp_n),
        .spi_hold_n           (spi_hold_n),
        .spi_oe_n             (spi_oe_n),
        .m_axi_awvalid        (boot_awvalid),
        .m_axi_awready        (boot_awready),
        .m_axi_awaddr         (boot_awaddr),
        .m_axi_awlen          (boot_awlen),
        .m_axi_awsize         (boot_awsize),
        .m_axi_awburst        (boot_awburst),
        .m_axi_wvalid         (boot_wvalid),
        .m_axi_wready         (boot_wready),
        .m_axi_wdata          (boot_wdata),
        .m_axi_wstrb          (boot_wstrb),
        .m_axi_wlast          (boot_wlast),
        .m_axi_bvalid         (boot_bvalid),
        .m_axi_bready         (boot_bready),
        .m_axi_bresp          (boot_bresp),
        .autoboot_cpu_release (autoboot_cpu_release),
        .busy                 (autoboot_busy),
        .done                 (autoboot_done),
        .bad_magic            (autoboot_bad_magic),
        .crc_fail             (autoboot_crc_fail),
        .overridden           (autoboot_overridden)
    );

    // CPU stays in reset until FFSP autoboot succeeds or jtag_override is asserted
    // Boot DMA runs in parallel with the bounded PHY init; no link or PHY required.
    wire cpu_released = ddr_calib_done && phy_status[0] && (autoboot_cpu_release || autoboot_overridden);
    wire soc_reset    = reset || !cpu_released;

    // -------------------------------------------------------------------------
    // MinisysSoC (NaxRiscv 64K/16w + TileLink + CLINT + PLIC + UART + ETH + SysCtrl)
    // -------------------------------------------------------------------------
    logic        cpu_awvalid, cpu_awready;
    logic [28:0] cpu_awaddr;
    logic [2:0]  cpu_awid;
    logic [7:0]  cpu_awlen;
    logic [2:0]  cpu_awsize;
    logic [1:0]  cpu_awburst;
    logic        cpu_wvalid, cpu_wready, cpu_wlast;
    logic [63:0] cpu_wdata;
    logic [7:0]  cpu_wstrb;
    logic        cpu_bvalid, cpu_bready;
    logic [2:0]  cpu_bid;
    logic [1:0]  cpu_bresp;
    logic        cpu_arvalid, cpu_arready;
    logic [28:0] cpu_araddr;
    logic [2:0]  cpu_arid;
    logic [7:0]  cpu_arlen;
    logic [2:0]  cpu_arsize;
    logic [1:0]  cpu_arburst;
    logic        cpu_rvalid, cpu_rready, cpu_rlast;
    logic [63:0] cpu_rdata;
    logic [2:0]  cpu_rid;
    logic [1:0]  cpu_rresp;

    wire [7:0] sys_status_word = {
        autoboot_overridden,
        autoboot_crc_fail,
        autoboot_bad_magic,
        autoboot_done,
        phy_status,
        ddr_calib_done
    };

    logic [23:0] soc_led;

    MinisysSoC u_soc (
        .clk                     (clk),
        .reset                   (soc_reset),
        .io_uart_txd             (uart_txd),
        .io_uart_rxd             (uart_rxd),
        .io_sys_status           (sys_status_word),
        .io_led                  (soc_led),
        .io_eth_clk              (eth_clk),
        .io_eth_async_reset      (eth_async_reset),
        .io_rmii_tx_en           (rmii_tx_en),
        .io_rmii_txd             (rmii_txd),
        .io_rmii_crs_dv          (rmii_crs_dv),
        .io_rmii_rxd             (rmii_rxd),
        .io_rmii_rx_er           (rmii_rx_er),
        .io_mdc                  (mdc),
        .io_mdio_o               (mdio_o),
        .io_mdio_t               (mdio_t),
        .io_mdio_i               (mdio_i),
        .m_axi_ddr_awvalid       (cpu_awvalid),
        .m_axi_ddr_awready       (cpu_awready),
        .m_axi_ddr_awaddr        (cpu_awaddr),
        .m_axi_ddr_awid          (cpu_awid),
        .m_axi_ddr_awlen         (cpu_awlen),
        .m_axi_ddr_awsize        (cpu_awsize),
        .m_axi_ddr_awburst       (cpu_awburst),
        .m_axi_ddr_awallStrb     (),
        .m_axi_ddr_wvalid        (cpu_wvalid),
        .m_axi_ddr_wready        (cpu_wready),
        .m_axi_ddr_wdata         (cpu_wdata),
        .m_axi_ddr_wstrb         (cpu_wstrb),
        .m_axi_ddr_wlast         (cpu_wlast),
        .m_axi_ddr_bvalid        (cpu_bvalid),
        .m_axi_ddr_bready        (cpu_bready),
        .m_axi_ddr_bid           (cpu_bid),
        .m_axi_ddr_bresp         (cpu_bresp),
        .m_axi_ddr_arvalid       (cpu_arvalid),
        .m_axi_ddr_arready       (cpu_arready),
        .m_axi_ddr_araddr        (cpu_araddr),
        .m_axi_ddr_arid          (cpu_arid),
        .m_axi_ddr_arlen         (cpu_arlen),
        .m_axi_ddr_arsize        (cpu_arsize),
        .m_axi_ddr_arburst       (cpu_arburst),
        .m_axi_ddr_rvalid        (cpu_rvalid),
        .m_axi_ddr_rready        (cpu_rready),
        .m_axi_ddr_rdata         (cpu_rdata),
        .m_axi_ddr_rid           (cpu_rid),
        .m_axi_ddr_rresp         (cpu_rresp),
        .m_axi_ddr_rlast         (cpu_rlast)
    );

    // Show autoboot health on LEDs while CPU is held in reset; hand over to SysCtrl LED once released
    assign led = cpu_released ? soc_led : {
        autoboot_crc_fail, autoboot_bad_magic, 6'd0,
        autoboot_busy, autoboot_overridden, 6'd0,
        4'd0, phy_status, ddr_calib_done
    };

    // -------------------------------------------------------------------------
    // Clean 2:1 AXI4 DDR3 mux (mutually exclusive: boot loader vs released CPU)
    // -------------------------------------------------------------------------
    assign m_axi_ddr_awvalid = cpu_released ? cpu_awvalid : boot_awvalid;
    assign m_axi_ddr_awaddr  = cpu_released ? cpu_awaddr  : boot_awaddr[28:0];
    assign m_axi_ddr_awid    = cpu_released ? cpu_awid    : 3'd0;
    assign m_axi_ddr_awlen   = cpu_released ? cpu_awlen   : boot_awlen;
    assign m_axi_ddr_awsize  = cpu_released ? cpu_awsize  : boot_awsize;
    assign m_axi_ddr_awburst = cpu_released ? cpu_awburst : boot_awburst;
    assign cpu_awready       = cpu_released ? m_axi_ddr_awready : 1'b0;
    assign boot_awready      = cpu_released ? 1'b0              : m_axi_ddr_awready;

    assign m_axi_ddr_wvalid  = cpu_released ? cpu_wvalid  : boot_wvalid;
    assign m_axi_ddr_wdata   = cpu_released ? cpu_wdata   : boot_wdata;
    assign m_axi_ddr_wstrb   = cpu_released ? cpu_wstrb   : boot_wstrb;
    assign m_axi_ddr_wlast   = cpu_released ? cpu_wlast   : boot_wlast;
    assign cpu_wready        = cpu_released ? m_axi_ddr_wready : 1'b0;
    assign boot_wready       = cpu_released ? 1'b0             : m_axi_ddr_wready;

    assign m_axi_ddr_bready  = cpu_released ? cpu_bready  : boot_bready;
    assign cpu_bvalid        = cpu_released ? m_axi_ddr_bvalid : 1'b0;
    assign boot_bvalid       = cpu_released ? 1'b0             : m_axi_ddr_bvalid;
    assign cpu_bid           = m_axi_ddr_bid;
    assign cpu_bresp         = m_axi_ddr_bresp;
    assign boot_bresp        = m_axi_ddr_bresp;

    assign m_axi_ddr_arvalid = cpu_released ? cpu_arvalid : 1'b0;
    assign m_axi_ddr_araddr  = cpu_araddr;
    assign m_axi_ddr_arid    = cpu_arid;
    assign m_axi_ddr_arlen   = cpu_arlen;
    assign m_axi_ddr_arsize  = cpu_arsize;
    assign m_axi_ddr_arburst = cpu_arburst;
    assign cpu_arready       = cpu_released ? m_axi_ddr_arready : 1'b0;

    assign m_axi_ddr_rready  = cpu_released ? cpu_rready  : 1'b0;
    assign cpu_rvalid        = cpu_released ? m_axi_ddr_rvalid : 1'b0;
    assign cpu_rdata         = m_axi_ddr_rdata;
    assign cpu_rid           = m_axi_ddr_rid;
    assign cpu_rresp         = m_axi_ddr_rresp;
    assign cpu_rlast         = m_axi_ddr_rlast;
endmodule
