#include "translate.hpp"
#include "../runtime/decode.h"

#include <filesystem>
#include <iomanip>
#include <iostream>

void analyze(const Elf &elf, const std::string &prefix);
void trace_coverage(const Translator &t, const std::string &dir, uint64_t start_ms, uint64_t end_ms);

int main(int argc, char **argv) {
    try {
        if (argc >= 3) {
            std::string cmd = argv[1];
            Elf elf(argv[2]);
            if (cmd == "pie" && argc >= 4) {
                bool diagnostic = false, cache = false, eager = false, hw_aot_lookup = false;
                std::string branch_profile, layout_profile, unaligned_profile;
                for (int i = 4; i < argc; ++i) {
                    std::string_view option = argv[i];
                    if (option == "--diagnostic") diagnostic = true;
                    else if (option == "--register-cache") cache = true;
                    else if (option == "--eager-flags") eager = true;
                    else if (option == "--hw-aot-lookup") hw_aot_lookup = true;
                    else if (option == "--branch-profile" && i + 1 < argc) branch_profile = argv[++i];
                    else if (option == "--layout-profile" && i + 1 < argc) layout_profile = argv[++i];
                    else if (option == "--unaligned-profile" && i + 1 < argc) unaligned_profile = argv[++i];
                    else throw std::runtime_error("unknown PIE option " + std::string(option));
                }
                Translator(elf).pie(argv[3], diagnostic, cache, branch_profile, eager, layout_profile,
                                    unaligned_profile, hw_aot_lookup);
                return 0;
            }
            if (cmd == "rewrite" && argc == 5) {
                require(!std::filesystem::exists(argv[3]) ||
                        !std::filesystem::equivalent(argv[2], argv[3]), "output would overwrite the guest ELF");
                uint64_t entry = 0;
                elf.symbols([&](const auto &sym, const auto &strings) {
                    if (sym.st_shndx == elf.text_id && elf.string(strings, sym.st_name) == argv[4])
                        entry = sym.st_value;
                });
                require(elf.in_text(entry), "entry symbol not found in .text");
                Translator t(elf);
                t.rewrite(argv[3], entry);
                std::cout << "RV64 executable: " << t.map.size() << " guest words, " << t.rv.size
                          << " bytes including PC map, fused branch/select " << t.fused_branch
                          << '/' << t.fused_select << '\n';
                return 0;
            }
            if (cmd == "analyze" && (argc == 3 || argc == 4)) {
                analyze(elf, argc == 4 ? argv[3] : "");
                return 0;
            }
            if (cmd == "coverage" && (argc == 3 || argc == 4 || argc == 6)) {
                Translator t(elf);
                t.coverage();
                uint64_t inlined = std::count(t.supported.begin(), t.supported.end(), Inline);
                uint64_t helpers = std::count(t.supported.begin(), t.supported.end(), Helper);
                uint64_t data = std::count(t.supported.begin(), t.supported.end(), Data);
                uint64_t count = t.supported.size() - data;
                uint64_t disabled = 0;
                for (size_t i = 0; i < t.supported.size(); ++i)
                    if (t.supported[i] == Helper && aot_decode(elf.word(i)) == AOT_NO_SVE_SME) ++disabled;
                require(count != 0, "no instructions in .text");
                std::cout << std::fixed << std::setprecision(8) << "Static " << inlined + helpers << '/'
                          << count << " (" << (100.0 * (inlined + helpers) / count) << "%), inline "
                          << inlined << " (" << (100.0 * inlined / count) << "%), helper "
                          << helpers << " (" << (100.0 * helpers / count) << "%), mapped data words " << data << '\n'
                          << "SVE/SME sites raising SIGILL on the guest CPU profile " << disabled << '\n'
                          << "Adjacent flag/branch pairs " << t.fused_branch << ", flag/select pairs "
                          << t.fused_select << '\n';
                if (argc > 3) trace_coverage(t, argv[3], argc == 6 ? std::stoull(argv[4]) : 0,
                                                        argc == 6 ? std::stoull(argv[5]) : UINT64_MAX);
                return 0;
            }
        }
        std::cerr << "Usage: aot analyze ELF [REPORT_PREFIX]\n"
                  << "       aot coverage ELF [TRACE_DIR [START_MS END_MS]]\n"
                  << "       aot rewrite ELF OUTPUT ENTRY_SYMBOL\n"
                  << "       aot pie ELF BUILD_DIR [--diagnostic] [--register-cache] [--eager-flags] [--hw-aot-lookup]\n"
                  << "           [--branch-profile FILE] [--layout-profile FILE] [--unaligned-profile FILE]\n";
    } catch (const std::exception &e) {
        std::cerr << "aot: " << e.what() << '\n';
    }
    return 1;
}
