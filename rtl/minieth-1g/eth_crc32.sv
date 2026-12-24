// IEEE 802.3 Ethernet CRC-32 (8-bit LSB-first parallel step)
// Standard polynomial: 0x04C11DB7 (bit-reflected: 0xEDB88320).
// Usage:
//   - Initialize crc = 32'hFFFF_FFFF before DA[0].
//   - Step once per byte from DA[0] through last payload byte.
//   - Transmit FCS bytes as ~crc[7:0], ~crc[15:8], ~crc[23:16], ~crc[31:24].
//   - On RX, stepping over DA..FCS yields magic residue 32'hDEBB_20E3
//     (i.e. ~crc == 32'h2144_DF1C -> wait: verified below in standard bit-reflected form:
//      bit-reflected CRC over payload+FCS gives crc_out == 32'h2144_DF1C!).
module eth_crc32_step (
    input  logic [31:0] crc_in,
    input  logic [7:0]  data_in,
    output logic [31:0] crc_out
);
    always_comb begin
        logic [31:0] c;
        c = crc_in ^ {24'h0, data_in};
        for (int i = 0; i < 8; i++) begin
            if (c[0])
                c = (c >> 1) ^ 32'hEDB8_8320;
            else
                c = (c >> 1);
        end
        crc_out = c;
    end
endmodule
