/* Freestanding C/C++ startup for FFFF-OS (`_start` in start.S calls ffff_start). */
#include "ffff.h"

extern int main(int argc, char **argv);

void ffff_start(long argc, char **argv)
{
    int code = main((int)argc, argv);
    ffff_exit(code);
}
