/* FFFF-OS user-land SDK C/C++ interface.
 * All syscall numbers, error codes, flags and ABI structs come from the
 * generated single-source header `ffff_abi.h` (emitted by tools/abi_gen.py).
 */
#ifndef FFFF_H
#define FFFF_H

#include <stddef.h>
#include <stdint.h>
#include "ffff_abi.h"

#ifdef __cplusplus
extern "C" {
#endif

/* Raw ecall wrappers (`a7` = service number, `a0` = result or -errno). */
long ffff_syscall0(long nr);
long ffff_syscall1(long nr, long a0);
long ffff_syscall2(long nr, long a0, long a1);
long ffff_syscall3(long nr, long a0, long a1, long a2);
long ffff_syscall4(long nr, long a0, long a1, long a2, long a3);
long ffff_syscall5(long nr, long a0, long a1, long a2, long a3, long a4);
long ffff_syscall6(long nr, long a0, long a1, long a2, long a3, long a4, long a5);

/* Convenience wrappers over the native FFFF-OS ABI. */
void ffff_exit(int code) __attribute__((noreturn));
long ffff_getpid(void);
long ffff_gettid(void);
long ffff_yield(void);
long ffff_write(int fd, const void *buf, size_t len);
long ffff_write_all(int fd, const void *buf, size_t len);
long ffff_read(int fd, void *buf, size_t len);
long ffff_open(const char *path, uint32_t flags, uint32_t mode);
long ffff_close(int fd);
long ffff_pread(int fd, void *buf, size_t len, uint64_t off);
long ffff_pwrite(int fd, const void *buf, size_t len, uint64_t off);
long ffff_stat(const char *path, FileStat *out);
long ffff_fstat(int fd, FileStat *out);
long ffff_readdir(const char *path, unsigned long index, DirEntry *out);
long ffff_mkdir(const char *path, uint32_t mode);
long ffff_rmdir(const char *path);
long ffff_unlink(const char *path);
long ffff_rename(const char *src, const char *dst);
long ffff_fsync(int fd);
long ffff_lseek(int fd, int64_t offset, uint32_t whence);
long ffff_vm_mmap(unsigned long hint, unsigned long len, uint32_t prot);
long ffff_vm_unmap(unsigned long va, unsigned long len);
long ffff_getrandom(void *buf, size_t len);
long ffff_console_write(const void *buf, size_t len);

/* Minimal freestanding support (also available to C++ applications). */
size_t ffff_strlen(const char *s);
int ffff_puts(const char *s);
int ffff_write_str(int fd, const char *s);
int ffff_put_u64(uint64_t value);
int ffff_put_i64(int64_t value);
int ffff_put_hex(uint64_t value);

#ifdef __cplusplus
}
#endif

#endif /* FFFF_H */
