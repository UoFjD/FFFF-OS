#pragma once

#include "a64.hpp"
#include <cstdint>
#include <stdexcept>
#include <vector>

// RV64 instruction encoders. Immediates are passed in bytes except shift
// amounts and LUI/AUIPC's already-positioned upper twenty bits.
class Rv {
public:
    std::vector<uint32_t> code;
    uint64_t size = 0;
    bool counting = false;
    uint32_t compact_size_since(uint64_t start) const;

    void emit(uint32_t w) {
        if (!counting) code.push_back(w);
        size += 4;
    }
    void r(int op, int d, int f, int a, int b, int h = 0) {
        emit(uint32_t(h) << 25 | b << 20 | a << 15 | f << 12 | d << 7 | op);
    }
    void aot_lookup(int rd, int rs1) { r(0x0b, rd, 0, rs1, 0, 0); }
    void aot_fill(int rs1, int rs2) { r(0x0b, 0, 1, rs1, rs2, 1); }
    void aot_flush() { r(0x0b, 0, 2, 0, 0, 2); }
    void i(int op, int d, int f, int a, int64_t imm) {
        emit((uint32_t(imm) & 4095) << 20 | a << 15 | f << 12 | d << 7 | op);
    }
    void u(int op, int d, uint64_t imm) { emit((uint32_t(imm) & 0xfffff000) | d << 7 | op); }
    void store(int s, int f, int a, int off, int op = 0x23) {
        uint32_t v = uint32_t(off) & 4095;
        emit((v >> 5) << 25 | s << 20 | a << 15 | f << 12 | (v & 31) << 7 | op);
    }
    void addi(int d, int a, int64_t imm) { i(0x13, d, 0, a, imm); }
    void alu(int d, int a, int b, int f = 0, int h = 0, bool word = false) {
        r(word ? 0x3b : 0x33, d, f, a, b, h);
    }
    void shift(int d, int a, int amount, int kind, bool word = false) {
        constexpr int fn[] = {1, 5, 5, 5};
        constexpr int hi[] = {0, 0, 0x400, 0x600};
        if (amount) i(word ? 0x1b : 0x13, d, fn[kind], a, hi[kind] + amount);
        else if (d != a) addi(d, a, 0);
    }
    void zextw(int d, int a) { alu(d, a, 0, 0, 4, true); }
    void sextw(int d, int a) { i(0x1b, d, 0, a, 0); }
    void czero(int d, int a, int pred, bool when_nonzero) { alu(d, a, pred, when_nonzero ? 7 : 5, 7); }
    void li(int d, uint64_t value) {
        if (static_cast<int64_t>(value) == sx(value & 4095, 12)) {
            addi(d, 0, value);
        } else if (static_cast<int64_t>(value) == sx(value & 0xffffffff, 32)) {
            int64_t low = sx(value & 4095, 12);
            u(0x37, d, value - low);
            if (low) i(0x1b, d, 0, d, low);
        } else {
            int64_t low = sx(value & 4095, 12);
            uint64_t upper = (value - low) >> 12;
            unsigned sh = 12 + __builtin_ctzll(upper);
            li(d, sx(upper >> (sh - 12), 64 - sh));
            shift(d, d, sh, 0);
            if (low) addi(d, d, low);
        }
    }
    static uint32_t bword(int f, int a, int b, int64_t off) {
        return (bits(off, 12, 1) << 31) | (bits(off, 5, 6) << 25) | b << 20 | a << 15 |
               f << 12 | (bits(off, 1, 4) << 8) | (bits(off, 11, 1) << 7) | 0x63;
    }
    uint64_t branch(int f, int a, int b, int off = 0) {
        auto at = size;
        emit(bword(f, a, b, off));
        return at;
    }
    uint64_t jump(int rd = 0) {
        auto at = size;
        u(0x17, 31, 0);
        i(0x67, rd, 0, 31, 0);
        return at;
    }
    static bool jal_fits(int64_t delta) {
        return !(delta & 1) && delta >= -1048576 && delta <= 1048574;
    }
    void patch_jal(uint64_t at, uint64_t target) {
        if (counting) return;
        int64_t delta = int64_t(target) - int64_t(at);
        if (!jal_fits(delta)) throw std::runtime_error("RV64 JAL out of range");
        uint32_t imm = delta;
        code.at(at / 4) |= bits(imm, 20, 1) << 31 | bits(imm, 1, 10) << 21 |
                           bits(imm, 11, 1) << 20 | bits(imm, 12, 8) << 12;
    }
    void patch_branch(uint64_t at, uint64_t target) {
        if (counting) return;
        int64_t off = int64_t(target) - int64_t(at);
        if (off < -4096 || off > 4094) throw std::runtime_error("RV64 branch out of range");
        auto &w = code.at(at / 4);
        w = (w & 0x01fff07f) | bword(0, 0, 0, off);
    }
    void patch_pair(uint64_t at, uint64_t target) {
        if (counting) return;
        int64_t off = int64_t(target) - int64_t(at), lo = sx(off & 4095, 12);
        if (off - lo < INT32_MIN || off - lo > INT32_MAX)
            throw std::runtime_error("RV64 AUIPC target out of range");
        code.at(at / 4) |= uint32_t(off - lo);
        code.at(at / 4 + 1) |= (uint32_t(lo) & 4095) << 20;
    }
    uint64_t address(int rd) {
        auto at = size;
        u(0x17, rd, 0);
        addi(rd, rd, 0);
        return at;
    }
};
