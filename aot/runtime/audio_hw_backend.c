#define _XOPEN_SOURCE 700
#include "audio_hw_backend.h"
#include "abi.h"

#include <dirent.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { TAPS = 10, COEFF_WORDS = 8 * TAPS * 4, PAIR_BYTES = 8, MIN_BATCH = 32 };
enum { MMIO_BYTES = 4096, DMA_BYTES = 2 * 1024 * 1024, TIMEOUT_NS = 100 * 1000 * 1000 };

_Static_assert(sizeof(float) == 4 && sizeof(int16_t) == 2, "ADSP sample layout");

static uint32_t float_bits(float value)
{
    uint32_t bits;
    memcpy(&bits, &value, sizeof(bits));
    return bits;
}

static void store_float_bits(float *dst, uint32_t bits)
{
    memcpy(dst, &bits, sizeof(bits));
}

// A1-RTL contract: flush exponent zero, and reject exponent >= 132 (including
// -32, both infinities and every NaN). The implicit bit gives a 24-bit
// significand. Scaling by 2^26 shifts it by exp - 124; round the unsigned
// magnitude to nearest, ties to even (RNE), before applying the sign.
static int32_t fp32_to_q5_26(uint32_t bits, int *overflow)
{
    unsigned exp = (bits >> 23) & 0xffu;
    if (exp == 0) return 0;
    if (exp >= 132) {
        *overflow = 1;
        return 0;
    }
    uint32_t sig = (1u << 23) | (bits & 0x7fffffu);
    int shift = (int)exp - 124;
    uint32_t mag;
    if (shift >= 0) {
        mag = sig << shift;
    } else {
        unsigned rshift = -shift;
        if (rshift >= 25) return 0;
        uint32_t q = sig >> rshift;
        uint32_t half = 1u << (rshift - 1);
        uint32_t rem = sig & ((1u << rshift) - 1);
        mag = q + (rem > half || (rem == half && (q & 1u)));
    }
    return bits >> 31 ? -(int32_t)mag : (int32_t)mag;
}

// A wide Q5.26 accumulation is normalized at its highest set bit. Binary32's
// biased exponent is msb + 127 - 26. Retain 24 significand bits with RNE
// and renormalize a rounding carry. Exact zero always encodes as +0.
static uint32_t q5_26_to_fp32(int64_t val)
{
    if (val == 0) return 0;
    uint32_t sign = val < 0;
    uint64_t mag = sign ? 0 - (uint64_t)val : (uint64_t)val;
    unsigned msb = 63 - __builtin_clzll(mag);
    unsigned exp = msb + 101;
    uint32_t sig;
    if (msb <= 23) {
        sig = (uint32_t)(mag << (23 - msb));
    } else {
        unsigned rshift = msb - 23;
        uint64_t half = UINT64_C(1) << (rshift - 1);
        uint64_t rem = mag & ((UINT64_C(1) << rshift) - 1);
        sig = (uint32_t)(mag >> rshift);
        sig += rem > half || (rem == half && (sig & 1u));
        if (sig == (1u << 24)) {
            sig >>= 1;
            ++exp;
        }
    }
    return (sign << 31) | (exp << 23) | (sig & 0x7fffffu);
}

// Low bits are the nonnegative remainder relative to the arithmetic floor,
// even for a negative product. Subtraction makes division exact in C11.
// RNE increments the floor past half or at half when the floor is odd.
static int64_t round_shift_rne(int64_t val, unsigned shift)
{
    int64_t scale = INT64_C(1) << shift;
    uint64_t rem = (uint64_t)val & ((uint64_t)scale - 1);
    int64_t floor_q = (val - (int64_t)rem) / scale;
    uint64_t half = (uint64_t)scale >> 1;
    return floor_q + (rem > half || (rem == half && ((uint64_t)floor_q & 1)));
}

static int64_t q5_26_mul_rne(int32_t a, int32_t b)
{
    return round_shift_rne((int64_t)a * b, 26);
}

static int model_resample(const float *src, float *dst, const float *coeff,
                          uint32_t count, uint64_t *cursor_io, uint64_t step)
{
    int32_t coeff_q26[COEFF_WORDS];
    int ovf = 0;
    for (unsigned i = 0; i < COEFF_WORDS; ++i)
        coeff_q26[i] = fp32_to_q5_26(float_bits(coeff[i]), &ovf);
    if (ovf) return ADSP_ERR_OVERFLOW;

    uint64_t cursor = *cursor_io;
    for (uint32_t i = 0; i < count; ++i, cursor += step) {
        size_t idx = (uint32_t)(cursor >> 32);
        unsigned sub = (cursor >> 29) & 7u;
        // Discard the three low fraction bits. Round each power, polynomial
        // product and sample product separately before wide accumulation.
        int32_t f = (int32_t)((cursor & 0x1fffffffu) >> 3);
        int32_t f2 = (int32_t)q5_26_mul_rne(f, f);
        int32_t f3 = (int32_t)q5_26_mul_rne(f, f2);
        int64_t acc_l = 0, acc_r = 0;
        for (unsigned tap = 0; tap < TAPS; ++tap) {
            const int32_t *c = coeff_q26 + (sub * TAPS + tap) * 4;
            int64_t w = (int64_t)c[0] + q5_26_mul_rne(c[1], f) +
                        q5_26_mul_rne(c[2], f2) + q5_26_mul_rne(c[3], f3);
            if (w > INT32_MAX || w < -INT32_MAX) return ADSP_ERR_OVERFLOW;
            int32_t l = fp32_to_q5_26(float_bits(src[2 * (idx + tap)]), &ovf);
            int32_t r = fp32_to_q5_26(float_bits(src[2 * (idx + tap) + 1]), &ovf);
            if (ovf) return ADSP_ERR_OVERFLOW;
            acc_l += q5_26_mul_rne(l, (int32_t)w);
            acc_r += q5_26_mul_rne(r, (int32_t)w);
        }
        store_float_bits(dst + 2 * (size_t)i, q5_26_to_fp32(acc_l));
        store_float_bits(dst + 2 * (size_t)i + 1, q5_26_to_fp32(acc_r));
    }
    *cursor_io = cursor;
    return ADSP_OK;
}

static int validate_samples(const float *src, size_t count)
{
    for (size_t i = 0; i < count; ++i)
        if (((float_bits(src[i]) >> 23) & 0xffu) >= 132) return ADSP_ERR_OVERFLOW;
    return ADSP_OK;
}

static int model_mix(const float *src, float *dst, uint32_t count, float gain_l, float gain_r)
{
    int ovf = 0;
    int32_t gains[] = {fp32_to_q5_26(float_bits(gain_l), &ovf),
                       fp32_to_q5_26(float_bits(gain_r), &ovf)};
    size_t samples = 2 * (size_t)count;
    if (ovf || validate_samples(src, samples) || validate_samples(dst, samples))
        return ADSP_ERR_OVERFLOW;
    for (size_t i = 0; i < samples; ++i) {
        int32_t s = fp32_to_q5_26(float_bits(src[i]), &ovf);
        int32_t d = fp32_to_q5_26(float_bits(dst[i]), &ovf);
        store_float_bits(dst + i, q5_26_to_fp32((int64_t)d + q5_26_mul_rne(s, gains[i & 1])));
    }
    return ADSP_OK;
}

static int model_convert(const float *src, int16_t *dst, uint32_t count)
{
    if (validate_samples(src, count)) return ADSP_ERR_OVERFLOW;
    int ovf = 0;
    for (uint32_t i = 0; i < count; ++i) {
        int32_t q = fp32_to_q5_26(float_bits(src[i]), &ovf);
        // Q5.26 to S16 first rounds right by eleven, then saturates.
        int64_t rounded = round_shift_rne(q, 11);
        dst[i] = rounded > INT16_MAX ? INT16_MAX : rounded < INT16_MIN ? INT16_MIN : (int16_t)rounded;
    }
    return ADSP_OK;
}

static pthread_once_t backend_once = PTHREAD_ONCE_INIT;
static _Atomic(adsp_backend_t) backend = ADSP_BACKEND_SOFT;

static struct {
    volatile uint32_t *regs;
    unsigned char *pool;
    uint32_t pool_pa;
    pid_t owner;
    pthread_mutex_t mutex;
} uio = {.mutex = PTHREAD_MUTEX_INITIALIZER};

// Order both device I/O and coherent DMA memory. A C11 fence alone on RV64
// need not order the I/O domain.
static void io_fence(void)
{
#if defined(__riscv)
    __asm__ volatile("fence iorw, iorw" ::: "memory");
#else
    atomic_thread_fence(memory_order_seq_cst);
#endif
}

static uint32_t reg_read(unsigned reg)
{
    return uio.regs[reg / 4];
}

static void reg_write(unsigned reg, uint32_t value)
{
    uio.regs[reg / 4] = value;
}

static int read_map_attr(const char *name, unsigned map, const char *attr, uint64_t *value)
{
    char path[512];
    int n = snprintf(path, sizeof(path), "/sys/class/uio/%s/maps/map%u/%s", name, map, attr);
    if (n < 0 || (size_t)n >= sizeof(path)) return 0;
    FILE *file = fopen(path, "r");
    if (!file) return 0;
    int ok = fscanf(file, "%" SCNx64, value) == 1;
    fclose(file);
    return ok;
}

static int map_info(const char *name, unsigned map, size_t need, uint64_t *addr)
{
    uint64_t size, offset;
    return read_map_attr(name, map, "addr", addr) &&
           read_map_attr(name, map, "size", &size) && size >= need &&
           read_map_attr(name, map, "offset", &offset) && offset == 0;
}

static int open_uio(const char *path, const char *name)
{
    uint64_t mmio_pa, pool_pa;
    if (!map_info(name, 0, MMIO_BYTES, &mmio_pa) || mmio_pa != ADSP_MMIO_BASE ||
        !map_info(name, 1, DMA_BYTES, &pool_pa) ||
        pool_pa > UINT32_MAX - (DMA_BYTES - 1) || pool_pa % PAIR_BYTES != 0)
        return 0;

    long page = sysconf(_SC_PAGESIZE);
    if (page <= 0) return 0;
    int fd = open(path, O_RDWR | O_SYNC | O_CLOEXEC);
    if (fd < 0) return 0;
    struct stat device;
    if (fstat(fd, &device) != 0 || !S_ISCHR(device.st_mode)) {
        close(fd);
        return 0;
    }
    // Serialize ownership of the physical pool across processes when the kernel
    // enables CONFIG_FILE_LOCKING (F_GETLK succeeds). On minimal embedded
    // kernels built without CONFIG_FILE_LOCKING, F_GETLK returns -EINVAL.
    struct flock probe = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    if (fcntl(fd, F_GETLK, &probe) == 0) {
        struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
        if (fcntl(fd, F_SETLK, &lock) < 0) {
            close(fd);
            return 0;
        }
    }
    void *regs = mmap(NULL, MMIO_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    void *pool = regs == MAP_FAILED ? MAP_FAILED :
        mmap(NULL, DMA_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, (off_t)page);
    if (pool == MAP_FAILED || *(volatile uint32_t *)regs != ADSP_MAGIC) {
        if (pool != MAP_FAILED) munmap(pool, DMA_BYTES);
        if (regs != MAP_FAILED) munmap(regs, MMIO_BYTES);
        close(fd);
        return 0;
    }
    // Keep fd open to retain the device lock for the lifetime of the mappings.
    uio.owner = getpid();
    uio.regs = regs;
    uio.pool = pool;
    uio.pool_pa = (uint32_t)pool_pa;
    return 1;
}

static int is_uio_name(const char *name)
{
    return strncmp(name, "uio", 3) == 0 && name[3] &&
           name[3 + strspn(name + 3, "0123456789")] == '\0';
}

static int is_audio_uio(const char *name)
{
    char path[512], label[64];
    int n = snprintf(path, sizeof(path), "/sys/class/uio/%s/name", name);
    if (n < 0 || (size_t)n >= sizeof(path)) return 0;
    FILE *file = fopen(path, "r");
    if (!file) return 0;
    int ok = fgets(label, sizeof(label), file) != NULL;
    fclose(file);
    if (!ok) return 0;
    label[strcspn(label, "\r\n")] = '\0';
    return strcmp(label, "audio-dsp@14020000") == 0 || strcmp(label, "audio-dsp") == 0;
}

static int discover_uio(void)
{
    const char *override = getenv("FFFF_AUDIO_UIO_DEV");
    if (override && *override) {
        char path[PATH_MAX];
        int n = is_uio_name(override) ? snprintf(path, sizeof(path), "/dev/%s", override) :
                                       snprintf(path, sizeof(path), "%s", override);
        if (n < 0 || (size_t)n >= sizeof(path)) return 0;
        char *resolved = realpath(path, NULL);
        if (!resolved) return 0;
        const char *name = strrchr(resolved, '/') + 1;
        int found = is_uio_name(name) && open_uio(resolved, name);
        free(resolved);
        return found;
    }
    DIR *dir = opendir("/sys/class/uio");
    if (!dir) return 0;
    struct dirent *entry;
    int found = 0;
    while ((entry = readdir(dir)) != NULL) {
        const char *name = entry->d_name;
        if (!is_uio_name(name) || !is_audio_uio(name)) continue;
        char path[512];
        int n = snprintf(path, sizeof(path), "/dev/%s", name);
        if (n > 0 && (size_t)n < sizeof(path) && open_uio(path, name)) {
            found = 1;
            break;
        }
    }
    closedir(dir);
    return found;
}

static void init_backend(void)
{
    const char *value = getenv("FFFF_AUDIO_BACKEND");
    if (value && strcmp(value, "q26_model") == 0)
        atomic_store(&backend, ADSP_BACKEND_Q26_MODEL);
    else if (value && strcmp(value, "uio_hw") == 0 && discover_uio())
        atomic_store(&backend, ADSP_BACKEND_UIO_HW);
}

adsp_backend_t adsp_get_backend(void)
{
    pthread_once(&backend_once, init_backend);
    adsp_backend_t mode = atomic_load_explicit(&backend, memory_order_relaxed);
    // A forked child inherits the mappings and mutex, but owns neither.
    if (mode == ADSP_BACKEND_UIO_HW && uio.owner != getpid()) return ADSP_BACKEND_SOFT;
    return mode;
}

static uint64_t monotonic_ns(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) return 0;
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static void reset_uio(void)
{
    reg_write(REG_CTRL, ADSP_CTRL_SOFT_RESET);
    io_fence();
}

struct dma_job {
    const void *src;
    void *dst;
    const float *coeff;
    size_t src_bytes, dst_bytes;
    uint32_t opcode, count, gain_l, gain_r;
    uint64_t cursor, step;
};

static int run_uio(struct dma_job *job)
{
    if (job->src_bytes > DMA_BYTES || job->dst_bytes > DMA_BYTES) return ADSP_ERR_UNAVAILABLE;
    size_t dst_offset = (job->src_bytes + 7) & ~(size_t)7;
    size_t coeff_offset = dst_offset + ((job->dst_bytes + 7) & ~(size_t)7);
    if (coeff_offset + (job->coeff ? COEFF_WORDS * sizeof(float) : 0) > DMA_BYTES)
        return ADSP_ERR_UNAVAILABLE;

    pthread_mutex_lock(&uio.mutex);
    int result = ADSP_ERR_HW;
    if (atomic_load_explicit(&backend, memory_order_relaxed) != ADSP_BACKEND_UIO_HW)
        goto unlock;

    uint32_t status = reg_read(REG_STATUS);
    if (status & ADSP_STATUS_BUSY) goto unlock;
    if (status & (ADSP_STATUS_FAULT | ADSP_STATUS_OVERFLOW_FALLBACK)) reset_uio();
    reg_write(REG_STATUS, ADSP_STATUS_DONE);
    io_fence();
    if (reg_read(REG_STATUS) & (ADSP_STATUS_BUSY | ADSP_STATUS_DONE |
                                ADSP_STATUS_OVERFLOW_FALLBACK | ADSP_STATUS_FAULT))
        goto failed;

    memcpy(uio.pool, job->src, job->src_bytes);
    if (job->opcode == OP_MIX_GAIN_STEREO)
        memcpy(uio.pool + dst_offset, job->dst, job->dst_bytes);
    if (job->coeff)
        memcpy(uio.pool + coeff_offset, job->coeff, COEFF_WORDS * sizeof(float));

    reg_write(REG_OPCODE, job->opcode);
    reg_write(REG_SRC_PA, uio.pool_pa);
    reg_write(REG_DST_PA, uio.pool_pa + (uint32_t)dst_offset);
    reg_write(REG_COEFF_PA, job->coeff ? uio.pool_pa + (uint32_t)coeff_offset : 0);
    reg_write(REG_COUNT, job->count);
    reg_write(REG_CURSOR_LO, (uint32_t)job->cursor);
    reg_write(REG_CURSOR_HI, (uint32_t)(job->cursor >> 32));
    reg_write(REG_STEP_LO, (uint32_t)job->step);
    reg_write(REG_STEP_HI, (uint32_t)(job->step >> 32));
    reg_write(REG_GAIN_L, job->gain_l);
    reg_write(REG_GAIN_R, job->gain_r);
    uint64_t start = monotonic_ns();
    if (!start) goto failed;
    io_fence();
    reg_write(REG_CTRL, ADSP_CTRL_START);
    io_fence();

    for (;;) {
        status = reg_read(REG_STATUS);
        if (status & ADSP_STATUS_FAULT) goto failed;
        if (!(status & ADSP_STATUS_BUSY) &&
            (status & (ADSP_STATUS_DONE | ADSP_STATUS_OVERFLOW_FALLBACK)))
            break;
        uint64_t now = monotonic_ns();
        if (!now || now - start >= TIMEOUT_NS) goto failed;
    }

    io_fence();
    if (status & ADSP_STATUS_OVERFLOW_FALLBACK) {
        result = ADSP_ERR_OVERFLOW;
    } else {
        if (job->coeff)
            job->cursor = reg_read(REG_CURSOR_LO) | (uint64_t)reg_read(REG_CURSOR_HI) << 32;
        memcpy(job->dst, uio.pool + dst_offset, job->dst_bytes);
        result = ADSP_OK;
    }
    io_fence();
    reg_write(REG_STATUS, ADSP_STATUS_DONE);
    io_fence();
    goto unlock;

failed:
    // Keep the mapping alive if the device is unresponsive and quarantine it
    // for this process. The caller can always use its original software path.
    reset_uio();
    atomic_store_explicit(&backend, ADSP_BACKEND_SOFT, memory_order_relaxed);
unlock:
    pthread_mutex_unlock(&uio.mutex);
    return result;
}

// Return the smallest and largest sampled cursors for a linear nonwrapping
// span. A hardware DMA span that crosses either end of the Q32 address space
// cannot fit in the pool. The cursor after the last sample may wrap.
static int cursor_span(uint64_t cursor, uint64_t step, uint32_t count,
                       uint64_t *low, uint64_t *high)
{
    uint64_t intervals = count - 1;
    *low = *high = cursor;
    if (step <= INT64_MAX) {
        if (intervals && step > (UINT64_MAX - cursor) / intervals) return 0;
        *high += step * intervals;
    } else {
        uint64_t backwards = 0 - step;
        if (intervals && backwards > cursor / intervals) return 0;
        *low -= backwards * intervals;
    }
    return 1;
}

int adsp_resample_10tap_stereo(const float *src, float *dst, const float *coeff,
                              uint32_t count, uint64_t *cursor_io, uint64_t step)
{
    adsp_backend_t mode = adsp_get_backend();
    if (mode == ADSP_BACKEND_Q26_MODEL) return model_resample(src, dst, coeff, count, cursor_io, step);
    if (mode != ADSP_BACKEND_UIO_HW) return ADSP_ERR_UNAVAILABLE;
    if (!count) return model_resample(src, dst, coeff, count, cursor_io, step);
    uint64_t low, high;
    if (!cursor_span(*cursor_io, step, count, &low, &high)) return ADSP_ERR_UNAVAILABLE;
    size_t first = low >> 32, last = high >> 32;
    // Rebase DMA around the sampled region while preserving all fractional
    // bits, then restore the caller's cursor coordinate on success.
    uint64_t base = (uint64_t)first << 32;
    struct dma_job job = {
        .src = src + 2 * first, .dst = dst, .coeff = coeff,
        .src_bytes = (last - first + TAPS) * PAIR_BYTES, .dst_bytes = (size_t)count * PAIR_BYTES,
        .opcode = OP_RESAMPLE_10TAP_STEREO, .count = count, .cursor = *cursor_io - base, .step = step,
    };
    int result = run_uio(&job);
    if (result == ADSP_OK) *cursor_io = job.cursor + base;
    return result;
}

int adsp_mix_gain_stereo(const float *src, float *dst_inout, uint32_t count,
                        float gain_l, float gain_r)
{
    adsp_backend_t mode = adsp_get_backend();
    if (mode == ADSP_BACKEND_Q26_MODEL) return model_mix(src, dst_inout, count, gain_l, gain_r);
    if (mode != ADSP_BACKEND_UIO_HW) return ADSP_ERR_UNAVAILABLE;
    if (!count) return model_mix(src, dst_inout, count, gain_l, gain_r);
    struct dma_job job = {
        .src = src, .dst = dst_inout,
        .src_bytes = (size_t)count * PAIR_BYTES, .dst_bytes = (size_t)count * PAIR_BYTES,
        .opcode = OP_MIX_GAIN_STEREO, .count = count,
        .gain_l = float_bits(gain_l), .gain_r = float_bits(gain_r),
    };
    return run_uio(&job);
}

int adsp_f32_to_s16(const float *src, int16_t *dst, uint32_t count)
{
    adsp_backend_t mode = adsp_get_backend();
    if (mode == ADSP_BACKEND_Q26_MODEL) return model_convert(src, dst, count);
    if (mode != ADSP_BACKEND_UIO_HW) return ADSP_ERR_UNAVAILABLE;
    if (!count) return ADSP_OK;
    struct dma_job job = {
        .src = src, .dst = dst,
        .src_bytes = (size_t)count * sizeof(*src), .dst_bytes = (size_t)count * sizeof(*dst),
        .opcode = OP_F32_TO_S16, .count = count,
    };
    return run_uio(&job);
}

static int overlaps(uintptr_t a, size_t a_bytes, uintptr_t b, size_t b_bytes)
{
    return a < b ? b - a < a_bytes : a - b < b_bytes;
}

int aot_audio_resample_hook(struct aot_state *s)
{
    uint32_t remaining = (uint32_t)s->x[25];
    if (remaining < MIN_BATCH + 2 || s->x[24] != PAIR_BYTES ||
        (uint32_t)s->x[23] != TAPS * 4 * sizeof(float) || (uint32_t)s->x[28] != 2)
        return 0;

    // At the post-leaf dispatch, x21 is the first uncomputed cursor and x26
    // still points to the already written pair. The guest uses a signed
    // 32-bit word index, so only batch spans with matching addresses qualify.
    uint32_t batch = remaining - 2;
    uint64_t cursor = s->x[21], step = s->x[19], low, high;
    if (!cursor_span(cursor, step, batch, &low, &high) || (high >> 32) > INT32_MAX / 2)
        return 0;

    // A partial model result can safely be overwritten on fallback when
    // none of the output pairs alias the input or the coefficients.
    uintptr_t dst_addr = s->x[26] + PAIR_BYTES;
    uintptr_t first = s->x[22] + (low >> 32) * PAIR_BYTES;
    size_t src_bytes = ((high >> 32) - (low >> 32) + TAPS) * PAIR_BYTES;
    size_t dst_bytes = (size_t)batch * PAIR_BYTES;
    if (overlaps(dst_addr, dst_bytes, first, src_bytes) ||
        overlaps(dst_addr, dst_bytes, s->x[20], COEFF_WORDS * sizeof(float)))
        return 0;

    const float *src = (const float *)(uintptr_t)s->x[22];
    float *dst = (float *)dst_addr;
    const float *coeff = (const float *)(uintptr_t)s->x[20];
    if (adsp_resample_10tap_stereo(src, dst, coeff, batch, &cursor, step) != ADSP_OK)
        return 0;
    s->x[26] += (uint64_t)batch * PAIR_BYTES;
    s->x[21] = cursor;
    s->x[25] = 2;
    return 1;
}
