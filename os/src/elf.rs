//! Standard RV64 `ET_EXEC` ELF64 validator and loader.
//!
//! Validates `EI_MAG`, `ELFCLASS64`, `ELFDATA2LSB`, `EM_RISCV`, `ET_EXEC`, `PT_LOAD`
//! alignment/bounds/canonical user VA limits, zeroes BSS, maps segments with enforced Sv39
//! `A=1` / `W => D=1` invariants, flushes `sfence.vma` + `fence.i` for non-coherent I$/D$,
//! and populates `argc`/`argv` on the initial user thread stack (16 MiB VA slot + 4 KiB guard).

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::vec::Vec;
use core::ptr;

use crate::arch;
use crate::bsp::{self, PAGE_SIZE};
use crate::errno;
use crate::mm::buddy;
use crate::mm::sv39::{is_canonical_user_va, UserAddressSpace, PTE_R, PTE_U, PTE_W, PTE_X};

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_RISCV: u16 = 243;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1 << 0;
const PF_W: u32 = 1 << 1;
const PF_R: u32 = 1 << 2;

const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

#[inline]
fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

pub struct LoadedElf {
    pub space: UserAddressSpace,
    pub entry_va: u64,
    pub initial_sp: u64,
    pub argc: usize,
    pub argv_va: u64,
    pub stack_slot_base: u64,
    pub stack_slot_top: u64,
}

/// Validate and load a standard RV64 `ET_EXEC` ELF64 image into a brand-new `UserAddressSpace`.
pub fn load_et_exec(data: &[u8], argv: &[&str]) -> Result<LoadedElf, i32> {
    if data.len() < EHDR_SIZE {
        return Err(-errno::ENOEXEC);
    }
    if data[0..4] != ELF_MAGIC
        || data[4] != ELFCLASS64
        || data[5] != ELFDATA2LSB
        || data[6] != EV_CURRENT
    {
        return Err(-errno::ENOEXEC);
    }
    let e_type = rd_u16(data, 16);
    let e_machine = rd_u16(data, 18);
    let e_entry = rd_u64(data, 24);
    let e_phoff = rd_u64(data, 32) as usize;
    let e_phentsize = rd_u16(data, 54) as usize;
    let e_phnum = rd_u16(data, 56) as usize;

    if e_type != ET_EXEC || e_machine != EM_RISCV {
        return Err(-errno::ENOEXEC);
    }
    if e_phentsize != PHDR_SIZE || e_phnum == 0 || e_phnum > 64 {
        return Err(-errno::ENOEXEC);
    }
    let ph_end = e_phoff
        .checked_add(e_phnum.checked_mul(PHDR_SIZE).ok_or(-errno::ENOEXEC)?)
        .ok_or(-errno::ENOEXEC)?;
    if ph_end > data.len() {
        return Err(-errno::ENOEXEC);
    }
    if e_entry < PAGE_SIZE as u64 || !is_canonical_user_va(e_entry) {
        return Err(-errno::ENOEXEC);
    }

    // Reserve stack pool top (16 MiB below USER_STACK_POOL_TOP) and reject segments overlapping it.
    let stack_slot_top = bsp::USER_STACK_POOL_TOP;
    let stack_slot_base = stack_slot_top - bsp::USER_STACK_SLOT_SIZE;

    let mut space = UserAddressSpace::new()?;
    let mut entry_in_exec_seg = false;
    let mut loaded_segments = 0usize;

    for i in 0..e_phnum {
        let off = e_phoff + i * PHDR_SIZE;
        let p_type = rd_u32(data, off);
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = rd_u32(data, off + 4);
        let p_offset = rd_u64(data, off + 8) as usize;
        let p_vaddr = rd_u64(data, off + 16);
        let p_filesz = rd_u64(data, off + 32) as usize;
        let p_memsz = rd_u64(data, off + 40) as usize;

        if p_memsz == 0 {
            continue;
        }
        if p_filesz > p_memsz {
            return Err(-errno::ENOEXEC);
        }
        let file_end = p_offset.checked_add(p_filesz).ok_or(-errno::ENOEXEC)?;
        if file_end > data.len() {
            return Err(-errno::ENOEXEC);
        }
        if p_vaddr < PAGE_SIZE as u64 {
            return Err(-errno::ENOEXEC);
        }
        let seg_end = p_vaddr.checked_add(p_memsz as u64).ok_or(-errno::ENOEXEC)?;
        if seg_end - 1 > bsp::USER_VA_MAX || seg_end > bsp::USER_MMAP_END {
            return Err(-errno::ENOEXEC);
        }

        let mut pte_flags = PTE_U;
        if (p_flags & PF_R) != 0 {
            pte_flags |= PTE_R;
        }
        if (p_flags & PF_W) != 0 {
            pte_flags |= PTE_R | PTE_W;
        }
        if (p_flags & PF_X) != 0 {
            pte_flags |= PTE_R | PTE_X;
            if e_entry >= p_vaddr && e_entry < seg_end {
                entry_in_exec_seg = true;
            }
        }
        if (pte_flags & (PTE_R | PTE_W | PTE_X)) == 0 {
            pte_flags |= PTE_R;
        }

        let va_page_start = p_vaddr & !(PAGE_SIZE as u64 - 1);
        let va_page_end = (seg_end + PAGE_SIZE as u64 - 1) & !(PAGE_SIZE as u64 - 1);

        let mut page_va = va_page_start;
        while page_va < va_page_end {
            // Reuse existing frame if adjacent PT_LOAD segments share a 4 KiB boundary page.
            let frame_pa = if let Some((existing_pa, existing_flags)) = space.translate(page_va) {
                let merged = (existing_flags & (PTE_R | PTE_W | PTE_X | PTE_U)) | pte_flags;
                space.map_user_4k(page_va, existing_pa, merged)?;
                existing_pa
            } else {
                let pa = buddy::alloc_zeroed_frame().ok_or(-errno::ENOMEM)?;
                if let Err(e) = space.map_user_4k(page_va, pa, pte_flags) {
                    buddy::free_frames(pa, 0);
                    return Err(e);
                }
                pa
            };

            // Copy overlapping file bytes into this page; remaining BSS bytes stay zeroed.
            let page_end = page_va + PAGE_SIZE as u64;
            let file_va_start = p_vaddr;
            let file_va_end = p_vaddr + p_filesz as u64;
            let copy_start = page_va.max(file_va_start);
            let copy_end = page_end.min(file_va_end);
            if copy_start < copy_end {
                let len = (copy_end - copy_start) as usize;
                let src_off = p_offset + (copy_start - p_vaddr) as usize;
                let dst_off = (copy_start - page_va) as usize;
                let dst_ptr = (bsp::pa_to_phys_va(frame_pa) + dst_off) as *mut u8;
                unsafe {
                    ptr::copy_nonoverlapping(data.as_ptr().add(src_off), dst_ptr, len);
                }
            }

            page_va += PAGE_SIZE as u64;
        }
        loaded_segments += 1;
    }

    if loaded_segments == 0 || !entry_in_exec_seg {
        return Err(-errno::ENOEXEC);
    }

    // Eagerly map top `USER_STACK_INIT_PAGES` (8 KiB) of stack slot 0.
    // Remaining pages down to `stack_slot_base + 4 KiB` are lazily demand-allocated;
    // `[stack_slot_base, stack_slot_base + 4 KiB)` stays permanently unmapped as guard page.
    let init_stack_bytes = (bsp::USER_STACK_INIT_PAGES * PAGE_SIZE) as u64;
    let init_stack_start = stack_slot_top - init_stack_bytes;
    let mut spage = init_stack_start;
    while spage < stack_slot_top {
        let pa = buddy::alloc_zeroed_frame().ok_or(-errno::ENOMEM)?;
        if let Err(e) = space.map_user_4k(spage, pa, PTE_R | PTE_W | PTE_U) {
            buddy::free_frames(pa, 0);
            return Err(e);
        }
        spage += PAGE_SIZE as u64;
    }

    // Populate `argv` strings and pointer array at the top of the user stack.
    let mut sp = stack_slot_top - 16;
    let mut arg_vas: Vec<u64> = Vec::with_capacity(argv.len());
    for &arg in argv {
        let bytes = arg.as_bytes();
        let total = bytes.len() + 1; // NUL-terminated
        sp = sp.checked_sub(total as u64).ok_or(-errno::ENOMEM)?;
        if sp < init_stack_start + 512 {
            return Err(-errno::EINVAL);
        }
        space.copy_to_user(sp, bytes)?;
        space.copy_to_user(sp + bytes.len() as u64, &[0u8])?;
        arg_vas.push(sp);
    }

    // Align down to 16 bytes, then push NULL + argv[0..argc] pointers.
    sp &= !15u64;
    let ptrs_bytes = ((arg_vas.len() + 1) * 8) as u64;
    sp = (sp - ptrs_bytes) & !15u64;
    if sp < init_stack_start + 256 {
        return Err(-errno::EINVAL);
    }
    let argv_va = sp;
    for (i, &va) in arg_vas.iter().enumerate() {
        space.copy_to_user(argv_va + (i * 8) as u64, &va.to_le_bytes())?;
    }
    space.copy_to_user(argv_va + (arg_vas.len() * 8) as u64, &0u64.to_le_bytes())?;

    // Audit every leaf PTE in the newly constructed user address space for A/D compliance.
    let (_, ad_bad) = space.audit_ad_bits();
    assert_eq!(
        ad_bad, 0,
        "ELF loader produced Sv39 PTE violating A/D invariant"
    );

    // Synchronize instruction & data caches for NaxRiscv non-coherent I$/D$.
    arch::sfence_vma_all();
    arch::fence_i();

    Ok(LoadedElf {
        space,
        entry_va: e_entry,
        initial_sp: sp,
        argc: argv.len(),
        argv_va,
        stack_slot_base,
        stack_slot_top,
    })
}
