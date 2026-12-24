#define _GNU_SOURCE
#include "../runtime/mem_zbb.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static unsigned char input[4128], actual[4128], expected[4128];

int main(void)
{
    for (size_t i = 0; i < sizeof input; ++i) input[i] = (unsigned char)(i * 53 + 129);
    for (size_t n = 0; n <= 4096; ++n) {
        for (size_t k = 0; k < 8; ++k) {
            size_t a = 8 + k, b = (n + k) % 8;
            memset(expected, 0x5a, sizeof expected);
            memcpy(actual, expected, sizeof actual);
            memcpy(expected + a, input + b, n);
            assert(aot_memcpy(actual + a, input + b, n) == actual + a);
            assert(!memcmp(actual, expected, sizeof actual));
            assert(aot_memcmp(actual + a, input + b, n) == 0);
            if (n) {
                size_t pos = (n + k * 17) % n;
                actual[a + pos] ^= 0x80;
                int diff = actual[a + pos] - input[b + pos];
                int want = ((n == 1 || n == 3) && pos == n - 1) ? diff : (diff > 0 ? 1 : -1);
                assert(aot_memcmp(actual + a, input + b, n) == (uint32_t)want);
            }
            memset(expected + a, -16, n);
            assert(aot_memset(actual + a, -16, n) == actual + a);
            assert(!memcmp(actual, expected, sizeof actual));
            for (int back = 0; back < 2; ++back) {
                size_t dst = back ? a : b, src = back ? b : a;
                memcpy(expected, input, sizeof input);
                memcpy(actual, input, sizeof input);
                memmove(expected + dst, expected + src, n);
                assert(aot_memmove(actual + dst, actual + src, n) == actual + dst);
                assert(!memcmp(actual, expected, sizeof actual));
            }
        }
    }
    size_t page = sysconf(_SC_PAGESIZE);
    unsigned char *area = mmap(NULL, 4 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(area != MAP_FAILED && !mprotect(area + page, 2 * page, PROT_READ | PROT_WRITE));
    unsigned char *end = area + 3 * page;
    for (size_t n = 0; n <= 4096; ++n) {
        unsigned char *p = end - n;
        memset(p, 0xfe, n);
        assert(!aot_memchr(p, 0x180, n));
        if (n) {
            end[-1] = 0x80;
            assert(aot_memchr(p, -128, n) == end - 1);
            end[-1] = 0;
            assert(aot_strlen((char *)p) == n - 1);
        }
        aot_memcpy(actual + (n & 7), p, n);
        assert(!aot_memcmp(p, actual + (n & 7), n));
        aot_memset(p, 0xab, n);
        aot_memcpy(p, input + (n & 7), n);
        assert(!memcmp(p, input + (n & 7), n));
    }
    assert(!munmap(area, 4 * page));
    puts("Six RV64 memory primitives passed sizes 0..4096, alignments, overlap and guard-page checks");
}
