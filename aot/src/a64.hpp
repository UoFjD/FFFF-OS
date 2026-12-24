#pragma once

#include <cstdint>
#include <optional>

inline uint32_t bits(uint32_t w, unsigned lo, unsigned n) { return (w >> lo) & ((1u << n) - 1); }
inline uint64_t ones(unsigned n) { return n == 64 ? ~0ull : (1ull << n) - 1; }
inline int64_t sx(uint64_t x, unsigned n) {
    const auto sign = 1ull << (n - 1);
    return static_cast<int64_t>((x ^ sign) - sign);
}
inline uint64_t ror(uint64_t value, unsigned amount, unsigned width) {
    return amount ? ((value >> amount) | (value << (width - amount))) & ones(width) : value;
}
inline bool pcrel(uint32_t w) { return (w & 0x1f000000) == 0x10000000; }
inline uint64_t pc_address(uint32_t w, uint64_t pc) {
    const auto imm = sx((bits(w, 5, 19) << 2) | bits(w, 29, 2), 21);
    return w >> 31 ? (pc & ~4095ull) + imm * 4096 : pc + imm;
}
inline bool bcond(uint32_t w) { return (w & 0xff000010) == 0x54000000; }
inline bool csel(uint32_t w) { return (w & 0x3fe00800) == 0x1a800000; }
inline bool indirect(uint32_t w) {
    return (w & 0xffdffc1f) == 0xd61f0000 || (w & 0xfffffc1f) == 0xd65f0000;
}
inline bool direct_call(uint32_t w) { return (w & 0xfc000000) == 0x94000000; }
inline bool direct_jump(uint32_t w) { return (w & 0xfc000000) == 0x14000000; }
inline std::optional<uint64_t> branch_target(uint32_t w, uint64_t pc) {
    if (direct_jump(w) || direct_call(w)) return pc + sx(bits(w, 0, 26), 26) * 4;
    if (bcond(w) || (w & 0x7e000000) == 0x34000000) return pc + sx(bits(w, 5, 19), 19) * 4;
    if ((w & 0x7e000000) == 0x36000000) return pc + sx(bits(w, 5, 14), 14) * 4;
    return {};
}
inline std::optional<uint64_t> logical_imm(uint32_t w, unsigned width) {
    unsigned n = bits(w, 22, 1), s = bits(w, 10, 6), r = bits(w, 16, 6);
    if (width == 32 && n) return {};
    unsigned pattern = (n << 6) | (s ^ 63);
    if (pattern < 2) return {};
    unsigned size = 1u << (31 - __builtin_clz(pattern));
    s &= size - 1;
    if (s == size - 1) return {};
    uint64_t item = ror(ones(s + 1), r & (size - 1), size);
    uint64_t value = item;
    for (unsigned i = size; i < width; i *= 2) value |= value << i;
    return value;
}

inline uint64_t fp_immediate(unsigned imm, bool d) {
    unsigned frac = d ? 52 : 23, exp = d ? 11 : 8, b = (imm >> 6) & 1;
    uint64_t exponent = ((b ^ 1) << (exp - 1)) | ((b ? ones(exp - 3) : 0) << 2) | ((imm >> 4) & 3);
    return (uint64_t(imm >> 7) << (exp + frac)) | (exponent << frac) | (uint64_t(imm & 15) << (frac - 4));
}
