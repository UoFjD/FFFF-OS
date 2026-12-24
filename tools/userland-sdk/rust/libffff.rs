//! FFFF-OS native ABI `no_std` user-space SDK (`riscv64gc + zba/zbb/zbs/zicond`).
//!
//! Syscall numbers, error numbers, flags, capability bits and ABI structs are
//! consumed from the single-source generator (`tools/abi_gen.py` over
//! `abi/ffff_abi.json`). The build entry point exports `FFFF_SDK_ABI_DIR`
//! pointing at the generated `ffff_abi_user.rs`; never edit or duplicate these
//! constants by hand here.

#![no_std]
#![allow(dead_code)]

use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::PanicInfo;

include!(concat!(env!("FFFF_SDK_ABI_DIR"), "/ffff_abi_user.rs"));

macro_rules! impl_zero_default {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Default for $ty {
                fn default() -> Self {
                    // Every generated ABI struct is composed of integer fields and arrays only.
                    unsafe { core::mem::zeroed() }
                }
            }
        )*
    };
}

impl_zero_default!(
    ClockInfoAbi,
    DirEntryAbi,
    FileStat,
    StatVfsAbi,
    UdpPeerAbi,
    VmMapFileReq,
    VmStatsAbi,
);

#[inline(always)]
pub fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 as isize => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            in("a7") nr,
            options(nostack)
        );
    }
    ret
}

#[inline(always)]
pub fn syscall5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    syscall6(nr, a0, a1, a2, a3, a4, 0)
}

#[inline(always)]
pub fn syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    syscall6(nr, a0, a1, a2, a3, 0, 0)
}

#[inline(always)]
pub fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
    syscall6(nr, a0, a1, a2, 0, 0, 0)
}

#[inline(always)]
pub fn syscall2(nr: usize, a0: usize, a1: usize) -> isize {
    syscall6(nr, a0, a1, 0, 0, 0, 0)
}

#[inline(always)]
pub fn syscall1(nr: usize, a0: usize) -> isize {
    syscall6(nr, a0, 0, 0, 0, 0, 0)
}

#[inline(always)]
pub fn syscall0(nr: usize) -> isize {
    syscall6(nr, 0, 0, 0, 0, 0, 0)
}

#[inline(always)]
pub fn rdtime() -> u64 {
    let val: u64;
    unsafe {
        asm!("rdtime {}", out(reg) val, options(nomem, nostack));
    }
    val
}

pub fn exit(code: i32) -> ! {
    syscall1(SYS_EXIT, code as usize);
    loop {}
}

pub fn thread_exit(code: i32) -> ! {
    syscall1(SYS_THREAD_EXIT, code as usize);
    loop {}
}

pub fn yield_now() {
    let _ = syscall0(SYS_YIELD);
}

pub fn gettid() -> u64 {
    syscall0(SYS_GETTID) as u64
}

pub fn getpid() -> u64 {
    syscall0(SYS_GETPID) as u64
}

pub fn thread_create(entry: extern "C" fn(usize) -> !, arg: usize) -> isize {
    syscall2(SYS_THREAD_CREATE, entry as usize, arg)
}

pub fn thread_join(tid: u64, out_code: &mut i32) -> isize {
    syscall2(SYS_THREAD_JOIN, tid as usize, out_code as *mut i32 as usize)
}

pub fn park(
    uaddr: *const core::sync::atomic::AtomicU32,
    expected: u32,
    deadline_ns: u64,
) -> isize {
    syscall3(SYS_PARK, uaddr as usize, expected as usize, deadline_ns as usize)
}

pub fn wake(uaddr: *const core::sync::atomic::AtomicU32, max_count: u32) -> isize {
    syscall2(SYS_WAKE, uaddr as usize, max_count as usize)
}

pub fn sleep_until(deadline_ns: u64) -> isize {
    syscall1(SYS_SLEEP_UNTIL, deadline_ns as usize)
}

pub fn clock_info() -> ClockInfo {
    let mut info = ClockInfo::default();
    let _ = syscall1(SYS_CLOCK_INFO, &mut info as *mut ClockInfo as usize);
    info
}

pub fn vm_mmap(hint: usize, len: usize, prot: u32) -> isize {
    syscall3(SYS_VM_MMAP, hint, len, prot as usize)
}

pub fn vm_unmap(va: usize, len: usize) -> isize {
    syscall2(SYS_VM_UNMAP, va, len)
}

pub fn vm_map_file(path: &str, req: &VmMapFileReq) -> isize {
    syscall3(
        SYS_VM_MAP_FILE,
        path.as_ptr() as usize,
        path.len(),
        req as *const VmMapFileReq as usize,
    )
}

pub fn vm_protect(va: usize, len: usize, prot: u32) -> isize {
    syscall3(SYS_VM_PROTECT, va, len, prot as usize)
}

pub fn vm_dontneed(va: usize, len: usize) -> isize {
    syscall2(SYS_VM_DONTNEED, va, len)
}

pub fn vm_stats(out: &mut VmStatsAbi) -> isize {
    syscall1(SYS_VM_STATS, out as *mut VmStatsAbi as usize)
}

pub fn open(path: &str, flags: u32, mode: u32) -> isize {
    syscall4(SYS_OPEN, path.as_ptr() as usize, path.len(), flags as usize, mode as usize)
}

pub fn close(fd: i32) -> isize {
    syscall1(SYS_CLOSE, fd as usize)
}

pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len())
}

pub fn write(fd: i32, buf: &[u8]) -> isize {
    syscall3(SYS_WRITE, fd as usize, buf.as_ptr() as usize, buf.len())
}

pub fn write_all(fd: i32, mut buf: &[u8]) -> isize {
    let mut total = 0usize;
    while !buf.is_empty() {
        let n = write(fd, buf);
        if n < 0 {
            return if total > 0 { total as isize } else { n };
        }
        if n == 0 {
            break;
        }
        let n = n as usize;
        total += n;
        buf = &buf[n..];
    }
    total as isize
}

pub fn pread(fd: i32, buf: &mut [u8], off: u64) -> isize {
    syscall4(SYS_PREAD, fd as usize, buf.as_mut_ptr() as usize, buf.len(), off as usize)
}

pub fn pwrite(fd: i32, buf: &[u8], off: u64) -> isize {
    syscall4(SYS_PWRITE, fd as usize, buf.as_ptr() as usize, buf.len(), off as usize)
}

pub fn stat(path: &str, out: &mut FileStat) -> isize {
    syscall3(SYS_STAT, path.as_ptr() as usize, path.len(), out as *mut FileStat as usize)
}

pub fn fstat(fd: i32, out: &mut FileStat) -> isize {
    syscall2(SYS_FSTAT, fd as usize, out as *mut FileStat as usize)
}

pub fn readdir(path: &str, index: usize, out: &mut DirEntry) -> isize {
    syscall4(
        SYS_READDIR,
        path.as_ptr() as usize,
        path.len(),
        index,
        out as *mut DirEntry as usize,
    )
}

pub fn mkdir(path: &str, mode: u32) -> isize {
    syscall3(SYS_MKDIR, path.as_ptr() as usize, path.len(), mode as usize)
}

pub fn rmdir(path: &str) -> isize {
    syscall2(SYS_RMDIR, path.as_ptr() as usize, path.len())
}

pub fn unlink(path: &str) -> isize {
    syscall2(SYS_UNLINK, path.as_ptr() as usize, path.len())
}

pub fn rename(src: &str, dst: &str) -> isize {
    syscall4(
        SYS_RENAME,
        src.as_ptr() as usize,
        src.len(),
        dst.as_ptr() as usize,
        dst.len(),
    )
}

pub fn truncate(fd: i32, size: u64) -> isize {
    syscall2(SYS_TRUNCATE, fd as usize, size as usize)
}

pub fn fsync(fd: i32) -> isize {
    syscall1(SYS_FSYNC, fd as usize)
}

pub fn lseek(fd: i32, offset: i64, whence: u32) -> isize {
    syscall3(SYS_LSEEK, fd as usize, offset as usize, whence as usize)
}

pub fn flock(fd: i32, op: u32) -> isize {
    syscall2(SYS_FLOCK, fd as usize, op as usize)
}

pub fn statvfs(out: &mut StatVfsAbi) -> isize {
    syscall1(SYS_STATVFS, out as *mut StatVfsAbi as usize)
}

pub fn fd_path(fd: i32, buf: &mut [u8]) -> isize {
    syscall3(SYS_FD_PATH, fd as usize, buf.as_mut_ptr() as usize, buf.len())
}

pub fn udp_open() -> isize {
    syscall0(SYS_UDP_OPEN)
}

pub fn udp_bind(sock_id: u32, port: u16) -> isize {
    syscall2(SYS_UDP_BIND, sock_id as usize, port as usize)
}

pub fn udp_sendto(sock_id: u32, dst_ip: [u8; 4], dst_port: u16, data: &[u8]) -> isize {
    let ip_be = u32::from_be_bytes(dst_ip) as usize;
    syscall5(
        SYS_UDP_SENDTO,
        sock_id as usize,
        ip_be,
        dst_port as usize,
        data.as_ptr() as usize,
        data.len(),
    )
}

pub fn udp_recvfrom(sock_id: u32, buf: &mut [u8], timeout_ms: u64, peer: &mut UdpPeer) -> isize {
    syscall5(
        SYS_UDP_RECVFROM,
        sock_id as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        timeout_ms as usize,
        peer as *mut UdpPeer as usize,
    )
}

pub fn udp_close(sock_id: u32) -> isize {
    syscall1(SYS_UDP_CLOSE, sock_id as usize)
}

pub fn udp_getsockname(sock_id: u32, peer: &mut UdpPeer) -> isize {
    syscall2(SYS_UDP_GETSOCKNAME, sock_id as usize, peer as *mut UdpPeer as usize)
}

pub fn udp_poll(ids: &mut [u32], timeout_ms: u64) -> isize {
    syscall3(
        SYS_UDP_POLL,
        ids.as_mut_ptr() as usize,
        ids.len(),
        timeout_ms as usize,
    )
}

pub fn console_write(data: &[u8]) -> isize {
    syscall2(SYS_CONSOLE_WRITE, data.as_ptr() as usize, data.len())
}

pub fn console_read(buf: &mut [u8]) -> isize {
    syscall2(SYS_CONSOLE_READ, buf.as_mut_ptr() as usize, buf.len())
}

pub fn getrandom(buf: &mut [u8]) -> isize {
    syscall2(SYS_GETRANDOM, buf.as_mut_ptr() as usize, buf.len())
}

pub unsafe fn cstr_as_str<'a>(ptr: *const u8) -> &'a str {
    if ptr.is_null() {
        return "";
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 && len < 4096 {
        len += 1;
    }
    core::str::from_utf8(core::slice::from_raw_parts(ptr, len)).unwrap_or("")
}

pub struct Stdout;

impl Write for Stdout {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let _ = write_all(1, s.as_bytes());
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments<'_>) {
    let _ = Stdout.write_fmt(args);
}

#[macro_export]
macro_rules! uprint {
    ($($arg:tt)*) => {{
        $crate::_print(core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! uprintln {
    () => {{
        $crate::_print(core::format_args!("\n"));
    }};
    ($($arg:tt)*) => {{
        $crate::_print(core::format_args!("{}\n", core::format_args!($($arg)*)));
    }};
}

extern "Rust" {
    fn user_main(argc: usize, argv: *const *const u8) -> i32;
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn _start(argc: usize, argv: *const *const u8) -> ! {
    let code = unsafe { user_main(argc, argv) };
    exit(code)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    uprintln!("[USER-PANIC] {}", info);
    exit(99)
}
