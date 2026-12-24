`timescale 1ns/1ps

// Hardware Probe v3 for EDK-A7-Minisys-IV3.2-100T (xc7a100tfgg484-1).
// Verifies ALL confirmed board subsystems in one live 1 Hz UART 115200 8N1 report:
//   1. P20 button raw polarity (`P20=0/1`).
//   2. QSPI Flash 0x9F JEDEC RDID via STARTUPE2 (EOS + 16 dummy CCLKs -> `20BA19`).
//   3. SMSC LAN8720A RMII PHY (Bank 16): drives 50 MHz REFCLK on D14, scans Clause 22 MDIO
//      on A15/A16 for PHY ID (expect 01:0007C0F1), continuously polls BMSR (reg 1) & PHYCSR
//      (reg 31), and counts RMII CRS_DV edges (`CRS=XXXX`).
//   4. 1.5 V SSTL15 MIG DDR3-800 (400 MHz, ui_clk=100 MHz) calibration + 4-address 64-bit AXI4 R/W (`DDR15=1/P`).
module minisys_board_probe #(
    parameter int SYS_CLK_HZ    = 100_000_000,
    parameter int UART_BAUD     = 115_200,
    parameter bit USE_STARTUPE2 = 1'b1
) (
    input  logic        sys_clk_100m,    // Y18 LVCMOS33
    input  logic        btn_p20_raw,     // P20 LVCMOS33
    input  logic [23:0] sw,              // Bank 34 DIP switches (SSTL15 when MIG 1.5V active)
    output logic [23:0] led,             // 24 LEDs (RLD/YLD/GLD)

    input  logic        uart_rxd,        // Y19
    output logic        uart_txd,        // V18

    // QSPI Flash (Bank 14 config pins; CCLK via STARTUPE2)
    output logic        qspi_cs_n,       // T19
    output logic        qspi_mosi,       // P22
    input  logic        qspi_miso,       // R22
    output logic        qspi_wp_n,       // P21
    output logic        qspi_hold_n,     // R21

    // SMSC LAN8720A RMII Ethernet PHY (Bank 16, LVCMOS33)
    output logic        eth_refclk,      // D14 (50 MHz output to LAN8720A XTAL1/CLKIN)
    output logic        eth_mdc,         // A15
    inout  wire         eth_mdio,        // A16
    input  logic        eth_crs_dv,      // C13
    input  logic        eth_rx_er,       // E14
    input  logic [1:0]  eth_rxd,         // E16 [0], D16 [1]
    output logic        eth_tx_en,       // C22
    output logic [1:0]  eth_txd,         // B22 [0], B21 [1]

    // DDR3 x16 (Bank 34/35, 1.5V SSTL15)
    inout  wire  [15:0] ddr3_dq,
    inout  wire  [1:0]  ddr3_dqs_n,
    inout  wire  [1:0]  ddr3_dqs_p,
    output wire  [14:0] ddr3_addr,
    output wire  [2:0]  ddr3_ba,
    output wire         ddr3_ras_n,
    output wire         ddr3_cas_n,
    output wire         ddr3_we_n,
    output wire         ddr3_reset_n,
    output wire  [0:0]  ddr3_ck_p,
    output wire  [0:0]  ddr3_ck_n,
    output wire  [0:0]  ddr3_cke,
    output wire  [0:0]  ddr3_cs_n,
    output wire  [1:0]  ddr3_dm,
    output wire  [0:0]  ddr3_odt
);
    // -------------------------------------------------------------------------
    // 0. Clocking (100 MHz -> 100 MHz sys, 200 MHz MIG, 50 MHz RMII, 50 MHz +45deg PHY)
    // -------------------------------------------------------------------------
    wire clk_100m, clk_200m, clk_50m, clk_50m_phy, mmcm_locked;
    clk_wiz_probe u_clk_wiz (
        .clk_in1  (sys_clk_100m),
        .reset    (1'b0),
        .clk_out1 (clk_100m),
        .clk_out2 (clk_200m),
        .clk_out3 (clk_50m),
        .clk_out4 (clk_50m_phy),
        .locked   (mmcm_locked)
    );

    // Cleanly forward 50 MHz reference clock to LAN8720A via ODDR
    ODDR #(
        .DDR_CLK_EDGE("SAME_EDGE"),
        .INIT(1'b0),
        .SRTYPE("SYNC")
    ) u_oddr_eth_refclk (
        .Q  (eth_refclk),
        .C  (clk_50m_phy),
        .CE (1'b1),
        .D1 (1'b1),
        .D2 (1'b0),
        .R  (!mmcm_locked),
        .S  (1'b0)
    );

    // Keep RMII TX idle during probe
    assign eth_tx_en = 1'b0;
    assign eth_txd   = 2'b00;

    logic [7:0] por_cnt = 8'd0;
    logic       rst     = 1'b1;
    always_ff @(posedge clk_100m) begin
        if (!mmcm_locked) begin
            por_cnt <= 8'd0;
            rst     <= 1'b1;
        end else if (por_cnt != 8'hFF) begin
            por_cnt <= por_cnt + 8'd1;
            rst     <= 1'b1;
        end else begin
            rst     <= 1'b0;
        end
    end

    // 1-second heartbeat pulse
    logic [26:0] sec_cnt   = 27'd0;
    logic        sec_pulse = 1'b0;
    always_ff @(posedge clk_100m) begin
        sec_pulse <= 1'b0;
        if (rst) begin
            sec_cnt <= 27'd0;
        end else if (sec_cnt == SYS_CLK_HZ - 1) begin
            sec_cnt   <= 27'd0;
            sec_pulse <= 1'b1;
        end else begin
            sec_cnt <= sec_cnt + 27'd1;
        end
    end

    // -------------------------------------------------------------------------
    // 1. RMII RX Activity Counter (50 MHz domain -> 100 MHz CDC)
    // -------------------------------------------------------------------------
    (* ASYNC_REG = "TRUE" *) logic crs_s1 = 1'b0, crs_s2 = 1'b0;
    logic        crs_prev = 1'b0;
    logic [15:0] crs_edges_50m = 16'd0;
    always_ff @(posedge clk_50m) begin
        crs_s1   <= eth_crs_dv;
        crs_s2   <= crs_s1;
        crs_prev <= crs_s2;
        if (crs_s2 && !crs_prev) begin
            crs_edges_50m <= crs_edges_50m + 16'd1;
        end
    end
    (* ASYNC_REG = "TRUE" *) logic [15:0] crs_c1 = 16'd0, crs_c2 = 16'd0;
    always_ff @(posedge clk_100m) begin
        crs_c1 <= crs_edges_50m;
        crs_c2 <= crs_c1;
    end

    // -------------------------------------------------------------------------
    // 2. QSPI Flash 0x9F JEDEC RDID via STARTUPE2 (EOS + 16 dummy CCLKs first!)
    // -------------------------------------------------------------------------
    wire cfg_eos;
    logic        qspi_sck    = 1'b0;
    logic        qspi_cs_act = 1'b0;
    logic        qspi_done   = 1'b0;
    logic [23:0] qspi_jedec  = 24'h000000;
    logic [5:0]  qspi_bit    = 6'd0;
    logic [4:0]  qspi_div    = 5'd0;
    logic [31:0] qspi_tx     = 32'h9F00_0000;
    logic [31:0] qspi_rx     = 32'd0;

    typedef enum logic [2:0] {QS_WAIT_EOS, QS_DUMMY_CLK, QS_RDID, QS_DONE} qstate_t;
    qstate_t qstate = QS_WAIT_EOS;

    assign qspi_wp_n   = 1'b1;
    assign qspi_hold_n = 1'b1;
    assign qspi_cs_n   = !qspi_cs_act;
    assign qspi_mosi   = qspi_tx[31];

    (* DONT_TOUCH = "TRUE" *)
    STARTUPE2 #(.PROG_USR("FALSE"), .SIM_CCLK_FREQ(0.0)) u_startupe2 (
        .CFGCLK(), .CFGMCLK(), .EOS(cfg_eos), .PREQ(),
        .CLK(1'b0), .GSR(1'b0), .GTS(1'b0), .KEYCLEARB(1'b1), .PACK(1'b0),
        .USRCCLKO(qspi_sck), .USRCCLKTS(1'b0),
        .USRDONEO(1'b1), .USRDONETS(1'b1)
    );

    always_ff @(posedge clk_100m) begin
        if (rst) begin
            qstate      <= QS_WAIT_EOS;
            qspi_cs_act <= 1'b0;
            qspi_done   <= 1'b0;
            qspi_sck    <= 1'b0;
            qspi_bit    <= 6'd0;
            qspi_div    <= 5'd0;
            qspi_tx     <= 32'h9F00_0000;
            qspi_rx     <= 32'd0;
            qspi_jedec  <= 24'd0;
        end else begin
            case (qstate)
                QS_WAIT_EOS: begin
                    if (cfg_eos) begin
                        qstate   <= QS_DUMMY_CLK;
                        qspi_bit <= 6'd0;
                        qspi_div <= 5'd0;
                        qspi_sck <= 1'b0;
                    end
                end
                QS_DUMMY_CLK: begin
                    qspi_cs_act <= 1'b0;
                    if (qspi_div != 5'd31) begin
                        qspi_div <= qspi_div + 5'd1;
                    end else begin
                        qspi_div <= 5'd0;
                        if (!qspi_sck) begin
                            qspi_sck <= 1'b1;
                        end else begin
                            qspi_sck <= 1'b0;
                            if (qspi_bit == 6'd15) begin
                                qstate      <= QS_RDID;
                                qspi_cs_act <= 1'b1;
                                qspi_bit    <= 6'd0;
                                qspi_tx     <= 32'h9F00_0000;
                                qspi_rx     <= 32'd0;
                            end else begin
                                qspi_bit <= qspi_bit + 6'd1;
                            end
                        end
                    end
                end
                QS_RDID: begin
                    qspi_cs_act <= 1'b1;
                    if (qspi_div != 5'd31) begin
                        qspi_div <= qspi_div + 5'd1;
                    end else begin
                        qspi_div <= 5'd0;
                        if (!qspi_sck) begin
                            qspi_sck <= 1'b1;
                            qspi_rx  <= {qspi_rx[30:0], qspi_miso};
                        end else begin
                            qspi_sck <= 1'b0;
                            qspi_tx  <= {qspi_tx[30:0], 1'b0};
                            if (qspi_bit == 6'd31) begin
                                qspi_cs_act <= 1'b0;
                                qspi_done   <= 1'b1;
                                qspi_jedec  <= qspi_rx[23:0];
                                qstate      <= QS_DONE;
                            end else begin
                                qspi_bit <= qspi_bit + 6'd1;
                            end
                        end
                    end
                end
                default: ;
            endcase
        end
    end

    // -------------------------------------------------------------------------
    // 3. Clause 22 MDIO Scanner & Live Link Poller (LAN8720A on A15/A16)
    //    Waits 200 ms after 50 MHz REFCLK starts, scans PHY 0..31 Reg2/Reg3,
    //    then continuously polls BMSR (Reg 1 x2) and LAN8720A PHYCSR (Reg 31).
    // -------------------------------------------------------------------------
    logic [24:0] phy_timer   = 25'd0;
    logic        phy_mdio_en = 1'b0;
    always_ff @(posedge clk_100m) begin
        if (rst) begin
            phy_timer   <= 25'd0;
            phy_mdio_en <= 1'b0;
        end else if (phy_timer < 25'd20_000_000) begin
            phy_timer <= phy_timer + 25'd1;
            if (phy_timer == 25'd19_999_999) phy_mdio_en <= 1'b1;
        end
    end

    logic        mdio_start = 1'b0;
    logic [4:0]  mdio_phy   = 5'd0;
    logic [4:0]  mdio_reg   = 5'd2;
    logic [15:0] mdio_rdata;
    logic        mdio_busy;
    logic        mdio_o, mdio_t;
    assign eth_mdio = (mdio_t || mdio_o) ? 1'bz : 1'b0;

    eth_mdio #(.CLK_DIV(50)) u_mdio ( // 1.0 MHz conservative MDC
        .clk      (clk_100m),
        .reset    (rst),
        .start    (mdio_start),
        .is_write (1'b0),
        .phy_addr (mdio_phy),
        .reg_addr (mdio_reg),
        .wdata    (16'd0),
        .rdata    (mdio_rdata),
        .busy     (mdio_busy),
        .mdc      (eth_mdc),
        .mdio_o   (mdio_o),
        .mdio_t   (mdio_t),
        .mdio_i   (eth_mdio)
    );

    typedef enum logic [2:0] {
        MS_WAIT_SETTLE, MS_REQ, MS_WAIT_START, MS_WAIT_DONE, MS_CAPTURE, MS_POLL_WAIT, MS_DONE
    } mscan_t;
    mscan_t      mscan = MS_WAIT_SETTLE;
    logic        mdio_found      = 1'b0;
    logic [4:0]  mdio_found_addr = 5'd0;
    logic [31:0] mdio_found_id   = 32'hFFFF_FFFF;
    logic [15:0] mdio_id_hi      = 16'd0;
    logic [15:0] phy_bmsr        = 16'hFFFF;
    logic [15:0] phy_scsr        = 16'hFFFF;
    logic [1:0]  poll_step       = 2'd0; // 0=BMSR(clear LL), 1=BMSR(live), 2=Reg31(PHYCSR)

    always_ff @(posedge clk_100m) begin
        mdio_start <= 1'b0;
        if (rst) begin
            mscan           <= MS_WAIT_SETTLE;
            mdio_phy        <= 5'd0;
            mdio_reg        <= 5'd2;
            mdio_found      <= 1'b0;
            mdio_found_addr <= 5'd0;
            mdio_found_id   <= 32'hFFFF_FFFF;
            mdio_id_hi      <= 16'd0;
            phy_bmsr        <= 16'hFFFF;
            phy_scsr        <= 16'hFFFF;
            poll_step       <= 2'd0;
        end else begin
            case (mscan)
                MS_WAIT_SETTLE: if (phy_mdio_en) mscan <= MS_REQ;
                MS_REQ: if (!mdio_busy) begin
                    mdio_start <= 1'b1;
                    mscan      <= MS_WAIT_START;
                end
                MS_WAIT_START: if (mdio_busy) mscan <= MS_WAIT_DONE;
                MS_WAIT_DONE:  if (!mdio_busy) mscan <= MS_CAPTURE;
                MS_CAPTURE: begin
                    if (!mdio_found) begin
                        if (mdio_reg == 5'd2) begin
                            if (mdio_rdata != 16'hFFFF && mdio_rdata != 16'h0000) begin
                                mdio_id_hi <= mdio_rdata;
                                mdio_reg   <= 5'd3;
                                mscan      <= MS_REQ;
                            end else if (mdio_phy == 5'd31) begin
                                mscan <= MS_DONE;
                            end else begin
                                mdio_phy <= mdio_phy + 5'd1;
                                mscan    <= MS_REQ;
                            end
                        end else begin
                            mdio_found      <= 1'b1;
                            mdio_found_addr <= mdio_phy;
                            mdio_found_id   <= {mdio_id_hi, mdio_rdata};
                            poll_step       <= 2'd0;
                            mdio_reg        <= 5'd1; // BMSR first read
                            mscan           <= MS_REQ;
                        end
                    end else begin
                        case (poll_step)
                            2'd0: begin
                                poll_step <= 2'd1;
                                mdio_reg  <= 5'd1; // BMSR second read (current link status)
                                mscan     <= MS_REQ;
                            end
                            2'd1: begin
                                phy_bmsr  <= mdio_rdata;
                                poll_step <= 2'd2;
                                mdio_reg  <= 5'd31; // LAN8720A PHY Special Control/Status Reg
                                mscan     <= MS_REQ;
                            end
                            default: begin
                                phy_scsr  <= mdio_rdata;
                                poll_step <= 2'd0;
                                mscan     <= MS_POLL_WAIT;
                            end
                        endcase
                    end
                end
                MS_POLL_WAIT: begin
                    if (sec_pulse) begin
                        mdio_phy <= mdio_found_addr;
                        mdio_reg <= 5'd1;
                        mscan    <= MS_REQ;
                    end
                end
                default: ;
            endcase
        end
    end

    // -------------------------------------------------------------------------
    // 4. 1.5 V SSTL15 MIG DDR3-800 (400 MHz, ui_clk=100 MHz) + 4-Address AXI4 R/W Self-Test
    // -------------------------------------------------------------------------
    wire mig_ui_clk, mig_ui_rst, mig_mmcm_locked, mig_calib_done;

    logic [2:0]  m_awid = 3'd0, m_arid = 3'd0;
    logic [28:0] m_awaddr = 29'd0, m_araddr = 29'd0;
    logic        m_awvalid = 1'b0, m_wvalid = 1'b0, m_bready = 1'b1;
    logic        m_arvalid = 1'b0, m_rready = 1'b1;
    logic [63:0] m_wdata = 64'd0;
    wire         m_awready, m_wready, m_bvalid, m_arready, m_rvalid, m_rlast;
    wire  [63:0] m_rdata;
    wire  [1:0]  m_bresp, m_rresp;
    wire  [2:0]  m_bid, m_rid;

    mig_ddr3_1v5 u_mig_ddr3_1v5 (
        .ddr3_dq             (ddr3_dq),
        .ddr3_dqs_n          (ddr3_dqs_n),
        .ddr3_dqs_p          (ddr3_dqs_p),
        .ddr3_addr           (ddr3_addr),
        .ddr3_ba             (ddr3_ba),
        .ddr3_ras_n          (ddr3_ras_n),
        .ddr3_cas_n          (ddr3_cas_n),
        .ddr3_we_n           (ddr3_we_n),
        .ddr3_reset_n        (ddr3_reset_n),
        .ddr3_ck_p           (ddr3_ck_p),
        .ddr3_ck_n           (ddr3_ck_n),
        .ddr3_cke            (ddr3_cke),
        .ddr3_cs_n           (ddr3_cs_n),
        .ddr3_dm             (ddr3_dm),
        .ddr3_odt            (ddr3_odt),
        .sys_clk_i           (clk_200m),
        .clk_ref_i           (clk_200m),
        .ui_clk              (mig_ui_clk),
        .ui_clk_sync_rst     (mig_ui_rst),
        .mmcm_locked         (mig_mmcm_locked),
        .aresetn             (!mig_ui_rst),
        .app_sr_req          (1'b0),
        .app_ref_req         (1'b0),
        .app_zq_req          (1'b0),
        .app_sr_active       (),
        .app_ref_ack         (),
        .app_zq_ack          (),
        .init_calib_complete (mig_calib_done),
        .sys_rst             (!mmcm_locked),
        .s_axi_awid          (m_awid),
        .s_axi_awaddr        (m_awaddr),
        .s_axi_awlen         (8'd0),
        .s_axi_awsize        (3'd3),
        .s_axi_awburst       (2'b01),
        .s_axi_awlock        (1'b0),
        .s_axi_awcache       (4'b0011),
        .s_axi_awprot        (3'b000),
        .s_axi_awqos         (4'd0),
        .s_axi_awvalid       (m_awvalid),
        .s_axi_awready       (m_awready),
        .s_axi_wdata         (m_wdata),
        .s_axi_wstrb         (8'hFF),
        .s_axi_wlast         (1'b1),
        .s_axi_wvalid        (m_wvalid),
        .s_axi_wready        (m_wready),
        .s_axi_bid           (m_bid),
        .s_axi_bresp         (m_bresp),
        .s_axi_bvalid        (m_bvalid),
        .s_axi_bready        (m_bready),
        .s_axi_arid          (m_arid),
        .s_axi_araddr        (m_araddr),
        .s_axi_arlen         (8'd0),
        .s_axi_arsize        (3'd3),
        .s_axi_arburst       (2'b01),
        .s_axi_arlock        (1'b0),
        .s_axi_arcache       (4'b0011),
        .s_axi_arprot        (3'b000),
        .s_axi_arqos         (4'd0),
        .s_axi_arvalid       (m_arvalid),
        .s_axi_arready       (m_arready),
        .s_axi_rid           (m_rid),
        .s_axi_rdata         (m_rdata),
        .s_axi_rresp         (m_rresp),
        .s_axi_rlast         (m_rlast),
        .s_axi_rvalid        (m_rvalid),
        .s_axi_rready        (m_rready)
    );

    typedef enum logic [2:0] {
        DT_WAIT_CAL, DT_WR_ISSUE, DT_WR_WAIT_B, DT_RD_ISSUE, DT_RD_WAIT_R, DT_PASS, DT_FAIL
    } dt_state_t;
    dt_state_t  dt_state = DT_WAIT_CAL;
    logic [1:0] dt_idx   = 2'd0;
    logic       dt_aw_done = 1'b0, dt_w_done = 1'b0;
    logic [1:0] dt_result_ui = 2'd0;

    function automatic logic [28:0] dt_addr_for(input logic [1:0] idx);
        case (idx)
            2'd0: return 29'h0000_0000;
            2'd1: return 29'h0001_0000;
            2'd2: return 29'h1000_0000;
            default: return 29'h1FFF_FFF8;
        endcase
    endfunction

    function automatic logic [63:0] dt_data_for(input logic [1:0] idx);
        case (idx)
            2'd0: return 64'h4646_4646_0123_4567;
            2'd1: return 64'hCAFE_BABE_DEAD_BEEF;
            2'd2: return 64'hA5A5_5A5A_1357_2468;
            default: return 64'h55AA_33CC_9966_F00F;
        endcase
    endfunction

    always_ff @(posedge mig_ui_clk) begin
        if (mig_ui_rst) begin
            dt_state     <= DT_WAIT_CAL;
            dt_idx       <= 2'd0;
            dt_aw_done   <= 1'b0;
            dt_w_done    <= 1'b0;
            m_awvalid    <= 1'b0;
            m_wvalid     <= 1'b0;
            m_arvalid    <= 1'b0;
            dt_result_ui <= 2'd0;
        end else begin
            case (dt_state)
                DT_WAIT_CAL: begin
                    if (mig_calib_done) begin
                        dt_idx     <= 2'd0;
                        m_awaddr   <= dt_addr_for(2'd0);
                        m_wdata    <= dt_data_for(2'd0);
                        m_awvalid  <= 1'b1;
                        m_wvalid   <= 1'b1;
                        dt_aw_done <= 1'b0;
                        dt_w_done  <= 1'b0;
                        dt_state   <= DT_WR_ISSUE;
                    end
                end
                DT_WR_ISSUE: begin
                    if (m_awvalid && m_awready) begin m_awvalid <= 1'b0; dt_aw_done <= 1'b1; end
                    if (m_wvalid  && m_wready)  begin m_wvalid  <= 1'b0; dt_w_done  <= 1'b1; end
                    if ((dt_aw_done || (m_awvalid && m_awready)) && (dt_w_done || (m_wvalid && m_wready))) begin
                        dt_state <= DT_WR_WAIT_B;
                    end
                end
                DT_WR_WAIT_B: begin
                    if (m_bvalid) begin
                        if (m_bresp != 2'b00) begin
                            dt_state     <= DT_FAIL;
                            dt_result_ui <= 2'd2;
                        end else if (dt_idx == 2'd3) begin
                            dt_idx    <= 2'd0;
                            m_araddr  <= dt_addr_for(2'd0);
                            m_arvalid <= 1'b1;
                            dt_state  <= DT_RD_ISSUE;
                        end else begin
                            dt_idx     <= dt_idx + 2'd1;
                            m_awaddr   <= dt_addr_for(dt_idx + 2'd1);
                            m_wdata    <= dt_data_for(dt_idx + 2'd1);
                            m_awvalid  <= 1'b1;
                            m_wvalid   <= 1'b1;
                            dt_aw_done <= 1'b0;
                            dt_w_done  <= 1'b0;
                            dt_state   <= DT_WR_ISSUE;
                        end
                    end
                end
                DT_RD_ISSUE: begin
                    if (m_arvalid && m_arready) begin
                        m_arvalid <= 1'b0;
                        dt_state  <= DT_RD_WAIT_R;
                    end
                end
                DT_RD_WAIT_R: begin
                    if (m_rvalid) begin
                        if (m_rresp != 2'b00 || m_rdata != dt_data_for(dt_idx)) begin
                            dt_state     <= DT_FAIL;
                            dt_result_ui <= 2'd2;
                        end else if (dt_idx == 2'd3) begin
                            dt_state     <= DT_PASS;
                            dt_result_ui <= 2'd1;
                        end else begin
                            dt_idx    <= dt_idx + 2'd1;
                            m_araddr  <= dt_addr_for(dt_idx + 2'd1);
                            m_arvalid <= 1'b1;
                            dt_state  <= DT_RD_ISSUE;
                        end
                    end
                end
                default: ;
            endcase
        end
    end

    (* ASYNC_REG = "TRUE" *) logic cal_s1 = 1'b0, cal_s2 = 1'b0;
    (* ASYNC_REG = "TRUE" *) logic [1:0] rw_s1 = 2'd0, rw_s2 = 2'd0;
    always_ff @(posedge clk_100m) begin
        cal_s1 <= mig_calib_done; cal_s2 <= cal_s1;
        rw_s1  <= dt_result_ui;   rw_s2  <= rw_s1;
    end

    // -------------------------------------------------------------------------
    // 5. Minimal 115200 8N1 UART TX Report Printer
    // "PROBE3 P20=X QSPI=XXXXXX PHY=AA:RRRRRRRR BMSR=XXXX SCSR=XXXX CRS=XXXX DDR15=C/R\r\n" (81 chars)
    // -------------------------------------------------------------------------
    localparam int BAUD_DIV = SYS_CLK_HZ / UART_BAUD;
    logic        tx_req   = 1'b0;
    logic [7:0]  tx_byte  = 8'd0;
    logic        tx_busy  = 1'b0;
    logic [9:0]  tx_shift = 10'h3FF;
    logic [3:0]  tx_bits  = 4'd0;
    logic [15:0] tx_cnt   = 16'd0;
    assign uart_txd = tx_shift[0];

    always_ff @(posedge clk_100m) begin
        if (rst) begin
            tx_busy  <= 1'b0;
            tx_shift <= 10'h3FF;
            tx_bits  <= 4'd0;
            tx_cnt   <= 16'd0;
        end else if (!tx_busy) begin
            if (tx_req) begin
                tx_busy  <= 1'b1;
                tx_shift <= {1'b1, tx_byte, 1'b0};
                tx_bits  <= 4'd10;
                tx_cnt   <= 16'd0;
            end
        end else if (tx_cnt == BAUD_DIV - 1) begin
            tx_cnt   <= 16'd0;
            tx_shift <= {1'b1, tx_shift[9:1]};
            if (tx_bits == 4'd1) tx_busy <= 1'b0;
            else tx_bits <= tx_bits - 4'd1;
        end else begin
            tx_cnt <= tx_cnt + 16'd1;
        end
    end

    function automatic logic [7:0] hex_ch(input logic [3:0] v);
        return (v < 4'd10) ? (8'h30 + {4'd0, v}) : (8'h41 + {4'd0, v - 4'd10});
    endfunction

    logic [6:0] msg_idx  = 7'd0;
    logic       printing = 1'b0;

    function automatic logic [7:0] msg_char(input logic [6:0] i);
        case (i)
            7'd0:  return "P"; 7'd1:  return "R"; 7'd2:  return "O"; 7'd3:  return "B"; 7'd4:  return "E"; 7'd5:  return "3"; 7'd6: return " ";
            7'd7:  return "P"; 7'd8:  return "2"; 7'd9:  return "0"; 7'd10: return "=";
            7'd11: return btn_p20_raw ? "1" : "0";
            7'd12: return " "; 7'd13: return "Q"; 7'd14: return "S"; 7'd15: return "P"; 7'd16: return "I"; 7'd17: return "=";
            7'd18: return hex_ch(qspi_jedec[23:20]); 7'd19: return hex_ch(qspi_jedec[19:16]);
            7'd20: return hex_ch(qspi_jedec[15:12]); 7'd21: return hex_ch(qspi_jedec[11:8]);
            7'd22: return hex_ch(qspi_jedec[7:4]);   7'd23: return hex_ch(qspi_jedec[3:0]);
            7'd24: return " "; 7'd25: return "P"; 7'd26: return "H"; 7'd27: return "Y"; 7'd28: return "=";
            7'd29: return hex_ch({3'd0, mdio_found_addr[4]});
            7'd30: return hex_ch(mdio_found_addr[3:0]);
            7'd31: return ":";
            7'd32: return hex_ch(mdio_found_id[31:28]); 7'd33: return hex_ch(mdio_found_id[27:24]);
            7'd34: return hex_ch(mdio_found_id[23:20]); 7'd35: return hex_ch(mdio_found_id[19:16]);
            7'd36: return hex_ch(mdio_found_id[15:12]); 7'd37: return hex_ch(mdio_found_id[11:8]);
            7'd38: return hex_ch(mdio_found_id[7:4]);   7'd39: return hex_ch(mdio_found_id[3:0]);
            7'd40: return " "; 7'd41: return "B"; 7'd42: return "M"; 7'd43: return "S"; 7'd44: return "R"; 7'd45: return "=";
            7'd46: return hex_ch(phy_bmsr[15:12]); 7'd47: return hex_ch(phy_bmsr[11:8]);
            7'd48: return hex_ch(phy_bmsr[7:4]);   7'd49: return hex_ch(phy_bmsr[3:0]);
            7'd50: return " "; 7'd51: return "S"; 7'd52: return "C"; 7'd53: return "S"; 7'd54: return "R"; 7'd55: return "=";
            7'd56: return hex_ch(phy_scsr[15:12]); 7'd57: return hex_ch(phy_scsr[11:8]);
            7'd58: return hex_ch(phy_scsr[7:4]);   7'd59: return hex_ch(phy_scsr[3:0]);
            7'd60: return " "; 7'd61: return "C"; 7'd62: return "R"; 7'd63: return "S"; 7'd64: return "=";
            7'd65: return hex_ch(crs_c2[15:12]); 7'd66: return hex_ch(crs_c2[11:8]);
            7'd67: return hex_ch(crs_c2[7:4]);   7'd68: return hex_ch(crs_c2[3:0]);
            7'd69: return " "; 7'd70: return "D"; 7'd71: return "D"; 7'd72: return "R"; 7'd73: return "1"; 7'd74: return "5"; 7'd75: return "=";
            7'd76: return cal_s2 ? "1" : "0";
            7'd77: return "/";
            7'd78: return (rw_s2 == 2'd1) ? "P" : ((rw_s2 == 2'd2) ? "F" : "0");
            7'd79: return 8'h0D; // '\r'
            7'd80: return 8'h0A; // '\n'
            default: return 8'h20;
        endcase
    endfunction

    always_ff @(posedge clk_100m) begin
        tx_req <= 1'b0;
        if (rst) begin
            printing <= 1'b0;
            msg_idx  <= 7'd0;
        end else if (sec_pulse && !printing) begin
            printing <= 1'b1;
            msg_idx  <= 7'd0;
        end else if (printing && !tx_busy && !tx_req) begin
            tx_byte <= msg_char(msg_idx);
            tx_req  <= 1'b1;
            if (msg_idx == 7'd80) printing <= 1'b0;
            else msg_idx <= msg_idx + 7'd1;
        end
    end

    // LEDs: [23]=hb, [22]=qspi_done, [21]=mdio_found, [20]=phy_link_up, [19]=cal_s2, [18]=(rw==PASS), [17:0]=sw[17:0]
    logic hb = 1'b0;
    always_ff @(posedge clk_100m) if (sec_pulse) hb <= ~hb;
    wire phy_link_up = mdio_found && phy_bmsr[2];
    assign led = {hb, qspi_done, mdio_found, phy_link_up, cal_s2, (rw_s2 == 2'd1), sw[17:0]};

    wire _unused = uart_rxd ^ eth_rx_er ^ (^eth_rxd) ^ USE_STARTUPE2;
endmodule
