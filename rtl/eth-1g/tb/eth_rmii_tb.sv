`timescale 1ns/1ps

// Testbench for eth_rmii_bridge + eth_mac + eth_packet_queue_mtu1500.
// Tests:
//   1. 100M RMII TX -> RX loopback: 64 B, 517 B (odd length), and 1514 B (MTU 1500) frames
//   2. RMII odd-dibit preamble alignment (13, 19 dibits of 2'b01 + leading 2'b00 + SFD 2'b11)
//   3. RMII v1.2 25 MHz CRS_DV end-of-frame toggling tail (0, 1, 0, 1, 0, 0)
//   4. RX_ER mid-frame injection -> frame cleanly rejected & rx_errors incremented
//   5. Back-to-back 8-slot MTU 1500 burst fill & drain
//   6. 10M RMII loopback frame
module eth_rmii_tb;
    logic clk_cpu, clk_50m;
    initial begin clk_cpu = 1'b0; forever #5  clk_cpu = ~clk_cpu; end // 100 MHz
    initial begin clk_50m = 1'b0; forever #10 clk_50m = ~clk_50m; end // 50 MHz RMII

    logic reset, speed_10m, use_ext_rx;

    // eth_mac <-> eth_rmii_bridge signals
    logic       gmii_tx_en, gmii_tx_ready, gmii_tx_ce;
    logic [7:0] gmii_tx_d;
    logic       gmii_rx_dv, gmii_rx_er, gmii_rx_ce;
    logic [7:0] gmii_rx_d;
    logic       mac_100m_mode;

    logic       rmii_tx_en;
    logic [1:0] rmii_txd;
    logic       ext_crs_dv;
    logic [1:0] ext_rxd;
    logic       ext_rx_er;

    wire        rmii_crs_dv = use_ext_rx ? ext_crs_dv : rmii_tx_en;
    wire [1:0]  rmii_rxd    = use_ext_rx ? ext_rxd    : rmii_txd;
    wire        rmii_rx_er  = use_ext_rx ? ext_rx_er  : 1'b0;

    eth_rmii_bridge u_rmii (
        .clk           (clk_50m),
        .reset         (reset),
        .speed_10m     (speed_10m),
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

    // TX & RX MTU 1500 queues
    logic        tx_wr, tx_push;
    logic [7:0]  tx_wr_addr;
    logic [63:0] tx_wr_data;
    logic [13:0] tx_wr_len;
    logic        tx_space, tx_avail;
    logic [3:0]  tx_free, tx_rd_cnt;
    logic        mac_tx_pop, mac_tx_rd;
    logic [10:0] mac_tx_addr;
    logic [63:0] mac_tx_data;
    logic [13:0] mac_tx_len;

    eth_packet_queue_mtu1500 #(.META_WIDTH(14), .REGISTER_SPACE(1'b1), .WITH_BYTE_ENABLE(1'b1)) u_txq (
        .wr_clk    (clk_cpu),
        .wr_reset  (reset),
        .wr        (tx_wr),
        .wr_mask   (8'hFF),
        .push      (tx_push),
        .wr_addr   (tx_wr_addr),
        .wr_data   (tx_wr_data),
        .wr_meta   (tx_wr_len),
        .space     (tx_space),
        .wr_free   (tx_free),
        .rd_clk    (clk_50m),
        .rd_reset  (reset),
        .rd        (mac_tx_rd),
        .pop       (mac_tx_pop),
        .rd_addr   (mac_tx_addr[7:0]),
        .rd_data   (mac_tx_data),
        .rd_meta   (mac_tx_len),
        .available (tx_avail),
        .rd_count  (tx_rd_cnt)
    );

    logic        mac_rx_space, mac_rx_wr, mac_rx_push;
    logic [10:0] mac_rx_addr;
    logic [63:0] mac_rx_data;
    logic [13:0] mac_rx_len;
    logic [1:0]  mac_rx_csum_ok;
    logic        rx_rd, rx_pop;
    logic [7:0]  rx_rd_addr;
    logic [63:0] rx_rd_data;
    logic [15:0] rx_rd_meta;
    logic        rx_avail;
    logic [3:0]  rx_cnt, rx_wr_free;

    eth_packet_queue_mtu1500 #(.META_WIDTH(16), .REGISTER_SPACE(1'b1), .WITH_BYTE_ENABLE(1'b0)) u_rxq (
        .wr_clk    (clk_50m),
        .wr_reset  (reset),
        .wr        (mac_rx_wr),
        .wr_mask   (8'hFF),
        .push      (mac_rx_push),
        .wr_addr   (mac_rx_addr[7:0]),
        .wr_data   (mac_rx_data),
        .wr_meta   ({mac_rx_csum_ok, mac_rx_len}),
        .space     (mac_rx_space),
        .wr_free   (rx_wr_free),
        .rd_clk    (clk_cpu),
        .rd_reset  (reset),
        .rd        (rx_rd),
        .pop       (rx_pop),
        .rd_addr   (rx_rd_addr),
        .rd_data   (rx_rd_data),
        .rd_meta   (rx_rd_meta),
        .available (rx_avail),
        .rd_count  (rx_cnt)
    );

    logic [31:0] tx_frames, rx_frames, rx_errors, rx_dropped;

    eth_mac u_mac (
        .clk            (clk_50m),
        .reset          (reset),
        .max_frame      (14'd1522),
        .mac_address    (48'h0246_4646_0002),
        .promisc        (1'b1),
        .tx_valid       (tx_avail),
        .tx_len         (mac_tx_len),
        .tx_patch       (1'b0),
        .tx_store       (14'd0),
        .tx_checksum    (16'd0),
        .tx_ip_patch    (1'b0),
        .tx_ip_checksum (16'd0),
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
        .tx_frames      (tx_frames),
        .rx_frames      (rx_frames),
        .rx_errors      (rx_errors),
        .rx_dropped     (rx_dropped)
    );

    byte unsigned frame_buf[0:1517];
    byte unsigned rx_buf[0:1517];

    function automatic logic [31:0] crc32_ieee(input int len);
        logic [31:0] c;
        c = 32'hFFFF_FFFF;
        for (int i = 0; i < len; i++) begin
            logic [7:0] b = frame_buf[i];
            for (int k = 0; k < 8; k++) begin
                if ((c[0] ^ b[k]) != 1'b0) c = (c >> 1) ^ 32'hEDB8_8320;
                else                       c = (c >> 1);
            end
        end
        return ~c;
    endfunction

    task automatic fill_frame(input int len, input int seed);
        for (int i = 0; i < 6; i++) frame_buf[i] = 8'hFF;
        frame_buf[6] = 8'h02; frame_buf[7] = 8'h46; frame_buf[8] = 8'h46;
        frame_buf[9] = 8'h46; frame_buf[10] = 8'h00; frame_buf[11] = byte'(seed);
        frame_buf[12] = 8'h88; frame_buf[13] = 8'hB5;
        for (int i = 14; i < len; i++) frame_buf[i] = byte'(seed + i * 7 + (i >> 3));
    endtask

    task automatic push_tx_frame(input int len);
        int words = (len + 7) / 8;
        while (!tx_space) @(posedge clk_cpu);
        for (int w = 0; w < words; w++) begin
            logic [63:0] d = 64'd0;
            for (int b = 0; b < 8; b++) begin
                if (w*8 + b < len) d[8*b +: 8] = frame_buf[w*8 + b];
            end
            @(negedge clk_cpu);
            tx_wr      = 1'b1;
            tx_wr_addr = w[7:0];
            tx_wr_data = d;
            @(posedge clk_cpu);
        end
        @(negedge clk_cpu);
        tx_wr     = 1'b0;
        tx_wr_len = len[13:0];
        tx_push   = 1'b1;
        @(posedge clk_cpu);
        @(negedge clk_cpu);
        tx_push   = 1'b0;
    endtask

    task automatic expect_rx_frame(input int exp_len, input string tag);
        int timeout = 0;
        int got_len;
        int words;
        while (!rx_avail && timeout < 120000) begin
            @(posedge clk_cpu);
            timeout++;
        end
        if (!rx_avail) begin
            $display("FAIL [%s]: timeout waiting for RX frame", tag);
            $fatal(1);
        end
        got_len = {18'd0, rx_rd_meta[13:0]};
        if (got_len != exp_len) begin
            $display("FAIL [%s]: rx_len=%0d expected=%0d", tag, got_len, exp_len);
            $fatal(1);
        end
        words = (got_len + 7) / 8;
        for (int w = 0; w < words; w++) begin
            @(negedge clk_cpu);
            rx_rd      = 1'b1;
            rx_rd_addr = w[7:0];
            @(posedge clk_cpu);
            @(negedge clk_cpu);
            rx_rd      = 1'b0;
            for (int b = 0; b < 8; b++) begin
                if (w*8 + b < got_len) rx_buf[w*8 + b] = rx_rd_data[8*b +: 8];
            end
        end
        for (int i = 0; i < got_len; i++) begin
            if (rx_buf[i] !== frame_buf[i]) begin
                $display("FAIL [%s]: byte mismatch at %0d got=0x%02x exp=0x%02x",
                         tag, i, rx_buf[i], frame_buf[i]);
                $fatal(1);
            end
        end
        @(negedge clk_cpu);
        rx_pop = 1'b1;
        @(posedge clk_cpu);
        @(negedge clk_cpu);
        rx_pop = 1'b0;
        repeat (4) @(posedge clk_cpu);
        $display("PASS [%s]: %0d bytes exact match", tag, got_len);
    endtask

    task automatic inject_rmii_frame(
        input int len,
        input int lead_zeros,
        input int preamble_dibits,
        input int eof_toggles,
        input bit inject_rx_er
    );
        logic [31:0] fcs = crc32_ieee(len);
        byte unsigned wire_bytes[0:1521];
        for (int i = 0; i < len; i++) wire_bytes[i] = frame_buf[i];
        wire_bytes[len + 0] = fcs[7:0];
        wire_bytes[len + 1] = fcs[15:8];
        wire_bytes[len + 2] = fcs[23:16];
        wire_bytes[len + 3] = fcs[31:24];

        for (int i = 0; i < lead_zeros; i++) begin
            @(negedge clk_50m);
            ext_crs_dv = 1'b1; ext_rxd = 2'b00; ext_rx_er = 1'b0;
            @(posedge clk_50m);
        end
        for (int i = 0; i < preamble_dibits; i++) begin
            @(negedge clk_50m);
            ext_crs_dv = 1'b1; ext_rxd = 2'b01; ext_rx_er = 1'b0;
            @(posedge clk_50m);
        end
        @(negedge clk_50m);
        ext_crs_dv = 1'b1; ext_rxd = 2'b11; ext_rx_er = 1'b0;
        @(posedge clk_50m);

        for (int i = 0; i < len + 4; i++) begin
            for (int d = 0; d < 4; d++) begin
                @(negedge clk_50m);
                ext_crs_dv = 1'b1;
                ext_rxd    = wire_bytes[i][2*d +: 2];
                ext_rx_er  = (inject_rx_er && i == 20 && d == 2);
                @(posedge clk_50m);
            end
        end

        for (int t = 0; t < eof_toggles; t++) begin
            @(negedge clk_50m);
            ext_crs_dv = t[0]; ext_rxd = 2'b00; ext_rx_er = 1'b0;
            @(posedge clk_50m);
        end
        for (int z = 0; z < 6; z++) begin
            @(negedge clk_50m);
            ext_crs_dv = 1'b0; ext_rxd = 2'b00; ext_rx_er = 1'b0;
            @(posedge clk_50m);
        end
    endtask

    initial begin
        reset      = 1'b1;
        speed_10m  = 1'b0;
        use_ext_rx = 1'b0;
        ext_crs_dv = 1'b0;
        ext_rxd    = 2'b00;
        ext_rx_er  = 1'b0;
        tx_wr      = 1'b0;
        tx_push    = 1'b0;
        tx_wr_addr = 8'd0;
        tx_wr_data = 64'd0;
        tx_wr_len  = 14'd0;
        rx_rd      = 1'b0;
        rx_pop     = 1'b0;
        rx_rd_addr = 8'd0;

        repeat (16) @(posedge clk_50m);
        @(negedge clk_50m);
        reset = 1'b0;
        repeat (16) @(posedge clk_50m);

        // 1. 100M RMII loopback: 64B, 517B, 1514B (MTU 1500)
        fill_frame(64, 32'h11);
        push_tx_frame(64);
        expect_rx_frame(64, "100M_loopback_64B");

        fill_frame(517, 32'h22);
        push_tx_frame(517);
        expect_rx_frame(517, "100M_loopback_517B");

        fill_frame(1514, 32'h33);
        push_tx_frame(1514);
        expect_rx_frame(1514, "100M_loopback_MTU1500");

        // 2. Odd-dibit preamble + leading zeros + 25 MHz CRS_DV toggle tail
        @(negedge clk_50m);
        use_ext_rx = 1'b1;
        repeat (8) @(posedge clk_50m);

        fill_frame(128, 32'h44);
        inject_rmii_frame(128, 3, 13, 6, 1'b0);
        expect_rx_frame(128, "RMII_odd_preamble_13dibits_toggle");

        fill_frame(259, 32'h55);
        inject_rmii_frame(259, 1, 19, 4, 1'b0);
        expect_rx_frame(259, "RMII_long_preamble_19dibits_toggle");

        // 3. RX_ER mid-frame injection must reject frame & increment rx_errors
        begin
            automatic logic [31:0] err_before = rx_errors;
            fill_frame(96, 32'h66);
            inject_rmii_frame(96, 2, 15, 4, 1'b1);
            repeat (20) @(posedge clk_50m);
            if (rx_avail) begin
                $display("FAIL [RMII_rx_er]: corrupted frame was accepted!");
                $fatal(1);
            end
            if (rx_errors != err_before + 32'd1) begin
                $display("FAIL [RMII_rx_er]: rx_errors=%0d expected=%0d", rx_errors, err_before + 1);
                $fatal(1);
            end
            $display("PASS [RMII_rx_er]: corrupted frame cleanly rejected (rx_errors=%0d)", rx_errors);
        end

        // 4. Back-to-back 8-slot burst (loopback)
        @(negedge clk_50m);
        use_ext_rx = 1'b0;
        repeat (8) @(posedge clk_50m);
        for (int s = 0; s < 8; s++) begin
            fill_frame(200 + s * 160, 32'h80 + s);
            push_tx_frame(200 + s * 160);
        end
        for (int s = 0; s < 8; s++) begin
            fill_frame(200 + s * 160, 32'h80 + s);
            expect_rx_frame(200 + s * 160, $sformatf("100M_burst_slot_%0d", s));
        end

        // 5. 10M RMII loopback
        @(negedge clk_50m);
        speed_10m = 1'b1;
        repeat (20) @(posedge clk_50m);
        fill_frame(72, 32'hAA);
        push_tx_frame(72);
        expect_rx_frame(72, "10M_loopback_72B");

        if (rx_dropped != 32'd0) begin
            $display("FAIL: unexpected rx_dropped=%0d", rx_dropped);
            $fatal(1);
        end
        $display("ALL eth_rmii_tb TESTS PASSED (tx=%0d rx=%0d err=%0d drop=%0d)",
                 tx_frames, rx_frames, rx_errors, rx_dropped);
        $finish;
    end
endmodule
