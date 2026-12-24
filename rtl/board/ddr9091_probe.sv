// Volatile Minisys DDR3 test. Two full 512 MiB write/read passes, 64 B bursts.
module ddr9091_probe (
    input wire sys_clk_100m,
    output logic uart_txd,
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
    wire clk_mig_sys, clk_ref_200m, mmcm_locked;
    clk_wiz_probe u_clk (.clk_in1(sys_clk_100m), .reset(1'b0), .locked(mmcm_locked),
        .clk_out1(clk_mig_sys), .clk_out2(), .clk_out3(), .clk_out4(), .clk_out5(clk_ref_200m));
    logic [2:0] beat;
    wire mig_ui_clk, mig_ui_rst, mig_mmcm_locked, mig_calib_done;

    logic [2:0]  m_awid = 3'd0, m_arid = 3'd0;
    logic [28:0] m_awaddr, m_araddr;
    logic        m_awvalid, m_wvalid, m_bready = 1'b1;
    logic        m_arvalid, m_rready = 1'b1;
    logic [63:0] m_wdata;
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
        .sys_clk_i           (clk_mig_sys),
        .clk_ref_i           (clk_ref_200m),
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
        .device_temp         (),
        .sys_rst             (!mmcm_locked),
        .s_axi_awid          (m_awid),
        .s_axi_awaddr        (m_awaddr),
        .s_axi_awlen         (8'd7),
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
        .s_axi_wlast         (&beat),
        .s_axi_wvalid        (m_wvalid),
        .s_axi_wready        (m_wready),
        .s_axi_bid           (m_bid),
        .s_axi_bresp         (m_bresp),
        .s_axi_bvalid        (m_bvalid),
        .s_axi_bready        (m_bready),
        .s_axi_arid          (m_arid),
        .s_axi_araddr        (m_araddr),
        .s_axi_arlen         (8'd7),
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

    typedef enum logic [2:0] {CAL, AW, W, B, AR, R, PASS, FAIL} phase_t;
    phase_t phase = CAL;
    logic [22:0] line;
    logic pass_id;
    wire [22:0] index = line ^ (pass_id ? 23'h52a5c3 : 23'd0);
    wire [25:0] word_id = {index,beat};
    wire [63:0] pattern = {6'h2a,word_id,6'h15,~word_id} ^
                          {26'h16cd233,12'h53b,word_id[12:0],word_id[25:13]} ^ {64{pass_id}};
    always_comb begin
        m_awaddr = {index,6'd0};
        m_araddr = m_awaddr;
        m_awvalid = phase == AW;
        m_arvalid = phase == AR;
        m_wvalid = phase == W;
        m_wdata = pattern;
    end
    always_ff @(posedge mig_ui_clk) begin
        if (mig_ui_rst) begin
            phase <= CAL;
            line <= 0;
            beat <= 0;
            pass_id <= 0;
        end else if (phase != CAL && !mig_calib_done) phase <= FAIL;
        else case (phase)
            CAL: if (mig_calib_done) phase <= AW;
            AW: if (m_awready) phase <= W;
            W: if (m_wready) begin
                beat <= beat + 1'b1;
                if (&beat) phase <= B;
            end
            B: if (m_bvalid) begin
                line <= line + 1'b1;
                if (m_bresp != 0 || m_bid != 0) phase <= FAIL;
                else phase <= (&line) ? AR : AW;
            end
            AR: if (m_arready) phase <= R;
            R: if (m_rvalid) begin
                beat <= beat + 1'b1;
                if (m_rresp != 0 || m_rid != 0 || m_rlast != (&beat) || m_rdata != pattern)
                    phase <= FAIL;
                else if (&beat) begin
                    line <= line + 1'b1;
                    if (!(&line)) phase <= AR;
                    else if (pass_id) phase <= PASS;
                    else begin
                        pass_id <= 1;
                        phase <= AW;
                    end
                end
            end
            PASS: phase <= PASS;
            default: phase <= FAIL;
        endcase
    end

    // D93 W0/R0/W1/R1/P1/Fx, 115200 8N1. Latch status at frame start.
    logic [23:0] interval;
    logic [9:0] baud;
    logic [3:0] bit_idx;
    logic [3:0] pos;
    logic [63:0] msg;
    wire [7:0] status_char = phase == PASS ? "P" : phase == FAIL ? "F" :
        phase == CAL ? "C" : (phase == AR || phase == R) ? "R" : "W";
    always_ff @(posedge mig_ui_clk) begin
        if (mig_ui_rst) begin
            interval <= 0;
            baud <= 0;
            pos <= 8;
            bit_idx <= 0;
            uart_txd <= 1;
        end else begin
            interval <= interval + 1'b1;
            if (&interval) begin
                msg <= {"D93 ", status_char, (pass_id ? 8'h31 : 8'h30), 16'h0d0a};
                pos <= 0;
            end else if (pos < 8) begin
                if (baud != 0) baud <= baud - 1'b1;
                else begin
                    baud <= 788;
                    if (bit_idx == 0) uart_txd <= 0;
                    else if (bit_idx == 9) uart_txd <= 1;
                    else uart_txd <= msg[6'd55 + {2'b00,bit_idx}];
                    if (bit_idx == 9) begin
                        bit_idx <= 0;
                        pos <= pos + 1'b1;
                        msg <= msg << 8;
                    end else bit_idx <= bit_idx + 1'b1;
                end
            end
        end
    end
endmodule
