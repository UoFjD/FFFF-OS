#pragma once

#include <stdint.h>

enum aot_op {
    AOT_UNKNOWN, AOT_BRK, AOT_UDF, AOT_COUNTER, AOT_COUNTER_FREQ, AOT_ADC,
    AOT_MULTI, AOT_SINGLE, AOT_TBL, AOT_PERMUTE, AOT_VSELECT, AOT_FRINT, AOT_VINT, AOT_VREV, AOT_SHRN, AOT_NZCV_RW, AOT_FPSR_RW, AOT_SMALL_ATOMIC,
    AOT_VREDUCE, AOT_VWIDE, AOT_NARROW_SAT, AOT_VUNARY, AOT_VFRINT, AOT_VSHIFT_ACC,
    AOT_INDEXED_MUL, AOT_VSHIFT_INSERT, AOT_VPAIR, AOT_VHIGH,
    AOT_AES, AOT_PMULL, AOT_SHA32, AOT_SHA64, AOT_SHA3, AOT_NO_SVE_SME,
};

static inline enum aot_op aot_decode(uint32_t w)
{
    if ((w & 0xffe0001f) == 0xd4200000) return AOT_BRK;
    if ((w >> 16) == 0) return AOT_UDF;
    // CNT, TPIDR2_EL0, SVCR, ZA slice loads/stores and ADDSVL are undefined
    // on the guest CPU profile, which advertises neither SVE nor SME.
    if ((w & 0xff30fc00) == 0x0420e000 || (w & 0xffdfffe0) == 0xd51bd0a0 ||
        ((w & 0xfffff8ff) == 0xd503407f && (w & 0x600)) ||
        (w & 0xffdf9c10) == 0xe1000000 || (w & 0xffe0f800) == 0x04205800) return AOT_NO_SVE_SME;
    if ((w & 0xffffcc00) == 0x4e284800) return AOT_AES;
    if ((w & 0xbfe0fc00) == 0x0e20e000 || (w & 0xbfe0fc00) == 0x0ee0e000) return AOT_PMULL;
    if (((w & 0xffe08c00) == 0x5e000000 && ((w >> 12) & 7) < 7) ||
        ((w & 0xffffcc00) == 0x5e280800 && ((w >> 12) & 3) < 3)) return AOT_SHA32;
    if ((w & 0xffe0f000) == 0xce608000 || (w & 0xfffffc00) == 0xcec08000) return AOT_SHA64;
    if ((w & 0xffc08000) == 0xce000000 || (w & 0xffe00000) == 0xce800000) return AOT_SHA3;
    if ((w & 0xffffffe0) == 0xd53be040 || (w & 0xffffffe0) == 0xd53be020) return AOT_COUNTER;
    if ((w & 0xffffffe0) == 0xd53be000) return AOT_COUNTER_FREQ;
    if ((w & 0xffdfffe0) == 0xd51b4200) return AOT_NZCV_RW;
    if ((w & 0xffdfffe0) == 0xd51b4420) return AOT_FPSR_RW;
    if ((w >> 30) < 2 && (((w & 0x3f200c00) == 0x38200000 && ((w >> 12) & 15) <= 8) ||
                         (w & 0x3fa07c00) == 0x08a07c00)) return AOT_SMALL_ATOMIC;
    if ((w & 0x9f80fc00) == 0x0f001400) {
        unsigned imm = (w >> 16) & 127;
        if (imm >= 8 && (imm < 64 || (w & (1u << 30)))) return AOT_VSHIFT_ACC;
    }
    if ((w & 0x1fe0fc00) == 0x1a000000) return AOT_ADC;
    if ((w & 0xbf200000) == 0x0c000000) {
        const unsigned op = (w >> 12) & 15;
        if ((w & (1u << 23)) || ((w >> 16) & 31) == 0) {
            if (op == 0 || op == 2 || op == 4 || op == 6 || op == 7 || op == 8 || op == 10)
                return AOT_MULTI;
        }
    }
    if ((w & 0xbf000000) == 0x0d000000 && ((w & (1u << 23)) || ((w >> 16) & 31) == 0)) {
        unsigned scale = (w >> 14) & 3, size = (w >> 10) & 3;
        if (scale == 0 || (scale == 1 && !(size & 1)) ||
            (scale == 2 && (size == 0 || (size == 1 && !(w & (1u << 12)))))) return AOT_SINGLE;
        if (scale == 3 && !(w & (1u << 12)) && (w & (1u << 22))) return AOT_SINGLE;
    }
    if ((w & 0xbfe08c00) == 0x0e000000) return AOT_TBL;
    if ((w & 0xbf208c00) == 0x0e000800 && ((w >> 12) & 3) &&
        (((w >> 22) & 3) != 3 || (w & (1u << 30)))) return AOT_PERMUTE;
    if ((w & 0xbfe0fc00) == 0x2e601c00 || (w & 0xbfe0fc00) == 0x2ea01c00 ||
        (w & 0xbfe0fc00) == 0x2ee01c00) return AOT_VSELECT;
    if ((w & 0xbf3ffc00) == 0x0e200800 || (w & 0xbf3ffc00) == 0x2e200800 ||
        (w & 0xbf3ffc00) == 0x0e201800) {
        unsigned size = (w >> 22) & 3;
        unsigned width = (w & (1u << 29)) ? 2 : (w & (1u << 12)) ? 1 : 3;
        if (size < width) return AOT_VREV;
    }
    uint32_t shift = w & 0xbf80fc00;
    if (shift == 0x0f008400 || shift == 0x0f008c00 || shift == 0x0f009400) {
        unsigned imm = (w >> 16) & 127;
        if (imm >= 8 && imm < 64) return AOT_SHRN;
    }
    if (shift == 0x2f005400) {
        unsigned imm = (w >> 16) & 127;
        if (imm >= 8 && (imm < 64 || (w & (1u << 30)))) return AOT_VSHIFT_INSERT;
    }
    uint32_t two = w & 0xbf3ffc00, reduce = w & 0x9f3ffc00;
    unsigned esz = (w >> 22) & 3;
    if (esz < 3 && (esz != 2 || (w & (1u << 30))) &&
        (reduce == 0x0e30a800 || reduce == 0x0e31a800 || two == 0x0e31b800)) return AOT_VREDUCE;
    if (esz < 3 && (two == 0x0e214800 || two == 0x2e214800 || two == 0x2e212800))
        return AOT_NARROW_SAT;
    if ((w & 0xbffffc00) == 0x2e205800) return AOT_VUNARY;
    if ((w & 0xbffffc00) == 0x0e205800 || (w & 0xbffffc00) == 0x2e605800 ||
        (esz < 3 && two == 0x2e204800)) return AOT_VUNARY;
    if ((esz < 3 || (w & (1u << 30))) && (two == 0x0e20b800 || two == 0x2e20b800))
        return AOT_VUNARY;
    if (esz < 3) {
        uint32_t long_form = w & 0x9f20fc00;
        if (long_form == 0x0e200000 || long_form == 0x0e201000 || long_form == 0x0e202000 ||
            long_form == 0x0e203000 || long_form == 0x0e205000 || long_form == 0x0e207000 ||
            long_form == 0x0e208000 || long_form == 0x0e20a000 || long_form == 0x0e20c000 ||
            two == 0x2e213800) return AOT_VWIDE;
    }
    const uint32_t v = w & 0x9f20fc00;
    const unsigned size = (w >> 22) & 3, q = (w >> 30) & 1, u = (w >> 29) & 1;
    const unsigned scalar = (w >> 28) & 1;
    const unsigned legal = scalar ? q && size == 3 : q || size != 3;
    uint32_t indexed = w & 0x9f00f400;
    if ((size == 1 || size == 2) &&
        ((u && (indexed == 0x0f000000 || indexed == 0x0f004000)) ||
         (!u && indexed == 0x0f008000) || indexed == 0x0f00a000 ||
         indexed == 0x0f002000 || indexed == 0x0f006000)) return AOT_INDEXED_MUL;
    if (legal && !scalar && ((!u && v == 0x0e20bc00) ||
                            (size < 3 && (v == 0x0e20a400 || v == 0x0e20ac00)))) return AOT_VPAIR;
    if (!scalar && !u && size < 3 && (v == 0x0e204000 || v == 0x0e206000)) return AOT_VHIGH;
    if (legal && (v == (scalar ? 0x1e200c00 : 0x0e200c00) ||
                  v == (scalar ? 0x1e202c00 : 0x0e202c00))) return AOT_VINT;
    if (legal &&
        (v == (scalar ? 0x1e208c00 : 0x0e208c00) ||
         v == (scalar ? 0x1e203400 : 0x0e203400) ||
         v == (scalar ? 0x1e203c00 : 0x0e203c00) ||
         (size != 3 && !scalar &&
          (v == 0x0e206400 || v == 0x0e206c00 || v == 0x0e209400 || (v == 0x0e209c00 && !u) ||
           v == 0x0e200400 || v == 0x0e201400 || v == 0x0e207400 || v == 0x0e207c00))))
        return AOT_VINT;
    if (legal && ((w >> 16) & 31) == 0 &&
        (v == (scalar ? 0x1e208800 : 0x0e208800) ||
         v == (scalar ? 0x1e209800 : 0x0e209800) ||
         (v == (scalar ? 0x1e20a800 : 0x0e20a800) && !u))) return AOT_VINT;
    if ((reduce == 0x0e218800 || reduce == 0x0e219800) &&
        (!(esz & 1) || q) && !(u && (esz & 2) && reduce == 0x0e218800)) return AOT_VFRINT;
    if ((w & 0xffbc7c00) == 0x1e244000) {
        unsigned op = (w >> 15) & 7;
        if (op != 5) return AOT_FRINT;
    }
    return AOT_UNKNOWN;
}
