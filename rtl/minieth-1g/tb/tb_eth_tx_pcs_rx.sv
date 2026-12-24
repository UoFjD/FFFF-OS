`timescale 1ns/1ps

module tb_eth_tx_pcs_rx;

    logic clk = 1'b0;
    always #4 clk = ~clk; // 125 MHz

    logic        rst_n;
    logic [1:0]  pcs_mode;
    logic        an_restart;
    logic        cnt_clear;
    logic        tx_gen_en;
    logic        tx_oneshot;

    logic        gmii_tx_en;
    logic [7:0]  gmii_tx_d;
    logic        gmii_tx_ready;
    logic        gmii_tx_ce;
    logic        gmii_rx_dv;
    logic        gmii_rx_er;
    logic [7:0]  gmii_rx_d;
    logic        gmii_rx_ce;

    logic [7:0]  phy_tx_data;
    logic        phy_tx_datak;
    logic [7:0]  phy_rx_data;
    logic        phy_rx_datak;
    logic        phy_rx_syncstatus;
    logic        phy_rx_errdetect;
    logic        phy_rx_disperr;

    logic        pcs_link_up;
    logic        sgmii_100m;
    logic        an_complete;
    logic [2:0]  an_state;
    logic [15:0] rx_partner_ability;
    logic [15:0] rx_code_err_cnt;
    logic [15:0] rx_disp_err_cnt;

    logic        tx_frame_pulse;
    logic        rx_good_pulse;
    logic [31:0] tx_frames;
    logic [31:0] tx_bytes;
    logic [31:0] rx_good_frames;
    logic [31:0] rx_bad_crc_frames;
    logic [31:0] rx_err_frames;
    logic [31:0] rx_bytes;
    logic [15:0] rx_last_len;
    logic [15:0] rx_last_ethertype;
    logic [47:0] rx_last_src_mac;

    eth_1000basex_sgmii_pcs #(
        .AN_TIMER_SGMII (32),
        .AN_TIMER_1000X (48)
    ) u_pcs (
        .clk                (clk),
        .rst_n              (rst_n),
        .pcs_mode           (pcs_mode),
        .an_restart         (an_restart),
        .cnt_clear          (cnt_clear),
        .gmii_tx_en         (gmii_tx_en),
        .gmii_tx_d          (gmii_tx_d),
        .gmii_tx_ready      (gmii_tx_ready),
        .gmii_tx_ce         (gmii_tx_ce),
        .gmii_rx_dv         (gmii_rx_dv),
        .gmii_rx_er         (gmii_rx_er),
        .gmii_rx_d          (gmii_rx_d),
        .gmii_rx_ce         (gmii_rx_ce),
        .phy_tx_data        (phy_tx_data),
        .phy_tx_datak       (phy_tx_datak),
        .phy_rx_data        (phy_rx_data),
        .phy_rx_datak       (phy_rx_datak),
        .phy_rx_syncstatus  (phy_rx_syncstatus),
        .phy_rx_errdetect   (phy_rx_errdetect),
        .phy_rx_disperr     (phy_rx_disperr),
        .pcs_link_up        (pcs_link_up),
        .sgmii_100m         (sgmii_100m),
        .an_complete        (an_complete),
        .an_state           (an_state),
        .rx_partner_ability (rx_partner_ability),
        .rx_code_err_cnt    (rx_code_err_cnt),
        .rx_disp_err_cnt    (rx_disp_err_cnt)
    );

    eth_diag_gen_mon #(
        .TX_INTERVAL_CYCLES (120)
    ) u_diag (
        .clk               (clk),
        .rst_n             (rst_n),
        .tx_gen_en         (tx_gen_en),
        .tx_oneshot        (tx_oneshot),
        .cnt_clear         (cnt_clear),
        .pcs_link_up       (pcs_link_up),
        .live_status_word  (32'hD801_0001),
        .gmii_tx_en        (gmii_tx_en),
        .gmii_tx_d         (gmii_tx_d),
        .gmii_tx_ready     (gmii_tx_ready),
        .gmii_tx_ce        (gmii_tx_ce),
        .sgmii_100m        (sgmii_100m),
        .gmii_rx_dv        (gmii_rx_dv),
        .gmii_rx_er        (gmii_rx_er),
        .gmii_rx_d         (gmii_rx_d),
        .gmii_rx_ce        (gmii_rx_ce),
        .tx_frame_pulse    (tx_frame_pulse),
        .rx_good_pulse     (rx_good_pulse),
        .tx_frames         (tx_frames),
        .tx_bytes          (tx_bytes),
        .rx_good_frames    (rx_good_frames),
        .rx_bad_crc_frames (rx_bad_crc_frames),
        .rx_err_frames     (rx_err_frames),
        .rx_bytes          (rx_bytes),
        .rx_last_len       (rx_last_len),
        .rx_last_ethertype (rx_last_ethertype),
        .rx_last_src_mac   (rx_last_src_mac)
    );

    // =========================================================================
    // RX Driver Mux: either loopback (with optional CRC corrupt) or AN Peer
    // =========================================================================
    logic       use_loopback = 1'b0;
    logic       corrupt_next_frame = 1'b0;
    logic       corrupt_armed = 1'b0;
    int         loopback_byte_idx = 0;
    logic [7:0] peer_rx_data = 8'hBC;
    logic       peer_rx_datak = 1'b1;

    always_comb begin
        if (use_loopback) begin
            phy_rx_datak = phy_tx_datak;
            // Flip bit 0 on payload byte #20 when CRC corruption is armed
            if (corrupt_armed && !phy_tx_datak && (loopback_byte_idx == 20))
                phy_rx_data = phy_tx_data ^ 8'h01;
            else
                phy_rx_data = phy_tx_data;
        end else begin
            phy_rx_data  = peer_rx_data;
            phy_rx_datak = peer_rx_datak;
        end
    end

    // Track loopback frame byte index & capture transmitted wire frame for golden verification
    logic [7:0] cap_frame [0:255];
    int         cap_len = 0;
    logic       cap_active = 1'b0;
    logic       cap_sfd_seen = 1'b0;
    int         cap_frame_count = 0;

    // Independent IEEE 802.3 8B/10B running disparity monitor on TX wire
    localparam logic [31:0] FLIP_5B_MASK = 32'hE981_8117;
    localparam logic [7:0]  FLIP_3B_MASK = 8'h91;
    logic mon_rd = 1'b0;
    int   bad_i2_rd_cnt = 0;
    logic prev_was_k285 = 1'b0;
    logic k285_rd_before = 1'b0;

    function automatic logic mon_flips_rd(input logic [7:0] d, input logic k);
        if (k) mon_flips_rd = (d == 8'hBC);
        else   mon_flips_rd = FLIP_5B_MASK[d[4:0]] ^ FLIP_3B_MASK[d[7:5]];
    endfunction

    function automatic logic [31:0] golden_crc32(input int len);
        logic [31:0] c;
        c = 32'hFFFF_FFFF;
        for (int i = 0; i < len; i++) begin
            c = c ^ {24'h0, cap_frame[i]};
            for (int b = 0; b < 8; b++) begin
                if (c[0]) c = (c >> 1) ^ 32'hEDB8_8320;
                else      c = (c >> 1);
            end
        end
        return ~c;
    endfunction

    always_ff @(posedge clk) begin
        if (!rst_n) begin
            mon_rd            <= 1'b0;
            prev_was_k285     <= 1'b0;
            k285_rd_before    <= 1'b0;
            bad_i2_rd_cnt     <= 0;
            cap_active        <= 1'b0;
            cap_sfd_seen      <= 1'b0;
            cap_len           <= 0;
            cap_frame_count   <= 0;
            loopback_byte_idx <= 0;
            corrupt_armed     <= 1'b0;
        end else begin
            // Check /I2/ (/K28.5/ + /D16.2/) disparity: /K28.5/ in /I2/ must start at RD-
            if (prev_was_k285 && !phy_tx_datak && (phy_tx_data == 8'h50)) begin
                if (k285_rd_before !== 1'b0)
                    bad_i2_rd_cnt <= bad_i2_rd_cnt + 1;
            end
            prev_was_k285  <= (phy_tx_datak && (phy_tx_data == 8'hBC));
            k285_rd_before <= mon_rd;
            mon_rd         <= mon_rd ^ mon_flips_rd(phy_tx_data, phy_tx_datak);

            // Capture Clause 36 TX frames
            if (phy_tx_datak && (phy_tx_data == 8'hFB)) begin
                cap_active        <= 1'b1;
                cap_sfd_seen      <= 1'b0;
                cap_len           <= 0;
                loopback_byte_idx <= 0;
                if (corrupt_next_frame) begin
                    corrupt_armed      <= 1'b1;
                end
            end else if (cap_active) begin
                if (phy_tx_datak && (phy_tx_data == 8'hFD)) begin
                    cap_active      <= 1'b0;
                    cap_frame_count <= cap_frame_count + 1;
                    corrupt_armed   <= 1'b0;
                end else if (!phy_tx_datak) begin
                    if (!cap_sfd_seen) begin
                        if (phy_tx_data == 8'hD5) cap_sfd_seen <= 1'b1;
                    end else begin
                        cap_frame[cap_len] <= phy_tx_data;
                        cap_len            <= cap_len + 1;
                        loopback_byte_idx  <= loopback_byte_idx + 1;
                    end
                end
            end
        end
    end

    // Helper tasks to drive peer ordered sets
    task automatic send_peer_c(input logic [15:0] cfg, input int count);
        for (int i = 0; i < count; i++) begin
            @(negedge clk); peer_rx_datak = 1'b1; peer_rx_data = 8'hBC;
            @(negedge clk); peer_rx_datak = 1'b0; peer_rx_data = (i[0] ? 8'h42 : 8'hB5);
            @(negedge clk); peer_rx_datak = 1'b0; peer_rx_data = cfg[7:0];
            @(negedge clk); peer_rx_datak = 1'b0; peer_rx_data = cfg[15:8];
        end
    endtask

    task automatic send_peer_idle(input int count);
        for (int i = 0; i < count; i++) begin
            @(negedge clk); peer_rx_datak = 1'b1; peer_rx_data = 8'hBC;
            @(negedge clk); peer_rx_datak = 1'b0; peer_rx_data = 8'h50;
        end
    endtask

    // Monitor TX /C/ config words sent by our PCS during AN
    logic [15:0] last_tx_cfg = 16'hFFFF;
    logic [1:0]  tx_c_phase  = 2'd0;
    logic [7:0]  tx_c_lo     = 8'h00;
    always_ff @(posedge clk) begin
        if (!rst_n) begin
            tx_c_phase  <= 2'd0;
            last_tx_cfg <= 16'hFFFF;
        end else begin
            case (tx_c_phase)
                2'd0: if (phy_tx_datak && phy_tx_data == 8'hBC) tx_c_phase <= 2'd1;
                2'd1: if (!phy_tx_datak && (phy_tx_data == 8'hB5 || phy_tx_data == 8'h42)) tx_c_phase <= 2'd2;
                      else tx_c_phase <= 2'd0;
                2'd2: begin tx_c_lo <= phy_tx_data; tx_c_phase <= 2'd3; end
                2'd3: begin last_tx_cfg <= {phy_tx_data, tx_c_lo}; tx_c_phase <= 2'd0; end
            endcase
        end
    end

    int errors = 0;
    task automatic check_eq(input string name, input logic [47:0] got, input logic [47:0] exp);
        if (got !== exp) begin
            $display("FAIL: %s got=0x%0h exp=0x%0h", name, got, exp);
            errors++;
        end else begin
            $display("PASS: %s = 0x%0h", name, got);
        end
    endtask

    initial begin
        logic [31:0] exp_crc;
        logic [31:0] wire_crc;

        rst_n             = 1'b0;
        pcs_mode          = 2'b00; // SGMII 1000M MAC AN
        an_restart        = 1'b0;
        cnt_clear         = 1'b0;
        tx_gen_en         = 1'b0;
        tx_oneshot        = 1'b0;
        phy_rx_syncstatus = 1'b1;
        phy_rx_errdetect  = 1'b0;
        phy_rx_disperr    = 1'b0;

        repeat (10) @(posedge clk);
        rst_n = 1'b1;

        // =====================================================================
        // Test 1: Cisco SGMII 1000M MAC-side Auto-Negotiation (GLC-T default)
        // =====================================================================
        send_peer_c(16'h9801, 20); // PHY advertises Link=1, FD=1, 1000M, SGMII=1 (ACK=0)
        check_eq("SGMII TX ACK config_reg", last_tx_cfg, 16'h4001);
        send_peer_c(16'hD801, 25); // PHY sets ACK=1
        send_peer_idle(30);
        check_eq("SGMII pcs_link_up",        pcs_link_up,        1'b1);
        check_eq("SGMII an_complete",        an_complete,        1'b1);
        check_eq("SGMII rx_partner_ability", rx_partner_ability, 16'hD801);

        // =====================================================================
        // Test 2: IEEE 802.3 Clause 37 1000BASE-X Auto-Negotiation
        // =====================================================================
        @(posedge clk); pcs_mode <= 2'b01;
        send_peer_c(16'h0020, 25); // Peer advertises 1000BASE-X FD (ACK=0)
        check_eq("1000BASE-X TX ACK config_reg", last_tx_cfg, 16'h4020);
        send_peer_c(16'h4020, 30); // Peer sets ACK=1
        send_peer_idle(40);
        check_eq("1000BASE-X pcs_link_up",        pcs_link_up,        1'b1);
        check_eq("1000BASE-X rx_partner_ability", rx_partner_ability, 16'h4020);

        // =====================================================================
        // Test 3: Force Link Up + Full TX -> PCS -> RX Loopback + CRC32 Check
        // =====================================================================
        use_loopback = 1'b1;
        @(posedge clk);
        pcs_mode  <= 2'b10; // Force Link Up
        cnt_clear <= 1'b1;
        @(posedge clk);
        cnt_clear <= 1'b0;
        repeat (10) @(posedge clk);
        check_eq("Force-Link pcs_link_up", pcs_link_up, 1'b1);

        // Enable periodic TX generator and capture 2 good frames
        tx_gen_en <= 1'b1;
        wait (cap_frame_count == 1);
        repeat (5) @(posedge clk);

        // Verify frame length (78 + 4 FCS = 82 bytes) and bit-exact IEEE 802.3 CRC32
        check_eq("Captured wire frame length", cap_len, 82);
        check_eq("Frame Dst MAC[0]", cap_frame[0], 8'hFF);
        check_eq("Frame Src MAC[0]", cap_frame[6], 8'h02);
        check_eq("Frame EtherType",  {cap_frame[12], cap_frame[13]}, 16'h0800);
        check_eq("IPv4 Hdr Csum",    {cap_frame[24], cap_frame[25]}, 16'hCA36);
        check_eq("UDP Dst Port",     {cap_frame[36], cap_frame[37]}, 16'hB57C);

        exp_crc  = golden_crc32(78);
        wire_crc = {cap_frame[81], cap_frame[80], cap_frame[79], cap_frame[78]};
        check_eq("IEEE 802.3 CRC32 FCS match", wire_crc, exp_crc);

        wait (cap_frame_count == 2);
        repeat (20) @(posedge clk);
        check_eq("tx_frames",         tx_frames,         32'd2);
        check_eq("tx_bytes",          tx_bytes,          32'd164);
        check_eq("rx_good_frames",    rx_good_frames,    32'd2);
        check_eq("rx_bad_crc_frames", rx_bad_crc_frames, 32'd0);
        check_eq("rx_err_frames",     rx_err_frames,     32'd0);
        check_eq("rx_bytes",          rx_bytes,          32'd164);
        check_eq("rx_last_len",       rx_last_len,       16'd82);
        check_eq("rx_last_ethertype", rx_last_ethertype, 16'h0800);
        check_eq("rx_last_src_mac",   rx_last_src_mac,   48'h024646464601);

        // Inject 1-bit corruption into the 3rd frame and verify rx_bad_crc_frames increments
        corrupt_next_frame = 1'b1;
        wait (cap_frame_count == 3);
        corrupt_next_frame = 1'b0;
        repeat (20) @(posedge clk);
        tx_gen_en <= 1'b0;
        check_eq("Corrupted frame rx_good_frames unchanged", rx_good_frames,    32'd2);
        check_eq("Corrupted frame rx_bad_crc_frames == 1",   rx_bad_crc_frames, 32'd1);
        check_eq("8B/10B /I2/ RD- compliance (0 violations)", bad_i2_rd_cnt,     0);

        // =====================================================================
        // Test 4: SGMII 100 Mbps (partner 0xD401) 10x TX -> Loopback -> RX CRC32
        // =====================================================================
        use_loopback = 1'b0;
        @(posedge clk);
        pcs_mode <= 2'b00; // SGMII AN
        send_peer_c(16'h9401, 20); // Link=1, FD=1, 100M (bits[11:10]=01), SGMII=1
        send_peer_c(16'hD401, 25); // ACK=1
        send_peer_idle(30);
        check_eq("SGMII-100M pcs_link_up", pcs_link_up, 1'b1);
        check_eq("SGMII-100M sgmii_100m",  sgmii_100m,  1'b1);

        // Switch to wire loopback while AN_LINK_OK is active and transmit 2 frames at 100M (10x rep)
        use_loopback = 1'b1;
        @(posedge clk);
        cnt_clear <= 1'b1;
        @(posedge clk);
        cnt_clear <= 1'b0;
        repeat (2) @(posedge clk);
        tx_gen_en <= 1'b1;
        wait (rx_good_frames == 32'd2);
        repeat (30) @(posedge clk);
        tx_gen_en <= 1'b0;
        check_eq("SGMII-100M rx_good_frames",    rx_good_frames,    32'd2);
        check_eq("SGMII-100M rx_bad_crc_frames", rx_bad_crc_frames, 32'd0);
        check_eq("SGMII-100M rx_err_frames",     rx_err_frames,     32'd0);
        check_eq("SGMII-100M rx_last_len",       rx_last_len,       16'd82);
        check_eq("SGMII-100M rx_last_ethertype", rx_last_ethertype, 16'h0800);
        check_eq("SGMII-100M rx_last_src_mac",   rx_last_src_mac,   48'h024646464601);
        check_eq("SGMII-100M 8B/10B /I2/ RD-",   bad_i2_rd_cnt,     0);

        if (errors == 0) begin
            $display("ALL TESTS PASSED (tb_eth_tx_pcs_rx)");
        end else begin
            $display("FAILED with %0d errors (tb_eth_tx_pcs_rx)", errors);
            $fatal(1);
        end
        $finish;
    end

endmodule
