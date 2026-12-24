#pragma once
#include <stdint.h>
#define SIGILL  4
#define SIGTRAP 5
#define SIGBUS  7
int raise(int sig);
