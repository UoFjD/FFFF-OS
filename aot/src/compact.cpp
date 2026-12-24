#include "translate.hpp"

namespace {
bool prime(unsigned reg) { return reg >= 8 && reg <= 15; }

uint16_t ci(unsigned op, unsigned rd, unsigned imm) {
    return op | rd << 7 | bits(imm, 5, 1) << 12 | bits(imm, 0, 5) << 2;
}

uint16_t compact_word(uint32_t w) {
    unsigned op = w & 127, d = bits(w, 7, 5), f = bits(w, 12, 3);
    unsigned a = bits(w, 15, 5), b = bits(w, 20, 5), h = bits(w, 25, 7);
    int imm = sx(w >> 20, 12);
    bool small = imm >= -32 && imm <= 31;
    if (w == 0x00000013) return 0x0001; // c.nop
    if (w == 0x00100073) return 0x9002; // c.ebreak
    if (op == 0x13 && d) {
        if (!f) {
            if (!a && small) return ci(0x4001, d, imm); // c.li
            if (!imm) return 0x8002 | d << 7 | a << 2; // c.mv
            if (a == d && small) return ci(0x0001, d, imm); // c.addi
            if (a == 2 && d == 2 && !(imm & 15) && imm >= -512 && imm <= 496)
                return 0x6101 | bits(imm, 9, 1) << 12 | bits(imm, 4, 1) << 6 |
                       bits(imm, 6, 1) << 5 | bits(imm, 7, 2) << 3 | bits(imm, 5, 1) << 2;
            if (a == 2 && prime(d) && imm > 0 && imm <= 1020 && !(imm & 3))
                return bits(imm, 4, 2) << 11 | bits(imm, 6, 4) << 7 | bits(imm, 2, 1) << 6 |
                       bits(imm, 3, 1) << 5 | (d - 8) << 2;
        } else if (a == d) {
            unsigned sh = bits(w, 20, 6);
            if (f == 1 && !(h >> 1) && sh) return ci(0x0002, d, sh); // c.slli
            if (prime(d)) {
                if (f == 5 && (h >> 1) == 0 && sh) return ci(0x8001, d - 8, sh);
                if (f == 5 && (h >> 1) == 0x10 && sh) return ci(0x8401, d - 8, sh);
                if (f == 7 && small) return ci(0x8801, d - 8, imm);
            }
        }
    }
    if (op == 0x1b && !f && d && a == d && small) return ci(0x2001, d, imm);
    if (op == 0x37 && d && d != 2) {
        int high = sx(w >> 12, 20);
        if (high && high >= -32 && high <= 31) return ci(0x6001, d, high);
    }
    if (op == 0x67 && !f && a && !imm && d <= 1)
        return 0x8002 | a << 7 | d << 12; // c.jr / c.jalr
    if (op == 0x33 || op == 0x3b) {
        if (op == 0x33 && !h && !f && d && a && b) {
            if (d == b) std::swap(a, b);
            if (d == a) return 0x9002 | d << 7 | b << 2;
        }
        if (d == a && prime(d) && prime(b)) {
            auto ca = [&](unsigned code) { return code | (d - 8) << 7 | (b - 8) << 2; };
            if (!f && h == 0x20) return ca(op == 0x33 ? 0x8c01 : 0x9c01);
            if (!f && !h && op == 0x3b) return ca(0x9c21);
            if (!h && op == 0x33) {
                if (f == 4) return ca(0x8c21);
                if (f == 6) return ca(0x8c41);
                if (f == 7) return ca(0x8c61);
            }
        }
    }
    bool load = op == 0x03 || op == 0x07, store = op == 0x23 || op == 0x27;
    bool fp = op == 0x07 || op == 0x27;
    if ((load || store) && (f == 3 || (f == 2 && !fp))) {
        unsigned reg = store ? b : d, off = store ? (h << 5) | d : w >> 20;
        if (off & ((1u << f) - 1)) return 0;
        unsigned base = (fp ? 0x2000 : f == 3 ? 0x6000 : 0x4000) | (store ? 0x8000 : 0);
        if (a == 2 && (reg || store || fp) && off < (f == 3 ? 512 : 256)) {
            if (store) {
                unsigned scaled = f == 3 ? bits(off, 3, 3) << 10 | bits(off, 6, 3) << 7 :
                                           bits(off, 2, 4) << 9 | bits(off, 6, 2) << 7;
                return base | scaled | reg << 2 | 2;
            }
            unsigned low = f == 3 ? bits(off, 3, 2) << 5 | bits(off, 6, 3) << 2 :
                                    bits(off, 2, 3) << 4 | bits(off, 6, 2) << 2;
            return base | bits(off, 5, 1) << 12 | reg << 7 | low | 2;
        }
        if (prime(a) && prime(reg) && off < (f == 3 ? 256 : 128)) {
            unsigned lo = f == 3 ? bits(off, 6, 2) : bits(off, 2, 1) << 1 | bits(off, 6, 1);
            return base | bits(off, 3, 3) << 10 | (a - 8) << 7 | lo << 5 | (reg - 8) << 2;
        }
    }
    return 0;
}

int64_t displacement(uint32_t w) {
    if ((w & 127) == 0x6f)
        return sx(bits(w, 31, 1) << 20 | bits(w, 12, 8) << 12 |
                  bits(w, 20, 1) << 11 | bits(w, 21, 10) << 1, 21);
    return sx(bits(w, 31, 1) << 12 | bits(w, 7, 1) << 11 |
              bits(w, 25, 6) << 5 | bits(w, 8, 4) << 1, 13);
}

uint16_t short_transfer(uint32_t w, int64_t delta) {
    if ((w & 127) == 0x6f) {
        if (bits(w, 7, 5) || delta < -2048 || delta > 2046) return 0;
        return 0xa001 | bits(delta, 11, 1) << 12 | bits(delta, 4, 1) << 11 |
               bits(delta, 8, 2) << 9 | bits(delta, 10, 1) << 8 | bits(delta, 6, 1) << 7 |
               bits(delta, 7, 1) << 6 | bits(delta, 1, 3) << 3 | bits(delta, 5, 1) << 2;
    }
    auto f = bits(w, 12, 3), a = bits(w, 15, 5), b = bits(w, 20, 5);
    if (!a) std::swap(a, b);
    if (f > 1 || b || !prime(a) || delta < -256 || delta > 254) return 0;
    return 0xc001 | f << 13 | bits(delta, 8, 1) << 12 | bits(delta, 3, 2) << 10 |
           (a - 8) << 7 | bits(delta, 6, 2) << 5 | bits(delta, 1, 2) << 3 | bits(delta, 5, 1) << 2;
}

}

uint32_t Rv::compact_size_since(uint64_t start) const {
    uint32_t size = 0;
    for (size_t i = start / 4; i < code.size(); ++i) {
        bool paired = i && (code[i - 1] & 127) == 0x17;
        size += !paired && compact_word(code[i]) ? 2 : 4;
    }
    return size;
}

void Translator::compact_code() {
    auto instructions = map_offset / 4;
    std::vector<uint16_t> encodings(instructions);
    std::vector<uint32_t> offsets(instructions + 1, UINT32_MAX);
    std::vector<uint32_t> branches;
    for (size_t i = 0; i < instructions; ++i) {
        // AUIPC and its consumer are relocated as one pair.
        if (i && (rv.code[i - 1] & 127) == 0x17) continue;
        auto w = rv.code[i], op = w & 127;
        if (op == 0x63 || op == 0x6f) {
            encodings[i] = short_transfer(w, 0);
            if (encodings[i]) branches.push_back(i);
        } else encodings[i] = compact_word(w);
    }
    auto relocate = [&](size_t source, int64_t old_delta) {
        int64_t target = int64_t(source * 4) + old_delta;
        // The freestanding entry starts with AUIPC/ADDI to the writable state page.
        if (!bias && !source && uint64_t(target) == ((rv.size + 4095) & ~4095ull))
            return int64_t((offsets.back() + 4ull * map.size() + 4095) & ~4095ull);
        require(target >= 0 && uint64_t(target) <= map_offset && !(target & 3),
                "RV64 transfer does not address the generated image");
        require(offsets[target / 4] != UINT32_MAX, "RV64 transfer targets page padding");
        return int64_t(offsets[target / 4]) - offsets[source];
    };
    // Drop the staging gap and align the next hot group in the final byte stream.
    auto next_page = [&](size_t &i, size_t &page) {
        if (page == page_ends.size() || i != page_ends[page]) return false;
        i = ++page * staging_page / 4;
        return true;
    };
    uint32_t bytes;
    bool widened;
    do {
        bytes = 0;
        for (size_t i = 0, page = 0; i < instructions; ++i) {
            if (next_page(i, page)) {
                require(bytes <= page * code_page, "compressed hot blocks exceed page budget");
                bytes = page * code_page;
            }
            offsets[i] = bytes;
            bytes += encodings[i] ? 2 : 4;
        }
        offsets.back() = (bytes + 3) & ~3u;
        widened = false;
        for (auto i : branches) {
            if (!encodings[i]) continue;
            auto w = rv.code[i];
            encodings[i] = short_transfer(w, relocate(i, displacement(w)));
            widened |= !encodings[i];
        }
    } while (widened);
    std::vector<uint16_t> out;
    out.reserve(offsets.back() / 2 + map.size() * 2);
    auto emit_word = [&](uint32_t word) {
        out.push_back(word);
        out.push_back(word >> 16);
    };
    for (size_t i = 0, page = 0; i < instructions; ++i) {
        if (next_page(i, page)) out.resize(page * code_page / 2, 0x9002);
        if (encodings[i]) {
            out.push_back(encodings[i]);
            continue;
        }
        uint32_t w = rv.code[i], op = w & 127;
        if (op == 0x17) {
            uint32_t lo = rv.code[i + 1];
            int64_t delta = int32_t(w & 0xfffff000) + sx(lo >> 20, 12);
            delta = relocate(i, delta);
            int64_t low = sx(delta & 4095, 12);
            emit_word((w & 4095) | uint32_t(delta - low));
            emit_word((lo & 0xfffff) | (uint32_t(low) & 4095) << 20);
            ++i;
            continue;
        }
        if (op == 0x6f) {
            auto imm = relocate(i, displacement(w));
            require(Rv::jal_fits(imm), "relocated JAL out of range");
            w = (w & 4095) | (bits(imm, 20, 1) << 31) | (bits(imm, 1, 10) << 21) |
                (bits(imm, 11, 1) << 20) | (bits(imm, 12, 8) << 12);
        } else if (op == 0x63) {
            auto delta = relocate(i, displacement(w));
            require(delta >= -4096 && delta <= 4094, "relocated branch out of range");
            w = (w & 0x01fff07f) | Rv::bword(0, 0, 0, delta);
        }
        emit_word(w);
    }
    if (bytes & 2) out.push_back(0x9002); // c.ebreak before the aligned PC map
    auto compact_range = [&](uint32_t &first, uint32_t &limit) {
        if (first == limit) { first = limit = 0; return; }
        const auto last = limit / 4 - 1;
        first = offsets[first / 4];
        limit = offsets[last] + (encodings[last] ? 2 : 4);
    };
    for (auto &range : fp_signal_ranges) compact_range(range.first, range.limit);
    compact_range(fp_signal_nan[0], fp_signal_nan[1]);
    hot_bytes = offsets[hot_bytes / 4];
    map_offset = offsets.back();
    for (auto &entry : map) {
        entry = offsets[entry / 4];
        require(entry != UINT32_MAX, "guest entry maps to page padding");
        emit_word(entry);
    }
    rv.size = out.size() * sizeof(out[0]);
    rv.code.resize(rv.size / sizeof(rv.code[0]));
    std::memcpy(rv.code.data(), out.data(), rv.size);
}
