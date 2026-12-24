#pragma once

#include "elf.hpp"
#include <capstone/capstone.h>

class Disassembler {
public:
    csh handle = 0;
    cs_insn *insn = nullptr;
    Disassembler() {
        require(cs_open(CS_ARCH_ARM64, CS_MODE_ARM, &handle) == CS_ERR_OK, "Capstone ARM64 unavailable");
        if (cs_option(handle, CS_OPT_DETAIL, CS_OPT_ON) != CS_ERR_OK || !(insn = cs_malloc(handle))) {
            cs_close(&handle);
            throw std::runtime_error("Capstone initialization failed");
        }
    }
    ~Disassembler() { cs_free(insn, 1); cs_close(&handle); }
    Disassembler(const Disassembler &) = delete;
    Disassembler &operator=(const Disassembler &) = delete;

    bool decode(uint32_t word, uint64_t pc) const {
        const auto *code = reinterpret_cast<const uint8_t *>(&word);
        size_t size = 4;
        return cs_disasm_iter(handle, &code, &size, &pc, insn);
    }
};
