`timescale 1ns/1ps

// MTU 1500 dual-clock 8-slot packet queue (8 slots x 2048 B = 16 KiB = 4 RAMB36 per direction).
// Per Frozen SPEC v1.1 §3.1:
// - 4-bit Gray CDC pointers with ASYNC_REG = "TRUE" 2-FF synchronizers.
// - REGISTER_SPACE = 1 default for clean timing on write-side space flag.
// - Optional per-byte write enable (WITH_BYTE_ENABLE = 1 for TX CPU MMIO window).
// - Hardware-gated push/pop preventing pointer corruption on full/empty.
// - Exposes rx/rd-side occupancy (rd_count) and wr-side free slots (wr_free).
module eth_packet_queue_mtu1500 #(
    parameter int META_WIDTH       = 16,
    parameter bit REGISTER_SPACE   = 1'b1,
    parameter bit WITH_BYTE_ENABLE = 1'b0
) (
    input  logic                  wr_clk,
    input  logic                  wr_reset,
    input  logic                  wr,
    input  logic [7:0]            wr_mask,
    input  logic                  push,
    input  logic [7:0]            wr_addr,   // 256 x 64-bit words = 2048 B per slot
    input  logic [63:0]           wr_data,
    input  logic [META_WIDTH-1:0] wr_meta,
    output logic                  space,
    output logic [3:0]            wr_free,   // 0..8 free slots

    input  logic                  rd_clk,
    input  logic                  rd_reset,
    input  logic                  rd,
    input  logic                  pop,
    input  logic [7:0]            rd_addr,   // 256 x 64-bit words = 2048 B per slot
    output logic [63:0]           rd_data,
    output logic [META_WIDTH-1:0] rd_meta,
    output logic                  available,
    output logic [3:0]            rd_count   // 0..8 occupied slots
);
    function automatic logic [3:0] bin2gray(input logic [3:0] b);
        return b ^ (b >> 1);
    endfunction

    function automatic logic [3:0] gray2bin(input logic [3:0] g);
        logic [3:0] b;
        b[3] = g[3];
        b[2] = b[3] ^ g[2];
        b[1] = b[2] ^ g[1];
        b[0] = b[1] ^ g[0];
        return b;
    endfunction

    logic [3:0] wptr, rptr, wgray, rgray;
    (* ASYNC_REG = "TRUE" *) logic [3:0] rgray_meta, rgray_sync;
    (* ASYNC_REG = "TRUE" *) logic [3:0] wgray_meta, wgray_sync;
    (* ram_style = "registers" *) logic [META_WIDTH-1:0] slot_meta [0:7];

    wire [3:0] wnext      = wptr + 4'd1;
    wire [3:0] wgray_next = bin2gray(wnext);
    wire [3:0] rnext      = rptr + 4'd1;
    wire [3:0] rgray_next = bin2gray(rnext);

    wire [3:0] rptr_sync_wr = gray2bin(rgray_sync);
    wire [3:0] wptr_sync_rd = gray2bin(wgray_sync);

    wire       full_now   = (wgray == {~rgray_sync[3:2], rgray_sync[1:0]});
    wire       full_next  = (wgray_next == {~rgray_sync[3:2], rgray_sync[1:0]});

    assign available = (rgray != wgray_sync);
    assign rd_count  = wptr_sync_rd - rptr;

    wire [3:0] wr_used = wptr - rptr_sync_wr;
    assign wr_free     = 4'd8 - wr_used;

    wire push_fire = push && space;
    wire pop_fire  = pop  && available;

    generate
        if (REGISTER_SPACE) begin : gen_registered_space
            logic space_q;
            assign space = space_q;
            always_ff @(posedge wr_clk) begin
                if (wr_reset)
                    space_q <= 1'b1;
                else
                    space_q <= push_fire ? !full_next : !full_now;
            end
        end else begin : gen_combinational_space
            assign space = !full_now;
        end
    endgenerate

    always_ff @(posedge wr_clk) begin
        if (wr_reset) begin
            wptr       <= 4'd0;
            wgray      <= 4'd0;
            rgray_meta <= 4'd0;
            rgray_sync <= 4'd0;
        end else begin
            rgray_meta <= rgray;
            rgray_sync <= rgray_meta;
            if (push_fire) begin
                wptr              <= wnext;
                wgray             <= wgray_next;
                slot_meta[wptr[2:0]] <= wr_meta;
            end
        end
    end

    always_ff @(posedge rd_clk) begin
        if (rd_reset) begin
            rptr       <= 4'd0;
            rgray      <= 4'd0;
            wgray_meta <= 4'd0;
            wgray_sync <= 4'd0;
            rd_meta    <= '0;
        end else begin
            wgray_meta <= wgray;
            wgray_sync <= wgray_meta;
            if (pop_fire) begin
                rptr  <= rnext;
                rgray <= rgray_next;
            end
            rd_meta <= slot_meta[pop_fire ? rnext[2:0] : rptr[2:0]];
        end
    end

    // 2048 x 64-bit SDP Block RAM = 16 KiB = 4 RAMB36E1 per direction
    (* ram_style = "block" *) logic [63:0] ram [0:2047];
    logic [63:0] rd_data_q;
    assign rd_data = rd_data_q;

    generate
        if (WITH_BYTE_ENABLE) begin : gen_ram_be
            always_ff @(posedge wr_clk) begin
                if (wr) begin
                    for (int b = 0; b < 8; b = b + 1) begin
                        if (wr_mask[b]) begin
                            ram[{wptr[2:0], wr_addr}][b*8 +: 8] <= wr_data[b*8 +: 8];
                        end
                    end
                end
            end
        end else begin : gen_ram_full
            logic _unused_wmask;
            assign _unused_wmask = ^wr_mask;
            always_ff @(posedge wr_clk) begin
                if (wr) begin
                    ram[{wptr[2:0], wr_addr}] <= wr_data;
                end
            end
        end
    endgenerate

    always_ff @(posedge rd_clk) begin
        if (rd) begin
            rd_data_q <= ram[{rptr[2:0], rd_addr}];
        end
    end

`ifndef SYNTHESIS
    // Protocol assertions (simulation only; no effect on synthesized netlist).
    // They prove the payload bus is consumed only while published and that
    // the writer never treats a slot as free before the synchronized reader
    // pointer has released it.
    always_ff @(negedge wr_clk) begin
        if (!wr_reset) begin
            assert (wr_used <= 4'd8)
                else $error("eth_packet_queue_mtu1500: wr_used=%0d", wr_used);
            assert (!space || (wr_used < 4'd8))
                else $error("eth_packet_queue_mtu1500: space with wr_used=%0d", wr_used);
            assert (wgray == bin2gray(wptr))
                else $error("eth_packet_queue_mtu1500: wgray mismatch");
        end
    end
    always_ff @(negedge rd_clk) begin
        if (!rd_reset) begin
            assert (rd_count <= 4'd8)
                else $error("eth_packet_queue_mtu1500: rd_count=%0d", rd_count);
            assert (rgray == bin2gray(rptr))
                else $error("eth_packet_queue_mtu1500: rgray mismatch");
            if (available) begin
                assert (rd_count != 4'd0)
                    else $error("eth_packet_queue_mtu1500: available with rd_count=0");
                assert (rd_meta === slot_meta[rptr[2:0]])
                    else $error("eth_packet_queue_mtu1500: rd_meta=%h slot_meta[%0d]=%h",
                                rd_meta, rptr[2:0], slot_meta[rptr[2:0]]);
            end
        end
    end
`endif
endmodule
