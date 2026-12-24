#pragma once
#include <stddef.h>
#include <stdint.h>

#define AOT_MEMORY_FUNCTIONS(X) X(memcpy) X(memmove) X(memset) X(memcmp) X(strlen) X(memchr)

#define AOT_MEMORY __attribute__((section("aot_memory")))

AOT_MEMORY void *aot_memcpy(void *, const void *, size_t);
AOT_MEMORY void *aot_memmove(void *, const void *, size_t);
AOT_MEMORY void *aot_memset(void *, int, size_t);
// The guest libc writes W0, including for negative int results.
AOT_MEMORY uint64_t aot_memcmp(const void *, const void *, size_t);
AOT_MEMORY size_t aot_strlen(const char *);
AOT_MEMORY void *aot_memchr(const void *, int, size_t);

#undef AOT_MEMORY
