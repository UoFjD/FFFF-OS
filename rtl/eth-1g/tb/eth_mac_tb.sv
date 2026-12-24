`timescale 1ns/1ps
module eth_mac_tb;
    logic clk = 0, reset = 1;
    always #4 clk = !clk;

    logic [13:0] tx_len, max_frame = 9018;
    logic tx_valid, tx_pop, tx_rd;
    logic [10:0] tx_addr;
    logic [63:0] tx_data;
    logic [7:0] bytes [0:9013];
    logic rx_wr, rx_push;
    logic [10:0] rx_addr;
    logic [63:0] rx_data;
    logic [13:0] rx_len;
    logic [7:0] received [0:9023];
    logic tx_en, tx_ready, tx_ce, rx_dv, rx_er, rx_ce, link, sgmii_100m;
    logic [7:0] tx_d, rx_d, symbol, peer_d = 8'hbc;
    logic is_k, peer_k = 1'b1, use_peer = 1'b0, corrupt = 0, replay = 0;
    logic [1:0] pcs_mode = 2'b10;
    logic last_tx_en = 0;
    int gap;
    logic [31:0] tx_frames, rx_frames, rx_errors, rx_dropped;
    logic rx_space = 1'b1;
    int passes;

    eth_mac mac (
        .clk, .reset, .max_frame, .mac_address(48'd0), .promisc(1'b1), .tx_valid, .tx_len, .tx_patch(1'b0),
        .tx_store(14'd0), .tx_checksum(16'd0), .tx_ip_patch(1'b0), .tx_ip_checksum(16'd0),
        .tx_pop, .tx_rd, .tx_addr, .tx_data, .rx_space, .rx_wr,
        .rx_addr, .rx_data, .rx_push, .rx_len, .rx_checksum_ok(),
        .gmii_tx_en(tx_en), .gmii_tx_d(tx_d), .gmii_tx_ready(tx_ready),
        .gmii_rx_dv(rx_dv), .gmii_rx_er(rx_er), .gmii_rx_d(rx_d),
        .gmii_tx_ce(tx_ce), .sgmii_100m(sgmii_100m), .gmii_rx_ce(rx_ce),
        .tx_frames, .rx_frames, .rx_errors, .rx_dropped
    );
    eth_1000basex_sgmii_pcs #(.AN_TIMER_SGMII(16), .AN_TIMER_1000X(16)) pcs (
        .clk, .rst_n(!reset), .pcs_mode(pcs_mode), .an_restart(1'b0), .cnt_clear(1'b0),
        .gmii_tx_en(tx_en), .gmii_tx_d(tx_d), .gmii_tx_ready(tx_ready), .gmii_tx_ce(tx_ce),
        .gmii_rx_dv(rx_dv), .gmii_rx_er(rx_er), .gmii_rx_d(rx_d), .gmii_rx_ce(rx_ce),
        .phy_tx_data(symbol), .phy_tx_datak(is_k),
        .phy_rx_data(use_peer ? peer_d : (symbol ^ {7'd0,corrupt})),
        .phy_rx_datak(use_peer ? peer_k : is_k),
        .phy_rx_syncstatus(1'b1), .phy_rx_errdetect(1'b0), .phy_rx_disperr(1'b0),
        .pcs_link_up(link), .sgmii_100m(sgmii_100m), .an_complete(), .an_state(), .rx_partner_ability(),
        .rx_code_err_cnt(), .rx_disp_err_cnt()
    );
    always @(posedge clk) begin
        if (tx_rd)
            for (int i = 0; i < 8; i++) tx_data[i*8 +: 8] <= bytes[8*tx_addr+i];
        if (rx_wr)
            for (int i = 0; i < 8; i++) received[8*rx_addr+i] <= rx_data[i*8 +: 8];
        if (tx_pop) tx_valid <= replay;
        if (!reset) begin
            if (tx_en && !last_tx_en && tx_frames != 0 && gap < 12)
                $fatal(1, "GMII interframe gap %0d is below 12", gap);
            gap <= tx_en ? 0 : gap + 1;
            last_tx_en <= tx_en;
        end
    end

    task automatic frame(input int wire_length);
        @(negedge clk);
        tx_len = wire_length - 4;
        for (int i = 0; i < tx_len; i++) bytes[i] = 8'(i * 31 + wire_length);
        tx_valid = 1;
        do @(negedge clk); while (!rx_push);
        if (rx_len !== tx_len) $fatal(1, "RX length %0d, expected %0d", rx_len, tx_len);
        for (int i = 0; i < tx_len; i++)
            if (received[i] !== bytes[i]) $fatal(1, "Frame %0d lost byte %0d", wire_length, i);
        passes++;
        $display("PASS PCS loopback %0d-byte frame", wire_length);
        wait(!tx_valid);
        @(negedge clk);
    endtask

    initial begin
        tx_valid = 0;
        repeat (5) @(negedge clk);
        reset = 0;
        wait(link);
        frame(64);
        frame(1518);
        frame(4096);
        frame(9000);
        frame(9018);
        if (tx_frames != 5 || rx_frames != 5 || rx_errors != 0 || rx_dropped != 0)
            $fatal(1, "Incorrect frame counters");
        $display("PASS frame counters (%0d frames)", passes);
        // Verify rx_space=0 increments rx_dropped independently of rx_errors
        @(negedge clk);
        rx_space = 1'b0;
        tx_len = 60;
        tx_valid = 1;
        wait(tx_pop);
        repeat (40) @(negedge clk);
        rx_space = 1'b1;
        if (rx_dropped != 1 || rx_errors != 0 || rx_frames != 5)
            $fatal(1, "No-space drop counter mismatch: dropped=%0d errors=%0d rx=%0d", rx_dropped, rx_errors, rx_frames);
        $display("PASS rx_dropped counts no-space drops separately from rx_errors");
        @(negedge clk);
        tx_len = 60;
        tx_valid = 1;
        do @(negedge clk); while (!is_k || symbol != 8'hfb);
        repeat (12) @(negedge clk);
        corrupt = 1;
        @(negedge clk);
        corrupt = 0;
        repeat (100) @(negedge clk);
        if (tx_frames != 7 || rx_frames != 5 || rx_errors != 1 || rx_dropped != 1)
            $fatal(1, "CRC corrupted frame was not rejected");
        $display("PASS CRC rejects a corrupted PCS frame");
        tx_len = 61;
        replay = 1;
        tx_valid = 1;
        wait(tx_pop);
        @(posedge clk);
        @(negedge clk);
        replay = 0;
        wait(tx_frames == 9);
        $display("PASS 12-cycle IFG between queued frames");

        // Negotiate SGMII 100 Mbps (partner 0xD401) and verify 64B + 1518B loopback through eth_mac!
        use_peer = 1;
        pcs_mode = 2'b00;
        for (int i = 0; i < 16; i++) begin
            @(negedge clk); peer_k = 1; peer_d = 8'hbc;
            @(negedge clk); peer_k = 0; peer_d = i[0] ? 8'h42 : 8'hb5;
            @(negedge clk); peer_k = 0; peer_d = 8'h01;
            @(negedge clk); peer_k = 0; peer_d = 8'h94;
        end
        for (int i = 0; i < 16; i++) begin
            @(negedge clk); peer_k = 1; peer_d = 8'hbc;
            @(negedge clk); peer_k = 0; peer_d = i[0] ? 8'h42 : 8'hb5;
            @(negedge clk); peer_k = 0; peer_d = 8'h01;
            @(negedge clk); peer_k = 0; peer_d = 8'hd4;
        end
        for (int i = 0; i < 20; i++) begin
            @(negedge clk); peer_k = 1; peer_d = 8'hbc;
            @(negedge clk); peer_k = 0; peer_d = 8'h50;
        end
        if (!link || !sgmii_100m) $fatal(1, "SGMII 100M failed to negotiate");
        use_peer = 0;
        frame(64);
        frame(1518);
        $display("PASS SGMII 100M MAC loopback (64B + 1518B)");
        $finish;
    end

    initial begin
        #1200000;
        $fatal(1, "MAC loopback timeout");
    end
endmodule
