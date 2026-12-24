#define _GNU_SOURCE
#include "abi.h"

#include <errno.h>
#include <printf.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>

struct arm_va {
    uintptr_t stack, gr_top, vr_top;
    int gr_offs, vr_offs;
};

static const void *argument(struct arm_va *va, int floating, unsigned size)
{
    if (floating && va->vr_offs < 0) {
        uintptr_t addr = va->vr_top + va->vr_offs;
        va->vr_offs += 16;
        return (const void *)addr;
    }
    if (!floating && va->gr_offs < 0) {
        uintptr_t addr = va->gr_top + va->gr_offs;
        va->gr_offs += 8;
        return (const void *)addr;
    }
    if (size == 16) va->stack = (va->stack + 15) & ~(uintptr_t)15;
    uintptr_t addr = va->stack;
    va->stack += size;
    return (const void *)addr;
}

void aot_format(struct aot_state *s, enum aot_import_kind kind)
{
    unsigned fixed = kind == AOT_PRINTF ? 1 : (kind == AOT_SNPRINTF || kind == AOT_VSNPRINTF) ? 3 : 2;
    const char *fmt = (const char *)(uintptr_t)s->x[fixed - 1];
    struct arm_va guest = {
        s->x[31], (uintptr_t)&s->x[8], (uintptr_t)&s->v[8],
        ((int)fixed - 8) * 8, -128
    };
    if (kind == AOT_VFPRINTF || kind == AOT_VSNPRINTF)
        memcpy(&guest, (const void *)(uintptr_t)s->x[fixed], sizeof(guest));

    enum { MAX_ARGS = 128 };
    int kinds[MAX_ARGS] = {0};
    size_t count = parse_printf_format(fmt, MAX_ARGS, kinds);
    if (count > MAX_ARGS) {
        errno = EOVERFLOW;
        s->x[0] = -1;
        return;
    }

    _Alignas(16) unsigned char args[16 * MAX_ARGS];
    unsigned cursor = 0;
    for (size_t i = 0; i < count; ++i) {
        int base = kinds[i] & ~PA_FLAG_MASK;
        int floating = !(kinds[i] & PA_FLAG_PTR) && (base == PA_FLOAT || base == PA_DOUBLE);
        unsigned size = floating && (kinds[i] & PA_FLAG_LONG_DOUBLE) ? 16 : 8;
        if (size == 16) cursor = (cursor + 15) & ~15u;
        memcpy(args + cursor, argument(&guest, floating, size), size);
        cursor += size;
    }
    va_list va;
    void *tail = args;
    _Static_assert(sizeof(va) == sizeof(tail), "RV64 va_list must have pointer representation");
    memcpy(&va, &tail, sizeof(va));
    int result;
    switch (kind) {
    case AOT_PRINTF: result = vprintf(fmt, va); break;
    case AOT_FPRINTF: case AOT_VFPRINTF: result = vfprintf((FILE *)(uintptr_t)s->x[0], fmt, va); break;
    case AOT_SPRINTF: result = vsprintf((char *)(uintptr_t)s->x[0], fmt, va); break;
    default: result = vsnprintf((char *)(uintptr_t)s->x[0], s->x[1], fmt, va); break;
    }
    s->x[0] = result;
}
