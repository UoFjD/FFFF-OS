`timescale 1ns/1ps

module rmii_live_probe (
    input  logic        sys_clk_100m,
    output wire uart_txd,
    output wire eth_refclk, eth_mdc,
    inout wire eth_mdio,
    input wire eth_crs_dv, eth_rx_er,
    input wire [1:0] eth_rxd,
    output wire eth_tx_en,
    output wire [1:0] eth_txd
);
    wire clk_100m = sys_clk_100m;
    logic div = 0;
    always_ff @(posedge clk_100m) div <= ~div;
    wire clk_50m;
    BUFG b50 (.I(div), .O(clk_50m));
    // Centre PHY rising edge between RMII output updates.
    ODDR refout (.C(clk_50m), .CE(1'b1), .D1(1'b0), .D2(1'b1),
                 .Q(eth_refclk), .R(1'b0), .S(1'b0));
    logic [22:0] ticks = 0;
    wire mac_tx_pop;
    logic [31:0] mac_tx_frames, mac_rx_frames, mac_rx_errors, mac_rx_dropped;

    // Resets
    logic [7:0] por100 = 8'd0;
    logic rst100 = 1'b1;
    always_ff @(posedge clk_100m) begin
        if (por100 != 8'hFF) begin por100 <= por100 + 1; rst100 <= 1; end
        else rst100 <= 0;
    end

    logic [7:0] por50 = 8'd0;
    logic rst50 = 1'b1;
    always_ff @(posedge clk_50m) begin
        if (por50 != 8'hFF) begin por50 <= por50 + 1; rst50 <= 1; end
        else rst50 <= 0;
    end

    // Poll PHY 1 every 100 ms. Read ID, BMSR twice (latch-low), then SCSR.
    wire mdio_o, mdio_t, busy;
    wire [15:0] rd;
    logic [15:0] id1, id2, bmsr, scsr;
    // FPGA reconfiguration interrupts the PHY reference clock. Only reset a
    // positively identified LAN8720A, once, after 500 ms of continuous CLKIN.
    logic [3:0] startup = 0;
    logic [5:0] link_ticks = 0;
    wire known_phy = {id1,id2} == 32'h0007c0f1;
    wire reset_phy = startup == 5 && known_phy && ticks[22:16] == 5;
    wire link_ok = known_phy && bmsr != 16'hffff && bmsr[2]
                   && scsr != 16'hffff && scsr[4:2] == 3'b110;
    wire [4:0] regno = reset_phy ? 0 : ticks[22:16] == 0 ? 2 : ticks[22:16] == 1 ? 3 :
                       ticks[22:16] == 4 ? 31 : 1;
    assign eth_mdio = (mdio_t || mdio_o) ? 1'bz : 1'b0;
    eth_mdio #(.CLK_DIV(100)) bus (
        .clk(clk_50m), .reset(rst50), .phy_addr(5'd1), .reg_addr(regno),
        .start((ticks[22:16] <= 4 || reset_phy) && ticks[15:0] == 1000 && !busy),
        .is_write(reset_phy), .wdata(16'h8000), .rdata(rd), .busy(busy),
        .mdc(eth_mdc), .mdio_o(mdio_o), .mdio_t(mdio_t), .mdio_i(eth_mdio)
    );
    logic tx_req_50 = 0;
    always_ff @(posedge clk_50m) begin
        if (rst50) begin
            ticks <= 0;
            startup <= 0; link_ticks <= 0;
            tx_req_50 <= 0;
            id1 <= 0; id2 <= 0; bmsr <= 0; scsr <= 0;
        end else begin
            if (ticks[15:0] == 20000 && !busy) case (ticks[22:16])
                0: id1 <= rd;
                1: id2 <= rd;
                3: bmsr <= rd;
                4: scsr <= rd;
                default: ;
            endcase
            // 50 Hz for 24 s, then keep monitoring the PHY and MAC.
            if (mac_tx_pop) tx_req_50 <= 0;
            else if (link_ok && link_ticks == 50 && mac_tx_frames < 1200 &&
                     (ticks == 500000 || ticks == 1500000 || ticks == 2500000 ||
                      ticks == 3500000 || ticks == 4500000)) tx_req_50 <= 1;
            if (ticks == 4999999) begin
                ticks <= 0;
                if (startup < 5 || (startup == 5 && known_phy)) startup <= startup+1;
                // Wait for five seconds of stable link before sequence 0.
                if (startup < 6 || !link_ok) link_ticks <= 0;
                else if (link_ticks < 50) link_ticks <= link_ticks + 1;
            end else ticks <= ticks + 1;
        end
    end

    // Raw CRS_DV edge counter & dibit nonzero counter (50 MHz)
    logic crs_d1 = 0, crs_d2 = 0, crs_prev = 0;
    logic [15:0] crs_edges = 0;
    logic [15:0] rxd_nz_cnt = 0;
    always_ff @(posedge clk_50m) begin
        if (rst50) begin
            crs_d1 <= 0; crs_d2 <= 0; crs_prev <= 0;
            crs_edges <= 0; rxd_nz_cnt <= 0;
        end else begin
            crs_d1 <= eth_crs_dv; crs_d2 <= crs_d1; crs_prev <= crs_d2;
            if (crs_d2 && !crs_prev) crs_edges <= crs_edges + 16'd1;
            if (crs_d2 && eth_rxd != 2'b00) rxd_nz_cnt <= rxd_nz_cnt + 16'd1;
        end
    end

    // eth_rmii_bridge + eth_mac (50 MHz, promisc=1)
    logic        gmii_tx_en, gmii_tx_ready, gmii_tx_ce;
    logic [7:0]  gmii_tx_d;
    logic        gmii_rx_dv, gmii_rx_er, gmii_rx_ce;
    logic [7:0]  gmii_rx_d;
    logic        mac_100m_mode;

    eth_rmii_bridge u_rmii (
        .clk           (clk_50m),
        .reset         (rst50),
        .speed_10m     (1'b0),
        .gmii_tx_en    (gmii_tx_en),
        .gmii_tx_d     (gmii_tx_d),
        .gmii_tx_ready (gmii_tx_ready),
        .gmii_tx_ce    (gmii_tx_ce),
        .gmii_rx_dv    (gmii_rx_dv),
        .gmii_rx_er    (gmii_rx_er),
        .gmii_rx_d     (gmii_rx_d),
        .gmii_rx_ce    (gmii_rx_ce),
        .mac_100m_mode (mac_100m_mode),
        .rmii_tx_en    (eth_tx_en),
        .rmii_txd      (eth_txd),
        .rmii_crs_dv   (eth_crs_dv),
        .rmii_rxd      (eth_rxd),
        .rmii_rx_er    (eth_rx_er)
    );

    // Ethernet / IPv4 10.77.0.2 -> 239.255.77.2 (TTL 1) / UDP 44552 -> 44553.
    // Payload "FFFF-OS-IVIPv4" + little-endian seq and its complement. The pair
    // always sums to 0xffff, so the UDP checksum stays constant.
    logic mac_tx_rd;
    logic [10:0] mac_tx_addr;
    logic [63:0] mac_tx_data;
    always_ff @(posedge clk_50m) begin
        if (mac_tx_rd) case (mac_tx_addr)
            0: mac_tx_data <= 64'h4602024d7f5e0001;
            1: mac_tx_data <= 64'h0045000802004646;
            2: mac_tx_data <= 64'h1101004000002e00;
            3: mac_tx_data <= 64'hffef02004d0a6f32;
            4: mac_tx_data <= 64'h1a0009ae08ae024d;
            5: mac_tx_data <= 64'h4f2d464646467346;
            6: mac_tx_data <= 64'h3476504956492d53;
            7: mac_tx_data <= {32'd0, ~mac_tx_frames[15:0], mac_tx_frames[15:0]};
            default: mac_tx_data <= 0;
        endcase
    end

    logic        mac_rx_wr, mac_rx_push;
    logic [10:0] mac_rx_addr;
    logic [63:0] mac_rx_data;
    logic [13:0] mac_rx_len;
    logic [1:0]  mac_rx_csum_ok;

    eth_mac u_mac (
        .clk            (clk_50m),
        .reset          (rst50),
        .max_frame      (14'd1522),
        .mac_address    (48'h0246_4646_0002),
        .promisc        (1'b1),
        .tx_valid       (tx_req_50),
        .tx_len         (14'd60),
        .tx_patch       (1'b0),
        .tx_store       (14'd0),
        .tx_checksum    (16'd0),
        .tx_ip_patch    (1'b0),
        .tx_ip_checksum (16'd0),
        .tx_pop         (mac_tx_pop),
        .tx_rd          (mac_tx_rd),
        .tx_addr        (mac_tx_addr),
        .tx_data        (mac_tx_data),
        .rx_space       (1'b1),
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

    // Latch first 64-bit word and length of last valid RX frame
    logic [63:0] rx_w0_cur = 0, rx_w0_lat = 0;
    logic [13:0] rx_len_lat = 0;
    always_ff @(posedge clk_50m) begin
        if (rst50) begin
            rx_w0_cur <= 0; rx_w0_lat <= 0; rx_len_lat <= 0;
        end else begin
            if (mac_rx_wr && mac_rx_addr == 11'd0) rx_w0_cur <= mac_rx_data;
            if (mac_rx_push) begin
                rx_w0_lat  <= rx_w0_cur;
                rx_len_lat <= mac_rx_len;
            end
        end
    end

    // CDC stats 50 MHz -> 100 MHz
    wire [223:0] st50 = {id1,id2,bmsr,scsr,rx_w0_lat, 2'd0, rx_len_lat, rxd_nz_cnt, crs_edges, mac_rx_errors[15:0], mac_rx_frames[15:0], mac_tx_frames[15:0]};
    logic [223:0] st100, snap;
    logic _u_cdc;
    eth_cdc #(.WIDTH(224), .RESET_VALUE(224'd0)) u_cdc (
        .s_clk(clk_50m), .s_reset(rst50), .s_valid(1'b1), .s_data(st50), .s_ready(_u_cdc),
        .d_clk(clk_100m), .d_reset(rst100), .d_data(st100)
    );

    wire [15:0] s_tx   = snap[15:0];
    wire [15:0] s_rx   = snap[31:16];
    wire [15:0] s_err  = snap[47:32];
    wire [15:0] s_crs  = snap[63:48];
    wire [15:0] s_nz   = snap[79:64];
    wire [15:0] s_len  = snap[95:80];
    wire [63:0] s_hdr  = snap[159:96];

    // 1 Hz UART printer (115200 8N1)
    logic [26:0] sec100 = 0;
    logic sec_p = 0;
    always_ff @(posedge clk_100m) begin
        sec_p <= 0;
        if (rst100) sec100 <= 0;
        else if (sec100 == 27'd99_999_999) begin sec100 <= 0; sec_p <= 1; end
        else sec100 <= sec100 + 1;
    end

    localparam int BDIV = 868;
    logic tx_req = 0, tx_busy = 0;
    logic [7:0] tx_byte = 0;
    logic [9:0] tx_sh = 10'h3FF;
    logic [3:0] tx_b = 0;
    logic [15:0] tx_c = 0;
    assign uart_txd = tx_sh[0];
    always_ff @(posedge clk_100m) begin
        if (rst100) begin tx_busy <= 0; tx_sh <= 10'h3FF; tx_b <= 0; tx_c <= 0; end
        else if (!tx_busy) begin
            if (tx_req) begin tx_busy <= 1; tx_sh <= {1'b1, tx_byte, 1'b0}; tx_b <= 10; tx_c <= 0; end
        end else if (tx_c == BDIV - 1) begin
            tx_c <= 0; tx_sh <= {1'b1, tx_sh[9:1]};
            if (tx_b == 1) tx_busy <= 0; else tx_b <= tx_b - 1;
        end else tx_c <= tx_c + 1;
    end

    function automatic logic [7:0] hx(input logic [3:0] v);
        return (v < 10) ? (8'h30 + {4'd0, v}) : (8'h41 + {4'd0, v - 4'd10});
    endfunction

    logic [6:0] idx = 0;
    logic pr = 0;
    // "RMII TX=XXXX RX=XXXX ERR=XXXX CRS=XXXX NZ=XXXX LEN=XXXX H=XXXXXXXXXXXXXXXX PHY=XXXXXXXXXXXXXXXX\r\n"
    function automatic logic [7:0] ch(input logic [6:0] i);
        case (i)
            7'd0: return "R"; 7'd1: return "M"; 7'd2: return "I"; 7'd3: return "I"; 7'd4: return " ";
            7'd5: return "T"; 7'd6: return "X"; 7'd7: return "=";
            7'd8: return hx(s_tx[15:12]); 7'd9: return hx(s_tx[11:8]); 7'd10: return hx(s_tx[7:4]); 7'd11: return hx(s_tx[3:0]);
            7'd12: return " "; 7'd13: return "R"; 7'd14: return "X"; 7'd15: return "=";
            7'd16: return hx(s_rx[15:12]); 7'd17: return hx(s_rx[11:8]); 7'd18: return hx(s_rx[7:4]); 7'd19: return hx(s_rx[3:0]);
            7'd20: return " "; 7'd21: return "E"; 7'd22: return "R"; 7'd23: return "R"; 7'd24: return "=";
            7'd25: return hx(s_err[15:12]); 7'd26: return hx(s_err[11:8]); 7'd27: return hx(s_err[7:4]); 7'd28: return hx(s_err[3:0]);
            7'd29: return " "; 7'd30: return "C"; 7'd31: return "R"; 7'd32: return "S"; 7'd33: return "=";
            7'd34: return hx(s_crs[15:12]); 7'd35: return hx(s_crs[11:8]); 7'd36: return hx(s_crs[7:4]); 7'd37: return hx(s_crs[3:0]);
            7'd38: return " "; 7'd39: return "N"; 7'd40: return "Z"; 7'd41: return "=";
            7'd42: return hx(s_nz[15:12]); 7'd43: return hx(s_nz[11:8]); 7'd44: return hx(s_nz[7:4]); 7'd45: return hx(s_nz[3:0]);
            7'd46: return " "; 7'd47: return "L"; 7'd48: return "E"; 7'd49: return "N"; 7'd50: return "=";
            7'd51: return hx(s_len[15:12]); 7'd52: return hx(s_len[11:8]); 7'd53: return hx(s_len[7:4]); 7'd54: return hx(s_len[3:0]);
            7'd55: return " "; 7'd56: return "H"; 7'd57: return "=";
            7'd58: return hx(s_hdr[63:60]); 7'd59: return hx(s_hdr[59:56]); 7'd60: return hx(s_hdr[55:52]); 7'd61: return hx(s_hdr[51:48]);
            7'd62: return hx(s_hdr[47:44]); 7'd63: return hx(s_hdr[43:40]); 7'd64: return hx(s_hdr[39:36]); 7'd65: return hx(s_hdr[35:32]);
            7'd66: return hx(s_hdr[31:28]); 7'd67: return hx(s_hdr[27:24]); 7'd68: return hx(s_hdr[23:20]); 7'd69: return hx(s_hdr[19:16]);
            7'd70: return hx(s_hdr[15:12]); 7'd71: return hx(s_hdr[11:8]);  7'd72: return hx(s_hdr[7:4]);   7'd73: return hx(s_hdr[3:0]);
            7'd74: return " "; 7'd75: return "P"; 7'd76: return "H"; 7'd77: return "Y"; 7'd78: return "=";
            7'd95: return 8'h0D; 7'd96: return 8'h0A;
            default: return hx(snap[223-4*(i-79) -: 4]);
        endcase
    endfunction

    always_ff @(posedge clk_100m) begin
        tx_req <= 0;
        if (rst100) begin pr <= 0; idx <= 0; end
        else if (sec_p && !pr) begin pr <= 1; idx <= 0; snap <= st100; end
        else if (pr && !tx_busy && !tx_req) begin
            tx_byte <= ch(idx); tx_req <= 1;
            if (idx == 7'd96) pr <= 0; else idx <= idx + 7'd1;
        end
    end

endmodule
