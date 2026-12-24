#include "abi.h"
#include "decode.h"

#include <string.h>

static uint8_t xtime(uint8_t x) { return (x << 1) ^ (0x1b & -(x >> 7)); }

static uint8_t gf_multiply(uint8_t a, uint8_t b)
{
    uint8_t out = 0;
    for (unsigned i = 0; i < 8; ++i) {
        out ^= a & -(b & 1);
        b >>= 1;
        a = xtime(a);
    }
    return out;
}

static uint8_t gf_inverse(uint8_t x)
{
    uint8_t result = 1;
    for (unsigned bit = 1; bit < 256; bit <<= 1) {
        if (bit != 1) result = gf_multiply(result, x); // x^254, including x == 0
        x = gf_multiply(x, x);
    }
    return result;
}

static uint8_t rol8(uint8_t x, unsigned n) { return (x << n) | (x >> (8 - n)); }

static void aes(uint64_t *dest, const uint64_t *source, unsigned op)
{
    const uint8_t *in = (const uint8_t *)source, *state = (const uint8_t *)dest;
    uint8_t result[16];
    if (op < 2) {
        for (unsigned i = 0; i < 16; ++i) {
            unsigned row = i & 3, column = i / 4;
            unsigned j = ((column + (op ? 4 - row : row)) & 3) * 4 + row;
            uint8_t x = in[j] ^ state[j];
            if (op) result[i] = gf_inverse(rol8(x, 1) ^ rol8(x, 3) ^ rol8(x, 6) ^ 0x05);
            else {
                x = gf_inverse(x);
                result[i] = x ^ rol8(x, 1) ^ rol8(x, 2) ^ rol8(x, 3) ^ rol8(x, 4) ^ 0x63;
            }
        }
    } else {
        for (unsigned col = 0; col < 16; col += 4) {
            uint8_t x[4];
            memcpy(x, in + col, 4);
            if (op == 3) {
                uint8_t a = xtime(xtime(x[0] ^ x[2])), b = xtime(xtime(x[1] ^ x[3]));
                x[0] ^= a;
                x[2] ^= a;
                x[1] ^= b;
                x[3] ^= b;
            }
            uint8_t sum = x[0] ^ x[1] ^ x[2] ^ x[3];
            for (unsigned i = 0; i < 4; ++i) result[col + i] = x[i] ^ sum ^ xtime(x[i] ^ x[(i + 1) & 3]);
        }
    }
    memcpy(dest, result, sizeof(result));
}

static unsigned __int128 polynomial(uint64_t a, uint64_t b, unsigned bits)
{
    unsigned __int128 result = 0;
    for (unsigned i = 0; i < bits; ++i)
        result ^= ((unsigned __int128)a << i) & -(unsigned __int128)((b >> i) & 1);
    return result;
}

static uint64_t choose(uint64_t x, uint64_t y, uint64_t z) { return (x & y) ^ (~x & z); }
static uint64_t majority(uint64_t x, uint64_t y, uint64_t z) { return (x & y) ^ (x & z) ^ (y & z); }
static uint32_t ror32(uint32_t x, unsigned n) { return (x >> n) | (x << (32 - n)); }
static uint64_t ror64(uint64_t x, unsigned n) { return (x >> n) | (x << ((64 - n) & 63)); }
static uint32_t big0_32(uint32_t x) { return ror32(x, 2) ^ ror32(x, 13) ^ ror32(x, 22); }
static uint32_t big1_32(uint32_t x) { return ror32(x, 6) ^ ror32(x, 11) ^ ror32(x, 25); }
static uint32_t small0_32(uint32_t x) { return ror32(x, 7) ^ ror32(x, 18) ^ (x >> 3); }
static uint32_t small1_32(uint32_t x) { return ror32(x, 17) ^ ror32(x, 19) ^ (x >> 10); }
static uint64_t big0_64(uint64_t x) { return ror64(x, 28) ^ ror64(x, 34) ^ ror64(x, 39); }
static uint64_t big1_64(uint64_t x) { return ror64(x, 14) ^ ror64(x, 18) ^ ror64(x, 41); }
static uint64_t small0_64(uint64_t x) { return ror64(x, 1) ^ ror64(x, 8) ^ (x >> 7); }
static uint64_t small1_64(uint64_t x) { return ror64(x, 19) ^ ror64(x, 61) ^ (x >> 6); }

static void push_round(uint32_t state[4], uint32_t head)
{
    memmove(state + 1, state, 3 * sizeof(*state));
    state[0] = head;
}

static void sha32(uint64_t *dest, const uint64_t *lhs, const uint64_t *rhs, uint32_t w)
{
    uint32_t d[4], a[4], b[4];
    memcpy(d, dest, sizeof(d));
    memcpy(a, lhs, sizeof(a));
    memcpy(b, rhs, sizeof(b));
    unsigned op = (w >> 12) & 7;
    if (w & (1u << 21)) {
        if (op == 0) { // SHA1H
            memset(d, 0, sizeof(d));
            d[0] = ror32(a[0], 2);
        } else if (op == 1) { // SHA1SU1
            for (unsigned i = 0; i < 4; ++i) d[i] = ror32(d[i] ^ (i == 3 ? d[0] : a[i + 1]), 31);
        } else { // SHA256SU0
            for (unsigned i = 0; i < 4; ++i) d[i] += small0_32(i == 3 ? a[0] : d[i + 1]);
        }
    } else if (op <= 2) { // SHA1C, SHA1P, SHA1M
        uint32_t tail = a[0];
        for (unsigned i = 0; i < 4; ++i) {
            uint32_t f = op == 0 ? choose(d[1], d[2], d[3]) :
                         op == 1 ? d[1] ^ d[2] ^ d[3] : majority(d[1], d[2], d[3]);
            uint32_t head = ror32(d[0], 27) + f + tail + b[i];
            tail = d[3];
            push_round(d, head);
            d[2] = ror32(d[2], 2);
        }
    } else if (op == 3) { // SHA1SU0
        for (unsigned i = 0; i < 4; ++i) d[i] ^= b[i] ^ (i < 2 ? d[i + 2] : a[i - 2]);
    } else if (op == 4) { // SHA256H
        for (unsigned i = 0; i < 4; ++i) {
            uint32_t t = a[3] + big1_32(a[0]) + choose(a[0], a[1], a[2]) + b[i];
            push_round(a, d[3] + t);
            push_round(d, t + big0_32(d[0]) + majority(d[0], d[1], d[2]));
        }
    } else if (op == 5) { // SHA256H2
        for (unsigned i = 0; i < 4; ++i)
            push_round(d, a[3 - i] + d[3] + big1_32(d[0]) + choose(d[0], d[1], d[2]) + b[i]);
    } else { // SHA256SU1
        for (unsigned i = 0; i < 4; ++i)
            d[i] += small1_32(i < 2 ? b[i + 2] : d[i - 2]) + (i == 3 ? b[0] : a[i + 1]);
    }
    memcpy(dest, d, sizeof(d));
}

static void sha64(uint64_t *dest, const uint64_t *a, const uint64_t *b, uint32_t w)
{
    uint64_t x = dest[0], y = dest[1];
    switch ((w & (1u << 23)) ? 4 : (w >> 10) & 3) {
    case 0: { // SHA512H
        y += big1_64(b[1]) + choose(b[1], a[0], a[1]);
        uint64_t next = y + b[0];
        x += big1_64(next) + choose(next, b[1], a[0]);
        break;
    }
    case 1: // SHA512H2
        y += big0_64(b[0]) + majority(b[0], b[1], a[0]);
        x += big0_64(y) + majority(y, b[0], b[1]);
        break;
    case 2: // SHA512SU1
        x += small1_64(a[0]) + b[0];
        y += small1_64(a[1]) + b[1];
        break;
    case 3: // RAX1
        x = a[0] ^ ror64(b[0], 63);
        y = a[1] ^ ror64(b[1], 63);
        break;
    case 4: // SHA512SU0
        x += small0_64(y);
        y += small0_64(a[0]);
        break;
    }
    dest[0] = x;
    dest[1] = y;
}

void aot_crypto(struct aot_state *s, uint32_t w, enum aot_op op)
{
    uint64_t *dest = s->v[w & 31];
    const uint64_t *a = s->v[(w >> 5) & 31], *b = s->v[(w >> 16) & 31];
    if (op == AOT_AES) aes(dest, a, (w >> 12) & 3);
    else if (op == AOT_PMULL) {
        unsigned half = (w >> 30) & 1;
        if (w & (1u << 23)) {
            unsigned __int128 value = polynomial(a[half], b[half], 64);
            memcpy(dest, &value, sizeof(value));
        } else {
            uint16_t products[8];
            for (unsigned i = 0; i < 8; ++i)
                products[i] = polynomial((uint8_t)(a[half] >> (8 * i)), (uint8_t)(b[half] >> (8 * i)), 8);
            memcpy(dest, products, sizeof(products));
        }
    } else if (op == AOT_SHA32) sha32(dest, a, b, w);
    else if (op == AOT_SHA64) sha64(dest, a, b, w);
    else {
        const uint64_t *c = s->v[(w >> 10) & 31];
        for (unsigned i = 0; i < 2; ++i) {
            if (w & (1u << 23)) dest[i] = ror64(a[i] ^ b[i], (w >> 10) & 63); // XAR
            else dest[i] = a[i] ^ ((w & (1u << 21)) ? b[i] & ~c[i] : b[i] ^ c[i]); // BCAX/EOR3
        }
    }
}
