#pragma once

#include <elf.h>
#include <algorithm>
#include <cstdint>
#include <cstring>
#include <fstream>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

inline void require(bool ok, const char *message) {
    if (!ok) throw std::runtime_error(message);
}

inline std::vector<uint8_t> read_file(const std::string &path) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) throw std::runtime_error("cannot open " + path);
    std::vector<uint8_t> bytes(f.tellg());
    f.seekg(0);
    if (!f.read(reinterpret_cast<char *>(bytes.data()), bytes.size()))
        throw std::runtime_error("cannot read " + path);
    return bytes;
}

template<class T>
T get(const std::vector<uint8_t> &bytes, uint64_t off) {
    require(off <= bytes.size() && sizeof(T) <= bytes.size() - off, "truncated input");
    T result;
    std::memcpy(&result, bytes.data() + off, sizeof(T));
    return result;
}

inline bool contains(uint64_t start, uint64_t size, uint64_t addr) {
    return addr >= start && addr - start < size;
}

class Elf {
public:
    const std::vector<uint8_t> bytes;
    const Elf64_Ehdr hdr;
    std::vector<Elf64_Phdr> segments;
    std::vector<Elf64_Shdr> sections;
    size_t text_id = 0;

    explicit Elf(const std::string &path) : bytes(read_file(path)), hdr(get<Elf64_Ehdr>(bytes, 0)) {
        require(std::memcmp(hdr.e_ident, ELFMAG, SELFMAG) == 0 &&
                hdr.e_ident[EI_CLASS] == ELFCLASS64 && hdr.e_ident[EI_DATA] == ELFDATA2LSB &&
                hdr.e_machine == EM_AARCH64, "expected little-endian AArch64 ELF64");
        require(hdr.e_shentsize == sizeof(Elf64_Shdr) && hdr.e_shstrndx < hdr.e_shnum &&
                (!hdr.e_phnum || hdr.e_phentsize == sizeof(Elf64_Phdr)), "invalid ELF headers");
        for (unsigned i = 0; i < hdr.e_shnum; ++i) {
            auto s = get<Elf64_Shdr>(bytes, hdr.e_shoff + i * sizeof(Elf64_Shdr));
            require(s.sh_type == SHT_NOBITS ||
                    (s.sh_offset <= bytes.size() && s.sh_size <= bytes.size() - s.sh_offset),
                    "truncated ELF section");
            sections.push_back(s);
        }
        for (size_t i = 1; i < sections.size(); ++i)
            if (name(sections[i]) == ".text") text_id = i;
        require(text_id && text().sh_type == SHT_PROGBITS && (text().sh_flags & SHF_EXECINSTR) &&
                (text().sh_size > 0) && !((text().sh_size | text().sh_addr) & 3),
                "missing or unaligned .text");
        for (unsigned i = 0; i < hdr.e_phnum; ++i)
            segments.push_back(get<Elf64_Phdr>(bytes, hdr.e_phoff + i * sizeof(Elf64_Phdr)));
    }

    std::string_view string(const Elf64_Shdr &str, size_t off) const {
        require(str.sh_type == SHT_STRTAB && off < str.sh_size, "invalid ELF string");
        auto p = reinterpret_cast<const char *>(bytes.data() + str.sh_offset + off);
        auto end = static_cast<const char *>(std::memchr(p, 0, str.sh_size - off));
        require(end, "unterminated ELF string");
        return {p, static_cast<size_t>(end - p)};
    }

    std::string_view name(const Elf64_Shdr &s) const { return string(sections[hdr.e_shstrndx], s.sh_name); }
    const Elf64_Shdr &text() const { return sections[text_id]; }
    bool in_text(uint64_t va) const { return contains(text().sh_addr, text().sh_size, va); }
    const Elf64_Shdr *at(uint64_t va) const {
        for (const auto &s : sections)
            if ((s.sh_flags & SHF_ALLOC) && !(s.sh_flags & SHF_TLS && s.sh_type == SHT_NOBITS) &&
                contains(s.sh_addr, s.sh_size, va))
                return &s;
        return nullptr;
    }
    uint32_t word(size_t index) const { return get<uint32_t>(bytes, text().sh_offset + index * 4); }

    template<class F>
    void unwind_starts(F fn) const {
        for (const auto &s : sections) {
            if (name(s) != ".eh_frame_hdr" || s.sh_type != SHT_PROGBITS || s.sh_size < 12) continue;
            // GNU .eh_frame_hdr v1, pcrel/sdata4 pointer, udata4 count, datarel/sdata4 table.
            if (get<uint32_t>(bytes, s.sh_offset) != 0x3b031b01) continue;
            auto count = get<uint32_t>(bytes, s.sh_offset + 8);
            if (count > (s.sh_size - 12) / 8) continue;
            for (uint64_t i = 0; i < count; ++i) {
                auto relative = get<int32_t>(bytes, s.sh_offset + 12 + i * 8);
                fn(s.sh_addr + relative);
            }
        }
    }

    std::vector<uint8_t> code_words(size_t index) const {
        const auto &s = sections[index];
        std::vector<std::pair<uint64_t, bool>> regions;
        symbols([&](const auto &sym, const auto &strings) {
            if (sym.st_shndx != index || !contains(s.sh_addr, s.sh_size, sym.st_value)) return;
            auto name = string(strings, sym.st_name);
            if (name.size() != 2 && (name.size() < 3 || name[2] != '.')) return;
            auto kind = name.substr(0, 2);
            if (kind == "$x" || kind == "$d") regions.emplace_back(sym.st_value, kind == "$d");
        });
        std::sort(regions.begin(), regions.end());
        std::vector<uint8_t> result(s.sh_size / 4, 1);
        for (size_t i = 0; i < regions.size(); ++i) {
            if (!regions[i].second) continue;
            auto lo = regions[i].first - s.sh_addr;
            auto hi = i + 1 < regions.size() ? regions[i + 1].first - s.sh_addr : s.sh_size;
            for (uint64_t at = (lo + 3) & ~3ull; at + 4 <= hi; at += 4) result[at / 4] = 0;
        }
        return result;
    }

    template<class F>
    void symbols(F fn) const {
        for (const auto &s : sections) {
            if (s.sh_type != SHT_SYMTAB) continue;
            require(s.sh_entsize == sizeof(Elf64_Sym) && s.sh_link < sections.size(), "invalid ELF symbols");
            for (uint64_t i = 0; i + sizeof(Elf64_Sym) <= s.sh_size; i += sizeof(Elf64_Sym))
                fn(get<Elf64_Sym>(bytes, s.sh_offset + i), sections[s.sh_link]);
        }
    }
};
