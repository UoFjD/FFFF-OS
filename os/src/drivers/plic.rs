//! RISC-V PLIC driver (Context 1 = S-mode, priority = 1, threshold = 0) matching
//! SPEC §2.2 & §2.3 (TilelinkPlic 2-bit priority compatibility + QEMU `virt`).

#![allow(dead_code)]

use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::bsp;

/// Context 0 = Hart 0 M-mode, Context 1 = Hart 0 S-mode.
const S_CONTEXT: usize = 1;

const PRIORITY_BASE: usize = 0x0000_0000;
const ENABLE_BASE: usize = 0x0000_2000;
const ENABLE_STRIDE: usize = 0x80;
const CONTEXT_BASE: usize = 0x0020_0000;
const CONTEXT_STRIDE: usize = 0x1000;
const THRESHOLD_OFF: usize = 0x00;
const CLAIM_COMPLETE_OFF: usize = 0x04;

static PLIC_VA: AtomicUsize = AtomicUsize::new(bsp::pa_to_phys_va(bsp::PLIC_BASE));

#[inline]
fn base() -> usize {
    PLIC_VA.load(Ordering::Relaxed)
}

#[inline]
unsafe fn write_u32(off: usize, val: u32) {
    ptr::write_volatile((base() + off) as *mut u32, val);
}

#[inline]
unsafe fn read_u32(off: usize) -> u32 {
    ptr::read_volatile((base() + off) as *const u32)
}

/// Initialize S-mode PLIC context (`threshold = 0`) and enable `uart_irq` at `priority = 1`.
pub fn init(plic_pa: u64, uart_irq: u32) {
    PLIC_VA.store(bsp::pa_to_phys_va(plic_pa), Ordering::Release);
    set_threshold(0);
    if uart_irq != 0 {
        set_priority(uart_irq, 1);
        enable_irq(uart_irq);
    }
}

pub fn set_priority(irq: u32, prio: u32) {
    if irq == 0 || irq >= 1024 {
        return;
    }
    unsafe {
        write_u32(PRIORITY_BASE + (irq as usize) * 4, prio);
    }
}

pub fn get_priority(irq: u32) -> u32 {
    if irq == 0 || irq >= 1024 {
        return 0;
    }
    unsafe { read_u32(PRIORITY_BASE + (irq as usize) * 4) }
}

pub fn set_threshold(threshold: u32) {
    unsafe {
        write_u32(
            CONTEXT_BASE + S_CONTEXT * CONTEXT_STRIDE + THRESHOLD_OFF,
            threshold,
        );
    }
}

pub fn get_threshold() -> u32 {
    unsafe { read_u32(CONTEXT_BASE + S_CONTEXT * CONTEXT_STRIDE + THRESHOLD_OFF) }
}

pub fn enable_irq(irq: u32) {
    if irq == 0 || irq >= 1024 {
        return;
    }
    let word = (irq / 32) as usize;
    let bit = 1u32 << (irq % 32);
    let off = ENABLE_BASE + S_CONTEXT * ENABLE_STRIDE + word * 4;
    unsafe {
        let cur = read_u32(off);
        write_u32(off, cur | bit);
    }
}

pub fn is_enabled(irq: u32) -> bool {
    if irq == 0 || irq >= 1024 {
        return false;
    }
    let word = (irq / 32) as usize;
    let bit = 1u32 << (irq % 32);
    let off = ENABLE_BASE + S_CONTEXT * ENABLE_STRIDE + word * 4;
    unsafe { (read_u32(off) & bit) != 0 }
}

pub fn claim() -> u32 {
    unsafe { read_u32(CONTEXT_BASE + S_CONTEXT * CONTEXT_STRIDE + CLAIM_COMPLETE_OFF) }
}

pub fn complete(irq: u32) {
    if irq == 0 {
        return;
    }
    unsafe {
        write_u32(
            CONTEXT_BASE + S_CONTEXT * CONTEXT_STRIDE + CLAIM_COMPLETE_OFF,
            irq,
        );
    }
}
