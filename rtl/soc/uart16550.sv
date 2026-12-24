`timescale 1ns/1ps

// Minimal 16550-compatible UART (8N1, 16-byte TX/RX FIFOs, DLAB baud divisor).
// Default divisor for 100 MHz clk -> 115200 baud: 100_000_000 / (16 * 115200) = 54 (0x0036).
// Register offsets match QEMU virt NS16550A & os/src/drivers/uart.rs:
//   0: RBR (RO) / THR (WO) / DLL (DLAB=1)
//   1: IER (RW) / DLM (DLAB=1)
//   2: IIR (RO) / FCR (WO)
//   3: LCR (RW)
//   4: MCR (RW)
//   5: LSR (RO) [bit 0=DR, bit 5=THRE, bit 6=TEMT]
//   6: MSR (RO)
//   7: SCR (RW)
module uart16550 #(
    parameter logic [15:0] DEFAULT_DIV = 16'd54 // 100 MHz / (16 * 54) = 115740 baud (+0.47%)
) (
    input  logic       clk,
    input  logic       reset,
    input  logic       reg_valid,
    input  logic       reg_write,
    input  logic [2:0] reg_addr,
    input  logic [7:0] reg_wdata,
    output logic [7:0] reg_rdata,
    output logic       irq,
    output logic       txd,
    input  logic       rxd
);
    // Registers
    logic [7:0]  ier, lcr, mcr, scr;
    logic [15:0] divisor;
    wire         dlab = lcr[7];

    // 16-byte TX & RX FIFOs
    logic [7:0] tx_fifo [0:15];
    logic [4:0] tx_wptr, tx_rptr;
    wire        tx_empty = (tx_wptr == tx_rptr);
    wire        tx_full  = (tx_wptr[4] != tx_rptr[4]) && (tx_wptr[3:0] == tx_rptr[3:0]);

    logic [7:0] rx_fifo [0:15];
    logic [4:0] rx_wptr, rx_rptr;
    wire        rx_empty = (rx_wptr == rx_rptr);
    wire        rx_full  = (rx_wptr[4] != rx_rptr[4]) && (rx_wptr[3:0] == rx_rptr[3:0]);

    // 16x baud tick generator
    logic [15:0] baud_cnt;
    wire [15:0]  eff_div   = (divisor == 16'd0) ? 16'd1 : divisor;
    wire         baud_tick = (baud_cnt == 16'd0);

    always_ff @(posedge clk) begin
        if (reset) begin
            baud_cnt <= DEFAULT_DIV - 16'd1;
        end else if (baud_cnt == 16'd0) begin
            baud_cnt <= eff_div - 16'd1;
        end else begin
            baud_cnt <= baud_cnt - 16'd1;
        end
    end

    // TX serializer (1 start + 8 data + 1 stop, 16 ticks per bit)
    logic        tx_busy;
    logic [3:0]  tx_tick;
    logic [3:0]  tx_bit;
    logic [9:0]  tx_shift;
    logic        tx_pop;

    assign txd = tx_busy ? tx_shift[0] : 1'b1;

    always_ff @(posedge clk) begin
        tx_pop <= 1'b0;
        if (reset) begin
            tx_busy  <= 1'b0;
            tx_tick  <= 4'd0;
            tx_bit   <= 4'd0;
            tx_shift <= 10'h3FF;
        end else if (!tx_busy) begin
            if (!tx_empty) begin
                tx_shift <= {1'b1, tx_fifo[tx_rptr[3:0]], 1'b0};
                tx_busy  <= 1'b1;
                tx_tick  <= 4'd15;
                tx_bit   <= 4'd9;
                tx_pop   <= 1'b1;
            end
        end else if (baud_tick) begin
            if (tx_tick != 4'd0) begin
                tx_tick <= tx_tick - 4'd1;
            end else begin
                tx_tick <= 4'd15;
                if (tx_bit == 4'd0) begin
                    tx_busy <= 1'b0;
                end else begin
                    tx_shift <= {1'b1, tx_shift[9:1]};
                    tx_bit   <= tx_bit - 4'd1;
                end
            end
        end
    end

    // RX deserializer (2-FF input sync, center-sample on tick 7)
    (* ASYNC_REG = "TRUE" *) logic rxd_meta, rxd_sync;
    logic       rx_prev;
    logic       rx_busy;
    logic [3:0] rx_tick;
    logic [3:0] rx_bit;
    logic [7:0] rx_shift;
    logic       rx_push;
    logic [7:0] rx_push_data;

    always_ff @(posedge clk) begin
        rx_push <= 1'b0;
        if (reset) begin
            rxd_meta     <= 1'b1;
            rxd_sync     <= 1'b1;
            rx_prev      <= 1'b1;
            rx_busy      <= 1'b0;
            rx_tick      <= 4'd0;
            rx_bit       <= 4'd0;
            rx_shift     <= 8'd0;
            rx_push_data <= 8'd0;
        end else begin
            rxd_meta <= rxd;
            rxd_sync <= rxd_meta;
            rx_prev  <= rxd_sync;

            if (!rx_busy) begin
                // Detect start bit falling edge
                if (rx_prev && !rxd_sync) begin
                    rx_busy <= 1'b1;
                    rx_tick <= 4'd7;
                    rx_bit  <= 4'd0;
                end
            end else if (baud_tick) begin
                if (rx_tick != 4'd0) begin
                    rx_tick <= rx_tick - 4'd1;
                end else begin
                    rx_tick <= 4'd15;
                    if (rx_bit == 4'd0) begin
                        // Verify start bit is still low
                        if (!rxd_sync) rx_bit <= 4'd1;
                        else           rx_busy <= 1'b0;
                    end else if (rx_bit <= 4'd8) begin
                        rx_shift <= {rxd_sync, rx_shift[7:1]};
                        rx_bit   <= rx_bit + 4'd1;
                    end else begin
                        // Stop bit
                        rx_busy <= 1'b0;
                        if (rxd_sync && !rx_full) begin
                            rx_push      <= 1'b1;
                            rx_push_data <= rx_shift;
                        end
                    end
                end
            end
        end
    end

    // Interrupt generation (RX data available or TX holding empty)
    wire rx_irq = ier[0] && !rx_empty;
    wire tx_irq = ier[1] && tx_empty;
    assign irq  = rx_irq || tx_irq;

    wire [7:0] iir_val = rx_irq ? 8'hC4 : (tx_irq ? 8'hC2 : 8'hC1);
    wire [7:0] lsr_val = {1'b0, (tx_empty && !tx_busy), !tx_full, 4'b0000, !rx_empty};

    // Combinational read mux + FIFO/register update
    always_comb begin
        case (reg_addr)
            3'd0: reg_rdata = dlab ? divisor[7:0]  : (rx_empty ? 8'd0 : rx_fifo[rx_rptr[3:0]]);
            3'd1: reg_rdata = dlab ? divisor[15:8] : ier;
            3'd2: reg_rdata = iir_val;
            3'd3: reg_rdata = lcr;
            3'd4: reg_rdata = mcr;
            3'd5: reg_rdata = lsr_val;
            3'd6: reg_rdata = 8'hB0; // CTS | DSR | DCD asserted
            3'd7: reg_rdata = scr;
        endcase
    end

    always_ff @(posedge clk) begin
        if (reset) begin
            ier     <= 8'd0;
            lcr     <= 8'h03;
            mcr     <= 8'd0;
            scr     <= 8'd0;
            divisor <= DEFAULT_DIV;
            tx_wptr <= 5'd0;
            tx_rptr <= 5'd0;
            rx_wptr <= 5'd0;
            rx_rptr <= 5'd0;
        end else begin
            if (tx_pop) tx_rptr <= tx_rptr + 5'd1;
            if (rx_push) begin
                rx_fifo[rx_wptr[3:0]] <= rx_push_data;
                rx_wptr               <= rx_wptr + 5'd1;
            end

            if (reg_valid && reg_write) begin
                case (reg_addr)
                    3'd0: begin
                        if (dlab) divisor[7:0] <= reg_wdata;
                        else if (!tx_full) begin
                            tx_fifo[tx_wptr[3:0]] <= reg_wdata;
                            tx_wptr               <= tx_wptr + 5'd1;
                        end
                    end
                    3'd1: begin
                        if (dlab) divisor[15:8] <= reg_wdata;
                        else      ier           <= reg_wdata;
                    end
                    3'd2: begin // FCR
                        if (reg_wdata[1]) begin rx_wptr <= 5'd0; rx_rptr <= 5'd0; end
                        if (reg_wdata[2]) begin tx_wptr <= 5'd0; tx_rptr <= 5'd0; end
                    end
                    3'd3: lcr <= reg_wdata;
                    3'd4: mcr <= reg_wdata;
                    3'd7: scr <= reg_wdata;
                    default: ;
                endcase
            end else if (reg_valid && !reg_write && reg_addr == 3'd0 && !dlab && !rx_empty) begin
                rx_rptr <= rx_rptr + 5'd1;
            end
        end
    end
endmodule
