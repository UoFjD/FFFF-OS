#pragma once
#include <stdint.h>
typedef struct aot_file FILE;
extern FILE *stderr;
int aot_helper_untranslated(uint32_t word, uint64_t pc);
#define fprintf(stream, fmt, word, pc) aot_helper_untranslated((word), (pc))
