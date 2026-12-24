#include "a64.hpp"
#include "capstone.hpp"

#include <array>
#include <iomanip>
#include <iostream>

namespace {
struct Address {
    enum Kind { unknown, page, exact, table_value, jump_target } kind = unknown;
    uint64_t value = 0, producer = 0, code = 0;
    unsigned bytes = 0, shift = 0;
    bool sign = false;
};

int xreg(unsigned r) {
    if (r >= ARM64_REG_X0 && r <= ARM64_REG_X28) return r - ARM64_REG_X0;
    if (r >= ARM64_REG_W0 && r <= ARM64_REG_W30) return r - ARM64_REG_W0;
    if (r == ARM64_REG_FP) return 29;
    if (r == ARM64_REG_LR) return 30;
    return -1;
}

bool wide(unsigned r) {
    return (r >= ARM64_REG_X0 && r <= ARM64_REG_X28) || r == ARM64_REG_FP || r == ARM64_REG_LR;
}

unsigned table_load(unsigned id, const cs_arm64 &a) {
    switch (id) {
    case ARM64_INS_LDRB: case ARM64_INS_LDRSB: return 1;
    case ARM64_INS_LDRH: case ARM64_INS_LDRSH: return 2;
    case ARM64_INS_LDRSW: return 4;
    case ARM64_INS_LDR: return a.operands[0].type == ARM64_OP_REG &&
        a.operands[0].reg >= ARM64_REG_W0 && a.operands[0].reg <= ARM64_REG_W30 ? 4 : 0;
    default: return 0;
    }
}

bool valid_table(const Elf &elf, const Address &v) {
    auto s = elf.at(v.value);
    if (!s || elf.name(*s).substr(0, 7) != ".rodata" ||
        s->sh_size - (v.value - s->sh_addr) < 2 * v.bytes) return false;
    auto off = s->sh_offset + v.value - s->sh_addr;
    for (unsigned i = 0; i < 2; ++i) {
        uint64_t raw = v.bytes == 1 ? get<uint8_t>(elf.bytes, off) :
                       v.bytes == 2 ? get<uint16_t>(elf.bytes, off) : get<uint32_t>(elf.bytes, off);
        uint64_t delta = v.sign ? sx(raw, v.bytes * 8) : raw;
        uint64_t dest = v.code + (delta << v.shift);
        if ((dest & 3) || !elf.in_text(dest)) return false;
        off += v.bytes;
    }
    return true;
}

std::ofstream report(const std::string &prefix, const char *suffix, const char *header) {
    std::ofstream out;
    if (!prefix.empty()) {
        out.open(prefix + suffix);
        if (!out) throw std::runtime_error("cannot write " + prefix + suffix);
        out << header << '\n' << std::hex;
    }
    return out;
}
}

void analyze(const Elf &elf, const std::string &prefix) {
    const auto &text = elf.text();
    auto end = text.sh_addr + text.sh_size;
    std::vector<uint8_t> joins(text.sh_size / 4), resolved(text.sh_size / 4);
    auto mark = [&](uint64_t target) {
        if (!(target & 3) && elf.in_text(target)) joins[(target - text.sh_addr) / 4] = 1;
    };
    auto func = report(prefix, ".functions.tsv", "start\tend\tsection\tname");
    auto rela = report(prefix, ".relatives.tsv", "slot\taddend\tsection");
    auto refs = report(prefix, ".pc-relative.tsv", "producer\tuse\ttarget\tsection");
    auto tables = report(prefix, ".switches.tsv", "br\ttable\tcode_base\tentry_bytes\tscale_log2\tsigned");
    auto category = [&](uint64_t addr) -> std::string_view {
        auto s = elf.at(addr);
        return s ? elf.name(*s) : "(unmapped)";
    };
    uint64_t fn_all = 0, fn_text = 0, covered = 0, text_end = text.sh_addr;
    std::vector<std::pair<uint64_t, uint64_t>> bounds;
    elf.symbols([&](const auto &sym, const auto &strings) {
        if (ELF64_ST_TYPE(sym.st_info) != STT_FUNC || sym.st_shndx == SHN_UNDEF) return;
        ++fn_all;
        if (func.is_open())
            func << sym.st_value << '\t' << sym.st_value + sym.st_size << '\t'
                 << (sym.st_shndx < elf.sections.size() ? elf.name(elf.sections[sym.st_shndx]) : "(special)")
                 << '\t' << elf.string(strings, sym.st_name) << '\n';
        if (sym.st_shndx != elf.text_id || !elf.in_text(sym.st_value)) return;
        ++fn_text;
        mark(sym.st_value);
        if (sym.st_size) bounds.emplace_back(sym.st_value, sym.st_value + std::min(sym.st_size, end - sym.st_value));
    });
    std::sort(bounds.begin(), bounds.end());
    for (auto [lo, hi] : bounds) {
        if (hi > text_end) covered += hi - std::max(lo, text_end);
        text_end = std::max(hi, text_end);
    }
    uint64_t reloc_text = 0, reloc_code = 0, reloc_data = 0, reloc_unknown = 0;
    for (auto &s : elf.sections) {
        if (s.sh_type != SHT_RELA) continue;
        require(s.sh_entsize == sizeof(Elf64_Rela), "invalid RELA records");
        for (uint64_t i = 0; i + sizeof(Elf64_Rela) <= s.sh_size; i += sizeof(Elf64_Rela)) {
            auto r = get<Elf64_Rela>(elf.bytes, s.sh_offset + i);
            if (ELF64_R_TYPE(r.r_info) != R_AARCH64_RELATIVE) continue;
            const auto *dest = elf.at(r.r_addend);
            if (!dest) ++reloc_unknown;
            else if (elf.in_text(r.r_addend)) {
                ++reloc_text;
                mark(r.r_addend);
            } else if (dest->sh_flags & SHF_EXECINSTR) ++reloc_code;
            else ++reloc_data;
            if (rela.is_open()) rela << r.r_offset << '\t' << uint64_t(r.r_addend) << '\t'
                                    << category(r.r_addend) << '\n';
        }
    }

    uint64_t adrs = 0, pages = 0, br = 0, blr = 0, switches = 0, svc = 0, invalid = 0;
    std::array<uint64_t, 3> adr_refs{}, page_refs{};
    for (size_t i = 0; i < joins.size(); ++i) {
        uint64_t pc = text.sh_addr + i * 4;
        auto w = elf.word(i);
        if (auto target = branch_target(w, pc)) mark(*target);
        if (pcrel(w) && !(w >> 31)) mark(pc_address(w, pc));
    }

    Disassembler cs;
    std::array<Address, 31> reg{};
    auto ref = [&](uint64_t producer, uint64_t use, uint64_t target, bool page) {
        auto dest = elf.at(target);
        unsigned type = !dest ? 2 : !(dest->sh_flags & SHF_EXECINSTR);
        if (page) {
            resolved[(producer - text.sh_addr) / 4] |= 1u << type;
            ++page_refs[type];
        } else ++adr_refs[type];
        if (refs.is_open()) refs << producer << '\t' << use << '\t' << target << '\t' << category(target) << '\n';
    };
    auto get_reg = [&](unsigned r) { int i = xreg(r); return i >= 0 ? reg[i] : Address{}; };
    for (size_t i = 0; i < joins.size(); ++i) {
        uint64_t pc = text.sh_addr + i * 4;
        auto w = elf.word(i);
        if (joins[i]) reg.fill({});
        if (pcrel(w)) {
            bool page = w >> 31;
            auto target = pc_address(w, pc);
            if (page) ++pages;
            else {
                ++adrs;
                ref(pc, pc, target, false);
            }
            if (bits(w, 0, 5) != 31)
                reg[bits(w, 0, 5)] = {page ? Address::page : Address::exact, target, pc};
            continue;
        }
        if ((w & 0xffe0001f) == 0xd4000001) ++svc;
        if (indirect(w)) {
            if ((w & 0xfffffc1f) == 0xd61f0000) {
                ++br;
                unsigned n = bits(w, 5, 5);
                if (n < 31 && reg[n].kind == Address::jump_target && valid_table(elf, reg[n])) {
                    ++switches;
                    const auto &v = reg[n];
                    if (tables.is_open()) tables << pc << '\t' << v.value << '\t' << v.code << '\t'
                                                 << v.bytes << '\t' << v.shift << '\t' << v.sign << '\n';
                }
                reg.fill({});
            } else if ((w & 0xfffffc1f) == 0xd63f0000) {
                ++blr;
                for (int r = 0; r < 19; ++r) reg[r] = {};
                reg[30] = {};
            } else reg.fill({});
            continue;
        }
        if (direct_jump(w)) {
            reg.fill({});
            continue;
        }
        if (direct_call(w)) {
            for (int r = 0; r < 19; ++r) reg[r] = {};
            reg[30] = {};
            continue;
        }
        if (!cs.decode(w, pc)) {
            ++invalid;
            reg.fill({});
            continue;
        }
        const auto &a = cs.insn->detail->arm64;
        const auto &op = a.operands;
        int dest = a.op_count && op[0].type == ARM64_OP_REG ? xreg(op[0].reg) : -1;
        Address result{};
        if (dest >= 0 && wide(op[0].reg) && cs.insn->id == ARM64_INS_ADD &&
            a.op_count == 3 && op[1].type == ARM64_OP_REG) {
            auto base = get_reg(op[1].reg);
            if (op[2].type == ARM64_OP_IMM && (base.kind == Address::page || base.kind == Address::exact)) {
                result = base;
                result.value += uint64_t(op[2].imm) << op[2].shift.value;
                result.kind = Address::exact;
                if (base.kind == Address::page) ref(base.producer, pc, result.value, true);
            } else if (op[2].type == ARM64_OP_REG) {
                auto delta = get_reg(op[2].reg);
                if (base.kind == Address::exact && elf.in_text(base.value) &&
                    delta.kind == Address::table_value &&
                    (op[2].shift.type == ARM64_SFT_INVALID || op[2].shift.type == ARM64_SFT_LSL) &&
                    op[2].shift.value <= 4) {
                    result = delta;
                    result.kind = Address::jump_target;
                    result.code = base.value;
                    result.shift = op[2].shift.value;
                    result.sign |= result.bytes == 4 && op[2].ext == ARM64_EXT_SXTW;
                }
            }
        } else if (dest >= 0 && wide(op[0].reg) && cs.insn->id == ARM64_INS_MOV &&
                   a.op_count == 2 && op[1].type == ARM64_OP_REG) {
            result = get_reg(op[1].reg);
        }
        for (unsigned j = 0; j < a.op_count; ++j) {
            if (op[j].type != ARM64_OP_MEM) continue;
            const auto &mem = op[j].mem;
            auto base = get_reg(mem.base);
            if (base.kind != Address::page && base.kind != Address::exact) continue;
            uint64_t address = base.value + mem.disp;
            if (mem.index == ARM64_REG_INVALID) {
                if (base.kind == Address::page) ref(base.producer, pc, address, true);
            } else {
                unsigned width = table_load(cs.insn->id, a);
                auto section = elf.at(address);
                if (dest >= 0 && width && section && elf.name(*section).substr(0, 7) == ".rodata" &&
                    op[j].shift.value == static_cast<unsigned>(__builtin_ctz(width))) {
                    result = {Address::table_value, address, base.producer, 0, width, 0,
                              cs.insn->id != ARM64_INS_LDR && cs.insn->id != ARM64_INS_LDRB &&
                              cs.insn->id != ARM64_INS_LDRH};
                }
            }
        }
        cs_regs rd{}, wr{};
        uint8_t nread = 0, nwrite = 0;
        if (cs_regs_access(cs.handle, cs.insn, rd, &nread, wr, &nwrite) != CS_ERR_OK) reg.fill({});
        else for (unsigned j = 0; j < nwrite; ++j) {
            int r = xreg(wr[j]);
            if (r >= 0) reg[r] = {};
        }
        if (dest >= 0 && result.kind != Address::unknown) reg[dest] = result;
    }

    for (auto *out : {&func, &rela, &refs, &tables}) {
        if (!out->is_open()) continue;
        out->close();
        require(bool(*out), "could not write analysis report");
    }
    auto pages_resolved = std::count_if(resolved.begin(), resolved.end(), [](auto x) { return x != 0; });
    auto page_code = std::count_if(resolved.begin(), resolved.end(), [](auto x) { return x & 1; });
    auto page_data = std::count_if(resolved.begin(), resolved.end(), [](auto x) { return x & 2; });
    auto page_unmapped = std::count(resolved.begin(), resolved.end(), 4);
    auto pct = [](uint64_t num, uint64_t den) { return den ? 100.0 * num / den : 0.0; };
    std::cout << std::hex << ".text [0x" << text.sh_addr << ",0x" << end << "), file offset 0x"
              << text.sh_offset << std::dec << ", " << text.sh_size << " B, " << joins.size() << " words\n"
              << "Defined FUNC " << fn_all << ", in .text " << fn_text << ", union " << covered << '/'
              << text.sh_size << " B (" << std::fixed << std::setprecision(8) << pct(covered, text.sh_size)
              << "%)\n"
              << "R_AARCH64_RELATIVE " << reloc_text + reloc_code + reloc_data + reloc_unknown
              << ": .text " << reloc_text << ", other code " << reloc_code << ", data " << reloc_data
              << ", unmapped " << reloc_unknown << '\n'
              << "ADR " << adrs << '/' << adrs << " (" << pct(adrs, adrs) << "%), code " << adr_refs[0]
              << ", data " << adr_refs[1] << ", unmapped " << adr_refs[2] << '\n'
              << "ADRP " << pages_resolved << '/' << pages << " (" << pct(pages_resolved, pages)
              << "%), producers with code " << page_code << ", data " << page_data << ", unmapped only "
              << page_unmapped << ", use sites code/data/unmapped " << page_refs[0] << '/'
              << page_refs[1] << '/' << page_refs[2] << '\n'
              << "ADR and ADRP combined " << adrs + pages_resolved << '/' << adrs + pages
              << " (" << pct(adrs + pages_resolved, adrs + pages) << "%)\n"
              << ".rodata relative switch sites " << switches << ", remaining BR " << br - switches
              << ", BLR " << blr << ", non-table total " << br - switches + blr << '\n'
              << "SVC " << svc << ", Capstone undecoded words " << invalid << '\n';
}
