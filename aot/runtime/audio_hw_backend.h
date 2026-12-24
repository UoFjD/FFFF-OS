#pragma once

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

struct aot_state;

enum {
    ADSP_MMIO_BASE = 0x14020000,
    ADSP_MAGIC = 0x41445350,
    REG_MAGIC = 0x00,
    REG_CTRL = 0x04,
    REG_STATUS = 0x08,
    REG_OPCODE = 0x0c,
    REG_SRC_PA = 0x10,
    REG_DST_PA = 0x14,
    REG_COEFF_PA = 0x18,
    REG_COUNT = 0x1c,
    REG_CURSOR_LO = 0x20,
    REG_CURSOR_HI = 0x24,
    REG_STEP_LO = 0x28,
    REG_STEP_HI = 0x2c,
    REG_GAIN_L = 0x30,
    REG_GAIN_R = 0x34,
    REG_CYCLES_LAST = 0x38,
    ADSP_CTRL_START = 1u << 0,
    ADSP_CTRL_SOFT_RESET = 1u << 1,
    ADSP_STATUS_BUSY = 1u << 0,
    ADSP_STATUS_DONE = 1u << 1,
    ADSP_STATUS_OVERFLOW_FALLBACK = 1u << 2,
    ADSP_STATUS_FAULT = 1u << 3,
    OP_RESAMPLE_10TAP_STEREO = 1,
    OP_MIX_GAIN_STEREO = 2,
    OP_F32_TO_S16 = 3,
};

typedef enum {
    ADSP_BACKEND_SOFT,
    ADSP_BACKEND_Q26_MODEL,
    ADSP_BACKEND_UIO_HW,
} adsp_backend_t;

enum {
    ADSP_OK = 0,
    ADSP_ERR_UNAVAILABLE = -1,
    ADSP_ERR_OVERFLOW = -2,
    ADSP_ERR_HW = -3,
};

adsp_backend_t adsp_get_backend(void);

// A nonzero return requests software fallback. The resample cursor is updated
// only on success. The model can write a prefix of resample dst on overflow.
int adsp_resample_10tap_stereo(const float *src, float *dst, const float *coeff_8x10x4,
                              uint32_t count, uint64_t *cursor_io, uint64_t step);
// Mix and convert preserve the destination on failure. Buffers are disjoint
// except that src and dst_inout may be identical for mix.
int adsp_mix_gain_stereo(const float *src, float *dst_inout, uint32_t count,
                        float gain_l, float gain_r);
int adsp_f32_to_s16(const float *src, int16_t *dst, uint32_t count);
int aot_audio_resample_hook(struct aot_state *s);

#ifdef __cplusplus
}
#endif
