//! User ELF VM/accounting integration test (M1/RamOverlay):
//! anonymous map/fault/protect/partial unmap/dontneed, VM_STATS accounting,
//! MAP_SHARED ENOTSUP, msync validation on anonymous VMAs, and FD limit admission.

#![no_std]
#![no_main]

extern crate libffff;

use libffff::{
    close, open, uprintln, vm_dontneed, vm_map_file, vm_mmap, vm_msync, vm_protect, vm_stats,
    vm_unmap, EMFILE, MAP_FILE_SHARED, O_RDONLY, PROT_READ, PROT_WRITE,
};

const PAGE: usize = 4096;
const MS_SYNC: u32 = 4;
const ENOTSUP: isize = -95;
const EINVAL_ISIZE: isize = -22;

fn test_anon() -> bool {
    let base_mapped = vm_stats()[2];
    let len = 4 * PAGE;
    let va = vm_mmap(0, len, PROT_READ | PROT_WRITE);
    if va <= 0 {
        uprintln!("[vm_test] FAIL anon mmap rc={}", va);
        return false;
    }
    let va = va as usize;
    let ptr = va as *mut u8;
    for p in 0..4usize {
        unsafe {
            *ptr.add(p * PAGE) = (0xA0 + p) as u8;
            *ptr.add(p * PAGE + 7) = (0xB0 + p) as u8;
        }
    }
    let after_touch = vm_stats()[2];
    if after_touch < base_mapped + 4 {
        uprintln!(
            "[vm_test] FAIL anon mapped pages base={} after={}",
            base_mapped,
            after_touch
        );
        return false;
    }
    for p in 0..4usize {
        let a = unsafe { *ptr.add(p * PAGE) };
        let b = unsafe { *ptr.add(p * PAGE + 7) };
        if a != (0xA0 + p) as u8 || b != (0xB0 + p) as u8 {
            uprintln!("[vm_test] FAIL anon verify p={} a={:#x} b={:#x}", p, a, b);
            return false;
        }
    }

    if vm_protect(va, len, PROT_READ) != 0 {
        uprintln!("[vm_test] FAIL mprotect ro");
        return false;
    }
    for p in 0..4usize {
        let a = unsafe { *ptr.add(p * PAGE) };
        if a != (0xA0 + p) as u8 {
            uprintln!("[vm_test] FAIL anon read after ro p={}", p);
            return false;
        }
    }
    if vm_protect(va, len, PROT_READ | PROT_WRITE) != 0 {
        uprintln!("[vm_test] FAIL mprotect rw");
        return false;
    }

    // Partial unmap: remove page 1 only; pages 0/2/3 stay intact and accounting drops by 1.
    let before_unmap = vm_stats()[2];
    if vm_unmap(va + PAGE, PAGE) != 0 {
        uprintln!("[vm_test] FAIL partial unmap");
        return false;
    }
    let after_unmap = vm_stats()[2];
    if after_unmap + 1 != before_unmap {
        uprintln!(
            "[vm_test] FAIL partial unmap accounting before={} after={}",
            before_unmap,
            after_unmap
        );
        return false;
    }
    for &p in &[0usize, 2, 3] {
        let a = unsafe { *ptr.add(p * PAGE) };
        if a != (0xA0 + p) as u8 {
            uprintln!("[vm_test] FAIL anon preserved p={}", p);
            return false;
        }
    }

    if vm_unmap(va, len) != 0 {
        uprintln!("[vm_test] FAIL unmap remainder");
        return false;
    }
    if vm_stats()[2] != base_mapped {
        uprintln!(
            "[vm_test] FAIL anon unmap accounting base={} now={}",
            base_mapped,
            vm_stats()[2]
        );
        return false;
    }

    // MADV_DONTNEED: anonymous pages are freed but VMA remains and re-touches zero.
    let dlen = 2 * PAGE;
    let dva = vm_mmap(0, dlen, PROT_READ | PROT_WRITE);
    if dva <= 0 {
        uprintln!("[vm_test] FAIL dontneed mmap");
        return false;
    }
    let dva = dva as usize;
    let dptr = dva as *mut u8;
    for p in 0..2usize {
        unsafe {
            *dptr.add(p * PAGE) = 0x5A;
            *dptr.add(p * PAGE + 3) = 0x6B;
        }
    }
    let before_dn = vm_stats()[2];
    if vm_dontneed(dva, dlen) != 0 {
        uprintln!("[vm_test] FAIL dontneed");
        return false;
    }
    let after_dn = vm_stats()[2];
    if after_dn + 2 != before_dn {
        uprintln!(
            "[vm_test] FAIL dontneed accounting before={} after={}",
            before_dn,
            after_dn
        );
        return false;
    }
    for p in 0..2usize {
        let a = unsafe { *dptr.add(p * PAGE) };
        let b = unsafe { *dptr.add(p * PAGE + 3) };
        if a != 0 || b != 0 {
            uprintln!("[vm_test] FAIL dontneed not zero p={} a={} b={}", p, a, b);
            return false;
        }
    }
    if vm_unmap(dva, dlen) != 0 || vm_stats()[2] != base_mapped {
        uprintln!("[vm_test] FAIL dontneed unmap accounting");
        return false;
    }

    // Anonymous msync is invalid; an mmap-backed file map with MAP_FILE_SHARED is ENOTSUP.
    let av = vm_mmap(0, PAGE, PROT_READ | PROT_WRITE);
    if av <= 0 {
        uprintln!("[vm_test] FAIL anon for msync");
        return false;
    }
    let av = av as usize;
    if vm_msync(av, PAGE, MS_SYNC) != EINVAL_ISIZE || vm_msync(av, PAGE, 0) != EINVAL_ISIZE {
        uprintln!("[vm_test] FAIL msync anon validation");
        return false;
    }
    let _ = vm_unmap(av, PAGE);
    if vm_map_file(
        "/rw/README.txt",
        0,
        PAGE as u64,
        0,
        0,
        PROT_READ,
        MAP_FILE_SHARED,
    ) != ENOTSUP
    {
        uprintln!("[vm_test] FAIL MAP_FILE_SHARED not ENOTSUP");
        return false;
    }
    true
}

fn test_fd_limit(path: &str) -> bool {
    let mut fds = [0i32; 1100];
    let mut n = 0usize;
    loop {
        let rc = open(path, O_RDONLY, 0);
        if rc < 0 {
            if n == 0 {
                uprintln!("[vm_test] FAIL fd limit first open rc={}", rc);
                return false;
            }
            if rc != EMFILE {
                uprintln!("[vm_test] FAIL fd limit unexpected errno={}", rc);
                return false;
            }
            break;
        }
        if n >= fds.len() {
            uprintln!("[vm_test] FAIL fd limit exceeded 1100");
            for i in 0..n {
                let _ = close(fds[i]);
            }
            return false;
        }
        fds[n] = rc as i32;
        n += 1;
    }
    for i in 0..n {
        if close(fds[i]) != 0 {
            uprintln!("[vm_test] FAIL close fd batch i={}", i);
            return false;
        }
    }
    let rc = open(path, O_RDONLY, 0);
    if rc < 3 {
        uprintln!("[vm_test] FAIL reopen after fd limit rc={}", rc);
        return false;
    }
    let _ = close(rc as i32);
    true
}

#[no_mangle]
fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    if !test_anon() {
        return 2;
    }
    if !test_fd_limit("/rw/README.txt") {
        return 3;
    }
    uprintln!("[vm_test] PASS anon=ok mapfile_shared=ok dontneed=ok msync_err=ok limits=ok");
    0
}
