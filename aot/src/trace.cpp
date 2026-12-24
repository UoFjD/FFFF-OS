#include "translate.hpp"
#include "capstone.hpp"

#include <cstdio>
#include <iomanip>
#include <iostream>
#include <map>

namespace {
struct Block { uint32_t n = 0; uint64_t guest = 0, offset = 0; };
struct Slice { uint64_t start, end, offset, total; uint32_t n; };
struct Range { uint64_t start, end; };

std::string form(const Disassembler &cs, uint32_t w, uint64_t pc) {
    if (!cs.decode(w, pc)) {
        char hex[32];
        std::snprintf(hex, sizeof(hex), "unknown:0x%08x", w);
        return hex;
    }
    std::string f = cs.insn->mnemonic;
    if (f.rfind("b.", 0) == 0) return "b.cond";
    const auto &a = cs.insn->detail->arm64;
    for (unsigned i = 0; i < a.op_count; ++i) {
        const auto &op = a.operands[i];
        f += i == 0 ? ' ' : ',';
        switch (op.type) {
        case ARM64_OP_REG: {
            const char *ptr = cs_reg_name(cs.handle, op.reg);
            std::string_view name = ptr ? ptr : "";
            if (name == "sp" || name == "wsp") f += "SP";
            else if (name == "fp" || name == "lr") f += 'X';
            else if (!name.empty() && std::string_view("xwsdqhbv").find(name.front()) != std::string_view::npos) {
                f += char(name.front() - 'a' + 'A');
                if (name.front() == 'v') {
                    switch (op.vas) {
                    case ARM64_VAS_16B: f += ".16B"; break;
                    case ARM64_VAS_8B:  f += ".8B"; break;
                    case ARM64_VAS_8H:  f += ".8H"; break;
                    case ARM64_VAS_4H:  f += ".4H"; break;
                    case ARM64_VAS_4S:  f += ".4S"; break;
                    case ARM64_VAS_2S:  f += ".2S"; break;
                    case ARM64_VAS_2D:  f += ".2D"; break;
                    case ARM64_VAS_1D:  f += ".1D"; break;
                    default: break;
                    }
                }
            } else f += 'R';
            break;
        }
        case ARM64_OP_IMM: f += "#imm"; break;
        case ARM64_OP_FP: f += "#fp"; break;
        case ARM64_OP_MEM:
            f += op.mem.index != ARM64_REG_INVALID ? "[X,R]" : op.mem.disp ? "[X,#imm]" : "[X]";
            if (a.writeback) f += '!';
            break;
        default: f += "op"; break;
        }
        if (op.shift.type != ARM64_SFT_INVALID) f += "+sh";
        if (op.ext != ARM64_EXT_INVALID) f += "+ext";
    }
    return f;
}

template<class Fn>
void entries(const std::vector<uint8_t> &data, uint64_t off, unsigned n, Fn fn) {
    for (unsigned i = 0; i < n; ++i, off += 12)
        fn(get<uint32_t>(data, off), get<uint64_t>(data, off + 4));
}
}

void trace_coverage(const Translator &t, const std::string &dir, uint64_t start_ms, uint64_t end_ms) {
    std::vector<Range> ranges;
    uint64_t slide = 0;
    {
        std::ifstream maps(dir + "/maps.txt");
        for (std::string line; std::getline(maps, line);) {
            if (line.find("/bin/arm64/factorio") == std::string::npos) continue;
            unsigned long start, end, offset;
            if (std::sscanf(line.c_str(), "%lx-%lx %*s %lx", &start, &end, &offset) != 3) continue;
            if (!offset) slide = start;
            ranges.push_back({start, end});
        }
    }
    require(slide && !ranges.empty(), "Factorio load bias missing from trace maps");
    auto blocks_data = read_file(dir + "/tbs.bin");
    auto slices_data = read_file(dir + "/spectrum.bin");
    require(get<uint32_t>(blocks_data, 0) == 0x31543641 && get<uint32_t>(blocks_data, 4) == 1 &&
            get<uint32_t>(slices_data, 0) == 0x31533641 && get<uint32_t>(slices_data, 4) == 1,
            "unexpected spectrum trace format");
    std::vector<Block> blocks(1);
    for (uint64_t off = 16; off < blocks_data.size();) {
        auto id = get<uint32_t>(blocks_data, off);
        auto n = get<uint32_t>(blocks_data, off + 4);
        auto pc = get<uint64_t>(blocks_data, off + 8);
        require(n && id < blocks_data.size() / 16 && n <= (blocks_data.size() - off - 16) / 4,
                "invalid TB record");
        if (id >= blocks.size()) blocks.resize(id + 1);
        for (auto r : ranges) {
            if (pc < r.start || pc >= r.end) continue;
            blocks[id] = {n, pc - slide, off + 16};
            break;
        }
        off += 16 + n * 4ull;
    }
    std::map<std::string, uint64_t> expected;
    uint64_t expected_sum = 0;
    {
        std::ifstream csv(dir + "/hot_forms_factorio.csv");
        std::string line;
        require(bool(std::getline(csv, line)) && line == "rank,form,category,count,share_pct,cum_pct",
                "unexpected hot-forms CSV header");
        while (std::getline(csv, line)) {
            auto start = line.find('"');
            require(start != std::string::npos, "invalid hot-forms CSV row");
            auto end = line.find('"', start + 1);
            require(end != std::string::npos, "invalid hot-forms CSV row");
            auto count = line.find(',', end + 2);
            require(count != std::string::npos, "invalid hot-forms CSV row");
            auto value = std::stoull(line.substr(count + 1));
            expected_sum += value;
            require(expected.emplace(line.substr(start + 1, end - start - 1), value).second,
                    "duplicate hot-forms CSV row");
        }
    }
    require(expected_sum != 0, "empty hot-forms CSV");
    std::vector<Slice> slices;
    std::vector<uint64_t> running{0};
    for (uint64_t off = 16; off < slices_data.size();) {
        require(get<uint32_t>(slices_data, off) == 0x314c3641, "invalid spectrum slice");
        Slice s{get<uint64_t>(slices_data, off + 8), get<uint64_t>(slices_data, off + 16),
                off + 32, 0, get<uint32_t>(slices_data, off + 24)};
        entries(slices_data, s.offset, s.n, [&](unsigned id, uint64_t delta) {
            require(id < blocks.size(), "unknown trace TB");
            s.total += delta * blocks[id].n;
        });
        slices.push_back(s);
        running.push_back(running.back() + s.total);
        off = s.offset + s.n * 12ull;
    }

    size_t first = 0, last = 0;
    if (start_ms || end_ms != UINT64_MAX) {
        while (first < slices.size() && slices[first].end / 1000.0 < start_ms) ++first;
        last = first;
        while (last < slices.size() && slices[last].start / 1000.0 <= end_ms) ++last;
        require(running[last] - running[first] == expected_sum, "given window does not match hot-forms CSV");
    } else {
        unsigned windows = 0;
        for (size_t i = 0; i < slices.size(); ++i) {
            auto begin = std::lower_bound(running.begin() + i + 1, running.end(), running[i] + expected_sum);
            auto end = std::upper_bound(begin, running.end(), running[i] + expected_sum);
            if (end == begin) continue;
            first = i;
            last = begin - running.begin();
            windows += end - begin;
        }
        require(windows == 1, "hot-forms CSV does not identify a unique trace window");
    }
    std::vector<uint64_t> counts(blocks.size());
    for (size_t i = first; i < last; ++i)
        entries(slices_data, slices[i].offset, slices[i].n, [&](unsigned id, uint64_t delta) {
            counts[id] += delta;
        });

    Disassembler cs;
    std::map<std::string, uint64_t> observed, missing;
    uint64_t inside = 0, inlined = 0, helper = 0, sites = 0;
    const Elf &elf = t.elf;
    for (size_t id = 0; id < blocks.size(); ++id) {
        if (!counts[id]) continue;
        const auto &b = blocks[id];
        for (unsigned i = 0; i < b.n; ++i) {
            auto addr = b.guest + i * 4;
            auto w = get<uint32_t>(blocks_data, b.offset + i * 4ull);
            auto name = form(cs, w, addr);
            observed[name] += counts[id];
            if (!elf.in_text(addr)) continue;
            size_t idx = (addr - elf.text().sh_addr) / 4;
            require(!(addr & 3) && elf.word(idx) == w, "trace instruction differs from the input ELF");
            ++sites;
            inside += counts[id];
            if (t.supported[idx] == Inline) inlined += counts[id];
            else if (t.supported[idx] == Helper) helper += counts[id];
            else {
                require(t.supported[idx] != Data, "trace executed a word marked $d");
                missing[name] += counts[id];
            }
        }
    }
    require(expected == observed && inside, "trace form counts do not match hot-forms CSV");
    uint64_t supported = inlined + helper;
    std::cout << "Trace slices [" << first << ',' << last << "), " << expected.size()
              << " CSV forms reconciled, " << sites << " TB words checked\n"
              << "Dynamic .text " << supported << '/' << inside << " ("
              << 100.0 * supported / inside << "%), inline " << inlined << " (" << 100.0 * inlined / inside
              << "%), helper " << helper << " (" << 100.0 * helper / inside << "%), outside .text "
              << expected_sum - inside << '\n'
              << "Dynamic whole CSV " << supported << '/' << expected_sum << " ("
              << 100.0 * supported / expected_sum << "%, outside .text counted uncovered)\n";
    std::vector<std::pair<uint64_t, std::string>> ranks;
    for (auto &[name, count] : missing) ranks.emplace_back(count, name);
    std::sort(ranks.rbegin(), ranks.rend());
    for (size_t i = 0; i < std::min<size_t>(8, ranks.size()); ++i)
        std::cout << "Uncovered " << ranks[i].first << ' ' << ranks[i].second << '\n';
}
