#pragma once

#define AOT_NZCV 784
#define AOT_TPIDR 792
#define AOT_HELPER 800
#define AOT_IMPORT 808
#define AOT_FAULT 816
#define AOT_FPCR 824
#define AOT_FPSR 832
#define AOT_EXCL 840
#define AOT_EXCL_WORD 848
#define AOT_CACHE_LIVE 856
#define AOT_AUDIO_RESAMPLE 872
#define AOT_CACHE_SLOTS 14
#define AOT_VECTOR_STATE 256
#define AOT_UNCACHED 255
#define AOT_GUEST_BASE 0x10000000
#define AOT_IMPORT_BASE 0x20000000
#define AOT_CODE_BASE 0x40000000

#ifndef __ASSEMBLER__
#include <stddef.h>
#include <stdint.h>

struct aot_state {
    uint64_t x[32];
    uint64_t v[32][2];
    uint64_t stage[2];
    uint64_t nzcv, tpidr;
    void (*helper)(struct aot_state *, uint32_t, uint64_t);
    void (*import)(struct aot_state *, size_t);
    void (*fault)(struct aot_state *, uint64_t);
    uint64_t fpcr, fpsr, exclusive, exclusive_word;
    volatile uint64_t cache_live;
    void **integer_imports;
    int (*audio_resample)(struct aot_state *);
};

struct aot_image {
    uint64_t lo, count, map_offset, rx_size;
    uint64_t main, init, init_array, init_count, fini, fini_array, fini_count;
    uint64_t tls_addr, tls_init, tls_size, tls_align;
    uint64_t phdr, phnum, import_count, hot_bytes;
};

// Interior FP-run signal snapshots. Each slot packs a guest register in
// bits 0..4 and one or two RV64D registers in bits 5..9 and 10..14. A run
// has at most one destination per instruction (16 maximum), so sixteen
// slots bound every dirty guest register a snapshot can describe.
#define AOT_FP_SIGNAL_SLOTS 16
struct aot_fp_signal_range {
    uint32_t first, limit;
    uint8_t count, width; // 4/8: scalar bytes; 0: two singles
    uint16_t slots[AOT_FP_SIGNAL_SLOTS], reserved;
};

struct aot_import {
    uint64_t slot;
    const char *name;
};

enum aot_import_kind {
    AOT_NATIVE, AOT_NATIVE_FLOAT, AOT_OPEN, AOT_OPENAT, AOT_MKOSTEMP, AOT_FCNTL,
    AOT_SIGACTION, AOT_SIGNAL, AOT_PTHREAD_ONCE, AOT_ATEXIT, AOT_THREAD_ATEXIT,
    AOT_PTHREAD_CREATE, AOT_QSORT, AOT_SCANDIR, AOT_DL_FIND_OBJECT, AOT_DLADDR, AOT_DL_ITERATE_PHDR,
    AOT_GETAUXVAL, AOT_SETJMP, AOT_SIGSETJMP, AOT_LONGJMP, AOT_FLOORL, AOT_FMODL, AOT_STRTOLD_L,
    AOT_PRINTF, AOT_FPRINTF, AOT_VFPRINTF, AOT_SPRINTF, AOT_SNPRINTF, AOT_VSNPRINTF,
};
void aot_format(struct aot_state *, enum aot_import_kind);

// Matches the cache loader in aot_enter. Runtime calls spill the caller-saved slots.
static const uint8_t aot_cache_hosts[AOT_CACHE_SLOTS] = {27, 9, 24, 25, 26, 16, 17, 28, 29, 30, 18, 19, 20, 21};

// RV fflags and ARM FPSR encode the five IEEE exceptions in opposite order.
static inline unsigned aot_reverse_fp_flags(unsigned flags)
{
    return ((flags & 1) << 4) | ((flags & 2) << 2) | (flags & 4) |
           ((flags & 8) >> 2) | ((flags & 16) >> 4);
}
#endif
