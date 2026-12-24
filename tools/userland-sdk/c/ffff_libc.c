/* Minimal freestanding runtime support for FFFF-OS C/C++ applications. */
#include "ffff.h"

size_t ffff_strlen(const char *s)
{
    size_t n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

long ffff_write_all(int fd, const void *buf, size_t len)
{
    const char *p = (const char *)buf;
    size_t done = 0;
    while (done < len) {
        size_t chunk = len - done;
        if (chunk > 65536) {
            chunk = 65536;
        }
        long n = ffff_write(fd, p + done, chunk);
        if (n < 0) {
            return done ? (long)done : n;
        }
        if (n == 0) {
            break;
        }
        done += (size_t)n;
    }
    return (long)done;
}

int ffff_write_str(int fd, const char *s)
{
    return (int)ffff_write_all(fd, s, ffff_strlen(s));
}

int ffff_puts(const char *s)
{
    if (ffff_write_str(1, s) < 0) {
        return -1;
    }
    if (ffff_write_all(1, "\n", 1) < 0) {
        return -1;
    }
    return 0;
}

int ffff_put_u64(uint64_t value)
{
    char buf[24];
    size_t i = sizeof(buf);
    if (value == 0) {
        return (int)ffff_write_all(1, "0", 1);
    }
    while (value != 0 && i > 0) {
        buf[--i] = (char)('0' + (value % 10));
        value /= 10;
    }
    return (int)ffff_write_all(1, buf + i, sizeof(buf) - i);
}

int ffff_put_i64(int64_t value)
{
    if (value < 0) {
        if (ffff_write_all(1, "-", 1) < 0) {
            return -1;
        }
        return ffff_put_u64((uint64_t)(-(value + 1)) + 1);
    }
    return ffff_put_u64((uint64_t)value);
}

int ffff_put_hex(uint64_t value)
{
    static const char digits[] = "0123456789abcdef";
    char buf[18];
    size_t i = sizeof(buf);
    if (value == 0) {
        return (int)ffff_write_all(1, "0", 1);
    }
    while (value != 0 && i > 2) {
        buf[--i] = digits[value & 0xf];
        value >>= 4;
    }
    buf[--i] = 'x';
    buf[--i] = '0';
    return (int)ffff_write_all(1, buf + i, sizeof(buf) - i);
}

/* Compiler/linker support in freestanding mode (no libc is linked). */
void *memcpy(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    while (n--) {
        *d++ = *s++;
    }
    return dst;
}

void *memmove(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    if (d < s) {
        while (n--) {
            *d++ = *s++;
        }
    } else if (d > s) {
        d += n;
        s += n;
        while (n--) {
            *--d = *--s;
        }
    }
    return dst;
}

void *memset(void *dst, int c, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    while (n--) {
        *d++ = (unsigned char)c;
    }
    return dst;
}

int memcmp(const void *a, const void *b, size_t n)
{
    const unsigned char *x = (const unsigned char *)a;
    const unsigned char *y = (const unsigned char *)b;
    while (n--) {
        if (*x != *y) {
            return (int)*x - (int)*y;
        }
        x++;
        y++;
    }
    return 0;
}

size_t strlen(const char *s)
{
    return ffff_strlen(s);
}

/* C++ freestanding stubs (only referenced when C++ features need them). */
void __cxa_pure_virtual(void)
{
    ffff_puts("[sdk] pure virtual call");
    ffff_exit(134);
}

void *__dso_handle = 0;
