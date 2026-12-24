`timescale 1ns/1ps

// Artix-7 hardware SPI NOR cold-boot loader (FFSP v1 + IEEE CRC32 + STARTUPE2).
// Per Frozen SPEC v1.1 §2.4:
// - Waits for DDR3 MIG init_calib_complete (cal_success) while holding CPU in reset.
// - Reads FFSP v1 TOC + firmware partitions at TOC_FLASH_ADDR using 3-byte SPI READ (0x03).
// - Enforces strict 512 MiB DDR3 bounds (0x8000_0000 .. 0x9FFF_FFFF).
// - Verifies header + per-partition IEEE CRC32 (0xEDB8_8320).
// - Streams 64-bit masked writes via toggle-CDC to a 64-bit AXI4 write master port.
// - Releases autoboot_cpu_release only after every partition passes CRC32.
// - Supports jtag_override -> immediate ST_HALT releasing the DDR write bus.
module spi_autoboot_a7 #(
    parameter logic [23:0] TOC_FLASH_ADDR   = 24'h40_0000, // 4 MiB configuration region
    parameter logic [24:0] FLASH_SIZE_BYTES = 25'h100_0000, // 16 MiB reachable with three address bytes
    parameter int          MAX_ENTRIES      = 64,
    parameter bit          USE_STARTUPE2    = 1'b1
) (
    input  logic        clk,          // System/SPI control clock (e.g. 100 MHz -> ~12.5 MHz SCK)
    input  logic        reset,        // Synchronous active-high reset in clk domain
    input  logic        mem_clk,      // DDR/AXI clock domain
    input  logic        mem_reset_n,  // Active-low reset in mem_clk domain
    input  logic        cal_success,  // MIG init_calib_complete
    input  logic        cal_fail,     // Optional calibration error flag (tie 0 if unused)
    input  logic        jtag_override,

    // Artix-7 QSPI Flash pins (Bank 14 fixed config pins; SCK via STARTUPE2 or spi_sck_o)
    output logic        spi_sck_o,
    output logic        spi_cs_n,
    output logic        spi_mosi,
    input  logic        spi_miso,
    output logic        spi_wp_n,
    output logic        spi_hold_n,
    output logic        spi_oe_n,     // Active-low tri-state control (high when idle/done)

    // 64-bit AXI4 single-beat write master in mem_clk domain
    output logic        m_axi_awvalid,
    input  logic        m_axi_awready,
    output logic [31:0] m_axi_awaddr,
    output logic [7:0]  m_axi_awlen,
    output logic [2:0]  m_axi_awsize,
    output logic [1:0]  m_axi_awburst,
    output logic        m_axi_wvalid,
    input  logic        m_axi_wready,
    output logic [63:0] m_axi_wdata,
    output logic [7:0]  m_axi_wstrb,
    output logic        m_axi_wlast,
    input  logic        m_axi_bvalid,
    output logic        m_axi_bready,
    input  logic [1:0]  m_axi_bresp,

    // Status & CPU reset release
    output logic        autoboot_cpu_release,
    output logic        busy,
    output logic        done,
    output logic        bad_magic,
    output logic        crc_fail,
    output logic        overridden
);
    localparam logic [31:0] FFSP_MAGIC = 32'h5053_4646; // "FFSP" LE
    localparam logic [31:0] CRC32_POLY = 32'hEDB8_8320;
    localparam logic [29:0] DDR_SIZE30 = 30'h2000_0000; // 512 MiB

    typedef enum logic [3:0] {
        ST_WAIT_CAL,
        ST_DUMMY_CLK,
        ST_CS_SETUP,
        ST_CMD_BYTE,
        ST_READ_BYTE,
        ST_WAIT_WR,
        ST_CS_HOLD,
        ST_CHECK_CRC,
        ST_CS_IDLE,
        ST_DONE,
        ST_HALT
    } state_t;

    typedef enum logic [1:0] {
        MODE_HDR  = 2'd0,
        MODE_DESC = 2'd1,
        MODE_DATA = 2'd2
    } mode_t;

    state_t state;
    mode_t  mode;

    // 2-FF input synchronizers into clk domain
    (* ASYNC_REG = "TRUE" *) logic cal_ok_sync_meta, cal_ok_sync;
    (* ASYNC_REG = "TRUE" *) logic cal_fail_sync_meta, cal_fail_sync;
    (* ASYNC_REG = "TRUE" *) logic mem_rst_sync_meta, mem_rst_sync;
    (* ASYNC_REG = "TRUE" *) logic jtag_ov_sync_meta, jtag_ov_sync;
    (* ASYNC_REG = "TRUE" *) logic wr_ack_sync_meta, wr_ack_sync;

    // Toggle-CDC write payload (stable throughout ST_WAIT_WR)
    logic [28:0] cur_ddr_off; // Byte offset inside 512 MiB DDR3 [0 .. 0x1FFF_FFFF]
    logic [63:0] wr_data;
    logic [7:0]  wr_be;
    logic        wr_req_tgl, mem_ack_tgl;
    wire         wr_pending = (wr_req_tgl != wr_ack_sync);

    logic spi_dclk_r, spi_cs_n_r, spi_mosi_r, spi_oe_n_r;
    assign spi_sck_o  = spi_dclk_r;
    assign spi_cs_n   = spi_cs_n_r;
    assign spi_mosi   = spi_mosi_r;
    assign spi_wp_n   = 1'b1;
    assign spi_hold_n = 1'b1;
    assign spi_oe_n   = spi_oe_n_r;

    wire cfg_eos;
`ifdef SYNTHESIS
    generate
        if (USE_STARTUPE2) begin : gen_startupe2
            (* DONT_TOUCH = "TRUE" *)
            STARTUPE2 #(
                .PROG_USR      ("FALSE"),
                .SIM_CCLK_FREQ (0.0)
            ) u_startupe2 (
                .CFGCLK    (),
                .CFGMCLK   (),
                .EOS       (cfg_eos),
                .PREQ      (),
                .CLK       (1'b0),
                .GSR       (1'b0),
                .GTS       (1'b0),
                .KEYCLEARB (1'b1),
                .PACK      (1'b0),
                .USRCCLKO  (spi_dclk_r),
                .USRCCLKTS (spi_oe_n_r),
                .USRDONEO  (1'b1),
                .USRDONETS (1'b1)
            );
        end else begin : gen_no_startupe2
            assign cfg_eos = 1'b1;
        end
    endgenerate
`else
    assign cfg_eos = 1'b1;
    wire _unused_startupe2 = USE_STARTUPE2;
`endif

    logic [2:0]  phase, bit_cnt, cmd_idx, byte_lane;
    logic [3:0]  delay_cnt, crc_rem;
    logic [7:0]  tx_shift, rx_shift, crc_byte;
    logic [6:0]  entry_count, part_idx;
    logic [5:0]  hdr_byte_idx;
    logic [23:0] hdr_shift;
    logic [23:0] spi_addr, desc_flash_addr, part_flash_addr;
    logic [24:0] bytes_rem;
    logic [31:0] expected_crc, crc_reg;
    logic        addr_err, finish_after_wr;

    wire [31:0] next_word32   = {rx_shift, hdr_shift};
    wire [25:0] flash_end_chk = {2'b0, part_flash_addr} + {1'b0, bytes_rem};
    wire [29:0] dram_end_chk  = {1'b0, cur_ddr_off} + {5'd0, bytes_rem};
    wire [31:0] body_len_calc = {25'd0, entry_count} * 32'd40;

    assign done                 = (state == ST_DONE);
    assign autoboot_cpu_release = done;
    assign busy                 = (state != ST_WAIT_CAL) && (state != ST_DONE) && (state != ST_HALT);

    always_ff @(posedge clk) begin
        if (reset) begin
            cal_ok_sync_meta   <= 1'b0; cal_ok_sync   <= 1'b0;
            cal_fail_sync_meta <= 1'b0; cal_fail_sync <= 1'b0;
            mem_rst_sync_meta  <= 1'b0; mem_rst_sync  <= 1'b0;
            jtag_ov_sync_meta  <= 1'b0; jtag_ov_sync  <= 1'b0;
            wr_ack_sync_meta   <= 1'b0; wr_ack_sync   <= 1'b0;
        end else begin
            cal_ok_sync_meta   <= cal_success;   cal_ok_sync   <= cal_ok_sync_meta;
            cal_fail_sync_meta <= cal_fail;      cal_fail_sync <= cal_fail_sync_meta;
            mem_rst_sync_meta  <= mem_reset_n;   mem_rst_sync  <= mem_rst_sync_meta;
            jtag_ov_sync_meta  <= jtag_override; jtag_ov_sync  <= jtag_ov_sync_meta;
            wr_ack_sync_meta   <= mem_ack_tgl;   wr_ack_sync   <= wr_ack_sync_meta;
        end
    end

    always_ff @(posedge clk) begin
        if (reset) begin
            state           <= ST_WAIT_CAL;
            mode            <= MODE_HDR;
            phase           <= 3'd0;
            bit_cnt         <= 3'd0;
            delay_cnt       <= 4'd0;
            cmd_idx         <= 3'd0;
            tx_shift        <= 8'd0;
            rx_shift        <= 8'd0;
            spi_addr        <= TOC_FLASH_ADDR;
            hdr_byte_idx    <= 6'd0;
            entry_count     <= 7'd0;
            part_idx        <= 7'd0;
            desc_flash_addr <= TOC_FLASH_ADDR + 24'd20;
            hdr_shift       <= 24'd0;
            expected_crc    <= 32'd0;
            part_flash_addr <= 24'd0;
            bytes_rem       <= 25'd0;
            addr_err        <= 1'b0;
            crc_reg         <= 32'hFFFF_FFFF;
            crc_byte        <= 8'd0;
            crc_rem         <= 4'd0;
            wr_data         <= 64'd0;
            wr_be           <= 8'd0;
            cur_ddr_off     <= 29'd0;
            byte_lane       <= 3'd0;
            finish_after_wr <= 1'b0;
            wr_req_tgl      <= 1'b0;
            spi_oe_n_r      <= 1'b1;
            spi_dclk_r      <= 1'b0;
            spi_cs_n_r      <= 1'b1;
            spi_mosi_r      <= 1'b0;
            bad_magic       <= 1'b0;
            crc_fail        <= 1'b0;
            overridden      <= 1'b0;
        end else begin
            if (crc_rem != 4'd0) begin
                crc_reg  <= (crc_reg[0] ^ crc_byte[0]) ? ({1'b0, crc_reg[31:1]} ^ CRC32_POLY) : {1'b0, crc_reg[31:1]};
                crc_byte <= {1'b0, crc_byte[7:1]};
                crc_rem  <= crc_rem - 4'd1;
            end

            if (jtag_ov_sync && (state != ST_DONE) && (state != ST_HALT)) begin
                overridden <= 1'b1;
                spi_dclk_r <= 1'b0;
                spi_cs_n_r <= 1'b1;
                spi_oe_n_r <= 1'b1;
                state      <= ST_HALT;
            end else begin
                case (state)
                    ST_WAIT_CAL: begin
                        spi_dclk_r <= 1'b0;
                        spi_cs_n_r <= 1'b1;
                        spi_oe_n_r <= 1'b1;
                        if (cal_ok_sync && !cal_fail_sync && mem_rst_sync && cfg_eos) begin
                            mode            <= MODE_HDR;
                            spi_addr        <= TOC_FLASH_ADDR;
                            hdr_byte_idx    <= 6'd0;
                            part_idx        <= 7'd0;
                            desc_flash_addr <= TOC_FLASH_ADDR + 24'd20;
                            crc_reg         <= 32'hFFFF_FFFF;
                            spi_oe_n_r      <= 1'b0;
                            phase           <= 3'd0;
                            delay_cnt       <= 4'd15; // 16 dummy CCLKs with CS#=1 for STARTUPE2
                            state           <= ST_DUMMY_CLK;
                        end
                    end

                    ST_DUMMY_CLK: begin
                        spi_cs_n_r <= 1'b1;
                        spi_mosi_r <= 1'b0;
                        if (phase == 3'd0)      spi_dclk_r <= 1'b0;
                        else if (phase == 3'd4) spi_dclk_r <= 1'b1;

                        if (phase != 3'd7) begin
                            phase <= phase + 3'd1;
                        end else begin
                            phase <= 3'd0;
                            if (delay_cnt != 4'd0) begin
                                delay_cnt <= delay_cnt - 4'd1;
                            end else begin
                                spi_dclk_r <= 1'b0;
                                delay_cnt  <= 4'd4;
                                state      <= ST_CS_SETUP;
                            end
                        end
                    end

                    ST_CS_SETUP: begin
                        spi_dclk_r <= 1'b0;
                        spi_cs_n_r <= 1'b0;
                        if (delay_cnt != 4'd0) begin
                            delay_cnt <= delay_cnt - 4'd1;
                        end else begin
                            // Standard 3-byte SPI READ opcode 0x03 (covers 4 MiB / 16 MiB flash)
                            cmd_idx  <= 3'd0;
                            tx_shift <= 8'h03;
                            phase    <= 3'd0;
                            bit_cnt  <= 3'd0;
                            state    <= ST_CMD_BYTE;
                        end
                    end

                    ST_CMD_BYTE: begin
                        if (phase == 3'd0) begin
                            spi_dclk_r <= 1'b0;
                            spi_mosi_r <= tx_shift[7];
                        end else if (phase == 3'd4) begin
                            spi_dclk_r <= 1'b1;
                        end

                        if (phase != 3'd7) begin
                            phase <= phase + 3'd1;
                        end else begin
                            phase <= 3'd0;
                            if (bit_cnt != 3'd7) begin
                                bit_cnt  <= bit_cnt + 3'd1;
                                tx_shift <= {tx_shift[6:0], 1'b0};
                            end else begin
                                bit_cnt <= 3'd0;
                                // 1 opcode byte + 3 address bytes = 4 bytes total (cmd_idx 0..3)
                                if (cmd_idx == 3'd3) begin
                                    spi_mosi_r <= 1'b0;
                                    state      <= ST_READ_BYTE;
                                end else begin
                                    cmd_idx  <= cmd_idx + 3'd1;
                                    tx_shift <= (cmd_idx == 3'd0) ? spi_addr[23:16] :
                                                (cmd_idx == 3'd1) ? spi_addr[15:8]  : spi_addr[7:0];
                                end
                            end
                        end
                    end

                    ST_READ_BYTE: begin
                        if (phase == 3'd0) begin
                            spi_dclk_r <= 1'b0;
                        end else if (phase == 3'd4) begin
                            spi_dclk_r <= 1'b1;
                        end else if (phase == 3'd6) begin
                            rx_shift <= {rx_shift[6:0], spi_miso};
                        end

                        if (phase != 3'd7) begin
                            phase <= phase + 3'd1;
                        end else begin
                            phase <= 3'd0;
                            if (bit_cnt != 3'd7) begin
                                bit_cnt <= bit_cnt + 3'd1;
                            end else begin
                                bit_cnt <= 3'd0;
                                case (mode)
                                    MODE_HDR: begin
                                        hdr_shift <= next_word32[31:8];
                                        if (hdr_byte_idx != 6'd63)
                                            hdr_byte_idx <= hdr_byte_idx + 6'd1;
                                        // Header bytes 16..19 (crc field) are hashed as zero
                                        crc_byte <= (hdr_byte_idx >= 6'd16 && hdr_byte_idx <= 6'd19) ? 8'h00 : rx_shift;
                                        crc_rem  <= 4'd8;
                                        if ((hdr_byte_idx == 6'd3  && next_word32 != FFSP_MAGIC) ||
                                            (hdr_byte_idx == 6'd7  && next_word32 != 32'd1) ||
                                            (hdr_byte_idx == 6'd11 && (next_word32 == 32'd0 || next_word32 > MAX_ENTRIES[31:0])) ||
                                            (hdr_byte_idx == 6'd15 && next_word32 != body_len_calc)) begin
                                            bad_magic <= 1'b1;
                                            delay_cnt <= 4'd4;
                                            state     <= ST_CS_HOLD;
                                        end else begin
                                            if (hdr_byte_idx == 6'd11) entry_count  <= next_word32[6:0];
                                            if (hdr_byte_idx == 6'd15) bytes_rem    <= next_word32[24:0];
                                            if (hdr_byte_idx == 6'd19) expected_crc <= next_word32;
                                            if (hdr_byte_idx >= 6'd20) begin
                                                bytes_rem <= bytes_rem - 25'd1;
                                                if (bytes_rem == 25'd1) begin
                                                    delay_cnt <= 4'd4;
                                                    state     <= ST_CS_HOLD;
                                                end
                                            end
                                        end
                                    end

                                    MODE_DESC: begin
                                        hdr_shift <= next_word32[31:8];
                                        if (hdr_byte_idx != 6'd63)
                                            hdr_byte_idx <= hdr_byte_idx + 6'd1;
                                        if (hdr_byte_idx == 6'd15) begin
                                            addr_err <= 1'b0;
                                        end else if (hdr_byte_idx == 6'd19) begin
                                            // 24-bit SPI flash offset (bytes 16..19 LE, upper 8 bits must be 0)
                                            part_flash_addr <= next_word32[23:0];
                                            if (next_word32[31:24] != 8'd0)
                                                addr_err <= 1'b1;
                                        end else if (hdr_byte_idx == 6'd27) begin
                                            // Strict 512 MiB DDR3 range: 0x8000_0000 .. 0x9FFF_FFFF -> [31:29] == 3'b100
                                            cur_ddr_off <= next_word32[28:0];
                                            if (next_word32[31:29] != 3'b100)
                                                addr_err <= 1'b1;
                                        end else if ((hdr_byte_idx >= 6'd20 && hdr_byte_idx <= 6'd23) ||
                                                     (hdr_byte_idx >= 6'd28 && hdr_byte_idx <= 6'd31)) begin
                                            if (rx_shift != 8'h00)
                                                addr_err <= 1'b1;
                                        end else if (hdr_byte_idx == 6'd35) begin
                                            bytes_rem <= next_word32[24:0];
                                            if (next_word32[31:25] != 7'd0)
                                                addr_err <= 1'b1;
                                        end else if (hdr_byte_idx == 6'd39) begin
                                            expected_crc <= next_word32;
                                            delay_cnt    <= 4'd4;
                                            state        <= ST_CS_HOLD;
                                        end
                                    end

                                    MODE_DATA: begin
                                        crc_byte  <= rx_shift;
                                        crc_rem   <= 4'd8;
                                        bytes_rem <= bytes_rem - 25'd1;
                                        wr_data[{byte_lane, 3'b000} +: 8] <= rx_shift;
                                        wr_be[byte_lane]                  <= 1'b1;
                                        if ((byte_lane == 3'd7) || (bytes_rem == 25'd1)) begin
                                            wr_req_tgl      <= ~wr_req_tgl;
                                            finish_after_wr <= (bytes_rem == 25'd1);
                                            spi_dclk_r      <= 1'b0;
                                            state           <= ST_WAIT_WR;
                                        end else begin
                                            byte_lane <= byte_lane + 3'd1;
                                        end
                                    end

                                    default: state <= ST_HALT;
                                endcase
                            end
                        end
                    end

                    ST_WAIT_WR: begin
                        spi_dclk_r <= 1'b0;
                        if (!wr_pending) begin
                            wr_data     <= 64'd0;
                            wr_be       <= 8'd0;
                            byte_lane   <= 3'd0;
                            cur_ddr_off <= {cur_ddr_off[28:3] + 26'd1, 3'b000};
                            if (finish_after_wr) begin
                                delay_cnt <= 4'd4;
                                state     <= ST_CS_HOLD;
                            end else begin
                                state <= ST_READ_BYTE;
                            end
                        end
                    end

                    ST_CS_HOLD: begin
                        spi_dclk_r <= 1'b0;
                        if (delay_cnt != 4'd0) begin
                            delay_cnt <= delay_cnt - 4'd1;
                        end else begin
                            spi_cs_n_r <= 1'b1;
                            state      <= ST_CHECK_CRC;
                        end
                    end

                    ST_CHECK_CRC: begin
                        if (bad_magic) begin
                            state <= ST_HALT;
                        end else if (crc_rem == 4'd0 && !wr_pending) begin
                            if (mode == MODE_DESC &&
                                (addr_err ||
                                 flash_end_chk > {1'b0, FLASH_SIZE_BYTES} ||
                                 dram_end_chk > DDR_SIZE30)) begin
                                bad_magic <= 1'b1;
                                state     <= ST_HALT;
                            end else if ((mode == MODE_DESC && bytes_rem == 25'd0) ? (expected_crc != 32'd0) :
                                         (mode != MODE_DESC && (~crc_reg) != expected_crc)) begin
                                crc_fail <= 1'b1;
                                state    <= ST_HALT;
                            end else if (mode == MODE_DESC && bytes_rem != 25'd0) begin
                                mode      <= MODE_DATA;
                                spi_addr  <= part_flash_addr;
                                byte_lane <= cur_ddr_off[2:0];
                                wr_data   <= 64'd0;
                                wr_be     <= 8'd0;
                                crc_reg   <= 32'hFFFF_FFFF;
                                delay_cnt <= 4'd8;
                                state     <= ST_CS_IDLE;
                            end else if (mode == MODE_HDR) begin
                                mode         <= MODE_DESC;
                                spi_addr     <= desc_flash_addr;
                                hdr_byte_idx <= 6'd0;
                                delay_cnt    <= 4'd8;
                                state        <= ST_CS_IDLE;
                            end else if (part_idx + 7'd1 == entry_count) begin
                                state <= ST_DONE;
                            end else begin
                                mode            <= MODE_DESC;
                                part_idx        <= part_idx + 7'd1;
                                desc_flash_addr <= desc_flash_addr + 24'd40;
                                spi_addr        <= desc_flash_addr + 24'd40;
                                hdr_byte_idx    <= 6'd0;
                                delay_cnt       <= 4'd8;
                                state           <= ST_CS_IDLE;
                            end
                        end
                    end

                    ST_CS_IDLE: begin
                        spi_dclk_r <= 1'b0;
                        spi_cs_n_r <= 1'b1;
                        if (delay_cnt != 4'd0) begin
                            delay_cnt <= delay_cnt - 4'd1;
                        end else begin
                            delay_cnt <= 4'd4;
                            state     <= ST_CS_SETUP;
                        end
                    end

                    ST_DONE, ST_HALT: begin
                        spi_dclk_r <= 1'b0;
                        spi_cs_n_r <= 1'b1;
                        spi_oe_n_r <= 1'b1;
                    end

                    default: state <= ST_HALT;
                endcase
            end
        end
    end

    // =========================================================================
    // 64-bit AXI4 single-beat write master in mem_clk domain (toggle-CDC)
    // =========================================================================
    (* ASYNC_REG = "TRUE" *) logic mem_req_sync_meta, mem_req_sync;
    typedef enum logic [1:0] {
        AXI_IDLE = 2'd0,
        AXI_SEND = 2'd1,
        AXI_RESP = 2'd2
    } axi_state_t;

    axi_state_t axi_st;
    logic       aw_done, w_done;

    assign m_axi_awlen   = 8'd0;      // 1 beat
    assign m_axi_awsize  = 3'd3;      // 8 bytes (64-bit)
    assign m_axi_awburst = 2'b01;     // INCR
    assign m_axi_wlast   = 1'b1;
    assign m_axi_awvalid = (axi_st == AXI_SEND) && !aw_done;
    assign m_axi_wvalid  = (axi_st == AXI_SEND) && !w_done;
    assign m_axi_bready  = (axi_st == AXI_RESP);

    // Unused response error bits reserved for diagnostics
    logic _unused_bresp;
    assign _unused_bresp = ^m_axi_bresp;

    always_ff @(posedge mem_clk or negedge mem_reset_n) begin
        if (!mem_reset_n) begin
            mem_req_sync_meta <= 1'b0;
            mem_req_sync      <= 1'b0;
            mem_ack_tgl       <= 1'b0;
            axi_st            <= AXI_IDLE;
            aw_done           <= 1'b0;
            w_done            <= 1'b0;
            m_axi_awaddr      <= 32'd0;
            m_axi_wdata       <= 64'd0;
            m_axi_wstrb       <= 8'd0;
        end else begin
            mem_req_sync_meta <= wr_req_tgl;
            mem_req_sync      <= mem_req_sync_meta;

            case (axi_st)
                AXI_IDLE: begin
                    if (mem_req_sync != mem_ack_tgl) begin
                        m_axi_awaddr <= {3'b100, cur_ddr_off[28:3], 3'b000};
                        m_axi_wdata  <= wr_data;
                        m_axi_wstrb  <= wr_be;
                        aw_done      <= 1'b0;
                        w_done       <= 1'b0;
                        axi_st       <= AXI_SEND;
                    end
                end

                AXI_SEND: begin
                    if (m_axi_awvalid && m_axi_awready) aw_done <= 1'b1;
                    if (m_axi_wvalid  && m_axi_wready)  w_done  <= 1'b1;
                    if ((aw_done || (m_axi_awvalid && m_axi_awready)) &&
                        (w_done  || (m_axi_wvalid  && m_axi_wready))) begin
                        axi_st <= AXI_RESP;
                    end
                end

                AXI_RESP: begin
                    if (m_axi_bvalid) begin
                        mem_ack_tgl <= ~mem_ack_tgl;
                        axi_st      <= AXI_IDLE;
                    end
                end

                default: axi_st <= AXI_IDLE;
            endcase
        end
    end
endmodule
