#define _POSIX_C_SOURCE 200809L
#include "../runtime/audio_hw_backend.h"

#include <errno.h>
#include <inttypes.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#define CHECK(condition) do { \
    if (!(condition)) { \
        fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #condition); \
        exit(EXIT_FAILURE); \
    } \
} while (0)

enum { FRAMES = 256, INPUT_FRAMES = 400, COEFFS = 8 * 10 * 4, SENTINEL = 0x6a5b };

static const char *vector_dir;

static uint32_t bits(float sample)
{
    uint32_t word;
    memcpy(&word, &sample, sizeof(word));
    return word;
}

static float from_bits(uint32_t word)
{
    float sample;
    memcpy(&sample, &word, sizeof(sample));
    return sample;
}

static FILE *vector_file(const char *name, const char *part, const char *ext)
{
    char path[4096];
    int n = snprintf(path, sizeof(path), "%s/%s.%s.%s", vector_dir, name, part, ext);
    CHECK(n > 0 && (size_t)n < sizeof(path));
    FILE *file = fopen(path, "wb");
    if (!file) perror(path);
    CHECK(file);
    return file;
}

static void dump_words(const char *name, const char *part, const void *data,
                       size_t count, unsigned width)
{
    FILE *binary = vector_file(name, part, "bin");
    FILE *hex = vector_file(name, part, "hex");
    const unsigned char *bytes = data;
    for (size_t i = 0; i < count; ++i) {
        uint32_t word;
        if (width == 2) {
            uint16_t half;
            memcpy(&half, bytes + 2 * i, sizeof(half));
            word = half;
        } else {
            memcpy(&word, bytes + 4 * i, sizeof(word));
        }
        CHECK(fprintf(hex, "%0*" PRIx32 "\n", (int)(width * 2), word) > 0);
        for (unsigned b = 0; b < width; ++b)
            CHECK(fputc((word >> (8 * b)) & 0xffu, binary) != EOF);
    }
    CHECK(fclose(binary) == 0);
    CHECK(fclose(hex) == 0);
}

struct job {
    const char *name;
    uint32_t opcode, count;
    uint64_t cursor, step;
    float gain_l, gain_r;
};

static void dump_job(const struct job *job, const float *src, size_t src_words,
                     const void *before, const void *after, const float *coeff,
                     uint64_t end, uint32_t status)
{
    if (!vector_dir) return;
    // Register image indexed by byte offset / 4. Assign DMA addresses in the
    // testbench. Words after CYCLES_LAST hold required STATUS bits and the
    // expected cursor LO/HI (valid on successful resample only).
    uint32_t reg[REG_CYCLES_LAST / 4 + 4] = {
        [REG_MAGIC / 4] = ADSP_MAGIC,
        [REG_CTRL / 4] = ADSP_CTRL_START,
        [REG_OPCODE / 4] = job->opcode,
        [REG_COUNT / 4] = job->count,
        [REG_CURSOR_LO / 4] = (uint32_t)job->cursor,
        [REG_CURSOR_HI / 4] = (uint32_t)(job->cursor >> 32),
        [REG_STEP_LO / 4] = (uint32_t)job->step,
        [REG_STEP_HI / 4] = (uint32_t)(job->step >> 32),
        [REG_GAIN_L / 4] = bits(job->gain_l),
        [REG_GAIN_R / 4] = bits(job->gain_r),
        [REG_CYCLES_LAST / 4 + 1] = status,
        [REG_CYCLES_LAST / 4 + 2] = (uint32_t)end,
        [REG_CYCLES_LAST / 4 + 3] = (uint32_t)(end >> 32),
    };
    const int mono = job->opcode == OP_F32_TO_S16;
    const size_t dst_words = mono ? job->count : (size_t)job->count * 2;
    dump_words(job->name, "job", reg, sizeof(reg) / sizeof(*reg), 4);
    dump_words(job->name, "src", src, src_words, 4);
    dump_words(job->name, "dst-in", before, dst_words, mono ? 2 : 4);
    // A failed RTL job is checked by status. The API preserves the mix/convert
    // destination, independent of any partial writes in the hardware pool.
    if (!(status & ADSP_STATUS_OVERFLOW_FALLBACK))
        dump_words(job->name, "dst-out", after, dst_words, mono ? 2 : 4);
    if (coeff) dump_words(job->name, "coeff", coeff, COEFFS, 4);
}

static int16_t reference_s16(float sample)
{
    if (sample >= 1.0f) return INT16_MAX;
    if (sample <= -1.0f) return INT16_MIN;
    long rounded = lrintf(sample * 32768.0f);
    return rounded > INT16_MAX ? INT16_MAX : (int16_t)rounded;
}

static void compare_pcm(const char *name, const int16_t *actual,
                        const int16_t *reference, size_t count)
{
    int max_error = 0;
    unsigned zeros = 0, zero16_runs = 0, sentinel_count = 0;
    double signal = 0.0, noise = 0.0;
    for (size_t i = 0; i < count; ++i) {
        int diff = (int)actual[i] - reference[i];
        if (abs(diff) > max_error) max_error = abs(diff);
        signal += (double)reference[i] * reference[i];
        noise += (double)diff * diff;
        zeros = actual[i] == 0 ? zeros + 1 : 0;
        zero16_runs += zeros == 16;
        sentinel_count += actual[i] == SENTINEL;
    }
    double snr = noise ? 10 * log10(signal / noise) : INFINITY;
    printf("%s: max_abs_err=%d LSB, SNR=%.2f dB, zero16_runs=%u, sentinel_count=%u\n",
           name, max_error, snr, zero16_runs, sentinel_count);
    CHECK(max_error <= 1 && snr > 90.0 && zero16_runs == 0 && sentinel_count == 0);
}

static void compare_stereo(const char *name, const float *actual, const float *reference)
{
    int16_t pcm[2 * FRAMES], expected[2 * FRAMES];
    for (size_t i = 0; i < 2 * FRAMES; ++i) {
        CHECK(fabsf(actual[i] - reference[i]) <= 1e-6f);
        pcm[i] = SENTINEL;
        expected[i] = reference_s16(reference[i]);
    }
    CHECK(adsp_f32_to_s16(actual, pcm, 2 * FRAMES) == ADSP_OK);
    compare_pcm(name, pcm, expected, 2 * FRAMES);
}

static void resample_reference(const float *src, float *dst, const float *coeff,
                               const struct job *job, unsigned *rows)
{
    uint64_t cursor = job->cursor;
    for (uint32_t i = 0; i < job->count; ++i, cursor += job->step) {
        size_t idx = cursor >> 32;
        unsigned sub = (cursor >> 29) & 7u;
        *rows |= 1u << sub;
        float f = (float)(cursor & 0x1fffffffu) * 0x1p-29f;
        float f2 = f * f, f3 = f * f2, l = 0, r = 0;
        for (unsigned tap = 0; tap < 10; ++tap) {
            const float *c = coeff + (sub * 10 + tap) * 4;
            float w = ((c[0] + c[1] * f) + c[2] * f2) + c[3] * f3;
            l += src[2 * (idx + tap)] * w;
            r += src[2 * (idx + tap) + 1] * w;
        }
        dst[2 * i] = l;
        dst[2 * i + 1] = r;
    }
}

static void test_resample(void)
{
    static const uint64_t steps[] = {UINT64_C(0x100000000), UINT64_C(0xbb22d0e5),
                                     UINT64_C(0x16ac08312)};
    static const char *const names[] = {"resample-unit", "resample-up", "resample-down"};
    float src[2 * INPUT_FRAMES], dst[2 * FRAMES], coeff[COEFFS], reference[2 * FRAMES];
    const float before[2 * FRAMES] = {0};
    for (unsigned i = 0; i < INPUT_FRAMES; ++i) {
        src[2 * i] = ((int)(i * 197u % 1009u) - 504) * 0x1p-9f;
        src[2 * i + 1] = ((int)(i * 283u % 997u) - 498) * 0x1p-9f;
    }
    for (unsigned row = 0; row < 8; ++row) {
        for (unsigned tap = 0; tap < 10; ++tap) {
            float *c = coeff + (row * 10 + tap) * 4;
            c[0] = (int)(16 + row + tap) * 0x1p-8f;
            c[1] = ((int)tap - 4) * 0x1p-9f;
            c[2] = ((int)row - 3) * 0x1p-10f;
            c[3] = ((int)tap - 5) * 0x1p-11f;
        }
    }
    for (unsigned mode = 0; mode < 3; ++mode) {
        unsigned rows = 0;
        // A unit step keeps the row fixed. Use a different starting row per job.
        for (unsigned row = 0; row < (mode == 0 ? 8u : 1u); ++row) {
            char name[40];
            CHECK(snprintf(name, sizeof(name), "%s-%u", names[mode], row) > 0);
            struct job job = {name, OP_RESAMPLE_10TAP_STEREO, FRAMES,
                              UINT64_C(0x183123459) + ((uint64_t)row << 29), steps[mode], 0, 0};
            uint64_t cursor = job.cursor;
            memcpy(dst, before, sizeof(dst));
            resample_reference(src, reference, coeff, &job, &rows);
            CHECK(adsp_resample_10tap_stereo(src, dst, coeff, job.count, &cursor, job.step) == ADSP_OK);
            CHECK(cursor == job.cursor + job.count * job.step);
            compare_stereo(name, dst, reference);
            dump_job(&job, src, 2 * INPUT_FRAMES, before, dst, coeff, cursor, ADSP_STATUS_DONE);
        }
        CHECK(rows == 0xffu);
    }
}

static void test_mix(void)
{
    const struct job job = {"mix", OP_MIX_GAIN_STEREO, FRAMES, 0, 0, 0.0625f, -0.0375f};
    float src[2 * FRAMES], dst[2 * FRAMES], before[2 * FRAMES], reference[2 * FRAMES];
    for (unsigned i = 0; i < FRAMES; ++i) {
        src[2 * i] = i == 1 ? 12.0f : ((int)(i * 187u % 385u) - 192) * 0x1p-4f;
        src[2 * i + 1] = i == 1 ? 12.0f : ((int)(i * 193u % 385u) - 192) * 0x1p-4f;
        before[2 * i] = ((int)(i * 181u % 511u) - 239) * 0x1p-9f;
        before[2 * i + 1] = ((int)(i * 113u % 521u) - 251) * 0x1p-9f;
        reference[2 * i] = before[2 * i] + src[2 * i] * job.gain_l;
        reference[2 * i + 1] = before[2 * i + 1] + src[2 * i + 1] * job.gain_r;
    }
    memcpy(dst, before, sizeof(dst));
    CHECK(adsp_mix_gain_stereo(src, dst, job.count, job.gain_l, job.gain_r) == ADSP_OK);
    compare_stereo(job.name, dst, reference);
    dump_job(&job, src, 2 * FRAMES, before, dst, NULL, 0, ADSP_STATUS_DONE);

    // Products of +/-0.5 and +/-1.5 Q26 units exercise signed ties to even.
    const float ties[] = {0x1p-26f, -0x1p-26f, 0x1.8p-25f, -0x1.8p-25f};
    const float zeros[4] = {0};
    const struct job mul = {"mix-product-ties", OP_MIX_GAIN_STEREO, 2, 0, 0, 0.5f, 0.5f};
    float rounded[4] = {0};
    CHECK(adsp_mix_gain_stereo(ties, rounded, mul.count, mul.gain_l, mul.gain_r) == ADSP_OK);
    CHECK(bits(rounded[0]) == 0 && bits(rounded[1]) == 0);
    CHECK(bits(rounded[2]) == bits(0x1p-25f) && bits(rounded[3]) == bits(-0x1p-25f));
    dump_job(&mul, ties, 4, zeros, rounded, NULL, 0, ADSP_STATUS_DONE);

    // Binary32 input ties, output ties to either neighbor, and exponent carry.
    const float terms[] = {0x1p-27f, -0x1p-27f, 0x1.8p-26f, -0x1.8p-26f,
                           0x1p-24f, -0x1p-24f, 0x1.8p-23f, -0x1.8p-23f,
                           -0x1p-24f, 0x1p-24f};
    const float initial[] = {0, 0, 0, 0, 1, -1, 1, -1, 2, -2};
    const uint32_t words[] = {0, 0, 0x33000000, 0xb3000000, 0x3f800000, 0xbf800000,
                              0x3f800002, 0xbf800002, 0x40000000, 0xc0000000};
    const struct job add = {"mix-conversion-ties", OP_MIX_GAIN_STEREO, 5, 0, 0, 1, 1};
    float result[sizeof(initial) / sizeof(*initial)];
    memcpy(result, initial, sizeof(result));
    CHECK(adsp_mix_gain_stereo(terms, result, add.count, add.gain_l, add.gain_r) == ADSP_OK);
    for (unsigned i = 0; i < sizeof(words) / sizeof(*words); ++i) CHECK(bits(result[i]) == words[i]);
    dump_job(&add, terms, sizeof(terms) / sizeof(*terms), initial, result, NULL, 0, ADSP_STATUS_DONE);
}

static void test_convert(void)
{
    const float src[] = {-0.0f, 0x1p-149f, -0x1p-149f, 0x1p-126f, -0x1p-126f,
                         0x1p-16f, -0x1p-16f, 0x1.8p-15f, -0x1.8p-15f,
                         0x1.ffcp-17f, 0x1.002p-16f, 0.25f, -0.25f,
                         0x1.fffcp-1f, -0x1.fffcp-1f, 0x1.fffffep-1f,
                         -0x1.fffffep-1f, 1.0f, -1.0f,
                         2.0f, -2.0f, 0x1.fffffep4f, -0x1.fffffep4f};
    const struct job job = {"convert", OP_F32_TO_S16, sizeof(src) / sizeof(*src), 0, 0, 0, 0};
    const int16_t expected[] = {0, 0, 0, 0, 0, 0, 0, 2, -2, 0, 0, 8192, -8192,
                                32767, -32767, 32767, -32768,
                                32767, -32768, 32767, -32768, 32767, -32768};
    int16_t dst[sizeof(src) / sizeof(*src)], before[sizeof(dst) / sizeof(*dst)];
    int16_t reference[sizeof(dst) / sizeof(*dst)];
    for (uint32_t i = 0; i < job.count; ++i) {
        before[i] = SENTINEL;
        reference[i] = reference_s16(src[i]);
    }
    memcpy(dst, before, sizeof(dst));
    CHECK(adsp_f32_to_s16(src, dst, job.count) == ADSP_OK);
    CHECK(memcmp(dst, expected, sizeof(dst)) == 0);
    compare_pcm(job.name, dst, reference, job.count);
    dump_job(&job, src, job.count, before, dst, NULL, 0, ADSP_STATUS_DONE);
}

static void test_overflow(void)
{
    static const uint32_t rejected[] = {0x42000000, 0xc2000000, 0x7fc12345, 0x7f800000, 0xff800000};
    const uint32_t status = ADSP_STATUS_OVERFLOW_FALLBACK;
    for (unsigned i = 0; i < sizeof(rejected) / sizeof(*rejected); ++i) {
        char name[48];
        float src[24] = {0}, coeff[COEFFS] = {0};
        const float before[] = {0.5f, -0.25f, 0.125f, 0.75f};
        float dst[sizeof(before) / sizeof(*before)];
        int16_t pcm[] = {1234, -5678}, pcm_before[] = {1234, -5678};
        const float bad = from_bits(rejected[i]);

        CHECK(snprintf(name, sizeof(name), "resample-src-overflow-%u", i) > 0);
        struct job job = {name, OP_RESAMPLE_10TAP_STEREO, 2, 0, UINT64_C(1) << 32, 0, 0};
        uint64_t cursor = job.cursor;
        coeff[0] = 1.0f;
        src[21] = bad; // Only the second output reads this pair.
        memcpy(dst, before, sizeof(dst));
        CHECK(adsp_resample_10tap_stereo(src, dst, coeff, job.count, &cursor, job.step) == ADSP_ERR_OVERFLOW);
        CHECK(cursor == job.cursor);
        dump_job(&job, src, 24, before, dst, coeff, cursor, status);

        CHECK(snprintf(name, sizeof(name), "resample-coeff-overflow-%u", i) > 0);
        src[21] = 0.5f;
        coeff[COEFFS - 1] = bad; // Validate even the last coefficient of an unused row.
        CHECK(adsp_resample_10tap_stereo(src, dst, coeff, job.count, &cursor, job.step) == ADSP_ERR_OVERFLOW);
        CHECK(cursor == job.cursor);
        dump_job(&job, src, 24, before, dst, coeff, cursor, status);

        CHECK(snprintf(name, sizeof(name), "mix-src-overflow-%u", i) > 0);
        job = (struct job){name, OP_MIX_GAIN_STEREO, 2, 0, 0, 0.5f, -0.75f};
        src[0] = 0.25f;
        src[3] = bad;
        memcpy(dst, before, sizeof(dst));
        CHECK(adsp_mix_gain_stereo(src, dst, job.count, job.gain_l, job.gain_r) == ADSP_ERR_OVERFLOW);
        CHECK(memcmp(dst, before, sizeof(dst)) == 0);
        dump_job(&job, src, 4, before, dst, NULL, 0, status);

        CHECK(snprintf(name, sizeof(name), "mix-dst-overflow-%u", i) > 0);
        src[3] = 0.25f;
        dst[3] = bad;
        float bad_dst[4];
        memcpy(bad_dst, dst, sizeof(dst));
        CHECK(adsp_mix_gain_stereo(src, dst, job.count, job.gain_l, job.gain_r) == ADSP_ERR_OVERFLOW);
        CHECK(memcmp(dst, bad_dst, sizeof(dst)) == 0);
        dump_job(&job, src, 4, bad_dst, dst, NULL, 0, status);

        CHECK(snprintf(name, sizeof(name), "mix-gain-overflow-%u", i) > 0);
        memcpy(dst, before, sizeof(dst));
        job.gain_r = bad;
        CHECK(adsp_mix_gain_stereo(src, dst, job.count, job.gain_l, job.gain_r) == ADSP_ERR_OVERFLOW);
        CHECK(memcmp(dst, before, sizeof(dst)) == 0);
        dump_job(&job, src, 4, before, dst, NULL, 0, status);

        CHECK(snprintf(name, sizeof(name), "convert-overflow-%u", i) > 0);
        job = (struct job){name, OP_F32_TO_S16, 2, 0, 0, 0, 0};
        src[1] = bad;
        CHECK(adsp_f32_to_s16(src, pcm, job.count) == ADSP_ERR_OVERFLOW);
        CHECK(memcmp(pcm, pcm_before, sizeof(pcm)) == 0);
        dump_job(&job, src, 2, pcm_before, pcm, NULL, 0, status);
    }

    float src[20] = {0}, dst[2] = {0}, coeff[COEFFS] = {31.0f, 31.0f};
    struct job job = {"resample-positive-weight-overflow", OP_RESAMPLE_10TAP_STEREO, 1,
                      UINT64_C(0x10000000), 0, 0, 0};
    uint64_t cursor = job.cursor;
    CHECK(adsp_resample_10tap_stereo(src, dst, coeff, job.count, &cursor, job.step) == ADSP_ERR_OVERFLOW);
    CHECK(cursor == job.cursor);
    dump_job(&job, src, 20, dst, dst, coeff, cursor, status);

    job.name = "resample-negative-weight-overflow";
    coeff[0] = -31.0f;
    coeff[1] = -2.0f; // Exactly -32.0 after evaluating at f = 0.5.
    CHECK(adsp_resample_10tap_stereo(src, dst, coeff, job.count, &cursor, job.step) == ADSP_ERR_OVERFLOW);
    CHECK(cursor == job.cursor);
    dump_job(&job, src, 20, dst, dst, coeff, cursor, status);
}

int main(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "--expect-soft") == 0) {
        CHECK(adsp_get_backend() == ADSP_BACKEND_SOFT);
        int16_t dst = SENTINEL;
        const float src = 1.0f;
        CHECK(adsp_f32_to_s16(&src, &dst, 1) == ADSP_ERR_UNAVAILABLE && dst == SENTINEL);
        puts("audio DSP soft selection PASS");
        return 0;
    }
    if (argc == 2 && strcmp(argv[1], "--uio-hw") == 0) {
        CHECK(setenv("FFFF_AUDIO_BACKEND", "uio_hw", 1) == 0);
        CHECK(adsp_get_backend() == ADSP_BACKEND_UIO_HW);
        test_resample();
        test_mix();
        test_convert();
        test_overflow();
        puts("audio DSP uio_hw hardware PASS");
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "--dump-vectors") == 0) {
        vector_dir = argv[2];
        if (mkdir(vector_dir, 0777) != 0) CHECK(errno == EEXIST);
    } else if (argc != 1) {
        fprintf(stderr, "usage: %s [--dump-vectors DIR | --expect-soft | --uio-hw]\n", argv[0]);
        return EXIT_FAILURE;
    }
    CHECK(setenv("FFFF_AUDIO_BACKEND", "q26_model", 1) == 0);
    CHECK(adsp_get_backend() == ADSP_BACKEND_Q26_MODEL);
    test_resample();
    test_mix();
    test_convert();
    test_overflow();
    puts("audio DSP model PASS");
    return 0;
}
