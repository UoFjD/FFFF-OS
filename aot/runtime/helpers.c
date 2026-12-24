#define _POSIX_C_SOURCE 200809L
#include "abi.h"
#include "decode.h"

#include <inttypes.h>
#include <math.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static unsigned field(uint32_t w, unsigned start, unsigned n) { return (w >> start) & ((1u << n) - 1); }
static uint64_t reg(const struct aot_state *s, unsigned r) { return r == 31 ? 0 : s->x[r]; }
static void put(struct aot_state *s, unsigned r, uint64_t value) { if (r != 31) s->x[r] = value; }
static unsigned char *vec(struct aot_state *s, unsigned r) { return (unsigned char *)s->v[r & 31]; }

/* Constant-size copy helpers eliminate runtime-length memcpy@plt calls inside hot loops. */
static inline void copy_bytes_inline(void *dst, const void *src, unsigned bytes)
{
    switch (bytes) {
    case 1: *(unsigned char *)dst = *(const unsigned char *)src; return;
    case 2: { uint16_t v; memcpy(&v, src, 2); memcpy(dst, &v, 2); return; }
    case 4: { uint32_t v; memcpy(&v, src, 4); memcpy(dst, &v, 4); return; }
    default: { uint64_t v; memcpy(&v, src, 8); memcpy(dst, &v, 8); return; }
    }
}

static inline void copy16_aligned(void *dst, const void *src)
{
    const uint64_t *s = (const uint64_t *)src;
    uint64_t *d = (uint64_t *)dst;
    d[0] = s[0];
    d[1] = s[1];
}

static inline void store_element(unsigned char *v, unsigned i, unsigned bytes, uint64_t val)
{
    unsigned char *p = v + i * bytes;
    switch (bytes) {
    case 1: *p = (unsigned char)val; return;
    case 2: { uint16_t x = (uint16_t)val; memcpy(p, &x, 2); return; }
    case 4: { uint32_t x = (uint32_t)val; memcpy(p, &x, 4); return; }
    default: memcpy(p, &val, 8); return;
    }
}

static void structures(struct aot_state *s, uint32_t w, int single)
{
    unsigned rt = field(w, 0, 5), rn = field(w, 5, 5), rm = field(w, 16, 5);
    unsigned load = field(w, 22, 1), post = field(w, 23, 1), q = field(w, 30, 1), len = q ? 16 : 8;
    unsigned char *mem = (void *)(uintptr_t)s->x[rn], *start = mem;
    if (single) {
        unsigned scale = field(w, 14, 2), size = field(w, 10, 2), bit = field(w, 12, 1);
        unsigned n = field(w, 13, 1) * 2 + field(w, 21, 1) + 1;
        int replicate = scale == 3;
        unsigned lane = ((q << 3) | (bit << 2) | size);
        if (replicate) scale = size;
        else {
            if (scale == 2 && size == 1) scale = 3;
            lane >>= scale;
        }
        unsigned bytes = 1u << scale;
        for (unsigned i = 0; i < n; ++i) {
            unsigned char *v = vec(s, rt + i);
            if (replicate) {
                for (unsigned j = 0; j < len; j += bytes) copy_bytes_inline(v + j, mem, bytes);
                if (!q) ((uint64_t *)v)[1] = 0;
            } else if (load) copy_bytes_inline(v + lane * bytes, mem, bytes);
            else copy_bytes_inline(mem, v + lane * bytes, bytes);
            mem += bytes;
        }
    } else {
        unsigned op = field(w, 12, 4);
        static const unsigned reps[16] = {1, 0, 4, 0, 1, 0, 3, 1, 1, 0, 2};
        static const unsigned elements[16] = {4, 0, 1, 0, 3, 0, 1, 1, 2, 0, 1};
        unsigned bytes = 1u << field(w, 10, 2), n = elements[op];
        for (unsigned r = 0; r < reps[op]; ++r) {
            for (unsigned j = 0; j < len; j += bytes) {
                for (unsigned i = 0; i < n; ++i) {
                    unsigned char *v = vec(s, rt + r * n + i);
                    if (load) copy_bytes_inline(v + j, mem, bytes);
                    else copy_bytes_inline(mem, v + j, bytes);
                    mem += bytes;
                }
            }
        }
        if (load && !q)
            for (unsigned i = 0; i < reps[op] * n; ++i) ((uint64_t *)vec(s, rt + i))[1] = 0;
    }
    if (post) s->x[rn] += rm == 31 ? (uint64_t)(mem - start) : s->x[rm];
}

static void permute(struct aot_state *s, uint32_t w, enum aot_op op)
{
    unsigned d = field(w, 0, 5), n = field(w, 5, 5), m = field(w, 16, 5), len = field(w, 30, 1) ? 16 : 8;
    _Alignas(8) unsigned char out[16] = {0};
    unsigned char *a = vec(s, n), *b = vec(s, m), *old = vec(s, d);
    if (op == AOT_TBL) {
        unsigned nregs = field(w, 13, 2) + 1;
        for (unsigned i = 0; i < len; ++i) {
            unsigned sel = b[i];
            out[i] = sel < nregs * 16 ? vec(s, n + sel / 16)[sel % 16] : field(w, 12, 1) ? old[i] : 0;
        }
    } else if (op == AOT_VSELECT) {
        unsigned which = field(w, 22, 2);
        for (unsigned i = 0; i < len; ++i) {
            unsigned mask = which == 1 ? old[i] : which == 2 ? b[i] : (unsigned char)~b[i];
            out[i] = a[i] & mask;
            out[i] |= (which == 1 ? b[i] : old[i]) & ~mask;
        }
    } else {
        unsigned bytes = 1u << field(w, 22, 2), lanes = len / bytes;
        unsigned kind = field(w, 12, 2), part = field(w, 14, 1);
        for (unsigned i = 0; i < lanes; ++i) {
            const unsigned char *src = (kind == 1 ? i < lanes / 2 : !(i & 1)) ? a : b;
            unsigned j = kind == 1 ? (i % (lanes / 2)) * 2 + part :
                         kind == 2 ? (i & ~1u) + part : i / 2 + part * (lanes / 2);
            copy_bytes_inline(out + i * bytes, src + j * bytes, bytes);
        }
    }
    copy16_aligned(old, out);
}

static void add_carry(struct aot_state *s, uint32_t w)
{
    unsigned width = field(w, 31, 1) ? 64 : 32;
    uint64_t mask = width == 64 ? UINT64_MAX : UINT32_MAX;
    uint64_t a = reg(s, field(w, 5, 5)) & mask, b = reg(s, field(w, 16, 5)) & mask;
    if (field(w, 30, 1)) b ^= mask;
    __uint128_t sum = (__uint128_t)a + b + ((s->nzcv >> 1) & 1);
    uint64_t value = (uint64_t)sum & mask;
    put(s, field(w, 0, 5), value);
    if (field(w, 29, 1)) {
        uint64_t overflow = ((~(a ^ b) & (a ^ value)) >> (width - 1)) & 1;
        s->nzcv = ((value >> (width - 1)) << 3) | ((!value) << 2) |
                  ((uint64_t)(sum >> width) << 1) | overflow;
    }
}

static uint64_t fp_round_bits(uint64_t x, unsigned d, unsigned op)
{
    uint64_t y = 0;
    unsigned fraction = d ? 52 : 23;
    uint64_t frac = (UINT64_C(1) << fraction) - 1, exp = (d ? UINT64_C(2047) : 255) << fraction;
    if (!d) x = (uint32_t)x;
    if ((x & exp) == exp) {
        y = x;
        if (x & frac) y |= UINT64_C(1) << (fraction - 1);
    } else {
        double a;
        if (d) memcpy(&a, &x, 8);
        else {
            float b;
            uint32_t bits = x;
            memcpy(&b, &bits, 4);
            a = b;
        }
        double value = op == 1 ? ceil(a) : op == 2 ? floor(a) : op == 3 ? trunc(a) :
                       op == 4 ? round(a) : op == 6 ? rint(a) : nearbyint(a);
        if (d) memcpy(&y, &value, 8);
        else {
            uint32_t bits;
            float b = value;
            memcpy(&bits, &b, 4);
            y = bits;
        }
    }
    return y;
}

static inline uint64_t element(const unsigned char *v, unsigned i, unsigned bytes)
{
    const unsigned char *p = v + i * bytes;
    switch (bytes) {
    case 1: return *p;
    case 2: { uint16_t x; memcpy(&x, p, 2); return x; }
    case 4: { uint32_t x; memcpy(&x, p, 4); return x; }
    default: { uint64_t x; memcpy(&x, p, 8); return x; }
    }
}

static inline int64_t signed_element(uint64_t x, unsigned bytes)
{
    uint64_t sign = UINT64_C(1) << (bytes * 8 - 1);
    return (int64_t)((x ^ sign) - sign);
}

static uint64_t saturate(struct aot_state *s, __int128 value, unsigned bits, int u)
{
    __int128 span = (__int128)1 << (bits - !u);
    __int128 minimum = u ? 0 : -span, maximum = span - 1;
    if (value < minimum || value > maximum) {
        s->fpsr |= 1u << 27;
        value = value < minimum ? minimum : maximum;
    }
    return (uint64_t)value;
}

static void vector_integer(struct aot_state *s, uint32_t w, enum aot_op op)
{
    unsigned d = field(w, 0, 5), n = field(w, 5, 5), m = field(w, 16, 5);
    unsigned q = field(w, 30, 1), u = field(w, 29, 1), size = field(w, 22, 2);
    unsigned len = q ? 16 : 8, bytes = 1u << size;
    uint32_t form = w & 0x0000fc00;
    _Alignas(8) unsigned char out[16] = {0};
    unsigned char *a = vec(s, n), *b = vec(s, m), *dest = vec(s, d);
    if (op == AOT_VSHIFT_ACC) {
        unsigned width = 8, imm = field(w, 16, 7);
        while (width * 2 <= imm) width *= 2;
        bytes = width / 8;
        unsigned shift = 2 * width - imm;
        for (unsigned i = 0; i < len / bytes; ++i) {
            uint64_t raw = element(a, i, bytes);
            int64_t signed_value = signed_element(raw, bytes);
            uint64_t shifted = shift == 64 ? (u || signed_value >= 0 ? 0 : UINT64_MAX) :
                               u ? raw >> shift : (uint64_t)(signed_value >> shift);
            uint64_t value = element(dest, i, bytes) + shifted;
            store_element(out, i, bytes, value);
        }
    } else if (op == AOT_VSHIFT_INSERT) {
        unsigned width = 8, imm = field(w, 16, 7);
        while (width * 2 <= imm) width *= 2;
        bytes = width / 8;
        unsigned shift = imm - width;
        uint64_t mask = (UINT64_C(1) << shift) - 1;
        for (unsigned i = 0; i < len / bytes; ++i) {
            uint64_t value = (element(a, i, bytes) << shift) | (element(dest, i, bytes) & mask);
            store_element(out, i, bytes, value);
        }
    } else if (op == AOT_SHRN) {
        unsigned width = 8, imm = field(w, 16, 7);
        while (width * 2 <= imm) width *= 2;
        bytes = width / 8;
        unsigned shift = 2 * width - imm;
        if (q) *(uint64_t *)out = *(const uint64_t *)dest;
        for (unsigned i = 0; i < 8 / bytes; ++i) {
            uint64_t raw = element(a, i, 2 * bytes), value = raw >> shift;
            if (form == 0x8c00) value += (raw >> (shift - 1)) & 1;
            if (form == 0x9400) value = saturate(s, signed_element(raw, 2 * bytes) >> shift, width, 0);
            store_element(out + q * 8, i, bytes, value);
        }
    } else if (op == AOT_VHIGH) {
        if (q) *(uint64_t *)out = *(const uint64_t *)dest;
        for (unsigned i = 0; i < 8 / bytes; ++i) {
            uint64_t x = element(a, i, 2 * bytes), y = element(b, i, 2 * bytes);
            uint64_t value = (form == 0x6000 ? x - y : x + y) >> (8 * bytes);
            store_element(out + q * 8, i, bytes, value);
        }
    } else if (op == AOT_VREV) {
        unsigned block = u ? 4 : (w & (1u << 12)) ? 2 : 8;
        for (unsigned i = 0; i < len; i += bytes) {
            unsigned at = i ^ (block - bytes);
            copy_bytes_inline(out + i, a + at, bytes);
        }
    } else if (op == AOT_VPAIR) {
        unsigned lanes = len / bytes;
        for (unsigned i = 0; i < lanes; ++i) {
            const unsigned char *src = i < lanes / 2 ? a : b;
            unsigned at = (2 * i) % lanes;
            uint64_t x = element(src, at, bytes), y = element(src, at + 1, bytes);
            int greater = u ? x > y : signed_element(x, bytes) > signed_element(y, bytes);
            uint64_t value = form == 0xbc00 ? x + y : greater == (form == 0xa400) ? x : y;
            store_element(out, i, bytes, value);
        }
    } else {
        if (field(w, 28, 1)) len = 8; // SIMD scalar integer result
        for (unsigned i = 0; i < len / bytes; ++i) {
            uint64_t x = element(a, i, bytes), y = element(b, i, bytes), value = 0;
            int64_t sx = signed_element(x, bytes), sy = signed_element(y, bytes);
            switch (form) {
            case 0x0400: case 0x1400:
                value = u ? (x + y + (form == 0x1400)) >> 1 : (uint64_t)((sx + sy + (form == 0x1400)) >> 1);
                break;
            case 0x0c00: case 0x2c00: {
                __int128 left = u ? (__int128)x : sx, right = u ? (__int128)y : sy;
                value = saturate(s, form == 0x0c00 ? left + right : left - right, 8 * bytes, u);
                break;
            }
            case 0x8c00: value = -(uint64_t)(u ? x == y : (x & y) != 0); break;
            case 0x3400: value = -(uint64_t)(u ? x > y : sx > sy); break;
            case 0x3c00: value = -(uint64_t)(u ? x >= y : sx >= sy); break;
            case 0x8800: value = -(uint64_t)(u ? sx >= 0 : sx > 0); break;
            case 0x9800: value = -(uint64_t)(u ? sx <= 0 : sx == 0); break;
            case 0xa800: value = -(uint64_t)(sx < 0); break;
            case 0x6400: value = (u ? x > y : sx > sy) ? x : y; break;
            case 0x6c00: value = (u ? x < y : sx < sy) ? x : y; break;
            case 0x7400: case 0x7c00:
                value = (u ? x > y : sx > sy) ? x - y : y - x;
                if (form == 0x7c00) value += element(dest, i, bytes);
                break;
            case 0x9400: value = element(dest, i, bytes) + (u ? 0 - x * y : x * y); break;
            case 0x9c00: value = x * y; break;
            }
            store_element(out, i, bytes, value);
        }
    }
    copy16_aligned(dest, out);
}

static inline uint64_t lane64(const unsigned char *p, unsigned i, unsigned size, int sign)
{
    uint64_t x = element(p, i, size);
    return sign ? (uint64_t)signed_element(x, size) : x;
}

static void indexed_multiply(struct aot_state *s, uint32_t w)
{
    unsigned d = field(w, 0, 5), n = field(w, 5, 5), size = field(w, 22, 2);
    unsigned q = field(w, 30, 1), u = field(w, 29, 1), bytes = 1u << size;
    unsigned m = field(w, 16, size == 1 ? 4 : 5), op = field(w, 12, 4);
    unsigned lane = size == 1 ? 4 * field(w, 11, 1) + field(w, 20, 2) :
                                2 * field(w, 11, 1) + field(w, 21, 1);
    int widen = op == 2 || op == 6 || op == 10;
    unsigned result_bytes = bytes << widen, len = q || widen ? 16 : 8;
    _Alignas(8) unsigned char out[16] = {0};
    unsigned char *dest = vec(s, d);
    const unsigned char *src = vec(s, n) + (widen && q ? 8 : 0);
    uint64_t factor = lane64(vec(s, m), lane, bytes, widen && !u);
    for (unsigned i = 0; i < len / result_bytes; ++i) {
        uint64_t value = lane64(src, i, bytes, widen && !u) * factor;
        if (op == 0 || op == 2) value += element(dest, i, result_bytes);
        if (op == 4 || op == 6) value = element(dest, i, result_bytes) - value;
        store_element(out, i, result_bytes, value);
    }
    copy16_aligned(dest, out);
}

static void vector_extend(struct aot_state *s, uint32_t w, enum aot_op op)
{
    unsigned d = field(w, 0, 5), n = field(w, 5, 5), m = field(w, 16, 5);
    unsigned q = field(w, 30, 1), u = field(w, 29, 1), bytes = 1u << field(w, 22, 2);
    _Alignas(8) unsigned char out[16] = {0};
    unsigned char *a = vec(s, n), *b = vec(s, m), *dest = vec(s, d);
    unsigned size = 2 * bytes, count = 8 / bytes;
    if (op == AOT_NARROW_SAT) {
        int to_unsigned = u, from_signed = !u || (w & 0x00002000);
        int64_t minimum = to_unsigned ? 0 : -(INT64_C(1) << (bytes * 8 - 1));
        int64_t maximum = (INT64_C(1) << (bytes * 8 - !to_unsigned)) - 1;
        if (q) *(uint64_t *)out = *(const uint64_t *)dest;
        for (unsigned i = 0; i < count; ++i) {
            uint64_t raw = element(a, i, size);
            int64_t value = from_signed ? signed_element(raw, size) :
                            raw > INT64_MAX ? INT64_MAX : (int64_t)raw;
            if (value > maximum) { value = maximum; s->fpsr |= 1u << 27; }
            if (value < minimum) { value = minimum; s->fpsr |= 1u << 27; }
            store_element(out + q * 8, i, bytes, (uint64_t)value);
        }
    } else {
        const unsigned form = field(w, 12, 4);
        const int shift_long = (w & 0xbf3ffc00) == 0x2e213800;
        const int wide_left = !shift_long && (form == 1 || form == 3);
        if (q) {
            if (!wide_left) a += 8;
            b += 8;
        }
        for (unsigned i = 0; i < count; ++i) {
            uint64_t x = lane64(a, i, wide_left ? size : bytes, !u), y = lane64(b, i, bytes, !u);
            uint64_t value;
            if (shift_long) value = x << (bytes * 8);
            else if (form <= 1) value = x + y;
            else if (form <= 3) value = x - y;
            else if (form == 5 || form == 7) {
                value = (int64_t)x >= (int64_t)y ? x - y : y - x;
                if (form == 5) value += element(dest, i, size);
            } else {
                value = x * y;
                if (form == 8) value += element(dest, i, size);
                if (form == 10) value = element(dest, i, size) - value;
            }
            store_element(out, i, size, value);
        }
    }
    copy16_aligned(dest, out);
}

static void vector_reduce(struct aot_state *s, uint32_t w, enum aot_op op)
{
    unsigned d = field(w, 0, 5), n = field(w, 5, 5), len = field(w, 30, 1) ? 16 : 8;
    unsigned bytes = 1u << field(w, 22, 2), u = field(w, 29, 1);
    _Alignas(8) unsigned char out[16] = {0};
    unsigned char *a = vec(s, n);
    if (op == AOT_VUNARY) {
        uint32_t form = w & 0xbffffc00;
        if (form == 0x2e205800) {
            for (unsigned i = 0; i < len; ++i) out[i] = ~a[i];
        } else if (form == 0x0e205800) {
            for (unsigned i = 0; i < len; ++i) out[i] = __builtin_popcount(a[i]);
        } else if (form == 0x2e605800) {
            for (unsigned i = 0; i < len; ++i) {
                unsigned x = a[i];
                x = ((x & 0x55) << 1) | ((x >> 1) & 0x55);
                x = ((x & 0x33) << 2) | ((x >> 2) & 0x33);
                out[i] = (x << 4) | (x >> 4);
            }
        } else if ((w & 0xbf3ffc00) == 0x2e204800) {
            for (unsigned i = 0; i < len / bytes; ++i) {
                unsigned raw = element(a, i, bytes);
                uint64_t x = raw ? __builtin_clz(raw) - (32 - bytes * 8) : bytes * 8;
                store_element(out, i, bytes, x);
            }
        } else for (unsigned i = 0; i < len / bytes; ++i) {
            uint64_t x = lane64(a, i, bytes, 1);
            if (u || (int64_t)x < 0) x = 0 - x;
            store_element(out, i, bytes, x);
        }
    } else {
        uint64_t value = lane64(a, 0, bytes, !u);
        for (unsigned i = 1; i < len / bytes; ++i) {
            uint64_t x = lane64(a, i, bytes, !u);
            if (w & (1u << 12)) value += x;
            else {
                int greater = (int64_t)x > (int64_t)value;
                if (greater != (int)field(w, 16, 1)) value = x;
            }
        }
        store_element(out, 0, bytes, value);
    }
    copy16_aligned(vec(s, d), out);
}

static void fp_round(struct aot_state *s, uint32_t w, int vector)
{
    unsigned d = field(w, 22, 1), op = field(w, 15, 3), len = d ? 8 : 4;
    unsigned size = len;
    if (vector) {
        int alt = field(w, 12, 1), high = field(w, 23, 1);
        op = field(w, 29, 1) ? (alt ? 6 + high : 4) : high + 2 * alt;
        len = field(w, 30, 1) ? 16 : 8;
    }
    _Alignas(8) unsigned char out[16] = {0};
    for (unsigned i = 0; i < len / size; ++i) {
        uint64_t value = fp_round_bits(element(vec(s, field(w, 5, 5)), i, size), d, op);
        store_element(out, i, size, value);
    }
    copy16_aligned(vec(s, field(w, 0, 5)), out);
}

static void fpsr(struct aot_state *s, uint32_t w)
{
    unsigned r = field(w, 0, 5);
    uint64_t flags;
    if (field(w, 21, 1)) {
        __asm__ volatile ("frflags %0" : "=r"(flags));
        put(s, r, aot_reverse_fp_flags(flags) | s->fpsr);
    } else {
        uint64_t val = reg(s, r);
        s->fpsr = val & 0x08000080;
        flags = aot_reverse_fp_flags(val);
        __asm__ volatile ("fsflags %0" : : "r"(flags));
    }
}

static void small_atomic(struct aot_state *s, uint32_t w)
{
    uintptr_t addr = s->x[field(w, 5, 5)];
    unsigned bytes = 1u << field(w, 30, 2), op = field(w, 12, 4);
    if (addr & (bytes - 1)) { raise(SIGBUS); return; }
    unsigned shift = (addr & 3) * 8;
    uint32_t mask = bytes == 1 ? 0xff : 0xffff, operand = reg(s, field(w, 16, 5)) & mask;
    uint32_t *ptr = (uint32_t *)(addr & ~(uintptr_t)3);
    int cas = (w & 0x3fa07c00) == 0x08a07c00;
    unsigned result = field(w, 0, 5);
    if (cas) result = field(w, 16, 5);
    uint32_t current = __atomic_load_n(ptr, __ATOMIC_SEQ_CST), old, updated;
    do {
        old = (current >> shift) & mask;
        uint32_t value;
        if (cas) {
            if (operand != old) break;
            value = reg(s, field(w, 0, 5));
        } else switch (op) {
        case 0: value = old + operand; break;
        case 1: value = old & ~operand; break;
        case 2: value = old ^ operand; break;
        case 3: value = old | operand; break;
        case 4: value = signed_element(old, bytes) > signed_element(operand, bytes) ? old : operand; break;
        case 5: value = signed_element(old, bytes) < signed_element(operand, bytes) ? old : operand; break;
        case 6: value = old > operand ? old : operand; break;
        case 7: value = old < operand ? old : operand; break;
        default: value = operand; break;
        }
        updated = (current & ~(mask << shift)) | ((value & mask) << shift);
    } while (!__atomic_compare_exchange_n(ptr, &current, updated, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST));
    put(s, result, old);
}

void aot_crypto(struct aot_state *s, uint32_t w, enum aot_op op);

void aot_helper(struct aot_state *s, uint32_t word, uint64_t pc)
{
    enum aot_op op = aot_decode(word);
    switch (op) {
    case AOT_BRK: raise(SIGTRAP); return;
    case AOT_UDF: case AOT_NO_SVE_SME: raise(SIGILL); return;
    case AOT_COUNTER: {
        struct timespec ts;
        if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) abort();
        put(s, field(word, 0, 5), ts.tv_sec * UINT64_C(1000000000) + ts.tv_nsec);
        return;
    }
    case AOT_COUNTER_FREQ: put(s, field(word, 0, 5), 1000000000); return;
    case AOT_ADC: add_carry(s, word); return;
    case AOT_MULTI: case AOT_SINGLE: structures(s, word, op == AOT_SINGLE); return;
    case AOT_TBL: case AOT_PERMUTE: case AOT_VSELECT: permute(s, word, op); return;
    case AOT_FRINT: case AOT_VFRINT: fp_round(s, word, op == AOT_VFRINT); return;
    case AOT_VINT: case AOT_VREV: case AOT_SHRN: case AOT_VSHIFT_ACC:
    case AOT_VSHIFT_INSERT: case AOT_VPAIR: case AOT_VHIGH: vector_integer(s, word, op); return;
    case AOT_INDEXED_MUL: indexed_multiply(s, word); return;
    case AOT_VWIDE: case AOT_NARROW_SAT: vector_extend(s, word, op); return;
    case AOT_VREDUCE: case AOT_VUNARY: vector_reduce(s, word, op); return;
    case AOT_NZCV_RW:
        if (field(word, 21, 1)) put(s, field(word, 0, 5), s->nzcv << 28);
        else s->nzcv = (reg(s, field(word, 0, 5)) >> 28) & 15;
        return;
    case AOT_FPSR_RW: fpsr(s, word); return;
    case AOT_SMALL_ATOMIC: small_atomic(s, word); return;
    case AOT_AES: case AOT_PMULL: case AOT_SHA32: case AOT_SHA64: case AOT_SHA3:
        aot_crypto(s, word, op); return;
    case AOT_UNKNOWN: break;
    }
    fprintf(stderr, "aot: untranslated instruction 0x%08" PRIx32 " at guest PC 0x%" PRIx64 "\n",
            word, pc - AOT_GUEST_BASE);
    exit(126);
}
