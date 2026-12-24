// GMII framing and store-and-forward receive. Frame lengths in the packet
// queues exclude FCS; MAX_FRAME_LEN includes FCS.
module eth_mac (
    input  logic clk, reset,
    input  logic [13:0] max_frame,
    input  logic [47:0] mac_address,
    input  logic promisc,
    input  logic tx_valid,
    input  logic [13:0] tx_len,
    input  logic tx_patch,
    input  logic [13:0] tx_store,
    input  logic [15:0] tx_checksum,
    input  logic tx_ip_patch,
    input  logic [15:0] tx_ip_checksum,
    output logic tx_pop, tx_rd,
    output logic [10:0] tx_addr,
    input  logic [63:0] tx_data,
    input  logic rx_space,
    output logic rx_wr,
    output logic [10:0] rx_addr,
    output logic [63:0] rx_data,
    output logic rx_push,
    output logic [13:0] rx_len,
    output logic [1:0] rx_checksum_ok,
    output logic gmii_tx_en,
    output logic [7:0] gmii_tx_d,
    input  logic gmii_tx_ready, gmii_rx_dv, gmii_rx_er,
    input  logic [7:0] gmii_rx_d,
    input  logic gmii_tx_ce,
    input  logic sgmii_100m,
    input  logic gmii_rx_ce,
    output logic [31:0] tx_frames, rx_frames, rx_errors, rx_dropped
);
    typedef enum logic [2:0] {TX_IDLE, TX_PREAMBLE, TX_BODY, TX_FCS, TX_GAP} tx_state_t;
    tx_state_t ts;
    logic [3:0] tx_count;
    logic [13:0] tx_pos;
    logic [13:0] tx_len_r, tx_store_r, tx_store_p1_r;
    logic        tx_patch_r, tx_ip_patch_r;
    logic [15:0] tx_checksum_r, tx_ip_checksum_r;
    logic [31:0] tx_crc, tx_crc_next;

    eth_crc32_step tx_crc_step(tx_crc, gmii_tx_d, tx_crc_next);
    always_comb begin
        gmii_tx_en = 0;
        gmii_tx_d = 0;
        tx_rd = 0;
        tx_addr = 0;
        tx_pop = gmii_tx_ce && ts == TX_FCS && tx_count == 3;
        case (ts)
            TX_IDLE: begin
                gmii_tx_en = tx_valid && gmii_tx_ready;
                gmii_tx_d = 8'h55;
                tx_rd = gmii_tx_en;
            end
            TX_PREAMBLE: begin
                gmii_tx_en = 1;
                gmii_tx_d = tx_count == 7 ? 8'hd5 : 8'h55;
            end
            TX_BODY: begin
                gmii_tx_en = 1;
                if (tx_pos < tx_len_r)
                    gmii_tx_d = tx_data[8*tx_pos[2:0] +: 8];
                if (tx_patch_r && tx_pos == tx_store_r)
                    gmii_tx_d = tx_checksum_r[15:8];
                if (tx_patch_r && tx_pos == tx_store_p1_r)
                    gmii_tx_d = tx_checksum_r[7:0];
                if (tx_ip_patch_r && tx_pos == 24)
                    gmii_tx_d = tx_ip_checksum_r[15:8];
                if (tx_ip_patch_r && tx_pos == 25)
                    gmii_tx_d = tx_ip_checksum_r[7:0];
                tx_rd = gmii_tx_ce && tx_pos[2:0] == 7 && tx_pos + 1'b1 < tx_len_r;
                tx_addr = tx_pos[13:3] + 1'b1;
            end
            TX_FCS: begin
                gmii_tx_en = 1;
                gmii_tx_d = ~tx_crc[7:0];
            end
            default: ;
        endcase
    end

    always_ff @(posedge clk) begin
        if (reset) begin
            ts <= TX_IDLE;
            tx_count <= 0;
            tx_pos <= 0;
            tx_len_r <= 0;
            tx_store_r <= 0;
            tx_store_p1_r <= 0;
            tx_patch_r <= 0;
            tx_ip_patch_r <= 0;
            tx_checksum_r <= 0;
            tx_ip_checksum_r <= 0;
            tx_crc <= '1;
            tx_frames <= 0;
        end else begin
            case (ts)
                TX_IDLE: if (gmii_tx_en) begin
                    ts <= TX_PREAMBLE;
                    tx_count <= sgmii_100m ? 4'd0 : 4'd1;
                    tx_pos <= 0;
                    tx_len_r <= tx_len;
                    tx_store_r <= tx_store;
                    tx_store_p1_r <= tx_store + 14'd1;
                    tx_patch_r <= tx_patch;
                    tx_ip_patch_r <= tx_ip_patch;
                    tx_checksum_r <= tx_checksum;
                    tx_ip_checksum_r <= tx_ip_checksum;
                    tx_crc <= '1;
                end
                TX_PREAMBLE: if (gmii_tx_ce) begin
                    tx_count <= tx_count + 1'b1;
                    if (tx_count == 7) ts <= TX_BODY;
                end
                TX_BODY: if (gmii_tx_ce) begin
                    tx_crc <= tx_crc_next;
                    tx_pos <= tx_pos + 1'b1;
                    if (tx_pos >= 59 && tx_pos + 1'b1 >= tx_len_r) begin
                        ts <= TX_FCS;
                        tx_count <= 0;
                    end
                end
                TX_FCS: if (gmii_tx_ce) begin
                    tx_crc <= {8'd0, tx_crc[31:8]};
                    tx_count <= tx_count + 1'b1;
                    if (tx_pop) begin
                        ts <= TX_GAP;
                        tx_count <= 0;
                        tx_frames <= tx_frames + 1'b1;
                    end
                end
                TX_GAP: if (gmii_tx_ce) begin
                    tx_count <= tx_count + 1'b1;
                    if (tx_count == 11) ts <= TX_IDLE;
                end
                default: ts <= TX_IDLE;
            endcase
        end
    end

    typedef enum logic [2:0] {RX_IDLE, RX_PREAMBLE, RX_BODY, RX_DROP, RX_COMMIT} rx_state_t;
    rx_state_t rs;
    logic [2:0] preamble_count;
    logic [13:0] rx_pos;
    logic [13:0] rx_limit;
    logic bad_symbol, multicast, local_destination, drop_no_space;
    logic [47:0] rx_mac_address;
    logic rx_promisc;
    logic [63:0] rx_word;
    logic [31:0] rx_crc, rx_crc_next;
    wire rx_byte = rs == RX_BODY && gmii_rx_dv && gmii_rx_ce && rx_pos < rx_limit;
    wire valid_frame = rx_crc == 32'hdebb20e3 && !bad_symbol && !gmii_rx_er &&
                       rx_pos >= 64 && rx_pos <= rx_limit;

    eth_crc32_step rx_crc_step(rx_crc, gmii_rx_d, rx_crc_next);
    eth_rx_checksum rx_csum (
        .clk, .reset, .start(rs == RX_PREAMBLE), .valid(rx_byte),
        .pos(rx_pos), .data(gmii_rx_d), .frame_len(rx_len), .status(rx_checksum_ok)
    );

    assign rx_addr = rx_pos[13:3];
    always_comb begin
        rx_data = rx_word;
        if (rx_byte) rx_data[8*rx_pos[2:0] +: 8] = gmii_rx_d;
        rx_wr = (rx_byte && rx_pos[2:0] == 7) ||
                (rs == RX_BODY && !gmii_rx_dv && valid_frame && rx_pos[2:0] != 0);
        rx_push = rs == RX_COMMIT;
    end

    always_ff @(posedge clk) begin
        if (reset) begin
            rs <= RX_IDLE;
            preamble_count <= 0;
            rx_pos <= 0;
            rx_limit <= 0;
            rx_word <= 0;
            rx_crc <= '1;
            bad_symbol <= 0;
            rx_len <= 0;
            rx_frames <= 0;
            rx_errors <= 0;
            rx_dropped <= 0;
            drop_no_space <= 0;
        end else begin
            case (rs)
                RX_IDLE: if (gmii_rx_dv && gmii_rx_ce) begin
                    preamble_count <= 1;
                    drop_no_space <= !rx_space && gmii_rx_d == 8'h55 && !gmii_rx_er;
                    rs <= rx_space && gmii_rx_d == 8'h55 && !gmii_rx_er ? RX_PREAMBLE : RX_DROP;
                end
                RX_PREAMBLE: begin
                    if (!gmii_rx_dv) begin
                        rx_errors <= rx_errors + 1'b1;
                        rs <= RX_IDLE;
                    end else if (gmii_rx_ce) begin
                        if (gmii_rx_er) begin
                            rs <= RX_DROP;
                        end else if (gmii_rx_d == 8'hd5 && preamble_count >= 1) begin
                            rs <= RX_BODY;
                            rx_pos <= 0;
                            rx_limit <= max_frame;
                            rx_mac_address <= mac_address;
                            rx_promisc <= promisc;
                            local_destination <= 1;
                            multicast <= 0;
                            rx_word <= 0;
                            rx_crc <= '1;
                            bad_symbol <= 0;
                        end else if (gmii_rx_d == 8'h55) begin
                            if (preamble_count != 7)
                                preamble_count <= preamble_count + 1'b1;
                        end else begin
                            rs <= RX_DROP;
                        end
                    end
                end
                RX_BODY: begin
                    if (rx_byte) begin
                        rx_pos <= rx_pos + 1'b1;
                        rx_word <= rx_data;
                        rx_crc <= rx_crc_next;
                        bad_symbol <= bad_symbol || gmii_rx_er;
                        if (rx_pos == 0) multicast <= gmii_rx_d[0];
                        if (rx_pos < 6)
                            local_destination <= local_destination &&
                                                 gmii_rx_d == rx_mac_address[8*rx_pos[2:0] +: 8];
                    end else if (gmii_rx_dv && gmii_rx_ce) begin
                        rs <= RX_DROP;
                    end else if (!gmii_rx_dv) begin
                        if (valid_frame) begin
                            rx_len <= rx_pos - 14'd4;
                            rs <= rx_promisc || local_destination || multicast ? RX_COMMIT : RX_IDLE;
                        end else begin
                            rx_errors <= rx_errors + 1'b1;
                            rs <= RX_IDLE;
                        end
                    end
                end
                RX_DROP: if (!gmii_rx_dv) begin
                    if (drop_no_space)
                        rx_dropped <= rx_dropped + 1'b1;
                    else
                        rx_errors <= rx_errors + 1'b1;
                    drop_no_space <= 0;
                    rs <= RX_IDLE;
                end
                RX_COMMIT: begin
                    rx_frames <= rx_frames + 1'b1;
                    rs <= RX_IDLE;
                end
                default: rs <= RX_IDLE;
            endcase
        end
    end
endmodule
