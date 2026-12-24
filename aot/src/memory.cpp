#include "translate.hpp"

bool Translator::memory(uint32_t w) {
    unsigned d = bits(w, 0, 5), n = bits(w, 5, 5), size = bits(w, 30, 2);
    unsigned opc = bits(w, 22, 2);
    bool simd = bits(w, 26, 1), load = opc != 0, sign = opc >= 2 && !simd;
    bool pair = (w & 0x3a000000) == 0x28000000;
    bool literal = (w & 0x3b000000) == 0x18000000;
    int off = 0, update = 0, base = A;
    bool writeback = false;
    if (pair) {
        unsigned form = bits(w, 23, 2);
        load = bits(w, 22, 1);
        sign = !simd && size == 1;
        if (size == 3 || (sign && (!load || form == 0))) return false;
        size = simd ? size + 2 : size == 2 ? 3 : 2;
        int imm = sx(bits(w, 15, 7), 7) * (1 << size);
        off = form == 1 ? 0 : imm;
        writeback = form & 1;
        update = imm;
        if (!simd && writeback && n != 31 && (n == d || n == bits(w, 10, 5))) return false;
        if (load && d == bits(w, 10, 5)) return false;
        base = operand(A, n, true, true);
        if (!simd && load && d == n && n != 31 && base != A) {
            rv.addi(A, base, 0);
            base = A;
        }
    } else if (literal) {
        if (!simd && size == 3) return true; // PRFM literal
        if (simd && size == 3) return false;
        load = true;
        sign = !simd && size == 2;
        size = simd ? size + 2 : size == 1 ? 3 : 2;
        rv.li(A, bias + pc + sx(bits(w, 5, 19), 19) * 4);
    } else if ((w & 0x3b000000) == 0x39000000 || (w & 0x3b000000) == 0x38000000) {
        bool scaled = bits(w, 24, 1), index = !scaled && bits(w, 21, 1);
        unsigned form = bits(w, 10, 2), option = bits(w, 13, 3);
        if (index && (form != 2 || !(option & 2))) return false;
        if (simd && !scaled && !index && form == 2) return false;
        bool prefetch = !simd && size == 3 && opc == 2;
        if (prefetch) return scaled || index || form == 0; // PRFM/PRFUM
        if (simd) {
            if (opc >= 2) {
                if (size) return false;
                size = 4;
            }
            load = opc & 1;
        } else if (opc == 3 && size >= 2) return false;
        if (scaled) off = bits(w, 10, 12) << size;
        else if (!index) {
            int imm = sx(bits(w, 12, 9), 9);
            off = form == 1 ? 0 : imm;
            update = imm;
            writeback = form & 1;
            if (!simd && writeback && n != 31 && d == n) return false;
        }
        base = operand(A, n, true, true);
        if (index) {
            unsigned sh = bits(w, 12, 1) ? size : 0;
            read(B, bits(w, 16, 5));
            if (option == 2 && !sh) rv.alu(A, B, base, 0, 4, true);
            else if (sh > 0 && sh <= 3 && (option == 2 || option == 3 || option == 7))
                rv.alu(A, B, base, sh * 2, 0x10, option == 2);
            else {
                extend(B, B, option, sh);
                rv.alu(A, base, B);
            }
            base = A;
        }
    } else return false;

    // Profile-driven sites cover hot dynamic unaligned accesses.  In addition, statically
    // suspicious SIMD/FP displacements (e.g. `stur q31, [x19, #0x39]`) always get the
    // alignment-checked byte fallback even without a profile entry.
    int static_align = (simd && size >= 2) ? (size == 4 ? 3 : int(size)) : int(size);
    bool static_unaligned = simd && size >= 2 && (off & ((1 << static_align) - 1)) != 0;
    bool unaligned = size > 0 && (unaligned_pcs.count(pc) != 0 || static_unaligned);
    int max_span = unaligned ? (((pair ? 2 : 1) << size) - 1) : (size == 4 ? 8 : 0);
    if (off > 2047 - max_span) {
        rv.li(B, off);
        rv.alu(A, base, B);
        base = A;
        off = 0;
    }
    auto emit_unaligned_load = [&](int dst, int disp, int bytes, bool sign_ext) {
        if (bytes == 2) {
            rv.i(0x03, dst, 4, base, disp);
            rv.i(0x03, T, sign_ext ? 0 : 4, base, disp + 1);
            rv.shift(T, T, 8, 0);
            rv.alu(dst, dst, T, 6);
            return;
        }
        auto load4 = [&](int out, int d0, bool sgn) {
            rv.i(0x03, out, 4, base, d0);
            rv.i(0x03, T, 4, base, d0 + 1);
            rv.i(0x03, U, 4, base, d0 + 2);
            rv.i(0x03, P, sgn ? 0 : 4, base, d0 + 3);
            rv.shift(T, T, 8, 0);
            rv.shift(U, U, 16, 0);
            rv.shift(P, P, 24, 0);
            rv.alu(out, out, T, 6);
            rv.alu(U, U, P, 6);
            rv.alu(out, out, U, 6);
        };
        if (bytes == 4) {
            load4(dst, disp, sign_ext);
            return;
        }
        load4(dst, disp, false);
        load4(B, disp + 4, false);
        rv.shift(B, B, 32, 0);
        rv.alu(dst, dst, B, 6);
    };
    auto emit_unaligned_store = [&](int src, int disp, int bytes) {
        if (src == 0) {
            for (int k = 0; k < bytes; ++k) rv.store(0, 0, base, disp + k);
            return;
        }
        rv.store(src, 0, base, disp);
        rv.shift(T, src, 8, 1);
        rv.store(T, 0, base, disp + 1);
        for (int k = 2; k < bytes; ++k) {
            rv.shift(T, T, 8, 1);
            rv.store(T, 0, base, disp + k);
        }
    };
    auto emit_align_check = [&](int disp, int align) {
        if (disp & (align - 1)) {
            rv.addi(T, base, disp);
            rv.i(0x13, T, 7, T, align - 1);
        } else {
            rv.i(0x13, T, 7, base, align - 1);
        }
        return rv.branch(1, T, 0);
    };
    auto access = [&](unsigned reg, int disp) {
        if (unaligned) {
            if (simd) {
                // Scalar S/D FP accesses may target a register cached in a native FP
                // register for the current FP run. Do not touch the vector-state
                // backing store directly; move bits through an integer scratch and
                // go through the same read_fp/write_fp cache paths as aligned accesses.
                if (size == 2 || size == 3) {
                    const bool d = size == 3;
                    const int bytes = d ? 8 : 4;
                    if (load) {
                        auto slow = emit_align_check(disp, bytes);
                        rv.i(0x03, V, d ? 3 : 6, base, disp);
                        auto done = rv.size;
                        rv.emit(0x6f);
                        rv.patch_branch(slow, rv.size);
                        emit_unaligned_load(V, disp, bytes, false);
                        rv.patch_jal(done, rv.size);
                        int dst = fp_next ? fp_destination(0) : 0;
                        fp(30, d, dst, V, 0); // fmv.[wd].x
                        write_fp(reg, dst, d);
                    } else {
                        int src = read_fp(0, reg, d);
                        fp(28, d, V, src, 0); // fmv.x.[wd]
                        auto slow = emit_align_check(disp, bytes);
                        rv.store(V, d ? 3 : 2, base, disp);
                        auto done = rv.size;
                        rv.emit(0x6f);
                        rv.patch_branch(slow, rv.size);
                        emit_unaligned_store(V, disp, bytes);
                        rv.patch_jal(done, rv.size);
                    }
                    return;
                }
                int halves = size == 4 ? 2 : 1;
                int bytes = size == 4 ? 8 : (1 << size);
                if (bytes == 2) {
                    if (load) {
                        emit_unaligned_load(V, disp, 2, false);
                        rv.store(V, 3, state, vreg(reg));
                        rv.store(0, 3, state, vreg(reg) + 8);
                        clobber_v(reg, true, true);
                    } else {
                        rv.i(0x03, V, 5, state, vreg(reg));
                        emit_unaligned_store(V, disp, 2);
                    }
                    return;
                }
                unsigned load_fn = bytes == 8 ? 3 : 6;
                unsigned store_fn = bytes == 8 ? 3 : 2;
                auto slow = emit_align_check(disp, bytes);
                for (int i = 0; i < halves; ++i) {
                    int offset = vreg(reg) + i * 8;
                    if (load) {
                        rv.i(0x03, V, load_fn, base, disp + i * 8);
                        rv.store(V, 3, state, offset);
                    } else {
                        rv.i(0x03, V, load_fn, state, offset);
                        rv.store(V, store_fn, base, disp + i * 8);
                    }
                }
                auto done = rv.size;
                rv.emit(0x6f);
                rv.patch_branch(slow, rv.size);
                for (int i = 0; i < halves; ++i) {
                    int offset = vreg(reg) + i * 8;
                    if (load) {
                        emit_unaligned_load(V, disp + i * 8, bytes, false);
                        rv.store(V, 3, state, offset);
                    } else {
                        rv.i(0x03, V, load_fn, state, offset);
                        emit_unaligned_store(V, disp + i * 8, bytes);
                    }
                }
                rv.patch_jal(done, rv.size);
                if (load && halves == 1) rv.store(0, 3, state, vreg(reg) + 8);
                if (load) clobber_v(reg, halves == 1, halves == 1 && bytes <= 4);
            } else if (load) {
                bool wide_result = !(sign && !pair && !literal && opc == 3);
                int bytes = 1 << size;
                if (bytes == 2) {
                    emit_unaligned_load(V, disp, 2, sign);
                } else {
                    auto slow = emit_align_check(disp, bytes);
                    rv.i(0x03, V, sign || size == 3 ? size : size + 4, base, disp);
                    auto done = rv.size;
                    rv.emit(0x6f);
                    rv.patch_branch(slow, rv.size);
                    emit_unaligned_load(V, disp, bytes, sign);
                    rv.patch_jal(done, rv.size);
                }
                write(reg, V, wide_result);
            } else {
                int src = operand(V, reg);
                int bytes = 1 << size;
                if (bytes == 2) {
                    emit_unaligned_store(src, disp, 2);
                } else {
                    auto slow = emit_align_check(disp, bytes);
                    rv.store(src, size, base, disp);
                    auto done = rv.size;
                    rv.emit(0x6f);
                    rv.patch_branch(slow, rv.size);
                    emit_unaligned_store(src, disp, bytes);
                    rv.patch_jal(done, rv.size);
                }
            }
            return;
        }
        if (simd && (size == 2 || size == 3)) {
            if (load) {
                int dst = fp_destination(0);
                rv.i(0x07, dst, size, base, disp);
                write_fp(reg, dst, size == 3);
            } else {
                int src = read_fp(0, reg, size == 3);
                rv.store(src, size, base, disp, 0x27);
            }
        } else if (simd) {
            unsigned fn = size == 4 ? 3 : size;
            int halves = size == 4 ? 2 : 1;
            for (int i = 0; i < halves; ++i) {
                int offset = vreg(reg) + i * 8;
                if (load) {
                    rv.i(0x03, V, size == 4 ? 3 : size + 4, base, disp + i * 8);
                    rv.store(V, 3, state, offset);
                } else {
                    rv.i(0x03, V, fn == 3 ? 3 : fn + 4, state, offset);
                    rv.store(V, fn, base, disp + i * 8);
                }
            }
            if (load && halves == 1) rv.store(0, 3, state, vreg(reg) + 8);
            if (load) clobber_v(reg, halves == 1, halves == 1 && size <= 1);
        } else if (load) {
            bool wide_result = !(sign && !pair && !literal && opc == 3);
            int dest = wide_result ? result(reg) : V;
            rv.i(0x03, dest, sign || size == 3 ? size : size + 4, base, disp);
            write(reg, dest, wide_result);
        } else {
            rv.store(operand(V, reg), size, base, disp);
        }
    };
    access(d, off);
    if (pair) access(bits(w, 10, 5), off + (1 << size));
    if (writeback) {
        int dest = host_register[n] ? host_register[n] : A;
        rv.addi(dest, base, update);
        write(n, dest, true, true);
    }
    return true;
}

bool Translator::atomic(uint32_t w) {
    unsigned size = w >> 30, d = bits(w, 0, 5), n = bits(w, 5, 5), s = bits(w, 16, 5);
    auto fence = [&](int pred, int succ) { rv.i(0x0f, 0, 0, 0, pred * 16 + succ); };
    uint32_t ordered = w & 0x3fff7c00;
    if (ordered == 0x08df7c00 || ordered == 0x089f7c00) {
        read(A, n, true, true);
        if (ordered == 0x08df7c00) {
            rv.i(0x03, V, size == 3 ? 3 : size + 4, A, 0);
            fence(2, 3);
            write(d, V);
        } else {
            read(V, d);
            fence(3, 1);
            rv.store(V, size, A, 0);
        }
        return true;
    }
    if ((w & 0xfffff0ff) == 0xd50330bf || (w & 0xfffff0ff) == 0xd503309f) {
        fence(3, 3);
        return true;
    }
    if ((w & 0xfffff0ff) == 0xd50330df) {
        rv.emit(0x0000100f); // fence.i
        return true;
    }
    if ((w & 0xfffff0ff) == 0xd503305f) {
        rv.store(0, 3, state, AOT_EXCL);
        return true;
    }
    if (size == 0 && (w & 0x3fff7c00) == 0x085f7c00) { // LDXRB / LDAXRB
        read(A, n, true, true);
        rv.i(0x13, B, 7, A, -4);
        rv.r(0x2f, V, 2, B, 0, (2 << 2) | (bits(w, 15, 1) << 1));
        rv.store(A, 3, state, AOT_EXCL);
        rv.store(V, 3, state, AOT_EXCL_WORD);
        rv.i(0x13, T, 7, A, 3);
        rv.shift(T, T, 3, 0);
        rv.alu(V, V, T, 5);
        rv.i(0x13, V, 7, V, 255);
        write(d, V);
        return true;
    }
    if (size == 0 && (w & 0x3fe07c00) == 0x08007c00) { // STXRB / STLXRB
        read(A, n, true, true);
        rv.i(0x03, T, 3, state, AOT_EXCL);
        rv.li(V, 1);
        auto mismatch = rv.branch(1, A, T);
        rv.i(0x13, B, 7, A, -4);
        rv.i(0x13, T, 7, A, 3);
        rv.shift(T, T, 3, 0);
        rv.li(U, 255);
        rv.alu(U, U, T, 1);
        read(V, d);
        rv.i(0x13, V, 7, V, 255);
        rv.alu(V, V, T, 1);
        rv.i(0x03, T, 3, state, AOT_EXCL_WORD);
        rv.alu(T, T, U, 7, 0x20);
        rv.alu(V, V, T, 6);
        rv.r(0x2f, V, 2, B, V, (3 << 2) | bits(w, 15, 1));
        rv.alu(V, 0, V, 3);
        rv.patch_branch(mismatch, rv.size);
        rv.store(0, 3, state, AOT_EXCL);
        write(s, V);
        return true;
    }
    if (size < 2) return false;
    if ((w & 0x3f200c00) == 0x38200000 && bits(w, 12, 4) <= 8) {
        constexpr unsigned amo[] = {0, 12, 4, 8, 20, 16, 28, 24, 1};
        unsigned op = bits(w, 12, 4), aqrl = bits(w, 22, 2);
        read(A, n, true, true);
        read(B, s);
        if (op == 1) rv.i(0x13, B, 4, B, -1); // LDCLR uses AMOAND with the inverted operand.
        rv.r(0x2f, V, size, A, B, (amo[op] << 2) | aqrl);
        write(d, V, size == 3);
        return true;
    }
    if ((w & 0x3fa07c00) == 0x08a07c00) { // CAS
        unsigned order = bits(w, 22, 1) * 2 + bits(w, 15, 1);
        read(A, n, true, true);
        read(B, s, size == 3);
        if (size == 2) rv.sextw(B, B);
        read(T, d);
        auto retry = rv.size;
        rv.r(0x2f, V, size, A, 0, (2 << 2) | (order & 2));
        auto mismatch = rv.branch(1, V, B);
        rv.r(0x2f, U, size, A, T, (3 << 2) | (order & 1));
        rv.branch(1, U, 0, retry - rv.size);
        rv.patch_branch(mismatch, rv.size);
        write(s, V, size == 3);
        return true;
    }
    if ((w & 0x3fff7c00) == 0x085f7c00) { // LDXR / LDAXR
        read(A, n, true, true);
        rv.r(0x2f, V, size, A, 0, (2 << 2) | (bits(w, 15, 1) << 1));
        rv.store(A, 3, state, AOT_EXCL);
        write(d, V, size == 3);
        return true;
    }
    if ((w & 0x3fe07c00) == 0x08007c00) { // STXR / STLXR
        read(A, n, true, true);
        read(B, d);
        rv.i(0x03, T, 3, state, AOT_EXCL);
        rv.li(V, 1);
        auto mismatch = rv.branch(1, A, T);
        rv.r(0x2f, V, size, A, B, (3 << 2) | bits(w, 15, 1));
        rv.alu(V, 0, V, 3);
        rv.patch_branch(mismatch, rv.size);
        rv.store(0, 3, state, AOT_EXCL);
        write(s, V, false);
        return true;
    }
    return false;
}
