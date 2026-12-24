#include "translate.hpp"

void Translator::fp_op(int op, bool d, int dest, int lhs, int rhs, int addend, bool negmul, bool negadd) {
    const bool numeric = op == 6 || op == 7;
    if (numeric) fp(5, d, dest, lhs, rhs, op == 6 ? 1 : 0); // fmax/fmin
    else if (addend < 0) fp(op, d, dest, lhs, rhs);
    else {
        if (negmul) fp(4, d, lhs, lhs, lhs, 1); // fsgnjn
        if (negadd) fp(4, d, addend, addend, addend, 1);
        rv.emit(addend << 27 | int(d) << 25 | rhs << 20 | lhs << 15 | dest << 7 | 0x43);
    }

    if (numeric) {
        restore_nan(d, dest, lhs, rhs, addend, true);
    } else {
        // Arithmetic produces a quiet canonical NaN. FEQ(result,result) cannot raise invalid.
        fp(20, d, A, dest, dest, 2);
        rv.branch(1, A, 0, 12);
        auto call = rv.jump(1);
        if (!rv.counting) nan_calls[{d, dest, lhs, rhs, addend}].push_back(call);
    }
}

void Translator::emit_nan_recovery() {
    for (const auto &[shape, calls] : nan_calls) {
        for (auto at : calls) rv.patch_pair(at, rv.size);
        const auto [d, dest, lhs, rhs, addend] = shape;
        restore_nan(d, dest, lhs, rhs, addend, false);
        rv.i(0x67, 0, 0, 1, 0);
    }
    for (const auto &[shape, calls] : numeric_nan_calls) {
        for (auto at : calls) rv.patch_pair(at, rv.size);
        const auto [d, dest, lhs, rhs, addend] = shape;
        restore_nan(d, dest, lhs, rhs, addend, true, true);
        rv.i(0x67, 0, 0, 1, 0);
    }
}

void Translator::restore_nan(bool d, int dest, int lhs, int rhs, int addend, bool numeric, bool slow_only) {
    uint64_t finite = 0;
    if (numeric && !slow_only) {
        // FEQ(x,x) is false exactly for NaNs. A quiet NaN compare is silent;
        // a signaling NaN has already raised NV in fmax/fmin, so the repeated
        // compare cannot add an architectural exception. The overwhelmingly
        // common no-NaN path therefore keeps fmax/fmin's exact result with
        // four instructions and no fclass. The cold ARM NaN priority rules
        // (first sNaN quieted, else first qNaN) live once per operand shape.
        fp(20, d, A, lhs, lhs, 2);
        fp(20, d, B, rhs, rhs, 2);
        rv.alu(T, A, B, 7);
        rv.branch(1, T, 0, 12); // both numbers: skip the two-instruction call
        auto call = rv.jump(1);
        if (!rv.counting) numeric_nan_calls[{d, dest, lhs, rhs, addend}].push_back(call);
        return;
    }
    const int sources[] = {addend, lhs, rhs};
    const int classes[] = {A, B, V};
    for (int i = 0; i < 3; ++i)
        if (sources[i] >= 0) fp(28, d, classes[i], sources[i], 0, 1);
    if (numeric) {
        // ARM's numeric forms propagate signaling NaNs even when only one
        // input is a NaN. A single quiet NaN leaves RV64's numeric result.
        rv.alu(T, B, V, 6);
        rv.i(0x13, T, 7, T, 256);
        auto signaling = rv.branch(1, T, 0);
        rv.alu(T, B, V, 7);
        rv.i(0x13, T, 7, T, 512);
        finite = rv.branch(0, T, 0);
        rv.patch_branch(signaling, rv.size);
    }
    uint64_t snan[3]{}, qnan[3]{};
    for (int i = 0; i < 3; ++i) {
        if (sources[i] < 0) continue;
        rv.i(0x13, T, 7, classes[i], 256);
        snan[i] = rv.branch(1, T, 0);
    }
    uint64_t invalid = 0;
    if (addend >= 0) { // Inf * 0 + quiet NaN retains the default NaN.
        rv.alu(U, B, V, 6);
        rv.i(0x13, T, 7, U, 0x81);
        rv.i(0x13, U, 7, U, 0x18);
        auto valid = rv.branch(0, T, 0);
        invalid = rv.branch(1, U, 0);
        rv.patch_branch(valid, rv.size);
    }
    for (int i = 0; i < 3; ++i) {
        if (sources[i] < 0) continue;
        rv.i(0x13, T, 7, classes[i], 512);
        qnan[i] = rv.branch(1, T, 0);
    }
    auto canonical = rv.branch(0, 0, 0);
    uint64_t done[3]{};
    for (int i = 0; i < 3; ++i) {
        if (sources[i] < 0) continue;
        rv.patch_branch(snan[i], rv.size);
        rv.patch_branch(qnan[i], rv.size);
        fp(28, d, T, sources[i], 0); // fmv.x.[wd]
        rv.i(0x13, T, 1, T, 0x280 + (d ? 51 : 22));
        fp(30, d, dest, T, 0); // fmv.[wd].x
        done[i] = rv.branch(0, 0, 0);
    }
    for (int i = 0; i < 3; ++i)
        if (sources[i] >= 0) rv.patch_branch(done[i], rv.size);
    rv.patch_branch(canonical, rv.size);
    if (addend >= 0) rv.patch_branch(invalid, rv.size);
    if (numeric) rv.patch_branch(finite, rv.size);
}

void Translator::fp_scale(bool d, unsigned frac, bool inverse) {
    // Exact power of two. If scaling up overflows, the integer conversion
    // saturates to the same bound as conversion of the unbounded result.
    int exp = (d ? 1023 : 127) + (inverse ? -int(frac) : int(frac));
    rv.li(T, uint64_t(exp) << (d ? 52 : 23));
    fp(30, d, 2, T, 0);
}

void Translator::fp_sqrt(int dest, int src, bool d) {
    fp(11, d, dest, src, 0);
    fp(28, d, A, src, 0, 1);
    rv.i(0x13, A, 7, A, 768);
    auto normal = rv.branch(0, A, 0);
    fp(28, d, T, src, 0);
    rv.i(0x13, T, 1, T, 0x280 + (d ? 51 : 22));
    fp(30, d, dest, T, 0);
    rv.patch_branch(normal, rv.size);
}

void Translator::fp_cast(int dest, int src, bool to_double) {
    fp(8, to_double, dest, src, !to_double);
    fp(28, !to_double, A, src, 0, 1);
    rv.i(0x13, A, 7, A, 768);
    auto normal = rv.branch(0, A, 0);
    fp(28, !to_double, T, src, 0);
    if (to_double) {
        rv.shift(U, T, 31, 1, true);
        rv.shift(U, U, 63, 0);
        rv.shift(T, T, 41, 0);
        rv.shift(T, T, 12, 1);
        rv.li(A, 0x7ff8000000000000ull);
    } else {
        rv.shift(U, T, 63, 1);
        rv.shift(U, U, 31, 0);
        rv.shift(T, T, 12, 0);
        rv.shift(T, T, 41, 1);
        rv.li(A, 0x7fc00000);
    }
    rv.alu(T, T, U, 6);
    rv.alu(T, T, A, 6);
    fp(30, to_double, dest, T, 0);
    rv.patch_branch(normal, rv.size);
}

void Translator::fp_to_int(int dest, int src, bool d, bool wide, bool unsign, unsigned rounding) {
    fp(24, d, dest, src, (wide ? 2 : 0) + unsign, rounding);
    fp(28, d, T, src, 0, 1);
    rv.i(0x13, T, 7, T, 768);
    rv.czero(dest, dest, T, true); // ARM returns zero on NaN.
}

void Translator::classify_zero_compare(bool d, bool signaling) {
    fp(28, d, A, 0, 0, 1); // fclass
    rv.i(0x13, T, 7, A, signaling ? 768 : 256);
    auto valid = rv.branch(0, T, 0);
    rv.i(0x73, 0, 6, 16, 1); // csrrsi zero,fflags,NV
    rv.patch_branch(valid, rv.size);
}

int Translator::scalar_fp_binary(uint32_t w) {
    const unsigned op = bits(w, 12, 4);
    if ((w & 0xff200c00) == 0x1e200800 && (op <= 3 || (op >= 6 && op <= 8))) return op;
    return -1;
}

int Translator::fp_destination(int scratch) {
    if (!fp_next) return scratch;
    require(fp_next < 32, "FP run exceeded its register budget");
    return fp_next++;
}

int Translator::read_fp(int scratch, unsigned reg, bool d, unsigned lane) {
    if (fp_next && fp_cached[reg][lane]) return fp_cached[reg][lane];
    int src = fp_destination(scratch);
    fp_load(src, reg, d, lane);
    if (fp_next) fp_cached[reg][lane] = src;
    return src;
}

void Translator::write_fp(unsigned reg, int src, bool d, unsigned lane) {
    if (fp_next) {
        fp_cached[reg][lane] = src;
        fp_dirty[reg] = true;
    } else scalar_write(reg, src, d);
}

bool Translator::floating(uint32_t w) {
    unsigned rd = bits(w, 0, 5), rn = bits(w, 5, 5), rm = bits(w, 16, 5);
    bool wide = w >> 31, d = bits(w, 22, 1);
    if ((w & 0xffa0fc00) == 0x7ea0d400) {
        fp_load(0, rn, d);
        fp_load(1, rm, d);
        fp_op(1, d, 2, 0, 1);
        fp(4, d, 2, 2, 2, 2); // fabs
        scalar_write(rd, 2, d);
        return true;
    }
    if ((w & 0xfffffc00) == 0x9eae0000) { // FMOV Xd, Vn.D[1]
        rv.i(0x03, V, 3, state, vreg(rn) + 8);
        write(rd, V);
        return true;
    }
    if ((w & 0xfffffc00) == 0x9eaf0000) { // FMOV Vd.D[1], Xn
        read(V, rn);
        rv.store(V, 3, state, vreg(rd) + 8);
        clobber_v(rd, false, false);
        return true;
    }
    if ((w & 0xff80f400) == 0x5f809000) { // Scalar FMUL by element
        if (d && bits(w, 21, 1)) return false;
        fp_load(0, rn, d);
        fp_load(1, rm, d, bits(w, 11, 1) * (d ? 1 : 2) + (!d && bits(w, 21, 1)));
        fp_op(2, d, 2, 0, 1);
        scalar_write(rd, 2, d);
        return true;
    }
    if ((w & 0x00800000) != 0) return false; // S/D only
    if ((w & 0xff000000) == 0x1f000000) {
        bool na = bits(w, 21, 1), nn = na ^ bits(w, 15, 1);
        if (fp_next) {
            // fp_op negates its multiplicand/addend in place, so cached
            // operands get their own copies; the originals stay valid for
            // later instructions in the run. The copies carry the same
            // negated values into NaN recovery as the scratch path below.
            int lhs = read_fp(0, rn, d), rhs = read_fp(1, rm, d), add = read_fp(2, bits(w, 10, 5), d);
            int dst = fp_destination(3);
            int mul = lhs, acc = add;
            if (nn) {
                mul = fp_destination(4);
                fp(4, d, mul, lhs, lhs, 1); // fsgnjn
            }
            if (na) {
                acc = fp_destination(4);
                fp(4, d, acc, add, add, 1); // fsgnjn
            }
            fp_op(0, d, dst, mul, rhs, acc);
            write_fp(rd, dst, d);
            return true;
        }
        fp_load(0, rn, d);
        fp_load(1, rm, d);
        fp_load(2, bits(w, 10, 5), d);
        fp_op(0, d, 3, 0, 1, 2, nn, na);
        scalar_write(rd, 3, d);
        return true;
    }
    if (const int binary = scalar_fp_binary(w); binary >= 0) {
        constexpr int op[] = {2, 3, 0, 1, 0, 0, 6, 7, 2};
        int lhs = read_fp(0, rn, d), rhs = read_fp(1, rm, d), dst = fp_destination(2);
        fp_op(op[binary], d, dst, lhs, rhs);
        if (binary == 8) fp(4, d, dst, dst, dst, 1); // FNMUL
        write_fp(rd, dst, d);
        return true;
    }
    if ((w & 0xff20fc07) == 0x1e202000) {
        bool zero = bits(w, 3, 1);
        if (zero && rm != 0) return false;
        fp_load(0, rn, d);
        if (zero) {
            classify_zero_compare(d, bits(w, 4, 1));
            rv.i(0x13, A, 1, A, 0x601); // ctz
            rv.shift(A, A, 2, 0);
            rv.li(B, 0x3322266888ull); // Four-bit NZCV values in FCLASS order.
            rv.alu(nzcv, B, A, 5);
            rv.i(0x13, nzcv, 7, nzcv, 15);
            if (!eager_flags) rv.li(mode, 0);
            return true;
        }
        fp_load(1, rm, d);
        if (!bits(w, 4, 1)) {
            // Quiet FCMP: check orderedness with FEQ first so qNaN does not raise NV
            // while sNaN still raises NV.
            fp(20, d, A, 0, 0, 2); // feq a, a
            fp(20, d, B, 1, 1, 2); // feq b, b
            rv.alu(A, A, B, 7);
            rv.li(nzcv, 3);
            auto unord = rv.branch(0, A, 0);
            fp(20, d, A, 0, 1, 1); // flt
            fp(20, d, B, 0, 1, 2); // feq
            rv.i(0x13, U, 4, A, 1);
            rv.shift(U, U, 1, 0);
            rv.shift(B, B, 2, 0);
            rv.shift(A, A, 3, 0);
            rv.alu(A, A, B, 6);
            rv.alu(nzcv, A, U, 6);
            rv.patch_branch(unord, rv.size);
            if (!eager_flags) rv.li(mode, 0);
            return true;
        }
        fp(20, d, A, 0, 1, 1); // flt
        fp(20, d, B, 0, 1, 2); // feq
        fp(20, d, V, 1, 0, 0); // fle, reversed
        rv.alu(V, V, A, 6);
        rv.i(0x13, V, 4, V, 1);
        rv.i(0x13, U, 4, A, 1);
        rv.shift(U, U, 1, 0);
        rv.shift(B, B, 2, 0);
        rv.shift(A, A, 3, 0);
        rv.alu(A, A, B, 6);
        rv.alu(V, V, U, 6);
        rv.alu(nzcv, A, V, 6);
        if (!eager_flags) rv.li(mode, 0);
        return true;
    }
    if ((w & 0xff200c00) == 0x1e200400) { // FCCMP/FCCMPE
        condition(bits(w, 12, 4));
        auto no = rv.branch(0, P, 0);
        floating(0x1e202000 | (w & 0x005f03f0));
        auto end = rv.branch(0, 0, 0);
        rv.patch_branch(no, rv.size);
        if (!eager_flags) rv.li(mode, 0);
        rv.li(nzcv, rd & 15);
        rv.patch_branch(end, rv.size);
        return true;
    }
    if ((w & 0xff200c00) == 0x1e200c00) {
        condition(bits(w, 12, 4));
        rv.i(0x03, A, d ? 3 : 6, state, vreg(rn));
        rv.i(0x03, B, d ? 3 : 6, state, vreg(rm));
        rv.czero(A, A, P, false);
        rv.czero(B, B, P, true);
        rv.alu(V, A, B, 6);
        rv.store(V, 3, state, vreg(rd));
        if (!track_v_zero || !(v_hi64_zero & (1u << rd))) rv.store(0, 3, state, vreg(rd) + 8);
        else v_zero_elided = true;
        clobber_v(rd, true, !d);
        return true;
    }
    if ((w & 0xff207c00) == 0x1e204000) {
        unsigned op = bits(w, 15, 6);
        if (op > 3 && !((d && op == 4) || (!d && op == 5))) return false;
        const int src = read_fp(0, rn, d), dst = op ? fp_destination(1) : src;
        if (op == 1) fp(4, d, dst, src, src, 2); // fabs
        else if (op == 2) fp(4, d, dst, src, src, 1); // fneg
        else if (op == 3) fp_sqrt(dst, src, d);
        else if (op >= 4) fp_cast(dst, src, !d);
        write_fp(rd, dst, op >= 4 ? !d : d);
        return true;
    }
    if ((w & 0xff201fe0) == 0x1e201000) {
        rv.li(V, fp_immediate(bits(w, 13, 8), d));
        if (fp_next) {
            int dst = fp_destination(0);
            fp(30, d, dst, V, 0); // fmv.[wd].x
            write_fp(rd, dst, d);
            return true;
        }
        rv.store(V, 3, state, vreg(rd));
        if (!track_v_zero || !(v_hi64_zero & (1u << rd))) rv.store(0, 3, state, vreg(rd) + 8);
        else v_zero_elided = true;
        clobber_v(rd, true, !d);
        return true;
    }
    if ((w & 0x7f200000) == 0x1e000000) {
        unsigned op = bits(w, 16, 5), encoded = bits(w, 10, 6);
        if ((!wide && encoded < 32) || (op != 2 && op != 3 && op != 24 && op != 25)) return false;
        bool to_fp = op < 4;
        fp_scale(d, 64 - encoded, to_fp);
        if (to_fp) {
            read(A, rn, wide);
            fp(26, d, 0, A, (wide ? 2 : 0) + (op & 1));
            fp(2, d, 0, 0, 2);
            scalar_write(rd, 0, d);
        } else {
            fp_load(0, rn, d);
            fp(2, d, 0, 0, 2);
            fp_to_int(V, 0, d, wide, op & 1);
            write(rd, V, wide);
        }
        return true;
    }
    if ((w & 0x7f20fc00) == 0x1e200000) {
        unsigned op = bits(w, 16, 6);
        if (op == 34 || op == 35) {
            read(A, rn, wide);
            int dst = fp_destination(0);
            fp(26, d, dst, A, (wide ? 2 : 0) + (op & 1));
            write_fp(rd, dst, d);
        } else if ((op & 62) == 32 || (op & 62) == 36 || (op & 62) == 40 ||
                   (op & 62) == 48 || (op & 62) == 56) {
            unsigned kind = op & 62;
            unsigned rounding = kind == 32 ? 0 : kind == 36 ? 4 : kind == 40 ? 3 : kind == 48 ? 2 : 1;
            int src = read_fp(0, rn, d);
            fp_to_int(V, src, d, wide, op & 1, rounding);
            write(rd, V, wide);
        } else if ((op == 38 || op == 39) && d == wide) {
            if (op == 38) {
                if (fp_next) {
                    int src = read_fp(0, rn, d);
                    fp(28, d, V, src, 0); // fmv.x.[wd]
                    write(rd, V, d);
                } else {
                    rv.i(0x03, V, d ? 3 : 6, state, vreg(rn));
                    write(rd, V);
                }
            } else {
                read(V, rn, wide);
                if (fp_next) {
                    int dst = fp_destination(0);
                    fp(30, d, dst, V, 0); // fmv.[wd].x
                    write_fp(rd, dst, d);
                } else {
                    rv.store(V, 3, state, vreg(rd));
                    if (!track_v_zero || !(v_hi64_zero & (1u << rd))) rv.store(0, 3, state, vreg(rd) + 8);
                    else v_zero_elided = true;
                    clobber_v(rd, true, !d);
                }
            }
        } else return false;
        return true;
    }
    return false;
}
