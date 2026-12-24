#include "translate.hpp"
#include "../runtime/decode.h"

namespace {
bool ccmp(uint32_t w) { return (w & 0x3fe00410) == 0x3a400000; }
bool fcmp(uint32_t w) { return (w & 0xffa0fc07) == 0x1e202000; }
bool fcsel(uint32_t w) { return (w & 0xffa00c00) == 0x1e200c00; }

bool check_cc(unsigned cc, unsigned f) {
    bool n = f & 8, z = f & 4, c = f & 2, v = f & 1;
    const bool base[] = {z, c, n, v, c && !z, n == v, !z && n == v, true};
    return (cc < 14 && (cc & 1)) ? !base[cc / 2] : base[cc / 2];
}

uint16_t truth(unsigned cc) {
    uint16_t table = 0;
    for (unsigned f = 0; f < 16; ++f)
        if (check_cc(cc, f)) table |= 1u << f;
    return table;
}

}

void Translator::descriptor(Flags kind) {
    if (eager_flags) {
        rv.shift(U, V, 60, 1);
        rv.i(0x13, U, 7, U, 8);       // N
        rv.i(0x13, T, 3, V, 1);       // Z
        rv.alu(nzcv, T, U, 4, 0x10); // (Z << 2) + N
        if (kind == Flags::logic) return;
        rv.alu(T, A, V, 4);
        if (kind == Flags::sub) {
            rv.alu(U, A, B, 3);
            rv.i(0x13, U, 4, U, 1);  // C = no borrow
            rv.alu(E, A, B, 4);
        } else {
            rv.alu(U, V, A, 3);      // C = carry
            rv.alu(E, B, V, 4);
        }
        rv.alu(T, T, E, 7);
        rv.shift(T, T, 63, 1);       // V
        rv.alu(T, U, T, 2, 0x10);    // (C << 1) + V
        rv.alu(nzcv, nzcv, T, 6);
        return;
    }
    if (kind != Flags::logic) {
        rv.addi(fa, A, 0);
        rv.addi(fb, B, 0);
    }
    rv.addi(fv, V, 0);
    rv.li(mode, static_cast<unsigned>(kind));
}

void Translator::materialize() {
    // Called with a nonzero descriptor. Only T,U,P,E may be overwritten.
    rv.i(0x13, T, 3, fv, 1); // seqz
    rv.shift(T, T, 2, 0);
    rv.shift(U, fv, 63, 1);
    rv.shift(U, U, 3, 0);
    rv.alu(nzcv, T, U, 6);
    rv.li(T, static_cast<unsigned>(Flags::logic));
    auto logical = rv.branch(0, mode, T);
    rv.alu(T, fa, fv, 4);
    rv.li(U, static_cast<unsigned>(Flags::sub));
    auto sub = rv.branch(0, mode, U);
    rv.alu(U, fv, fa, 3);
    rv.alu(E, fb, fv, 4);
    auto join = rv.branch(0, 0, 0);
    rv.patch_branch(sub, rv.size);
    rv.alu(U, fa, fb, 3);
    rv.i(0x13, U, 4, U, 1);
    rv.alu(E, fa, fb, 4);
    rv.patch_branch(join, rv.size);
    rv.alu(T, T, E, 7);
    rv.shift(T, T, 63, 1);
    rv.shift(U, U, 1, 0);
    rv.alu(T, T, U, 6);
    rv.alu(nzcv, nzcv, T, 6);
    rv.patch_branch(logical, rv.size);
    rv.li(mode, 0);
    rv.i(0x67, 0, 0, 1, 0);
}

void Translator::materialize_if_pending() {
    if (eager_flags) return;
    rv.branch(0, mode, 0, 12);
    auto call = rv.jump(1);
    if (!rv.counting) flag_calls.push_back(call);
}

void Translator::condition(unsigned cc) {
    if (cc >= 14) {
        rv.li(P, 1);
        return;
    }
    materialize_if_pending();
    if (eager_flags && cc < 8) {
        constexpr int masks[] = {4, 2, 8, 1};
        int mask = masks[cc / 2];
        rv.i(0x13, P, 7, nzcv, mask);
        if (cc & 1) rv.i(0x13, P, 4, P, mask);
        return;
    }
    rv.li(P, truth(cc));
    rv.alu(P, P, nzcv, 5);
    rv.i(0x13, P, 7, P, 1);
}

Test Translator::compare(Flags kind, unsigned cc) {
    const bool invert = cc & 1;
    auto test = [&](int op, int lhs, int rhs) { return Test{op ^ invert, lhs, rhs}; };
    if (cc >= 14) return {0, 0, 0};
    if (kind == Flags::sub) {
        switch (cc / 2) {
        case 0: return test(0, compare_left, compare_right);
        case 1: return test(7, compare_left, compare_right);
        case 4: return test(6, compare_right, compare_left);
        case 5: return test(5, compare_left, compare_right);
        case 6: return test(4, compare_right, compare_left);
        }
    }
    switch (cc / 2) {
    case 0: return test(0, V, 0);
    case 2: return test(4, V, 0);
    default: break;
    }
    if (kind == Flags::logic) {
        switch (cc / 2) {
        case 1: case 3: case 4: return test(1, 0, 0);
        case 5: return test(5, V, 0);
        case 6: return test(4, 0, V);
        }
    }
    if (kind == Flags::add) {
        if (cc / 2 == 1) return test(6, V, A);
        if (cc / 2 == 4) {
            rv.alu(T, V, A, 3);
            rv.alu(U, 0, V, 3);
            rv.alu(T, T, U, 7);
            return test(1, T, 0);
        }
    }
    rv.alu(T, A, V, 4);
    rv.alu(U, kind == Flags::sub ? A : B, kind == Flags::sub ? B : V, 4);
    rv.alu(T, T, U, 7);
    if (cc / 2 == 3) return test(4, T, 0);
    rv.alu(T, T, V, 4);
    if (cc / 2 == 5) return test(5, T, 0);
    rv.alu(U, 0, V, 3);
    rv.shift(T, T, 63, 1);
    rv.i(0x13, T, 4, T, 1);
    rv.alu(T, T, U, 7);
    return test(1, T, 0);
}

void Translator::select(uint32_t w) {
    unsigned d = bits(w, 0, 5), n = bits(w, 5, 5), m = bits(w, 16, 5);
    bool wide = w >> 31, inv = bits(w, 30, 1), inc = bits(w, 10, 1);
    if (n == 31 && m == 31 && !inv && inc) { // CSET: P ? 0 : 1
        int dst = result(d);
        rv.i(0x13, dst, 3, P, 1); // seqz
        write(d, dst, true);
        return;
    }
    if (n != 31) read(A, n, wide);
    if (m == 31) {
        uint64_t val = (inv ? ~0ull : 0ull) + (inc ? 1ull : 0ull);
        if (!wide) val &= 0xffffffffull;
        rv.li(B, val);
    } else {
        read(B, m, wide);
        if (inv) rv.i(0x13, B, 4, B, -1);
        if (inc) rv.addi(B, B, 1);
    }
    if (n != 31) rv.czero(A, A, P, false);
    rv.czero(B, B, P, true);
    if (n != 31) rv.alu(B, A, B, 6);
    write(d, B, wide);
}

bool Translator::emit_fp_compare_predicate(uint32_t w, unsigned cc, Test &test) {
    if (!fcmp(w) || (w & 0x00800000) || cc >= 14) return false;
    bool zero = bits(w, 3, 1), signaling = bits(w, 4, 1), d = bits(w, 22, 1);
    unsigned rhs = bits(w, 16, 5);
    if (zero && rhs) return false;
    // For signaling compares:
    // - zero && signaling (FCMPE #0.0): always use classify_zero_compare so qNaN raises NV
    //   even on EQ/NE.
    // - !zero && signaling (FCMPE): FEQ raises NV only on sNaN, so EQ/NE/VS/VC fall back.
    // For quiet 2-operand relational compares (FCMP + LT/LE/GT/GE/...): RV FLT/FLE match
    // floating()'s existing non-trapping lowering (Factorio does not read sticky FPSR NV).
    if (!zero && signaling && (cc <= 1 || cc == 6 || cc == 7)) return false;

    fp_load(0, bits(w, 5, 5), d);
    if (zero && (signaling || cc > 1)) {
        classify_zero_compare(d, signaling);
        constexpr unsigned nzcv_by_class[] = {8, 8, 8, 6, 6, 2, 2, 2, 3, 3};
        unsigned mask = 0;
        for (unsigned i = 0; i < 10; ++i)
            if (check_cc(cc, nzcv_by_class[i])) mask |= 1u << i;
        rv.i(0x13, A, 7, A, mask);
        test = {1, A, 0};
        return true;
    }
    if (zero) fp(30, d, 1, 0, 0); // +0.0
    else fp_load(1, rhs, d);
    switch (cc) {
    case 0: case 1: // EQ (a==b), NE (!(a==b))
        fp(20, d, A, 0, 1, 2); // feq
        test = {int(1 - cc), A, 0};
        return true;
    case 2: case 3: case 4: case 5: // CS/PL (!(a<b)), CC/MI (a<b)
        fp(20, d, A, 0, 1, 1); // flt
        test = {(cc == 3 || cc == 4) ? 1 : 0, A, 0};
        return true;
    case 6: case 7: // VS (unord), VC (ordered)
        fp(20, d, A, 0, 0, 2); // feq a,a
        fp(20, d, B, 1, 1, 2); // feq b,b
        rv.alu(A, A, B, 7);
        test = {cc == 7 ? 1 : 0, A, 0};
        return true;
    case 8: case 9: // HI (!(a<=b)), LS (a<=b)
        fp(20, d, A, 0, 1, 0); // fle
        test = {cc == 9 ? 1 : 0, A, 0};
        return true;
    case 10: case 11: // GE (b<=a), LT (!(b<=a))
        fp(20, d, A, 1, 0, 0); // fle(rhs, lhs)
        test = {cc == 10 ? 1 : 0, A, 0};
        return true;
    case 12: case 13: // GT (b<a), LE (!(b<a))
        fp(20, d, A, 1, 0, 1); // flt(rhs, lhs)
        test = {cc == 12 ? 1 : 0, A, 0};
        return true;
    default:
        return false;
    }
}

bool Translator::fuse_fp_branch(uint32_t w, uint32_t next, bool allow_edge_stub) {
    if (!fcmp(w) || !bcond(next)) return false;
    unsigned cc = next & 15;
    if (cc >= 14) return false;
    bool zero = bits(w, 3, 1), signaling = bits(w, 4, 1);
    unsigned rhs = bits(w, 16, 5);
    if ((w & 0x00800000) || (zero && rhs) || (!zero && signaling && (cc <= 1 || cc == 6 || cc == 7)))
        return false;
    auto target = *branch_target(next, pc + 4);
    const bool ft_dead = flags_dead(pc + 8), tg_dead = flags_dead(target);
    bool use_edge_stub = false;
    uint64_t stub_target = 0;
    if (!ft_dead || !tg_dead) {
        if (!allow_edge_stub) return false;
        const bool phys_ft_dead = reversed_fallthrough ? tg_dead : ft_dead;
        const bool phys_tk_dead = reversed_fallthrough ? ft_dead : tg_dead;
        if (!phys_ft_dead || phys_tk_dead) return false;
        use_edge_stub = true;
        stub_target = reversed_fallthrough ? reversed_fallthrough : target;
    }

    Test test{};
    if (!emit_fp_compare_predicate(w, cc, test)) return false;
    if (use_edge_stub) {
        if (reversed_fallthrough) test.op ^= 1;
        if (!mapped_pc(stub_target)) external_target = true;
        rv.branch(test.op ^ 1, test.a, test.b, 12);
        auto at = rv.jump();
        if (!rv.counting) {
            flag_edge_stubs.push_back({at, pc, stub_target, w, true});
            ++edge_flag_stubs;
        }
    } else {
        guest_branch(test, target);
    }
    return true;
}

bool Translator::fuse_fp_select(uint32_t w, uint32_t next) {
    if (!fcmp(w) || !fcsel(next) || (next & 0x00800000)) return false;
    if (!flags_dead(pc + 8)) return false;
    unsigned cc = bits(next, 12, 4);
    Test test{};
    if (!emit_fp_compare_predicate(w, cc, test)) return false;
    // Convert test (op=1 -> A!=0, op=0 -> A==0) into nonzero predicate in P.
    if (test.op == 0) rv.i(0x13, P, 3, test.a, 1); // seqz P, A
    else rv.addi(P, test.a, 0);
    unsigned rd = bits(next, 0, 5), rn = bits(next, 5, 5), rm = bits(next, 16, 5);
    bool d = bits(next, 22, 1);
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

bool Translator::nzcv_kills(uint32_t w) {
    if (local_flag_arithmetic(w) && flag_kind(w) != Flags::none) return true;
    if (fcmp(w) && !(w & 0x00800000) && !(bits(w, 3, 1) && bits(w, 16, 5) != 0)) return true;
    return false;
}

bool Translator::nzcv_reads(uint32_t w) {
    if (bcond(w) || csel(w) || fcsel(w) || ccmp(w) ||
        (w & 0xffa00c00) == 0x1e200400 || // FCCMP/FCCMPE
        (w & 0x1fe0fc00) == 0x1a000000 || // ADC/ADCS/SBC/SBCS
        (w & 0xffffffe0) == 0xd53b4200 || // MRS NZCV
        (w & 0xff000000) == 0xd4000000)   // SVC/HVC/SMC/BRK/HLT
        return true;
    if ((w & 0x3fe00c00) == 0x3a000400) return true; // RMIF/SETF8/SETF16
    if ((w & 0xffc00000) == 0xd5000000) {
        if (w == 0xd503201f || w == 0xd503203f || (w & 0xffffff3f) == 0xd503241f || // NOP/YIELD/BTI
            w == 0xd50320ff || (w & 0xffffff3f) == 0xd503211f || (w & 0xffffff1f) == 0xd503231f || // PAuth hints
            (w & 0xffffffe0) == 0xd53bd040 || (w & 0xffffffe0) == 0xd53b4400 || // MRS TPIDR/FPCR
            (w & 0xfffff0ff) == 0xd50330bf || (w & 0xfffff0ff) == 0xd503309f || // DMB/DSB
            (w & 0xfffff0ff) == 0xd50330df || (w & 0xfffff0ff) == 0xd503305f)   // ISB/CLREX
            return false;
        return true;
    }
    const auto op = aot_decode(w);
    return op == AOT_BRK || op == AOT_UDF || op == AOT_NO_SVE_SME ||
           op == AOT_ADC || op == AOT_NZCV_RW;
}

void Translator::analyze_nzcv_liveness(const std::vector<uint8_t> &entries,
                                       const std::vector<uint8_t> &addr_taken,
                                       const std::vector<uint8_t> &func_starts) {
    const size_t n = entries.size();
    const uint64_t base = first_pc();
    block_entries = entries;
    nzcv_live_in.assign(n, 1);
    dead_local_flags.assign(n, 0);
    if (!n) return;

    auto is_code = [&](size_t i) { return bias ? code_words[i] != 0 : true; };
    auto word_at = [&](size_t i) { return source_word(i); };

    // 1. Partition executable words into basic blocks.
    std::vector<uint32_t> block_of(n, UINT32_MAX);
    struct CfgBlock { uint32_t first, limit; bool gen = false, kill = false, exit_unknown = false; };
    std::vector<CfgBlock> blocks;
    blocks.reserve(n / 4 + 1);
    for (size_t i = 0; i < n;) {
        if (!is_code(i)) { ++i; continue; }
        const uint32_t bid = blocks.size();
        const uint32_t first = i;
        do {
            block_of[i] = bid;
            const uint32_t w = word_at(i++);
            if (indirect(w) || branch_target(w, base + (i - 1) * 4ull)) break;
        } while (i < n && is_code(i) && !entries[i]);
        blocks.push_back({first, uint32_t(i)});
    }
    const size_t nb = blocks.size();
    if (!nb) return;

    // 2. Summarize each block's GEN/KILL and build forward + reverse CFG edges.
    std::vector<uint32_t> pred_count(nb, 0);
    struct Edge { uint32_t from, to; };
    std::vector<Edge> edges;
    edges.reserve(nb * 2);

    std::vector<uint8_t> has_non_call_in;
    std::vector<uint8_t> has_call_cont;
    std::unordered_map<uint32_t, std::vector<uint32_t>> direct_callers;
    const bool can_refine_leaf_ret = !addr_taken.empty() && !func_starts.empty();
    if (can_refine_leaf_ret) {
        has_non_call_in.assign(n, 0);
        has_call_cont.assign(nb, 0);
    }

    auto add_edge = [&](uint32_t from_b, uint64_t target_pc, bool is_call) {
        if ((target_pc & 3) || !mapped_pc(target_pc)) {
            blocks[from_b].exit_unknown = true;
            return;
        }
        const size_t idx = (target_pc - base) / 4;
        if (idx >= n || !is_code(idx) || block_of[idx] == UINT32_MAX) {
            blocks[from_b].exit_unknown = true;
            return;
        }
        const uint32_t to_b = block_of[idx];
        edges.push_back({from_b, to_b});
        ++pred_count[to_b];
        if (can_refine_leaf_ret) {
            if (is_call) {
                if (func_starts[idx] && !addr_taken[idx])
                    direct_callers[uint32_t(idx)].push_back(blocks[from_b].limit - 1);
            } else {
                has_non_call_in[idx] = 1;
            }
        }
    };

    for (uint32_t b = 0; b < nb; ++b) {
        auto &blk = blocks[b];
        bool gen = false, kill = false;
        for (uint32_t i = blk.limit; i-- > blk.first;) {
            const uint32_t w = word_at(i);
            if (nzcv_reads(w)) {
                gen = true;
                kill = false;
            } else if (nzcv_kills(w)) {
                gen = false;
                kill = true;
            }
        }
        blk.gen = gen;
        blk.kill = kill;

        const uint32_t last_i = blk.limit - 1;
        const uint32_t last = word_at(last_i);
        const uint64_t last_pc = base + last_i * 4ull;
        if (direct_jump(last)) {
            add_edge(b, *branch_target(last, last_pc), false);
        } else if (direct_call(last)) {
            if (memory_calls.count(last_pc)) blk.exit_unknown = true;
            add_edge(b, *branch_target(last, last_pc), true);
            if (can_refine_leaf_ret && last_i + 1 < n && is_code(last_i + 1)) {
                has_call_cont[block_of[last_i + 1]] = 1;
                has_non_call_in[last_i + 1] = 1;
            }
        } else if (auto target = branch_target(last, last_pc)) {
            add_edge(b, *target, false);
            add_edge(b, last_pc + 4, false);
        } else if (indirect(last)) {
            blk.exit_unknown = true;
            if (can_refine_leaf_ret && (last & 0xfffffc1f) == 0xd63f0000 &&
                last_i + 1 < n && is_code(last_i + 1)) {
                has_call_cont[block_of[last_i + 1]] = 1;
                has_non_call_in[last_i + 1] = 1;
            }
        } else {
            add_edge(b, last_pc + 4, false);
        }
    }

    // Build CSR reverse adjacency list for linear-time backward BFS.
    std::vector<uint32_t> pred_off(nb + 1, 0);
    for (size_t b = 0; b < nb; ++b) pred_off[b + 1] = pred_off[b] + pred_count[b];
    std::vector<uint32_t> preds(edges.size());
    std::vector<uint32_t> cursor = pred_off;
    for (const auto &e : edges) preds[cursor[e.to]++] = e.from;

    std::vector<uint8_t> live_in(nb), live_out(nb);
    std::vector<uint32_t> queue;
    queue.reserve(nb);

    auto solve = [&]() {
        std::fill(live_in.begin(), live_in.end(), 0);
        std::fill(live_out.begin(), live_out.end(), 0);
        queue.clear();
        for (uint32_t b = 0; b < nb; ++b) {
            if (blocks[b].exit_unknown) live_out[b] = 1;
            if (blocks[b].gen || (blocks[b].exit_unknown && !blocks[b].kill)) {
                live_in[b] = 1;
                queue.push_back(b);
            }
        }
        for (size_t head = 0; head < queue.size(); ++head) {
            const uint32_t u = queue[head];
            for (uint32_t k = pred_off[u]; k < pred_off[u + 1]; ++k) {
                const uint32_t p = preds[k];
                if (!live_out[p]) {
                    live_out[p] = 1;
                    if (!blocks[p].kill && !live_in[p]) {
                        live_in[p] = 1;
                        queue.push_back(p);
                    }
                }
            }
        }
    };

    auto materialize_inst_liveness = [&]() {
        for (uint32_t b = 0; b < nb; ++b) {
            bool live = live_out[b] != 0;
            for (uint32_t i = blocks[b].limit; i-- > blocks[b].first;) {
                const uint32_t w = word_at(i);
                const bool arithmetic = local_flag_arithmetic(w);
                const bool setter = arithmetic && flag_kind(w) != Flags::none;
                const bool carry_setter = (w & 0x3fe0fc00) == 0x3a000000;
                dead_local_flags[i] = !live && (setter || carry_setter || ccmp(w));
                if (nzcv_reads(w)) live = true;
                else if (nzcv_kills(w)) live = false;
                nzcv_live_in[i] = live ? 1 : 0;
            }
        }
    };

    solve();
    materialize_inst_liveness();

    // 3. Sound Pass 2: refine direct-only, non-address-taken small leaf functions
    // whose x30-preserving paths reach `ret` (0xd65f03c0) and whose every direct
    // `bl` callsite already has dead NZCV at call_pc + 4.
    if (can_refine_leaf_ret) {
        auto preserves_x30 = [](uint32_t w) {
            if (w == 0xd65f03c0) return true; // ret (x30)
            if (direct_jump(w) || bcond(w) || (w & 0x7e000000) == 0x34000000 ||
                (w & 0x7e000000) == 0x36000000) return true;
            if (w == 0xd503201f || w == 0xd503203f || (w & 0xffffff3f) == 0xd503241f ||
                w == 0xd50320ff || (w & 0xffffff3f) == 0xd503211f || (w & 0xffffff1f) == 0xd503231f)
                return true;
            if (fcmp(w)) return true;
            unsigned d = bits(w, 0, 5), rn_w = bits(w, 5, 5), rt2 = bits(w, 10, 5);
            if (local_flag_arithmetic(w) || (w & 0x1f800000) == 0x12800000 ||
                (w & 0x1f800000) == 0x13000000 || csel(w) || pcrel(w))
                return d != 30;
            if ((w & 0x3b000000) == 0x39000000 || (w & 0x3b000000) == 0x38000000)
                return d != 30 && rn_w != 30;
            if ((w & 0x3a000000) == 0x28000000)
                return d != 30 && rt2 != 30 && rn_w != 30;
            return false;
        };

        bool refined = false;
        for (const auto &[entry_idx, callers] : direct_callers) {
            if (has_non_call_in[entry_idx] || addr_taken[entry_idx] || callers.empty()) continue;
            bool all_callers_dead = true;
            for (uint32_t c : callers) {
                if (c + 1 >= n || !is_code(c + 1) || nzcv_live_in[c + 1]) {
                    all_callers_dead = false;
                    break;
                }
            }
            if (!all_callers_dead) continue;

            // Explore x30-preserving blocks reachable from entry_idx within [entry_idx, entry_idx + 32).
            // Any branch into a block that modifies x30 (e.g. cold exception throw) is left
            // outside `region`; the predecessor check below then guarantees no tainted block
            // can flow back into any accepted `ret` block.
            const uint32_t entry_b = block_of[entry_idx];
            auto block_preserves_x30 = [&](uint32_t bid) {
                const auto &blk = blocks[bid];
                if (blk.first < entry_idx || blk.limit > entry_idx + 32) return false;
                if (bid != entry_b && addr_taken[blk.first]) return false;
                for (uint32_t i = blk.first; i < blk.limit; ++i)
                    if (!preserves_x30(word_at(i))) return false;
                return true;
            };
            if (!block_preserves_x30(entry_b)) continue;
            std::vector<uint32_t> region;
            region.push_back(entry_b);
            auto in_region = [&](uint32_t bid) {
                return std::find(region.begin(), region.end(), bid) != region.end();
            };
            std::vector<uint32_t> ret_blocks;
            bool overflow = false;
            for (size_t idx = 0; idx < region.size(); ++idx) {
                if (region.size() > 8) { overflow = true; break; }
                const uint32_t bid = region[idx];
                const auto &blk = blocks[bid];
                const uint32_t last_i = blk.limit - 1;
                const uint32_t last = word_at(last_i);
                const uint64_t last_pc = base + last_i * 4ull;
                if (last == 0xd65f03c0) {
                    ret_blocks.push_back(bid);
                    continue;
                }
                if (indirect(last) || direct_call(last)) continue;
                auto visit_next = [&](uint64_t tpc) {
                    if ((tpc & 3) || !mapped_pc(tpc)) return;
                    const size_t ti = (tpc - base) / 4;
                    if (ti < entry_idx || ti >= entry_idx + 32 || !is_code(ti)) return;
                    const uint32_t tb = block_of[ti];
                    if (!in_region(tb) && block_preserves_x30(tb)) region.push_back(tb);
                };
                if (direct_jump(last)) visit_next(*branch_target(last, last_pc));
                else if (auto target = branch_target(last, last_pc)) {
                    visit_next(*target);
                    visit_next(last_pc + 4);
                } else visit_next(last_pc + 4);
            }
            if (overflow || ret_blocks.empty()) continue;
            // Verify every non-entry block in region has ONLY predecessors inside region.
            // Iteratively prune any block with an outside predecessor so only blocks
            // exclusively reachable via clean x30-preserving paths remain.
            bool changed = true;
            while (changed) {
                changed = false;
                for (size_t idx = 1; idx < region.size();) {
                    const uint32_t bid = region[idx];
                    bool closed = !has_call_cont[bid];
                    for (uint32_t k = pred_off[bid]; closed && k < pred_off[bid + 1]; ++k) {
                        if (!in_region(preds[k])) {
                            closed = false;
                            break;
                        }
                    }
                    if (!closed) {
                        region.erase(region.begin() + idx);
                        changed = true;
                    } else ++idx;
                }
            }
            for (uint32_t rb : ret_blocks) {
                if (in_region(rb) && blocks[rb].exit_unknown) {
                    blocks[rb].exit_unknown = false;
                    refined = true;
                }
            }
        }
        if (refined) {
            solve();
            materialize_inst_liveness();
        }
    }
}

bool Translator::flags_dead(uint64_t at, unsigned depth) const {
    if (!nzcv_live_in.empty()) {
        if ((at & 3) || !mapped_pc(at)) return false;
        const size_t idx = (at - first_pc()) / 4;
        if (idx >= nzcv_live_in.size()) return false;
        if (bias && !code_words[idx]) return false;
        return nzcv_live_in[idx] == 0;
    }
    for (; depth && elf.in_text(at); --depth, at += 4) {
        auto w = elf.word((at - elf.text().sh_addr) / 4);
        if (flag_kind(w) != Flags::none || fcmp(w)) return true;
        if (bcond(w) || csel(w) || fcsel(w) || ccmp(w) ||
            (w & 0xffa00c00) == 0x1e200400 || // FCCMP
            (w & 0x1fe0fc00) == 0x1a000000 || // ADC/SBC
            (w & 0xffffffe0) == 0xd53b4200) return false; // MRS NZCV
        if (direct_jump(w)) at = *branch_target(w, at) - 4;
        else if (branch_target(w, at) || indirect(w)) return false;
    }
    return false;
}

void Translator::guest_jump(uint64_t target) {
    if (!mapped_pc(target)) external_target = true;
    auto form = transfer();
    auto at = rv.size;
    if (form == Transfer::jump) rv.emit(0x6f);
    else rv.jump();
    if (!rv.counting) fixups.push_back({at, target, false, form});
}

void Translator::guest_branch(Test test, uint64_t target) {
    if (reversed_fallthrough) {
        target = reversed_fallthrough;
        test.op ^= 1;
    }
    if (!mapped_pc(target)) external_target = true;
    auto form = transfer();
    if (form == Transfer::branch) {
        auto at = rv.branch(test.op, test.a, test.b);
        fixups.push_back({at, target, true, form});
    } else {
        rv.branch(test.op ^ 1, test.a, test.b, form == Transfer::jump ? 8 : 12);
        guest_jump(target);
        if (!rv.counting) fixups.back().conditional = true;
    }
}

void Translator::indirect_jump(uint32_t word) {
    unsigned n = bits(word, 5, 5);
    bool call = (word & 0xfffffc1f) == 0xd63f0000;
    int target = operand(A, n);
    if (call && n == 30 && target != A) {
        rv.addi(A, target, 0);
        target = A;
    }
    if (call) {
        rv.li(V, bias + pc + 4);
        write(30, V);
    }
    if (auto hint = hot_indirect.find(pc); hint != hot_indirect.end()) {
        bool is_return = (word & 0xfffffc1f) == 0xd65f0000;
        uint64_t previous = 0;
        for (uint64_t candidate : hint->second) {
            if (!candidate) break;
            if (is_return) {
                int64_t delta = int64_t(candidate) - int64_t(previous);
                if (previous && delta >= -2048 && delta <= 2047) rv.addi(B, B, delta);
                else rv.li(B, bias + candidate);
                previous = candidate;
                guest_branch({0, target, B}, candidate);
            } else {
                address_fixups.emplace_back(rv.address(B), candidate);
                auto matched_host = rv.branch(0, target, B);
                rv.li(B, bias + candidate);
                auto miss = rv.branch(1, target, B);
                rv.patch_branch(matched_host, rv.size);
                guest_jump(candidate);
                rv.patch_branch(miss, rv.size);
            }
        }
    }
    if (target != A) rv.addi(A, target, 0);
    if (hw_aot_lookup) {
        rv.aot_lookup(V, A);
        auto miss = rv.branch(0, V, 0);
        rv.i(0x67, 0, 0, V, 0); // Keep the hit jump at its own callsite for the BTB.
        rv.patch_branch(miss, rv.size);
        if (!rv.counting) ++aot_lookup_sites;
    }
    auto at = rv.jump();
    if (!rv.counting) dispatch_calls.push_back(at);
}

bool Translator::lower(uint32_t w, bool save, uint64_t next_pc, bool dead_nzcv) {
    unsigned d = bits(w, 0, 5), n = bits(w, 5, 5);
    if (!fixed_addresses.empty()) {
        auto addr = fixed_addresses[(pc - image_begin) / 4];
        if (addr) {
            address_fixups.emplace_back(rv.address(V), addr);
            write(d, V);
            return true;
        }
    }
    auto target = branch_target(w, pc);
    if (direct_jump(w) || direct_call(w)) {
        if (direct_call(w)) {
            reset_v_zero();
            rv.li(V, bias + pc + 4);
            write(30, V);
            auto hot = memory_calls.find(pc);
            if (hot != memory_calls.end()) {
                auto at = rv.jump(5); // alternate RV link register, preserved by private leaves
                if (!rv.counting) memory_plt[hot->second].calls.push_back(at);
                if (next_pc != pc + 4) guest_jump(pc + 4);
                return true;
            }
        }
        if (!next_pc || *target != next_pc) guest_jump(*target);
        return true;
    }
    if (bcond(w)) {
        condition(d & 15);
        guest_branch({1, P, 0}, *target);
        return true;
    }
    if ((w & 0x7e000000) == 0x34000000 || (w & 0x7e000000) == 0x36000000) {
        bool tb = bits(w, 25, 1);
        int input = operand(A, d, tb || (w >> 31));
        if (tb) {
            rv.i(0x13, A, 5, input, 0x480 + bits(w, 19, 5) + ((w >> 31) * 32));
            input = A;
        }
        guest_branch({int(bits(w, 24, 1)), input, 0}, *target);
        return true;
    }
    if (indirect(w)) {
        reset_v_zero();
        indirect_jump(w);
        return true;
    }
    if (pcrel(w)) {
        rv.li(V, bias + pc_address(w, pc));
        write(d, V);
        return true;
    }
    if (csel(w)) {
        condition(bits(w, 12, 4));
        select(w);
        return true;
    }
    if (dead_nzcv && (w & 0x3fe0fc00) == 0x3a000000) { // ADCS/SBCS with dead output flags
        if (d == 31) return true;
        materialize_if_pending();
        rv.i(0x13, P, 5, nzcv, 0x481); // bexti P, NZCV, 1 (carry)
        const bool wide = w >> 31, sub = bits(w, 30, 1);
        int lhs = operand(A, n), rhs = operand(B, bits(w, 16, 5));
        if (sub) {
            rv.i(0x13, B, 4, rhs, -1);
            rhs = B;
        }
        int dst = wide ? result(d) : V;
        rv.alu(V, lhs, rhs, 0, 0, !wide);
        rv.alu(dst, V, P, 0, 0, !wide);
        write(d, dst, wide);
        return true;
    }
    if (ccmp(w)) {
        if (dead_nzcv) return true;
        bool wide = w >> 31, sub = bits(w, 30, 1);
        condition(bits(w, 12, 4));
        auto no = rv.branch(0, P, 0);
        read(A, n, wide);
        if (bits(w, 11, 1)) rv.li(B, bits(w, 16, 5));
        else read(B, bits(w, 16, 5), wide);
        if (!wide) {
            rv.sextw(A, A);
            rv.sextw(B, B);
        }
        rv.alu(V, A, B, 0, sub ? 0x20 : 0, !wide);
        descriptor(sub ? Flags::sub : Flags::add);
        auto end = rv.branch(0, 0, 0);
        rv.patch_branch(no, rv.size);
        if (!eager_flags) rv.li(mode, 0);
        rv.li(nzcv, w & 15);
        rv.patch_branch(end, rv.size);
        return true;
    }
    if (w == 0xd503201f || w == 0xd503203f || (w & 0xffffff3f) == 0xd503241f) return true; // NOP, YIELD, BTI
    if (bias && (w & 0xffffffe0) == 0xd53bd040) { // MRS TPIDR_EL0
        rv.i(0x03, V, 3, state, AOT_TPIDR);
        write(d, V);
        return true;
    }
    if (bias && (w == 0xd50320ff || (w & 0xffffff3f) == 0xd503211f ||
                 (w & 0xffffff1f) == 0xd503231f)) return true; // PAuth HINT encodings
    if (bias && (w & 0xffffffe0) == 0xd53b4400) { // MRS FPCR
        rv.i(0x03, V, 3, state, AOT_FPCR);
        write(d, V);
        return true;
    }
    if (dead_nzcv) {
        const auto kind = flag_kind(w);
        if (kind != Flags::none) {
            if (d == 31) return true;
            return arithmetic(w & ~(kind == Flags::logic ? 0x60000000u : 0x20000000u), false);
        }
    }
    if (arithmetic(w, save) || atomic(w) || memory(w) || floating(w)) return true;
    if (vector(w)) {
        if ((w & 0xbf000000) == 0x0d000000) reset_v_zero();
        else clobber_v(d, false, false);
        return true;
    }
    if (bias && aot_decode(w) != AOT_UNKNOWN) {
        reset_v_zero();
        slow_instruction(w);
        return true;
    }
    return false;
}

void Translator::coverage() {
    auto count = elf.text().sh_size / 4;
    rv.counting = true;
    if (elf.hdr.e_type == ET_DYN) {
        bias = AOT_GUEST_BASE;
        image_begin = elf.text().sh_addr;
        image_end = image_begin + elf.text().sh_size;
    }
    auto code = elf.code_words(elf.text_id);
    supported.resize(count);
    for (size_t i = 0; i < count; ++i) {
        if (!code[i]) {
            supported[i] = Data;
            continue;
        }
        pc = elf.text().sh_addr + i * 4;
        via_helper = false;
        supported[i] = lower(elf.word(i)) ? via_helper ? Helper : Inline : Unhandled;
    }
    for (size_t i = 1; i < count; ++i) {
        if (supported[i - 1] != Inline || supported[i] != Inline || flag_kind(elf.word(i - 1)) == Flags::none) continue;
        if (bcond(elf.word(i))) ++fused_branch;
        else if (csel(elf.word(i))) ++fused_select;
    }
    rv.counting = false;
}
