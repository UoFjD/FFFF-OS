#pragma once
#include <stdint.h>
#define CLOCK_REALTIME  0
#define CLOCK_MONOTONIC 1
struct timespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};
int clock_gettime(int clk_id, struct timespec *tp);
