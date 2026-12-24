/* FFFF-OS native ABI syscall wrappers (freestanding C/C++). */
#include "ffff.h"

static long ffff_path_len(const char *s)
{
    long n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

static inline long ffff_ecall6(long nr, long a0, long a1, long a2,
                               long a3, long a4, long a5)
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

long ffff_syscall6(long nr, long a0, long a1, long a2, long a3, long a4, long a5)
{
    return ffff_ecall6(nr, a0, a1, a2, a3, a4, a5);
}

long ffff_syscall5(long nr, long a0, long a1, long a2, long a3, long a4)
{
    return ffff_ecall6(nr, a0, a1, a2, a3, a4, 0);
}

long ffff_syscall4(long nr, long a0, long a1, long a2, long a3)
{
    return ffff_ecall6(nr, a0, a1, a2, a3, 0, 0);
}

long ffff_syscall3(long nr, long a0, long a1, long a2)
{
    return ffff_ecall6(nr, a0, a1, a2, 0, 0, 0);
}

long ffff_syscall2(long nr, long a0, long a1)
{
    return ffff_ecall6(nr, a0, a1, 0, 0, 0, 0);
}

long ffff_syscall1(long nr, long a0)
{
    return ffff_ecall6(nr, a0, 0, 0, 0, 0, 0);
}

long ffff_syscall0(long nr)
{
    return ffff_ecall6(nr, 0, 0, 0, 0, 0, 0);
}

void ffff_exit(int code)
{
    ffff_syscall1(SYS_EXIT, code);
    for (;;) {
    }
}

long ffff_getpid(void) { return ffff_syscall0(SYS_GETPID); }
long ffff_gettid(void) { return ffff_syscall0(SYS_GETTID); }
long ffff_yield(void) { return ffff_syscall0(SYS_YIELD); }

long ffff_write(int fd, const void *buf, size_t len)
{
    return ffff_syscall3(SYS_WRITE, fd, (long)buf, (long)len);
}

long ffff_read(int fd, void *buf, size_t len)
{
    return ffff_syscall3(SYS_READ, fd, (long)buf, (long)len);
}

long ffff_open(const char *path, uint32_t flags, uint32_t mode)
{
    return ffff_syscall4(SYS_OPEN, (long)path, (long)ffff_path_len(path),
                         (long)flags, (long)mode);
}

long ffff_close(int fd) { return ffff_syscall1(SYS_CLOSE, fd); }

long ffff_pread(int fd, void *buf, size_t len, uint64_t off)
{
    return ffff_syscall4(SYS_PREAD, fd, (long)buf, (long)len, (long)off);
}

long ffff_pwrite(int fd, const void *buf, size_t len, uint64_t off)
{
    return ffff_syscall4(SYS_PWRITE, fd, (long)buf, (long)len, (long)off);
}

long ffff_stat(const char *path, FileStat *out)
{
    return ffff_syscall3(SYS_STAT, (long)path, (long)ffff_path_len(path), (long)out);
}

long ffff_fstat(int fd, FileStat *out)
{
    return ffff_syscall2(SYS_FSTAT, fd, (long)out);
}

long ffff_readdir(const char *path, unsigned long index, DirEntry *out)
{
    return ffff_syscall4(SYS_READDIR, (long)path, (long)ffff_path_len(path),
                         (long)index, (long)out);
}

long ffff_mkdir(const char *path, uint32_t mode)
{
    return ffff_syscall3(SYS_MKDIR, (long)path, (long)ffff_path_len(path), (long)mode);
}

long ffff_rmdir(const char *path)
{
    return ffff_syscall2(SYS_RMDIR, (long)path, (long)ffff_path_len(path));
}

long ffff_unlink(const char *path)
{
    return ffff_syscall2(SYS_UNLINK, (long)path, (long)ffff_path_len(path));
}

long ffff_rename(const char *src, const char *dst)
{
    return ffff_syscall4(SYS_RENAME, (long)src, (long)ffff_path_len(src),
                         (long)dst, (long)ffff_path_len(dst));
}

long ffff_fsync(int fd) { return ffff_syscall1(SYS_FSYNC, fd); }

long ffff_lseek(int fd, int64_t offset, uint32_t whence)
{
    return ffff_syscall3(SYS_LSEEK, fd, (long)offset, (long)whence);
}

long ffff_vm_mmap(unsigned long hint, unsigned long len, uint32_t prot)
{
    return ffff_syscall3(SYS_VM_MMAP, (long)hint, (long)len, (long)prot);
}

long ffff_vm_unmap(unsigned long va, unsigned long len)
{
    return ffff_syscall2(SYS_VM_UNMAP, (long)va, (long)len);
}

long ffff_getrandom(void *buf, size_t len)
{
    return ffff_syscall2(SYS_GETRANDOM, (long)buf, (long)len);
}

long ffff_console_write(const void *buf, size_t len)
{
    return ffff_syscall2(SYS_CONSOLE_WRITE, (long)buf, (long)len);
}
