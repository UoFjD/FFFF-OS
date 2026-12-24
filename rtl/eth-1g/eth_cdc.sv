// Single-entry asynchronous mailbox. The payload stays stable while the
// four-phase request is asserted; the destination captures it once and returns
// an acknowledge level before the source releases the request.
//
// Independent-domain reset handling:
// - Destination reset returns ack to zero and clears d_data; the level
//   handshake naturally recovers when the destination leaves reset.
// - Source reset aborts the source request and runs a separate level-handshake
//   reset announcement (rst_req/rst_ack) so the destination flushes any pending
//   request/acknowledge before the source can become ready again.  The source
//   acknowledge synchronizers keep tracking the destination across s_reset so
//   an old acknowledge cannot be mistaken for a fresh transfer.
module eth_cdc #(parameter WIDTH = 1, parameter [WIDTH-1:0] RESET_VALUE = '0) (
    input logic s_clk, s_reset, s_valid,
    input logic [WIDTH-1:0] s_data,
    output logic s_ready,
    input logic d_clk, d_reset,
    output logic [WIDTH-1:0] d_data
);
    logic req, ack;
    (* ASYNC_REG = "TRUE" *)
    logic req_meta, req_sync, ack_meta = 1'b0, ack_sync = 1'b0;
    logic [WIDTH-1:0] hold_data = RESET_VALUE;

    // Source-reset announcement handshake (source -> destination -> source).
    logic rst_req, rst_ack;
    (* ASYNC_REG = "TRUE" *)
    logic rst_req_meta, rst_req_sync;
    (* ASYNC_REG = "TRUE" *)
    logic rst_ack_meta = 1'b0, rst_ack_sync = 1'b0;

    typedef enum logic [1:0] {S_IDLE, S_REQ, S_REL} s_state_t;
    typedef enum logic [1:0] {R_IDLE, R_REQ, R_REL} r_state_t;
    s_state_t s_state = S_IDLE;
    r_state_t r_state = R_IDLE;
    logic rst_pending = 1'b0;
    logic s_reset_q = 1'b0;

    assign s_ready = (s_state == S_IDLE) && !req && !rst_pending &&
                     (r_state == R_IDLE) && !rst_req &&
                     !ack_sync && !rst_ack_sync && !s_reset;

    // These synchronizers intentionally run through s_reset.  If they were
    // cleared locally, a stale remote ack=1 could look like ready while the
    // destination still belongs to the previous handshake.
    always_ff @(posedge s_clk) begin
        ack_meta     <= ack;
        ack_sync     <= ack_meta;
        rst_ack_meta <= rst_ack;
        rst_ack_sync <= rst_ack_meta;
    end

    always_ff @(posedge s_clk) begin
        s_reset_q <= s_reset;

        // Reset-announcement four-phase handshake.
        case (r_state)
            R_IDLE: begin
                rst_req <= 1'b0;
                if (rst_pending && !s_reset && (s_state == S_IDLE) && !req) begin
                    rst_req <= 1'b1;
                    r_state <= R_REQ;
                end
            end
            R_REQ: begin
                rst_req <= 1'b1;
                if (rst_ack_sync) begin
                    rst_req <= 1'b0;
                    r_state <= R_REL;
                end
            end
            R_REL: begin
                rst_req <= 1'b0;
                if (!rst_ack_sync) begin
                    r_state     <= R_IDLE;
                    rst_pending <= 1'b0;
                end
            end
            default: begin
                rst_req <= 1'b0;
                r_state <= R_IDLE;
            end
        endcase

        // Latch a source-reset event that needs the destination handshake
        // flushed.  If the source was already in the clean idle state
        // (req=0, observed ack=0), there is no stale destination state to
        // clear; skipping the announcement keeps ready/valid usable after an
        // idle reset.  A reset arriving while an announcement is already in
        // flight needs no second announcement: no data transfer can have
        // started in between.
        if (s_reset && !s_reset_q && (r_state == R_IDLE)) begin
            if ((s_state != S_IDLE) || req || ack_sync || rst_ack_sync)
                rst_pending <= 1'b1;
        end

        // Normal four-phase data request.  s_reset aborts req to zero; the
        // handshake above flushes the destination ack before ready returns.
        if (s_reset) begin
            s_state <= S_IDLE;
            req     <= 1'b0;
        end else begin
            case (s_state)
                S_IDLE: begin
                    req <= 1'b0;
                    if (s_valid && s_ready) begin
                        hold_data <= s_data;
                        req       <= 1'b1;
                        s_state   <= S_REQ;
                    end
                end
                S_REQ: begin
                    req <= 1'b1;
                    if (ack_sync) begin
                        req     <= 1'b0;
                        s_state <= S_REL;
                    end
                end
                S_REL: begin
                    req <= 1'b0;
                    if (!ack_sync)
                        s_state <= S_IDLE;
                end
                default: begin
                    req     <= 1'b0;
                    s_state <= S_IDLE;
                end
            endcase
        end
    end

    always_ff @(posedge d_clk) begin
        if (d_reset) begin
            req_meta     <= 1'b0;
            req_sync     <= 1'b0;
            rst_req_meta <= 1'b0;
            rst_req_sync <= 1'b0;
            ack          <= 1'b0;
            rst_ack      <= 1'b0;
            d_data       <= RESET_VALUE;
        end else begin
            req_meta     <= req;
            req_sync     <= req_meta;
            rst_req_meta <= rst_req;
            rst_req_sync <= rst_req_meta;
            rst_ack      <= rst_req_sync;
            if (rst_req_sync || rst_ack) begin
                ack <= 1'b0;
            end else if (!ack && req_sync) begin
                d_data <= hold_data;
                ack    <= 1'b1;
            end else if (ack && !req_sync) begin
                ack <= 1'b0;
            end
        end
    end
endmodule

module eth_reset_sync (
    input logic clk, async_reset,
    output logic reset
);
    (* ASYNC_REG = "TRUE" *)
    logic [2:0] release_pipe;
    always_ff @(posedge clk or posedge async_reset)
        if (async_reset) release_pipe <= 0;
        else release_pipe <= {release_pipe[1:0],1'b1};
    assign reset = !release_pipe[2];
endmodule
