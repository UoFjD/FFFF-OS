#pragma once

#include "elf.hpp"
#include "rv.hpp"
#include "../runtime/abi.h"

#include <array>
#include <map>
#include <unordered_map>
#include <unordered_set>

enum Coverage : uint8_t { Unhandled, Inline, Helper, Data };
enum class Flags { none, sub, add, logic };
struct Test { int op, a, b; };

class Translator {
public:
    static constexpr int A = 13, B = 14, V = 15, T = 10, U = 11, P = 12, E = 5;
    static constexpr int mode = 18, fa = 19, fb = 20, fv = 21, nzcv = 22, state = 8;
    static constexpr int stage = 768;
    static constexpr uint64_t host_base = 0x40000000;
    Rv rv;
    const Elf &elf;
    uint64_t pc = 0;
    std::vector<uint32_t> map;
    std::vector<uint8_t> supported;
    size_t fused_branch = 0, fused_select = 0;

    explicit Translator(const Elf &input) : elf(input) {}
    bool lower(uint32_t w, bool save = true, uint64_t next_pc = 0, bool dead_nzcv = false);
    void coverage();
    void rewrite(const std::string &path, uint64_t entry);
    void pie(const std::string &dir, bool diagnostic, bool cache, const std::string &branch_profile,
             bool eager, const std::string &layout_profile, const std::string &unaligned_profile = "",
             bool hw_aot_lookup = false);

private:
    enum class Transfer { pair, branch, jump };
    struct Fixup { uint64_t at, guest; bool conditional; Transfer form; };
    struct Block { uint32_t first, limit, anchor = 0; };
    struct LayoutEdge { uint32_t from, to; uint64_t hits; };
    std::vector<Fixup> fixups;
    std::vector<uint64_t> flag_calls, dispatch_calls;
    using FpShape = std::array<int, 5>; // precision, result, operands, optional addend
    std::map<FpShape, std::vector<uint64_t>> nan_calls;
    std::map<FpShape, std::vector<uint64_t>> numeric_nan_calls;
    void restore_nan(bool d, int dest, int lhs, int rhs, int addend, bool numeric, bool slow_only = false);
    void emit_nan_recovery();
    struct FlagEdgeStub { uint64_t at, guest_pc, target; uint32_t word; bool fp; };
    std::vector<FlagEdgeStub> flag_edge_stubs;
    std::vector<uint8_t> block_entries;
    std::vector<uint8_t> nzcv_live_in;
    uint32_t v_hi64_zero = 0, v_hi96_zero = 0;
    bool track_v_zero = false, v_zero_elided = false;
    size_t eliminated_v_zeros = 0, edge_flag_stubs = 0;
    std::vector<Transfer> transfers;
    bool external_target = false;
    int active_cc = -1;
    int compare_left = A, compare_right = B;
    uint64_t bias = 0, image_begin = 0, image_end = 0, map_offset = 0;
    size_t imports = 0, missing = 0;
    bool diagnostic = false, via_helper = false;
    bool use_cache = false, count_registers = false;
    bool eager_flags = false;
    bool hw_aot_lookup = false;
    size_t aot_lookup_sites = 0;
    std::array<uint64_t, 32> register_uses{};
    std::array<uint8_t, 32> host_register{};
    std::array<uint8_t, AOT_CACHE_SLOTS> cached_guests{};
    std::vector<uint8_t> code_words;
    std::vector<uint32_t> image_words;
    std::vector<uint64_t> fixed_addresses;
    std::vector<std::pair<uint64_t, uint64_t>> address_fixups;
    using GuardedTargets = std::array<uint64_t, 4>;
    std::unordered_map<uint64_t, GuardedTargets> hot_indirect;
    enum class FpLeafKind { load, add, mul, zero, store };
    struct FpLeafOp {
        FpLeafKind kind;
        unsigned dst, lhs, rhs, lanes;
        int offset = 0;
        int broadcast = -1;
    };
    struct FpLeafLoop {
        uint64_t first, call, backedge;
        unsigned counter;
    };
    struct FpLeaf {
        std::vector<FpLeafOp> ops;
        uint64_t ret;
        std::optional<FpLeafLoop> loop;
        bool rolling_fir = false;
    };
    struct FpLeafGuards {
        std::vector<uint64_t> nan, unaligned;
    };
    struct FirStub {
        uint64_t jump, fallback, audio_jump, step_check;
        FpLeafLoop loop;
    };
    std::vector<FirStub> fir_stubs;
    std::map<uint64_t, FpLeaf> fp_leaves;
    enum class FpRunKind { none, single, pair, dbl };
    std::vector<uint32_t> fp_run_limits;
    std::vector<Block> fp_run_fallbacks;
    std::array<std::array<int, 2>, 32> fp_cached{};
    std::array<bool, 32> fp_dirty{};
    int fp_next = 0;
    std::vector<aot_fp_signal_range> fp_signal_ranges;
    std::array<uint32_t, 2> fp_signal_nan{};
    aot_fp_signal_range fp_signal_state(FpRunKind kind) const;
    void record_fp_signal_state(aot_fp_signal_range snapshot);
    static int scalar_fp_binary(uint32_t w);
    static FpRunKind fp_run_kind(uint32_t w);
    bool fp_run_admits(uint32_t w, uint64_t addr, FpRunKind kind) const;
    static bool fp_run_interleave_int(uint32_t w);
    void select_fp_runs(const std::vector<uint8_t> &entries);
    void emit_fp_run(uint32_t first, uint32_t limit);
    int read_fp(int scratch, unsigned reg, bool d, unsigned lane = 0);
    int fp_destination(int scratch);
    void write_fp(unsigned reg, int src, bool d, unsigned lane = 0);
    void select_fp_leaves();
    void select_fp_loops();
    bool is_rolling_fir(const FpLeaf &leaf) const;
    void emit_rolling_fir(const FirStub &stub);
    FpLeafGuards emit_fp_leaf_body(const FpLeaf &leaf, bool upper_lanes_zero);
    void emit_fp_leaf_fallback(const FpLeafGuards &guards);
    void emit_fp_leaf(const FpLeaf &leaf);
    std::unordered_set<uint64_t> unaligned_pcs;
    std::vector<Block> block_order;
    std::vector<LayoutEdge> placement_edges;
    struct MemoryPlt { uint64_t pc, got, import; std::vector<uint64_t> calls; };
    std::vector<MemoryPlt> memory_plt;
    std::unordered_map<uint64_t, size_t> memory_calls;
    void memory_stubs();
    static constexpr uint32_t code_page = 4096;
    // A full-width instruction takes at most twice its final RVC width.
    static constexpr uint32_t staging_page = 2 * code_page;
    std::vector<uint32_t> page_ends;
    uint32_t last_anchor = 0, hot_bytes = 0;
    size_t hot_blocks = 0;
    void compact_code();
    size_t layout_edges = 0;
    uint64_t reversed_fallthrough = 0;
    uint64_t first_pc() const { return bias ? image_begin : elf.text().sh_addr; }
    bool mapped_pc(uint64_t addr) const {
        return bias ? contains(image_begin, image_end - image_begin, addr) : elf.in_text(addr);
    }
    void call_runtime(int field, bool pair_return = false);
    void spill_cache();
    void reload_cache(bool integer_return = false, bool pair_return = false);
    void slow_instruction(uint32_t word);
    void memory_call();
    void pie_dispatch(size_t count);
    void load_branch_profile(const std::string &path);
    void load_unaligned_profile(const std::string &path);
    void load_layout_profile(const std::string &path, std::vector<uint8_t> &entries);
    void pack_blocks(const std::vector<uint32_t> &sizes);
    uint32_t source_word(size_t i) const { return bias ? image_words[i] : elf.word(i); }
    void lower_block(Block block, uint64_t next_pc, std::vector<size_t> &alternate, bool sizing = false);
    void indirect_jump(uint32_t word);

    void classify_zero_compare(bool d, bool signaling);
    bool emit_fp_compare_predicate(uint32_t w, unsigned cc, Test &test);
    bool fuse_fp_branch(uint32_t w, uint32_t next, bool allow_edge_stub = false);
    bool fuse_fp_select(uint32_t w, uint32_t next);
    static Flags flag_kind(uint32_t w);
    static bool local_flag_arithmetic(uint32_t w);
    static bool nzcv_kills(uint32_t w);
    static bool nzcv_reads(uint32_t w);
    std::vector<uint8_t> dead_local_flags;
    size_t eliminated_local_flags = 0;
    void analyze_nzcv_liveness(const std::vector<uint8_t> &entries,
                               const std::vector<uint8_t> &addr_taken = {},
                               const std::vector<uint8_t> &func_starts = {});
    bool flags_dead(uint64_t at, unsigned depth = 8) const;
    void reset_v_zero() { v_hi64_zero = v_hi96_zero = 0; }
    void clobber_v(unsigned reg, bool hi64 = false, bool hi96 = false) {
        if (!track_v_zero) return;
        const uint32_t bit = 1u << (reg & 31);
        if (hi64) v_hi64_zero |= bit; else v_hi64_zero &= ~bit;
        if (hi96) v_hi96_zero |= bit; else v_hi96_zero &= ~bit;
    }
    void descriptor(Flags kind);
    void materialize();
    void materialize_if_pending();
    void condition(unsigned cc);
    Test compare(Flags kind, unsigned cc);
    void select(uint32_t w);
    void dispatch(size_t count);
    void guest_jump(uint64_t target);
    void guest_branch(Test test, uint64_t target);
    Transfer transfer() const {
        return transfers.empty() ? Transfer::pair : transfers.at(fixups.size());
    }
    void layout(uint64_t entry, std::vector<uint32_t> *sizes = nullptr);
    void relax(uint64_t entry);

    int operand(int scratch, unsigned reg, bool wide = true, bool sp = false, bool signed_word = false) {
        if (reg == 31 && !sp) return 0;
        if (count_registers) ++register_uses[reg];
        if (int assigned = host_register[reg]) {
            if (wide) return assigned;
            if (signed_word) rv.sextw(scratch, assigned);
            else rv.zextw(scratch, assigned);
        } else rv.i(0x03, scratch, wide ? 3 : signed_word ? 2 : 6, state, reg * 8);
        return scratch;
    }
    void read(int d, unsigned reg, bool wide = true, bool sp = false, bool signed_word = false) {
        int source = operand(d, reg, wide, sp, signed_word);
        if (d != source) rv.addi(d, source, 0);
    }
    int result(unsigned reg, bool sp = false) const {
        if ((reg != 31 || sp) && host_register[reg]) return host_register[reg];
        return V;
    }
    void write(unsigned reg, int src, bool wide = true, bool sp = false) {
        if (reg == 31 && !sp) return;
        if (count_registers) ++register_uses[reg];
        if (int assigned = host_register[reg]) {
            if (!wide) rv.zextw(assigned, src);
            else if (assigned != src) rv.addi(assigned, src, 0);
            return;
        }
        if (!wide) rv.zextw(src, src);
        rv.store(src, 3, state, reg * 8);
    }
    static int vreg(unsigned reg) { return AOT_VECTOR_STATE + reg * 16; }
    void scalar_write(unsigned reg, int src, bool d) {
        const uint32_t bit = 1u << (reg & 31);
        if (!d) {
            rv.store(src, 2, state, vreg(reg), 0x27);
            if (!track_v_zero || !(v_hi96_zero & bit)) rv.store(0, 2, state, vreg(reg) + 4);
            else v_zero_elided = true;
        } else {
            rv.store(src, 3, state, vreg(reg), 0x27);
        }
        if (!track_v_zero || !(v_hi64_zero & bit)) rv.store(0, 3, state, vreg(reg) + 8);
        else v_zero_elided = true;
        clobber_v(reg, true, !d);
    }
    void fp_load(int fd, unsigned reg, bool d, unsigned lane = 0) {
        rv.i(0x07, fd, d ? 3 : 2, state, vreg(reg) + lane * (d ? 8 : 4));
    }
    void fp(int fn, bool d, int dest, int lhs, int rhs, int rm = 0) {
        rv.r(0x53, dest, rm, lhs, rhs, fn * 4 + d);
    }
    void fp_op(int op, bool d, int dest, int lhs, int rhs, int addend = -1, bool negmul = false,
               bool negadd = false);
    void fp_scale(bool d, unsigned frac, bool inverse);
    void fp_sqrt(int dest, int src, bool wide);
    void fp_cast(int dest, int src, bool to_double);
    void fp_to_int(int dest, int src, bool d, bool wide, bool unsign = false, unsigned rounding = 1);
    bool floating(uint32_t w);
    bool vector(uint32_t w);
    bool memory(uint32_t w);
    bool atomic(uint32_t w);
    bool arithmetic(uint32_t w, bool save);
    void extend(int d, int src, unsigned option, unsigned sh);
    void and_constant(int d, int src, uint64_t value, int tmp = T);
};
