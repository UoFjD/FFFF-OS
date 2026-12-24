//! User ELF #3 (`sync_test`): verifies `park`/`wake` (mismatch, timeout, multi-thread handoff),
//! `sleep_until`, lazy 16 MiB stack growth, `vm_mmap`/`vm_unmap`, and `/rw` VFS syscalls.

#![no_std]
#![no_main]

extern crate libffff;

use core::sync::atomic::{AtomicU32, Ordering};

use libffff::{
    clock_info, close, fsync, mkdir, open, park, pread, pwrite, read, readdir, rename, rmdir,
    sleep_until, stat, thread_create, thread_exit, thread_join, truncate, unlink, uprintln,
    vm_mmap, vm_unmap, wake, write, yield_now, DirEntry, FileStat, EAGAIN, ETIMEDOUT, O_CREAT,
    O_RDONLY, O_RDWR, O_TRUNC, PROT_READ, PROT_WRITE,
};

static FUTEX_WORD: AtomicU32 = AtomicU32::new(0);
static PARKED_READY: AtomicU32 = AtomicU32::new(0);
static WAITER_WOKEN: AtomicU32 = AtomicU32::new(0);

extern "C" fn park_waiter(arg: usize) -> ! {
    PARKED_READY.fetch_add(1, Ordering::AcqRel);
    let dl = clock_info().monotonic_ns + 500_000_000;
    let rc = park(&FUTEX_WORD, 0, dl);
    if rc == 0 && FUTEX_WORD.load(Ordering::Acquire) == 1 {
        WAITER_WOKEN.fetch_add(1, Ordering::AcqRel);
        thread_exit(arg as i32)
    } else {
        uprintln!("[sync_test] waiter {} unexpected park rc={}", arg, rc);
        thread_exit(-1)
    }
}

/// Touch 6 pages (24 KiB) of stack — well beyond the 8 KiB eagerly mapped at thread start —
/// exercising Sv39 lazy demand-paging on the 16 MiB stack slot.
#[inline(never)]
fn test_lazy_stack(depth: usize) -> u64 {
    let mut buf = [0u8; 4096];
    for i in (0..4096).step_by(64) {
        buf[i] = ((depth * 37 + i) & 0xFF) as u8;
    }
    core::hint::black_box(&buf);
    let child = if depth > 1 {
        test_lazy_stack(depth - 1)
    } else {
        0
    };
    let mut sum = child;
    for i in (0..4096).step_by(64) {
        sum = sum.wrapping_add(buf[i] as u64);
    }
    sum
}

fn test_park_wake() -> bool {
    // 1. Expected-value mismatch must return -EAGAIN immediately without blocking.
    let mismatch_word = AtomicU32::new(42);
    let r_eagain = park(&mismatch_word, 99, 0);
    if r_eagain != EAGAIN {
        uprintln!(
            "[sync_test] FAIL park mismatch got {} expected {}",
            r_eagain,
            EAGAIN
        );
        return false;
    }

    // 2. Deadline timeout must return -ETIMEDOUT after ~12 ms.
    let timeout_word = AtomicU32::new(7);
    let t0 = clock_info().monotonic_ns;
    let r_to = park(&timeout_word, 7, t0 + 12_000_000);
    let dt_ms = (clock_info().monotonic_ns.saturating_sub(t0)) / 1_000_000;
    if r_to != ETIMEDOUT || dt_ms < 10 {
        uprintln!("[sync_test] FAIL park timeout rc={} dt_ms={}", r_to, dt_ms);
        return false;
    }

    // 3. Multi-thread park/wake single-winner handoff.
    FUTEX_WORD.store(0, Ordering::Release);
    PARKED_READY.store(0, Ordering::Release);
    WAITER_WOKEN.store(0, Ordering::Release);

    let t1 = thread_create(park_waiter, 11);
    let t2 = thread_create(park_waiter, 22);
    if t1 < 0 || t2 < 0 {
        uprintln!("[sync_test] FAIL thread_create");
        return false;
    }

    // Wait until both waiters have entered park().
    while PARKED_READY.load(Ordering::Acquire) < 2 {
        yield_now();
    }
    sleep_until(clock_info().monotonic_ns + 8_000_000);

    FUTEX_WORD.store(1, Ordering::Release);
    let w1 = wake(&FUTEX_WORD, 1);
    let w2 = wake(&FUTEX_WORD, 1);
    if w1 != 1 || w2 != 1 {
        uprintln!("[sync_test] FAIL wake counts w1={} w2={}", w1, w2);
        return false;
    }

    let mut c1 = 0i32;
    let mut c2 = 0i32;
    if thread_join(t1 as u64, &mut c1) != 0 || c1 != 11 {
        uprintln!("[sync_test] FAIL join t1 code={}", c1);
        return false;
    }
    if thread_join(t2 as u64, &mut c2) != 0 || c2 != 22 {
        uprintln!("[sync_test] FAIL join t2 code={}", c2);
        return false;
    }
    WAITER_WOKEN.load(Ordering::Acquire) == 2
}

fn test_mmap() -> bool {
    let len = 8 * 4096;
    let va = vm_mmap(0, len, PROT_READ | PROT_WRITE);
    if va <= 0 {
        uprintln!("[sync_test] FAIL vm_mmap rc={}", va);
        return false;
    }
    let ptr = va as usize as *mut u64;
    for page in 0..8usize {
        unsafe {
            ptr.add(page * 512)
                .write_volatile(0xA5A5_0000 + page as u64);
        }
    }
    for page in 0..8usize {
        let got = unsafe { ptr.add(page * 512).read_volatile() };
        if got != 0xA5A5_0000 + page as u64 {
            uprintln!("[sync_test] FAIL vm_mmap verify page={}", page);
            return false;
        }
    }
    vm_unmap(va as usize, len) == 0
}

fn test_vfs() -> bool {
    if mkdir("/rw/utest", 0o755) != 0 {
        uprintln!("[sync_test] FAIL mkdir");
        return false;
    }
    let fd = open("/rw/utest/a.txt", O_RDWR | O_CREAT | O_TRUNC, 0o644) as i32;
    if fd < 3 {
        uprintln!("[sync_test] FAIL open fd={}", fd);
        return false;
    }
    let msg = b"hello-overlay-m1";
    if write(fd, msg) != msg.len() as isize {
        uprintln!("[sync_test] FAIL write");
        return false;
    }
    if pwrite(fd, b"OVERLAY", 6) != 7 {
        uprintln!("[sync_test] FAIL pwrite");
        return false;
    }
    if fsync(fd) != 0 {
        uprintln!("[sync_test] FAIL fsync");
        return false;
    }
    let mut rbuf = [0u8; 32];
    let n = pread(fd, &mut rbuf, 0);
    if n != msg.len() as isize || &rbuf[..n as usize] != b"hello-OVERLAY-m1" {
        uprintln!("[sync_test] FAIL pread n={}", n);
        return false;
    }
    if truncate(fd, 5) != 0 {
        uprintln!("[sync_test] FAIL truncate");
        return false;
    }
    if close(fd) != 0 {
        uprintln!("[sync_test] FAIL close");
        return false;
    }

    let mut st = FileStat::default();
    if stat("/rw/utest/a.txt", &mut st) != 0 || st.size != 5 {
        uprintln!("[sync_test] FAIL stat size={}", st.size);
        return false;
    }

    // Atomic rename + readdir + read verify
    if rename("/rw/utest/a.txt", "/rw/utest/b.txt") != 0 {
        uprintln!("[sync_test] FAIL rename");
        return false;
    }
    let mut de = DirEntry::default();
    if readdir("/rw/utest", 0, &mut de) != 1 || &de.name[..de.name_len as usize] != b"b.txt" {
        uprintln!("[sync_test] FAIL readdir");
        return false;
    }
    let fd2 = open("/rw/utest/b.txt", O_RDONLY, 0) as i32;
    let mut b2 = [0u8; 8];
    let n2 = read(fd2, &mut b2);
    let _ = close(fd2);
    if n2 != 5 || &b2[..5] != b"hello" {
        uprintln!("[sync_test] FAIL read after rename");
        return false;
    }

    if unlink("/rw/utest/b.txt") != 0 || rmdir("/rw/utest") != 0 {
        uprintln!("[sync_test] FAIL unlink/rmdir");
        return false;
    }
    true
}

#[no_mangle]
fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    if !test_park_wake() {
        return 1;
    }
    let checksum = test_lazy_stack(6);
    if checksum == 0 {
        uprintln!("[sync_test] FAIL lazy_stack");
        return 2;
    }
    if !test_mmap() {
        return 3;
    }
    if !test_vfs() {
        return 4;
    }
    uprintln!(
        "[sync_test] PASS park_wake=ok timeout=ok lazy_stack_sum={} mmap=ok vfs=ok",
        checksum
    );
    0
}
