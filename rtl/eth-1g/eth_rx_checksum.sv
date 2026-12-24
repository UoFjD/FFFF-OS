// Pseudo-header and payload sums use byte contributions, so odd lengths need
// no special case. VLAN, fragmented IP and unsupported protocols use software.
module eth_rx_checksum (
    input  logic clk, reset, start, valid,
    input  logic [13:0] pos,
    input  logic [7:0] data,
    input  logic [13:0] frame_len,
    output logic [1:0] status
);
    logic [7:0] type_hi;
    logic ipv4, ipv6, version_ok, fragmented;
    logic [5:0] ihl;
    logic [15:0] ip_len, udp_len, udp_checksum;
    logic [7:0] protocol;
    logic [3:0] tcp_offset;
    logic [31:0] ip_sum, l4_sum;
    logic [15:0] l4_len;
    logic [6:0] l4_start;
    logic [16:0] l4_end;
    logic [15:0] byte_sum;
    logic ip_add, l4_add;
    logic [16:0] seed, ip_fold, l4_fold;
    logic [31:0] l4_total;
    wire [15:0] contribution = pos[0] ? {8'd0, data} : {data, 8'd0};
    wire protocol_ok = (protocol == 8'd6 && l4_len >= 20 && tcp_offset >= 5 &&
                        {10'd0,tcp_offset,2'b00} <= l4_len) ||
                       (protocol == 8'd17 && l4_len >= 8 && udp_len == l4_len && udp_checksum != 0);

    function automatic good_sum(input logic [16:0] folded);
        return folded == 17'h0ffff || folded == 17'h1fffe;
    endfunction

    always_comb begin
        status[0] = ipv4 && version_ok && ihl >= 20 && ip_len >= {10'd0,ihl} &&
                    l4_end <= {3'd0,frame_len} && good_sum(ip_fold);
        status[1] = version_ok && !fragmented && protocol_ok && l4_end <= {3'd0,frame_len} &&
                    (status[0] || ipv6) && good_sum(l4_fold);
    end

    // All fields used for the L4 boundary arrive before the L4 header. The
    // final checksum stages settle while the MAC receives the four FCS bytes.
    always_ff @(posedge clk) begin
        l4_start <= ipv4 ? 7'd14 + {1'b0,ihl} : 7'd54;
        l4_len <= ipv4 ? ip_len - {10'd0,ihl} : ip_len;
        l4_end <= {10'd0,l4_start} + {1'b0,l4_len};
        seed <= {1'b0,l4_len} + {9'd0,protocol};
        l4_total <= l4_sum + {15'd0,seed};
        ip_fold <= {1'b0,ip_sum[31:16]} + {1'b0,ip_sum[15:0]};
        l4_fold <= {1'b0,l4_total[31:16]} + {1'b0,l4_total[15:0]};
    end

    always_ff @(posedge clk) begin
        if (reset || start) begin
            type_hi <= 0;
            ipv4 <= 0;
            ipv6 <= 0;
            version_ok <= 0;
            fragmented <= 0;
            ihl <= 0;
            ip_len <= 0;
            protocol <= 0;
            udp_len <= 0;
            udp_checksum <= 0;
            tcp_offset <= 0;
            ip_sum <= 0;
            l4_sum <= 0;
            ip_add <= 0;
            l4_add <= 0;
        end else begin
            byte_sum <= contribution;
            ip_add <= valid && ipv4 && pos >= 14 && (pos < 34 || pos < {7'd0,l4_start});
            l4_add <= valid && ((ipv4 && pos >= 26 && pos < 34) ||
                      (ipv6 && pos >= 22 && pos < 54) ||
                      (((ipv4 && pos >= 34) || (ipv6 && pos >= 54)) &&
                       {7'd0,l4_start} <= pos && {3'd0,pos} < l4_end));
            if (ip_add) ip_sum <= ip_sum + {16'd0,byte_sum};
            if (l4_add) l4_sum <= l4_sum + {16'd0,byte_sum};
            if (valid) begin
                if (pos == 12) type_hi <= data;
                if (pos == 13) begin
                    ipv4 <= {type_hi,data} == 16'h0800;
                    ipv6 <= {type_hi,data} == 16'h86dd;
                end
                if (pos == 14) begin
                    version_ok <= (ipv4 && data[7:4] == 4) || (ipv6 && data[7:4] == 6);
                    ihl <= {data[3:0], 2'b00};
                end
                if (ipv4) begin
                    if (pos == 16) ip_len[15:8] <= data;
                    if (pos == 17) ip_len[7:0] <= data;
                    if (pos == 20) fragmented <= |(data & 8'hbf);
                    if (pos == 21) fragmented <= fragmented || data != 0;
                    if (pos == 23) protocol <= data;
                end
                if (ipv6) begin
                    if (pos == 18) ip_len[15:8] <= data;
                    if (pos == 19) ip_len[7:0] <= data;
                    if (pos == 20) protocol <= data;
                end
                if (pos == {7'd0,l4_start} + 14'd4) udp_len[15:8] <= data;
                if (pos == {7'd0,l4_start} + 14'd5) udp_len[7:0] <= data;
                if (pos == {7'd0,l4_start} + 14'd6) udp_checksum[15:8] <= data;
                if (pos == {7'd0,l4_start} + 14'd7) udp_checksum[7:0] <= data;
                if (pos == {7'd0,l4_start} + 14'd12) tcp_offset <= data[7:4];
            end
        end
    end
endmodule
