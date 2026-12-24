`timescale 1ns/1ps

// Minisys Ethernet Subsystem Top (0x1001_0000 .. 0x1001_FFFF, Frozen SPEC v1.1 §3, IV3.2 RMII rev).
// Integrates:
//   - 64-bit CPU MMIO CSRs (0x0000..0x0054) + 2 KiB TX/RX direct slot windows (0x1000..0x1FFF)
//   - Dual-clock MTU 1500 8-slot queues (eth_packet_queue_mtu1500, 8 RAMB36 total)
//   - eth_mac (with independent rx_dropped counter) + eth_rx_checksum
//   - eth_rmii_bridge (50 MHz RMII v1.2 for SMSC LAN8720A, 100M/10M)
//   - eth_mdio (Clause 22 master, MDC <= 2.5 MHz)
module eth_minisys_top #(
    parameter int MDIO_CLK_DIV   = 25
) (
    input  logic        cpu_clk,
    input  logic        cpu_reset,

    // 64-bit synchronous MMIO slave (1-cycle read latency for both CSRs & RX_SLOT_WIN BRAM)
    input  logic        mmio_valid,
    input  logic        mmio_write,
    input  logic [15:0] mmio_addr,
    input  logic [63:0] mmio_wdata,
    input  logic [7:0]  mmio_wmask,
    output logic [63:0] mmio_rdata,
    output logic        mmio_rvalid,
    output logic        irq,

    // 50 MHz Ethernet RMII clock domain (SMSC LAN8720A)
    input  logic        eth_clk,
    input  logic        eth_async_reset,
    output logic        rmii_tx_en,
    output logic [1:0]  rmii_txd,
    input  logic        rmii_crs_dv,
    input  logic [1:0]  rmii_rxd,
    input  logic        rmii_rx_er,

    // Clause 22 MDIO pins (for FPGA IOBUF)
    output logic        mdc,
    output logic        mdio_o,
    output logic        mdio_t,
    input  logic        mdio_i
);
    localparam logic [13:0] DEFAULT_MAX_FRAME = 14'd1522;
    localparam logic [13:0] MAX_TX_LEN        = 14'd1518;

    // -------------------------------------------------------------------------
    // CPU-domain registers
    // -------------------------------------------------------------------------
    logic        ctrl_soft_reset;
    logic        ctrl_promisc;
    logic [1:0]  ctrl_pcs_mode;
    logic        ctrl_an_restart;
    logic        ctrl_cnt_clear;
    logic [2:0]  irq_status;
    logic [2:0]  irq_enable;
    logic [31:0] mac_lo;
    logic [15:0] mac_hi;
    logic [13:0] tx_meta_len;
    logic        tx_meta_ip_patch;
    logic        tx_meta_l4_patch;
    logic [13:0] tx_meta_l4_off;
    logic [15:0] tx_csum_l4;
    logic [15:0] tx_csum_ip;

    // MDIO registers
    logic [4:0]  mdio_phy_addr;
    logic [4:0]  mdio_reg_addr;
    logic        mdio_is_write;
    logic        mdio_start_pulse;
    logic [15:0] mdio_wdata;
    logic [15:0] mdio_rdata;
    logic        mdio_busy;

    eth_mdio #(.CLK_DIV(MDIO_CLK_DIV)) u_mdio (
        .clk      (cpu_clk),
        .reset    (cpu_reset),
        .start    (mdio_start_pulse),
        .is_write (mdio_is_write),
        .phy_addr (mdio_phy_addr),
        .reg_addr (mdio_reg_addr),
        .wdata    (mdio_wdata),
        .rdata    (mdio_rdata),
        .busy     (mdio_busy),
        .mdc      (mdc),
        .mdio_o   (mdio_o),
        .mdio_t   (mdio_t),
        .mdio_i   (mdio_i)
    );

    // -------------------------------------------------------------------------
    // Reset & CDC between cpu_clk and eth_clk
    // -------------------------------------------------------------------------
    logic eth_reset;
    eth_reset_sync u_eth_rst_sync (
        .clk         (eth_clk),
        .async_reset (eth_async_reset || ctrl_soft_reset),
        .reset       (eth_reset)
    );

    // Bundle control + MAC config (53 bits) via eth_cdc into eth_clk domain
    wire [52:0] cfg_cpu = {ctrl_cnt_clear, ctrl_an_restart, ctrl_pcs_mode, ctrl_promisc, mac_hi, mac_lo};
    logic [52:0] cfg_cpu_sent;
    logic        cfg_resend_pending;
    // Observe ETH-domain reset in the CPU domain.  ctrl_soft_reset is already
    // synchronous to cpu_clk; eth_reset is stretched by eth_reset_sync and is
    // synchronized here so its level is never missed between CPU clocks.
    (* ASYNC_REG = "TRUE" *) logic eth_reset_cpu_meta, eth_reset_cpu_sync;
    always_ff @(posedge cpu_clk) begin
        if (cpu_reset) begin
            eth_reset_cpu_meta <= 1'b0;
            eth_reset_cpu_sync <= 1'b0;
        end else begin
            eth_reset_cpu_meta <= eth_reset;
            eth_reset_cpu_sync <= eth_reset_cpu_meta;
        end
    end
    wire cfg_reset_active = cpu_reset || ctrl_soft_reset || eth_reset_cpu_sync;
    wire         cfg_dirty = (cfg_cpu != cfg_cpu_sent) || cfg_resend_pending;
    logic        cfg_cdc_ready;
    logic [52:0] cfg_eth;

    eth_cdc #(.WIDTH(53), .RESET_VALUE(53'd0)) u_cfg_cdc (
        .s_clk   (cpu_clk),
        .s_reset (cfg_reset_active),
        .s_valid (cfg_dirty),
        .s_data  (cfg_cpu),
        .s_ready (cfg_cdc_ready),
        .d_clk   (eth_clk),
        .d_reset (eth_reset),
        .d_data  (cfg_eth)
    );

    // After any ETH-domain reset, resend the live CSR snapshot even if the
    // CPU never rewrites a CSR.  Clearing cfg_cpu_sent ensures recovery uses
    // the current persistent configuration, not a stale mailbox payload.
    always_ff @(posedge cpu_clk) begin
        if (cpu_reset) begin
            cfg_cpu_sent       <= 53'd0;
            cfg_resend_pending <= 1'b0;
        end else if (cfg_reset_active) begin
            cfg_cpu_sent       <= 53'd0;
            cfg_resend_pending <= 1'b1;
        end else if (cfg_dirty && cfg_cdc_ready) begin
            cfg_cpu_sent       <= cfg_cpu;
            cfg_resend_pending <= 1'b0;
        end
    end

    wire [47:0] eth_mac_addr    = cfg_eth[47:0];
    wire        eth_promisc     = cfg_eth[48];
    wire [1:0]  eth_pcs_mode    = cfg_eth[50:49];
    wire        eth_an_restart  = cfg_eth[51];
    wire        eth_cnt_clear   = cfg_eth[52];

    // -------------------------------------------------------------------------
    // 50 MHz RMII v1.2 Bridge (SMSC LAN8720A) -> eth_mac byte-enable GMII
    //   ctrl_pcs_mode[0]: 0 = 100 Mbps (default), 1 = 10 Mbps
    // -------------------------------------------------------------------------
    logic        gmii_tx_en, gmii_tx_ready, gmii_tx_ce;
    logic [7:0]  gmii_tx_d;
    logic        gmii_rx_dv, gmii_rx_er, gmii_rx_ce;
    logic [7:0]  gmii_rx_d;
    logic        mac_100m_mode;

    wire         eth_speed_10m      = eth_pcs_mode[0];
    wire         pcs_link_up        = 1'b1;            // RMII MAC always enabled; PHY link via MDIO BMSR
    wire         sgmii_100m         = !eth_speed_10m;  // Reports 100M vs 10M in STATUS[1]
    wire         an_complete        = 1'b1;
    wire [2:0]   an_state           = 3'd4;
    wire [15:0]  rx_partner_ability = 16'd0;
    wire [15:0]  rx_code_err_cnt    = 16'd0;
    wire [15:0]  rx_disp_err_cnt    = 16'd0;
    wire         _unused_eth_cfg    = eth_pcs_mode[1] ^ eth_an_restart ^ eth_cnt_clear;

    eth_rmii_bridge u_rmii (
        .clk           (eth_clk),
        .reset         (eth_reset),
        .speed_10m     (eth_speed_10m),
        .gmii_tx_en    (gmii_tx_en),
        .gmii_tx_d     (gmii_tx_d),
        .gmii_tx_ready (gmii_tx_ready),
        .gmii_tx_ce    (gmii_tx_ce),
        .gmii_rx_dv    (gmii_rx_dv),
        .gmii_rx_er    (gmii_rx_er),
        .gmii_rx_d     (gmii_rx_d),
        .gmii_rx_ce    (gmii_rx_ce),
        .mac_100m_mode (mac_100m_mode),
        .rmii_tx_en    (rmii_tx_en),
        .rmii_txd      (rmii_txd),
        .rmii_crs_dv   (rmii_crs_dv),
        .rmii_rxd      (rmii_rxd),
        .rmii_rx_er    (rmii_rx_er)
    );

    // -------------------------------------------------------------------------
    // MTU 1500 Dual-Clock 8-Slot Packet Queues (8 RAMB36 total)
    // -------------------------------------------------------------------------
    // TX metadata = 62 bits: {tx_ip_checksum[15:0], tx_checksum[15:0], tx_store[13:0], tx_patch, tx_ip_patch, tx_len[13:0]}
    wire [13:0] tx_len_clamped = (tx_meta_len > MAX_TX_LEN) ? MAX_TX_LEN : tx_meta_len;
    wire [61:0] tx_wr_meta = {tx_csum_ip, tx_csum_l4, tx_meta_l4_off, tx_meta_l4_patch, tx_meta_ip_patch, tx_len_clamped};
    logic [61:0] tx_rd_meta;

    wire is_tx_win = (mmio_addr[15:11] == 5'b0001_0); // 0x1000..0x17FF
    wire is_rx_win = (mmio_addr[15:11] == 5'b0001_1); // 0x1800..0x1FFF
    wire is_csr    = (mmio_addr[15:8]  == 8'h00);     // 0x0000..0x00FF

    logic        tx_commit_pulse, rx_pop_pulse;
    logic        tx_space, tx_avail_eth;
    logic [3:0]  tx_free_cpu, _unused_tx_rd_cnt;
    logic        mac_tx_pop, mac_tx_rd;
    logic [10:0] mac_tx_addr;
    logic [63:0] mac_tx_data;

    eth_packet_queue_mtu1500 #(
        .META_WIDTH       (62),
        .REGISTER_SPACE   (1'b1),
        .WITH_BYTE_ENABLE (1'b1)
    ) u_tx_queue (
        .wr_clk    (cpu_clk),
        .wr_reset  (cpu_reset || ctrl_soft_reset),
        .wr        (mmio_valid && mmio_write && is_tx_win),
        .wr_mask   (mmio_wmask),
        .push      (tx_commit_pulse),
        .wr_addr   (mmio_addr[10:3]),
        .wr_data   (mmio_wdata),
        .wr_meta   (tx_wr_meta),
        .space     (tx_space),
        .wr_free   (tx_free_cpu),
        .rd_clk    (eth_clk),
        .rd_reset  (eth_reset),
        .rd        (mac_tx_rd),
        .pop       (mac_tx_pop),
        .rd_addr   (mac_tx_addr[7:0]),
        .rd_data   (mac_tx_data),
        .rd_meta   (tx_rd_meta),
        .available (tx_avail_eth),
        .rd_count  (_unused_tx_rd_cnt)
    );

    logic        mac_rx_space, mac_rx_wr, mac_rx_push;
    logic [10:0] mac_rx_addr;
    logic [63:0] mac_rx_data;
    logic [13:0] mac_rx_len;
    logic [1:0]  mac_rx_csum_ok;
    logic [31:0] mac_tx_frames, mac_rx_frames, mac_rx_errors, mac_rx_dropped;

    logic [63:0] rx_win_rdata;
    logic [15:0] rx_rd_meta;
    logic        rx_avail_cpu;
    logic [3:0]  rx_count_cpu, _unused_rx_wr_free;

    eth_packet_queue_mtu1500 #(
        .META_WIDTH       (16),
        .REGISTER_SPACE   (1'b1),
        .WITH_BYTE_ENABLE (1'b0)
    ) u_rx_queue (
        .wr_clk    (eth_clk),
        .wr_reset  (eth_reset),
        .wr        (mac_rx_wr),
        .wr_mask   (8'hFF),
        .push      (mac_rx_push),
        .wr_addr   (mac_rx_addr[7:0]),
        .wr_data   (mac_rx_data),
        .wr_meta   ({mac_rx_csum_ok, mac_rx_len}),
        .space     (mac_rx_space),
        .wr_free   (_unused_rx_wr_free),
        .rd_clk    (cpu_clk),
        .rd_reset  (cpu_reset || ctrl_soft_reset),
        .rd        (mmio_valid && !mmio_write && is_rx_win),
        .pop       (rx_pop_pulse),
        .rd_addr   (mmio_addr[10:3]),
        .rd_data   (rx_win_rdata),
        .rd_meta   (rx_rd_meta),
        .available (rx_avail_cpu),
        .rd_count  (rx_count_cpu)
    );

    logic _unused_mac_addr_hi;
    assign _unused_mac_addr_hi = ^{mac_tx_addr[10:8], mac_rx_addr[10:8], _unused_tx_rd_cnt, _unused_rx_wr_free};

    eth_mac u_mac (
        .clk            (eth_clk),
        .reset          (eth_reset),
        .max_frame      (DEFAULT_MAX_FRAME),
        .mac_address    (eth_mac_addr),
        .promisc        (eth_promisc),
        .tx_valid       (tx_avail_eth && pcs_link_up),
        .tx_len         (tx_rd_meta[13:0]),
        .tx_ip_patch    (tx_rd_meta[14]),
        .tx_patch       (tx_rd_meta[15]),
        .tx_store       (tx_rd_meta[29:16]),
        .tx_checksum    (tx_rd_meta[45:30]),
        .tx_ip_checksum (tx_rd_meta[61:46]),
        .tx_pop         (mac_tx_pop),
        .tx_rd          (mac_tx_rd),
        .tx_addr        (mac_tx_addr),
        .tx_data        (mac_tx_data),
        .rx_space       (mac_rx_space),
        .rx_wr          (mac_rx_wr),
        .rx_addr        (mac_rx_addr),
        .rx_data        (mac_rx_data),
        .rx_push        (mac_rx_push),
        .rx_len         (mac_rx_len),
        .rx_checksum_ok (mac_rx_csum_ok),
        .gmii_tx_en     (gmii_tx_en),
        .gmii_tx_d      (gmii_tx_d),
        .gmii_tx_ready  (gmii_tx_ready),
        .gmii_rx_dv     (gmii_rx_dv),
        .gmii_rx_er     (gmii_rx_er),
        .gmii_rx_d      (gmii_rx_d),
        .gmii_tx_ce     (gmii_tx_ce),
        .sgmii_100m     (mac_100m_mode),
        .gmii_rx_ce     (gmii_rx_ce),
        .tx_frames      (mac_tx_frames),
        .rx_frames      (mac_rx_frames),
        .rx_errors      (mac_rx_errors),
        .rx_dropped     (mac_rx_dropped)
    );

    // -------------------------------------------------------------------------
    // Status & statistics snapshot CDC (eth_clk -> cpu_clk via eth_cdc)
    // -------------------------------------------------------------------------
    wire [181:0] stat_eth = {
        rx_partner_ability,
        rx_disp_err_cnt,
        rx_code_err_cnt,
        mac_rx_dropped,
        mac_rx_errors,
        mac_rx_frames,
        mac_tx_frames,
        an_state,
        an_complete,
        sgmii_100m,
        pcs_link_up
    };
    logic [181:0] stat_cpu;
    logic         _unused_stat_ready;

    eth_cdc #(.WIDTH(182), .RESET_VALUE(182'd0)) u_stat_cdc (
        .s_clk   (eth_clk),
        .s_reset (eth_reset),
        .s_valid (1'b1),
        .s_data  (stat_eth),
        .s_ready (_unused_stat_ready),
        .d_clk   (cpu_clk),
        .d_reset (cpu_reset),
        .d_data  (stat_cpu)
    );

    wire        st_pcs_link_up    = stat_cpu[0];
    wire        st_sgmii_100m     = stat_cpu[1];
    wire        st_an_complete    = stat_cpu[2];
    wire [2:0]  st_an_state       = stat_cpu[5:3];
    wire [31:0] st_tx_frames      = stat_cpu[37:6];
    wire [31:0] st_rx_frames      = stat_cpu[69:38];
    wire [31:0] st_rx_errors      = stat_cpu[101:70];
    wire [31:0] st_rx_dropped     = stat_cpu[133:102];
    wire [31:0] st_pcs_err_cnt    = stat_cpu[165:134]; // [31:16] disp, [15:0] code
    wire [15:0] st_partner_abil   = stat_cpu[181:166];

    // -------------------------------------------------------------------------
    // CPU MMIO CSR read/write logic (32-bit CSRs + 64-bit RX_SLOT_WIN mux)
    // -------------------------------------------------------------------------
    wire [31:0] csr_wdata = mmio_addr[2] ? mmio_wdata[63:32] : mmio_wdata[31:0];
    logic       prev_link_up;
    logic       rd_was_rx_win;
    logic [31:0] csr_rdata_q;

    assign irq = |(irq_status & irq_enable);

    always_ff @(posedge cpu_clk) begin
        if (cpu_reset) begin
            ctrl_soft_reset  <= 1'b0;
            ctrl_promisc     <= 1'b0;
            ctrl_pcs_mode    <= 2'b00;
            ctrl_an_restart  <= 1'b0;
            ctrl_cnt_clear   <= 1'b0;
            irq_status       <= 3'b000;
            irq_enable       <= 3'b000;
            mac_lo           <= 32'h4646_0002;
            mac_hi           <= 16'h0246;
            tx_meta_len      <= 14'd0;
            tx_meta_ip_patch <= 1'b0;
            tx_meta_l4_patch <= 1'b0;
            tx_meta_l4_off   <= 14'd0;
            tx_csum_l4       <= 16'd0;
            tx_csum_ip       <= 16'd0;
            mdio_phy_addr    <= 5'd0;
            mdio_reg_addr    <= 5'd0;
            mdio_is_write    <= 1'b0;
            mdio_start_pulse <= 1'b0;
            mdio_wdata       <= 16'd0;
            tx_commit_pulse  <= 1'b0;
            rx_pop_pulse     <= 1'b0;
            prev_link_up     <= 1'b0;
            mmio_rvalid      <= 1'b0;
            rd_was_rx_win    <= 1'b0;
            csr_rdata_q      <= 32'd0;
        end else begin
            tx_commit_pulse  <= 1'b0;
            rx_pop_pulse     <= 1'b0;
            mdio_start_pulse <= 1'b0;
            mmio_rvalid      <= mmio_valid && !mmio_write;
            rd_was_rx_win    <= is_rx_win;
            prev_link_up     <= st_pcs_link_up;

            // Latch sticky IRQ status bits
            if (rx_avail_cpu)                  irq_status[0] <= 1'b1;
            if (tx_space)                      irq_status[1] <= 1'b1;
            if (st_pcs_link_up != prev_link_up) irq_status[2] <= 1'b1;

            if (mmio_valid && mmio_write && is_csr) begin
                case (mmio_addr[7:2])
                    6'h00: begin // 0x0000 CTRL
                        ctrl_soft_reset <= csr_wdata[0];
                        ctrl_promisc    <= csr_wdata[1];
                        ctrl_pcs_mode   <= csr_wdata[3:2];
                        ctrl_an_restart <= csr_wdata[4];
                        ctrl_cnt_clear  <= csr_wdata[5];
                    end
                    6'h02: begin // 0x0008 IRQ_STATUS (RW1C)
                        irq_status <= irq_status & ~csr_wdata[2:0];
                    end
                    6'h03: begin // 0x000C IRQ_ENABLE
                        irq_enable <= csr_wdata[2:0];
                    end
                    6'h04: mac_lo <= csr_wdata;       // 0x0010 MAC_LO
                    6'h05: mac_hi <= csr_wdata[15:0]; // 0x0014 MAC_HI
                    6'h06: begin // 0x0018 TX_META
                        tx_meta_len      <= csr_wdata[13:0];
                        tx_meta_ip_patch <= csr_wdata[14];
                        tx_meta_l4_patch <= csr_wdata[15];
                        tx_meta_l4_off   <= csr_wdata[29:16];
                    end
                    6'h07: begin // 0x001C TX_CSUM
                        tx_csum_l4 <= csr_wdata[15:0];
                        tx_csum_ip <= csr_wdata[31:16];
                    end
                    6'h08: begin // 0x0020 TX_COMMIT
                        if (csr_wdata[0]) tx_commit_pulse <= 1'b1;
                    end
                    6'h0A: begin // 0x0028 RX_POP
                        if (csr_wdata[0]) rx_pop_pulse <= 1'b1;
                    end
                    6'h0C: begin // 0x0030 MDIO_CTRL
                        mdio_phy_addr <= csr_wdata[4:0];
                        mdio_reg_addr <= csr_wdata[9:5];
                        mdio_is_write <= csr_wdata[10];
                        if (csr_wdata[11] && !mdio_busy) mdio_start_pulse <= 1'b1;
                    end
                    6'h0D: mdio_wdata <= csr_wdata[15:0]; // 0x0034 MDIO_DATA
                    default: ;
                endcase
            end

            if (mmio_valid && !mmio_write && is_csr) begin
                case (mmio_addr[7:2])
                    6'h00: csr_rdata_q <= {26'd0, ctrl_cnt_clear, ctrl_an_restart, ctrl_pcs_mode, ctrl_promisc, ctrl_soft_reset};
                    6'h01: csr_rdata_q <= {16'd0, tx_free_cpu, rx_count_cpu, st_an_state, tx_space, rx_avail_cpu, st_an_complete, st_sgmii_100m, st_pcs_link_up};
                    6'h02: csr_rdata_q <= {29'd0, irq_status};
                    6'h03: csr_rdata_q <= {29'd0, irq_enable};
                    6'h04: csr_rdata_q <= mac_lo;
                    6'h05: csr_rdata_q <= {16'd0, mac_hi};
                    6'h06: csr_rdata_q <= {2'd0, tx_meta_l4_off, tx_meta_l4_patch, tx_meta_ip_patch, tx_meta_len};
                    6'h07: csr_rdata_q <= {tx_csum_ip, tx_csum_l4};
                    6'h09: csr_rdata_q <= {rx_avail_cpu, 15'd0, rx_rd_meta[15:14], rx_rd_meta[13:0]}; // 0x0024 RX_META
                    6'h0C: csr_rdata_q <= {mdio_busy, 20'd0, mdio_is_write, mdio_reg_addr, mdio_phy_addr};
                    6'h0D: csr_rdata_q <= {16'd0, mdio_rdata};
                    6'h10: csr_rdata_q <= st_tx_frames;       // 0x0040 STAT_TX_FRAMES
                    6'h11: csr_rdata_q <= st_rx_frames;       // 0x0044 STAT_RX_FRAMES
                    6'h12: csr_rdata_q <= st_rx_errors;       // 0x0048 STAT_RX_ERRORS
                    6'h13: csr_rdata_q <= st_rx_dropped;      // 0x004C STAT_RX_DROPPED
                    6'h14: csr_rdata_q <= st_pcs_err_cnt;     // 0x0050 STAT_PCS_ERR_CNT
                    6'h15: csr_rdata_q <= {16'd0, st_partner_abil}; // 0x0054 STAT_RX_PARTNER_ABILITY
                    default: csr_rdata_q <= 32'd0;
                endcase
            end
        end
    end

    assign mmio_rdata = rd_was_rx_win ? rx_win_rdata : {csr_rdata_q, csr_rdata_q};
endmodule
