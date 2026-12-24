#include "translate.hpp"
#include "capstone.hpp"

#include <bitset>

void Translator::select_fp_leaves() {
    // The branch profile nominates indirect call destinations. Decode the
    // complete leaf before accepting it, including its one terminal store.
    for (const auto &[from, targets] : hot_indirect) {
        if ((image_words[(from - image_begin) / 4] & 0xfffffc1f) != 0xd63f0000) continue;
        for (uint64_t entry : targets) {
            if (!entry || fp_leaves.count(entry)) continue;
            FpLeaf leaf;
            std::array<unsigned, 32> used{};
            std::array<bool, 32> bases{};
            unsigned arithmetic = 0;
            bool has_store = false;
            for (uint64_t addr = entry; addr - entry < 128 * 4 && mapped_pc(addr); addr += 4) {
                auto index = (addr - image_begin) / 4;
                if (!code_words[index]) break;
                uint32_t w = image_words[index];
                if (w == 0xd65f03c0) {
                    unsigned slots = 0;
                    for (auto lanes : used) slots += __builtin_popcount(lanes);
                    if (arithmetic >= 8 && has_store && slots <= 31 &&
                        std::count(bases.begin(), bases.end(), true) <= 3) {
                        leaf.ret = addr;
                        fp_leaves.emplace(entry, std::move(leaf));
                    }
                    break;
                }
                if (has_store) break;
                unsigned d = bits(w, 0, 5), n = bits(w, 5, 5), m = bits(w, 16, 5);
                auto binary = [&](FpLeafKind kind, unsigned lanes, int broadcast = -1) {
                    leaf.ops.push_back({kind, d, n, m, lanes, 0, broadcast});
                    used[d] |= (1u << lanes) - 1;
                    used[n] |= (1u << lanes) - 1;
                    used[m] |= broadcast < 0 ? (1u << lanes) - 1 : 1u << broadcast;
                    ++arithmetic;
                };
                auto load = [&](unsigned dst, unsigned lanes, int offset) {
                    leaf.ops.push_back({FpLeafKind::load, dst, n, 0, lanes, offset});
                    bases[n] = true;
                    used[dst] |= (1u << lanes) - 1;
                };
                auto three = w & 0xffe0fc00;
                if (three == 0x1e202800) binary(FpLeafKind::add, 1);
                else if (three == 0x1e200800) binary(FpLeafKind::mul, 1);
                else if (three == 0x0e20d400) binary(FpLeafKind::add, 2);
                else if ((w & 0xffc0fc00) == 0x0f809000) binary(FpLeafKind::mul, 2, bits(w, 21, 1));
                else if ((w & 0xffc00000) == 0x2d400000 || (w & 0xffc00000) == 0x6d400000) {
                    unsigned lanes = (w >> 30) & 1 ? 2 : 1;
                    int offset = sx(bits(w, 15, 7), 7) * int(4 * lanes);
                    unsigned d2 = bits(w, 10, 5);
                    if (d == d2) break;
                    load(d, lanes, offset);
                    load(d2, lanes, offset + 4 * int(lanes));
                } else if ((w & 0xffc00000) == 0xbd400000) {
                    unsigned offset = bits(w, 10, 12) * 4;
                    if (offset > 2047) break;
                    load(d, 1, offset);
                } else if ((w & 0xffffffe0) == 0x2f00e400) {
                    leaf.ops.push_back({FpLeafKind::zero, d, 0, 0, 2});
                } else if ((w & 0xffc00000) == 0xfd000000) {
                    unsigned offset = bits(w, 10, 12) * 8;
                    if (offset > 2047) break;
                    leaf.ops.push_back({FpLeafKind::store, d, n, 0, 2, int(offset)});
                    used[d] |= 3;
                    bases[n] = has_store = true;
                } else break;
            }
        }
    }
    if (!fp_leaves.empty()) {
        select_fp_loops();
        for (auto &[_, leaf] : fp_leaves)
            leaf.rolling_fir = is_rolling_fir(leaf);
    }
}

void Translator::select_fp_loops() {
    Disassembler cs;
    auto word = [&](uint64_t addr) {
        if (!mapped_pc(addr)) return uint32_t{0};
        const auto i = (addr - image_begin) / 4;
        return code_words[i] ? image_words[i] : uint32_t{0};
    };
    for (const auto &[call, targets] : hot_indirect) {
        const auto leaf = fp_leaves.find(targets[0]);
        const auto call_word = word(call);
        if (leaf == fp_leaves.end() || (call_word & 0xfffffc1f) != 0xd63f0000) continue;
        unsigned target_reg = bits(call_word, 5, 5);
        if (target_reg >= 30) continue;
        auto decrement = word(call + 4);
        unsigned counter = bits(decrement, 0, 5);
        if ((decrement & 0xfffffc00) != 0x71000400 || bits(decrement, 5, 5) != counter ||
            counter >= 30 || counter == target_reg)
            continue;

        // The loop may update its integer arguments and write scalar FP
        // arguments. It must keep the call target, link and loop test intact.
        auto straight = [&](uint64_t addr, bool before_call) {
            auto w = word(addr);
            if (before_call && (w & 0xffff0000) == 0x1e030000 && bits(w, 10, 6) >= 32)
                return true; // UCVTF Sd,Wn,#frac clears the upper lanes.
            if (!w || !cs.decode(w, addr) || cs.insn->detail->arm64.update_flags) return false;
            switch (cs.insn->id) {
            case ARM64_INS_ADD: case ARM64_INS_AND: case ARM64_INS_LSR: case ARM64_INS_MOV:
            case ARM64_INS_MUL: case ARM64_INS_SUB: case ARM64_INS_UMADDL: {
                const auto &dst = cs.insn->detail->arm64.operands[0];
                if (dst.type != ARM64_OP_REG ||
                    !((dst.reg >= ARM64_REG_X0 && dst.reg <= ARM64_REG_X28) ||
                      (dst.reg >= ARM64_REG_W0 && dst.reg <= ARM64_REG_W29) ||
                      dst.reg == ARM64_REG_FP))
                    return false;
                return bits(w, 0, 5) < 30 && bits(w, 0, 5) != target_reg &&
                       (before_call || bits(w, 0, 5) != counter);
            }
            default: return false;
            }
        };
        for (uint64_t backedge = call + 8; backedge <= call + 24; backedge += 4) {
            auto branch = word(backedge);
            if ((branch & 0xff00001f) == 0x54000001) {
                auto first = *branch_target(branch, backedge);
                if (first > call || call - first > 64 || !word(backedge + 4)) break;
                uint64_t at = first;
                while (at < call && straight(at, true)) at += 4;
                auto &loop = leaf->second.loop;
                if (at == call && (!loop || call < loop->call))
                    loop = FpLeafLoop{first, call, backedge, counter};
                break;
            }
            if (!straight(backedge, false)) break;
        }
    }
}

Translator::FpLeafGuards Translator::emit_fp_leaf_body(const FpLeaf &leaf, bool upper_lanes_zero) {
    struct Lane {
        int fp = -1;
        bool loaded = false, zero = false;
        unsigned definition = 0;
    };
    std::array<std::array<Lane, 2>, 32> regs{};
    std::array<bool, 32> dirty{};
    std::vector<std::array<unsigned, 2>> dependencies(1);
    int next_fp = 0;
    bool have_zero = false;
    auto allocate = [&](Lane &lane) {
        if (lane.fp == -1) lane.fp = next_fp++;
        return lane.fp;
    };
    auto input = [&](unsigned reg, unsigned lane) {
        auto &v = regs[reg][lane];
        if (v.zero) {
            if (!have_zero) fp(30, false, 31, 0, 0); // FMV.W.X
            have_zero = true;
            return 31;
        }
        int number = allocate(v);
        if (!v.loaded) fp_load(number, reg, false, lane);
        v.loaded = true;
        return number;
    };
    auto output = [&](unsigned reg, unsigned lane, unsigned definition) {
        auto &v = regs[reg][lane];
        v.loaded = true;
        v.zero = false;
        v.definition = definition;
        return allocate(v);
    };
    auto clear = [&](unsigned reg, unsigned lane) {
        auto &v = regs[reg][lane];
        v.zero = true;
        v.definition = 0;
    };

    std::array<int, 32> bases{}, alignment{};
    for (const auto &op : leaf.ops) {
        if (op.kind == FpLeafKind::load || op.kind == FpLeafKind::store)
            alignment[op.lhs] = std::max(alignment[op.lhs], int(op.lanes) * 4);
    }
    const int base_scratch[] = {T, U, P};
    unsigned base_count = 0;
    FpLeafGuards guards;
    for (unsigned reg = 0; reg < bases.size(); ++reg) {
        if (!alignment[reg]) continue;
        bases[reg] = operand(base_scratch[base_count++], reg, true, true);
        rv.i(0x13, A, 7, bases[reg], alignment[reg] - 1);
        guards.unaligned.push_back(rv.branch(1, A, 0));
    }
    // The optimized leaf commits state only after all observable results
    // are known. A NaN takes the regular lowering for exact payload rules.
    rv.i(0x73, E, 2, 0, 1); // FRFLAGS
    for (const auto &op : leaf.ops) {
        if (op.kind == FpLeafKind::store) break;
        dirty[op.dst] = true;
        if (op.kind == FpLeafKind::zero) {
            clear(op.dst, 0);
            clear(op.dst, 1);
            continue;
        }
        if (op.kind == FpLeafKind::load) {
            int low = output(op.dst, 0, 0);
            int base = bases[op.lhs];
            if (op.lanes == 1) rv.i(0x07, low, 2, base, op.offset);
            else {
                int high = output(op.dst, 1, 0);
                rv.i(0x03, A, 3, base, op.offset);
                fp(30, false, low, A, 0);
                rv.shift(A, A, 32, 1);
                fp(30, false, high, A, 0);
            }
        } else {
            // Keep the indexed operand intact until both lanes have used it.
            bool reverse = op.lanes == 2 && op.dst == op.rhs && op.broadcast == 0;
            for (unsigned i = 0; i < op.lanes; ++i) {
                unsigned lane = reverse ? 1 - i : i;
                unsigned rhs_lane = op.broadcast < 0 ? lane : unsigned(op.broadcast);
                int lhs = input(op.lhs, lane);
                int rhs = input(op.rhs, rhs_lane);
                unsigned definition = dependencies.size();
                dependencies.push_back({regs[op.lhs][lane].definition,
                                        regs[op.rhs][rhs_lane].definition});
                int dst = output(op.dst, lane, definition);
                fp(op.kind == FpLeafKind::mul ? 2 : 0, false, dst, lhs, rhs);
            }
        }
        if (op.lanes == 1) clear(op.dst, 1);
    }
    // FADD and FMUL propagate NaNs. A guard on a live result also covers its
    // ancestors, including intermediate definitions that have been overwritten.
    std::vector<bool> live(dependencies.size()), covered(dependencies.size());
    for (const auto &pair : regs)
        for (const auto &v : pair)
            live[v.definition] = true;
    for (unsigned def = dependencies.size() - 1; def != 0; --def) {
        if (!live[def] && !covered[def]) continue;
        for (unsigned input : dependencies[def]) covered[input] = true;
    }
    for (const auto &pair : regs) {
        for (const auto &v : pair) {
            if (!v.definition || covered[v.definition]) continue;
            fp(20, false, A, v.fp, v.fp, 2); // FEQ.S
            guards.nan.push_back(rv.branch(0, A, 0));
        }
    }
    const auto &store = leaf.ops.back();
    int low = input(store.dst, 0), high = input(store.dst, 1);
    fp(28, false, A, low, 0); // FMV.X.W
    fp(28, false, B, high, 0);
    rv.zextw(A, A);
    rv.shift(B, B, 32, 0);
    rv.alu(A, A, B, 6);
    rv.store(A, 3, bases[store.lhs], store.offset);

    for (unsigned reg = 0; reg < regs.size(); ++reg) {
        if (!dirty[reg]) continue;
        for (unsigned lane = 0; lane < 2; ++lane) {
            auto &v = regs[reg][lane];
            if (upper_lanes_zero && lane == 1 && v.zero) continue;
            rv.store(v.zero ? 0 : v.fp, 2, state, vreg(reg) + lane * 4, v.zero ? 0x23 : 0x27);
        }
        if (!upper_lanes_zero) rv.store(0, 3, state, vreg(reg) + 8);
    }
    return guards;
}

void Translator::emit_fp_leaf_fallback(const FpLeafGuards &guards) {
    for (auto at : guards.nan) rv.patch_branch(at, rv.size);
    rv.i(0x73, 0, 1, E, 1); // FSFLAGS
    for (auto at : guards.unaligned) rv.patch_branch(at, rv.size);
}

void Translator::emit_fp_leaf(const FpLeaf &leaf) {
    const auto entry = pc;
    auto guards = emit_fp_leaf_body(leaf, false);
    if (!leaf.loop) {
        pc = leaf.ret;
        indirect_jump(0xd65f03c0);
        pc = entry;
        emit_fp_leaf_fallback(guards);
        return;
    }

    const auto &loop = *leaf.loop;
    auto word = [&](uint64_t addr) { return source_word((addr - image_begin) / 4); };
    int link = operand(A, 30);
    rv.li(B, bias + loop.call + 4);
    auto wrong_link = rv.branch(1, link, B);
    int target = operand(A, bits(word(loop.call), 5, 5));
    address_fixups.emplace_back(rv.address(B), entry);
    auto host_target = rv.branch(0, target, B);
    rv.li(B, bias + entry);
    auto guest_target = rv.branch(0, target, B);
    rv.patch_branch(wrong_link, rv.size);
    pc = leaf.ret;
    indirect_jump(0xd65f03c0);

    emit_fp_leaf_fallback(guards);
    auto ordinary_body = rv.jump();

    rv.patch_branch(host_target, rv.size);
    rv.patch_branch(guest_target, rv.size);
    if (leaf.rolling_fir) {
        rv.i(0x03, T, 3, state, AOT_AUDIO_RESAMPLE);
        auto soft = rv.branch(0, T, 0);
        auto audio_jump = rv.jump();
        auto step_check = rv.size;
        rv.patch_branch(soft, step_check);

        // Keep the per-sample path within its packed page. A unit-step batch
        // enters the larger rolling block only once.
        int step = operand(A, 19);
        rv.li(B, 1ull << 32);
        auto variable = rv.branch(1, step, B);
        auto jump = rv.jump();
        fir_stubs.push_back({jump, rv.size, audio_jump, step_check, loop});
        rv.patch_branch(variable, rv.size);
    }
    auto repeat = rv.size;
    bool save_flags = !flags_dead(loop.first) || !flags_dead(loop.backedge + 4);
    for (pc = loop.call + 4; pc < loop.backedge; pc += 4)
        require(lower(word(pc), save_flags), "unsupported FP loop continuation");
    int count = operand(A, loop.counter, false);
    guest_branch({0, count, 0}, loop.backedge + 4);
    for (pc = loop.first; pc < loop.call; pc += 4)
        require(lower(word(pc)), "unsupported FP loop arguments");

    // Every preceding successful iteration committed the upper zeros. The
    // cloned caller only does integer operations and scalar FP writes.
    pc = entry;
    auto loop_guards = emit_fp_leaf_body(leaf, true);
    auto back = rv.size;
    rv.emit(0x6f);
    rv.patch_jal(back, repeat);
    emit_fp_leaf_fallback(loop_guards);
    guest_jump(entry);
    rv.patch_pair(ordinary_body, rv.size);
}


Translator::FpRunKind Translator::fp_run_kind(uint32_t w) {
    if (!(w & 0x00800000) &&
        (scalar_fp_binary(w) >= 0 || (w & 0xff3e7c00) == 0x1e204000 ||
         (w & 0xff000000) == 0x1f000000)) {
        // The unary mask matches FMOV, FABS, FNEG and FSQRT. The last mask
        // is the scalar FMADD/FMSUB/FNMADD/FNMSUB family (signs in bits
        // 21 and 15), lowered in floating() with all of d, n, m and a.
        return bits(w, 22, 1) ? FpRunKind::dbl : FpRunKind::single;
    }
    switch (w & 0xffe0fc00) {
    case 0x0e20d400: // FADD .2S
    case 0x0ea0d400: // FSUB .2S
    case 0x2e20dc00: // FMUL .2S
    case 0x2e20fc00: // FDIV .2S
    case 0x0e20c400: // FMAXNM .2S
    case 0x0ea0c400: // FMINNM .2S
        return FpRunKind::pair;
    default:
        return FpRunKind::none;
    }
}

bool Translator::fp_run_interleave_int(uint32_t w) {
    if (flag_kind(w) != Flags::none || bcond(w) || csel(w) || indirect(w)) return false;
    if (local_flag_arithmetic(w)) return true;
    if (pcrel(w)) return true;
    const bool wide = w >> 31;
    const unsigned width = wide ? 64 : 32, opc = bits(w, 29, 2);
    if ((w & 0x1f800000) == 0x12800000) { // movn/z/k
        return bits(w, 21, 2) * 16 < width && opc != 1;
    }
    if ((w & 0x1f800000) == 0x13000000) { // sbfm/bfm/ubfm
        unsigned r = bits(w, 16, 5) | (bits(w, 21, 1) << 5), s = bits(w, 10, 6);
        return bits(w, 22, 1) == wide && r < width && s < width && opc != 3;
    }
    if (bits(w, 26, 1)) return false; // reject SIMD memory
    unsigned d = bits(w, 0, 5), n = bits(w, 5, 5), size = bits(w, 30, 2);
    if ((w & 0x3a000000) == 0x28000000) { // integer ldp/stp
        unsigned form = bits(w, 23, 2);
        bool load = bits(w, 22, 1), sign = size == 1, writeback = form & 1;
        if (size == 3 || (sign && (!load || form == 0))) return false;
        if (writeback && n != 31 && (n == d || n == bits(w, 10, 5))) return false;
        if (load && d == bits(w, 10, 5)) return false;
        return true;
    }
    if ((w & 0x3b000000) == 0x39000000 || (w & 0x3b000000) == 0x38000000) { // integer ldr/str
        unsigned mopc = bits(w, 22, 2);
        bool scaled = bits(w, 24, 1), index = !scaled && bits(w, 21, 1);
        unsigned form = bits(w, 10, 2), option = bits(w, 13, 3);
        if (index && (form != 2 || !(option & 2))) return false;
        if (size == 3 && mopc == 2) return scaled || index || form == 0; // prfm
        if (mopc == 3 && size >= 2) return false;
        if (!scaled && !index && (form & 1) && n != 31 && d == n) return false;
        return true;
    }
    return false;
}

bool Translator::fp_run_admits(uint32_t w, uint64_t addr, FpRunKind kind) const {
    if (fp_run_kind(w) == kind) return true;
    if (kind != FpRunKind::single && kind != FpRunKind::dbl) return false;
    const bool is_d = kind == FpRunKind::dbl;
    if (!unaligned_pcs.count(addr)) {
        if ((w & 0x3a000000) == 0x28000000 && bits(w, 26, 1) && bits(w, 30, 2) == (is_d ? 1u : 0u)) {
            if (bits(w, 22, 1) && bits(w, 0, 5) == bits(w, 10, 5)) return false;
            return true;
        }
        if ((w & 0x3b000000) == 0x18000000 && bits(w, 26, 1) && bits(w, 30, 2) == (is_d ? 1u : 0u))
            return true;
        if (((w & 0x3b000000) == 0x39000000 || (w & 0x3b000000) == 0x38000000) && bits(w, 26, 1)) {
            unsigned opc = bits(w, 22, 2), sz = bits(w, 30, 2);
            if ((opc == 0 || opc == 1) && sz == (is_d ? 3u : 2u)) {
                bool scaled = bits(w, 24, 1), index = !scaled && bits(w, 21, 1);
                unsigned form = bits(w, 10, 2), option = bits(w, 13, 3);
                if (index && (form != 2 || !(option & 2))) return false;
                if (!scaled && !index && form == 2) return false;
                return true;
            }
        }
    }
    if ((w & 0x00800000) != 0 || bits(w, 22, 1) != is_d) return false;
    if ((w & 0xff201fe0) == 0x1e201000) return true; // FMOV #imm
    if ((w & 0x7f20fc00) == 0x1e200000) {
        unsigned op = bits(w, 16, 6);
        bool wide = w >> 31;
        if (op == 34 || op == 35) return true; // SCVTF/UCVTF
        unsigned kind_op = op & 62;
        if (kind_op == 32 || kind_op == 36 || kind_op == 40 || kind_op == 48 || kind_op == 56)
            return true; // FCVT*S/U
        if ((op == 38 || op == 39) && is_d == wide) return true; // FMOV GPR<->FP
    }
    return false;
}

void Translator::select_fp_runs(const std::vector<uint8_t> &entries) {
    // A run may span up to 24 instructions while the simulated allocation stays
    // within f5-f31 (27 slots) and dirty destinations fit AOT_FP_SIGNAL_SLOTS (16).
    // Supports scalar FP arith/FMA, aligned FP loads/stores, FMOV, int<->FP converts,
    // and interleaved pure integer ops without breaking register residency.
    constexpr unsigned max_run_ops = 24;
    constexpr unsigned max_int_interleave = 6;
    constexpr unsigned fp_slots = 27;
    fp_run_limits.resize(entries.size());

    auto start_kind = [&](uint32_t i) -> FpRunKind {
        if (!code_words[i]) return FpRunKind::none;
        const uint32_t w = image_words[i];
        const auto k = fp_run_kind(w);
        if (k != FpRunKind::none) return k;
        const uint64_t addr = image_begin + 4ull * i;
        if (fp_run_admits(w, addr, FpRunKind::single)) return FpRunKind::single;
        if (fp_run_admits(w, addr, FpRunKind::dbl)) return FpRunKind::dbl;
        return FpRunKind::none;
    };

    for (uint32_t first = 0; first + 1 < entries.size();) {
        const auto kind = start_kind(first);
        if (kind == FpRunKind::none || fp_leaves.count(image_begin + 4ull * first)) {
            ++first;
            continue;
        }

        uint32_t i = first, last_fp_limit = first;
        std::bitset<32> present, dirty;
        std::array<std::array<bool, 2>, 32> cached{};
        unsigned slots = 0, fp_ops = 0, int_ops = 0;
        bool reuse = false;
        while (true) {
            const uint64_t addr = image_begin + 4ull * i;
            if (i > first &&
                (i - first >= max_run_ops || i + 1 >= entries.size() || entries[i] ||
                 !code_words[i] || fp_leaves.count(addr)))
                break;
            uint32_t w = image_words[i];
            if (!fp_run_admits(w, addr, kind)) {
                if (i > first && int_ops < max_int_interleave &&
                    !unaligned_pcs.count(addr) && fp_run_interleave_int(w)) {
                    ++int_ops;
                    ++i;
                    continue;
                }
                break;
            }
            auto next_cached = cached;
            auto next_present = present;
            auto next_dirty = dirty;
            unsigned next_slots = slots;
            bool fits = true, step_reuse = false;
            auto allocate = [&] {
                if (next_slots >= fp_slots) fits = false;
                else ++next_slots;
            };
            auto read_lane = [&](unsigned reg, unsigned lane) {
                if (present[reg]) step_reuse = true;
                if (!next_cached[reg][lane]) {
                    allocate();
                    next_cached[reg][lane] = true;
                }
            };
            auto write_scalar = [&](unsigned reg) {
                if (dirty[reg]) step_reuse = true;
                allocate();
                next_cached[reg][0] = true;
                next_present.set(reg);
                next_dirty.set(reg);
            };

            const auto core_kind = fp_run_kind(w);
            if (core_kind == kind) {
                unsigned n = bits(w, 5, 5), m = bits(w, 16, 5), d = bits(w, 0, 5), a = bits(w, 10, 5);
                bool fma = (w & 0xff000000) == 0x1f000000;
                bool binary = kind == FpRunKind::pair || scalar_fp_binary(w) >= 0;
                unsigned lanes = kind == FpRunKind::pair ? 2 : 1;
                for (unsigned lane = 0; lane < lanes; ++lane) read_lane(n, lane);
                if (binary || fma)
                    for (unsigned lane = 0; lane < lanes; ++lane) read_lane(m, lane);
                if (fma) read_lane(a, 0);
                if (dirty[d]) step_reuse = true;
                if (kind == FpRunKind::pair) {
                    for (unsigned lane = 0; lane < lanes; ++lane) {
                        allocate();
                        next_cached[d][lane] = true;
                    }
                } else if (fma) {
                    allocate();
                    next_cached[d][0] = true;
                    bool na = bits(w, 21, 1), nn = na ^ bits(w, 15, 1);
                    if (nn) allocate();
                    if (na) allocate();
                } else if (binary) {
                    allocate();
                    next_cached[d][0] = true;
                } else if (bits(w, 15, 6)) { // unary other than FMOV
                    allocate();
                    next_cached[d][0] = true;
                } else {
                    next_cached[d][0] = true;
                }
                next_present.set(n).set(d);
                if (binary || fma) next_present.set(m);
                if (fma) next_present.set(a);
                next_dirty.set(d);
            } else if ((w & 0x3a000000) == 0x28000000) { // FP ldp/stp
                unsigned d = bits(w, 0, 5), d2 = bits(w, 10, 5);
                if (bits(w, 22, 1)) {
                    write_scalar(d);
                    write_scalar(d2);
                } else {
                    read_lane(d, 0);
                    read_lane(d2, 0);
                    next_present.set(d).set(d2);
                }
            } else if ((w & 0x3b000000) == 0x18000000) { // FP literal ldr
                write_scalar(bits(w, 0, 5));
            } else if ((w & 0x3b000000) == 0x39000000 || (w & 0x3b000000) == 0x38000000) { // FP ldr/str
                unsigned d = bits(w, 0, 5);
                if (bits(w, 22, 2) == 1) write_scalar(d);
                else {
                    read_lane(d, 0);
                    next_present.set(d);
                }
            } else if ((w & 0xff201fe0) == 0x1e201000) { // FMOV #imm
                write_scalar(bits(w, 0, 5));
            } else { // SCVTF/UCVTF/FCVT*S/U/FMOV GPR<->FP
                unsigned op = bits(w, 16, 6);
                if (op == 34 || op == 35 || op == 39) write_scalar(bits(w, 0, 5));
                else {
                    unsigned n = bits(w, 5, 5);
                    read_lane(n, 0);
                    next_present.set(n);
                }
            }

            if (!fits || next_dirty.count() > AOT_FP_SIGNAL_SLOTS) break;
            reuse |= step_reuse;
            cached = next_cached;
            present = next_present;
            dirty = next_dirty;
            slots = next_slots;
            ++fp_ops;
            ++i;
            last_fp_limit = i;
        }
        if (reuse && fp_ops >= 2 && last_fp_limit - first > 1 &&
            last_fp_limit < entries.size() && code_words[last_fp_limit]) {
            fp_run_limits[first] = last_fp_limit;
            first = last_fp_limit;
        } else {
            first = first + 1;
        }
    }
}

aot_fp_signal_range Translator::fp_signal_state(FpRunKind kind) const {
    aot_fp_signal_range snapshot{};
    snapshot.first = rv.size;
    snapshot.width = kind == FpRunKind::dbl ? 8 : kind == FpRunKind::single ? 4 : 0;
    for (unsigned reg = 0; reg < fp_dirty.size(); ++reg)
        if (fp_dirty[reg]) {
            require(snapshot.count < AOT_FP_SIGNAL_SLOTS,
                    "FP signal snapshot exceeds its slot capacity");
            snapshot.slots[snapshot.count++] = reg | (fp_cached[reg][0] << 5) | (fp_cached[reg][1] << 10);
        }
    return snapshot;
}

void Translator::record_fp_signal_state(aot_fp_signal_range snapshot) {
    if (snapshot.count && snapshot.first < rv.size && !rv.counting) {
        snapshot.limit = rv.size;
        fp_signal_ranges.push_back(snapshot);
    }
}

void Translator::emit_fp_run(uint32_t first, uint32_t limit) {
    const bool saved_track = track_v_zero;
    track_v_zero = false;
    fp_cached = {};
    fp_dirty = {};
    fp_next = 5;
    const uint32_t w0 = source_word(first);
    FpRunKind kind = fp_run_kind(w0);
    if (kind == FpRunKind::none)
        kind = fp_run_admits(w0, image_begin + first * 4ull, FpRunKind::single) ? FpRunKind::single : FpRunKind::dbl;
    for (auto i = first; i < limit; ++i) {
        pc = image_begin + i * 4ull;
        auto snapshot = fp_signal_state(kind);
        require(lower(source_word(i)), "invalid cached FP instruction");
        record_fp_signal_state(snapshot);
    }
    const auto snapshot = fp_signal_state(kind);
    fp_next = 0;
    for (unsigned reg = 0; reg < fp_dirty.size(); ++reg) {
        if (!fp_dirty[reg]) continue;
        if (kind == FpRunKind::pair) {
            rv.store(fp_cached[reg][0], 2, state, vreg(reg), 0x27);
            rv.store(fp_cached[reg][1], 2, state, vreg(reg) + 4, 0x27);
            rv.store(0, 3, state, vreg(reg) + 8);
        } else {
            scalar_write(reg, fp_cached[reg][0], kind == FpRunKind::dbl);
        }
    }
    record_fp_signal_state(snapshot);
    fp_run_fallbacks.push_back({first + 1, limit});
    track_v_zero = saved_track;
}
