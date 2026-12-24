/* Optional static-musl syscall/startup adapter for FFFF-OS (RV64).
 *
 * This is the cleaned-up migration of assets/spec2017/scripts/ffff_syscall.c:
 *   - ABI numbers, errors, flag bits and layout constants come from the
 *     generated `ffff_abi.h` (tools/abi_gen.py over abi/ffff_abi.json);
 *   - low-level Linux syscall numbers below are translation inputs for a
 *     musl built to route its `__syscall` paths through `__ffff_syscall*`;
 *   - `ffff_start` builds argv/envp/auxv and enters static musl via
 *     `__libc_start_main`.
 *
 * A patched musl archive is intentionally not vendored or downloaded by this
 * SDK. Pass an existing archive with `build-app --lang c --musl-libc PATH`.
 */
#include <stddef.h>
#include <stdint.h>
#include <elf.h>

#include "ffff.h"

#define L_read 63
#define L_write 64
#define L_openat 56
#define L_close 57
#define L_lseek 62
#define L_readv 65
#define L_writev 66
#define L_exit 93
#define L_exit_group 94
#define L_set_tid_address 96
#define L_brk 214
#define L_munmap 215
#define L_mmap 222
#define L_mprotect 226
#define L_madvise 233
#define L_fcntl 25
#define L_ioctl 29
#define L_getpid 172
#define L_fstat 80

#define L_ENOTTY 25
#define L_MAP_FIXED 0x10
#define L_AT_FDCWD (-100)
#define L_O_CREAT 0100
#define L_O_TRUNC 01000
#define L_O_APPEND 02000

/* musl open flags are Linux asm-generic values. */
static long linux_open_flags(long flags)
{
    long fl = flags & 3;
    if (flags & L_O_CREAT) {
        fl |= (long)O_CREAT;
    }
    if (flags & L_O_TRUNC) {
        fl |= (long)O_TRUNC;
    }
    if (flags & L_O_APPEND) {
        fl |= (long)O_APPEND;
    }
    return fl;
}

static inline long ffff_sc(long nr, long a0, long a1, long a2, long a3,
                           long a4, long a5)
{
    register long ra7 __asm__("a7") = nr;
    register long ra0 __asm__("a0") = a0;
    register long ra1 __asm__("a1") = a1;
    register long ra2 __asm__("a2") = a2;
    register long ra3 __asm__("a3") = a3;
    register long ra4 __asm__("a4") = a4;
    register long ra5 __asm__("a5") = a5;
    __asm__ __volatile__("ecall"
                         : "+r"(ra0)
                         : "r"(ra7), "r"(ra1), "r"(ra2), "r"(ra3), "r"(ra4), "r"(ra5)
                         : "memory");
    return ra0;
}

static long slen(const char *s)
{
    long n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

struct iovec2 {
    uint64_t base;
    uint64_t len;
};

static long do_write(int fd, const void *buf, long len)
{
    long off = 0;
    while (off < len) {
        long chunk = len - off;
        if (chunk > 65536) {
            chunk = 65536;
        }
        long r = ffff_sc(SYS_WRITE, fd, (long)((const char *)buf + off), chunk, 0, 0, 0);
        if (r < 0) {
            return off ? off : r;
        }
        if (r == 0) {
            break;
        }
        off += r;
    }
    return off;
}

static long do_read(int fd, void *buf, long len)
{
    return ffff_sc(SYS_READ, fd, (long)buf, len, 0, 0, 0);
}

static unsigned long brk_base = 0x70000000UL;
static unsigned long brk_cur;

static long do_brk(long addr)
{
    if (addr == 0) {
        return (long)(brk_cur ? brk_cur : brk_base);
    }
    unsigned long cur = brk_cur ? brk_cur : brk_base;
    unsigned long want = ((unsigned long)addr + 4095UL) & ~4095UL;
    if (want < brk_base) {
        return (long)cur;
    }
    if (want > cur) {
        long r = ffff_sc(SYS_VM_MMAP, (long)cur, (long)(want - cur),
                         (long)(PROT_READ | PROT_WRITE), 0, 0, 0);
        if (r != (long)cur) {
            return (long)cur;
        }
    }
    brk_cur = want;
    return (long)want;
}

static long do_mmap(long addr, long len, long prot, long flags, long fd, long off)
{
    (void)fd;
    (void)off;
    if (len <= 0) {
        return -EINVAL;
    }
    unsigned long alen = ((unsigned long)len + 4095UL) & ~4095UL;
    long ffff_prot = prot & (long)(PROT_READ | PROT_WRITE | PROT_EXEC);
    int map_fixed = (flags & L_MAP_FIXED) != 0;
    if (ffff_prot == 0) {
        /* PROT_NONE/FIXED reservation: never gains access through the native anon mmap. */
        return map_fixed ? addr : -ENOMEM;
    }
    if (map_fixed) {
        long r = ffff_sc(SYS_VM_MMAP, addr, (long)alen, ffff_prot, 0, 0, 0);
        return r == addr ? addr : r;
    }
    long hint = (addr >= 0x60000000L) ? addr : 0;
    return ffff_sc(SYS_VM_MMAP, hint, (long)alen, ffff_prot, 0, 0, 0);
}

static long do_syscall6(long n, long a, long b, long c, long d, long e, long f)
{
    switch (n) {
    case L_read:
        return do_read((int)a, (void *)b, c);
    case L_write:
        return do_write((int)a, (const void *)b, c);
    case L_readv: {
        const struct iovec2 *v = (const struct iovec2 *)b;
        long tot = 0;
        for (long i = 0; i < c; i++) {
            long r = do_read((int)a, (void *)v[i].base, (long)v[i].len);
            if (r < 0) {
                return tot ? tot : r;
            }
            tot += r;
            if ((uint64_t)r < v[i].len) {
                break;
            }
        }
        return tot;
    }
    case L_writev: {
        const struct iovec2 *v = (const struct iovec2 *)b;
        long tot = 0;
        for (long i = 0; i < c; i++) {
            long r = do_write((int)a, (void *)v[i].base, (long)v[i].len);
            if (r < 0) {
                return tot ? tot : r;
            }
            tot += r;
            if ((uint64_t)r < v[i].len) {
                break;
            }
        }
        return tot;
    }
    case L_openat: {
        const char *path = (const char *)b;
        if ((int)a != L_AT_FDCWD) {
            return -ENOSYS;
        }
        long fl = linux_open_flags(c);
        return ffff_sc(SYS_OPEN, (long)path, slen(path), fl, d, 0, 0);
    }
    case L_close:
        return ffff_sc(SYS_CLOSE, a, 0, 0, 0, 0, 0);
    case L_lseek:
        return ffff_sc(SYS_LSEEK, a, b, c, 0, 0, 0);
    case L_brk:
        return do_brk(a);
    case L_mmap:
        return do_mmap(a, b, c, d, e, f);
    case L_munmap:
        if ((a & 4095) || b <= 0) {
            return -EINVAL;
        }
        return ffff_sc(SYS_VM_UNMAP, a, b, 0, 0, 0, 0);
    case L_mprotect:
    case L_madvise:
        return 0;
    case L_exit:
    case L_exit_group:
        ffff_sc(SYS_EXIT, a, 0, 0, 0, 0, 0);
        for (;;) {
        }
    case L_set_tid_address:
        return 1;
    case L_getpid:
        return ffff_sc(SYS_GETPID, 0, 0, 0, 0, 0, 0);
    case L_fcntl:
        return 0;
    case L_ioctl:
        return -L_ENOTTY;
    case L_fstat:
        return -ENOSYS;
    default:
        return -ENOSYS;
    }
}

long __ffff_syscall0(long n) { return do_syscall6(n, 0, 0, 0, 0, 0, 0); }
long __ffff_syscall1(long n, long a) { return do_syscall6(n, a, 0, 0, 0, 0, 0); }
long __ffff_syscall2(long n, long a, long b) { return do_syscall6(n, a, b, 0, 0, 0, 0); }
long __ffff_syscall3(long n, long a, long b, long c) { return do_syscall6(n, a, b, c, 0, 0, 0); }
long __ffff_syscall4(long n, long a, long b, long c, long d) { return do_syscall6(n, a, b, c, d, 0, 0); }
long __ffff_syscall5(long n, long a, long b, long c, long d, long e) { return do_syscall6(n, a, b, c, d, e, 0); }
long __ffff_syscall6(long n, long a, long b, long c, long d, long e, long f) { return do_syscall6(n, a, b, c, d, e, f); }

extern int main(int argc, char **argv, char **envp);
int __libc_start_main(int (*main_fn)(int, char **, char **), int argc, char **argv,
                      void (*init_dummy)(), void (*fini_dummy)(), void (*ldso_dummy)());

static char *argv_env[64];
static unsigned char random_bytes[8] = {0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0};
static char progname[] = "ffff-sdk-app";

void ffff_start(long argc, char **argv)
{
    long i;
    for (i = 0; i < argc && i < 40; i++) {
        argv_env[i] = argv[i];
    }
    argv_env[argc] = 0;
    argv_env[argc + 1] = 0; /* empty envp */
    long *aux = (long *)(argv_env + argc + 2);
    int k = 0;
#define AUX(v, x) do { aux[k++] = (v); aux[k++] = (long)(x); } while (0)
    AUX(AT_PAGESZ, 4096);
    AUX(AT_CLKTCK, 100);
    AUX(AT_UID, 0);
    AUX(AT_EUID, 0);
    AUX(AT_GID, 0);
    AUX(AT_EGID, 0);
    AUX(AT_SECURE, 0);
    AUX(AT_RANDOM, (long)random_bytes);
    AUX(AT_EXECFN, (long)progname);
    AUX(AT_HWCAP, 0);
    AUX(AT_NULL, 0);
#undef AUX
    __libc_start_main(main, (int)argc, argv_env, 0, 0, 0);
    for (;;) {
    }
}
