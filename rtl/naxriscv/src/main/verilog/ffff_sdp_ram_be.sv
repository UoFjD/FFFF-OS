`timescale 1ns/1ps

// Simple dual-port Block RAM with per-byte write enable for Xilinx 7-Series (Artix-7).
// Follows Vivado UG901 byte-write-enable SDP template with READ_FIRST (OLD_DATA) semantics
// on colliding read/write addresses, so each 512x64 L1D bank infers 1 RAMB36E1 instead of
// 8 fragmented RAMB18E1 blocks.
module ffff_sdp_ram_be #(
    parameter int DEPTH      = 512,
    parameter int ADDR_WIDTH = 9,
    parameter int BYTE_COUNT = 8
) (
    input  wire                        clk,
    input  wire                        wr_en,
    input  wire [ADDR_WIDTH-1:0]       wr_addr,
    input  wire [BYTE_COUNT*8-1:0]     wr_data,
    input  wire [BYTE_COUNT-1:0]       wr_mask,
    input  wire                        rd_en,
    input  wire [ADDR_WIDTH-1:0]       rd_addr,
    output wire [BYTE_COUNT*8-1:0]     rd_data
);
    (* ram_style = "block" *)
    reg [BYTE_COUNT*8-1:0] mem [0:DEPTH-1];
    reg [BYTE_COUNT*8-1:0] rd_data_q;

    assign rd_data = rd_data_q;

    always @(posedge clk) begin
        if (wr_en) begin
            for (int b = 0; b < BYTE_COUNT; b = b + 1) begin
                if (wr_mask[b]) begin
                    mem[wr_addr][b*8 +: 8] <= wr_data[b*8 +: 8];
                end
            end
        end
        if (rd_en) begin
            rd_data_q <= mem[rd_addr];
        end
    end
endmodule
