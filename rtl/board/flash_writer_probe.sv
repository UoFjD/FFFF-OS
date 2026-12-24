`timescale 1ns/1ps

// Minimal QSPI NOR flash writer probe for Minisys IV3.2 (Artix-7 XC7A100T).
// Driven over the 115200/230400 8N1 UART with page-based commands:
//   'I'                      -> 3 JEDEC ID bytes + 'K'
//   'E' + addr[23:0]         -> erase 64 KiB block containing addr, then 'K'
//   'P' + addr[23:0] + 256B  -> program 256-byte page, then 'K'
//   'R' + addr[23:0]         -> read 256-byte page, return 256 bytes + 'K'
// Any timeout returns 'F'. Uses STARTUPE2 CCLK and the Bank-14 QSPI pins.
module fw_uart_rx #(parameter int DIV = 434) (
    input  logic       clk,
    input  logic       rst,
    input  logic       rxd,
    output logic [7:0] data,
    output logic       valid
);
    (* ASYNC_REG = "TRUE" *) logic [1:0] sync = 2'b11;
    logic prev = 1'b1;
    always_ff @(posedge clk) begin
        sync <= {sync[0], rxd};
        prev <= sync[1];
    end
    typedef enum logic [1:0] {RX_IDLE, RX_START, RX_DATA, RX_STOP} rxst_t;
    rxst_t st = RX_IDLE;
    logic [15:0] cnt = 0;
    logic [3:0]  bitn = 0;
    logic [7:0]  sh = 0;
    always_ff @(posedge clk) begin
        valid <= 1'b0;
        if (rst) begin
            st <= RX_IDLE; cnt <= 0; bitn <= 0; sh <= 0; valid <= 1'b0; data <= 8'h00;
        end else case (st)
            RX_IDLE: if (prev && !sync[1]) begin
                st <= RX_START; cnt <= DIV/2 - 1;
            end
            RX_START: begin
                if (cnt != 0) cnt <= cnt - 1;
                else if (!sync[1]) begin st <= RX_DATA; bitn <= 0; cnt <= DIV - 1; end
                else st <= RX_IDLE;
            end
            RX_DATA: begin
                if (cnt != 0) cnt <= cnt - 1;
                else begin
                    sh <= {sync[1], sh[7:1]};
                    if (bitn == 4'd7) begin st <= RX_STOP; cnt <= DIV - 1; end
                    else begin bitn <= bitn + 4'd1; cnt <= DIV - 1; end
                end
            end
            RX_STOP: begin
                if (cnt != 0) cnt <= cnt - 1;
                else begin
                    if (sync[1]) begin data <= sh; valid <= 1'b1; end
                    st <= RX_IDLE;
                end
            end
            default: st <= RX_IDLE;
        endcase
    end
endmodule

module fw_uart_tx #(parameter int DIV = 434) (
    input  logic       clk,
    input  logic       rst,
    input  logic       start,
    input  logic [7:0] data,
    output logic       busy,
    output logic       txd
);
    logic [9:0]  sh = 10'h3FF;
    logic [15:0] cnt = 0;
    logic [3:0]  bits = 0;
    assign txd = sh[0];
    always_ff @(posedge clk) begin
        if (rst) begin
            busy <= 1'b0; sh <= 10'h3FF; cnt <= 0; bits <= 0;
        end else if (!busy) begin
            if (start) begin
                busy <= 1'b1;
                sh   <= {1'b1, data, 1'b0};
                bits <= 4'd10;
                cnt  <= DIV - 1;
            end
        end else if (cnt != 0) begin
            cnt <= cnt - 1;
        end else if (bits == 4'd1) begin
            busy <= 1'b0;
            sh   <= 10'h3FF;
        end else begin
            sh   <= {1'b1, sh[9:1]};
            bits <= bits - 4'd1;
            cnt  <= DIV - 1;
        end
    end
endmodule

module fw_spi_byte #(parameter int HALF = 8) (
    input  logic       clk,
    input  logic       rst,
    input  logic       start,
    input  logic [7:0] tx_data,
    input  logic       miso,
    output logic       sck,
    output logic       mosi,
    output logic       busy,
    output logic       done,
    output logic [7:0] rx_data
);
    typedef enum logic [1:0] {SPI_IDLE, SPI_LOW, SPI_HIGH} spist_t;
    spist_t st = SPI_IDLE;
    logic [7:0] tx_shift = 0, rx_shift = 0;
    logic [3:0] bitn = 0;
    logic [4:0] half = 0;
    assign mosi = tx_shift[7];
    always_ff @(posedge clk) begin
        done <= 1'b0;
        if (rst) begin
            st <= SPI_IDLE; busy <= 1'b0; done <= 1'b0; sck <= 1'b0;
            tx_shift <= 0; rx_shift <= 0; bitn <= 0; half <= 0; rx_data <= 0;
        end else if (!busy) begin
            if (start) begin
                busy <= 1'b1;
                tx_shift <= tx_data;
                rx_shift <= 8'h00;
                bitn <= 4'd0;
                half <= HALF - 1;
                sck <= 1'b0;
                st <= SPI_LOW;
            end
        end else case (st)
            SPI_LOW: begin
                if (half != 0) half <= half - 1;
                else begin
                    sck <= 1'b1;
                    rx_shift <= {rx_shift[6:0], miso};
                    half <= HALF - 1;
                    st <= SPI_HIGH;
                end
            end
            SPI_HIGH: begin
                if (half != 0) half <= half - 1;
                else begin
                    sck <= 1'b0;
                    if (bitn == 4'd7) begin
                        busy <= 1'b0;
                        done <= 1'b1;
                        rx_data <= rx_shift;
                        st <= SPI_IDLE;
                    end else begin
                        bitn <= bitn + 4'd1;
                        tx_shift <= {tx_shift[6:0], 1'b0};
                        half <= HALF - 1;
                        st <= SPI_LOW;
                    end
                end
            end
            default: st <= SPI_IDLE;
        endcase
    end
endmodule

module flash_writer_probe #(parameter int BAUD_DIV = 434) (
    input  logic sys_clk_100m,
    input  logic uart_rxd,
    output logic uart_txd,
    output logic qspi_cs_n,
    output logic qspi_mosi,
    input  logic qspi_miso,
    output logic qspi_wp_n,
    output logic qspi_hold_n
);
    // Power-on reset.
    logic [3:0] por = 4'h0;
    always_ff @(posedge sys_clk_100m) if (por != 4'hF) por <= por + 4'd1;
    wire rst = (por != 4'hF);

    logic [7:0] rx_data; wire rx_valid;
    fw_uart_rx #(.DIV(BAUD_DIV)) u_rx (
        .clk(sys_clk_100m), .rst(rst), .rxd(uart_rxd), .data(rx_data), .valid(rx_valid)
    );
    logic tx_start = 1'b0; logic [7:0] tx_data = 8'h00; wire tx_busy;
    fw_uart_tx #(.DIV(BAUD_DIV)) u_tx (
        .clk(sys_clk_100m), .rst(rst), .start(tx_start), .data(tx_data),
        .busy(tx_busy), .txd(uart_txd)
    );

    logic sck, mosi, spi_start = 1'b0; logic [7:0] spi_tx = 8'h00;
    wire spi_busy, spi_done; wire [7:0] spi_rx;
    fw_spi_byte #(.HALF(8)) u_spi (
        .clk(sys_clk_100m), .rst(rst), .start(spi_start), .tx_data(spi_tx),
        .miso(qspi_miso), .sck(sck), .mosi(mosi), .busy(spi_busy),
        .done(spi_done), .rx_data(spi_rx)
    );

    wire cfg_eos;
    (* DONT_TOUCH = "TRUE" *)
    STARTUPE2 #(.PROG_USR("FALSE"), .SIM_CCLK_FREQ(0.0)) u_startupe2 (
        .CFGCLK(), .CFGMCLK(), .EOS(cfg_eos), .PREQ(),
        .CLK(1'b0), .GSR(1'b0), .GTS(1'b0), .KEYCLEARB(1'b1), .PACK(1'b0),
        .USRCCLKO(sck), .USRCCLKTS(1'b0),
        .USRDONEO(1'b1), .USRDONETS(1'b1)
    );

    logic [7:0] page_buf [0:255];
    logic cs_act = 1'b0;
    assign qspi_cs_n   = ~cs_act;
    assign qspi_mosi   = mosi;
    assign qspi_wp_n   = 1'b1;
    assign qspi_hold_n = 1'b1;

    typedef enum logic [5:0] {
        ST_WAIT_EOS, ST_DUMMY, ST_BANNER, ST_IDLE,
        ST_GET_ADDR,
        ST_PAGE_RECV,
        ST_ERASE_WREN, ST_ERASE_WREN_END, ST_ERASE_CMD, ST_ERASE_A2, ST_ERASE_A1, ST_ERASE_A0, ST_ERASE_CSOFF,
        ST_PAGE_WREN, ST_PAGE_WREN_END, ST_PAGE_CMD, ST_PAGE_A2, ST_PAGE_A1, ST_PAGE_A0, ST_PAGE_CSOFF,
        ST_PAGE_DATA, ST_PAGE_DATA_AFTER,
        ST_READ_START, ST_READ_A2, ST_READ_A1, ST_READ_A0, ST_READ_LOOP, ST_READ_STORE,
        ST_READ_CSOFF, ST_READ_TX, ST_READ_TX_NEXT,
        ST_ID_START, ST_ID_GET0, ST_ID_GET1, ST_ID_GET2, ST_ID_GET3,
        ST_ID_TX0, ST_ID_TX1, ST_ID_TX2, ST_ID_TX3,
        ST_WIP_START, ST_WIP_READ, ST_WIP_CHECK, ST_WIP_CSOFF,
        ST_DELAY, ST_ERASE_ACK, ST_PAGE_ACK, ST_READ_ACK, ST_FAIL,
        ST_SPI_S, ST_SPI_H, ST_SPI_WB, ST_SPI_WD,
        ST_TX_S, ST_TX_H, ST_TX_WB, ST_TX_WD
    } state_t;
    state_t state = ST_WAIT_EOS, spi_ret = ST_IDLE, tx_ret = ST_IDLE, delay_ret = ST_IDLE, wip_next = ST_IDLE;
    logic [23:0] addr = 24'd0;
    logic [1:0]  addr_cnt = 2'd0;
    logic [7:0]  pending_cmd = 8'h00;
    logic [7:0]  byte_idx = 8'd0;
    logic [1:0]  dummy_left = 2'd0;
    logic [2:0]  banner_idx = 3'd0;
    logic [7:0]  id0 = 8'h00, id1 = 8'h00, id2 = 8'h00;
    logic [4:0]  delay_cnt = 5'd0;
    logic [31:0] wip_cnt = 32'd0;

    function automatic logic [7:0] banner_ch(input logic [2:0] i);
        case (i)
            3'd0: return "F";
            3'd1: return "W";
            3'd2: return "R";
            default: return "1";
        endcase
    endfunction

    always_ff @(posedge sys_clk_100m) begin
        tx_start <= 1'b0;
        if (rst) begin
            state <= ST_WAIT_EOS;
            cs_act <= 1'b0;
            addr <= 0; addr_cnt <= 0; pending_cmd <= 0; byte_idx <= 0;
            dummy_left <= 0; banner_idx <= 0; delay_cnt <= 0; wip_cnt <= 0;
            spi_ret <= ST_IDLE; tx_ret <= ST_IDLE; delay_ret <= ST_IDLE; wip_next <= ST_IDLE;
        end else begin
            case (state)
                ST_WAIT_EOS: begin
                    cs_act <= 1'b0;
                    if (cfg_eos) begin
                        dummy_left <= 2'd2;
                        spi_tx <= 8'hFF; spi_ret <= ST_DUMMY; state <= ST_SPI_S;
                    end
                end
                ST_DUMMY: begin
                    if (dummy_left > 2'd1) begin
                        dummy_left <= dummy_left - 2'd1;
                        spi_tx <= 8'hFF; spi_ret <= ST_DUMMY; state <= ST_SPI_S;
                    end else begin
                        banner_idx <= 3'd0;
                        state <= ST_BANNER;
                    end
                end
                ST_BANNER: begin
                    if (banner_idx != 3'd4) begin
                        tx_data <= banner_ch(banner_idx);
                        tx_ret <= ST_BANNER;
                        state <= ST_TX_S;
                        banner_idx <= banner_idx + 3'd1;
                    end else begin
                        state <= ST_IDLE;
                    end
                end
                ST_IDLE: begin
                    cs_act <= 1'b0;
                    if (rx_valid) begin
                        case (rx_data)
                            8'h49: begin // 'I'
                                cs_act <= 1'b1;
                                spi_tx <= 8'h9F; spi_ret <= ST_ID_GET0; state <= ST_SPI_S;
                            end
                            8'h45, 8'h50, 8'h52: begin // 'E', 'P', 'R'
                                pending_cmd <= rx_data;
                                addr <= 24'd0;
                                addr_cnt <= 2'd0;
                                state <= ST_GET_ADDR;
                            end
                            default: ;
                        endcase
                    end
                end
                ST_GET_ADDR: begin
                    if (rx_valid) begin
                        addr <= {addr[15:0], rx_data};
                        if (addr_cnt == 2'd2) begin
                            addr_cnt <= 2'd0;
                            case (pending_cmd)
                                8'h45: state <= ST_ERASE_WREN;
                                8'h50: begin byte_idx <= 8'd0; state <= ST_PAGE_RECV; end
                                default: state <= ST_READ_START;
                            endcase
                        end else begin
                            addr_cnt <= addr_cnt + 2'd1;
                        end
                    end
                end
                ST_PAGE_RECV: begin
                    if (rx_valid) begin
                        page_buf[byte_idx] <= rx_data;
                        if (byte_idx == 8'hFF) state <= ST_PAGE_WREN;
                        else byte_idx <= byte_idx + 8'd1;
                    end
                end
                ST_ERASE_WREN: begin
                    cs_act <= 1'b1;
                    spi_tx <= 8'h06; spi_ret <= ST_ERASE_WREN_END; state <= ST_SPI_S;
                end
                ST_ERASE_WREN_END: begin
                    cs_act <= 1'b0; delay_cnt <= 5'd12; delay_ret <= ST_ERASE_CMD; state <= ST_DELAY;
                end
                ST_ERASE_CMD: begin
                    cs_act <= 1'b1;
                    spi_tx <= 8'hD8; spi_ret <= ST_ERASE_A2; state <= ST_SPI_S;
                end
                ST_ERASE_A2: begin spi_tx <= addr[23:16]; spi_ret <= ST_ERASE_A1; state <= ST_SPI_S; end
                ST_ERASE_A1: begin spi_tx <= addr[15:8];  spi_ret <= ST_ERASE_A0; state <= ST_SPI_S; end
                ST_ERASE_A0: begin spi_tx <= addr[7:0]; spi_ret <= ST_ERASE_CSOFF; state <= ST_SPI_S; end
                ST_ERASE_CSOFF: begin
                    cs_act <= 1'b0; delay_cnt <= 5'd12; delay_ret <= ST_WIP_START; state <= ST_DELAY;
                end
                ST_PAGE_WREN: begin
                    cs_act <= 1'b1;
                    spi_tx <= 8'h06; spi_ret <= ST_PAGE_WREN_END; state <= ST_SPI_S;
                end
                ST_PAGE_WREN_END: begin
                    cs_act <= 1'b0; delay_cnt <= 5'd12; delay_ret <= ST_PAGE_CMD; state <= ST_DELAY;
                end
                ST_PAGE_CMD: begin
                    cs_act <= 1'b1;
                    spi_tx <= 8'h02; spi_ret <= ST_PAGE_A2; state <= ST_SPI_S;
                end
                ST_PAGE_A2: begin spi_tx <= addr[23:16]; spi_ret <= ST_PAGE_A1; state <= ST_SPI_S; end
                ST_PAGE_A1: begin spi_tx <= addr[15:8];  spi_ret <= ST_PAGE_A0; state <= ST_SPI_S; end
                ST_PAGE_A0: begin byte_idx <= 8'd0; spi_tx <= addr[7:0]; spi_ret <= ST_PAGE_DATA; state <= ST_SPI_S; end
                ST_PAGE_DATA: begin
                    spi_tx <= page_buf[byte_idx];
                    spi_ret <= ST_PAGE_DATA_AFTER;
                    state <= ST_SPI_S;
                end
                ST_PAGE_DATA_AFTER: begin
                    if (byte_idx == 8'hFF) begin
                        cs_act <= 1'b0; state <= ST_PAGE_CSOFF;
                    end else begin byte_idx <= byte_idx + 8'd1; state <= ST_PAGE_DATA; end
                end
                ST_PAGE_CSOFF: begin
                    delay_cnt <= 5'd12; delay_ret <= ST_WIP_START; state <= ST_DELAY;
                end
                ST_READ_START: begin
                    cs_act <= 1'b1;
                    spi_tx <= 8'h03; spi_ret <= ST_READ_A2; state <= ST_SPI_S;
                end
                ST_READ_A2: begin spi_tx <= addr[23:16]; spi_ret <= ST_READ_A1; state <= ST_SPI_S; end
                ST_READ_A1: begin spi_tx <= addr[15:8];  spi_ret <= ST_READ_A0; state <= ST_SPI_S; end
                ST_READ_A0: begin byte_idx <= 8'd0; spi_tx <= addr[7:0]; spi_ret <= ST_READ_LOOP; state <= ST_SPI_S; end
                ST_READ_LOOP: begin
                    spi_tx <= 8'hFF; spi_ret <= ST_READ_STORE; state <= ST_SPI_S;
                end
                ST_READ_STORE: begin
                    page_buf[byte_idx] <= spi_rx;
                    if (byte_idx == 8'hFF) state <= ST_READ_CSOFF;
                    else begin byte_idx <= byte_idx + 8'd1; state <= ST_READ_LOOP; end
                end
                ST_READ_CSOFF: begin
                    cs_act <= 1'b0; byte_idx <= 8'd0; state <= ST_READ_TX;
                end
                ST_READ_TX: begin
                    tx_data <= page_buf[byte_idx]; tx_ret <= ST_READ_TX_NEXT; state <= ST_TX_S;
                end
                ST_READ_TX_NEXT: begin
                    if (byte_idx == 8'hFF) state <= ST_READ_ACK;
                    else begin byte_idx <= byte_idx + 8'd1; state <= ST_READ_TX; end
                end
                ST_READ_ACK: begin tx_data <= "K"; tx_ret <= ST_IDLE; state <= ST_TX_S; end
                ST_ID_START: begin
                    cs_act <= 1'b1; spi_tx <= 8'h9F; spi_ret <= ST_ID_GET0; state <= ST_SPI_S;
                end
                ST_ID_GET0: begin
                    spi_tx <= 8'hFF; spi_ret <= ST_ID_GET1; state <= ST_SPI_S;
                end
                ST_ID_GET1: begin
                    id0 <= spi_rx; spi_tx <= 8'hFF; spi_ret <= ST_ID_GET2; state <= ST_SPI_S;
                end
                ST_ID_GET2: begin
                    id1 <= spi_rx; spi_tx <= 8'hFF; spi_ret <= ST_ID_GET3; state <= ST_SPI_S;
                end
                ST_ID_GET3: begin
                    id2 <= spi_rx; cs_act <= 1'b0; state <= ST_ID_TX0;
                end
                ST_ID_TX0: begin tx_data <= id0; tx_ret <= ST_ID_TX1; state <= ST_TX_S; end
                ST_ID_TX1: begin tx_data <= id1; tx_ret <= ST_ID_TX2; state <= ST_TX_S; end
                ST_ID_TX2: begin tx_data <= id2; tx_ret <= ST_ID_TX3; state <= ST_TX_S; end
                ST_ID_TX3: begin tx_data <= "K"; tx_ret <= ST_IDLE; state <= ST_TX_S; end
                ST_WIP_START: begin
                    cs_act <= 1'b1; spi_tx <= 8'h05; spi_ret <= ST_WIP_READ;
                    wip_cnt <= 32'd0; state <= ST_SPI_S;
                end
                ST_WIP_READ: begin
                    spi_tx <= 8'h00; spi_ret <= ST_WIP_CHECK; state <= ST_SPI_S;
                end
                ST_WIP_CHECK: begin
                    if (!spi_rx[0]) begin
                        cs_act <= 1'b0;
                        delay_cnt <= 5'd12;
                        delay_ret <= (pending_cmd == 8'h45) ? ST_ERASE_ACK : ST_PAGE_ACK;
                        state <= ST_DELAY;
                    end else if (wip_cnt >= 32'd12000000) begin
                        cs_act <= 1'b0; state <= ST_FAIL;
                    end else begin
                        wip_cnt <= wip_cnt + 32'd1;
                        spi_tx <= 8'h00; spi_ret <= ST_WIP_CHECK; state <= ST_SPI_S;
                    end
                end
                ST_DELAY: begin
                    if (delay_cnt == 0) state <= delay_ret;
                    else delay_cnt <= delay_cnt - 5'd1;
                end
                ST_ERASE_ACK: begin tx_data <= "K"; tx_ret <= ST_IDLE; state <= ST_TX_S; end
                ST_PAGE_ACK:  begin tx_data <= "K"; tx_ret <= ST_IDLE; state <= ST_TX_S; end
                ST_FAIL: begin tx_data <= "F"; tx_ret <= ST_IDLE; state <= ST_TX_S; end
                // SPI transfer helper: assert spi_start one cycle, wait for completion.
                ST_SPI_S: if (!spi_busy) begin spi_start <= 1'b1; state <= ST_SPI_H; end
                ST_SPI_H: begin spi_start <= 1'b0; state <= ST_SPI_WB; end
                ST_SPI_WB: if (spi_busy) state <= ST_SPI_WD;
                ST_SPI_WD: if (spi_done) state <= spi_ret;
                // UART transmit helper: pulse tx_start and wait until the byte is sent.
                ST_TX_S: if (!tx_busy) begin tx_start <= 1'b1; state <= ST_TX_H; end
                ST_TX_H: begin tx_start <= 1'b0; state <= ST_TX_WB; end
                ST_TX_WB: if (tx_busy) state <= ST_TX_WD;
                ST_TX_WD: if (!tx_busy) state <= tx_ret;
                default: state <= ST_IDLE;
            endcase
        end
    end
endmodule
