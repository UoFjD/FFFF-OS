/* FFFF-OS freestanding C SDK example.
 * Build: tools/userland-sdk/build-app --lang c \
 *          --src tools/userland-sdk/examples/c-hello.c --name c-hello
 */
#include "ffff.h"

static int parse_code(const char *s)
{
    int val = 0;
    while (*s != '\0') {
        if (*s >= '0' && *s <= '9') {
            val = val * 10 + (*s - '0');
        }
        s++;
    }
    return val;
}

int main(int argc, char **argv)
{
    int code = 0;
    ffff_write_str(1, "[sdk-c] pid=");
    ffff_put_i64(ffff_getpid());
    ffff_write_str(1, " tid=");
    ffff_put_i64(ffff_gettid());
    ffff_write_str(1, " argc=");
    ffff_put_i64(argc);
    ffff_write_str(1, "\n");

    for (int i = 0; i < argc; i++) {
        ffff_write_str(1, "[sdk-c] argv[");
        ffff_put_i64(i);
        ffff_write_str(1, "]=");
        ffff_puts(argv[i]);
        if (i > 0) {
            const char *prev = argv[i - 1];
            if (prev[0] == '-' && prev[1] == '-' && prev[2] == 'c' &&
                prev[3] == 'o' && prev[4] == 'd' && prev[5] == 'e' &&
                prev[6] == '\0') {
                code = parse_code(argv[i]);
            }
        }
    }

    char rnd[8] = {0};
    long n = ffff_getrandom(rnd, sizeof(rnd));
    int all_zero = 1;
    for (size_t i = 0; i < sizeof(rnd); i++) {
        if (rnd[i] != 0) {
            all_zero = 0;
        }
    }
    if (n != (long)sizeof(rnd) || all_zero) {
        ffff_puts("[sdk-c] FAIL getrandom");
        return 1;
    }

    ffff_write_str(1, "[sdk-c] PASS abi=");
    ffff_put_i64(FFFF_ABI_VERSION);
    ffff_write_str(1, " prot=");
    ffff_put_i64(PROT_READ | PROT_WRITE);
    ffff_write_str(1, "\n");
    return code;
}
