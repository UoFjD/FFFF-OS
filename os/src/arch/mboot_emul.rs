//! Minimal physical M-mode misaligned load/store emulator.
//!
//! This module is linked into `.text.mboot` (VMA == LMA, physical address space) and is called
//! directly from the M-mode trap entry.  It uses only raw physical pointers, volatile accesses,
//! inline CSR helpers and stack space on the dedicated 16 KiB M-mode stack.  No allocator, no
//! panicking collection code and no accidental high-half calls are allowed here.

use core::arch::asm;

const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;

const NEED_READ: u8 = 1;
const NEED_WRITE: u8 = 2;
const NEED_EXEC: u8 = 4;

const PPN_MASK: u64 = (1u64 << 44) - 1;
const FAULT: u64 = u64::MAX;
const DDR_BASE: u64 = crate::bsp::DDR_BASE;
const DDR_END: u64 = DDR_BASE + crate::bsp::DDR_SIZE;

const OP_NONE: u32 = 0;
const OP_LOAD: u32 = 1;
const OP_STORE: u32 = 2;
const OP_FLOAD: u32 = 3;
const OP_FSTORE: u32 = 4;
const OP_AMO: u32 = 5;
const OP_LR: u32 = 6;
const OP_SC: u32 = 7;

const ACT_EMULATED: u64 = 1;
const ACT_PAGE_FAULT: u64 = 2;
const ACT_UNSUPPORTED: u64 = 3;

// `_m_ctx` layout in os/src/arch/mboot.rs:
//   [1..=31] x1..x31, [32] m_stack_top, [33] platform_id, [34] m_inject_count.
// The fields below are reserved by this module.
const CTX_NEXT_PC: usize = 36;
const CTX_CAUSE: usize = 37;
const CTX_STVAL: usize = 38;
const CTX_RES_ADDR: usize = 39;
const CTX_RES_WIDTH: usize = 40;
const CTX_FP_SCRATCH: usize = 64;

struct Dec {
    op: u32,
    rd: u32,
    rs1: u32,
    rs2: u32,
    size: u32,
    signed: bool,
    imm: i64,
    amo: u32,
}

#[inline(always)]
unsafe fn read_ctx(ctx: *mut u64, idx: usize) -> u64 {
    core::ptr::read_volatile(ctx.add(idx))
}

#[inline(always)]
unsafe fn write_ctx(ctx: *mut u64, idx: usize, val: u64) {
    core::ptr::write_volatile(ctx.add(idx), val);
}

#[inline(always)]
unsafe fn get_reg(ctx: *mut u64, reg: u32) -> u64 {
    if reg == 0 {
        0
    } else {
        read_ctx(ctx, reg as usize)
    }
}

#[inline(always)]
unsafe fn set_reg(ctx: *mut u64, reg: u32, val: u64) {
    if reg != 0 {
        write_ctx(ctx, reg as usize, val);
    }
}

#[inline(always)]
fn in_ddr(pa: u64) -> bool {
    pa >= DDR_BASE && pa < DDR_END
}

#[inline(always)]
unsafe fn read_satp() -> u64 {
    let v: u64;
    asm!("csrr {}, satp", out(reg) v, options(nomem, nostack));
    v
}

#[inline(always)]
unsafe fn translate(va: u64, need: u8) -> u64 {
    // Sv39 canonical VA check: bits 63:39 must all equal bit 38.
    let bit38 = (va >> 38) & 1;
    let upper = va >> 39;
    if bit38 == 0 {
        if upper != 0 {
            return FAULT;
        }
    } else if upper != ((1u64 << 25) - 1) {
        return FAULT;
    }

    let satp = read_satp();
    if (satp >> 60) != 8 {
        return FAULT;
    }
    let mut table = (satp & PPN_MASK) << 12;
    if !in_ddr(table) {
        return FAULT;
    }

    let mut level: i32 = 2;
    while level >= 0 {
        let shift = 12u32 + 9u32 * (level as u32);
        let vpn = (va >> shift) & 0x1ff;
        let pte_addr = table.wrapping_add(vpn << 3);
        if !in_ddr(pte_addr) {
            return FAULT;
        }
        let pte = core::ptr::read_volatile(pte_addr as *const u64);
        if (pte & PTE_V) == 0 {
            return FAULT;
        }
        let rwx = pte & (PTE_R | PTE_W | PTE_X);
        if rwx == 0 {
            if level == 0 {
                return FAULT;
            }
            table = ((pte >> 10) & PPN_MASK) << 12;
            if !in_ddr(table) {
                return FAULT;
            }
            level -= 1;
            continue;
        }
        // Leaf PTE: reject W without R, require user page and A/D bits for this access.
        if (pte & PTE_W) != 0 && (pte & PTE_R) == 0 {
            return FAULT;
        }
        if (pte & PTE_U) == 0 || (pte & PTE_A) == 0 {
            return FAULT;
        }
        if (need & NEED_READ) != 0 && (pte & PTE_R) == 0 {
            return FAULT;
        }
        if (need & NEED_WRITE) != 0 && ((pte & PTE_W) == 0 || (pte & PTE_D) == 0) {
            return FAULT;
        }
        if (need & NEED_EXEC) != 0 && (pte & PTE_X) == 0 {
            return FAULT;
        }
        let ppn = (pte >> 10) & PPN_MASK;
        if level > 0 {
            let mask = (1u64 << shift) - 1;
            if ((ppn << 12) & mask) != 0 {
                return FAULT;
            }
        }
        let pa = (ppn << 12) | (va & ((1u64 << shift) - 1));
        if !in_ddr(pa) {
            return FAULT;
        }
        return pa;
    }
    FAULT
}

#[inline(always)]
unsafe fn fetch_half(va: u64) -> u64 {
    let pa0 = translate(va, NEED_EXEC);
    let pa1 = translate(va.wrapping_add(1), NEED_EXEC);
    if pa0 == FAULT || pa1 == FAULT {
        return 0x1_0000;
    }
    let b0 = core::ptr::read_volatile(pa0 as *const u8) as u64;
    let b1 = core::ptr::read_volatile(pa1 as *const u8) as u64;
    b0 | (b1 << 8)
}

#[inline(always)]
unsafe fn load_value(
    ea: u64,
    size: u32,
    signed: bool,
    need: u8,
    out_val: *mut u64,
    out_bad: *mut u64,
) -> bool {
    let mut v = 0u64;
    let mut i = 0u32;
    while i < size {
        let va = ea.wrapping_add(i as u64);
        let pa = translate(va, need);
        if pa == FAULT {
            *out_bad = va;
            return false;
        }
        let b = core::ptr::read_volatile(pa as *const u8) as u64;
        v |= b << (i * 8);
        i += 1;
    }
    if signed {
        let bits = size * 8;
        if bits < 64 {
            let sh = 64 - bits;
            v = (((v << sh) as i64) >> sh) as u64;
        }
    }
    *out_val = v;
    true
}

#[inline(always)]
unsafe fn validate_write(ea: u64, size: u32, out_bad: *mut u64) -> bool {
    let mut i = 0u32;
    while i < size {
        let va = ea.wrapping_add(i as u64);
        if translate(va, NEED_WRITE) == FAULT {
            *out_bad = va;
            return false;
        }
        i += 1;
    }
    true
}

#[inline(always)]
unsafe fn write_bytes(ea: u64, size: u32, val: u64) {
    let mut i = 0u32;
    while i < size {
        let pa = translate(ea.wrapping_add(i as u64), NEED_WRITE);
        let b = ((val >> (i * 8)) & 0xff) as u8;
        if pa != FAULT {
            core::ptr::write_volatile(pa as *mut u8, b);
        }
        i += 1;
    }
}

#[inline(always)]
unsafe fn store_value(ea: u64, size: u32, val: u64, out_bad: *mut u64) -> bool {
    if !validate_write(ea, size, out_bad) {
        return false;
    }
    write_bytes(ea, size, val);
    true
}

#[inline(always)]
fn fetch_amo_word(inst: u32) -> u32 {
    (inst >> 27) & 0x1f
}

#[inline(always)]
fn sign_extend(raw: u32, bits: u32) -> i64 {
    if bits >= 64 {
        raw as i64
    } else {
        let sh = 64 - bits;
        (((raw as u64) << sh) as i64) >> sh
    }
}

#[inline(always)]
fn decode(inst: u32, len: u32) -> Dec {
    let mut d = Dec {
        op: OP_NONE,
        rd: 0,
        rs1: 0,
        rs2: 0,
        size: 0,
        signed: false,
        imm: 0,
        amo: 0,
    };
    if len == 2 {
        let q = inst & 3;
        let funct3 = (inst >> 13) & 7;
        if q == 0 {
            let rd_p = ((inst >> 2) & 7) + 8;
            let rs1_p = ((inst >> 7) & 7) + 8;
            if funct3 == 2 {
                let imm =
                    (((inst >> 10) & 7) << 3) | (((inst >> 6) & 1) << 2) | (((inst >> 5) & 1) << 6);
                d.op = OP_LOAD;
                d.rd = rd_p;
                d.rs1 = rs1_p;
                d.size = 4;
                d.signed = true;
                d.imm = imm as i64;
            } else if funct3 == 3 {
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 5) & 3) << 6);
                d.op = OP_LOAD;
                d.rd = rd_p;
                d.rs1 = rs1_p;
                d.size = 8;
                d.signed = false;
                d.imm = imm as i64;
            } else if funct3 == 6 {
                let rs2_p = ((inst >> 2) & 7) + 8;
                let imm =
                    (((inst >> 10) & 7) << 3) | (((inst >> 6) & 1) << 2) | (((inst >> 5) & 1) << 6);
                d.op = OP_STORE;
                d.rs1 = rs1_p;
                d.rs2 = rs2_p;
                d.size = 4;
                d.imm = imm as i64;
            } else if funct3 == 7 {
                let rs2_p = ((inst >> 2) & 7) + 8;
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 5) & 3) << 6);
                d.op = OP_STORE;
                d.rs1 = rs1_p;
                d.rs2 = rs2_p;
                d.size = 8;
                d.imm = imm as i64;
            } else if funct3 == 1 {
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 5) & 3) << 6);
                d.op = OP_FLOAD;
                d.rd = rd_p;
                d.rs1 = rs1_p;
                d.size = 8;
                d.imm = imm as i64;
            } else if funct3 == 5 {
                let rs2_p = ((inst >> 2) & 7) + 8;
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 5) & 3) << 6);
                d.op = OP_FSTORE;
                d.rs1 = rs1_p;
                d.rs2 = rs2_p;
                d.size = 8;
                d.imm = imm as i64;
            }
        } else if q == 2 {
            let funct3_q2 = funct3;
            if funct3_q2 == 1 {
                let rd = (inst >> 7) & 31;
                if rd != 0 {
                    let imm = (((inst >> 12) & 1) << 5)
                        | (((inst >> 5) & 3) << 3)
                        | (((inst >> 2) & 7) << 6);
                    d.op = OP_FLOAD;
                    d.rd = rd;
                    d.rs1 = 2;
                    d.size = 8;
                    d.imm = imm as i64;
                }
            } else if funct3_q2 == 2 {
                let rd = (inst >> 7) & 31;
                if rd != 0 {
                    let imm = (((inst >> 12) & 1) << 5)
                        | (((inst >> 4) & 7) << 2)
                        | (((inst >> 2) & 3) << 6);
                    d.op = OP_LOAD;
                    d.rd = rd;
                    d.rs1 = 2;
                    d.size = 4;
                    d.signed = true;
                    d.imm = imm as i64;
                }
            } else if funct3_q2 == 3 {
                let rd = (inst >> 7) & 31;
                if rd != 0 {
                    let imm = (((inst >> 12) & 1) << 5)
                        | (((inst >> 5) & 3) << 3)
                        | (((inst >> 2) & 7) << 6);
                    d.op = OP_LOAD;
                    d.rd = rd;
                    d.rs1 = 2;
                    d.size = 8;
                    d.signed = false;
                    d.imm = imm as i64;
                }
            } else if funct3_q2 == 5 {
                let rs2 = (inst >> 2) & 31;
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 7) & 7) << 6);
                d.op = OP_FSTORE;
                d.rs1 = 2;
                d.rs2 = rs2;
                d.size = 8;
                d.imm = imm as i64;
            } else if funct3_q2 == 6 {
                let rs2 = (inst >> 2) & 31;
                let imm = (((inst >> 9) & 0xf) << 2) | (((inst >> 7) & 3) << 6);
                d.op = OP_STORE;
                d.rs1 = 2;
                d.rs2 = rs2;
                d.size = 4;
                d.imm = imm as i64;
            } else if funct3_q2 == 7 {
                let rs2 = (inst >> 2) & 31;
                let imm = (((inst >> 10) & 7) << 3) | (((inst >> 7) & 7) << 6);
                d.op = OP_STORE;
                d.rs1 = 2;
                d.rs2 = rs2;
                d.size = 8;
                d.imm = imm as i64;
            }
        }
        return d;
    }

    let opcode = inst & 0x7f;
    let funct3 = (inst >> 12) & 7;
    let rd = (inst >> 7) & 31;
    let rs1 = (inst >> 15) & 31;
    let rs2 = (inst >> 20) & 31;
    if opcode == 0x03 {
        if funct3 <= 3 {
            d.op = OP_LOAD;
            d.rd = rd;
            d.rs1 = rs1;
            d.size = 1u32 << funct3;
            if funct3 == 0 || funct3 == 1 || funct3 == 2 {
                d.signed = true;
            } else if funct3 == 3 {
                d.signed = false;
            }
            d.imm = sign_extend((inst >> 20) & 0xfff, 12);
        } else if funct3 == 4 || funct3 == 5 || funct3 == 6 {
            d.op = OP_LOAD;
            d.rd = rd;
            d.rs1 = rs1;
            d.size = if funct3 == 4 {
                1
            } else if funct3 == 5 {
                2
            } else {
                4
            };
            d.signed = false;
            d.imm = sign_extend((inst >> 20) & 0xfff, 12);
        }
    } else if opcode == 0x23 {
        if funct3 <= 3 {
            let raw = (((inst >> 25) & 0x7f) << 5) | ((inst >> 7) & 0x1f);
            d.op = OP_STORE;
            d.rs1 = rs1;
            d.rs2 = rs2;
            d.size = 1u32 << funct3;
            d.imm = sign_extend(raw, 12);
        }
    } else if opcode == 0x07 {
        if funct3 == 2 || funct3 == 3 {
            d.op = OP_FLOAD;
            d.rd = rd;
            d.rs1 = rs1;
            d.size = if funct3 == 2 { 4 } else { 8 };
            d.imm = sign_extend((inst >> 20) & 0xfff, 12);
        }
    } else if opcode == 0x27 {
        if funct3 == 2 || funct3 == 3 {
            let raw = (((inst >> 25) & 0x7f) << 5) | ((inst >> 7) & 0x1f);
            d.op = OP_FSTORE;
            d.rs1 = rs1;
            d.rs2 = rs2;
            d.size = if funct3 == 2 { 4 } else { 8 };
            d.imm = sign_extend(raw, 12);
        }
    } else if opcode == 0x2f {
        if funct3 == 2 || funct3 == 3 {
            let amo = fetch_amo_word(inst);
            d.size = if funct3 == 2 { 4 } else { 8 };
            d.rs1 = rs1;
            d.rs2 = rs2;
            d.rd = rd;
            d.amo = amo;
            if amo == 0x02 {
                d.op = OP_LR;
            } else if amo == 0x03 {
                d.op = OP_SC;
            } else if amo <= 0x1c
                && (amo == 0x00
                    || amo == 0x01
                    || amo == 0x04
                    || amo == 0x08
                    || amo == 0x0c
                    || amo == 0x10
                    || amo == 0x14
                    || amo == 0x18
                    || amo == 0x1c)
            {
                d.op = OP_AMO;
            }
        }
    }
    d
}

#[inline(always)]
unsafe fn page_fault(ctx: *mut u64, cause: u64, stval: u64, mepc: u64) -> u64 {
    write_ctx(ctx, CTX_NEXT_PC, mepc);
    write_ctx(ctx, CTX_CAUSE, cause);
    write_ctx(ctx, CTX_STVAL, stval);
    ACT_PAGE_FAULT
}

#[inline(always)]
unsafe fn emulate_amo(ctx: *mut u64, dec: &Dec, ea: u64, mepc: u64, len: u32) -> u64 {
    let width = dec.size;
    let mut bad = 0u64;

    if dec.op == OP_LR {
        let mut old = 0u64;
        if !load_value(ea, width, false, NEED_READ, &mut old, &mut bad) {
            return page_fault(ctx, 13, bad, mepc);
        }
        write_ctx(ctx, CTX_RES_ADDR, ea);
        write_ctx(ctx, CTX_RES_WIDTH, width as u64);
        let rd_val = if width == 4 {
            sign_extend(old as u32, 32) as u64
        } else {
            old
        };
        set_reg(ctx, dec.rd, rd_val);
        write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
        return ACT_EMULATED;
    }

    if !validate_write(ea, width, &mut bad) {
        return page_fault(ctx, 15, bad, mepc);
    }
    if dec.op != OP_SC {
        let mut read_ok = true;
        let mut i = 0u32;
        while i < width {
            if translate(ea.wrapping_add(i as u64), NEED_READ) == FAULT {
                read_ok = false;
                bad = ea.wrapping_add(i as u64);
                break;
            }
            i += 1;
        }
        if !read_ok {
            return page_fault(ctx, 15, bad, mepc);
        }
    }

    if dec.op == OP_SC {
        let res_width = read_ctx(ctx, CTX_RES_WIDTH);
        let res_addr = read_ctx(ctx, CTX_RES_ADDR);
        write_ctx(ctx, CTX_RES_WIDTH, 0);
        let success = res_width == width as u64 && res_addr == ea;
        if success {
            let val = get_reg(ctx, dec.rs2);
            if !store_value(ea, width, val, &mut bad) {
                return page_fault(ctx, 15, bad, mepc);
            }
            set_reg(ctx, dec.rd, 0);
        } else {
            set_reg(ctx, dec.rd, 1);
        }
        write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
        return ACT_EMULATED;
    }

    let mut old = 0u64;
    let mut l_bad = 0u64;
    if !load_value(ea, width, false, NEED_READ, &mut old, &mut l_bad) {
        return page_fault(ctx, 15, l_bad, mepc);
    }
    let operand_full = get_reg(ctx, dec.rs2);
    let old_w = (old & 0xffff_ffff) as u32;
    let op_w = operand_full as u32;
    let old_v = if width == 4 { old_w as u64 } else { old };
    let op_v = if width == 4 {
        op_w as u64
    } else {
        operand_full
    };

    let mut new_v: u64 = 0;
    if dec.amo == 0x00 {
        new_v = old_v.wrapping_add(op_v);
    } else if dec.amo == 0x01 {
        new_v = op_v;
    } else if dec.amo == 0x04 {
        new_v = old_v ^ op_v;
    } else if dec.amo == 0x08 {
        new_v = old_v | op_v;
    } else if dec.amo == 0x0c {
        new_v = old_v & op_v;
    } else if dec.amo == 0x10 {
        if width == 4 {
            new_v = if (old_w as i32) < (op_w as i32) {
                old_w as u64
            } else {
                op_w as u64
            };
        } else {
            new_v = if (old as i64) < (operand_full as i64) {
                old
            } else {
                operand_full
            };
        }
    } else if dec.amo == 0x14 {
        if width == 4 {
            new_v = if (old_w as i32) > (op_w as i32) {
                old_w as u64
            } else {
                op_w as u64
            };
        } else {
            new_v = if (old as i64) > (operand_full as i64) {
                old
            } else {
                operand_full
            };
        }
    } else if dec.amo == 0x18 {
        if width == 4 {
            new_v = if old_w < op_w {
                old_w as u64
            } else {
                op_w as u64
            };
        } else {
            new_v = if old < operand_full {
                old
            } else {
                operand_full
            };
        }
    } else if dec.amo == 0x1c {
        if width == 4 {
            new_v = if old_w > op_w {
                old_w as u64
            } else {
                op_w as u64
            };
        } else {
            new_v = if old > operand_full {
                old
            } else {
                operand_full
            };
        }
    }
    if width == 4 {
        new_v &= 0xffff_ffff;
    }
    if !validate_write(ea, width, &mut bad) {
        return page_fault(ctx, 15, bad, mepc);
    }
    write_bytes(ea, width, new_v);
    let old_rd = if width == 4 {
        sign_extend(old_w, 32) as u64
    } else {
        old
    };
    set_reg(ctx, dec.rd, old_rd);
    asm!("fence rw, rw", options(nostack));
    write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
    ACT_EMULATED
}

#[cfg(not(feature = "m0-selftest"))]
extern "C" {
    fn m_misaligned_fp_save(scratch: *mut u64);
    fn m_misaligned_fp_restore(scratch: *mut u64);
}

#[inline(always)]
unsafe fn fp_load(ctx: *mut u64, reg: u32, val: u64, width: u32) {
    #[cfg(not(feature = "m0-selftest"))]
    {
        let scratch = ctx.add(CTX_FP_SCRATCH);
        m_misaligned_fp_save(scratch);
        if width == 4 {
            // FLW/FLWSP NaN-boxes the 32-bit result: upper 32 bits become all ones in RV64.
            let boxed = (val & 0xffff_ffff) | 0xffff_ffff_0000_0000u64;
            core::ptr::write_volatile(scratch.add(reg as usize), boxed);
        } else {
            core::ptr::write_volatile(scratch.add(reg as usize), val);
        }
        // Keep fcsr/other FPRs untouched; restore the whole saved snapshot.
        m_misaligned_fp_restore(scratch);
    }
    #[cfg(feature = "m0-selftest")]
    {
        let _ = (ctx, reg, val, width);
    }
}

#[inline(always)]
unsafe fn fp_store(ctx: *mut u64, reg: u32, width: u32) -> u64 {
    #[cfg(not(feature = "m0-selftest"))]
    {
        let scratch = ctx.add(CTX_FP_SCRATCH);
        m_misaligned_fp_save(scratch);
        let v = core::ptr::read_volatile(scratch.add(reg as usize));
        if width == 4 {
            v & 0xffff_ffff
        } else {
            v
        }
    }
    #[cfg(feature = "m0-selftest")]
    {
        let _ = (ctx, reg, width);
        0
    }
}

#[no_mangle]
#[link_section = ".text.mboot"]
pub unsafe extern "C" fn m_misaligned_emulate(
    ctx: *mut u64,
    _mcause: u64,
    mepc: u64,
    _mtval: u64,
) -> u64 {
    let h0 = fetch_half(mepc);
    if h0 > 0xffff {
        return ACT_UNSUPPORTED;
    }
    let inst: u32;
    let len: u32;
    if (h0 & 3) != 3 {
        inst = h0 as u32;
        len = 2;
    } else {
        let h1 = fetch_half(mepc.wrapping_add(2));
        if h1 > 0xffff {
            return ACT_UNSUPPORTED;
        }
        inst = (h0 as u32) | ((h1 as u32) << 16);
        len = 4;
    }

    let dec = decode(inst, len);
    if dec.op == OP_NONE {
        return ACT_UNSUPPORTED;
    }

    let base = get_reg(ctx, dec.rs1);
    let ea = base.wrapping_add(dec.imm as u64);
    let mut bad = 0u64;

    if dec.op == OP_LOAD {
        let mut val = 0u64;
        if !load_value(ea, dec.size, dec.signed, NEED_READ, &mut val, &mut bad) {
            return page_fault(ctx, 13, bad, mepc);
        }
        set_reg(ctx, dec.rd, val);
        write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
        return ACT_EMULATED;
    }

    if dec.op == OP_STORE {
        let val = get_reg(ctx, dec.rs2);
        if !store_value(ea, dec.size, val, &mut bad) {
            return page_fault(ctx, 15, bad, mepc);
        }
        asm!("fence rw, rw", options(nostack));
        write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
        return ACT_EMULATED;
    }

    if dec.op == OP_FLOAD {
        #[cfg(not(feature = "m0-selftest"))]
        {
            let mut val = 0u64;
            if !load_value(ea, dec.size, false, NEED_READ, &mut val, &mut bad) {
                return page_fault(ctx, 13, bad, mepc);
            }
            fp_load(ctx, dec.rd, val, dec.size);
            write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
            return ACT_EMULATED;
        }
        #[cfg(feature = "m0-selftest")]
        {
            let _ = (ea, bad, mepc, len);
            return ACT_UNSUPPORTED;
        }
    }

    if dec.op == OP_FSTORE {
        #[cfg(not(feature = "m0-selftest"))]
        {
            let val = fp_store(ctx, dec.rs2, dec.size);
            if !store_value(ea, dec.size, val, &mut bad) {
                return page_fault(ctx, 15, bad, mepc);
            }
            asm!("fence rw, rw", options(nostack));
            write_ctx(ctx, CTX_NEXT_PC, mepc.wrapping_add(len as u64));
            return ACT_EMULATED;
        }
        #[cfg(feature = "m0-selftest")]
        {
            let _ = (ea, bad, mepc, len);
            return ACT_UNSUPPORTED;
        }
    }

    if dec.op == OP_LR || dec.op == OP_SC || dec.op == OP_AMO {
        return emulate_amo(ctx, &dec, ea, mepc, len);
    }

    ACT_UNSUPPORTED
}
