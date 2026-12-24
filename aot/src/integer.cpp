#include "translate.hpp"

namespace {
unsigned rd(uint32_t w) { return bits(w, 0, 5); }
unsigned rn(uint32_t w) { return bits(w, 5, 5); }
unsigned rm(uint32_t w) { return bits(w, 16, 5); }
bool imm_arith(uint32_t w) { return (w & 0x1f800000) == 0x11000000; }
bool shift_arith(uint32_t w) { return (w & 0x1f200000) == 0x0b000000; }
bool ext_arith(uint32_t w) { return (w & 0x1fe00000) == 0x0b200000; }
bool imm_logic(uint32_t w) { return (w & 0x1f800000) == 0x12000000; }
bool shift_logic(uint32_t w) { return (w & 0x1f000000) == 0x0a000000; }
}

Flags Translator::flag_kind(uint32_t w) {
    if ((w & 0x20000000) && (imm_arith(w) || shift_arith(w) || ext_arith(w)))
        return (w & 0x40000000) ? Flags::sub : Flags::add;
    if (bits(w, 29, 2) == 3 && (imm_logic(w) || shift_logic(w))) return Flags::logic;
    return Flags::none;
}

bool Translator::local_flag_arithmetic(uint32_t w) {
    const unsigned width = w >> 31 ? 64 : 32, shift = bits(w, 10, 6);
    if (imm_arith(w)) return true;
    if (shift_arith(w)) return bits(w, 22, 2) != 3 && shift < width;
    if (ext_arith(w)) return (shift & 7) <= 4;
    if (imm_logic(w)) return logical_imm(w, width).has_value();
    return shift_logic(w) && shift < width;
}

void Translator::extend(int d, int src, unsigned option, unsigned sh) {
    bool sign = option & 4;
    unsigned width = 8u << (option & 3);
    if (width == 64) rv.shift(d, src, sh, 0);
    else if (sign && !sh && width == 32) rv.sextw(d, src);
    else if (sign && !sh && width <= 16)
        rv.i(0x13, d, 1, src, width == 8 ? 0x604 : 0x605); // sext.b / sext.h
    else if (!sign && !sh && width == 32) rv.zextw(d, src);
    else if (!sign && !sh && width == 16) rv.alu(d, src, 0, 4, 4, true); // zext.h
    else if (!sign && !sh && width == 8) rv.i(0x13, d, 7, src, 255);
    else {
        rv.shift(d, src, 64 - width, 0);
        rv.shift(d, d, 64 - width - sh, sign ? 2 : 1);
    }
}

void Translator::and_constant(int d, int src, uint64_t value, int tmp) {
    if (value == uint64_t(sx(value & 4095, 12))) rv.i(0x13, d, 7, src, value);
    else if (__builtin_popcountll(~value) == 1)
        rv.i(0x13, d, 1, src, 0x480 + __builtin_ctzll(~value)); // bclri
    else {
        rv.li(tmp, value);
        rv.alu(d, src, tmp, 7);
    }
}

bool Translator::arithmetic(uint32_t w, bool save) {
    bool wide = w >> 31;
    unsigned width = wide ? 64 : 32, d = rd(w), n = rn(w), m = rm(w);
    unsigned opc = bits(w, 29, 2), sh = bits(w, 10, 6), kind = bits(w, 22, 2);
    auto flags = flag_kind(w);
    if (imm_arith(w) || shift_arith(w) || ext_arith(w)) {
        bool immediate = imm_arith(w), ext = ext_arith(w), sub = opc & 2;
        if ((!immediate && !ext && (kind == 3 || sh >= width)) || (ext && (sh & 7) > 4)) return false;
        uint64_t imm = bits(w, 10, 12) << (bits(w, 22, 1) ? 12 : 0);
        int64_t signed_imm = sub ? -int64_t(imm) : int64_t(imm);
        if (flags == Flags::none && immediate && signed_imm >= -2048 && signed_imm < 2048) {
            int src = operand(A, n, true, true);
            int dest = wide ? result(d, true) : V;
            rv.i(wide ? 0x13 : 0x1b, dest, 0, src, signed_imm);
            write(d, dest, wide, true);
            return true;
        }
        if (flags == Flags::none && !immediate && !ext && !sh) {
            int lhs = operand(A, n), rhs = operand(B, m);
            int dest = wide ? result(d) : V;
            rv.alu(dest, lhs, rhs, 0, sub ? 0x20 : 0, !wide);
            write(d, dest, wide);
            return true;
        }
        if (flags != Flags::none && d == 31 && !save) {
            if (active_cc < 0 || active_cc >= 14) return true;
            unsigned predicate = active_cc / 2;
            if (flags == Flags::sub && (predicate <= 1 || predicate >= 4)) {
                bool signed_word = predicate >= 5;
                compare_left = operand(A, n, wide, immediate || ext, signed_word);
                if (immediate) {
                    if (imm) rv.li(B, imm);
                    else compare_right = 0;
                } else if (ext) {
                    if (m == 31) compare_right = 0;
                    else {
                        unsigned opt = bits(w, 13, 3), esh = sh & 7;
                        int src = operand(B, m, wide, false, false);
                        extend(B, src, opt, esh);
                        if (!wide) {
                            bool zext_nonneg = (opt == 0 || opt == 1) && esh <= 4;
                            bool already_sext = (opt == 4 || opt == 5) && esh == 0;
                            if (signed_word) {
                                if (!zext_nonneg && !already_sext) rv.sextw(B, B);
                            } else if (!zext_nonneg) {
                                rv.zextw(B, B);
                            }
                        }
                        compare_right = B;
                    }
                } else if (sh) {
                    if (m == 31) compare_right = 0;
                    else {
                        int src = operand(B, m, true);
                        rv.shift(B, src, sh, kind, !wide);
                        if (!wide && !signed_word && kind != 1) rv.zextw(B, B);
                        compare_right = B;
                    }
                } else compare_right = operand(B, m, wide, false, signed_word);
                return true;
            }
        }
        bool need_result = d != 31 || flags == Flags::none || save || flags == Flags::add || active_cc == 4 ||
                           active_cc == 5 || active_cc == 6 || active_cc == 7;
        read(A, n, wide, immediate || ext, flags != Flags::none);
        if (!immediate && !sub && flags == Flags::none && wide &&
                   ((!ext && kind == 0 && sh >= 1 && sh <= 3) ||
                    (ext && bits(w, 13, 3) == 2 && (sh & 7) <= 3))) {
            read(B, m);
            int amount = ext ? sh & 7 : sh;
            if (!amount) rv.alu(V, B, A, 0, 4, true); // add.uw
            else rv.alu(V, B, A, amount * 2, 0x10, ext); // shNadd[.uw]
        } else {
            if (immediate) rv.li(B, imm);
            else {
                read(B, m, wide, false, !ext && flags != Flags::none);
                if (ext) extend(B, B, bits(w, 13, 3), sh & 7);
                else rv.shift(B, B, sh, kind, !wide);
            }
            if (!wide && ext && flags != Flags::none) rv.sextw(B, B);
            if (need_result) rv.alu(V, A, B, 0, sub ? 0x20 : 0, !wide);
        }
        if (save && flags != Flags::none) descriptor(flags);
        if (flags != Flags::none && d != 31 && !wide) {
            rv.zextw(T, V);
            write(d, T);
        } else write(d, V, wide, flags == Flags::none && (immediate || ext));
        return true;
    }

    if (imm_logic(w) || shift_logic(w)) {
        constexpr int fn[] = {7, 6, 4, 7};
        bool immediate = imm_logic(w);
        auto mask = immediate ? logical_imm(w, width) : std::optional<uint64_t>{};
        if ((immediate && !mask) || (!immediate && sh >= width)) return false;
        // These bitwise operations consume only the low W result. Normalize once at writeback.
        if (!immediate && opc == 1 && n == 31 && !sh && !(w & 0x200000)) {
            int src = operand(B, m, wide);
            write(d, src);
            return true;
        }
        int lhs = (flags == Flags::none || !save) ? operand(A, n) : A;
        if (flags != Flags::none && save) read(A, n);
        int dest = wide && flags == Flags::none ? result(d, immediate) : V;
        if (immediate) {
            if (opc == 0 || opc == 3) and_constant(dest, lhs, *mask);
            else if (__builtin_popcountll(*mask) == 1)
                rv.i(0x13, dest, 1, lhs, (opc == 1 ? 0x280 : 0x680) + __builtin_ctzll(*mask)); // bseti/binvi
            else if (*mask == uint64_t(sx(*mask & 4095, 12)))
                rv.i(0x13, dest, fn[opc], lhs, *mask);
            else {
                rv.li(B, *mask);
                rv.alu(dest, lhs, B, fn[opc]);
            }
        } else {
            int rhs = operand(B, m);
            if (sh) {
                rv.shift(B, rhs, sh, kind, !wide);
                rhs = B;
            }
            rv.alu(dest, lhs, rhs, fn[opc], (w & 0x200000) ? 0x20 : 0); // andn/orn/xnor
        }
        if (flags == Flags::logic && !wide) {
            bool skip_sext = !save && immediate &&
                             (active_cc == 0 || active_cc == 1 || ((*mask & 0x80000000u) == 0));
            if (!skip_sext) rv.sextw(V, V);
        }
        if (save && flags != Flags::none) descriptor(flags);
        if (flags != Flags::none && d != 31 && !wide) {
            rv.zextw(T, V);
            write(d, T);
        } else write(d, dest, wide || (immediate && opc == 0), immediate && opc != 3);
        return true;
    }

    if ((w & 0x1f800000) == 0x12800000) { // movn/z/k
        unsigned shift = bits(w, 21, 2) * 16;
        if (shift >= width || opc == 1) return false;
        uint64_t value = uint64_t(bits(w, 5, 16)) << shift;
        if (opc == 3) {
            read(A, d, wide);
            and_constant(A, A, ~(65535ull << shift));
            rv.li(B, value);
            rv.alu(V, A, B, 6);
        } else rv.li(V, opc == 0 ? (~value & ones(width)) : value);
        write(d, V, wide);
        return true;
    }
    if ((w & 0x1f800000) == 0x13000000) { // sbfm/bfm/ubfm
        unsigned r = m | (bits(w, 21, 1) << 5), s = sh;
        if (bits(w, 22, 1) != wide || r >= width || s >= width || opc == 3) return false;
        int input = operand(A, n);
        unsigned src = r <= s ? r : 0, len = r <= s ? s - r + 1 : s + 1;
        unsigned dest = r <= s ? 0 : width - r;
        bool zero_extended = opc == 2 && len + dest <= 32;
        if (len == 1 && opc == 2 && dest == 0)
            rv.i(0x13, V, 5, input, 0x480 + src); // bexti
        else if (src == 0 && dest == 0 && opc != 1 && (len == 8 || len == 16)) {
            if (opc == 0) rv.i(0x13, V, 1, input, len == 8 ? 0x604 : 0x605);
            else if (len == 8) rv.i(0x13, V, 7, input, 255);
            else rv.alu(V, input, 0, 4, 4, true); // zext.h
        } else {
            rv.shift(A, input, 64 - src - len, 0);
            rv.shift(V, A, 64 - len - dest, opc == 0 ? 2 : 1);
            if (opc == 1) {
                read(B, d, wide);
                and_constant(B, B, ~(ones(len) << dest));
                rv.alu(V, B, V, 6);
            }
        }
        write(d, V, wide || zero_extended);
        return true;
    }
    if ((w & 0x7fa00000) == 0x13800000) { // extr, including ror immediate
        if (bits(w, 22, 1) != wide || sh >= width) return false;
        read(A, m, wide);
        if (m == n) rv.shift(V, A, sh, 3, !wide);
        else {
            rv.shift(V, A, sh, 1);
            if (sh) {
                read(B, n, wide);
                rv.shift(B, B, width - sh, 0);
                rv.alu(V, V, B, 6);
            }
        }
        write(d, V, wide);
        return true;
    }
    if ((w & 0x7fe00000) == 0x1ac00000 && (sh == 2 || sh == 3 || (sh >= 8 && sh <= 11))) {
        read(A, n, wide);
        read(B, m, wide);
        if (sh < 4) {
            rv.alu(V, A, B, sh == 2 ? 5 : 4, 1, !wide);
            rv.czero(V, V, B, false); // AArch64 division by zero returns zero.
        } else {
            constexpr int fn[] = {1, 5, 5, 5};
            constexpr int hi[] = {0, 0, 0x20, 0x30};
            rv.alu(V, A, B, fn[sh - 8], hi[sh - 8], !wide);
        }
        write(d, V, wide);
        return true;
    }
    if ((w & 0x7fe00000) == 0x5ac00000 && m == 0 && (sh <= 4 && (wide || sh != 3))) {
        read(A, n, wide);
        if (sh == 4) rv.i(wide ? 0x13 : 0x1b, V, 1, A, 0x600); // clz[w]
        else {
            rv.i(0x13, V, 5, A, 0x6b8); // rev8
            if (!wide) rv.shift(V, V, 32, 1);
            if (sh == 0 || sh == 1) {
                constexpr uint64_t masks[] = {
                    0x5555555555555555ull, 0x3333333333333333ull, 0x0f0f0f0f0f0f0f0full
                };
                for (unsigned i = 0; sh == 0 && i < 3; ++i) {
                    unsigned width = 1u << i;
                    rv.li(B, masks[i]);
                    rv.shift(A, V, width, 1);
                    rv.alu(A, A, B, 7);
                    rv.alu(V, V, B, 7);
                    rv.shift(V, V, width, 0);
                    rv.alu(V, V, A, 6);
                }
                if (sh == 1) {
                    if (wide) {
                        rv.li(B, 0x0000ffff0000ffffull);
                        rv.shift(A, V, 16, 1);
                        rv.alu(A, A, B, 7);
                        rv.alu(V, V, B, 7);
                        rv.shift(V, V, 16, 0);
                        rv.alu(V, V, A, 6);
                    }
                    rv.shift(V, V, wide ? 32 : 16, 3, !wide);
                }
            }
            if (wide && sh == 2) rv.shift(V, V, 32, 3);
        }
        write(d, V, wide);
        return true;
    }
    if ((w & 0x7fe00000) == 0x1b000000 ||
        (wide && ((w & 0x7fe00000) == 0x1b200000 || (w & 0x7fe00000) == 0x1ba00000))) {
        bool long_mul = bits(w, 21, 3);
        read(A, n, wide && !long_mul);
        read(B, m, wide && !long_mul);
        if (long_mul && !bits(w, 23, 1)) {
            rv.sextw(A, A);
            rv.sextw(B, B);
        }
        rv.alu(V, A, B, 0, 1, !wide);
        if ((sh & 31) != 31 || (sh & 32)) {
            read(A, sh & 31);
            bool sub = sh & 32;
            rv.alu(V, A, V, 0, sub ? 0x20 : 0, !wide);
        }
        write(d, V, wide);
        return true;
    }
    if (wide && (w & 0x7f60fc00) == 0x1b407c00) { // smulh/umulh
        read(A, n);
        read(B, m);
        rv.alu(V, A, B, bits(w, 23, 1) ? 3 : 1, 1);
        write(d, V);
        return true;
    }
    return false;
}
