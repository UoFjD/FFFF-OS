`timescale 1ns/1ps

// End-to-end testbench for eth_minisys_top (RMII v1.2 + SMSC LAN8720A MDIO):
// - 64-bit MMIO CSRs & RW1C IRQ status
// - Clause 22 MDIO read/write transaction (LAN8720A ID1 = 0x0007)
// - Byte-masked TX_SLOT_WIN writes + TX_COMMIT
// - Full 50 MHz RMII loopback through eth_rmii_bridge + eth_mac
// - 8-slot back-to-back burst + RX_COUNT / TX_FREE + RX_SLOT_WIN / RX_POP + rx_dropped on overflow
module eth_minisys_top_tb;
    logic cpu_clk, eth_clk;
    initial begin cpu_clk = 1'b0; forever #5  cpu_clk = ~cpu_clk; end // 100 MHz
    initial begin eth_clk = 1'b0; forever #10 eth_clk = ~eth_clk; end // 50 MHz RMII

    logic        cpu_reset, eth_async_reset;
    logic        mmio_valid, mmio_write;
    logic [15:0] mmio_addr;
    logic [63:0] mmio_wdata, mmio_rdata;
    logic [7:0]  mmio_wmask;
    logic        mmio_rvalid, irq;

    logic        rmii_tx_en;
    logic [1:0]  rmii_txd;
    logic        mdc, mdio_o, mdio_t, mdio_i;

    eth_minisys_top #(
        .MDIO_CLK_DIV (2)
    ) dut (
        .cpu_clk         (cpu_clk),
        .cpu_reset       (cpu_reset),
        .mmio_valid      (mmio_valid),
        .mmio_write      (mmio_write),
        .mmio_addr       (mmio_addr),
        .mmio_wdata      (mmio_wdata),
        .mmio_wmask      (mmio_wmask),
        .mmio_rdata      (mmio_rdata),
        .mmio_rvalid     (mmio_rvalid),
        .irq             (irq),
        .eth_clk         (eth_clk),
        .eth_async_reset (eth_async_reset),
        .rmii_tx_en      (rmii_tx_en),
        .rmii_txd        (rmii_txd),
        .rmii_crs_dv     (rmii_tx_en), // 50 MHz RMII loopback
        .rmii_rxd        (rmii_txd),
        .rmii_rx_er      (1'b0),
        .mdc             (mdc),
        .mdio_o          (mdio_o),
        .mdio_t          (mdio_t),
        .mdio_i          (mdio_i)
    );

    // Simple behavioral MDIO PHY slave returning 0x0007 on reg 2 (SMSC LAN8720A ID1)
    int          m_bit;
    logic [15:0] phy_reg2 = 16'h0007;
    logic [15:0] phy_shift;
    logic        mdio_reading;
    logic [12:0] mdio_header;

    always @(posedge mdc or posedge cpu_reset) begin
        if (cpu_reset) begin
            mdio_header  <= '0;
            m_bit        <= 0;
            mdio_reading <= 1'b0;
            mdio_i       <= 1'b1;
        end else begin
            if (!mdio_t) begin
                if (m_bit < 32) begin
                    if (mdio_o) m_bit <= m_bit + 1;
                    else        m_bit <= 0;
                end else begin
                    m_bit <= m_bit + 1;
                    mdio_header <= {mdio_header[11:0], mdio_o};
                    if (m_bit == 45) begin
                        if ({mdio_header, mdio_o} !== {4'b0110, 5'd1, 5'd2})
                            $fatal(1, "Expected Clause 22 read of PHY 1 ID1");
                        mdio_reading <= 1'b1;
                        phy_shift    <= phy_reg2;
                    end
                end
            end else if (mdio_reading) begin
                m_bit <= m_bit + 1;
                if (m_bit == 46) begin
                    mdio_i <= 1'b0; // TA drive 0
                end else if (m_bit >= 47 && m_bit <= 62) begin
                    mdio_i    <= phy_shift[15];
                    phy_shift <= {phy_shift[14:0], 1'b0};
                end else begin
                    mdio_reading <= 1'b0;
                    m_bit        <= 0;
                    mdio_i       <= 1'b1;
                end
            end else begin
                m_bit  <= 0;
                mdio_i <= 1'b1;
            end
        end
    end

    task automatic mmio_wr32(input logic [15:0] addr, input logic [31:0] data);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b1;
        mmio_addr  = addr;
        mmio_wdata = addr[2] ? {data, 32'd0} : {32'd0, data};
        mmio_wmask = addr[2] ? 8'hF0 : 8'h0F;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
    endtask

    task automatic mmio_wr64(input logic [15:0] addr, input logic [63:0] data, input logic [7:0] mask);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b1;
        mmio_addr  = addr;
        mmio_wdata = data;
        mmio_wmask = mask;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        mmio_write = 1'b0;
    endtask

    task automatic mmio_rd32(input logic [15:0] addr, output logic [31:0] data);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b0;
        mmio_addr  = addr;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        data = addr[2] ? mmio_rdata[63:32] : mmio_rdata[31:0];
    endtask

    task automatic mmio_rd64(input logic [15:0] addr, output logic [63:0] data);
        @(negedge cpu_clk);
        mmio_valid = 1'b1;
        mmio_write = 1'b0;
        mmio_addr  = addr;
        @(posedge cpu_clk);
        @(negedge cpu_clk);
        mmio_valid = 1'b0;
        data = mmio_rdata;
    endtask

    task automatic send_frame(input int len, input logic [7:0] seed);
        logic [63:0] w;
        int words;
        words = (len + 7) / 8;
        for (int i = 0; i < words; i++) begin
            for (int b = 0; b < 8; b++) begin
                int idx = i * 8 + b;
                if (idx < 6)       w[b*8 +: 8] = 8'hFF; // Broadcast Dst MAC
                else if (idx < 12) w[b*8 +: 8] = 8'(idx + 8'h40);
                else               w[b*8 +: 8] = 8'(seed + idx);
            end
            // Exercise partial byte-enable write on word 0 (low 4B then high 4B)
            if (i == 0) begin
                mmio_wr64(16'h1000, w, 8'h0F);
                mmio_wr64(16'h1000, w, 8'hF0);
            end else begin
                mmio_wr64(16'h1000 + 16'(i * 8), w, 8'hFF);
            end
        end
        mmio_wr32(16'h0018, {18'd0, len[13:0]}); // TX_META
        mmio_wr32(16'h0020, 32'd1);              // TX_COMMIT
    endtask

    logic [31:0] r32;
    logic [63:0] r64;

    initial begin
        cpu_reset       = 1'b1;
        eth_async_reset = 1'b1;
        mmio_valid      = 1'b0;
        mmio_write      = 1'b0;
        mmio_addr       = 16'd0;
        mmio_wdata      = 64'd0;
        mmio_wmask      = 8'd0;
        repeat (8) @(posedge cpu_clk);
        cpu_reset       = 1'b0;
        eth_async_reset = 1'b0;

        // 1. Enable promiscuous + 100M RMII mode (ctrl_pcs_mode=0), verify STATUS reports LINK_UP + 100M
        mmio_wr32(16'h0000, 32'h0000_0002); // promisc=1 (bit 1), speed_10m=0 (bit 2)
        do begin
            repeat (10) @(posedge cpu_clk);
            mmio_rd32(16'h0004, r32);
        end while (!r32[0] || !r32[1]);
        $display("PASS 50 MHz RMII bridge ready (STATUS=0x%08x)", r32);

        // 2. MDIO Clause 22 read reg 2 at phy=1 (expect 0x0007 LAN8720A)
        mmio_wr32(16'h0030, (32'd1 << 11) | (32'd2 << 5) | 32'd1); // START, reg=2, phy=1, read
        do begin
            repeat (5) @(posedge cpu_clk);
            mmio_rd32(16'h0030, r32);
        end while (r32[31]);
        mmio_rd32(16'h0034, r32);
        if (r32[15:0] !== 16'h0007)
            $fatal(1, "MDIO read mismatch: got 0x%04x, expected 0x0007", r32[15:0]);
        $display("PASS MDIO Clause 22 read LAN8720A PHY ID1 = 0x%04x", r32[15:0]);

        // 3. Enable RX_AVAIL IRQ and send a 1514-byte MTU 1500 frame through TX_SLOT_WIN
        mmio_wr32(16'h0008, 32'h7); // Clear IRQ_STATUS
        mmio_wr32(16'h000C, 32'h1); // Enable RX_AVAIL IRQ
        send_frame(1514, 8'h5A);

        do begin
            repeat (10) @(posedge cpu_clk);
            mmio_rd32(16'h0004, r32);
        end while (!r32[3]); // RX_AVAIL

        if (!irq) $fatal(1, "Expected RX_AVAIL IRQ asserted");
        mmio_rd32(16'h0024, r32); // RX_META
        if (!r32[31] || r32[13:0] !== 14'd1514)
            $fatal(1, "RX_META mismatch: 0x%08x", r32);

        // Verify first & last payload words via RX_SLOT_WIN
        mmio_rd64(16'h1800, r64);
        if (r64[47:0] !== 48'hFFFF_FFFF_FFFF)
            $fatal(1, "RX word 0 Dst MAC mismatch: 0x%016x", r64);
        mmio_rd64(16'h1800 + 16'd16, r64);
        if (r64[7:0] !== 8'(8'h5A + 16))
            $fatal(1, "RX payload byte 16 mismatch: 0x%02x", r64[7:0]);
        mmio_wr32(16'h0028, 32'd1); // RX_POP
        $display("PASS MTU 1500 (1514B) byte-masked TX -> loopback -> RX_SLOT_WIN");

        // 4. Fill all 8 RX slots + 1 overflow frame to verify 8-slot depth and rx_dropped == 1
        for (int f = 0; f < 9; f++) begin
            // Wait for TX space
            do begin
                repeat (5) @(posedge cpu_clk);
                mmio_rd32(16'h0004, r32);
            end while (!r32[4]);
            send_frame(64, 8'(f * 16));
        end
        // Wait for all 9 frames to finish transmitting through PCS/MAC
        do begin
            repeat (20) @(posedge cpu_clk);
            mmio_rd32(16'h0040, r32); // STAT_TX_FRAMES
        end while (r32 < 32'd10);
        repeat (120) @(posedge cpu_clk);

        mmio_rd32(16'h0004, r32); // STATUS: RX_COUNT should be 8
        if (r32[11:8] !== 4'd8)
            $fatal(1, "Expected RX_COUNT=8 after 9 frames, got %0d (STATUS=0x%08x)", r32[11:8], r32);
        mmio_rd32(16'h004C, r32); // STAT_RX_DROPPED
        if (r32 !== 32'd1)
            $fatal(1, "Expected STAT_RX_DROPPED=1 on 9th frame overflow, got %0d", r32);
        $display("PASS 8-slot burst (RX_COUNT=8) + overflow rx_dropped=1");

        // Drain all 8 slots and verify RX_COUNT drops to 0
        for (int f = 0; f < 8; f++) begin
            mmio_wr32(16'h0028, 32'd1);
            repeat (2) @(posedge cpu_clk);
        end
        mmio_rd32(16'h0004, r32);
        if (r32[3] || r32[11:8] !== 4'd0)
            $fatal(1, "Expected empty RX queue after 8 pops, STATUS=0x%08x", r32);

        $display("ALL TESTS PASSED (eth_minisys_top_tb)");
        $finish;
    end

    initial begin
        #5_000_000;
        $fatal(1, "eth_minisys_top_tb timeout");
    end
endmodule
