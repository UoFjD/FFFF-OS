#include "translate.hpp"

#include <cstdio>
#include <cstdlib>
#include <sys/stat.h>
#include <unistd.h>
#include <sstream>

namespace {
uint64_t align_page(uint64_t n) { return (n + 4095) & ~4095ull; }
}

void Translator::layout(uint64_t entry, std::vector<uint32_t> *sizes) {
    rv = {};
    rv.counting = count_registers;
    page_ends.clear();
    fixups.clear();
    address_fixups.clear();
    flag_calls.clear();
    flag_edge_stubs.clear();
    nan_calls.clear();
    numeric_nan_calls.clear();
    dispatch_calls.clear();
    aot_lookup_sites = eliminated_local_flags = eliminated_v_zeros = edge_flag_stubs = 0;
    fir_stubs.clear();
    fp_run_fallbacks.clear();
    fp_signal_ranges.clear();
    for (auto &stub : memory_plt) stub.calls.clear();
    external_target = false;
    fused_branch = fused_select = 0;
    const uint64_t base = first_pc();
    auto count = bias ? image_words.size() : elf.text().sh_size / 4;
    missing = 0;
    std::vector<size_t> alternate;
    uint64_t state_address = 0;
    if (!bias) {
        state_address = rv.address(state);
        rv.store(2, 3, state, 31 * 8); // initial guest SP
        rv.li(mode, 0);
        rv.li(nzcv, 0);
        guest_jump(entry);
    }
    const auto empty_entry = rv.size;
    bool packed = !placement_edges.empty();
    if (bias && !packed) rv.emit(0x00100073);
    map.assign(count, packed ? UINT32_MAX : empty_entry);
    if (block_order.empty()) {
        lower_block({0, static_cast<uint32_t>(count)}, 0, alternate);
    } else {
        for (size_t i = 0; i < block_order.size(); ++i) {
            const auto block = block_order[i];
            if (block.anchor) {
                uint64_t anchor = uint64_t(block.anchor) * staging_page / code_page;
                require(rv.size <= anchor, "packed code exceeds its staging page");
                page_ends.push_back(rv.size / 4);
                while (rv.size < anchor) rv.emit(0x00100073);
            }
            uint64_t next_pc = 0;
            if (!sizes && i + 1 < block_order.size() && !block_order[i + 1].anchor)
                next_pc = base + block_order[i + 1].first * 4ull;
            auto before = rv.size;
            lower_block(block, next_pc, alternate, sizes != nullptr);
            if (sizes) sizes->push_back(rv.compact_size_since(before));
            if (i + 1 == hot_blocks) hot_bytes = rv.size;
        }
    }
    active_cc = -1;
    track_v_zero = false;
    reset_v_zero();
    // The first hot block starts at the aligned segment base. Data words share this trap.
    if (packed) std::replace(map.begin(), map.end(), UINT32_MAX, uint32_t(rv.size));
    rv.emit(0x00100073); // ebreak
    // A branch can enter the second half of a fused pair, or an unprofiled
    // indirect jump can enter an instruction that elided redundant V upper-zeroing.
    // The mapped entry runs the canonical lowering without intra-block assumptions.
    for (auto i : alternate) {
        pc = base + i * 4;
        map[i] = rv.size;
        lower(source_word(i));
        if (i + 1 < count) guest_jump(pc + 4);
        else rv.emit(0x00100073);
    }
    // Deferred NZCV materialization for fused compares where the hot physical
    // fallthrough has dead NZCV and only the taken edge requires flags.
    for (const auto &stub : flag_edge_stubs) {
        rv.patch_pair(stub.at, rv.size);
        pc = stub.guest_pc;
        require(lower(stub.word, true), "invalid deferred flag stub");
        guest_jump(stub.target);
    }
    // Every interior guest PC remains a valid ABI entry with canonical vector
    // state, even when an indirect jump was absent from the input profiles.
    for (const auto &run : fp_run_fallbacks) {
        for (auto i = run.first; i < run.limit; ++i) {
            pc = base + i * 4ull;
            map[i] = rv.size;
            require(lower(source_word(i)), "invalid FP run fallback");
        }
        guest_jump(base + run.limit * 4ull);
    }
    require(!external_target, "direct control-flow target outside the translated .text");
    for (auto call : flag_calls) rv.patch_pair(call, rv.size);
    if (!flag_calls.empty()) materialize();
    fp_signal_nan[0] = rv.size;
    emit_nan_recovery();
    fp_signal_nan[1] = rv.size;
    memory_stubs();
    for (const auto &stub : fir_stubs) emit_rolling_fir(stub);
    for (auto call : dispatch_calls) rv.patch_pair(call, rv.size);
    if (bias) pie_dispatch(count);
    else dispatch(count);

    for (const auto &fix : fixups) {
        uint64_t target = map[(fix.guest - base) / 4];
        if (fix.form == Transfer::branch) rv.patch_branch(fix.at, target);
        else if (fix.form == Transfer::jump) rv.patch_jal(fix.at, target);
        else rv.patch_pair(fix.at, target);
    }
    for (const auto &[at, guest] : address_fixups) rv.patch_pair(at, map[(guest - base) / 4]);
    if (!bias) rv.patch_pair(state_address, align_page(rv.size));
}

void Translator::lower_block(Block block, uint64_t next_pc, std::vector<size_t> &alternate, bool sizing) {
    const bool placed = !block_order.empty();
    const uint64_t base = first_pc(), fallthrough = base + block.limit * 4ull;
    const auto start = rv.size;
    bool terminates = false;
    if (placed) {
        uint32_t last = source_word(block.limit - 1);
        terminates = indirect(last) || direct_jump(last) || direct_call(last);
        if (!terminates && next_pc != fallthrough && mapped_pc(fallthrough) &&
            branch_target(last, fallthrough - 4) == next_pc)
            reversed_fallthrough = fallthrough;
    }
    track_v_zero = !block_entries.empty();
    reset_v_zero();
    for (size_t i = block.first; i < block.limit; ++i) {
        pc = base + i * 4;
        require(rv.size < INT32_MAX, "translated text exceeds 2 GiB");
        if (bias && !code_words[i]) {
            reset_v_zero();
            continue;
        }
        if (i == block.first || (!block_entries.empty() && block_entries[i])) reset_v_zero();
        v_zero_elided = false;
        map[i] = rv.size;
        if (!count_registers && !fp_leaves.empty()) {
            if (auto leaf = fp_leaves.find(pc); leaf != fp_leaves.end()) {
                reset_v_zero();
                emit_fp_leaf(leaf->second);
                reset_v_zero();
            }
        }
        if (!fp_run_limits.empty() && fp_run_limits[i] && fp_run_limits[i] <= block.limit) {
            const auto limit = fp_run_limits[i];
            reset_v_zero();
            emit_fp_run(i, limit);
            reset_v_zero();
            i = limit - 1;
            continue;
        }
        uint32_t w = source_word(i);
        uint32_t next = i + 1 < block.limit && (!bias || code_words[i + 1]) ? source_word(i + 1) : 0;
        if (fuse_fp_branch(w, next, !sizing)) {
            ++fused_branch;
            alternate.push_back(++i);
            continue;
        }
        if (fuse_fp_select(w, next)) {
            if (v_zero_elided) {
                ++eliminated_v_zeros;
                alternate.push_back(i);
            }
            ++fused_select;
            alternate.push_back(++i);
            continue;
        }
        auto kind = flag_kind(w);
        bool branch = kind != Flags::none && bcond(next);
        bool selection = kind != Flags::none && csel(next);
        auto target = branch ? branch_target(next, pc + 4) : std::nullopt;
        active_cc = branch ? next & 15 : selection ? bits(next, 12, 4) : -1;
        compare_left = A;
        compare_right = B;
        const bool dead_nzcv = !dead_local_flags.empty() && dead_local_flags[i] && active_cc < 0;
        eliminated_local_flags += dead_nzcv;
        const bool ft_dead = flags_dead(pc + (active_cc >= 0 ? 8 : 4));
        const bool tg_dead = !target || flags_dead(*target);
        bool save = !dead_nzcv && kind != Flags::none && (!ft_dead || !tg_dead);
        bool use_edge_stub = false;
        uint64_t stub_target = 0;
        if (save && branch && !sizing && bits(w, 0, 5) == 31 && local_flag_arithmetic(w)) {
            const bool phys_ft_dead = reversed_fallthrough ? tg_dead : ft_dead;
            const bool phys_tk_dead = reversed_fallthrough ? ft_dead : tg_dead;
            if (phys_ft_dead && !phys_tk_dead) {
                save = false;
                use_edge_stub = true;
                stub_target = reversed_fallthrough ? reversed_fallthrough : *target;
            }
        }
        // Retain a distinct entry for a block consisting only of a direct jump.
        bool adjacent = placed && i + 1 == block.limit && (rv.size != start || direct_call(w));
        if (!lower(w, save, adjacent ? next_pc : 0, dead_nzcv)) {
            if (!diagnostic) {
                std::ostringstream error;
                error << "unsupported AArch64 instruction 0x" << std::hex << w << " at 0x" << pc;
                throw std::runtime_error(error.str());
            }
            ++missing;
            slow_instruction(w);
            reset_v_zero();
        }
        if (v_zero_elided) {
            ++eliminated_v_zeros;
            alternate.push_back(i);
        }
        if (active_cc >= 0) {
            auto test = compare(kind, active_cc);
            if (branch) {
                if (use_edge_stub) {
                    if (reversed_fallthrough) test.op ^= 1;
                    if (!mapped_pc(stub_target)) external_target = true;
                    rv.branch(test.op ^ 1, test.a, test.b, 12);
                    auto at = rv.jump();
                    if (!rv.counting) {
                        flag_edge_stubs.push_back({at, pc, stub_target, w, false});
                        ++edge_flag_stubs;
                    }
                } else {
                    guest_branch(test, *target);
                }
                ++fused_branch;
            } else {
                if (test.op <= 1) {
                    rv.alu(P, test.a, test.b, 4);
                    if (test.op == 0) rv.i(0x13, P, 3, P, 1);
                } else {
                    rv.alu(P, test.a, test.b, test.op >= 6 ? 3 : 2);
                    if (test.op & 1) rv.i(0x13, P, 4, P, 1);
                }
                select(next);
                ++fused_select;
            }
            alternate.push_back(++i);
        }
    }
    track_v_zero = false;
    reset_v_zero();
    if (placed && !terminates && !reversed_fallthrough && fallthrough != next_pc) {
        if (mapped_pc(fallthrough)) guest_jump(fallthrough);
        else rv.emit(0x00100073);
    }
    reversed_fallthrough = 0;
}

void Translator::dispatch(size_t count) {
    auto return_to_host = rv.branch(0, A, 0);
    rv.li(B, elf.text().sh_addr);
    rv.alu(V, A, B, 0, 0x20);
    rv.li(B, count * 4);
    auto out = rv.branch(7, V, B);
    rv.i(0x13, B, 7, V, 3);
    auto misaligned = rv.branch(1, B, 0);
    auto lookup = rv.address(B);
    rv.alu(V, B, V);
    rv.i(0x03, V, 6, V, 0);
    auto code_base = rv.address(B);
    rv.patch_pair(code_base, 0);
    rv.alu(V, V, B);
    if (hw_aot_lookup) rv.aot_fill(A, V);
    rv.i(0x67, 0, 0, V, 0);
    rv.patch_branch(out, rv.size);
    rv.patch_branch(misaligned, rv.size);
    rv.emit(0x00100073);

    rv.patch_branch(return_to_host, rv.size);
    read(11, 0); // returned buffer pointer
    read(12, 1); // returned length
    rv.li(10, 1);
    rv.li(17, 64); // write(stdout, ptr, size)
    rv.emit(0x00000073);
    rv.alu(10, 10, 12, 4);
    rv.alu(10, 0, 10, 3);
    rv.li(17, 93); // exit
    rv.emit(0x00000073);

    map_offset = rv.size;
    rv.patch_pair(lookup, map_offset);
    for (uint32_t offset : map) rv.emit(offset);
}

void Translator::relax(uint64_t entry) {
    transfers.clear();
    if (use_cache) {
        count_registers = true;
        layout(entry);
        count_registers = false;
        std::array<uint8_t, 32> ranked{};
        for (unsigned i = 0; i < ranked.size(); ++i) ranked[i] = i;
        std::stable_sort(ranked.begin(), ranked.end(), [&](auto a, auto b) {
            return register_uses[a] > register_uses[b];
        });
        unsigned slots = eager_flags ? cached_guests.size() : cached_guests.size() - 4;
        for (unsigned i = 0; i < slots; ++i) {
            cached_guests[i] = ranked[i];
            host_register[ranked[i]] = aot_cache_hosts[i];
        }
    }
    if (!placement_edges.empty()) {
        std::vector<uint32_t> sizes;
        sizes.reserve(block_order.size());
        layout(entry, &sizes);
        pack_blocks(sizes);
    }
    layout(entry);
    // Shortening the code between a transfer and its target cannot increase the distance.
    transfers.resize(fixups.size(), Transfer::pair);
    for (size_t i = 0; i < fixups.size(); ++i) {
        const auto &f = fixups[i];
        auto to = map[(f.guest - first_pc()) / 4];
        int64_t delta = int64_t(to) - int64_t(f.at);
        auto last_page = uint64_t(last_anchor) * staging_page / code_page;
        const bool crosses_anchor = (f.at < last_page || to < last_page) &&
                                    (f.at / staging_page != to / staging_page);
        int slop = crosses_anchor ? staging_page : 0;
        if (f.conditional && !crosses_anchor && delta + 4 >= -4096 && delta + 4 <= 4094)
            transfers[i] = Transfer::branch;
        else if (Rv::jal_fits(delta - slop) && Rv::jal_fits(delta + slop)) transfers[i] = Transfer::jump;
    }
    layout(entry);
    compact_code();
}

void Translator::rewrite(const std::string &path, uint64_t entry) {
    require(elf.hdr.e_type == ET_EXEC && elf.in_text(entry) && !(entry & 3), "expected a fixed-address .text entry");
    for (const auto &s : elf.sections)
        require(!(s.sh_flags & SHF_ALLOC) || (s.sh_type != SHT_REL && s.sh_type != SHT_RELA &&
                s.sh_type != SHT_RELR), "rewrite requires a fully linked guest without runtime relocations");
    std::vector<Elf64_Phdr> phdrs;
    std::vector<uint8_t> output(4096);
    for (auto ph : elf.segments) {
        require(ph.p_type != PT_INTERP && ph.p_type != PT_DYNAMIC && ph.p_type != PT_TLS,
                "rewrite requires a freestanding guest without TLS or a dynamic interpreter");
        if (ph.p_type != PT_LOAD || !ph.p_memsz) continue;
        require(ph.p_offset <= elf.bytes.size() && ph.p_filesz <= elf.bytes.size() - ph.p_offset &&
                ph.p_filesz <= ph.p_memsz && ph.p_vaddr >= 0x10000 && ph.p_vaddr < host_base &&
                ph.p_memsz <= host_base - ph.p_vaddr, "invalid or overlapping guest LOAD segment");
        auto source = ph.p_offset;
        ph.p_offset = align_page(output.size()) + (ph.p_vaddr & 4095);
        ph.p_flags = (ph.p_flags & ~PF_X) | PF_R;
        ph.p_align = 4096;
        output.resize(ph.p_offset + ph.p_filesz);
        std::copy_n(elf.bytes.begin() + source, ph.p_filesz, output.begin() + ph.p_offset);
        phdrs.push_back(ph);
    }
    require(!phdrs.empty(), "guest has no LOAD segments");

    std::vector<uint8_t> static_entries(elf.text().sh_size / 4, 0);
    static_entries[0] = 1;
    static_entries[(entry - elf.text().sh_addr) / 4] = 1;
    for (size_t i = 0; i < static_entries.size(); ++i) {
        if (auto t = branch_target(elf.word(i), elf.text().sh_addr + i * 4))
            if (elf.in_text(*t) && !(*t & 3)) static_entries[(*t - elf.text().sh_addr) / 4] = 1;
    }
    analyze_nzcv_liveness(static_entries);
    relax(entry);

    uint64_t off = align_page(output.size());
    phdrs.push_back({PT_LOAD, PF_R | PF_X, off, host_base, host_base, rv.size, rv.size, 4096});
    output.resize(off + rv.size);
    std::memcpy(output.data() + off, rv.code.data(), rv.size);
    uint64_t state_base = host_base + align_page(rv.size);
    off = align_page(output.size());
    output.resize(off);
    phdrs.push_back({PT_LOAD, PF_R | PF_W, off, state_base, state_base, 0, 4096, 4096});
    phdrs.push_back({PT_GNU_STACK, PF_R | PF_W, 0, 0, 0, 0, 0, 16});

    Elf64_Ehdr header{};
    std::memcpy(header.e_ident, ELFMAG, SELFMAG);
    header.e_ident[EI_CLASS] = ELFCLASS64;
    header.e_ident[EI_DATA] = ELFDATA2LSB;
    header.e_ident[EI_VERSION] = EV_CURRENT;
    header.e_type = ET_EXEC;
    header.e_machine = EM_RISCV;
    header.e_version = EV_CURRENT;
    header.e_entry = host_base;
    header.e_ehsize = sizeof(header);
    header.e_phoff = sizeof(header);
    header.e_phentsize = sizeof(Elf64_Phdr);
    header.e_phnum = phdrs.size();
    header.e_flags = EF_RISCV_FLOAT_ABI_DOUBLE | EF_RISCV_RVC;
    require(sizeof(header) + phdrs.size() * sizeof(Elf64_Phdr) <= 4096, "too many ELF segments");
    std::memcpy(output.data(), &header, sizeof(header));
    std::memcpy(output.data() + sizeof(header), phdrs.data(), phdrs.size() * sizeof(Elf64_Phdr));
    std::string temp = path + ".tmp.XXXXXX";
    int fd = mkstemp(temp.data());
    require(fd >= 0, "could not create output file");
    FILE *file = fdopen(fd, "wb");
    bool ok = file && std::fwrite(output.data(), 1, output.size(), file) == output.size() &&
              fchmod(fd, 0755) == 0;
    if (file) ok = std::fclose(file) == 0 && ok;
    else close(fd);
    if (ok && std::rename(temp.c_str(), path.c_str()) == 0) return;
    std::remove(temp.c_str());
    throw std::runtime_error("could not write translated ELF");
}

void Translator::call_runtime(int field, bool pair_return) {
    spill_cache();
    rv.addi(T, state, 0);
    rv.i(0x03, 31, 3, state, field);
    rv.i(0x67, 1, 0, 31, 0);
    reload_cache(false, pair_return);
}

void Translator::spill_cache() {
    if (!use_cache || count_registers) return;
    for (auto reg : cached_guests) {
        if (reg == AOT_UNCACHED) break;
        rv.store(host_register[reg], 3, state, reg * 8);
    }
    rv.store(0, 3, state, AOT_CACHE_LIVE);
}

void Translator::reload_cache(bool integer_return, bool pair_return) {
    if (!use_cache || count_registers) return;
    for (auto reg : cached_guests) {
        if (reg == AOT_UNCACHED) break;
        auto host = host_register[reg];
        const bool callee_saved = host == 8 || host == 9 || (host >= 18 && host <= 27);
        if (integer_return && (reg == 0 || callee_saved)) continue;
        if (pair_return && callee_saved && reg != 0 && reg != 1) continue;
        rv.i(0x03, host, 3, state, reg * 8);
    }
    rv.li(31, 1);
    rv.store(31, 3, state, AOT_CACHE_LIVE);
}

void Translator::slow_instruction(uint32_t w) {
    via_helper = true;
    materialize_if_pending();
    rv.store(nzcv, 3, state, AOT_NZCV);
    rv.li(U, sx(w, 32)); // RV64 C ABI widens 32-bit integer arguments by sign extension.
    rv.li(P, pc + bias);
    call_runtime(AOT_HELPER);
    rv.i(0x03, nzcv, 3, state, AOT_NZCV);
}

void Translator::memory_stubs() {
    for (const auto &stub : memory_plt) {
        if (stub.calls.empty()) continue;
        for (auto call : stub.calls) rv.patch_pair(call, rv.size);
        rv.li(B, stub.got);
        rv.i(0x03, A, 3, B, 0);
        write(16, B);
        write(17, A);
        rv.li(B, AOT_IMPORT_BASE + stub.import);
        auto rebound = rv.branch(1, A, B);
        rv.i(0x03, T, 3, state, offsetof(aot_state, integer_imports));
        rv.li(B, stub.import * 8);
        rv.alu(T, T, B);
        rv.i(0x03, 31, 3, T, 0);
        memory_call();
        rv.i(0x67, 0, 0, 5, 0);
        rv.patch_branch(rebound, rv.size);
        dispatch_calls.push_back(rv.jump()); // original PLT target from the live GOT
    }
}

void Translator::memory_call() {
    read(10, 0);
    read(11, 1);
    read(12, 2);
    rv.i(0x67, 1, 0, 31, 0);
    write(0, 10);
}

void Translator::pie_dispatch(size_t count) {
    auto top = rv.size;
    // Guest text PCs (indirect returns, switch tables, import/GL returns) dominate
    // dispatch traffic; test the translated guest window first so they skip the
    // zero/host/import range checks.
    rv.li(B, bias + first_pc());
    rv.alu(V, A, B, 0, 0x20);
    rv.li(B, count * 4);
    auto not_guest = rv.branch(7, V, B);
    rv.i(0x13, B, 7, V, 3);
    auto misaligned = rv.branch(1, B, 0);
    auto lookup = rv.address(B);
    rv.alu(V, V, B);
    rv.i(0x03, V, 6, V, 0);
    rv.li(B, host_base);
    rv.alu(V, V, B);
    if (hw_aot_lookup) rv.aot_fill(A, V);
    rv.i(0x67, 0, 0, V, 0);

    rv.patch_branch(not_guest, rv.size);
    auto to_host = rv.branch(0, A, 0);
    rv.li(B, host_base);
    auto native = rv.branch(7, A, B);

    rv.li(B, AOT_IMPORT_BASE);
    rv.alu(V, A, B, 0, 0x20);
    rv.li(U, imports);
    auto imports_pc = rv.branch(6, V, U);
    auto out = rv.branch(0, 0, 0);

    rv.patch_branch(native, rv.size);
    auto code_end = rv.address(B);
    auto past_end = rv.branch(7, A, B);
    if (hw_aot_lookup) rv.aot_fill(A, A);
    rv.i(0x67, 0, 0, A, 0);

    rv.patch_branch(imports_pc, rv.size);
    rv.i(0x03, T, 3, state, offsetof(aot_state, integer_imports));
    rv.alu(T, V, T, 6, 0x10); // sh3add: resolved native function for this import
    rv.i(0x03, 31, 3, T, 0);
    auto generic = rv.branch(0, 31, 0);
    rv.i(0x13, T, 7, 31, 1);
    auto libc = rv.branch(0, T, 0);
    memory_call();
    read(A, 30);
    rv.branch(0, 0, 0, top - rv.size);

    rv.patch_branch(libc, rv.size);
    // Spill all cached guest registers before clearing AOT_CACHE_LIVE so signal
    // delivery during blocking libc calls sees an up-to-date guest SP/state;
    // callee-saved slots are still preserved by RV64 libc, so reload_cache(true)
    // skips reloading them on return.
    spill_cache();
    read(10, 0);
    read(11, 1);
    read(12, 2);
    rv.i(0x67, 1, 0, 31, 0);
    write(0, 10);
    reload_cache(true);
    read(A, 30);
    rv.branch(0, 0, 0, top - rv.size);

    rv.patch_branch(generic, rv.size);
    rv.addi(U, V, 0);
    call_runtime(AOT_IMPORT);
    read(A, 30);
    rv.branch(0, 0, 0, top - rv.size);

    rv.patch_branch(to_host, rv.size);
    spill_cache();
    rv.store(nzcv, 3, state, AOT_NZCV);
    rv.i(0x67, 0, 0, 23, 0);

    rv.patch_branch(out, rv.size);
    rv.patch_branch(misaligned, rv.size);
    rv.patch_branch(past_end, rv.size);
    rv.addi(U, A, 0);
    call_runtime(AOT_FAULT, true);
    read(A, 30);
    rv.branch(0, 0, 0, top - rv.size);

    map_offset = rv.size;
    rv.patch_pair(code_end, map_offset);
    rv.patch_pair(lookup, map_offset);
    for (uint32_t offset : map) rv.emit(offset);
}
