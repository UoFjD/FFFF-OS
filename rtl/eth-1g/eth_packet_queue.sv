// Two frame slots per direction. A slot remains private to its writer until
// publish; a failed or overrun frame can be discarded without moving a pointer.
module eth_packet_queue #(
    parameter META_WIDTH = 16,
    parameter REGISTER_SPACE = 1'b0
) (
    input  logic wr_clk, wr_reset, wr, push,
    input  logic [10:0] wr_addr,
    input  logic [63:0] wr_data,
    input  logic [META_WIDTH-1:0] wr_meta,
    output logic space,
    input  logic rd_clk, rd_reset, rd, pop,
    input  logic [10:0] rd_addr,
    output logic [63:0] rd_data,
    output logic [META_WIDTH-1:0] rd_meta,
    output logic available
);
    logic [1:0] wptr, rptr, wgray, rgray;
    (* ASYNC_REG = "TRUE" *)
    logic [1:0] rgray_meta, rgray_sync, wgray_meta, wgray_sync;
    (* ram_style = "registers" *) logic [META_WIDTH-1:0] slot_meta [0:1];
    wire [1:0] wnext = wptr + 2'd1;
    wire [1:0] wgray_next = wnext ^ (wnext >> 1);
    wire [1:0] rnext = rptr + 2'd1;
    assign available = rgray != wgray_sync;

    generate
        if (REGISTER_SPACE) begin : registered_space
            logic space_q;
            assign space = space_q;
            // Account for a publish at this edge before granting any more writes.
            // A newly synchronized read can free space on the following cycle.
            always_ff @(posedge wr_clk) begin
                if (wr_reset) space_q <= 1'b1;
                else space_q <= push ? wgray_next != ~rgray_sync : wgray != ~rgray_sync;
            end
        end else begin : combinational_space
            assign space = wgray != ~rgray_sync;
        end
    endgenerate

    always_ff @(posedge wr_clk) begin
        if (wr_reset) begin
            wptr <= 0;
            wgray <= 0;
            rgray_meta <= 0;
            rgray_sync <= 0;
        end else begin
            rgray_meta <= rgray;
            rgray_sync <= rgray_meta;
            if (push) begin
                wptr <= wnext;
                wgray <= wgray_next;
                slot_meta[wptr[0]] <= wr_meta;
            end
        end
    end

    always_ff @(posedge rd_clk) begin
        if (rd_reset) begin
            rptr <= 0;
            rgray <= 0;
            wgray_meta <= 0;
            wgray_sync <= 0;
        end else begin
            wgray_meta <= wgray;
            wgray_sync <= wgray_meta;
            if (pop) begin
                rptr <= rnext;
                rgray <= rnext ^ (rnext >> 1);
            end
        end
        rd_meta <= slot_meta[rptr[0] ^ pop];
    end

    (* ram_style = "block" *) logic [63:0] ram [0:4095];
    always_ff @(posedge wr_clk)
        if (wr)
            ram[{wptr[0],wr_addr}] <= wr_data;
    always_ff @(posedge rd_clk)
        if (rd)
            rd_data <= ram[{rptr[0],rd_addr}];
endmodule
