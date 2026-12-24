#include "translate.hpp"

namespace {
uint64_t vector_immediate(uint32_t w) {
    unsigned mode = bits(w, 12, 4), imm = bits(w, 16, 3) * 32 + bits(w, 5, 5);
    bool op = bits(w, 29, 1);
    if (mode == 15) {
        uint64_t value = fp_immediate(imm, op);
        return op ? value : value | (value << 32);
    }
    if (mode == 14 && op) {
        uint64_t value = 0;
        for (unsigned i = 0; i < 8; ++i)
            if (imm & (1u << i)) value |= 255ull << (i * 8);
        return value;
    }
    uint32_t v;
    if (mode < 8) v = imm << ((mode / 2) * 8);
    else if (mode < 12) v = imm * 0x10001u << (((mode - 8) / 2) * 8);
    else if (mode < 14) {
        unsigned shift = (mode - 11) * 8;
        v = (imm << shift) | ones(shift);
    } else v = imm * 0x01010101u;
    if (op) v = ~v;
    return v | (uint64_t(v) << 32);
}
}

bool Translator::vector(uint32_t w) {
    unsigned d = bits(w, 0, 5), n = bits(w, 5, 5), m = bits(w, 16, 5);
    unsigned esz = bits(w, 22, 2);
    bool q = bits(w, 30, 1), u = bits(w, 29, 1), fp64 = esz & 1;
    unsigned length = q ? 16 : 8;

    // A lane loop can write through unless a source occupies the destination.
    // Narrowing "2" instructions replace only the upper half.
    auto output = [&](bool aliases, bool high = false) {
        return aliases ? stage : vreg(d) + (high ? 8 : 0);
    };
    auto finish = [&](int out, unsigned bytes, bool high = false) {
        if (out == stage) {
            for (unsigned i = 0; i < bytes; i += 8) {
                rv.i(0x03, V, 3, state, stage + i);
                rv.store(V, 3, state, vreg(d) + i + (high ? 8 : 0));
            }
        }
        if (bytes == 8 && !high) rv.store(0, 3, state, vreg(d) + 8);
    };
    auto load = [&](int reg, int offset, unsigned size, bool sign = false) {
        rv.i(0x03, reg, size == 3 || sign ? size : size + 4, state, offset);
    };
    if ((w & 0xbfe08400) == 0x2e000000) { // EXT
        unsigned offset = bits(w, 11, 4);
        if (offset >= length) return false;
        auto source = [&](unsigned at) { return vreg(at < length ? n : m) + at % length; };
        auto extract_half = [&](int dst, unsigned at) {
            unsigned aligned = at & ~7u;
            unsigned shift = (at & 7) * 8;
            load(dst, source(aligned), 3);
            if (shift) {
                load(B, source(aligned + 8), 3);
                rv.shift(dst, dst, shift, 1);
                rv.shift(B, B, 64 - shift, 0);
                rv.alu(dst, dst, B, 6);
            }
        };
        // Read both source halves before writing an overlapping destination.
        extract_half(V, offset);
        if (q) extract_half(U, offset + 8);
        rv.store(V, 3, state, vreg(d));
        rv.store(q ? U : 0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xbf000000) == 0x0d000000 && (bits(w, 23, 1) || m == 0)) { // AOT_SINGLE (LD1..4/ST1..4 single + LD1R..4R)
        unsigned scale = bits(w, 14, 2), size = bits(w, 10, 2), bit = bits(w, 12, 1);
        bool is_load = bits(w, 22, 1);
        bool replicate = scale == 3;
        bool legal = replicate ? (!bit && is_load) :
                     (scale == 0 || (scale == 1 && !(size & 1)) ||
                      (scale == 2 && (size == 0 || (size == 1 && !bit))));
        if (legal) {
            unsigned nregs = bits(w, 13, 1) * 2 + bits(w, 21, 1) + 1;
            unsigned lane = (unsigned(q) << 3) | (bit << 2) | size;
            unsigned es = replicate ? size : ((scale == 2 && size == 1) ? 3u : scale);
            if (!replicate) lane >>= es;
            unsigned bytes = 1u << es;
            read(A, n, true, true);
            auto emit_broadcast = [&](unsigned dst_reg) {
                if (es != 3) {
                    // One bit per lane broadcasts the zero-extended element by multiplication.
                    rv.li(T, UINT64_MAX / ones(8 << es));
                    rv.alu(V, V, T, 0, 1);
                }
                rv.store(V, 3, state, vreg(dst_reg));
                rv.store(q ? V : 0, 3, state, vreg(dst_reg) + 8);
            };
            auto emit_aligned_body = [&]() {
                for (unsigned i = 0; i < nregs; ++i) {
                    unsigned r = (d + i) & 31;
                    int disp = int(i * bytes);
                    if (replicate) {
                        rv.i(0x03, V, es == 3 ? 3 : es + 4, A, disp);
                        emit_broadcast(r);
                    } else if (is_load) {
                        rv.i(0x03, V, es == 3 ? 3 : es + 4, A, disp);
                        rv.store(V, es, state, vreg(r) + int(lane * bytes));
                    } else {
                        load(V, vreg(r) + int(lane * bytes), es);
                        rv.store(V, es, A, disp);
                    }
                }
            };
            if (es == 0) {
                emit_aligned_body();
            } else {
                // Fast aligned path with strict-align byte fallback (zero NaxRiscv misaligned traps).
                rv.i(0x13, T, 7, A, int(bytes - 1));
                auto unal = rv.branch(1, T, 0);
                emit_aligned_body();
                auto done = rv.size;
                rv.emit(0x6f);
                rv.patch_branch(unal, rv.size);
                for (unsigned i = 0; i < nregs; ++i) {
                    unsigned r = (d + i) & 31;
                    int mdisp = int(i * bytes);
                    if (replicate) {
                        rv.i(0x03, V, 4, A, mdisp);
                        for (unsigned b = 1; b < bytes; ++b) {
                            rv.i(0x03, B, 4, A, mdisp + int(b));
                            rv.shift(B, B, int(b * 8), 0);
                            rv.alu(V, V, B, 6);
                        }
                        emit_broadcast(r);
                    } else if (is_load) {
                        int voff = vreg(r) + int(lane * bytes);
                        for (unsigned b = 0; b < bytes; ++b) {
                            rv.i(0x03, V, 4, A, mdisp + int(b));
                            rv.store(V, 0, state, voff + int(b));
                        }
                    } else {
                        int voff = vreg(r) + int(lane * bytes);
                        for (unsigned b = 0; b < bytes; ++b) {
                            rv.i(0x03, V, 4, state, voff + int(b));
                            rv.store(V, 0, A, mdisp + int(b));
                        }
                    }
                }
                rv.patch_jal(done, rv.size);
            }
            if (bits(w, 23, 1)) {
                if (m == 31) rv.addi(A, A, int(nregs * bytes));
                else {
                    read(B, m);
                    rv.alu(A, A, B);
                }
                write(n, A, true, true);
            }
            return true;
        }
    }
    if ((w & 0x9ff80c00) == 0x0f000400) {
        unsigned mode = bits(w, 12, 4);
        if (mode == 15 && u && !q) return false;
        rv.li(V, vector_immediate(w));
        for (unsigned i = 0; i < length; i += 8) {
            if (mode < 12 && (mode & 1)) {
                load(A, vreg(d) + i, 3);
                rv.alu(A, A, V, u ? 7 : 6);
                rv.store(A, 3, state, vreg(d) + i);
            } else rv.store(V, 3, state, vreg(d) + i);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    bool ins_reg = (w & 0xffe0fc00) == 0x4e001c00;
    if (ins_reg || (w & 0xffe08400) == 0x6e000400) {
        unsigned imm = bits(w, 16, 5);
        if (!(imm & 15)) return false;
        unsigned size = __builtin_ctz(imm), lane = imm >> (size + 1);
        if (ins_reg) read(V, n, size == 3);
        else {
            unsigned src = bits(w, 11, 4) >> size;
            load(V, vreg(n) + (src << size), size);
        }
        rv.store(V, size, state, vreg(d) + (lane << size));
        return true;
    }
    auto copy = w & 0xbfe0fc00;
    bool scalar_dup = (w & 0xffe0fc00) == 0x5e000400;
    if (scalar_dup || copy == 0x0e000400 || copy == 0x0e000c00 ||
        copy == 0x0e003c00 || copy == 0x0e002c00) {
        unsigned imm = bits(w, 16, 5);
        if (!(imm & 15)) return false;
        unsigned size = __builtin_ctz(imm), lane = imm >> (size + 1);
        if (copy == 0x0e003c00 || copy == 0x0e002c00) { // umov/smov
            bool sign = copy == 0x0e002c00;
            if (sign ? size > (q ? 2u : 1u) : (q ? size != 3 : size == 3)) return false;
            load(V, vreg(n) + (lane << size), size, sign);
            write(d, V, q || !sign);
            return true;
        }
        if (copy == 0x0e000c00) {
            if (lane || (!q && size == 3)) return false;
            read(A, n, size == 3);
        } else {
            if (!scalar_dup && !q && size == 3) return false;
            load(A, vreg(n) + (lane << size), size);
        }
        if (scalar_dup) rv.store(A, 3, state, vreg(d));
        else for (unsigned i = 0; i < length; i += 1u << size)
            rv.store(A, size, state, vreg(d) + i);
        if (scalar_dup || !q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }

    auto three = w & 0xbfe0fc00;
    if (three == 0x0e201c00 || three == 0x0e601c00 || three == 0x0ea01c00 ||
        three == 0x0ee01c00 || three == 0x2e201c00) {
        int fn = u ? 4 : (esz & 2) ? 6 : 7;
        int hi = !u && (esz & 1) ? 0x20 : 0;
        for (unsigned i = 0; i < length; i += 8) {
            load(A, vreg(n) + i, 3);
            load(B, vreg(m) + i, 3);
            rv.alu(V, A, B, fn, hi);
            rv.store(V, 3, state, vreg(d) + i);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if (three == 0x2e601c00 || three == 0x2ea01c00 || three == 0x2ee01c00) { // BSL / BIT / BIF
        for (unsigned i = 0; i < length; i += 8) {
            load(A, vreg(n) + i, 3);
            load(B, vreg(m) + i, 3);
            load(T, vreg(d) + i, 3);
            if (esz == 1) { // BSL: (A & T) | (B & ~T) = B ^ ((A ^ B) & T)
                rv.alu(V, A, B, 4);
                rv.alu(V, V, T, 7);
                rv.alu(V, V, B, 4);
            } else if (esz == 2) { // BIT: (A & B) | (T & ~B) = T ^ ((A ^ T) & B)
                rv.alu(V, A, T, 4);
                rv.alu(V, V, B, 7);
                rv.alu(V, V, T, 4);
            } else { // BIF: (A & ~B) | (T & B) = A ^ ((T ^ A) & B)
                rv.alu(V, T, A, 4);
                rv.alu(V, V, B, 7);
                rv.alu(V, V, A, 4);
            }
            rv.store(V, 3, state, vreg(d) + i);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xbf208c00) == 0x0e000800 && bits(w, 12, 2) && (esz != 3 || q)) { // UZP / TRN / ZIP
        unsigned bytes = 1u << esz, lanes = length / bytes;
        unsigned kind = bits(w, 12, 2), part = bits(w, 14, 1);
        const int out = output(d == n || d == m);
        for (unsigned i = 0; i < lanes; ++i) {
            unsigned src = (kind == 1 ? i < lanes / 2 : !(i & 1)) ? n : m;
            unsigned j = kind == 1 ? (i % (lanes / 2)) * 2 + part :
                         kind == 2 ? (i & ~1u) + part : i / 2 + part * (lanes / 2);
            load(V, vreg(src) + j * bytes, esz);
            rv.store(V, esz, state, out + i * bytes);
        }
        finish(out, length);
        return true;
    }
    if ((w & 0xbf3ffc00) == 0x0e200800 || (w & 0xbf3ffc00) == 0x2e200800 ||
        (w & 0xbf3ffc00) == 0x0e201800) { // REV16 / REV32 / REV64
        unsigned width = u ? 2 : bits(w, 12, 1) ? 1 : 3;
        if (esz < width) {
            unsigned bytes = 1u << esz, block = 1u << width;
            const int out = output(d == n);
            for (unsigned i = 0; i < length; i += bytes) {
                load(V, vreg(n) + (i ^ (block - bytes)), esz);
                rv.store(V, esz, state, out + i);
            }
            finish(out, length);
            return true;
        }
    }
    if ((w & 0x9f80fc00) == 0x0f001400) { // SSRA / USRA
        unsigned imm = bits(w, 16, 7);
        if (imm >= 8 && (imm < 64 || q)) {
            unsigned size = 31 - __builtin_clz(imm) - 3, width = 8 << size;
            unsigned shift = 2 * width - imm;
            for (unsigned i = 0; i < (length >> size); ++i) {
                load(A, vreg(n) + (i << size), size, !u);
                if (shift == 64) {
                    if (u) rv.li(V, 0);
                    else rv.shift(V, A, 63, 2);
                } else rv.shift(V, A, shift, u ? 1 : 2);
                load(B, vreg(d) + (i << size), size);
                rv.alu(V, B, V);
                rv.store(V, size, state, vreg(d) + (i << size));
            }
            if (!q) rv.store(0, 3, state, vreg(d) + 8);
            return true;
        }
    }
    if ((w & 0xbf80fc00) == 0x0f008400) { // SHRN / SHRN2
        unsigned imm = bits(w, 16, 7);
        if (imm >= 8 && imm < 64) {
            unsigned size = 31 - __builtin_clz(imm) - 3, width = 8 << size;
            unsigned shift = 2 * width - imm;
            const int out = output(d == n, q);
            for (unsigned i = 0; i < (8u >> size); ++i) {
                load(A, vreg(n) + (i << (size + 1)), size + 1);
                rv.shift(V, A, shift, 1);
                rv.store(V, size, state, out + (i << size));
            }
            finish(out, 8, q);
            return true;
        }
    }
    if (esz < 3) { // AOT_VWIDE: SADDL/UADDL/SADDW/UADDW/SSUBL/USUBL/SSUBW/USUBW/SMULL/UMULL/SMLAL/UMLAL/SMLSL/UMLSL/SHLL
        const uint32_t lf = w & 0x9f20fc00;
        const bool shift_long = (w & 0xbf3ffc00) == 0x2e213800;
        const unsigned form = bits(w, 12, 4);
        if (shift_long || lf == 0x0e200000 || lf == 0x0e201000 || lf == 0x0e202000 ||
            lf == 0x0e203000 || lf == 0x0e208000 || lf == 0x0e20a000 || lf == 0x0e20c000) {
            const bool wide_left = !shift_long && (form == 1 || form == 3);
            const unsigned a_off = (!wide_left && q) ? 8u : 0u;
            const unsigned b_off = q ? 8u : 0u;
            const int out = output(d == n || (!shift_long && (d == m || form == 8 || form == 10)));
            for (unsigned i = 0; i < (8u >> esz); ++i) {
                load(A, vreg(n) + a_off + (i << (wide_left ? esz + 1 : esz)), wide_left ? esz + 1 : esz, !u);
                if (shift_long) {
                    rv.shift(V, A, int(8u << esz), 0);
                } else {
                    load(B, vreg(m) + b_off + (i << esz), esz, !u);
                    if (form <= 3) {
                        rv.alu(V, A, B, 0, form >= 2 ? 0x20 : 0);
                    } else {
                        rv.alu(V, A, B, 0, 1);
                        if (form == 8 || form == 10) {
                            load(T, vreg(d) + (i << (esz + 1)), esz + 1);
                            rv.alu(V, T, V, 0, form == 10 ? 0x20 : 0);
                        }
                    }
                }
                rv.store(V, esz + 1, state, out + (i << (esz + 1)));
            }
            finish(out, 16);
            return true;
        }
    }
    {
        const uint32_t vint = w & 0x9f20fc00;
        const bool vscalar = bits(w, 28, 1);
        const bool vlegal = vscalar ? (q && esz == 3) : (q || esz != 3);
        const unsigned vlen = vscalar ? 8 : length;
        const uint32_t vform = w & 0x0000fc00;
        if (vlegal &&
            (vint == (vscalar ? 0x1e208c00u : 0x0e208c00u) ||
             vint == (vscalar ? 0x1e203400u : 0x0e203400u) ||
             vint == (vscalar ? 0x1e203c00u : 0x0e203c00u))) { // CMEQ / CMTST / CMGT / CMHI / CMGE / CMHS
            bool sign = !u && (vform == 0x3400 || vform == 0x3c00);
            for (unsigned i = 0; i < vlen; i += 1u << esz) {
                load(A, vreg(n) + i, esz, sign);
                load(B, vreg(m) + i, esz, sign);
                if (vform == 0x8c00) {
                    if (u) { rv.alu(V, A, B, 4); rv.i(0x13, V, 3, V, 1); } // (A == B)
                    else { rv.alu(V, A, B, 7); rv.alu(V, 0, V, 3); }       // ((A & B) != 0)
                } else if (vform == 0x3400) {
                    rv.alu(V, B, A, u ? 3 : 2);                            // (A > B)
                } else {
                    rv.alu(V, A, B, u ? 3 : 2); rv.i(0x13, V, 4, V, 1);    // (A >= B)
                }
                rv.alu(V, 0, V, 0, 0x20);
                rv.store(V, esz, state, vreg(d) + i);
            }
            if (!q || vscalar) rv.store(0, 3, state, vreg(d) + 8);
            return true;
        }
        if (vlegal && m == 0 &&
            (vint == (vscalar ? 0x1e208800u : 0x0e208800u) ||
             vint == (vscalar ? 0x1e209800u : 0x0e209800u) ||
             (vint == (vscalar ? 0x1e20a800u : 0x0e20a800u) && !u))) { // CMGT/CMGE/CMEQ/CMLE/CMLT #0
            for (unsigned i = 0; i < vlen; i += 1u << esz) {
                load(A, vreg(n) + i, esz, true);
                if (vform == 0xa800) {
                    rv.shift(V, A, 63, 2); // CMLT #0: sign bit broadcast
                } else {
                    if (vform == 0x8800) {
                        if (!u) rv.alu(V, 0, A, 2);                        // A > 0
                        else { rv.alu(V, A, 0, 2); rv.i(0x13, V, 4, V, 1); } // A >= 0
                    } else {
                        if (!u) rv.i(0x13, V, 3, A, 1);                    // A == 0
                        else { rv.alu(V, 0, A, 2); rv.i(0x13, V, 4, V, 1); } // A <= 0
                    }
                    rv.alu(V, 0, V, 0, 0x20);
                }
                rv.store(V, esz, state, vreg(d) + i);
            }
            if (!q || vscalar) rv.store(0, 3, state, vreg(d) + 8);
            return true;
        }
        if (vlegal && !vscalar && esz != 3 &&
            (vint == 0x0e206400u || vint == 0x0e206c00u || vint == 0x0e209400u ||
             (vint == 0x0e209c00u && !u))) { // SMAX/UMAX/SMIN/UMIN/MLA/MLS/MUL
            bool is_minmax = vform == 0x6400 || vform == 0x6c00;
            for (unsigned i = 0; i < vlen; i += 1u << esz) {
                load(A, vreg(n) + i, esz, is_minmax && !u);
                load(B, vreg(m) + i, esz, is_minmax && !u);
                if (is_minmax) {
                    int fn = (vform == 0x6400 ? 6 : 4) + (u ? 1 : 0); // Zbb max/maxu/min/minu
                    rv.alu(V, A, B, fn, 5);
                } else {
                    rv.alu(V, A, B, 0, 1); // mul
                    if (vform == 0x9400) {
                        load(T, vreg(d) + i, esz);
                        rv.alu(V, T, V, 0, u ? 0x20 : 0);
                    }
                }
                rv.store(V, esz, state, vreg(d) + i);
            }
            if (!q) rv.store(0, 3, state, vreg(d) + 8);
            return true;
        }
    }
    bool scalar_shift = (w & 0xffe0fc00) == 0x7ee04400;
    if ((w & 0x9f20fc00) == 0x0e208400 || (w & 0x9f20fc00) == 0x0e204400 || scalar_shift) {
        bool shift = bits(w, 14, 1);
        if (esz == 3 && !q) return false;
        for (unsigned i = 0; i < (scalar_shift ? 8 : length); i += 1u << esz) {
            load(A, vreg(n) + i, esz, shift && !u);
            load(B, vreg(m) + i, esz);
            if (!shift) rv.alu(V, A, B, 0, u ? 0x20 : 0);
            else {
                int width = 8 << esz;
                rv.i(0x13, B, 1, B, 0x604); // signed low byte
                rv.li(T, width);
                auto negative = rv.branch(4, B, 0);
                rv.alu(V, A, B, 1);
                rv.alu(U, B, T, 3);
                rv.czero(V, V, U, false);
                auto end = rv.branch(0, 0, 0);
                rv.patch_branch(negative, rv.size);
                rv.alu(B, 0, B, 0, 0x20);
                rv.alu(V, A, B, 5, u ? 0 : 0x20);
                rv.alu(U, B, T, 3);
                if (u) rv.czero(V, V, U, false);
                else {
                    rv.shift(T, A, 63, 2);
                    rv.czero(T, T, U, true);
                    rv.czero(V, V, U, false);
                    rv.alu(V, V, T, 6);
                }
                rv.patch_branch(end, rv.size);
            }
            rv.store(V, esz, state, vreg(d) + i);
        }
        if (!q || scalar_shift) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0x9f80fc00) == 0x0f00a400 || (w & 0x9f80fc00) == 0x0f000400 ||
        (w & 0x9f80fc00) == 0x0f005400) {
        unsigned imm = bits(w, 16, 7);
        if (imm < 8) return false;
        unsigned size = 31 - __builtin_clz(imm) - 3, width = 8 << size;
        bool widen = bits(w, 15, 1), left = bits(w, 14, 1);
        if ((widen && size == 3) || (!widen && !q && size == 3) || (left && u)) return false;
        unsigned count = (widen ? 8 : length) >> size;
        const int out = output(d == n);
        for (unsigned i = 0; i < count; ++i) {
            load(A, vreg(n) + (i << size) + (widen && q ? 8 : 0), size, !u && !left);
            if (widen || left) rv.shift(V, A, imm - width, 0);
            else if (imm == width) {
                if (u) rv.li(V, 0);
                else rv.shift(V, A, 63, 2);
            } else rv.shift(V, A, 2 * width - imm, u ? 1 : 2);
            rv.store(V, size + widen, state, out + (i << (size + widen)));
        }
        finish(out, widen ? 16 : length);
        return true;
    }

    auto fp_three = w & 0xbfa0fc00;
    bool indexed = (w & 0xbf80f400) == 0x0f809000;
    const bool abd = fp_three == 0x2ea0d400;
    const bool minmax = fp_three == 0x0e20c400 || fp_three == 0x0ea0c400;
    const bool fmls = fp_three == 0x0ea0cc00;
    if (fp_three == 0x0e20d400 || fp_three == 0x0ea0d400 || fp_three == 0x2e20dc00 ||
        fp_three == 0x2e20d400 || fp_three == 0x2e20fc00 || abd || minmax || indexed || fmls) {
        if (fp64 && (!q || (indexed && bits(w, 21, 1)))) return false;
        unsigned size = fp64 ? 8 : 4, count = length / size;
        bool pair = fp_three == 0x2e20d400;
        int op = minmax ? 6 + bits(w, 23, 1) : fp_three == 0x2e20fc00 ? 3 :
                 indexed || fp_three == 0x2e20dc00 ? 2 : fp_three == 0x0ea0d400 || abd ? 1 : 0;
        unsigned lane = bits(w, 11, 1) * (fp64 ? 1 : 2) + (fp64 ? 0 : bits(w, 21, 1));
        if (fp_next) { // Cached runs admit only lanewise .2S operations.
            for (unsigned i = 0; i < 2; ++i) {
                int lhs = read_fp(0, n, false, i), rhs = read_fp(1, m, false, i);
                int dst = fp_destination(2);
                fp_op(op, false, dst, lhs, rhs);
                write_fp(d, dst, false, i);
            }
            return true;
        }
        const bool aliases = pair && (d == n || d == m);
        const int out = output(aliases);
        if (indexed) fp_load(1, m, fp64, lane);
        for (unsigned i = 0; i < count; ++i) {
            if (pair) {
                unsigned src = i < count / 2 ? n : m, first = (i % (count / 2)) * 2;
                fp_load(0, src, fp64, first);
                fp_load(1, src, fp64, first + 1);
            } else {
                fp_load(0, n, fp64, i);
                if (!indexed) fp_load(1, m, fp64, i);
            }
            if (fmls) fp_load(3, d, fp64, i);
            int dst = fp64 && aliases && i == 1 ? 4 : 2;
            fp_op(op, fp64, dst, 0, 1, fmls ? 3 : -1, fmls);
            if (abd) fp(4, fp64, dst, dst, dst, 2);
            if (!fp64) rv.store(dst, 2, state, out + i * size, 0x27);
            else if (!aliases) rv.store(dst, 3, state, vreg(d) + i * 8, 0x27);
        }
        if (fp64) {
            if (aliases) {
                // Both halves are ready before an overlapping destination is written.
                rv.store(2, 3, state, vreg(d), 0x27);
                rv.store(4, 3, state, vreg(d) + 8, 0x27);
            }
        } else finish(out, length);
        return true;
    }
    if ((w & 0xfffffc00) == 0x5ef1b800) { // scalar ADDP
        load(A, vreg(n), 3);
        load(B, vreg(n) + 8, 3);
        rv.alu(V, A, B);
        rv.store(V, 3, state, vreg(d));
        rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xbfbffc00) == 0x2ea1f800) { // vector FSQRT
        if (fp64 && !q) return false;
        unsigned size = fp64 ? 3 : 2;
        for (unsigned i = 0; i < length; i += 1u << size) {
            fp_load(0, n, fp64, i >> size);
            fp_sqrt(1, 0, fp64);
            rv.store(1, size, state, vreg(d) + i, 0x27);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xffbffc00) == 0x7e30d800) { // scalar faddp
        fp_load(0, n, fp64, 0);
        fp_load(1, n, fp64, 1);
        fp_op(0, fp64, 2, 0, 1);
        scalar_write(d, 2, fp64);
        return true;
    }
    if ((w & 0x9fbffc00) == 0x0ea0f800) { // FABS/FNEG
        if (fp64 && !q) return false;
        unsigned size = fp64 ? 3 : 2;
        for (unsigned i = 0; i < length; i += 1u << size) {
            fp_load(0, n, fp64, i >> size);
            fp(4, fp64, 1, 0, 0, u ? 1 : 2);
            rv.store(1, size, state, vreg(d) + i, 0x27);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    auto fp_cmp = w & 0xbfa0fc00;
    if (fp_cmp == 0x0e20e400 || fp_cmp == 0x2e20e400 || fp_cmp == 0x2ea0e400 ||
        fp_cmp == 0x2e20ec00 || fp_cmp == 0x2ea0ec00) {
        if (fp64 && !q) return false;
        unsigned size = fp64 ? 3 : 2;
        unsigned fn = !u ? 2 : bits(w, 23, 1);
        for (unsigned i = 0; i < length; i += 1u << size) {
            fp_load(0, n, fp64, i >> size);
            fp_load(1, m, fp64, i >> size);
            if (bits(w, 11, 1)) {
                fp(4, fp64, 0, 0, 0, 2);
                fp(4, fp64, 1, 1, 1, 2);
            }
            fp(20, fp64, V, 1, 0, fn);
            rv.alu(V, 0, V, 0, 0x20);
            rv.store(V, size, state, vreg(d) + i);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xbffffc00) == 0x0e617800) { // FCVTL / FCVTL2
        const int out = output(d == n);
        for (unsigned i = 0; i < 2; ++i) {
            fp_load(0, n, false, i + (q ? 2 : 0));
            fp_cast(1, 0, true);
            rv.store(1, 3, state, out + i * 8, 0x27);
        }
        finish(out, 16);
        return true;
    }
    auto fp_zero = w & 0xbfbffc00;
    if (fp_zero == 0x0ea0c800 || fp_zero == 0x2ea0c800 || fp_zero == 0x0ea0d800 ||
        fp_zero == 0x2ea0d800 || fp_zero == 0x0ea0e800) {
        if (fp64 && !q) return false;
        unsigned size = fp64 ? 3 : 2;
        unsigned test = fp_zero == 0x0ea0d800 ? 2 : (u ? 0 : 1);
        bool swap = bits(w, 12, 1) == 0 && fp_zero != 0x0ea0e800;
        fp(30, fp64, 1, 0, 0);
        for (unsigned i = 0; i < length; i += 1u << size) {
            fp_load(0, n, fp64, i >> size);
            fp(20, fp64, V, swap ? 1 : 0, swap ? 0 : 1, test);
            rv.alu(V, 0, V, 0, 0x20);
            rv.store(V, size, state, vreg(d) + i);
        }
        if (!q) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    if ((w & 0xbffffc00) == 0x0e616800 || (w & 0xbf3ffc00) == 0x0e212800) { // fcvtn / xtn
        bool fp_narrow = bits(w, 14, 1);
        if (!fp_narrow && esz == 3) return false;
        unsigned size = fp_narrow ? 2 : esz;
            const int out = output(d == n, q);
        for (unsigned i = 0; i < (8u >> size); ++i) {
            if (fp_narrow) {
                fp_load(0, n, true, i);
                fp_cast(1, 0, false);
                rv.store(1, 2, state, out + i * 4, 0x27);
            } else {
                load(V, vreg(n) + (i << (size + 1)), size + 1);
                rv.store(V, size, state, out + (i << size));
            }
        }
        finish(out, 8, q);
        return true;
    }
    bool scalar = (w & 0xd0000000) == 0x50000000;
    auto v = scalar ? w & ~0x10000000u : w;
    auto conv = v & 0x9fbffc00;
    bool fixed = (v & 0x9f80fc00) == 0x0f00e400 || (v & 0x9f80fc00) == 0x0f00fc00;
    if (conv == 0x0e21d800 || conv == 0x0ea1b800 || fixed) {
        unsigned frac = 0;
        bool to_fp = conv == 0x0e21d800 || (fixed && !bits(w, 12, 1));
        if (fixed) {
            unsigned imm = bits(w, 16, 7);
            if (imm < 32) return false;
            fp64 = imm >= 64;
            frac = (fp64 ? 128 : 64) - imm;
            fp_scale(fp64, frac, to_fp);
        }
        if (fp64 && !q) return false;
        unsigned size = fp64 ? 3 : 2;
        if (scalar) length = 1u << size;
        for (unsigned i = 0; i < length; i += 1u << size) {
            if (to_fp) {
                load(A, vreg(n) + i, size);
                fp(26, fp64, 0, A, (fp64 ? 2 : 0) + u);
                if (frac) fp(2, fp64, 0, 0, 2);
                if (scalar) scalar_write(d, 0, fp64);
                else rv.store(0, size, state, vreg(d) + i, 0x27);
            } else {
                fp_load(0, n, fp64, i >> size);
                if (frac) fp(2, fp64, 0, 0, 2);
                fp_to_int(V, 0, fp64, fp64, u);
                if (scalar && !fp64) rv.zextw(V, V);
                rv.store(V, scalar ? 3 : size, state, vreg(d) + i);
            }
        }
        if (!q || (scalar && !to_fp)) rv.store(0, 3, state, vreg(d) + 8);
        return true;
    }
    return false;
}
