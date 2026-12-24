#include <stdint.h>
#include <string.h>

/* Freestanding IEEE-754 binary128 (long double on RV64 lp64d & AArch64)
 * exact implementations of floorl, fmodl, and strtold_l for Factorio M3.
 */

typedef unsigned __int128 u128;

static inline u128 ld_to_bits(long double x) {
    u128 u;
    memcpy(&u, &x, sizeof(u));
    return u;
}

static inline long double bits_to_ld(u128 u) {
    long double x;
    memcpy(&x, &u, sizeof(x));
    return x;
}

long double aot_floorl(long double x) {
    u128 u = ld_to_bits(x);
    int sign = (int)(u >> 127);
    int exp = (int)((u >> 112) & 0x7FFFU);
    u128 frac = u & (((u128)1 << 112) - 1);

    if (exp == 0x7FFF) return x; /* NaN or Inf */
    if (exp == 0 && frac == 0) return x; /* +-0 */

    int e = exp - 16383;
    if (e >= 112) return x; /* already integral */
    if (e < 0) {
        if (!sign) return 0.0L;
        return -1.0L;
    }

    int frac_bits = 112 - e;
    u128 mask = ((u128)1 << frac_bits) - 1;
    if ((u & mask) == 0) return x; /* exact integer */

    u &= ~mask;
    if (sign) {
        /* Negative non-integer: decrement toward -inf (increase magnitude by 1 ULP at bit frac_bits) */
        u += ((u128)1 << frac_bits);
    }
    return bits_to_ld(u);
}

long double aot_fmodl(long double x, long double y) {
    u128 ux = ld_to_bits(x);
    u128 uy = ld_to_bits(y);
    int sx = (int)(ux >> 127);
    int ex = (int)((ux >> 112) & 0x7FFFU);
    int ey = (int)((uy >> 112) & 0x7FFFU);
    u128 fx = ux & (((u128)1 << 112) - 1);
    u128 fy = uy & (((u128)1 << 112) - 1);

    /* NaN, x == Inf, or y == 0 -> quiet NaN */
    if ((ex == 0x7FFF) || (ey == 0x7FFF && fy != 0) || (ey == 0 && fy == 0)) {
        u128 qnan = ((u128)0x7FFF800000000000ULL << 64);
        return bits_to_ld(qnan);
    }
    /* |x| < |y| or x == 0 or y == Inf -> x */
    u128 ax = ux & ~((u128)1 << 127);
    u128 ay = uy & ~((u128)1 << 127);
    if (ax < ay || (ex == 0 && fx == 0) || ey == 0x7FFF) return x;
    if (ax == ay) return bits_to_ld((u128)sx << 127);

    /* Normalize mantissas to 113-bit integers with bit 112 set */
    u128 mx, my;
    if (ex == 0) {
        mx = fx;
        ex = 1;
        while ((mx & ((u128)1 << 112)) == 0) { mx <<= 1; ex--; }
    } else {
        mx = fx | ((u128)1 << 112);
    }
    if (ey == 0) {
        my = fy;
        ey = 1;
        while ((my & ((u128)1 << 112)) == 0) { my <<= 1; ey--; }
    } else {
        my = fy | ((u128)1 << 112);
    }

    int n = ex - ey;
    while (n > 0) {
        if (mx >= my) mx -= my;
        mx <<= 1;
        n--;
    }
    if (mx >= my) mx -= my;

    if (mx == 0) return bits_to_ld((u128)sx << 127);

    /* Renormalize remainder */
    while ((mx & ((u128)1 << 112)) == 0) {
        mx <<= 1;
        ey--;
    }
    u128 res;
    if (ey > 0) {
        res = ((u128)sx << 127) | ((u128)ey << 112) | (mx & (((u128)1 << 112) - 1));
    } else {
        int shift = 1 - ey;
        if (shift >= 113) res = ((u128)sx << 127);
        else res = ((u128)sx << 127) | (mx >> shift);
    }
    return bits_to_ld(res);
}

static int is_space_c(unsigned char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f';
}

long double aot_strtold_l(const char *nptr, char **endptr, void *loc) {
    (void)loc;
    const char *p = nptr;
    while (is_space_c((unsigned char)*p)) p++;

    int neg = 0;
    if (*p == '-') { neg = 1; p++; }
    else if (*p == '+') { p++; }

    /* inf / nan */
    if ((p[0] == 'i' || p[0] == 'I') && (p[1] == 'n' || p[1] == 'N') && (p[2] == 'f' || p[2] == 'F')) {
        p += 3;
        if ((p[0] == 'i' || p[0] == 'I') && (p[1] == 'n' || p[1] == 'N') &&
            (p[2] == 'i' || p[2] == 'I') && (p[3] == 't' || p[3] == 'T') &&
            (p[4] == 'y' || p[4] == 'Y')) p += 5;
        if (endptr) *endptr = (char *)p;
        u128 inf = ((u128)neg << 127) | ((u128)0x7FFFU << 112);
        return bits_to_ld(inf);
    }
    if ((p[0] == 'n' || p[0] == 'N') && (p[1] == 'a' || p[1] == 'A') && (p[2] == 'n' || p[2] == 'N')) {
        p += 3;
        if (*p == '(') {
            const char *q = p + 1;
            while (*q && *q != ')') q++;
            if (*q == ')') p = q + 1;
        }
        if (endptr) *endptr = (char *)p;
        u128 qnan = ((u128)0x7FFF800000000000ULL << 64);
        return bits_to_ld(qnan);
    }

    int has_digits = 0;
    long double val = 0.0L;
    int exp10 = 0;

    if (p[0] == '0' && (p[1] == 'x' || p[1] == 'X')) {
        p += 2;
        int exp2 = 0;
        while (1) {
            int d = -1;
            if (*p >= '0' && *p <= '9') d = *p - '0';
            else if (*p >= 'a' && *p <= 'f') d = *p - 'a' + 10;
            else if (*p >= 'A' && *p <= 'F') d = *p - 'A' + 10;
            else break;
            has_digits = 1;
            val = val * 16.0L + (long double)d;
            p++;
        }
        if (*p == '.') {
            p++;
            while (1) {
                int d = -1;
                if (*p >= '0' && *p <= '9') d = *p - '0';
                else if (*p >= 'a' && *p <= 'f') d = *p - 'a' + 10;
                else if (*p >= 'A' && *p <= 'F') d = *p - 'A' + 10;
                else break;
                has_digits = 1;
                val = val * 16.0L + (long double)d;
                exp2 -= 4;
                p++;
            }
        }
        if (!has_digits) {
            if (endptr) *endptr = (char *)nptr;
            return 0.0L;
        }
        if (*p == 'p' || *p == 'P') {
            const char *ep = p + 1;
            int eneg = 0;
            if (*ep == '-') { eneg = 1; ep++; }
            else if (*ep == '+') { ep++; }
            if (*ep >= '0' && *ep <= '9') {
                int e = 0;
                while (*ep >= '0' && *ep <= '9') {
                    if (e < 100000) e = e * 10 + (*ep - '0');
                    ep++;
                }
                exp2 += eneg ? -e : e;
                p = ep;
            }
        }
        while (exp2 > 0) { val *= 2.0L; exp2--; }
        while (exp2 < 0) { val *= 0.5L; exp2++; }
        if (endptr) *endptr = (char *)p;
        return neg ? -val : val;
    }

    while (*p >= '0' && *p <= '9') {
        has_digits = 1;
        val = val * 10.0L + (long double)(*p - '0');
        p++;
    }
    if (*p == '.') {
        p++;
        while (*p >= '0' && *p <= '9') {
            has_digits = 1;
            val = val * 10.0L + (long double)(*p - '0');
            exp10--;
            p++;
        }
    }
    if (!has_digits) {
        if (endptr) *endptr = (char *)nptr;
        return 0.0L;
    }
    if (*p == 'e' || *p == 'E') {
        const char *ep = p + 1;
        int eneg = 0;
        if (*ep == '-') { eneg = 1; ep++; }
        else if (*ep == '+') { ep++; }
        if (*ep >= '0' && *ep <= '9') {
            int e = 0;
            while (*ep >= '0' && *ep <= '9') {
                if (e < 100000) e = e * 10 + (*ep - '0');
                ep++;
            }
            exp10 += eneg ? -e : e;
            p = ep;
        }
    }
    if (exp10 > 0) {
        long double base = 10.0L;
        int e = exp10;
        while (e > 0) {
            if (e & 1) val *= base;
            base *= base;
            e >>= 1;
        }
    } else if (exp10 < 0) {
        long double base = 10.0L;
        int e = -exp10;
        long double div = 1.0L;
        while (e > 0) {
            if (e & 1) div *= base;
            base *= base;
            e >>= 1;
        }
        val /= div;
    }
    if (endptr) *endptr = (char *)p;
    return neg ? -val : val;
}

void aot_floorl_out(const uint64_t x[2], uint64_t out[2]) {
    long double v;
    memcpy(&v, x, 16);
    long double r = aot_floorl(v);
    memcpy(out, &r, 16);
}

void aot_fmodl_out(const uint64_t x[2], const uint64_t y[2], uint64_t out[2]) {
    long double a, b;
    memcpy(&a, x, 16);
    memcpy(&b, y, 16);
    long double r = aot_fmodl(a, b);
    memcpy(out, &r, 16);
}

void aot_strtold_l_out(const char *nptr, char **endptr, void *loc, uint64_t out[2]) {
    long double r = aot_strtold_l(nptr, endptr, loc);
    memcpy(out, &r, 16);
}
