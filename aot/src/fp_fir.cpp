#include "translate.hpp"

namespace {
constexpr unsigned taps = 10;
constexpr unsigned sample_bytes = 8;
constexpr unsigned filter_bytes = 16 * taps;
constexpr unsigned block_bytes = sample_bytes * taps;

enum class Expr { zero, fraction, sample, coefficient, add, mul };
using ExprKey = std::array<unsigned, 3>;
}

bool Translator::is_rolling_fir(const FpLeaf &leaf) const {
    if (!leaf.loop) return false;
    const auto &loop = *leaf.loop;
    // Match the caller that derives x0/x1/x2 from the Q32 cursor x8,
    // advances it by x19 into x21, and commits the cursor on its backedge.
    // The PC and the address in the target register are relocatable.
    constexpr uint32_t caller[] = {
        0xd360fd09, 0x531d7d0a, 0x1200710b, 0x1e038d60, 0xaa1a03e1,
        0x2a1c03e3, 0x1b097f89, 0x8b130115, 0x9bb75142, 0x8b29cac0,
        0xd63f0360, 0x71000739, 0x8b18035a, 0xaa1503e8
    };
    if (loop.call != loop.first + 40 || loop.backedge != loop.first + sizeof(caller))
        return false;
    for (size_t i = 0; i < std::size(caller); ++i)
        if (source_word((loop.first - image_begin) / 4 + i) != caller[i]) return false;

    // Prove the sample and coefficient addresses, expression and accumulation
    // order from the guest instructions. Compare the complete arithmetic set
    // too, so the replacement cannot discard an unrelated FP side effect.
    std::map<ExprKey, unsigned> nodes;
    auto value = [&](Expr op, unsigned a = 0, unsigned b = 0) {
        if ((op == Expr::add || op == Expr::mul) && a > b) std::swap(a, b);
        return nodes.try_emplace({unsigned(op), a, b}, nodes.size() + 1).first->second;
    };
    auto zero = value(Expr::zero), fraction = value(Expr::fraction);
    std::array<std::array<unsigned, 2>, 32> reg{};
    reg[0] = {fraction, zero};
    std::unordered_set<unsigned> seen;
    const auto &store = leaf.ops.back();
    if (store.lhs != 1 || store.offset != 0) return false;
    for (const auto &op : leaf.ops) {
        if (op.kind == FpLeafKind::store) break;
        auto &dst = reg[op.dst];
        if (op.kind == FpLeafKind::load) {
            if (op.lanes == 1 && op.lhs == 2 && unsigned(op.offset) < filter_bytes)
                dst = {value(Expr::coefficient, op.offset), zero};
            else if (op.lanes == 2 && op.lhs == 0 && unsigned(op.offset) < block_bytes)
                dst = {value(Expr::sample, op.offset), value(Expr::sample, op.offset + 4)};
            else return false;
        } else if (op.kind == FpLeafKind::zero) {
            dst = {zero, zero};
        } else {
            auto lhs = reg[op.lhs], rhs = reg[op.rhs];
            auto kind = op.kind == FpLeafKind::mul ? Expr::mul : Expr::add;
            for (unsigned i = 0; i < op.lanes; ++i) {
                unsigned r = rhs[op.broadcast < 0 ? i : unsigned(op.broadcast)];
                if (!lhs[i] || !r) return false;
                dst[i] = value(kind, lhs[i], r);
                seen.insert(dst[i]);
            }
            if (op.lanes == 1) dst[1] = zero;
        }
    }

    std::unordered_set<unsigned> expected;
    auto math = [&](Expr op, unsigned a, unsigned b) {
        auto id = value(op, a, b);
        expected.insert(id);
        return id;
    };
    auto square = math(Expr::mul, fraction, fraction);
    auto cube = math(Expr::mul, fraction, square);
    const unsigned powers[] = {fraction, square, cube};
    std::array<unsigned, 2> output{zero, zero};
    for (unsigned tap = 0; tap < taps; ++tap) {
        auto weight = value(Expr::coefficient, 16 * tap);
        for (unsigned k = 0; k < 3; ++k) {
            auto term = math(Expr::mul, value(Expr::coefficient, 16 * tap + 4 * (k + 1)), powers[k]);
            weight = math(Expr::add, weight, term);
        }
        for (unsigned ch = 0; ch < 2; ++ch) {
            auto product = math(Expr::mul, value(Expr::sample, sample_bytes * tap + 4 * ch), weight);
            output[ch] = math(Expr::add, output[ch], product);
        }
    }
    return output == reg[store.dst] && seen == expected;
}

void Translator::emit_rolling_fir(const FirStub &stub) {
    rv.patch_pair(stub.jump, rv.size);
    read(V, 25, false);
    rv.li(U, taps + 2);
    auto short_tail = rv.branch(6, V, U);

    // Valid SDL stereo batches have padded PCM input and separate output.
    // The unit-step dispatch keeps the coefficient row and stride fixed.
    read(A, 0);
    read(B, 1);
    read(T, 2);

    // Leave a final sample on the original path to reconstruct all guest
    // scratch vectors. Hoisted operations still accumulate the same sticky
    // FP flags. This audio specialization assumes finite PCM and weights.
    rv.addi(V, V, -2);
    rv.li(U, taps);
    rv.alu(E, V, U, 7, 1, true); // remuw
    rv.alu(P, V, E, 0, 0x20);
    rv.alu(V, P, U, 5, 1, true); // divuw
    read(E, 11, false);
    fp(26, false, 10, E, 1); // FCVT.S.WU
    rv.li(E, 0x31000000);   // 2^-29 as binary32
    fp(30, false, 11, E, 0);
    fp(2, false, 10, 10, 11);
    fp(2, false, 11, 10, 10);
    fp(2, false, 12, 10, 11);
    for (unsigned tap = 0; tap < taps; ++tap) {
        rv.i(0x07, tap, 2, T, 16 * tap);
        for (unsigned k = 1; k <= 3; ++k) {
            rv.i(0x07, 13, 2, T, 16 * tap + 4 * k);
            fp(2, false, 13, 13, 9 + k);
            fp(0, false, tap, tap, 13);
        }
    }

    rv.addi(A, A, sample_bytes);
    rv.addi(B, B, sample_bytes);
    auto load_pair = [&](unsigned slot, unsigned index) {
        rv.i(0x07, 10 + 2 * slot, 2, A, sample_bytes * index);
        rv.i(0x07, 11 + 2 * slot, 2, A, sample_bytes * index + 4);
    };
    for (unsigned i = 0; i + 1 < taps; ++i) load_pair(i, i);
    auto block = rv.size;
    for (unsigned i = 0; i < taps; ++i) {
        load_pair((i + taps - 1) % taps, i + taps - 1);
        fp(30, false, 30, 0, 0);
        fp(4, false, 31, 30, 30);
        for (unsigned tap = 0; tap < taps; ++tap) {
            unsigned slot = (i + tap) % taps;
            // After the first tap, the oldest pair can hold the products.
            for (unsigned ch = 0; ch < 2; ++ch) {
                int sample = 10 + 2 * slot + ch, scratch = 10 + 2 * i + ch;
                fp(2, false, scratch, sample, tap);
                fp(0, false, 30 + ch, 30 + ch, scratch);
            }
        }
        rv.store(30, 2, B, sample_bytes * i, 0x27);
        rv.store(31, 2, B, sample_bytes * i + 4, 0x27);
    }
    rv.addi(A, A, block_bytes);
    rv.addi(B, B, block_bytes);
    rv.addi(V, V, -1);
    rv.patch_branch(rv.branch(1, V, 0), block);

    // Rejoin immediately after the last skipped call. The regular loop
    // computes the remaining samples and publishes the final vector state.
    rv.addi(T, B, -int(sample_bytes));
    write(26, T);
    read(A, 21);
    rv.shift(B, P, 32, 0);
    rv.alu(A, A, B);
    write(21, A);
    read(A, 25, false);
    rv.alu(A, A, P, 0, 0x20);
    write(25, A, false);
    guest_jump(stub.loop.call + 4);
    rv.patch_branch(short_tail, rv.size);
    rv.patch_pair(rv.jump(), stub.fallback);

    rv.patch_pair(stub.audio_jump, rv.size);
    read(V, 25, false);
    rv.li(U, 34); // 32 pairs between the first and last guest samples.
    auto short_batch = rv.branch(6, V, U);
    call_runtime(AOT_AUDIO_RESAMPLE);
    // a0 (T) is outside the register cache and survives call_runtime's reload.
    auto fallback = rv.branch(0, T, 0);
    guest_jump(stub.loop.call + 4);
    rv.patch_branch(short_batch, rv.size);
    rv.patch_branch(fallback, rv.size);
    rv.patch_pair(rv.jump(), stub.step_check);
}
