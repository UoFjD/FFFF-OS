// FFFF-OS freestanding C++ SDK example (no exceptions/RTTI/stdlib).
// Build: tools/userland-sdk/build-app --lang cpp \
//          --src tools/userland-sdk/examples/cpp-hello.cpp --name cpp-hello
#include "ffff.h"

namespace {

struct AppInfo {
    long pid;
    long tid;
    int argc;
};

constexpr uint32_t kReadWrite = PROT_READ | PROT_WRITE;

} // namespace

int main(int argc, char **argv)
{
    AppInfo info{ffff_getpid(), ffff_gettid(), argc};
    ffff_write_str(1, "[sdk-cpp] pid=");
    ffff_put_i64(info.pid);
    ffff_write_str(1, " tid=");
    ffff_put_i64(info.tid);
    ffff_write_str(1, " argc=");
    ffff_put_i64(info.argc);
    ffff_write_str(1, "\n");

    int code = 0;
    for (int i = 0; i < argc; i++) {
        ffff_write_str(1, "[sdk-cpp] argv[");
        ffff_put_i64(i);
        ffff_write_str(1, "]=");
        ffff_puts(argv[i]);
        if (i > 0 && ffff_strlen(argv[i - 1]) == 6 &&
            argv[i - 1][0] == '-' && argv[i - 1][1] == '-' &&
            argv[i - 1][2] == 'c' && argv[i - 1][3] == 'o' &&
            argv[i - 1][4] == 'd' && argv[i - 1][5] == 'e') {
            int val = 0;
            for (const char *p = argv[i]; *p != '\0'; ++p) {
                if (*p >= '0' && *p <= '9') {
                    val = val * 10 + (*p - '0');
                }
            }
            code = val;
        }
    }

    ffff_write_str(1, "[sdk-cpp] PASS abi=");
    ffff_put_i64(FFFF_ABI_VERSION);
    ffff_write_str(1, " prot=");
    ffff_put_i64(kReadWrite);
    ffff_write_str(1, "\n");
    return code;
}
