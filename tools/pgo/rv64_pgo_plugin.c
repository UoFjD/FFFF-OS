/*
 * rv64_pgo_plugin.c - QEMU user-mode plugin for the RV64 AOT PGO pipeline.
 *
 * Existing outputs (100% format compatibility):
 *   <out>.bb.bin   : packed { uint32_t bb_id; uint64_t hits; } for non-zero BBs
 *   <out>.ind.txt  : "<from_hex> <to_hex> <hits>\n" indirect edges
 *   <out>.unal.txt : "<guest_pc_hex> <hits>\n" unaligned accesses
 *
 * New output:
 *   <out>.breakdown.json : whole-process dynamic RV64 instruction breakdown
 *
 * Address-space note
 * ------------------
 * Everything compared here is a *guest virtual address* returned by the QEMU
 * plugin API (qemu_plugin_tb_vaddr / qemu_plugin_insn_vaddr).  The plugin never
 * looks at the host /proc/self/maps, so the host QEMU image, the host shared
 * libraries and the host heap can never leak into the guest buckets.
 *
 * The guest program is a non-PIE ET_EXEC RV64 image whose link-time
 * addresses are its runtime addresses:
 *   - main executable PT_LOAD PF_X segments live at low vaddrs (observed
 *     0x10000..0x96ca0 for factorio-rv64-trace); their exact extents are
 *     parsed from the ELF program headers on the first TB translation.
 *     When QEMU is launched as "qemu ... ld-linux.so program", the program
 *     path is recovered from the QEMU command line, and the loader's own
 *     text range (start_code/end_code) is counted as shared-object runtime.
 *   - the AOT-translated RV64 image (.aot_code) lives at rv_base = 0x40000000.
 *     rv_map.bin gives dispatch_start/map_offset relative to rv_base:
 *         [rv_base, rv_base + dispatch_start)        -> aot_translated
 *         [rv_base + dispatch_start, rv_base + map_offset) -> aot_dispatch_runtime
 *   - the dynamic loader and shared objects are mapped by qemu-riscv64
 *     user-mode in its high guest mmap window, observed at 0x7f........
 *     (e.g. 0x7f14ce6af000 for ld-linux/libc).  We therefore label guest
 *     vaddrs in [0x7f0000000000, 0x800000000000) as external_shared_objects.
 *     This window is far above the non-PIE main image and above .aot_code.
 *   - anything else is external_other_unknown.
 *
 * The JSON also carries the top-10 hottest non-AOT-translated TBs and a second
 * top-10 list restricted to external (main-runtime / DSO) TBs, so external hot
 * loops and helper functions can be located without per-instruction callbacks.
 *
 * Runtime cost: one inline ADD_U64 per TB execution for the running total,
 * one for the bucket, one for the "BB-covered" cross-check and (only for
 * non-AOT-translated TBs) one for the per-TB hot-TB slot.  No per-instruction
 * execution callbacks are registered.
 */

#define _GNU_SOURCE
#include "qemu-plugin.h"
#include <glib.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

typedef struct {
    uint32_t rv_off;
    uint32_t guest_pc;
    uint32_t bb_id;
    uint32_t flags; /* bit 0: IS_INDIRECT, bit 1: IS_BB_START */
} MapEntry;

static uint64_t g_rv_base;
static uint64_t g_dispatch_start;
static uint64_t g_map_offset;
static uint64_t g_num_entries;
static uint64_t g_num_bbs;
static MapEntry *g_map;

/* Inline per-vcpu scoreboard for exact BB execution counts (1-based bb_id -> slot bb_id) */
static struct qemu_plugin_scoreboard *g_bb_score;
/* Inline per-vcpu scoreboard for pending indirect branch source PC */
static struct qemu_plugin_scoreboard *g_ind_score;
static qemu_plugin_u64 g_pending_ind;

static GHashTable *g_ind_edges;   /* key: (from<<32)|to -> uint64_t[2] */
static GHashTable *g_unalign;     /* key: guest_pc -> uint64_t[2] */
static GMutex g_ind_lock;
static GMutex g_unal_lock;

static char g_out_prefix[512];

/* ------------------------------------------------------------------ */
/* Whole-process dynamic instruction breakdown                         */
/* ------------------------------------------------------------------ */

enum {
    CLS_TOTAL = 0,        /* every executed RV64 instruction               */
    CLS_AOT_TRANSLATED,   /* vaddr in [rv_base, rv_base+dispatch_start)    */
    CLS_AOT_DISPATCH,     /* vaddr in [rv_base+dispatch_start, map end)    */
    CLS_EXT_MAIN,         /* main executable X segment outside .aot_code   */
    CLS_EXT_SHARED,       /* guest DSO / loader high mmap window           */
    CLS_EXT_UNKNOWN,      /* any other guest code vaddr                    */
    CLS_BB_INSNS,         /* RV insns in TBs carrying a PGO BB start       */
    CLS_FIXED_N
};

/* Per-TB slot pool for the top non-translated TB list.  1M precise slots plus
 * a small hashed overflow area (~8.4 MiB of scoreboard element per vCPU and
 * ~17 MiB of plugin-side metadata). */
#define TB_SLOTS_MAX      (1u << 20)
#define TB_SLOTS_OVERFLOW (1u << 12)
#define TB_SLOTS_TOTAL    (TB_SLOTS_MAX + TB_SLOTS_OVERFLOW)
#define TB_SLOT_NONE      UINT32_MAX

typedef struct {
    uint64_t pc;
    uint32_t insns;
    uint32_t bytes;
} TbSlot;

static struct qemu_plugin_scoreboard *g_cls_score;
static TbSlot *g_tb_slots;
static uint32_t g_tb_slot_used;
static GHashTable *g_tb_slot_map;  /* pc -> GUINT_TO_POINTER(slot + 1) */
static GMutex g_tb_slot_lock;
static int g_tb_slot_overflow;

/* Main executable guest X ranges parsed from the ELF program headers. */
#define MAIN_EXEC_MAX 16
typedef struct {
    uint64_t lo;
    uint64_t hi;
} AddrRange;
static AddrRange g_main_exec[MAIN_EXEC_MAX];
static unsigned g_main_exec_n;
static int g_main_is_et_exec;
static gsize g_ranges_once;
/* Runtime text range of QEMU's "main executable" (start_code/end_code).
 * When the pipeline launches ld-linux explicitly, this is the loader's text. */
static uint64_t g_exe_text_lo, g_exe_text_hi;
static char *g_guest_program_path;

/* qemu-riscv64 user-mode high guest mmap window used for DSOs/loader. */
#define GUEST_DSO_LO 0x7f0000000000ULL
#define GUEST_DSO_HI 0x800000000000ULL

/* Element layout (one entry per vCPU):
 *   [0, CLS_FIXED_N)                      fixed buckets
 *   [CLS_FIXED_N, CLS_FIXED_N + TB_SLOTS) per-TB slots
 * cls_u64() takes an element index; the element size below covers it. */
static inline qemu_plugin_u64 cls_u64(unsigned idx)
{
    qemu_plugin_u64 e = { g_cls_score, (size_t)idx * sizeof(uint64_t) };
    return e;
}

static int in_main_exec(uint64_t va)
{
    for (unsigned i = 0; i < g_main_exec_n; i++) {
        if (va >= g_main_exec[i].lo && va < g_main_exec[i].hi) return 1;
    }
    return 0;
}

static const char *cls_name(int cls)
{
    switch (cls) {
    case CLS_AOT_TRANSLATED: return "aot_translated";
    case CLS_AOT_DISPATCH:   return "aot_dispatch_runtime";
    case CLS_EXT_MAIN:       return "external_main_runtime";
    case CLS_EXT_SHARED:     return "external_shared_objects";
    default:                 return "external_other_unknown";
    }
}

/* Classify a guest TB start vaddr into exactly one instruction bucket. */
static int classify_tb(uint64_t va)
{
    if (va >= g_rv_base && va < g_rv_base + g_dispatch_start) {
        return CLS_AOT_TRANSLATED;
    }
    if (va >= g_rv_base + g_dispatch_start && va < g_rv_base + g_map_offset) {
        return CLS_AOT_DISPATCH;
    }
    if (in_main_exec(va)) {
        return CLS_EXT_MAIN;
    }
    if (g_exe_text_lo && va >= g_exe_text_lo && va < g_exe_text_hi) {
        /* Loader text when QEMU was launched as "qemu ... ld-linux.so prog". */
        return CLS_EXT_SHARED;
    }
    if (va >= GUEST_DSO_LO && va < GUEST_DSO_HI) {
        return CLS_EXT_SHARED;
    }
    return CLS_EXT_UNKNOWN;
}

static int file_is_elf(const char *path)
{
    FILE *f = fopen(path, "rb");
    if (!f) return 0;
    unsigned char m[4];
    int ok = fread(m, 1, sizeof(m), f) == sizeof(m) &&
             m[0] == 0x7f && m[1] == 'E' && m[2] == 'L' && m[3] == 'F';
    fclose(f);
    return ok;
}

/* QEMU user-mode's qemu_plugin_path_to_binary() returns the ELF that QEMU
 * itself exec'd.  The PGO pipeline exec's ld-linux.so explicitly and passes
 * the real guest program as its first argument.  Recover that program path
 * from the QEMU command line so we can parse the correct guest ELF. */
static char *find_guest_program(const char *exe_path)
{
    char *buf = NULL;
    gsize len = 0;
    if (!g_file_get_contents("/proc/self/cmdline", &buf, &len, NULL)) return NULL;

    gchar **args = g_new0(gchar *, len / 2 + 2);
    int n = 0;
    for (gsize i = 0; i < len && n < (int)(len / 2 + 1);) {
        args[n++] = buf + i;
        while (i < len && buf[i] != '\0') i++;
        i++; /* skip NUL */
    }

    char *prog = NULL;
    /* Exact match on QEMU's executable argument. */
    for (int i = 0; i + 1 < n; i++) {
        if (exe_path && strcmp(args[i], exe_path) == 0 && file_is_elf(args[i + 1])) {
            prog = g_strdup(args[i + 1]);
            break;
        }
    }
    /* Fallback: any ld-linux argument followed by an ELF file. */
    if (!prog) {
        for (int i = 0; i + 1 < n; i++) {
            if (strstr(args[i], "ld-linux") && file_is_elf(args[i + 1])) {
                prog = g_strdup(args[i + 1]);
                break;
            }
        }
    }
    g_free(args);
    g_free(buf);
    return prog;
}

/* Assign (or reuse) a per-TB slot for a non-AOT-translated TB. */
static uint32_t tb_slot_for(uint64_t pc, uint32_t insns, uint32_t bytes)
{
    g_mutex_lock(&g_tb_slot_lock);
    gpointer v = g_hash_table_lookup(g_tb_slot_map, (gpointer)(uintptr_t)pc);
    uint32_t slot;
    if (v) {
        slot = (uint32_t)(uintptr_t)v - 1;
        g_mutex_unlock(&g_tb_slot_lock);
        return slot;
    }

    if (g_tb_slot_used < TB_SLOTS_MAX) {
        slot = g_tb_slot_used++;
        TbSlot *s = &g_tb_slots[slot];
        s->pc = pc;
        s->insns = insns;
        s->bytes = bytes;
        g_hash_table_insert(g_tb_slot_map, (gpointer)(uintptr_t)pc,
                            (gpointer)(uintptr_t)(slot + 1));
    } else {
        /* Degrade gracefully without growing the hash table past capacity. */
        slot = TB_SLOTS_MAX + (uint32_t)((pc >> 2) % TB_SLOTS_OVERFLOW);
        g_tb_slot_overflow = 1;
        TbSlot *s = &g_tb_slots[slot];
        if (s->pc == 0) {
            s->pc = pc;
            s->insns = insns;
            s->bytes = bytes;
        }
    }
    g_mutex_unlock(&g_tb_slot_lock);
    return slot;
}

/* Minimal ELF64 program-header reader: collect PT_LOAD PF_X ranges. */
static void load_main_elf_ranges(const char *path)
{
    g_main_exec_n = 0;
    g_main_is_et_exec = 0;
    if (!path) return;

    FILE *f = fopen(path, "rb");
    if (!f) return;

    unsigned char eh[64];
    if (fread(eh, 1, sizeof(eh), f) != sizeof(eh)) { fclose(f); return; }
    if (!(eh[0] == 0x7f && eh[1] == 'E' && eh[2] == 'L' && eh[3] == 'F')) {
        fclose(f);
        return;
    }
    if (eh[4] != 2 || eh[5] != 1) { /* ELFCLASS64, little-endian */
        fclose(f);
        return;
    }

    uint16_t e_type;
    uint64_t e_phoff;
    uint16_t e_phentsize, e_phnum;
    memcpy(&e_type, eh + 16, sizeof(e_type));
    memcpy(&e_phoff, eh + 32, sizeof(e_phoff));
    memcpy(&e_phentsize, eh + 54, sizeof(e_phentsize));
    memcpy(&e_phnum, eh + 56, sizeof(e_phnum));
    g_main_is_et_exec = (e_type == 2); /* ET_EXEC */

    for (uint16_t i = 0; i < e_phnum && g_main_exec_n < MAIN_EXEC_MAX; i++) {
        unsigned char ph[64];
        if (e_phentsize < 56 || e_phentsize > sizeof(ph)) break;
        if (fseek(f, (long)(e_phoff + (uint64_t)i * e_phentsize), SEEK_SET) != 0) break;
        if (fread(ph, 1, e_phentsize, f) != e_phentsize) break;

        uint32_t p_type, p_flags;
        uint64_t p_vaddr, p_memsz;
        memcpy(&p_type, ph + 0, sizeof(p_type));
        memcpy(&p_flags, ph + 4, sizeof(p_flags));
        memcpy(&p_vaddr, ph + 16, sizeof(p_vaddr));
        memcpy(&p_memsz, ph + 40, sizeof(p_memsz));

        if (p_type != 1 /* PT_LOAD */ || !(p_flags & 1 /* PF_X */)) continue;
        if (p_memsz == 0) continue;
        /* For ET_DYN (PIE) the file vaddrs are bias-relative and the runtime
         * bias is not known here, so do not pretend they are guest vaddrs. */
        if (!g_main_is_et_exec) continue;
        g_main_exec[g_main_exec_n].lo = p_vaddr;
        g_main_exec[g_main_exec_n].hi = p_vaddr + p_memsz;
        g_main_exec_n++;
    }
    fclose(f);
}

/* Binary search: largest entry with rv_off <= off; returns index or -1 */
static inline int64_t map_find_le(uint32_t off) {
    int64_t lo = 0, hi = (int64_t)g_num_entries - 1, ans = -1;
    while (lo <= hi) {
        int64_t mid = (lo + hi) >> 1;
        if (g_map[mid].rv_off <= off) {
            ans = mid;
            lo = mid + 1;
        } else {
            hi = mid - 1;
        }
    }
    return ans;
}

/* Binary search: exact match rv_off == off; returns index or -1 */
static inline int64_t map_find_eq(uint32_t off) {
    int64_t lo = 0, hi = (int64_t)g_num_entries - 1;
    while (lo <= hi) {
        int64_t mid = (lo + hi) >> 1;
        uint32_t v = g_map[mid].rv_off;
        if (v == off) return mid;
        if (v < off) lo = mid + 1;
        else hi = mid - 1;
    }
    return -1;
}

/* Return 1 if RV64 instruction (2B or 4B) is a load or store of width >= 2 bytes */
static inline int is_rv_mem_ge2(uint32_t w, size_t sz) {
    if (sz == 2) {
        /* RVC: quadrant 00: c.fld(001), c.lw(010), c.ld(011), c.fsd(101), c.sw(110), c.sd(111)
         *      quadrant 10: c.fldsp(001), c.lwsp(010), c.ldsp(011), c.fsdsp(101), c.swsp(110), c.sdsp(111) */
        unsigned q = w & 3;
        if (q == 0 || q == 2) {
            unsigned f3 = (w >> 13) & 7;
            return (f3 == 1 || f3 == 2 || f3 == 3 || f3 == 5 || f3 == 6 || f3 == 7);
        }
        return 0;
    }
    unsigned op = w & 0x7f;
    if (op == 0x03 || op == 0x23) {
        /* LOAD / STORE: funct3 0=b, 4=bu (1B); 1=h, 5=hu, 2=w, 6=wu, 3=d (>=2B) */
        unsigned f3 = (w >> 12) & 7;
        return (f3 != 0 && f3 != 4);
    }
    if (op == 0x07 || op == 0x27 || op == 0x2f) {
        /* FLW/FLD, FSW/FSD, AMO */
        return 1;
    }
    return 0;
}

static void indirect_landed_cb(unsigned int vcpu, void *udata) {
    uint64_t from = qemu_plugin_u64_get(g_pending_ind, vcpu);
    uint64_t to = (uintptr_t)udata;
    /* Ignore intermediate TBs inside the same indirect branch's guarded dispatch ladder */
    if (to != 0 && to == from) return;
    qemu_plugin_u64_set(g_pending_ind, vcpu, 0);
    uint64_t pair = (from << 32) | (to & 0xffffffffULL);
    g_mutex_lock(&g_ind_lock);
    uint64_t *e = g_hash_table_lookup(g_ind_edges, &pair);
    if (e) {
        e[1]++;
    } else {
        e = g_new(uint64_t, 2);
        e[0] = pair;
        e[1] = 1;
        g_hash_table_insert(g_ind_edges, e, e);
    }
    g_mutex_unlock(&g_ind_lock);
}

static void mem_unalign_cb(unsigned int vcpu, qemu_plugin_meminfo_t info, uint64_t vaddr, void *udata) {
    (void)vcpu;
    unsigned sz = 1u << qemu_plugin_mem_size_shift(info);
    if (__builtin_expect((vaddr & (sz - 1)) != 0, 0)) {
        uint64_t gpc = (uintptr_t)udata;
        g_mutex_lock(&g_unal_lock);
        uint64_t *e = g_hash_table_lookup(g_unalign, &gpc);
        if (e) {
            e[1]++;
        } else {
            e = g_new(uint64_t, 2);
            e[0] = gpc;
            e[1] = 1;
            g_hash_table_insert(g_unalign, e, e);
        }
        g_mutex_unlock(&g_unal_lock);
    }
}

static void tb_trans_cb(qemu_plugin_id_t id, struct qemu_plugin_tb *tb) {
    (void)id;
    if (g_once_init_enter(&g_ranges_once)) {
        /* qemu_plugin_path_to_binary()/start_code() are only valid once
         * user-mode startup has completed, so do this on first translation. */
        const char *exe = qemu_plugin_path_to_binary();
        g_guest_program_path = find_guest_program(exe);
        load_main_elf_ranges(g_guest_program_path ? g_guest_program_path : exe);
        g_exe_text_lo = qemu_plugin_start_code();
        g_exe_text_hi = qemu_plugin_end_code();
        g_once_init_leave(&g_ranges_once, 1);
    }
    uint64_t tb_va = qemu_plugin_tb_vaddr(tb);
    uint64_t tb_n = qemu_plugin_tb_n_insns(tb);
    int cls = classify_tb(tb_va);
    int in_aot = (tb_va >= g_rv_base && tb_va < g_rv_base + g_map_offset);
    int in_dispatch = (tb_va >= g_rv_base + g_dispatch_start && tb_va < g_rv_base + g_map_offset);

    /* Whole-process dynamic RV64 instruction accounting: TB insn_count per TB
     * execution, emitted as inline per-vcpu scoreboard adds. */
    qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
        tb, QEMU_PLUGIN_INLINE_ADD_U64, cls_u64(CLS_TOTAL), tb_n);
    qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
        tb, QEMU_PLUGIN_INLINE_ADD_U64, cls_u64((unsigned)cls), tb_n);

    /* Track per-TB execution counts for every non-AOT-translated TB so the
     * JSON can pinpoint hot external loops/helpers.  This is one inline add
     * per TB execution, not a per-instruction callback. */
    if (cls != CLS_AOT_TRANSLATED) {
        uint32_t bytes = 0;
        for (uint64_t i = 0; i < tb_n; i++) {
            bytes += (uint32_t)qemu_plugin_insn_size(qemu_plugin_tb_get_insn(tb, i));
        }
        uint32_t slot = tb_slot_for(tb_va, (uint32_t)tb_n, bytes);
        /* Accumulate tb_n directly so re-translations with a different TB
         * length never distort rv_insns. */
        qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
            tb, QEMU_PLUGIN_INLINE_ADD_U64,
            cls_u64(CLS_FIXED_N + slot), tb_n);
    }

    if (in_dispatch) {
        /* Inside AOT indirect dispatch lookup stub: preserve pending_ind untouched */
        return;
    }

    if (!in_aot) {
        /* Outside .aot_code (import/libc/GL/runtime): resolve any pending indirect branch as to=0 */
        qemu_plugin_register_vcpu_tb_exec_cond_cb(
            tb, indirect_landed_cb, QEMU_PLUGIN_CB_NO_REGS,
            QEMU_PLUGIN_COND_NE, g_pending_ind, 0, (void *)(uintptr_t)0);
        return;
    }

    /* Inside [g_rv_base, g_rv_base + g_dispatch_start) */
    uint32_t tb_off = (uint32_t)(tb_va - g_rv_base);
    int64_t tb_idx = map_find_le(tb_off);
    uint64_t to_gpc = (tb_idx >= 0) ? g_map[tb_idx].guest_pc : 0;

    /* Conditional callback (JIT-inlined fast check) for landing after indirect branch */
    qemu_plugin_register_vcpu_tb_exec_cond_cb(
        tb, indirect_landed_cb, QEMU_PLUGIN_CB_NO_REGS,
        QEMU_PLUGIN_COND_NE, g_pending_ind, 0, (void *)(uintptr_t)to_gpc);

    int has_bb = 0;
    size_t n = qemu_plugin_tb_n_insns(tb);
    for (size_t i = 0; i < n; i++) {
        struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, i);
        uint64_t iva = qemu_plugin_insn_vaddr(insn);
        if (iva < g_rv_base || iva >= g_rv_base + g_dispatch_start) continue;
        uint32_t ioff = (uint32_t)(iva - g_rv_base);

        /* Exact match at guest instruction start: BB counting + indirect branch arming */
        int64_t eq = map_find_eq(ioff);
        if (eq >= 0) {
            const MapEntry *m = &g_map[eq];
            if ((m->flags & 2) && m->bb_id > 0 && m->bb_id <= g_num_bbs) {
                qemu_plugin_u64 slot = { g_bb_score, (size_t)m->bb_id * sizeof(uint64_t) };
                qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
                    tb, QEMU_PLUGIN_INLINE_ADD_U64, slot, 1);
                has_bb = 1;
            }
            if (m->flags & 1) {
                qemu_plugin_register_vcpu_insn_exec_inline_per_vcpu(
                    insn, QEMU_PLUGIN_INLINE_STORE_U64, g_pending_ind, (uint64_t)m->guest_pc);
            }
        }

        /* Unaligned check only on RV64 loads/stores of width >= 2B */
        size_t isz = qemu_plugin_insn_size(insn);
        uint32_t w = 0;
        if (isz <= 4 && qemu_plugin_insn_data(insn, &w, isz) == isz && is_rv_mem_ge2(w, isz)) {
            int64_t le = (eq >= 0) ? eq : map_find_le(ioff);
            if (le >= 0) {
                qemu_plugin_register_vcpu_mem_cb(
                    insn, mem_unalign_cb, QEMU_PLUGIN_CB_NO_REGS,
                    QEMU_PLUGIN_MEM_RW, (void *)(uintptr_t)g_map[le].guest_pc);
            }
        }
    }

    /* Cross-check counter: dynamic RV insns executed in TBs that carry at
     * least one PGO basic-block start.  Computed independently from bb.bin. */
    if (has_bb) {
        qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
            tb, QEMU_PLUGIN_INLINE_ADD_U64, cls_u64(CLS_BB_INSNS), tb_n);
    }
}

typedef struct {
    uint64_t pc;
    uint32_t insns;
    uint32_t bytes;
    uint64_t exec_count;
    uint64_t rv_insns;
} HotTb;

static int hot_insert(HotTb *hot, int n, const HotTb *cand)
{
    if (cand->rv_insns == 0) return n;
    int pos = n;
    for (int i = 0; i < n; i++) {
        if (cand->rv_insns > hot[i].rv_insns) { pos = i; break; }
    }
    if (pos >= 10) return n;
    int last = n < 10 ? n : 9;
    for (int i = last; i > pos; i--) hot[i] = hot[i - 1];
    hot[pos] = *cand;
    return n < 10 ? n + 1 : 10;
}

static void json_str(FILE *f, const char *s)
{
    fputc('"', f);
    for (; s && *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\') fprintf(f, "\\%c", c);
        else if (c == '\n') fputs("\\n", f);
        else if (c == '\t') fputs("\\t", f);
        else if (c < 0x20) fprintf(f, "\\u%04x", c);
        else fputc(c, f);
    }
    fputc('"', f);
}

static void write_hot_array(FILE *f, const char *name,
                            const HotTb *hot, int n)
{
    fprintf(f, "  \"%s\": [", name);
    for (int i = 0; i < n; i++) {
        fprintf(f, "%s\n    {\"pc\": \"0x%llx\", \"range_end\": \"0x%llx\", "
                   "\"tb_bytes\": %u, \"insns_per_exec\": %u, "
                   "\"exec_count\": %llu, \"rv_insns\": %llu, "
                   "\"bucket\": \"%s\"}",
                i ? "," : "",
                (unsigned long long)hot[i].pc,
                (unsigned long long)(hot[i].pc + hot[i].bytes),
                hot[i].bytes, hot[i].insns,
                (unsigned long long)hot[i].exec_count,
                (unsigned long long)hot[i].rv_insns,
                cls_name(classify_tb(hot[i].pc)));
    }
    fprintf(f, "%s]", n ? "\n  " : "");
}

static void write_breakdown_json(uint64_t total, uint64_t bb_hits_sum)
{
    uint64_t cls[CLS_FIXED_N];
    for (unsigned i = 0; i < CLS_FIXED_N; i++) {
        cls[i] = qemu_plugin_u64_sum(cls_u64(i));
    }

    HotTb hot[10];
    HotTb hot_ext[10];
    memset(hot, 0, sizeof(hot));
    memset(hot_ext, 0, sizeof(hot_ext));
    int n_hot = 0;
    int n_hot_ext = 0;

    uint32_t limit = g_tb_slot_used;
    for (uint32_t s = 0; s < limit; s++) {
        TbSlot *ts = &g_tb_slots[s];
        if (ts->pc == 0 || ts->insns == 0) continue;
        uint64_t rv_insns = qemu_plugin_u64_sum(cls_u64(CLS_FIXED_N + s));
        if (rv_insns == 0) continue;
        HotTb cand = { ts->pc, ts->insns, ts->bytes,
                       rv_insns / ts->insns, rv_insns };
        n_hot = hot_insert(hot, n_hot, &cand);
        if (classify_tb(ts->pc) != CLS_AOT_DISPATCH) {
            n_hot_ext = hot_insert(hot_ext, n_hot_ext, &cand);
        }
    }
    if (g_tb_slot_overflow) {
        for (uint32_t s = TB_SLOTS_MAX; s < TB_SLOTS_TOTAL; s++) {
            TbSlot *ts = &g_tb_slots[s];
            if (ts->pc == 0 || ts->insns == 0) continue;
            uint64_t rv_insns = qemu_plugin_u64_sum(cls_u64(CLS_FIXED_N + s));
            if (rv_insns == 0) continue;
            HotTb cand = { ts->pc, ts->insns, ts->bytes,
                           rv_insns / ts->insns, rv_insns };
            n_hot = hot_insert(hot, n_hot, &cand);
            if (classify_tb(ts->pc) != CLS_AOT_DISPATCH) {
                n_hot_ext = hot_insert(hot_ext, n_hot_ext, &cand);
            }
        }
    }

    uint64_t external_other = cls[CLS_EXT_MAIN] + cls[CLS_EXT_SHARED] +
                              cls[CLS_EXT_UNKNOWN];
    uint64_t classified = cls[CLS_AOT_TRANSLATED] + cls[CLS_AOT_DISPATCH] +
                          external_other;

    char path[640];
    snprintf(path, sizeof(path), "%s.breakdown.json", g_out_prefix);
    FILE *f = fopen(path, "w");
    if (!f) return;

    fprintf(f, "{\n");
    fprintf(f, "  \"schema\": \"rv64-pgo-breakdown-v1\",\n");
    fprintf(f, "  \"generated_unix\": %lld,\n", (long long)time(NULL));
    fprintf(f, "  \"total_rv_insns\": %llu,\n", (unsigned long long)total);
    fprintf(f, "  \"aot_translated\": %llu,\n", (unsigned long long)cls[CLS_AOT_TRANSLATED]);
    fprintf(f, "  \"aot_dispatch_runtime\": %llu,\n", (unsigned long long)cls[CLS_AOT_DISPATCH]);
    fprintf(f, "  \"external_main_runtime\": %llu,\n", (unsigned long long)cls[CLS_EXT_MAIN]);
    fprintf(f, "  \"external_shared_objects\": %llu,\n", (unsigned long long)cls[CLS_EXT_SHARED]);
    fprintf(f, "  \"external_other_unknown\": %llu,\n", (unsigned long long)cls[CLS_EXT_UNKNOWN]);
    fprintf(f, "  \"external_other\": %llu,\n", (unsigned long long)external_other);
    fprintf(f, "  \"classified_sum\": %llu,\n", (unsigned long long)classified);
    fprintf(f, "  \"sum_matches_total\": %s,\n", classified == total ? "true" : "false");
    fprintf(f, "  \"bb_insns_sum\": %llu,\n", (unsigned long long)cls[CLS_BB_INSNS]);
    fprintf(f, "  \"bb_hits_sum\": %llu,\n", (unsigned long long)bb_hits_sum);
    fprintf(f, "  \"num_bbs\": %llu,\n", (unsigned long long)g_num_bbs);
    fprintf(f, "  \"num_aot_map_entries\": %llu,\n", (unsigned long long)g_num_entries);
    fprintf(f, "  \"aot_rv_base\": \"0x%llx\",\n", (unsigned long long)g_rv_base);
    fprintf(f, "  \"aot_dispatch_start\": \"0x%llx\",\n",
            (unsigned long long)(g_rv_base + g_dispatch_start));
    fprintf(f, "  \"aot_map_end\": \"0x%llx\",\n",
            (unsigned long long)(g_rv_base + g_map_offset));
    fprintf(f, "  \"main_is_et_exec\": %s,\n", g_main_is_et_exec ? "true" : "false");
    fprintf(f, "  \"guest_program\": ");
    json_str(f, g_guest_program_path ? g_guest_program_path : "");
    fprintf(f, ",\n");
    fprintf(f, "  \"exe_text_range\": [\"0x%llx\", \"0x%llx\"],\n",
            (unsigned long long)g_exe_text_lo, (unsigned long long)g_exe_text_hi);
    fprintf(f, "  \"main_exec_ranges\": [");
    for (unsigned i = 0; i < g_main_exec_n; i++) {
        fprintf(f, "%s{\"lo\": \"0x%llx\", \"hi\": \"0x%llx\"}",
                i ? ", " : "",
                (unsigned long long)g_main_exec[i].lo,
                (unsigned long long)g_main_exec[i].hi);
    }
    fprintf(f, "],\n");
    fprintf(f, "  \"dso_vaddr_range\": [\"0x%llx\", \"0x%llx\"],\n",
            (unsigned long long)GUEST_DSO_LO, (unsigned long long)GUEST_DSO_HI);
    fprintf(f, "  \"address_space_note\": ");
    json_str(f,
        "All buckets count TB-entry RV64 instructions using guest virtual "
        "addresses from the QEMU plugin API (host /proc/self/maps is never "
        "consulted). aot_dispatch_runtime covers the AOT tail region "
        "[aot_dispatch_start, aot_map_end), which includes shared tail stubs "
        "(fallbacks, flags, NaN recovery, memory/FIR stubs, and indirect "
        "dispatch). main_exec_ranges are ET_EXEC PT_LOAD PF_X segments; "
        "ld-linux/DSOs map in [dso_vaddr_range].");
    fprintf(f, ",\n");
    fprintf(f, "  \"top_tb_list_approximate\": %s,\n",
            g_tb_slot_overflow ? "true" : "false");
    write_hot_array(f, "top_non_translated_tbs", hot, n_hot);
    fprintf(f, ",\n");
    write_hot_array(f, "top_external_tbs", hot_ext, n_hot_ext);
    fprintf(f, "\n}\n");
    fclose(f);
}

static void atexit_cb(qemu_plugin_id_t id, void *udata) {
    (void)id; (void)udata;
    char path[640];

    /* 1. Dump non-zero BB counts: binary pairs <uint32_t bb_id, uint64_t hits> */
    snprintf(path, sizeof(path), "%s.bb.bin", g_out_prefix);
    FILE *f = fopen(path, "wb");
    uint64_t bb_hits_sum = 0;
    if (f) {
        struct __attribute__((packed)) { uint32_t id; uint64_t hits; } rec;
        for (uint64_t b = 1; b <= g_num_bbs; b++) {
            qemu_plugin_u64 slot = { g_bb_score, (size_t)b * sizeof(uint64_t) };
            uint64_t h = qemu_plugin_u64_sum(slot);
            if (h) {
                rec.id = (uint32_t)b;
                rec.hits = h;
                fwrite(&rec, sizeof(rec), 1, f);
                bb_hits_sum += h;
            }
        }
        fclose(f);
    }

    /* 2. Dump indirect edges: "<from_hex> <to_hex> <hits>\n" */
    snprintf(path, sizeof(path), "%s.ind.txt", g_out_prefix);
    f = fopen(path, "w");
    if (f) {
        GHashTableIter it;
        gpointer val;
        g_hash_table_iter_init(&it, g_ind_edges);
        while (g_hash_table_iter_next(&it, NULL, &val)) {
            uint64_t *r = val;
            fprintf(f, "%lx %lx %lu\n", (unsigned long)(r[0] >> 32),
                    (unsigned long)(r[0] & 0xffffffffULL), (unsigned long)r[1]);
        }
        fclose(f);
    }

    /* 3. Dump unaligned PCs: "<gpc_hex> <hits>\n" */
    snprintf(path, sizeof(path), "%s.unal.txt", g_out_prefix);
    f = fopen(path, "w");
    if (f) {
        GHashTableIter it;
        gpointer val;
        g_hash_table_iter_init(&it, g_unalign);
        while (g_hash_table_iter_next(&it, NULL, &val)) {
            uint64_t *r = val;
            fprintf(f, "%lx %lu\n", (unsigned long)r[0], (unsigned long)r[1]);
        }
        fclose(f);
    }

    /* 4. Whole-process dynamic RV64 instruction breakdown. */
    uint64_t total = qemu_plugin_u64_sum(cls_u64(CLS_TOTAL));
    write_breakdown_json(total, bb_hits_sum);
    g_free(g_guest_program_path);
    g_guest_program_path = NULL;

    g_hash_table_destroy(g_ind_edges);
    g_hash_table_destroy(g_unalign);
    g_hash_table_destroy(g_tb_slot_map);
    free(g_tb_slots);
    qemu_plugin_scoreboard_free(g_cls_score);
    qemu_plugin_scoreboard_free(g_bb_score);
    qemu_plugin_scoreboard_free(g_ind_score);
    free(g_map);
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info,
                                           int argc, char **argv) {
    (void)info;
    const char *map_path = NULL;
    const char *out_prefix = NULL;
    for (int i = 0; i < argc; i++) {
        if (!strncmp(argv[i], "map=", 4)) map_path = argv[i] + 4;
        else if (!strncmp(argv[i], "out=", 4)) out_prefix = argv[i] + 4;
    }
    if (!map_path || !out_prefix) {
        fprintf(stderr, "rv64_pgo_plugin: require map=<rv_map.bin>,out=<prefix>\n");
        return -1;
    }
    snprintf(g_out_prefix, sizeof(g_out_prefix), "%s", out_prefix);

    FILE *f = fopen(map_path, "rb");
    if (!f) { perror("fopen rv_map.bin"); return -1; }
    uint64_t hdr[6];
    if (fread(hdr, sizeof(uint64_t), 6, f) != 6 || hdr[0] != 0x50474F4D41503031ULL) {
        fprintf(stderr, "rv64_pgo_plugin: bad rv_map.bin header\n");
        fclose(f);
        return -1;
    }
    g_rv_base = hdr[1];
    g_dispatch_start = hdr[2];
    g_map_offset = hdr[3];
    g_num_entries = hdr[4];
    g_num_bbs = hdr[5];
    g_map = malloc(g_num_entries * sizeof(MapEntry));
    if (!g_map || fread(g_map, sizeof(MapEntry), g_num_entries, f) != g_num_entries) {
        fprintf(stderr, "rv64_pgo_plugin: truncated rv_map.bin\n");
        fclose(f);
        return -1;
    }
    fclose(f);

    /* Guest address-space description for the breakdown classifier is parsed
     * lazily on the first TB translation (path_to_binary is not valid during
     * qemu_plugin_install in linux-user mode). */

    size_t cls_elems = (size_t)CLS_FIXED_N + TB_SLOTS_TOTAL;
    g_cls_score = qemu_plugin_scoreboard_new(cls_elems * sizeof(uint64_t));
    g_tb_slots = g_new0(TbSlot, TB_SLOTS_TOTAL);
    g_tb_slot_map = g_hash_table_new(g_direct_hash, g_direct_equal);
    g_tb_slot_used = 0;
    g_tb_slot_overflow = 0;

    g_bb_score = qemu_plugin_scoreboard_new((size_t)(g_num_bbs + 1) * sizeof(uint64_t));
    g_ind_score = qemu_plugin_scoreboard_new(sizeof(uint64_t));
    g_pending_ind = qemu_plugin_scoreboard_u64(g_ind_score);
    g_ind_edges = g_hash_table_new_full(g_int64_hash, g_int64_equal, g_free, NULL);
    g_unalign = g_hash_table_new_full(g_int64_hash, g_int64_equal, g_free, NULL);

    qemu_plugin_register_vcpu_tb_trans_cb(id, tb_trans_cb);
    qemu_plugin_register_atexit_cb(id, atexit_cb, NULL);
    return 0;
}
