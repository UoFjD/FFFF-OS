#include "translate.hpp"
#include "../runtime/mem_zbb.h"

#include <array>
#include <iostream>
#include <map>
#include <sstream>

namespace {
struct GuestSegment {
    Elf64_Phdr header;
    std::vector<uint8_t> bytes;
};

void output(const std::string &path, const void *data, size_t size) {
    std::ofstream f(path, std::ios::binary);
    f.write(static_cast<const char *>(data), size);
    f.close();
    if (!f) throw std::runtime_error("cannot write " + path);
}
template<class Visit>
void profile_edges(const std::string &path, Visit visit) {
    if (path.empty()) return;
    std::ifstream profile(path);
    if (!profile) throw std::runtime_error("cannot open branch profile " + path);
    while (profile >> std::ws && !profile.eof()) {
        uint64_t from, to, hits;
        require(bool(profile >> std::hex >> from >> to >> std::dec >> hits) && hits,
                "expected branch profile rows with two hexadecimal addresses and a positive count");
        visit(from, to, hits);
    }
}
}

void Translator::load_branch_profile(const std::string &path) {
    std::map<uint64_t, std::map<uint64_t, uint64_t>> edges;
    profile_edges(path, [&](uint64_t from, uint64_t to, uint64_t hits) {
        if ((from & 3) || !mapped_pc(from)) return;
        auto index = (from - image_begin) / 4;
        if (!code_words[index] || !indirect(image_words[index])) return;
        auto &count = edges[from][to];
        require(hits <= UINT64_MAX - count, "branch profile count overflow");
        count += hits;
    });
    for (const auto &[from, targets] : edges) {
        uint64_t total = 0;
        std::array<std::pair<uint64_t, uint64_t>, GuardedTargets{}.size()> ranked{};
        for (const auto &[to, hits] : targets) {
            require(hits <= UINT64_MAX - total, "branch profile total overflow");
            total += hits;
            if (!to || (to & 3) || !mapped_pc(to) || !code_words[(to - image_begin) / 4]) continue;
            auto edge = std::pair{hits, to};
            for (auto &rank : ranked)
                if (edge.first > rank.first) std::swap(edge, rank);
        }
        const bool is_return = (image_words[(from - image_begin) / 4] & 0xfffffc1f) == 0xd65f0000;
        GuardedTargets selected{};
        uint64_t covered = 0;
        for (size_t i = 0; i < (is_return ? ranked.size() : 2); ++i) {
            const auto &[hits, to] = ranked[i];
            uint64_t traffic = is_return ? total - covered : total;
            if (hits < std::max<uint64_t>(32, traffic / 8)) break;
            selected[i] = to;
            covered += hits;
        }
        if (covered >= total - total / 4) hot_indirect.emplace(from, selected);
    }
}

void Translator::load_unaligned_profile(const std::string &path) {
    if (path.empty()) return;
    std::ifstream profile(path);
    if (!profile) throw std::runtime_error("cannot open unaligned profile " + path);
    std::string line;
    while (std::getline(profile, line)) {
        auto hash = line.find('#');
        if (hash != std::string::npos) line.resize(hash);
        std::istringstream in(line);
        std::string token;
        if (!(in >> token)) continue;
        size_t pos = 0;
        uint64_t addr = std::stoull(token, &pos, 16);
        require(pos == token.size(), "expected hexadecimal PC in unaligned profile");
        if ((addr & 3) || !mapped_pc(addr)) continue;
        if (code_words[(addr - image_begin) / 4]) unaligned_pcs.insert(addr);
    }
}

void Translator::load_layout_profile(const std::string &path, std::vector<uint8_t> &entries) {
    std::multimap<uint64_t, uint32_t> fp_returns;
    for (const auto &[entry, leaf] : fp_leaves) {
        auto first = (entry - image_begin) / 4;
        entries[first] = entries[first + 1] = 1;
        fp_returns.emplace(leaf.ret, first);
    }
    profile_edges(path, [&](uint64_t from, uint64_t to, uint64_t hits) {
        if (hits < 32 || ((from | to) & 3) || !mapped_pc(from) || !mapped_pc(to)) return;
        uint32_t a = (from - image_begin) / 4, b = (to - image_begin) / 4;
        if (!code_words[a] || !code_words[b]) return;
        if (direct_call(image_words[a]) && branch_target(image_words[a], from) == to)
            for (size_t i = 0; i < memory_plt.size(); ++i)
                if (memory_plt[i].pc == to) memory_calls.emplace(from, i);
        entries[b] = 1;
        auto [first, last] = fp_returns.equal_range(from);
        if (first == last) placement_edges.push_back({a, b, hits});
        // The normal fast return is emitted at the leaf entry. The original
        // body remains separately mapped for interior entries and fallback.
        for (; first != last; ++first)
            placement_edges.push_back({first->second, b, hits});
    });
    if (placement_edges.empty()) return;

    std::vector<uint32_t> owner(code_words.size());
    for (uint32_t first = 0; first < code_words.size();) {
        if (!code_words[first]) { ++first; continue; }
        uint32_t i = first;
        do {
            owner[i] = block_order.size();
            uint32_t word = image_words[i++];
            if (indirect(word) || branch_target(word, image_begin + (i - 1) * 4ull)) break;
        } while (i < code_words.size() && code_words[i] && !entries[i]);
        block_order.push_back({first, i});
        first = i;
    }
    for (auto &edge : placement_edges) {
        edge.from = owner[edge.from];
        edge.to = owner[edge.to];
    }
    std::stable_sort(placement_edges.begin(), placement_edges.end(),
                     [](auto a, auto b) { return a.hits > b.hits; });
}

void Translator::pack_blocks(const std::vector<uint32_t> &sizes) {
    const auto blocks = std::move(block_order);
    constexpr uint32_t capacity = code_page - 4;
    constexpr uint32_t none = UINT32_MAX;
    struct Group {
        uint32_t parent, bytes;
        uint64_t heat = 0;
        std::vector<uint32_t> heads;
    };
    struct Chain { uint32_t parent, tail; };
    std::vector<Group> groups;
    std::vector<Chain> chains;
    std::vector<uint32_t> next(blocks.size(), none);
    groups.reserve(blocks.size());
    chains.reserve(blocks.size());
    for (uint32_t i = 0; i < blocks.size(); ++i) {
        groups.push_back({i, sizes[i], 0, {}});
        chains.push_back({i, i});
    }
    auto root = [](auto &nodes, uint32_t i) {
        while (nodes[i].parent != i) {
            nodes[i].parent = nodes[nodes[i].parent].parent;
            i = nodes[i].parent;
        }
        return i;
    };
    for (auto [from, to, hits] : placement_edges) {
        uint32_t a = root(groups, from), b = root(groups, to);
        auto &left = groups[a];
        auto &right = groups[b];
        left.heat = std::max(left.heat, hits);
        right.heat = std::max(right.heat, hits);
        if (a == b || left.bytes + right.bytes > capacity) continue;
        left.bytes += right.bytes;
        left.heat = std::max(left.heat, right.heat);
        right.parent = a;
    }
    for (auto [from, to, hits] : placement_edges) {
        if (root(groups, from) != root(groups, to)) continue;
        uint32_t a = root(chains, from), b = root(chains, to);
        auto &left = chains[a];
        if (a == b || from != left.tail || to != b) continue;
        next[from] = to;
        left.tail = chains[b].tail;
        chains[b].parent = a;
        ++layout_edges;
    }

    std::vector<uint32_t> hot;
    for (uint32_t i = 0; i < blocks.size(); ++i) {
        auto group = root(groups, i);
        if (group == i && groups[i].heat && groups[i].bytes <= capacity) hot.push_back(i);
        if (groups[group].heat && chains[i].parent == i) groups[group].heads.push_back(i);
    }
    std::stable_sort(hot.begin(), hot.end(), [&](auto a, auto b) { return groups[a].heat > groups[b].heat; });
    block_order.reserve(blocks.size());
    uint32_t used = 4;
    for (auto group : hot) {
        const auto &g = groups[group];
        uint32_t anchor = 0;
        if (used + g.bytes > code_page) {
            last_anchor += code_page;
            anchor = last_anchor;
            used = 0;
        }
        for (uint32_t i : g.heads) {
            for (; i != none; i = next[i]) {
                auto block = blocks[i];
                block.anchor = anchor;
                anchor = 0;
                block_order.push_back(block);
            }
        }
        used += g.bytes;
    }
    hot_blocks = block_order.size();
    for (uint32_t i = 0; i < blocks.size(); ++i)
        if (!groups[i].heat || sizes[i] > capacity) block_order.push_back(blocks[i]);
    require(block_order.size() == blocks.size(), "incomplete basic-block order");
}

void Translator::pie(const std::string &dir, bool diagnostic_mode, bool cache,
                     const std::string &branch_profile, bool eager, const std::string &layout_profile,
                     const std::string &unaligned_profile, bool hw_aot_lookup) {
    require(elf.hdr.e_type == ET_DYN, "expected an AArch64 PIE");
    bias = AOT_GUEST_BASE;
    diagnostic = diagnostic_mode;
    use_cache = cache;
    eager_flags = eager;
    this->hw_aot_lookup = hw_aot_lookup;
    cached_guests.fill(AOT_UNCACHED);
    image_begin = elf.text().sh_addr;
    image_end = elf.text().sh_addr + elf.text().sh_size;
    auto executable = [](const auto &s) {
        return s.sh_type == SHT_PROGBITS && (s.sh_flags & (SHF_ALLOC | SHF_EXECINSTR)) ==
               (SHF_ALLOC | SHF_EXECINSTR) && s.sh_size > 0;
    };
    for (const auto &s : elf.sections) {
        if (!executable(s)) continue;
        require(!((s.sh_addr | s.sh_size) & 3), "unaligned executable section");
        image_begin = std::min(image_begin, s.sh_addr);
        image_end = std::max(image_end, s.sh_addr + s.sh_size);
    }
    require(image_end < AOT_IMPORT_BASE - bias, "guest code exceeds the image window");
    image_words.resize((image_end - image_begin) / 4);
    code_words.resize(image_words.size());
    for (size_t i = 0; i < elf.sections.size(); ++i) {
        const auto &s = elf.sections[i];
        if (!executable(s)) continue;
        auto first = (s.sh_addr - image_begin) / 4;
        auto mask = elf.code_words(i);
        std::copy(mask.begin(), mask.end(), code_words.begin() + first);
        std::memcpy(image_words.data() + first, elf.bytes.data() + s.sh_offset, s.sh_size);
    }
    load_branch_profile(branch_profile);
    load_unaligned_profile(unaligned_profile);
    uint64_t main = 0;
    std::vector<uint8_t> pointer_targets(code_words.size()), entries(code_words.size());
    std::vector<uint8_t> func_starts(code_words.size()), addr_taken(code_words.size());
    elf.symbols([&](const auto &sym, const auto &strings) {
        if (!mapped_pc(sym.st_value) || sym.st_shndx >= elf.sections.size() ||
            !executable(elf.sections[sym.st_shndx])) return;
        auto name = elf.string(strings, sym.st_name);
        if (ELF64_ST_TYPE(sym.st_info) != STT_FUNC || (sym.st_value & 3)) return;
        if (name == "main") main = sym.st_value;
        auto idx = (sym.st_value - image_begin) / 4;
        entries[idx] = pointer_targets[idx] = func_starts[idx] = code_words[idx];
    });
    require(main && !(main & 3), "PIE needs a defined main function");
    addr_taken[(main - image_begin) / 4] = 1;
    size_t unwind_entries = 0;
    elf.unwind_starts([&](uint64_t addr) {
        if ((addr & 3) || !mapped_pc(addr)) return;
        auto idx = (addr - image_begin) / 4;
        if (code_words[idx]) {
            ++unwind_entries;
            entries[idx] = 1;
        }
    });

    std::vector<GuestSegment> loads;
    aot_image image{};
    image.lo = bias + image_begin;
    image.count = code_words.size();
    image.main = bias + main;
    for (const auto &ph : elf.segments) {
        if (ph.p_type == PT_LOAD && ph.p_memsz) {
            require(ph.p_vaddr < AOT_IMPORT_BASE - bias && ph.p_memsz <= AOT_IMPORT_BASE - bias - ph.p_vaddr &&
                    ph.p_filesz <= ph.p_memsz && ph.p_offset <= elf.bytes.size() &&
                    ph.p_filesz <= elf.bytes.size() - ph.p_offset, "invalid PIE LOAD segment");
            loads.push_back({ph, std::vector<uint8_t>(ph.p_memsz)});
            std::copy_n(elf.bytes.begin() + ph.p_offset, ph.p_filesz, loads.back().bytes.begin());
            if (!ph.p_offset) image.phdr = bias + ph.p_vaddr + elf.hdr.e_phoff;
        } else if (ph.p_type == PT_TLS) {
            image.tls_addr = bias + ph.p_vaddr;
            image.tls_init = ph.p_filesz;
            image.tls_size = ph.p_memsz;
            image.tls_align = ph.p_align;
        }
    }
    image.phnum = elf.hdr.e_phnum;
    require(!loads.empty() && image.phdr, "PIE program headers are not mapped");
    for (const auto &s : elf.sections) {
        if (!(s.sh_flags & SHF_ALLOC)) continue;
        if (elf.name(s) == ".init") image.init = bias + s.sh_addr;
        else if (elf.name(s) == ".fini") image.fini = bias + s.sh_addr;
        else if (s.sh_type == SHT_INIT_ARRAY) {
            image.init_array = bias + s.sh_addr;
            image.init_count = s.sh_size / 8;
        } else if (s.sh_type == SHT_FINI_ARRAY) {
            image.fini_array = bias + s.sh_addr;
            image.fini_count = s.sh_size / 8;
        }
    }

    auto patch = [&](uint64_t slot, uint64_t value) {
        for (auto &load : loads) {
            if (!(load.header.p_flags & PF_W) || !contains(load.header.p_vaddr, load.bytes.size(), slot)) continue;
            auto off = slot - load.header.p_vaddr;
            if (load.bytes.size() - off < sizeof(value)) break;
            std::memcpy(load.bytes.data() + off, &value, sizeof(value));
            return;
        }
        throw std::runtime_error("relocation target is outside guest writable LOAD segments");
    };

    std::map<uint64_t, size_t> memory_slots;
    std::map<std::string_view, size_t> funcs;
    std::vector<std::pair<uint64_t, std::string_view>> names;
    std::vector<Elf64_Rela> relatives;
    for (const auto &s : elf.sections) {
        if (!(s.sh_flags & SHF_ALLOC)) continue;
        require(s.sh_type != SHT_REL && s.sh_type != SHT_RELR, "PIE requires RELA relocations");
        if (s.sh_type != SHT_RELA) continue;
        require(s.sh_entsize == sizeof(Elf64_Rela) && s.sh_link < elf.sections.size(), "invalid PIE RELA section");
        const auto &syms = elf.sections[s.sh_link];
        require(syms.sh_type == SHT_DYNSYM && syms.sh_link < elf.sections.size(), "invalid PIE dynamic symbols");
        for (uint64_t i = 0; i + sizeof(Elf64_Rela) <= s.sh_size; i += sizeof(Elf64_Rela)) {
            auto r = get<Elf64_Rela>(elf.bytes, s.sh_offset + i);
            auto type = ELF64_R_TYPE(r.r_info);
            if (type == R_AARCH64_RELATIVE) {
                relatives.push_back(r);
                continue;
            }
            require(type == R_AARCH64_ABS64 || type == R_AARCH64_GLOB_DAT || type == R_AARCH64_JUMP_SLOT,
                    "unsupported AArch64 dynamic relocation");
            auto sym_off = ELF64_R_SYM(r.r_info) * sizeof(Elf64_Sym);
            require(sym_off + sizeof(Elf64_Sym) <= syms.sh_size, "relocation symbol outside .dynsym");
            auto sym = get<Elf64_Sym>(elf.bytes, syms.sh_offset + sym_off);
            auto name = elf.string(elf.sections[syms.sh_link], sym.st_name);
            require(sym.st_shndx == SHN_UNDEF && !r.r_addend && !name.empty(), "unsupported dynamic symbol reference");
            bool data = ELF64_ST_TYPE(sym.st_info) == STT_OBJECT;
            if (data) {
                names.emplace_back(bias + r.r_offset, name);
                patch(r.r_offset, 0);
            } else {
                auto [id, fresh] = funcs.emplace(name, names.size());
                if (fresh) names.emplace_back(0, name);
                patch(r.r_offset, AOT_IMPORT_BASE + id->second);
                if (type == R_AARCH64_JUMP_SLOT) {
#define MEMORY_NAME(fn) #fn,
                    constexpr std::string_view primitives[] = { AOT_MEMORY_FUNCTIONS(MEMORY_NAME) };
#undef MEMORY_NAME
                    if (std::find(std::begin(primitives), std::end(primitives), name) != std::end(primitives))
                        memory_slots.emplace(r.r_offset, id->second);
                }
            }
        }
    }
    image.import_count = imports = names.size();
    // Match the complete PLT operation, including the GOT address materialized in X16.
    for (const auto &s : elf.sections) {
        if (elf.name(s) != ".plt" || !executable(s)) continue;
        for (uint64_t at = s.sh_addr; at + 16 <= s.sh_addr + s.sh_size; at += 4) {
            const auto *w = &image_words[(at - image_begin) / 4];
            if ((w[0] & 0x9f00001f) != 0x90000010 || (w[1] & 0xffc003ff) != 0xf9400211 ||
                (w[2] & 0xffc003ff) != 0x91000210 || w[3] != 0xd61f0220) continue;
            auto offset = bits(w[2], 10, 12);
            if (offset != 8 * bits(w[1], 10, 12)) continue;
            uint64_t slot = pc_address(w[0], at) + offset;
            auto import = memory_slots.find(slot);
            if (import != memory_slots.end()) memory_plt.push_back({at, bias + slot, import->second, {}});
        }
    }

    for (const auto &r : relatives) {
        uint64_t addr = r.r_addend;
        if (mapped_pc(addr) && !(addr & 3)) {
            auto idx = (addr - image_begin) / 4;
            entries[idx] = pointer_targets[idx] = addr_taken[idx] = code_words[idx];
        }
    }
    if (image.init && mapped_pc(image.init - bias) && !((image.init - bias) & 3))
        addr_taken[(image.init - bias - image_begin) / 4] = 1;
    if (image.fini && mapped_pc(image.fini - bias) && !((image.fini - bias) & 3))
        addr_taken[(image.fini - bias - image_begin) / 4] = 1;
    for (size_t i = 0; i < image_words.size(); ++i) {
        if (!code_words[i]) continue;
        if (auto target = branch_target(image_words[i], image_begin + i * 4))
            if (mapped_pc(*target)) entries[(*target - image_begin) / 4] = 1;
    }
    // Keep PC-relative references to named functions identical to relocated
    // pointers. Data pages and switch-table code bases keep guest addresses.
    fixed_addresses.resize(image_words.size());
    auto function_address = [&](uint64_t addr) {
        return mapped_pc(addr) && !(addr & 3) && pointer_targets[(addr - image_begin) / 4];
    };
    for (size_t i = 0; i < image_words.size(); ++i) {
        uint32_t w = image_words[i];
        if (!code_words[i] || !pcrel(w)) continue;
        auto addr = pc_address(w, image_begin + i * 4);
        if (!(w >> 31)) {
            if (mapped_pc(addr) && !(addr & 3)) addr_taken[(addr - image_begin) / 4] = 1;
            if (function_address(addr)) fixed_addresses[i] = addr;
        } else {
            const unsigned base_reg = bits(w, 0, 5);
            if (base_reg != 31 && addr + 4096 > image_begin && addr < image_end) {
                // Scan forward within the same function for scheduled/reused ADRP+ADD
                // code-address constructions so indirect-call targets stay marked addr_taken.
                const size_t scan_end = std::min(image_words.size(), i + 65);
                for (size_t j = i + 1; j < scan_end && code_words[j]; ++j) {
                    if (func_starts[j]) break;
                    const uint32_t w2 = image_words[j];
                    if ((w2 & 0xffc00000) == 0x91000000 && bits(w2, 5, 5) == base_reg &&
                        bits(w2, 0, 5) != 31) {
                        const uint64_t target = addr + bits(w2, 10, 12);
                        if (mapped_pc(target) && !(target & 3))
                            addr_taken[(target - image_begin) / 4] = 1;
                    }
                    if (pcrel(w2) && (w2 >> 31) && bits(w2, 0, 5) == base_reg) break;
                }
            }
            if (i + 1 < image_words.size() && code_words[i + 1] && !entries[i + 1]) {
                uint32_t add = image_words[i + 1];
                if ((add & 0xffc00000) != 0x91000000 || bits(add, 5, 5) != base_reg ||
                    base_reg == 31 || bits(add, 0, 5) == 31) continue;
                addr += bits(add, 10, 12);
                if (mapped_pc(addr) && !(addr & 3)) addr_taken[(addr - image_begin) / 4] = 1;
                if (function_address(addr)) fixed_addresses[i + 1] = addr;
            }
        }
    }

    for (const auto &[_, targets] : hot_indirect)
        for (const auto to : targets)
            if (to) entries[(to - image_begin) / 4] = addr_taken[(to - image_begin) / 4] = 1;
    select_fp_leaves();
    if (!layout_profile.empty()) load_layout_profile(layout_profile, entries);
    analyze_nzcv_liveness(entries, addr_taken, func_starts);
    select_fp_runs(entries);
    relax(main);
    image.hot_bytes = hot_bytes;
    image.map_offset = map_offset;
    image.rx_size = rv.size;
    size_t code_relocs = 0;
    for (const auto &r : relatives) {
        uint64_t value = bias + r.r_addend;
        if (mapped_pc(r.r_addend) && !(r.r_addend & 3)) {
            auto idx = (r.r_addend - image_begin) / 4;
            if (code_words[idx]) {
                value = host_base + map[idx];
                ++code_relocs;
            }
        }
        patch(r.r_offset, value);
    }

    output(dir + "/pie-code.bin", rv.code.data(), rv.size);
    output(dir + "/pie-info.bin", &image, sizeof(image));
    output(dir + "/pie-fp-signals.bin", fp_signal_ranges.data(),
           fp_signal_ranges.size() * sizeof(aot_fp_signal_range));

    // Emit self-describing binary metadata (pie-meta.bin) and 4 KiB page-prefixed
    // guest segment images (guestN.page.bin) for native FFFF-OS Sv39 demand paging.
    struct PieMetaHeader {
        uint8_t  magic[8];
        uint32_t version;
        uint32_t header_bytes;
        aot_image image;
        uint8_t  cached_gprs[AOT_CACHE_SLOTS];
        uint8_t  pad0[2];
        uint64_t fp_signal_count;
        uint32_t fp_signal_nan[2];
        uint64_t code_base;
        uint64_t guest_base;
        uint32_t load_count;
        uint32_t import_count;
        uint32_t loads_offset;
        uint32_t imports_offset;
        uint32_t strings_offset;
        uint32_t strings_bytes;
    };
    struct PieMetaLoad {
        uint64_t vaddr;
        uint64_t page_vaddr;
        uint64_t filesz;
        uint64_t memsz;
        uint64_t page_file_bytes;
        uint32_t page_offset;
        uint32_t flags;
    };
    struct PieMetaImport {
        uint64_t slot;
        uint32_t name_off;
        uint32_t name_len;
    };
    static_assert(sizeof(PieMetaHeader) == 240, "PieMetaHeader layout changed");
    static_assert(sizeof(PieMetaLoad) == 48, "PieMetaLoad layout changed");
    static_assert(sizeof(PieMetaImport) == 16, "PieMetaImport layout changed");

    std::vector<PieMetaLoad> meta_loads;
    meta_loads.reserve(loads.size());
    std::vector<std::pair<uint64_t, uint64_t>> page_ranges;
    for (size_t i = 0; i < loads.size(); ++i) {
        const uint64_t vaddr = bias + loads[i].header.p_vaddr;
        const uint32_t page_off = static_cast<uint32_t>(vaddr & 0xfffULL);
        const uint64_t page_vaddr = vaddr & ~0xfffULL;
        const uint64_t span_bytes = static_cast<uint64_t>(page_off) + loads[i].bytes.size();
        const uint64_t page_end = (page_vaddr + span_bytes + 0xfffULL) & ~0xfffULL;
        for (const auto &[lo, hi] : page_ranges) {
            require(page_end <= lo || page_vaddr >= hi,
                    "guest LOAD segments share a 4 KiB page");
        }
        page_ranges.emplace_back(page_vaddr, page_end);

        // Trim trailing all-zero pages beyond initialized data so BSS stays demand-zeroed.
        size_t init_end = loads[i].header.p_filesz;
        for (size_t k = loads[i].bytes.size(); k > init_end; --k) {
            if (loads[i].bytes[k - 1] != 0) {
                init_end = k;
                break;
            }
        }
        std::vector<uint8_t> aligned(page_off + init_end, 0);
        std::copy_n(loads[i].bytes.begin(), init_end, aligned.begin() + page_off);
        output(dir + "/guest" + std::to_string(i) + ".page.bin", aligned.data(), aligned.size());

        meta_loads.push_back(PieMetaLoad{
            vaddr,
            page_vaddr,
            loads[i].header.p_filesz,
            loads[i].header.p_memsz,
            aligned.size(),
            page_off,
            loads[i].header.p_flags,
        });
    }

    std::vector<PieMetaImport> meta_imports;
    meta_imports.reserve(names.size());
    std::string meta_strings;
    for (size_t i = 0; i < names.size(); ++i) {
        require(names[i].second.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_") ==
                std::string_view::npos, "bad dynamic symbol name");
        const uint32_t off = static_cast<uint32_t>(meta_strings.size());
        const uint32_t len = static_cast<uint32_t>(names[i].second.size());
        meta_imports.push_back(PieMetaImport{names[i].first, off, len});
        meta_strings.append(names[i].second.data(), names[i].second.size());
        meta_strings.push_back('\0');
    }

    PieMetaHeader meta_hdr{};
    std::memcpy(meta_hdr.magic, "AOTMETA1", 8);
    meta_hdr.version = 1;
    meta_hdr.header_bytes = sizeof(PieMetaHeader);
    meta_hdr.image = image;
    std::copy(cached_guests.begin(), cached_guests.end(), meta_hdr.cached_gprs);
    meta_hdr.fp_signal_count = fp_signal_ranges.size();
    meta_hdr.fp_signal_nan[0] = fp_signal_nan[0];
    meta_hdr.fp_signal_nan[1] = fp_signal_nan[1];
    meta_hdr.code_base = host_base;
    meta_hdr.guest_base = bias;
    meta_hdr.load_count = static_cast<uint32_t>(meta_loads.size());
    meta_hdr.import_count = static_cast<uint32_t>(meta_imports.size());
    meta_hdr.loads_offset = sizeof(PieMetaHeader);
    meta_hdr.imports_offset = meta_hdr.loads_offset + static_cast<uint32_t>(meta_loads.size() * sizeof(PieMetaLoad));
    meta_hdr.strings_offset = meta_hdr.imports_offset + static_cast<uint32_t>(meta_imports.size() * sizeof(PieMetaImport));
    meta_hdr.strings_bytes = static_cast<uint32_t>(meta_strings.size());

    std::vector<uint8_t> meta_blob(meta_hdr.strings_offset + meta_hdr.strings_bytes, 0);
    std::memcpy(meta_blob.data(), &meta_hdr, sizeof(meta_hdr));
    if (!meta_loads.empty())
        std::memcpy(meta_blob.data() + meta_hdr.loads_offset, meta_loads.data(), meta_loads.size() * sizeof(PieMetaLoad));
    if (!meta_imports.empty())
        std::memcpy(meta_blob.data() + meta_hdr.imports_offset, meta_imports.data(), meta_imports.size() * sizeof(PieMetaImport));
    if (!meta_strings.empty())
        std::memcpy(meta_blob.data() + meta_hdr.strings_offset, meta_strings.data(), meta_strings.size());
    output(dir + "/pie-meta.bin", meta_blob.data(), meta_blob.size());

    std::ofstream as(dir + "/pie-image.S"), ld(dir + "/pie-image.ld");
    as << ".section .rodata\n.balign 8\n.globl aot_image\naot_image:\n.incbin \"pie-info.bin\"\n"
          ".globl aot_imports\naot_imports:\n";
    for (size_t i = 0; i < names.size(); ++i)
        as << ".quad " << names[i].first << ", .Limport" << i << '\n';
    for (size_t i = 0; i < names.size(); ++i) {
        require(names[i].second.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_") ==
                std::string_view::npos, "bad dynamic symbol name");
        as << ".Limport" << i << ": .asciz \"" << names[i].second << "\"\n";
    }
    as << ".balign 8\n.globl aot_fp_signal_count\naot_fp_signal_count: .quad "
       << fp_signal_ranges.size() << '\n'
       << ".globl aot_fp_signal_nan\naot_fp_signal_nan: .long "
       << fp_signal_nan[0] << ", " << fp_signal_nan[1] << '\n'
       << ".globl aot_fp_signals\naot_fp_signals:\n.incbin \"pie-fp-signals.bin\"\n"
       << ".globl aot_cached_gprs\naot_cached_gprs:\n";
    for (auto reg : cached_guests) as << ".byte " << unsigned(reg) << '\n';
    ld << "SECTIONS {\n";
    for (size_t i = 0; i < loads.size(); ++i) {
        auto name = ".guest" + std::to_string(i);
        output(dir + "/" + name + ".bin", loads[i].bytes.data(), loads[i].bytes.size());
        as << ".section " << name << ", \"a" << (loads[i].header.p_flags & PF_W ? "w" : "")
           << "\"\n.incbin \"" << name << ".bin\"\n";
        ld << name << " 0x" << std::hex << bias + loads[i].header.p_vaddr << " : { *(" << name << ") }\n";
    }
    as << ".section .aot_code,\"ax\"\n.globl aot_code\naot_code:\n.incbin \"pie-code.bin\"\n"
          ".section .note.GNU-stack,\"\",@progbits\n";
    ld << ".aot_code 0x" << std::hex << host_base << " : ALIGN(0x200000) { *(.aot_code) }\n} INSERT AFTER .bss;\n";
    as.close();
    ld.close();
    require(bool(as) && bool(ld), "could not write PIE link inputs");
    std::cout << "PIE " << image.rx_size << " bytes of RV64 code and PC map, " << code_relocs
              << " code relocations, " << names.size() << " import entries, "
              << missing << " untranslated instruction sites\n";
    if (use_cache) {
        std::cout << "Register cache";
        for (auto reg : cached_guests) {
            if (reg == AOT_UNCACHED) break;
            std::cout << " x" << unsigned(reg);
        }
        std::cout << "; DWARF unwind entry hints " << unwind_entries << '\n';
    }
    if (!branch_profile.empty()) {
        size_t extra = 0;
        for (const auto &site : hot_indirect)
            extra += std::count_if(site.second.begin() + 1, site.second.end(), [](auto pc) { return pc != 0; });
        std::cout << "Profiled indirect branches " << hot_indirect.size() << '\n'
                  << "Profiled extra targets " << extra << '\n';
    }
    if (!layout_profile.empty()) std::cout << "Profiled layout edges " << layout_edges << '\n';
    std::cout << "Cached FP runs " << fp_run_fallbacks.size() << '\n';
    std::cout << "Locally dead NZCV sites " << eliminated_local_flags << '\n';
    if (edge_flag_stubs) std::cout << "Deferred flag edge stubs " << edge_flag_stubs << '\n';
    if (eliminated_v_zeros) std::cout << "Elided V upper-zero sites " << eliminated_v_zeros << '\n';
    if (!unaligned_profile.empty()) std::cout << "Profiled unaligned memory sites " << unaligned_pcs.size() << '\n';
    if (!fp_leaves.empty()) {
        auto loops = std::count_if(fp_leaves.begin(), fp_leaves.end(),
                                   [](const auto &item) { return item.second.loop.has_value(); });
        auto firs = std::count_if(fp_leaves.begin(), fp_leaves.end(),
                                  [](const auto &item) { return item.second.rolling_fir; });
        std::cout << "Profiled FP leaves " << fp_leaves.size() << '\n'
                  << "Profiled FP loops " << loops << '\n'
                  << "Profiled rolling stereo FIR loops " << firs << '\n';
    }
    if (!memory_calls.empty()) std::cout << "Guarded direct memory call sites " << memory_calls.size() << '\n';
    if (last_anchor) std::cout << "Hot code packed into " << last_anchor / code_page + 1 << " pages\n";
    if (hw_aot_lookup)
        std::cout << "Hardware AOT lookup enabled at " << aot_lookup_sites << " indirect jump sites\n";
}
