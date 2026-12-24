`timescale 1ns/1ps

// 5-case Verilator regression testbench for spi_autoboot_a7 (Artix-7 FFSP v1 + 3-byte 0x03 SPI READ + AXI4).
module spi_autoboot_a7_tb;
    localparam logic [23:0] TOC_ADDR   = 24'h40_0000;
    localparam logic [24:0] FLASH_SIZE = 25'h100_0000; // 16 MiB

    logic clk, mem_clk;
    initial begin clk = 1'b0; forever #5 clk = ~clk; end        // 100 MHz
    initial begin mem_clk = 1'b0; forever #4 mem_clk = ~mem_clk; end // 125 MHz

    logic        reset, mem_reset_n;
    logic        cal_success, cal_fail, jtag_override;
    logic        spi_sck_o, spi_cs_n, spi_mosi, spi_miso, spi_wp_n, spi_hold_n, spi_oe_n;

    logic        m_axi_awvalid, m_axi_awready;
    logic [31:0] m_axi_awaddr;
    logic [7:0]  m_axi_awlen;
    logic [2:0]  m_axi_awsize;
    logic [1:0]  m_axi_awburst;
    logic        m_axi_wvalid, m_axi_wready;
    logic [63:0] m_axi_wdata;
    logic [7:0]  m_axi_wstrb;
    logic        m_axi_wlast;
    logic        m_axi_bvalid, m_axi_bready;
    logic [1:0]  m_axi_bresp;

    logic        autoboot_cpu_release, busy, done, bad_magic, crc_fail, overridden;

    spi_autoboot_a7 #(
        .TOC_FLASH_ADDR   (TOC_ADDR),
        .FLASH_SIZE_BYTES (FLASH_SIZE),
        .MAX_ENTRIES      (16),
        .USE_STARTUPE2    (1'b0)
    ) dut (
        .clk                  (clk),
        .reset                (reset),
        .mem_clk              (mem_clk),
        .mem_reset_n          (mem_reset_n),
        .cal_success          (cal_success),
        .cal_fail             (cal_fail),
        .jtag_override        (jtag_override),
        .spi_sck_o            (spi_sck_o),
        .spi_cs_n             (spi_cs_n),
        .spi_mosi             (spi_mosi),
        .spi_miso             (spi_miso),
        .spi_wp_n             (spi_wp_n),
        .spi_hold_n           (spi_hold_n),
        .spi_oe_n             (spi_oe_n),
        .m_axi_awvalid        (m_axi_awvalid),
        .m_axi_awready        (m_axi_awready),
        .m_axi_awaddr         (m_axi_awaddr),
        .m_axi_awlen          (m_axi_awlen),
        .m_axi_awsize         (m_axi_awsize),
        .m_axi_awburst        (m_axi_awburst),
        .m_axi_wvalid         (m_axi_wvalid),
        .m_axi_wready         (m_axi_wready),
        .m_axi_wdata          (m_axi_wdata),
        .m_axi_wstrb          (m_axi_wstrb),
        .m_axi_wlast          (m_axi_wlast),
        .m_axi_bvalid         (m_axi_bvalid),
        .m_axi_bready         (m_axi_bready),
        .m_axi_bresp          (m_axi_bresp),
        .autoboot_cpu_release (autoboot_cpu_release),
        .busy                 (busy),
        .done                 (done),
        .bad_magic            (bad_magic),
        .crc_fail             (crc_fail),
        .overridden           (overridden)
    );

    // -------------------------------------------------------------------------
    // Behavioral 3-byte SPI NOR Flash model (opcode 0x03, clocked by clk edge detector)
    // -------------------------------------------------------------------------
    byte unsigned flash_mem [logic [23:0]];
    logic [7:0]  f_cmd, f_tx;
    logic [23:0] f_addr;
    int          f_bit, f_byte;
    logic        f_reading;
    logic        prev_sck;

    function automatic byte unsigned flash_read(input logic [23:0] a);
        if (flash_mem.exists(a)) return flash_mem[a];
        else return 8'hFF;
    endfunction

    always_ff @(posedge clk) begin
        prev_sck <= spi_sck_o;
        if (spi_cs_n) begin
            f_bit     <= 0;
            f_byte    <= 0;
            f_reading <= 1'b0;
            f_cmd     <= 8'd0;
            f_addr    <= 24'd0;
            spi_miso  <= 1'b0;
        end else begin
            if (spi_sck_o && !prev_sck && !f_reading) begin
                // Rising SCK: sample MOSI
                if (f_byte == 0) f_cmd  <= {f_cmd[6:0], spi_mosi};
                else             f_addr <= {f_addr[22:0], spi_mosi};
                if (f_bit == 7) begin
                    f_bit  <= 0;
                    f_byte <= f_byte + 1;
                    if (f_byte == 3) begin
                        if (f_cmd !== 8'h03)
                            $fatal(1, "Expected 3-byte SPI READ opcode 0x03, got 0x%02x", f_cmd);
                        f_reading <= 1'b1;
                        f_tx      <= flash_read({f_addr[22:0], spi_mosi});
                    end
                end else begin
                    f_bit <= f_bit + 1;
                end
            end else if (!spi_sck_o && prev_sck && f_reading) begin
                // Falling SCK: shift MISO
                spi_miso <= f_tx[7];
                if (f_bit == 7) begin
                    f_bit  <= 0;
                    f_addr <= f_addr + 24'd1;
                    f_tx   <= flash_read(f_addr + 24'd1);
                end else begin
                    f_bit <= f_bit + 1;
                    f_tx  <= {f_tx[6:0], 1'b0};
                end
            end
        end
    end

    // -------------------------------------------------------------------------
    // Behavioral AXI4 64-bit DDR3 slave with periodic backpressure
    // -------------------------------------------------------------------------
    byte unsigned ddr_mem [logic [31:0]];
    int           axi_wr_count;
    int           stall_cnt;
    logic         have_aw, have_w;
    logic [31:0]  lat_awaddr;
    logic [63:0]  lat_wdata;
    logic [7:0]   lat_wstrb;

    always_ff @(posedge mem_clk or negedge mem_reset_n) begin
        if (!mem_reset_n) begin
            m_axi_awready <= 1'b0;
            m_axi_wready  <= 1'b0;
            m_axi_bvalid  <= 1'b0;
            m_axi_bresp   <= 2'b00;
            have_aw       <= 1'b0;
            have_w        <= 1'b0;
            stall_cnt     <= 0;
            axi_wr_count  <= 0;
        end else begin
            stall_cnt <= stall_cnt + 1;
            m_axi_awready <= (!have_aw && !m_axi_bvalid && (stall_cnt % 3 != 0));
            m_axi_wready  <= (!have_w  && !m_axi_bvalid && (stall_cnt % 4 != 0));

            if (m_axi_awvalid && m_axi_awready) begin
                if (m_axi_awlen != 8'd0 || m_axi_awsize != 3'd3)
                    $fatal(1, "Unexpected AXI burst: len=%0d size=%0d", m_axi_awlen, m_axi_awsize);
                have_aw    <= 1'b1;
                lat_awaddr <= m_axi_awaddr;
            end
            if (m_axi_wvalid && m_axi_wready) begin
                have_w    <= 1'b1;
                lat_wdata <= m_axi_wdata;
                lat_wstrb <= m_axi_wstrb;
            end
            if (have_aw && have_w && !m_axi_bvalid) begin
                for (int k = 0; k < 8; k++) begin
                    if (lat_wstrb[k]) begin
                        /* verilator lint_off BLKSEQ */
                        ddr_mem[lat_awaddr + k] = lat_wdata[k*8 +: 8];
                        /* verilator lint_on BLKSEQ */
                    end
                end
                axi_wr_count <= axi_wr_count + 1;
                have_aw      <= 1'b0;
                have_w       <= 1'b0;
                m_axi_bvalid <= 1'b1;
            end else if (m_axi_bvalid && m_axi_bready) begin
                m_axi_bvalid <= 1'b0;
            end
        end
    end

    // -------------------------------------------------------------------------
    // Helpers: IEEE CRC32 + FFSP v1 builder
    // -------------------------------------------------------------------------
    function automatic logic [31:0] crc32_step(input logic [31:0] c, input byte unsigned b);
        logic [31:0] r;
        r = c ^ {24'd0, b};
        for (int i = 0; i < 8; i++) begin
            r = r[0] ? ({1'b0, r[31:1]} ^ 32'hEDB8_8320) : {1'b0, r[31:1]};
        end
        return r;
    endfunction

    task automatic put_u32(input logic [23:0] a, input logic [31:0] v);
        flash_mem[a + 24'd0] = v[7:0];
        flash_mem[a + 24'd1] = v[15:8];
        flash_mem[a + 24'd2] = v[23:16];
        flash_mem[a + 24'd3] = v[31:24];
    endtask

    task automatic build_ffsp_image(
        input logic [31:0] magic,
        input logic [31:0] p0_ddr,
        input int          p0_len,
        input logic [31:0] p1_ddr,
        input int          p1_len,
        input bit          corrupt_p1_data
    );
        logic [23:0] p0_off, p1_off, d0, d1;
        logic [31:0] c0, c1, ch;
        int i;
        flash_mem.delete();
        ddr_mem.delete();

        p0_off = TOC_ADDR + 24'h1000;
        p1_off = TOC_ADDR + 24'h2000;
        c0 = 32'hFFFF_FFFF;
        for (i = 0; i < p0_len; i++) begin
            byte unsigned b = 8'((i * 17 + 32'h33) & 32'hFF);
            flash_mem[p0_off + i[23:0]] = b;
            c0 = crc32_step(c0, b);
        end
        c0 = ~c0;

        c1 = 32'hFFFF_FFFF;
        for (i = 0; i < p1_len; i++) begin
            byte unsigned b = 8'((i * 29 + 32'hA5) & 32'hFF);
            flash_mem[p1_off + i[23:0]] = b;
            c1 = crc32_step(c1, b);
        end
        c1 = ~c1;
        if (corrupt_p1_data) begin
            flash_mem[p1_off + 24'd3] = flash_mem[p1_off + 24'd3] ^ 8'hFF;
        end

        // Header (20 bytes)
        put_u32(TOC_ADDR + 24'd0,  magic);
        put_u32(TOC_ADDR + 24'd4,  32'd1);   // version = 1
        put_u32(TOC_ADDR + 24'd8,  32'd2);   // entry_count = 2
        put_u32(TOC_ADDR + 24'd12, 32'd80);  // body_len = 2 * 40
        put_u32(TOC_ADDR + 24'd16, 32'd0);   // crc placeholder

        // Descriptor 0 (40 bytes at TOC + 20)
        d0 = TOC_ADDR + 24'd20;
        for (i = 0; i < 40; i++) flash_mem[d0 + i[23:0]] = 8'd0;
        put_u32(d0 + 24'd16, {8'd0, p0_off});
        put_u32(d0 + 24'd24, p0_ddr);
        put_u32(d0 + 24'd32, p0_len[31:0]);
        put_u32(d0 + 24'd36, c0);

        // Descriptor 1 (40 bytes at TOC + 60)
        d1 = TOC_ADDR + 24'd60;
        for (i = 0; i < 40; i++) flash_mem[d1 + i[23:0]] = 8'd0;
        put_u32(d1 + 24'd16, {8'd0, p1_off});
        put_u32(d1 + 24'd24, p1_ddr);
        put_u32(d1 + 24'd32, p1_len[31:0]);
        put_u32(d1 + 24'd36, c1);

        // Header + body CRC (bytes 16..19 hashed as 0)
        ch = 32'hFFFF_FFFF;
        for (i = 0; i < 100; i++) begin
            byte unsigned b = (i >= 16 && i <= 19) ? 8'h00 : flash_read(TOC_ADDR + i[23:0]);
            ch = crc32_step(ch, b);
        end
        put_u32(TOC_ADDR + 24'd16, ~ch);
    endtask

    task automatic reset_dut();
        reset         = 1'b1;
        mem_reset_n   = 1'b0;
        cal_success   = 1'b0;
        cal_fail      = 1'b0;
        jtag_override = 1'b0;
        repeat (6) @(posedge clk);
        mem_reset_n   = 1'b1;
        repeat (4) @(posedge clk);
        reset         = 1'b0;
        repeat (4) @(posedge clk);
        cal_success   = 1'b1;
    endtask

    initial begin
        // Case 1: Happy path (2 partitions: 37 B @ 0x8000_0000 + 29 B @ 0x801F_F003 unaligned!)
        build_ffsp_image(32'h5053_4646, 32'h8000_0000, 37, 32'h801F_F003, 29, 1'b0);
        reset_dut();
        wait (done || bad_magic || crc_fail);
        if (!done || !autoboot_cpu_release || bad_magic || crc_fail)
            $fatal(1, "Case 1 failed: done=%b rel=%b bad=%b crc=%b", done, autoboot_cpu_release, bad_magic, crc_fail);
        for (int i = 0; i < 37; i++) begin
            if (ddr_mem[32'h8000_0000 + i] !== flash_read(TOC_ADDR + 24'h1000 + i[23:0]))
                $fatal(1, "Case 1 p0 mismatch at %0d", i);
        end
        for (int i = 0; i < 29; i++) begin
            if (ddr_mem[32'h801F_F003 + i] !== flash_read(TOC_ADDR + 24'h2000 + i[23:0]))
                $fatal(1, "Case 1 p1 mismatch at %0d", i);
        end
        $display("PASS Case 1: 2-partition FFSP v1 boot + unaligned tail + AXI4 backpressure");

        // Case 2: Bad magic
        build_ffsp_image(32'hDEAD_BEEF, 32'h8000_0000, 16, 32'h801F_F000, 16, 1'b0);
        reset_dut();
        wait (done || bad_magic || crc_fail);
        if (!bad_magic || autoboot_cpu_release)
            $fatal(1, "Case 2 failed: bad_magic=%b rel=%b", bad_magic, autoboot_cpu_release);
        $display("PASS Case 2: bad_magic halts boot and keeps CPU in reset");

        // Case 3: Corrupted partition payload CRC
        build_ffsp_image(32'h5053_4646, 32'h8000_0000, 16, 32'h801F_F000, 24, 1'b1);
        reset_dut();
        wait (done || bad_magic || crc_fail);
        if (!crc_fail || autoboot_cpu_release)
            $fatal(1, "Case 3 failed: crc_fail=%b rel=%b", crc_fail, autoboot_cpu_release);
        $display("PASS Case 3: corrupted payload triggers crc_fail and keeps CPU in reset");

        // Case 4: Out-of-bounds DDR3 load address (0xA000_0000 exceeds 512 MiB window)
        build_ffsp_image(32'h5053_4646, 32'hA000_0000, 16, 32'h801F_F000, 16, 1'b0);
        reset_dut();
        wait (done || bad_magic || crc_fail);
        if (!bad_magic || autoboot_cpu_release)
            $fatal(1, "Case 4 failed: bad_magic=%b rel=%b", bad_magic, autoboot_cpu_release);
        $display("PASS Case 4: DDR3 >512 MiB out-of-bounds rejected");

        // Case 5: jtag_override asserted mid-transfer
        build_ffsp_image(32'h5053_4646, 32'h8000_0000, 64, 32'h801F_F000, 64, 1'b0);
        reset_dut();
        wait (busy);
        repeat (200) @(posedge clk);
        jtag_override = 1'b1;
        wait (overridden);
        repeat (100) @(posedge clk);
        if (busy || done || autoboot_cpu_release)
            $fatal(1, "Case 5 failed: busy=%b done=%b rel=%b", busy, done, autoboot_cpu_release);
        $display("PASS Case 5: jtag_override immediately halts loader and keeps CPU held");

        $display("ALL 5 CASES PASSED (spi_autoboot_a7_tb)");
        $finish;
    end

    initial begin
        #5_000_000;
        $fatal(1, "spi_autoboot_a7_tb timeout");
    end
endmodule
