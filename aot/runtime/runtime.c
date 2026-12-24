#define _GNU_SOURCE
#include "abi.h"
#include "audio_hw_backend.h"
#include "mem_zbb.h"

#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <inttypes.h>
#include <link.h>
#include <locale.h>
#include <math.h>
#include <float.h>
#include <signal.h>
#include <stdatomic.h>
#include <pthread.h>
#include <sys/auxv.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>

_Static_assert(offsetof(struct aot_state, nzcv) == AOT_NZCV &&
               offsetof(struct aot_state, exclusive) == AOT_EXCL &&
               offsetof(struct aot_state, exclusive_word) == AOT_EXCL_WORD &&
               offsetof(struct aot_state, cache_live) == AOT_CACHE_LIVE &&
               offsetof(struct aot_state, audio_resample) == AOT_AUDIO_RESAMPLE &&
               offsetof(struct aot_state, v) == AOT_VECTOR_STATE &&
               offsetof(struct aot_state, helper) == AOT_HELPER &&
               offsetof(struct aot_state, import) == AOT_IMPORT &&
               offsetof(struct aot_state, fault) == AOT_FAULT, "guest state layout changed");

extern const struct aot_image aot_image;
extern const struct aot_import aot_imports[];
extern const unsigned char aot_code[];
extern const uint8_t aot_cached_gprs[AOT_CACHE_SLOTS];
extern const struct aot_fp_signal_range aot_fp_signals[];
extern const uint64_t aot_fp_signal_count;
extern const uint32_t aot_fp_signal_nan[2];

void aot_enter(struct aot_state *, const void *);
void aot_native_call(struct aot_state *, void *, int);
void aot_native_call_int(struct aot_state *, void *);
void aot_helper(struct aot_state *, uint32_t, uint64_t);
static struct import_binding {
    _Atomic(void *) address;
    enum aot_import_kind kind;
    uint8_t sext_mask;
} *bindings;
static void **integer_imports;
static const char *trace_imports_path;
static _Atomic(uint64_t) *trace_import_hits;
static _Atomic(uint64_t) *trace_import_first_lr;
static _Atomic(uint64_t) trace_syscall_hits[512];
static _Atomic(int) trace_imports_dumped;

static void dump_import_trace(void)
{
    if (!trace_imports_path || !trace_import_hits) return;
    if (atomic_exchange_explicit(&trace_imports_dumped, 1, memory_order_acq_rel)) return;
    FILE *f = fopen(trace_imports_path, "w");
    if (!f) return;
    fprintf(f, "kind\tname\thits\tfirst_lr\n");
    for (size_t i = 0; i < aot_image.import_count; ++i) {
        if (aot_imports[i].slot) {
            fprintf(f, "data\t%s\t1\t0x0\n", aot_imports[i].name);
            continue;
        }
        uint64_t hits = atomic_load_explicit(&trace_import_hits[i], memory_order_relaxed);
        if (!hits) continue;
        uint64_t lr = atomic_load_explicit(&trace_import_first_lr[i], memory_order_relaxed);
        fprintf(f, "func\t%s\t%" PRIu64 "\t0x%" PRIx64 "\n", aot_imports[i].name, hits, lr);
    }
    for (size_t nr = 0; nr < 512; ++nr) {
        uint64_t hits = atomic_load_explicit(&trace_syscall_hits[nr], memory_order_relaxed);
        if (hits) fprintf(f, "syscall\tnr_%zu\t%" PRIu64 "\t0x0\n", nr, hits);
    }
    fclose(f);
}
extern const unsigned char __start_aot_memory[], __stop_aot_memory[];

static int in_memory_primitive(uintptr_t pc)
{
    return pc >= (uintptr_t)__start_aot_memory && pc < (uintptr_t)__stop_aot_memory;
}

static void *integer_leaf_import(const char *name)
{
    static const struct { const char *name; void *fn; } leaves[] = {
#define MEMORY_ENTRY(fn) {#fn, aot_##fn},
        AOT_MEMORY_FUNCTIONS(MEMORY_ENTRY)
#undef MEMORY_ENTRY
        {"bcmp", aot_memcmp},
        {"malloc", NULL}, {"free", NULL}, {"realloc", NULL}, {"calloc", NULL},
        {"posix_memalign", NULL}, {"aligned_alloc", NULL},
        {"strchr", NULL}, {"strrchr", NULL},
        {"strncmp", NULL}, {"strncpy", NULL}, {"strcpy", NULL}, {"strnlen", NULL},
        {"clock_gettime", NULL}, {"gettimeofday", NULL}, {"nanosleep", NULL}, {"sched_yield", NULL},
        {"pthread_mutex_lock", NULL}, {"pthread_mutex_unlock", NULL}, {"pthread_mutex_trylock", NULL},
        {"pthread_cond_signal", NULL}, {"pthread_cond_broadcast", NULL}, {"pthread_cond_wait", NULL},
        {"pthread_rwlock_rdlock", NULL}, {"pthread_rwlock_wrlock", NULL}, {"pthread_rwlock_unlock", NULL},
        {"pthread_self", NULL}, {"__errno_location", NULL},
        {"__ctype_b_loc", NULL}, {"__ctype_tolower_loc", NULL},
    };
    for (size_t i = 0; i < sizeof(leaves) / sizeof(leaves[0]); ++i)
        if (!strcmp(name, leaves[i].name))
            return leaves[i].fn ? leaves[i].fn : dlsym(RTLD_DEFAULT, name);
    return NULL;
}

static enum aot_import_kind import_kind(const char *name)
{
    static const struct { const char *name; enum aot_import_kind kind; } special[] = {
        {"open", AOT_OPEN}, {"openat", AOT_OPENAT}, {"mkostemp", AOT_MKOSTEMP}, {"fcntl", AOT_FCNTL},
        {"sigaction", AOT_SIGACTION}, {"signal", AOT_SIGNAL}, {"pthread_once", AOT_PTHREAD_ONCE},
        {"__cxa_atexit", AOT_ATEXIT}, {"__cxa_thread_atexit_impl", AOT_THREAD_ATEXIT},
        {"pthread_create", AOT_PTHREAD_CREATE}, {"qsort", AOT_QSORT},
        {"scandir", AOT_SCANDIR}, {"scandir64", AOT_SCANDIR}, {"_dl_find_object", AOT_DL_FIND_OBJECT},
        {"dladdr", AOT_DLADDR}, {"dl_iterate_phdr", AOT_DL_ITERATE_PHDR},
        {"getauxval", AOT_GETAUXVAL}, {"__getauxval", AOT_GETAUXVAL},
        {"_setjmp", AOT_SETJMP}, {"__sigsetjmp", AOT_SIGSETJMP},
        {"longjmp", AOT_LONGJMP}, {"_longjmp", AOT_LONGJMP}, {"siglongjmp", AOT_LONGJMP},
        {"floorl", AOT_FLOORL}, {"fmodl", AOT_FMODL}, {"strtold_l", AOT_STRTOLD_L},
        {"printf", AOT_PRINTF}, {"fprintf", AOT_FPRINTF}, {"vfprintf", AOT_VFPRINTF},
        {"sprintf", AOT_SPRINTF}, {"snprintf", AOT_SNPRINTF}, {"vsnprintf", AOT_VSNPRINTF},
    };
    for (size_t i = 0; i < sizeof(special) / sizeof(special[0]); ++i)
        if (!strcmp(name, special[i].name)) return special[i].kind;
    static const char *const floats[] = {
        "acosf", "asinf", "atan2f", "atanf", "cosf", "expf", "fmodf", "hypotf", "ldexpf", "log10f", "logf",
        "modff", "powf", "scalbnf", "sincosf", "sinf", "tanf",
    };
    for (size_t i = 0; i < sizeof(floats) / sizeof(floats[0]); ++i)
        if (!strcmp(name, floats[i])) return AOT_NATIVE_FLOAT;
    return AOT_NATIVE;
}

/* AArch64 32-bit int args arrive zero-extended in x[i]; RV64 LP64D expects sign-extension. */
static uint8_t import_sext_mask(const char *name)
{
    static const struct { const char *name; uint8_t mask; } table[] = {
        {"ldexp", 1u << 0}, {"ldexpf", 1u << 0}, {"scalbn", 1u << 0}, {"scalbnf", 1u << 0},
        {"poll", 1u << 2}, {"waitpid", 1u << 0}, {"kill", 1u << 0}, {"setpriority", 1u << 2},
        {"fchmodat", 1u << 0}, {"unlinkat", 1u << 0}, {"utimensat", 1u << 0}, {"mmap", 1u << 4},
        {"ungetc", 1u << 0}, {"tolower", 1u << 0}, {"toupper", 1u << 0},
        {"isalnum", 1u << 0}, {"isalpha", 1u << 0}, {"iscntrl", 1u << 0}, {"isdigit", 1u << 0},
        {"isgraph", 1u << 0}, {"islower", 1u << 0}, {"isprint", 1u << 0}, {"ispunct", 1u << 0},
        {"isspace", 1u << 0}, {"isupper", 1u << 0}, {"isxdigit", 1u << 0},
    };
    for (size_t i = 0; i < sizeof(table) / sizeof(table[0]); ++i)
        if (!strcmp(name, table[i].name)) return table[i].mask;
    return 0;
}

static _Noreturn void fatal_unmapped(struct aot_state *s, uint64_t pc)
{
    fprintf(stderr, "aot: unmapped call/jump address 0x%" PRIx64 " (guest LR 0x%" PRIx64 ")\n",
            pc, s->x[30]);
    exit(126);
}

static const void *host_pc(struct aot_state *s, uintptr_t pc)
{
    if (pc >= (uintptr_t)aot_code && pc - (uintptr_t)aot_code < aot_image.map_offset)
        return (const void *)pc;
    uint64_t off = pc - aot_image.lo;
    if ((off & 3) || off / 4 >= aot_image.count) fatal_unmapped(s, pc);
    const uint32_t *map = (const uint32_t *)(aot_code + aot_image.map_offset);
    return aot_code + map[off / 4];
}

static _Thread_local struct aot_state *current;
static _Thread_local struct aot_state *thread_root;
static pthread_key_t thread_key;
static const size_t stack_size = 16 * 1024 * 1024;
static _Thread_local uint64_t once_pc;

static void invoke(struct aot_state *s, uint64_t pc);
static void init_state(struct aot_state *s);
extern int __cxa_atexit(void (*)(void *), void *, void *);
extern int __cxa_thread_atexit_impl(void (*)(void *), void *, void *);

static uint64_t callback(uint64_t pc, uint64_t a, uint64_t b, uint64_t c)
{
    struct aot_state *parent = current ? current : thread_root;
    if (!parent) abort();
    struct aot_state guest = *parent;
    guest.x[0] = a;
    guest.x[1] = b;
    guest.x[2] = c;
    invoke(&guest, pc);
    return guest.x[0];
}

static void once_callback(void) { callback(once_pc, 0, 0, 0); }

struct callback_arg { uint64_t pc, arg; };
static void exit_callback(void *opaque)
{
    struct callback_arg arg = *(struct callback_arg *)opaque;
    free(opaque);
    callback(arg.pc, arg.arg, 0, 0);
}

static void cleanup_thread(void *opaque)
{
    struct aot_state *s = opaque;
    munmap((void *)(uintptr_t)(s->x[31] + 4096 - stack_size), stack_size);
    free((void *)(uintptr_t)s->tpidr);
    free(s);
}

static void *thread_callback(void *opaque)
{
    struct callback_arg arg = *(struct callback_arg *)opaque;
    free(opaque);
    thread_root = calloc(1, sizeof(*thread_root));
    if (!thread_root) abort();
    init_state(thread_root);
    if (pthread_setspecific(thread_key, thread_root) != 0) abort();
    return (void *)(uintptr_t)callback(arg.pc, arg.arg, 0, 0);
}

static _Thread_local uint64_t cmp_pc;
static int sort_callback(const void *a, const void *b)
{
    return (int)callback(cmp_pc, (uintptr_t)a, (uintptr_t)b, 0);
}

static _Thread_local uint64_t scandir_filter_pc;
static _Thread_local uint64_t scandir_cmp_pc;
static int scandir_filter_cb(const struct dirent *d)
{
    return (int)callback(scandir_filter_pc, (uintptr_t)d, 0, 0);
}
static int scandir_cmp_cb(const struct dirent **a, const struct dirent **b)
{
    return (int)callback(scandir_cmp_pc, (uintptr_t)a, (uintptr_t)b, 0);
}

static const char *guest_path;
static struct link_map guest_link;
static struct dl_find_object guest_object;
extern void *__dso_handle;

static void init_unwind(void)
{
    const Elf64_Phdr *phdr = (const Elf64_Phdr *)(uintptr_t)aot_image.phdr;
    guest_link.l_addr = AOT_GUEST_BASE;
    guest_link.l_name = (char *)guest_path;
    guest_object.dlfo_map_start = (void *)(uintptr_t)AOT_GUEST_BASE;
    guest_object.dlfo_link_map = &guest_link;
    uintptr_t end = AOT_GUEST_BASE;
    for (size_t i = 0; i < aot_image.phnum; ++i) {
        uintptr_t va = AOT_GUEST_BASE + phdr[i].p_vaddr;
        if (phdr[i].p_type == PT_DYNAMIC) guest_link.l_ld = (void *)va;
        else if (phdr[i].p_type == PT_GNU_EH_FRAME) guest_object.dlfo_eh_frame = (void *)va;
        else if (phdr[i].p_type == PT_LOAD && va + phdr[i].p_memsz > end) end = va + phdr[i].p_memsz;
    }
    guest_object.dlfo_map_end = (void *)end;
}

static int guest_addr(uint64_t pc)
{
    return pc >= AOT_GUEST_BASE && pc < (uintptr_t)guest_object.dlfo_map_end;
}

struct arm_jmp {
    uint64_t x[12], sp, d[8];
    int save_mask;
    sigset_t mask;
};

static void guest_jump_buffer(struct aot_state *s, enum aot_import_kind kind)
{
    uint64_t *x = s->x;
    if (kind != AOT_LONGJMP) {
        struct arm_jmp *j = (void *)(uintptr_t)x[0];
        memcpy(j->x, x + 19, sizeof(j->x));
        j->sp = x[31];
        for (size_t i = 0; i < 8; ++i) j->d[i] = s->v[i + 8][0];
        j->save_mask = kind == AOT_SIGSETJMP && x[1] && pthread_sigmask(SIG_BLOCK, NULL, &j->mask) == 0;
        x[0] = 0;
    } else {
        const struct arm_jmp *j = (const void *)(uintptr_t)x[0];
        if (j->save_mask) pthread_sigmask(SIG_SETMASK, &j->mask, NULL);
        memcpy(x + 19, j->x, sizeof(j->x));
        x[31] = j->sp;
        for (size_t i = 0; i < 8; ++i) s->v[i + 8][0] = j->d[i];
        x[0] = (uint32_t)x[1] ? (uint32_t)x[1] : 1;
    }
}

// Linux/AArch64 uses the older ARM encodings for these four open flags.
static int open_flags(int arm, int to_host)
{
    static const int pairs[][2] = {
        {040000, O_DIRECTORY}, {0100000, O_NOFOLLOW}, {0200000, O_DIRECT}, {0400000, 0100000}
    };
    int result = arm & ~0740000;
    unsigned from = !to_host;
    for (unsigned i = 0; i < sizeof(pairs) / sizeof(pairs[0]); ++i)
        if (arm & pairs[i][from]) result |= pairs[i][!from];
    return result;
}

static _Atomic(uint64_t) signal_pc[NSIG];
static _Atomic(unsigned) signal_flags[NSIG];

struct arm_signal_context {
    uint64_t flags, link;
    stack_t stack;
    sigset_t mask;
    _Alignas(16) struct {
        uint64_t fault, regs[31], sp, pc, pstate;
        _Alignas(16) unsigned char extensions[4096];
    } machine;
};

struct arm_fpsimd_context {
    uint32_t magic, size, fpsr, fpcr;
    uint64_t v[32][2];
};

static void snapshot_fp_run(struct arm_fpsimd_context *fp, const ucontext_t *native)
{
    uintptr_t pc = native->uc_mcontext.__gregs[REG_PC] - (uintptr_t)aot_code;
    // Recovery runs inline with respect to guest code. Its RV return address
    // points right after the call, which for the last RV op of a guest
    // instruction would land in the next half-open [first, limit) range, so
    // step back one byte to locate the calling instruction's snapshot.
    if (pc >= aot_fp_signal_nan[0] && pc < aot_fp_signal_nan[1]) {
        uintptr_t ra = native->uc_mcontext.__gregs[REG_RA];
        if (ra > (uintptr_t)aot_code)
            pc = (ra - (uintptr_t)aot_code) - 1;
    }
    size_t lo = 0, hi = aot_fp_signal_count;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        const struct aot_fp_signal_range *range = &aot_fp_signals[mid];
        if (pc < range->first) hi = mid;
        else if (pc >= range->limit) lo = mid + 1;
        else {
            const unsigned long long *f = native->uc_mcontext.__fpregs.__d.__f;
            for (unsigned i = 0; i < range->count; ++i) {
                uint16_t slot = range->slots[i];
                unsigned dst = slot & 31;
                uint64_t low = f[(slot >> 5) & 31];
                if (range->width != 8) low = (uint32_t)low;
                if (!range->width) low |= f[slot >> 10] << 32;
                fp->v[dst][0] = low;
                fp->v[dst][1] = 0;
            }
            return;
        }
    }
}

static void guest_signal(int sig, siginfo_t *info, void *native_context)
{
    uint64_t pc = atomic_load_explicit(&signal_pc[sig], memory_order_relaxed);
    unsigned flags = atomic_load_explicit(&signal_flags[sig], memory_order_relaxed);
    if (pc < 2) return;
    if (flags & SA_RESETHAND) atomic_store_explicit(&signal_pc[sig], 0, memory_order_relaxed);
    ucontext_t *native = native_context;
    struct aot_state *parent = current ? current : thread_root;
    uintptr_t host_ip = native->uc_mcontext.__gregs[REG_PC];
    if (parent && parent->cache_live &&
        (host_ip - (uintptr_t)aot_code < aot_image.map_offset || in_memory_primitive(host_ip))) {
        for (size_t i = 0; i < AOT_CACHE_SLOTS && aot_cached_gprs[i] != AOT_UNCACHED; ++i)
            parent->x[aot_cached_gprs[i]] = native->uc_mcontext.__gregs[aot_cache_hosts[i]];
    }
    if (!(flags & SA_SIGINFO)) {
        callback(pc, sig, 0, 0);
        return;
    }
    struct arm_signal_context context = {
        .stack = native->uc_stack, .mask = native->uc_sigmask,
    };
    if (parent) {
        memcpy(context.machine.regs, parent->x, sizeof(context.machine.regs));
        context.machine.sp = parent->x[31];
        context.machine.pc = parent->x[30];
        context.machine.pstate = parent->nzcv << 28;
        struct arm_fpsimd_context fp = {
            .magic = 0x46508001, .size = sizeof(fp), .fpcr = parent->fpcr,
            .fpsr = parent->fpsr | aot_reverse_fp_flags(native->uc_mcontext.__fpregs.__d.__fcsr),
        };
        memcpy(fp.v, parent->v, sizeof(fp.v));
        snapshot_fp_run(&fp, native);
        memcpy(context.machine.extensions, &fp, sizeof(fp));
    }
    if (sig == SIGSEGV || sig == SIGBUS || sig == SIGILL || sig == SIGTRAP || sig == SIGFPE)
        context.machine.fault = (uintptr_t)info->si_addr;
    callback(pc, sig, (uintptr_t)info, (uintptr_t)&context);
}

static int install_signal(int sig, const struct sigaction *guest, struct sigaction *old)
{
    if (sig <= 0 || sig >= NSIG) { errno = EINVAL; return -1; }
    struct sigaction host;
    uint64_t prev_pc = atomic_load_explicit(&signal_pc[sig], memory_order_relaxed);
    unsigned prev_flags = atomic_load_explicit(&signal_flags[sig], memory_order_relaxed);
    if (guest) {
        host = *guest;
        uintptr_t pc = (uintptr_t)host.sa_sigaction;
        atomic_store_explicit(&signal_pc[sig], pc, memory_order_relaxed);
        atomic_store_explicit(&signal_flags[sig], (unsigned)host.sa_flags, memory_order_relaxed);
        if (pc > 1) {
            host.sa_sigaction = guest_signal;
            host.sa_flags |= SA_SIGINFO;
        }
    }
    int result = sigaction(sig, guest ? &host : NULL, old);
    if (result && guest) {
        atomic_store_explicit(&signal_pc[sig], prev_pc, memory_order_relaxed);
        atomic_store_explicit(&signal_flags[sig], prev_flags, memory_order_relaxed);
    }
    if (!result && old && old->sa_sigaction == guest_signal) {
        old->sa_sigaction = (void *)(uintptr_t)prev_pc;
        old->sa_flags = prev_flags;
    }
    return result;
}

// AAPCS64 uses a vector register for IEEE binary128. LP64D uses an
// integer pair, so let the native compiler construct the libm call.
static void quad_import(struct aot_state *s, enum aot_import_kind kind)
{
    _Static_assert(sizeof(long double) == 16 && LDBL_MANT_DIG == 113, "requires IEEE binary128");
    long double a, b, result;
    if (kind == AOT_FLOORL) {
        memcpy(&a, s->v[0], sizeof(a));
        result = floorl(a);
    } else if (kind == AOT_FMODL) {
        memcpy(&a, s->v[0], sizeof(a));
        memcpy(&b, s->v[1], sizeof(b));
        result = fmodl(a, b);
    } else {
        result = strtold_l((const void *)(uintptr_t)s->x[0], (void *)(uintptr_t)s->x[1],
                           (locale_t)(uintptr_t)s->x[2]);
    }
    memcpy(s->v[0], &result, sizeof(result));
}

static __attribute__((noinline)) int bridge(struct aot_state *s, enum aot_import_kind kind)
{
    uint64_t *x = s->x;
    switch (kind) {
    case AOT_NATIVE: case AOT_NATIVE_FLOAT: return 0;
    case AOT_OPEN: case AOT_OPENAT: {
        unsigned index = kind == AOT_OPENAT;
        int dirfd = index ? (int)x[0] : AT_FDCWD;
        x[0] = openat(dirfd, (const char *)(uintptr_t)x[index], open_flags((int)x[index + 1], 1),
                      (mode_t)x[index + 2]);
        break;
    }
    case AOT_MKOSTEMP:
        x[0] = mkostemp((char *)(uintptr_t)x[0], open_flags((int)x[1], 1));
        break;
    case AOT_FCNTL: {
        if ((int)x[1] != F_SETFL && (int)x[1] != F_GETFL) return 0;
        int result = fcntl((int)x[0], (int)x[1], open_flags((int)x[2], 1));
        x[0] = result >= 0 && (int)x[1] == F_GETFL ? open_flags(result, 0) : result;
        break;
    }
    case AOT_SIGACTION:
        x[0] = install_signal((int)x[0], (const void *)(uintptr_t)x[1], (void *)(uintptr_t)x[2]);
        break;
    case AOT_SIGNAL: {
        struct sigaction action = {.sa_handler = (void *)(uintptr_t)x[1], .sa_flags = SA_RESTART}, old;
        sigemptyset(&action.sa_mask);
        sigaddset(&action.sa_mask, (int)x[0]);
        x[0] = install_signal((int)x[0], &action, &old) ? (uintptr_t)SIG_ERR : (uintptr_t)old.sa_handler;
        break;
    }
    case AOT_PTHREAD_ONCE: {
        uint64_t prior = once_pc;
        once_pc = x[1];
        x[0] = pthread_once((pthread_once_t *)(uintptr_t)x[0], once_callback);
        once_pc = prior;
        break;
    }
    case AOT_ATEXIT: case AOT_THREAD_ATEXIT: {
        struct callback_arg *arg = malloc(sizeof(*arg));
        if (!arg) {
            x[0] = -1;
        } else {
            *arg = (struct callback_arg){x[0], x[1]};
            // Glibc's thread finalizer needs the host object's loader handle.
            int ret = kind == AOT_THREAD_ATEXIT
                ? __cxa_thread_atexit_impl(exit_callback, arg, &__dso_handle)
                : __cxa_atexit(exit_callback, arg, (void *)(uintptr_t)x[2]);
            if (ret) free(arg);
            x[0] = ret;
        }
        break;
    }
    case AOT_PTHREAD_CREATE: {
        struct callback_arg *arg = malloc(sizeof(*arg));
        if (!arg) x[0] = EAGAIN;
        else {
            *arg = (struct callback_arg){x[2], x[3]};
            int ret = pthread_create((pthread_t *)(uintptr_t)x[0],
                (const pthread_attr_t *)(uintptr_t)x[1], thread_callback, arg);
            if (ret) free(arg);
            x[0] = ret;
        }
        break;
    }
    case AOT_QSORT: {
        uint64_t prior = cmp_pc;
        cmp_pc = x[3];
        qsort((void *)(uintptr_t)x[0], x[1], x[2], sort_callback);
        cmp_pc = prior;
        break;
    }
    case AOT_SCANDIR: {
        uint64_t pf = scandir_filter_pc, pc_old = scandir_cmp_pc;
        scandir_filter_pc = x[2];
        scandir_cmp_pc = x[3];
        x[0] = (uint64_t)(int64_t)scandir(
            (const char *)(uintptr_t)x[0],
            (struct dirent ***)(uintptr_t)x[1],
            x[2] ? scandir_filter_cb : NULL,
            x[3] ? scandir_cmp_cb : NULL);
        scandir_filter_pc = pf;
        scandir_cmp_pc = pc_old;
        break;
    }
    case AOT_DL_FIND_OBJECT: {
        struct dl_find_object *obj = (void *)(uintptr_t)x[1];
        if (guest_addr(x[0])) {
            *obj = guest_object;
            x[0] = 0;
        } else x[0] = _dl_find_object((void *)(uintptr_t)x[0], obj);
        break;
    }
    case AOT_DLADDR: {
        if (!guest_addr(x[0])) return 0;
        Dl_info *info = (void *)(uintptr_t)x[1];
        *info = (Dl_info){.dli_fname = guest_path, .dli_fbase = (void *)AOT_GUEST_BASE};
        x[0] = 1;
        break;
    }
    case AOT_DL_ITERATE_PHDR: {
        struct dl_phdr_info info = {.dlpi_addr = AOT_GUEST_BASE, .dlpi_name = "",
            .dlpi_phdr = (const Elf64_Phdr *)(uintptr_t)aot_image.phdr, .dlpi_phnum = aot_image.phnum,
            .dlpi_adds = 1, .dlpi_tls_data = (void *)(uintptr_t)s->tpidr};
        x[0] = callback(x[0], (uintptr_t)&info, sizeof(info), x[1]);
        break;
    }
    case AOT_GETAUXVAL:
        x[0] = x[0] == AT_HWCAP ? 3ul | (1ul << 8) : x[0] == AT_HWCAP2 ? 0 : getauxval(x[0]);
        break;
    case AOT_SETJMP: case AOT_SIGSETJMP: case AOT_LONGJMP:
        guest_jump_buffer(s, kind);
        break;
    case AOT_FLOORL: case AOT_FMODL: case AOT_STRTOLD_L:
        quad_import(s, kind);
        break;
    case AOT_PRINTF: case AOT_FPRINTF: case AOT_VFPRINTF: case AOT_SPRINTF: case AOT_SNPRINTF: case AOT_VSNPRINTF:
        aot_format(s, kind);
        break;
    }
    return 1;
}

static void native_import(struct aot_state *s, size_t id)
{
    if (id >= aot_image.import_count || aot_imports[id].slot)
        fatal_unmapped(s, AOT_IMPORT_BASE + id);
    if (__builtin_expect(trace_import_hits != NULL, 0)) {
        if (atomic_fetch_add_explicit(&trace_import_hits[id], 1, memory_order_relaxed) == 0) {
            uint64_t lr = s->x[30] >= AOT_GUEST_BASE ? s->x[30] - AOT_GUEST_BASE : s->x[30];
            atomic_store_explicit(&trace_import_first_lr[id], lr, memory_order_relaxed);
        }
        const char *tname = aot_imports[id].name;
        if (!strcmp(tname, "syscall")) {
            uint64_t nr = s->x[0];
            if (nr < 512)
                atomic_fetch_add_explicit(&trace_syscall_hits[nr], 1, memory_order_relaxed);
        } else if (!strcmp(tname, "exit") || !strcmp(tname, "_exit") ||
                   !strcmp(tname, "_Exit") || !strcmp(tname, "quick_exit") ||
                   !strcmp(tname, "abort")) {
            dump_import_trace();
        }
    }
    struct import_binding *binding = &bindings[id];
    if (__builtin_expect(binding->kind > AOT_NATIVE_FLOAT, 0) && bridge(s, binding->kind)) return;
    void *fn = atomic_load_explicit(&binding->address, memory_order_relaxed);
    if (!fn) {
        const char *name = aot_imports[id].name;
        fn = dlsym(RTLD_DEFAULT, name);
        if (!fn) {
            fprintf(stderr, "aot: RV64 import %s unavailable (guest LR 0x%" PRIx64 ")\n",
                    name, s->x[30] - AOT_GUEST_BASE);
            exit(126);
        }
        atomic_store_explicit(&binding->address, fn, memory_order_relaxed);
    }
    for (uint8_t m = binding->sext_mask; m; m &= (uint8_t)(m - 1)) {
        unsigned r = (unsigned)__builtin_ctz(m);
        s->x[r] = (uint64_t)(int64_t)(int32_t)s->x[r];
    }
    aot_native_call(s, fn, binding->kind == AOT_NATIVE_FLOAT);
}

static void invoke(struct aot_state *s, uint64_t pc)
{
    if (pc >= AOT_IMPORT_BASE && pc - AOT_IMPORT_BASE < aot_image.import_count) {
        native_import(s, (size_t)(pc - AOT_IMPORT_BASE));
        return;
    }
    s->x[30] = 0;
    struct aot_state *prior = current;
    current = s;
    aot_enter(s, host_pc(s, pc));
    current = prior;
}

enum dyn_native_kind {
    DYN_NONE = 0,
    DYN_NATIVE = 1,
    DYN_FLOAT = 2,
    DYN_X_ERR_HANDLER = 3,
    DYN_X_IOERR_HANDLER = 4,
    DYN_GL_DEBUG_CB = 5,
    DYN_X_IF_EVENT = 6,
    DYN_GL_GET_PROC = 7,
    DYN_NATIVE_INT = 8,
};

struct dyn_entry {
    uint8_t kind;
    uint8_t sext_mask;
};

#define DYN_CACHE_SIZE 4096
#define DYN_ADDR_MASK  ((UINT64_C(1) << 48) - 1)
/* Single-word packed (kind << 56) | (sext_mask << 48) | addr: write-once entries
 * allow fence-free memory_order_relaxed reads on every GL/X11 call hit. */
static _Atomic(uint64_t) dyn_cache[DYN_CACHE_SIZE];
static void *dyn_self_fbase;
static int trace_dyn_enabled;

static inline uint64_t pack_dyn(uintptr_t pc, struct dyn_entry e)
{
    return (uint64_t)pc | ((uint64_t)e.sext_mask << 48) | ((uint64_t)e.kind << 56);
}

static inline struct dyn_entry unpack_dyn(uint64_t cur)
{
    return (struct dyn_entry){ (uint8_t)(cur >> 56), (uint8_t)((cur >> 48) & 0xff) };
}

static inline size_t dyn_hash(uintptr_t pc)
{
    return ((pc >> 2) ^ (pc >> 14)) & (DYN_CACHE_SIZE - 1);
}

static _Atomic(uint64_t) guest_x11_err_handler;
static _Atomic(uint64_t) guest_x11_ioerr_handler;
static _Thread_local uint64_t x11_pred_pc;

static int x11_pred_trampoline(void *dpy, void *ev, void *arg)
{
    return (int)callback(x11_pred_pc, (uintptr_t)dpy, (uintptr_t)ev, (uintptr_t)arg);
}

static void register_dyn_hint(uintptr_t pc, struct dyn_entry e)
{
    if (!pc || e.kind == DYN_NONE || ((uint64_t)pc & ~DYN_ADDR_MASK)) return;
    uint64_t packed = pack_dyn(pc, e);
    size_t idx = dyn_hash(pc);
    for (size_t probe = 0; probe < 32; ++probe) {
        size_t slot = (idx + probe) & (DYN_CACHE_SIZE - 1);
        uint64_t cur = atomic_load_explicit(&dyn_cache[slot], memory_order_relaxed);
        if ((cur & DYN_ADDR_MASK) == pc) {
            atomic_store_explicit(&dyn_cache[slot], packed, memory_order_relaxed);
            return;
        }
        if (cur == 0) {
            uint64_t expected = 0;
            if (atomic_compare_exchange_strong_explicit(
                    &dyn_cache[slot], &expected, packed,
                    memory_order_relaxed, memory_order_relaxed))
                return;
        }
    }
}

static int x11_err_trampoline(void *dpy, void *ev)
{
    uint64_t pc = atomic_load_explicit(&guest_x11_err_handler, memory_order_acquire);
    if (!pc) return 0;
    return (int)callback(pc, (uintptr_t)dpy, (uintptr_t)ev, 0);
}

static int x11_ioerr_trampoline(void *dpy)
{
    uint64_t pc = atomic_load_explicit(&guest_x11_ioerr_handler, memory_order_acquire);
    if (!pc) return 0;
    return (int)callback(pc, (uintptr_t)dpy, 0, 0);
}

static int is_guest_code_pc(uint64_t pc)
{
    if (pc >= (uintptr_t)aot_code && pc - (uintptr_t)aot_code < aot_image.map_offset)
        return 1;
    uint64_t off = pc - aot_image.lo;
    return !(off & 3) && (off / 4 < aot_image.count);
}

static struct dyn_entry classify_dyn_symbol(const char *name)
{
    if (!name) return (struct dyn_entry){ DYN_NATIVE, 0 };
    if (!strcmp(name, "XSetErrorHandler")) return (struct dyn_entry){ DYN_X_ERR_HANDLER, 0 };
    if (!strcmp(name, "XSetIOErrorHandler")) return (struct dyn_entry){ DYN_X_IOERR_HANDLER, 0 };
    if (!strcmp(name, "XIfEvent") || !strcmp(name, "XCheckIfEvent") || !strcmp(name, "XPeekIfEvent"))
        return (struct dyn_entry){ DYN_X_IF_EVENT, 0 };
    if (!strcmp(name, "glXGetProcAddress") || !strcmp(name, "glXGetProcAddressARB") ||
        !strcmp(name, "eglGetProcAddress"))
        return (struct dyn_entry){ DYN_GL_GET_PROC, 0 };
    if (!strcmp(name, "glDebugMessageCallback") ||
        !strcmp(name, "glDebugMessageCallbackARB") ||
        !strcmp(name, "glDebugMessageCallbackKHR"))
        return (struct dyn_entry){ DYN_GL_DEBUG_CB, 0 };
    if (!strcmp(name, "snd_device_name_hint") || !strcmp(name, "snd_strerror"))
        return (struct dyn_entry){ DYN_NATIVE, 1u << 0 };
    if (!strcmp(name, "snd_pcm_wait") || !strcmp(name, "snd_pcm_recover"))
        return (struct dyn_entry){ DYN_NATIVE, 1u << 1 };
    if (!strcmp(name, "glCompressedTexSubImage2D"))
        return (struct dyn_entry){ DYN_NATIVE, 0xffu };
    static const struct { const char *name; uint8_t sext_mask; } gl_floats[] = {
        {"glClearColor", 0x00}, {"glBlendColor", 0x00}, {"glClearDepthf", 0x00},
        {"glDepthRangef", 0x00}, {"glLineWidth", 0x00}, {"glPointSize", 0x00},
        {"glPolygonOffset", 0x00}, {"glSampleCoverage", 0x01}, {"glMinSampleShading", 0x00},
        {"glAlphaFunc", 0x01}, {"glFogf", 0x01}, {"glTexParameterf", 0x03},
        {"glSamplerParameterf", 0x03}, {"glTextureParameterf", 0x03},
        {"glUniform1f", 0x01}, {"glUniform2f", 0x01}, {"glUniform3f", 0x01}, {"glUniform4f", 0x01},
        {"glProgramUniform1f", 0x03}, {"glProgramUniform2f", 0x03},
        {"glProgramUniform3f", 0x03}, {"glProgramUniform4f", 0x03},
        {"glVertexAttrib1f", 0x01}, {"glVertexAttrib2f", 0x01},
        {"glVertexAttrib3f", 0x01}, {"glVertexAttrib4f", 0x01},
        {"glColor3f", 0x00}, {"glColor4f", 0x00},
    };
    for (size_t i = 0; i < sizeof(gl_floats) / sizeof(gl_floats[0]); ++i)
        if (!strcmp(name, gl_floats[i].name))
            return (struct dyn_entry){ DYN_FLOAT, gl_floats[i].sext_mask };
    /* <=8 register-only integer/pointer GL functions safe for aot_native_call_int.
     * sext_mask marks 32-bit scalar params (GLint/GLsizei/GLenum/GLuint/GLbitfield/GLboolean)
     * that RV64 LP64D expects sign-extended, excluding pointers/GLintptr/GLsizeiptr/GLuint64. */
    static const struct { const char *name; uint8_t sext_mask; } gl_ints[] = {
        {"glGetError", 0x00}, {"glFlush", 0x00}, {"glFinish", 0x00},
        {"glDeleteSync", 0x00}, {"glXSwapBuffers", 0x00},
        {"glActiveTexture", 0x01}, {"glEnable", 0x01}, {"glDisable", 0x01},
        {"glUseProgram", 0x01}, {"glBindVertexArray", 0x01}, {"glClear", 0x01},
        {"glDepthMask", 0x01}, {"glDepthFunc", 0x01}, {"glCullFace", 0x01},
        {"glFrontFace", 0x01}, {"glEnableVertexAttribArray", 0x01},
        {"glDisableVertexAttribArray", 0x01}, {"glBlendEquation", 0x01},
        {"glUnmapBuffer", 0x01}, {"glDrawBuffer", 0x01}, {"glReadBuffer", 0x01},
        {"glBindTexture", 0x03}, {"glBindBuffer", 0x03}, {"glBindFramebuffer", 0x03},
        {"glBindRenderbuffer", 0x03}, {"glBindSampler", 0x03}, {"glBlendFunc", 0x03},
        {"glBlendEquationSeparate", 0x03}, {"glPixelStorei", 0x03}, {"glUniform1i", 0x03},
        {"glVertexAttribDivisor", 0x03}, {"glFenceSync", 0x03}, {"glHint", 0x03},
        {"glPolygonMode", 0x03},
        {"glUniform1iv", 0x03}, {"glUniform1fv", 0x03}, {"glUniform2fv", 0x03},
        {"glUniform3fv", 0x03}, {"glUniform4fv", 0x03},
        {"glDrawArrays", 0x07}, {"glTexParameteri", 0x07}, {"glSamplerParameteri", 0x07},
        {"glUniform2i", 0x07}, {"glBindBufferBase", 0x07},
        {"glClientWaitSync", 0x02}, {"glWaitSync", 0x02},
        {"glDrawElements", 0x07}, {"glUniformMatrix3fv", 0x07}, {"glUniformMatrix4fv", 0x07},
        {"glViewport", 0x0f}, {"glScissor", 0x0f}, {"glColorMask", 0x0f},
        {"glBlendFuncSeparate", 0x0f}, {"glUniform3i", 0x0f}, {"glDrawArraysInstanced", 0x0f},
        {"glBufferData", 0x09}, {"glBufferSubData", 0x01}, {"glMapBufferRange", 0x09},
        {"glDrawElementsBaseVertex", 0x17}, {"glDrawElementsInstanced", 0x17},
        {"glBindBufferRange", 0x07}, {"glFramebufferTexture2D", 0x1f},
        {"glCopyBufferSubData", 0x03}, {"glUniform4i", 0x1f},
        {"glVertexAttribIPointer", 0x0f}, {"glVertexAttribPointer", 0x1f},
        {"glDrawElementsInstancedBaseVertex", 0x37}, {"glDrawRangeElements", 0x1f},
        {"glDrawRangeElementsBaseVertex", 0x5f}, {"glCompressedTexImage2D", 0x7f},
    };
    for (size_t i = 0; i < sizeof(gl_ints) / sizeof(gl_ints[0]); ++i)
        if (!strcmp(name, gl_ints[i].name))
            return (struct dyn_entry){ DYN_NATIVE_INT, gl_ints[i].sext_mask };
    return (struct dyn_entry){ DYN_NATIVE, 0 };
}

static struct dyn_entry lookup_or_register_dyn_native_slow(uintptr_t pc, size_t idx)
{
    for (size_t probe = 1; probe < 32; ++probe) {
        size_t slot = (idx + probe) & (DYN_CACHE_SIZE - 1);
        uint64_t cur = atomic_load_explicit(&dyn_cache[slot], memory_order_relaxed);
        if ((cur & DYN_ADDR_MASK) == pc)
            return unpack_dyn(cur);
        if (cur == 0) {
            Dl_info info;
            if (!dladdr((void *)pc, &info) || !info.dli_fbase || info.dli_fbase == dyn_self_fbase)
                return (struct dyn_entry){ DYN_NONE, 0 };
            struct dyn_entry e = classify_dyn_symbol(info.dli_sname);
            if (!((uint64_t)pc & ~DYN_ADDR_MASK)) {
                uint64_t expected = 0;
                uint64_t packed = pack_dyn(pc, e);
                (void)atomic_compare_exchange_strong_explicit(
                    &dyn_cache[slot], &expected, packed,
                    memory_order_relaxed, memory_order_relaxed);
            }
            return e;
        }
    }
    Dl_info info;
    if (!dladdr((void *)pc, &info) || !info.dli_fbase || info.dli_fbase == dyn_self_fbase)
        return (struct dyn_entry){ DYN_NONE, 0 };
    return classify_dyn_symbol(info.dli_sname);
}

static inline struct dyn_entry lookup_or_register_dyn_native(uintptr_t pc)
{
    size_t idx = dyn_hash(pc);
    uint64_t cur = atomic_load_explicit(&dyn_cache[idx], memory_order_relaxed);
    if (__builtin_expect((cur & DYN_ADDR_MASK) == pc, 1))
        return unpack_dyn(cur);
    if (cur == 0) {
        Dl_info info;
        if (!dladdr((void *)pc, &info) || !info.dli_fbase || info.dli_fbase == dyn_self_fbase)
            return (struct dyn_entry){ DYN_NONE, 0 };
        struct dyn_entry e = classify_dyn_symbol(info.dli_sname);
        if (!((uint64_t)pc & ~DYN_ADDR_MASK)) {
            uint64_t expected = 0;
            uint64_t packed = pack_dyn(pc, e);
            (void)atomic_compare_exchange_strong_explicit(
                &dyn_cache[idx], &expected, packed,
                memory_order_relaxed, memory_order_relaxed);
        }
        return e;
    }
    return lookup_or_register_dyn_native_slow(pc, idx);
}

static inline void sign_extend_args(struct aot_state *s, uint8_t mask)
{
    for (uint8_t m = mask; m; m &= (uint8_t)(m - 1)) {
        unsigned r = (unsigned)__builtin_ctz(m);
        s->x[r] = (uint64_t)(int64_t)(int32_t)s->x[r];
    }
}

static void dispatch_dynamic_or_fault(struct aot_state *s, uint64_t pc)
{
    struct dyn_entry e = lookup_or_register_dyn_native((uintptr_t)pc);
    uint8_t kind = e.kind;
    if (__builtin_expect(kind == DYN_NATIVE_INT && !trace_dyn_enabled, 1)) {
        if (e.sext_mask) sign_extend_args(s, e.sext_mask);
        aot_native_call_int(s, (void *)(uintptr_t)pc);
        return;
    }
    if (__builtin_expect(kind == DYN_NATIVE && !trace_dyn_enabled, 1)) {
        if (e.sext_mask) sign_extend_args(s, e.sext_mask);
        aot_native_call(s, (void *)(uintptr_t)pc, 0);
        return;
    }
    if (kind == DYN_NONE)
        fatal_unmapped(s, pc);
    if (trace_dyn_enabled) {
        Dl_info info;
        const char *sn = dladdr((void *)(uintptr_t)pc, &info) && info.dli_sname ? info.dli_sname : "?";
        fprintf(stderr, "[dyn] %s (0x%" PRIx64 ") x0=0x%" PRIx64 " x1=0x%" PRIx64 " LR=0x%" PRIx64 "\n",
                sn, pc, s->x[0], s->x[1], s->x[30]);
        fflush(stderr);
    }
    if (kind == DYN_X_ERR_HANDLER) {
        typedef void *(*set_err_fn)(void *);
        uint64_t new_guest = s->x[0];
        uint64_t prev_guest = atomic_exchange_explicit(&guest_x11_err_handler,
                                                       is_guest_code_pc(new_guest) ? new_guest : 0,
                                                       memory_order_acq_rel);
        void *native_arg = is_guest_code_pc(new_guest) ? (void *)x11_err_trampoline : (void *)(uintptr_t)new_guest;
        void *prev_native = ((set_err_fn)(uintptr_t)pc)(native_arg);
        s->x[0] = (prev_native == (void *)x11_err_trampoline) ? prev_guest : (uintptr_t)prev_native;
        return;
    }
    if (kind == DYN_X_IOERR_HANDLER) {
        typedef void *(*set_ioerr_fn)(void *);
        uint64_t new_guest = s->x[0];
        uint64_t prev_guest = atomic_exchange_explicit(&guest_x11_ioerr_handler,
                                                       is_guest_code_pc(new_guest) ? new_guest : 0,
                                                       memory_order_acq_rel);
        void *native_arg = is_guest_code_pc(new_guest) ? (void *)x11_ioerr_trampoline : (void *)(uintptr_t)new_guest;
        void *prev_native = ((set_ioerr_fn)(uintptr_t)pc)(native_arg);
        s->x[0] = (prev_native == (void *)x11_ioerr_trampoline) ? prev_guest : (uintptr_t)prev_native;
        return;
    }
    if (kind == DYN_X_IF_EVENT) {
        typedef int (*xif_fn)(void *, void *, int (*)(void *, void *, void *), void *);
        uint64_t prev_pred = x11_pred_pc;
        x11_pred_pc = s->x[2];
        s->x[0] = (uint64_t)(int64_t)((xif_fn)(uintptr_t)pc)(
            (void *)(uintptr_t)s->x[0],
            (void *)(uintptr_t)s->x[1],
            s->x[2] ? x11_pred_trampoline : NULL,
            (void *)(uintptr_t)s->x[3]);
        x11_pred_pc = prev_pred;
        return;
    }
    if (kind == DYN_GL_GET_PROC) {
        const char *sym = (const char *)(uintptr_t)s->x[0];
        aot_native_call(s, (void *)(uintptr_t)pc, 0);
        if (s->x[0] && sym)
            register_dyn_hint((uintptr_t)s->x[0], classify_dyn_symbol(sym));
        return;
    }
    if (kind == DYN_GL_DEBUG_CB) {
        if (is_guest_code_pc(s->x[0])) {
            typedef void (*dbg_fn)(void *, const void *);
            ((dbg_fn)(uintptr_t)pc)(NULL, NULL);
            return;
        }
    }
    if (e.sext_mask) sign_extend_args(s, e.sext_mask);
    if (kind == DYN_NATIVE_INT)
        aot_native_call_int(s, (void *)(uintptr_t)pc);
    else
        aot_native_call(s, (void *)(uintptr_t)pc, kind == DYN_FLOAT);
}

static void init_state(struct aot_state *s)
{
    s->helper = aot_helper;
    s->import = native_import;
    s->integer_imports = integer_imports;
    s->fault = dispatch_dynamic_or_fault;
    s->audio_resample = adsp_get_backend() != ADSP_BACKEND_SOFT ? aot_audio_resample_hook : NULL;
    char *stack = mmap(NULL, stack_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (stack == MAP_FAILED) {
        perror("aot guest stack");
        exit(126);
    }
    s->x[31] = (uintptr_t)(stack + stack_size - 4096);
    size_t alignment = aot_image.tls_align;
    if (alignment < 16) alignment = 16;
    void *tls = NULL;
    if (posix_memalign(&tls, alignment, alignment + aot_image.tls_size) != 0) {
        fputs("aot: guest TLS allocation failed\n", stderr);
        exit(126);
    }
    memset(tls, 0, alignment + aot_image.tls_size);
    if (aot_image.tls_init)
        memcpy((char *)tls + alignment, (const void *)(uintptr_t)aot_image.tls_addr, aot_image.tls_init);
    s->tpidr = (uintptr_t)tls;
}

int main(int argc, char **argv, char **envp)
{
    static struct aot_state guest;
    if (aot_image.hot_bytes)
        (void)madvise((void *)aot_code, aot_image.hot_bytes, MADV_HUGEPAGE);
    thread_root = &guest;
    guest_path = argv[0];
    trace_dyn_enabled = getenv("AOT_TRACE_DYN") != NULL;
    trace_imports_path = getenv("AOT_TRACE_IMPORTS");
    if (trace_imports_path && trace_imports_path[0] && aot_image.import_count) {
        trace_import_hits = calloc(aot_image.import_count, sizeof(*trace_import_hits));
        trace_import_first_lr = calloc(aot_image.import_count, sizeof(*trace_import_first_lr));
        atexit(dump_import_trace);
    }
    {
        Dl_info self_info;
        if (dladdr((void *)dispatch_dynamic_or_fault, &self_info))
            dyn_self_fbase = self_info.dli_fbase;
    }
    init_unwind();
    if (pthread_key_create(&thread_key, cleanup_thread) != 0) return 126;
    bindings = calloc(aot_image.import_count, sizeof(*bindings));
    integer_imports = calloc(aot_image.import_count, sizeof(*integer_imports));
    if ((!bindings || !integer_imports) && aot_image.import_count) {
        perror("aot imports");
        return 126;
    }
    for (size_t i = 0; i < aot_image.import_count; ++i) {
        if (!aot_imports[i].slot) {
            bindings[i].kind = import_kind(aot_imports[i].name);
            bindings[i].sext_mask = import_sext_mask(aot_imports[i].name);
            integer_imports[i] = (trace_import_hits && !aot_image.hot_bytes)
                                     ? NULL
                                     : integer_leaf_import(aot_imports[i].name);
            atomic_init(&bindings[i].address, integer_imports[i]);
            // JALR clears bit zero. A tagged target preserves the translated register file.
            if (in_memory_primitive((uintptr_t)integer_imports[i]))
                integer_imports[i] = (void *)((uintptr_t)integer_imports[i] | 1);
            continue;
        }
        void *value = dlsym(RTLD_DEFAULT, aot_imports[i].name);
        if (!value) {
            fprintf(stderr, "aot: RV64 data import %s unavailable\n", aot_imports[i].name);
            return 126;
        }
        *(void **)(uintptr_t)aot_imports[i].slot = value;
    }
    init_state(&guest);
    const uint64_t *ctors = (const uint64_t *)(uintptr_t)aot_image.init_array;
    for (size_t i = 0; i <= aot_image.init_count; ++i) {
        uint64_t pc = i ? ctors[i - 1] : aot_image.init;
        if (!pc) continue;
        guest.x[0] = argc;
        guest.x[1] = (uintptr_t)argv;
        guest.x[2] = (uintptr_t)envp;
        invoke(&guest, pc);
    }
    guest.x[0] = argc;
    guest.x[1] = (uintptr_t)argv;
    guest.x[2] = (uintptr_t)envp;
    invoke(&guest, aot_image.main);
    int result = (int)guest.x[0];
    const uint64_t *dtors = (const uint64_t *)(uintptr_t)aot_image.fini_array;
    for (size_t i = aot_image.fini_count; i; --i) if (dtors[i - 1]) invoke(&guest, dtors[i - 1]);
    if (aot_image.fini) invoke(&guest, aot_image.fini);
    return result;
}
