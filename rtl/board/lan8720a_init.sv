`timescale 1ns/1ps
// One-shot Clause 22 owner at 90.909 MHz. Never block offline boot on cable or PHY.
// Read ID before writing BMCR, then allow the PHY to restart before handover.
module lan8720a_init #(
    parameter int SETTLE = 50_000_000,
    parameter int RECOVERY = 5_000_000,
    parameter int DIV = 200
) (
    input wire clk, reset, mdio_i,
    output wire mdc, mdio_low,
    output logic done, identified, reset_ok
);
    typedef enum logic [2:0] {WAIT_CLK, ISSUE, ACCEPT, RESULT, RECOVER, FINISHED} state_t;
    state_t state;
    logic [25:0] count;
    logic [1:0] op;
    logic id_high;
    wire [15:0] rd;
    wire busy, o, t;
    assign mdio_low = !t && !o;
    eth_mdio #(.CLK_DIV(DIV)) master (
        .clk(clk), .reset(reset), .start(state == ISSUE), .is_write(op == 2),
        .phy_addr(5'd1), .reg_addr(op==0 ? 5'd2 : op==1 ? 5'd3 : 5'd0),
        .wdata(16'h8000), .rdata(rd), .busy(busy),
        .mdc(mdc), .mdio_o(o), .mdio_t(t), .mdio_i(mdio_i)
    );
    always_ff @(posedge clk) begin
        if (reset) begin
            state <= WAIT_CLK;
            count <= 0;
            op <= 0;
            done <= 0;
            identified <= 0;
            reset_ok <= 0;
            id_high <= 0;
        end else case (state)
            WAIT_CLK, RECOVER: begin
                if (count == 26'(state == WAIT_CLK ? SETTLE-1 : RECOVERY-1)) begin
                    count <= 0;
                    state <= ISSUE;
                end else count <= count + 1;
            end
            ISSUE: state <= ACCEPT;
            ACCEPT: if (busy) state <= RESULT;
            RESULT: if (!busy) begin
                op <= op + 1;
                case (op)
                    0: begin id_high <= rd == 16'h0007; state <= ISSUE; end
                    1: begin
                        identified <= id_high && rd == 16'hc0f1;
                        state <= id_high && rd == 16'hc0f1 ? ISSUE : FINISHED;
                    end
                    2: state <= RECOVER;
                    3: begin reset_ok <= !rd[15] && rd != 0; state <= FINISHED; end
                endcase
            end
            FINISHED: done <= 1;
            default: state <= WAIT_CLK;
        endcase
    end
endmodule
