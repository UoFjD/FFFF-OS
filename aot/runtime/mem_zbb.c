#include "mem_zbb.h"

typedef unsigned char byte;
typedef uint64_t word __attribute__((may_alias));
#define ONES UINT64_C(0x0101010101010101)

static inline size_t prefix(const byte *p, size_t n)
{
    size_t skip = -(uintptr_t)p & 7;
    return skip < n ? skip : n;
}

static inline uint64_t zero_bytes(uint64_t x)
{
    uint64_t mask;
    __asm__("orc.b %0,%1" : "=r"(mask) : "r"(x));
    return ~mask;
}

void *aot_memcpy(void *dst, const void *src, size_t n)
{
    byte *d = dst;
    const byte *s = src;
    size_t lead = prefix(d, n);
    if (((uintptr_t)d ^ (uintptr_t)s) & 7) {
        // Consume one full word before using the aligned word behind s.
        lead = n < 24 ? n : lead + 8;
    }
    n -= lead;
    while (lead--) *d++ = *s++;

    if ((uintptr_t)s & 7) {
        unsigned shift = ((uintptr_t)s & 7) * 8;
        const word *aligned = (const word *)((uintptr_t)s & ~(uintptr_t)7);
        if (n >= 16) {
            uint64_t low = *aligned++;
            do {
                uint64_t high = *aligned++;
                *(word *)d = (low >> shift) | (high << (64 - shift));
                low = high;
                s += 8; d += 8; n -= 8;
            } while (n >= 16);
        }
    } else {
        while (n >= 32) {
            for (unsigned i = 0; i < 4; ++i) ((word *)d)[i] = ((const word *)s)[i];
            s += 32; d += 32; n -= 32;
        }
        while (n >= 8) {
            *(word *)d = *(const word *)s;
            s += 8; d += 8; n -= 8;
        }
    }
    while (n--) *d++ = *s++;
    return dst;
}

void *aot_memmove(void *dst, const void *src, size_t n)
{
    if (dst == src || !n) return dst;
    if ((uintptr_t)dst - (uintptr_t)src >= n) return aot_memcpy(dst, src, n);
    byte *d = (byte *)dst + n;
    const byte *s = (const byte *)src + n;
    while (n && ((uintptr_t)d & 7)) { *--d = *--s; --n; }
    while (n >= 8) {
        uint64_t value;
        s -= 8; d -= 8; n -= 8;
        __builtin_memcpy(&value, s, 8); // strict-align expansion handles every source alignment
        *(word *)d = value;
    }
    while (n--) *--d = *--s;
    return dst;
}

void *aot_memset(void *dst, int c, size_t n)
{
    byte *d = dst;
    size_t lead = prefix(d, n);
    n -= lead;
    while (lead--) *d++ = (byte)c;
    uint64_t value = (byte)c * ONES;
    while (n >= 32) {
        for (unsigned i = 0; i < 4; ++i) ((word *)d)[i] = value;
        d += 32; n -= 32;
    }
    while (n >= 8) { *(word *)d = value; d += 8; n -= 8; }
    while (n--) *d++ = (byte)c;
    return dst;
}

static inline uint32_t byte_difference(const byte *a, const byte *b, const byte *single)
{
    return a == single ? (uint32_t)(*a - *b) : (*a < *b ? UINT32_MAX : 1);
}

uint64_t aot_memcmp(const void *lhs, const void *rhs, size_t n)
{
    const byte *a = lhs, *b = rhs;
    // The target ARM glibc returns a byte difference for a lone final byte at lengths 1 and 3.
    const byte *single = (n == 1 || n == 3) ? a + n - 1 : NULL;
    while (n && ((uintptr_t)a & 7)) {
        if (*a != *b) return byte_difference(a, b, single);
        ++a; ++b; --n;
    }
    while (n >= 8) {
        uint64_t x = *(const word *)a, y;
        __builtin_memcpy(&y, b, 8);
        if (x != y) return __builtin_bswap64(x) < __builtin_bswap64(y) ? UINT32_MAX : 1;
        a += 8; b += 8; n -= 8;
    }
    while (n--) {
        if (*a != *b) return byte_difference(a, b, single);
        ++a; ++b;
    }
    return 0;
}

size_t aot_strlen(const char *str)
{
    const byte *p = (const byte *)str;
    while ((uintptr_t)p & 7) {
        if (!*p) return p - (const byte *)str;
        ++p;
    }
    for (;;) {
        // An aligned load stays on the current mapped page, including at the terminator.
        uint64_t x;
        __asm__("ld %0,0(%1)" : "=r"(x) : "r"(p) : "memory");
        uint64_t mask = zero_bytes(x);
        if (mask) return p - (const byte *)str + (__builtin_ctzll(mask) >> 3);
        p += 8;
    }
}

void *aot_memchr(const void *src, int c, size_t n)
{
    const byte *p = src;
    size_t lead = prefix(p, n);
    n -= lead;
    while (lead--) { if (*p == (byte)c) return (void *)p; ++p; }
    uint64_t value = (byte)c * ONES;
    while (n >= 8) {
        uint64_t mask = zero_bytes(*(const word *)p ^ value);
        if (mask) return (void *)(p + (__builtin_ctzll(mask) >> 3));
        p += 8; n -= 8;
    }
    while (n--) { if (*p == (byte)c) return (void *)p; ++p; }
    return NULL;
}
