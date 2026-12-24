//! Minimal `no_std` FFFF-OS native ABI user-space runtime SDK (`riscv64gc + zba/zbb/zbs/zicond`).

#![no_std]
#![allow(dead_code)]

use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::PanicInfo;

// Single-source ABI: syscall numbers, errors, flags, capability bits and `#[repr(C)]` structs
// are generated from `abi/ffff_abi.json` by `tools/abi_gen.py`; gates set `FFFF_ABI_DIR`.
include!(concat!(env!("FFFF_ABI_DIR"), "/ffff_abi_user.rs"));

macro_rules! impl_default_zeroed {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Default for $ty {
                fn default() -> Self {
                    // Generated ABI structs contain only integers/arrays with explicit padding.
                    unsafe { core::mem::zeroed() }
                }
            }
        )*
    };
}

impl_default_zeroed!(
    ClockInfoAbi,
    FileStat,
    FileStatEx,
    UdpPeerAbi,
    DirEntryAbi,
    PollFdAbi,
    PipeFdsAbi,
    SigActionAbi,
    SpawnStrRefAbi,
    SpawnFdActionAbi,
    SpawnSpecAbi,
    VmMapFileReq,
    VmStatsAbi,
    StatVfsAbi,
    SignalFrameAbi,
);

#[inline(always)]
pub fn syscall5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 as isize => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a7") nr,
            options(nostack)
        );
    }
    ret
}

#[inline(always)]
pub fn syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 as isize => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a7") nr,
            options(nostack)
        );
    }
    ret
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
    syscall4(SYS_EXIT, code as usize, 0, 0, 0);
    loop {}
}

pub fn thread_exit(code: i32) -> ! {
    syscall4(SYS_THREAD_EXIT, code as usize, 0, 0, 0);
    loop {}
}

pub fn yield_now() {
    let _ = syscall4(SYS_YIELD, 0, 0, 0, 0);
}

pub fn gettid() -> u64 {
    syscall4(SYS_GETTID, 0, 0, 0, 0) as u64
}

pub fn getpid() -> u64 {
    syscall4(SYS_GETPID, 0, 0, 0, 0) as u64
}

pub fn thread_create(entry: extern "C" fn(usize) -> !, arg: usize) -> isize {
    syscall4(SYS_THREAD_CREATE, entry as usize, arg, 0, 0)
}

pub fn thread_join(tid: u64, out_code: &mut i32) -> isize {
    syscall4(
        SYS_THREAD_JOIN,
        tid as usize,
        out_code as *mut i32 as usize,
        0,
        0,
    )
}

pub fn park(uaddr: *const core::sync::atomic::AtomicU32, expected: u32, deadline_ns: u64) -> isize {
    syscall4(
        SYS_PARK,
        uaddr as usize,
        expected as usize,
        deadline_ns as usize,
        0,
    )
}

pub fn wake(uaddr: *const core::sync::atomic::AtomicU32, max_count: u32) -> isize {
    syscall4(SYS_WAKE, uaddr as usize, max_count as usize, 0, 0)
}

pub fn sleep_until(deadline_ns: u64) -> isize {
    syscall4(SYS_SLEEP_UNTIL, deadline_ns as usize, 0, 0, 0)
}

pub fn clock_info() -> ClockInfo {
    let mut info = ClockInfo::default();
    let _ = syscall4(
        SYS_CLOCK_INFO,
        &mut info as *mut ClockInfo as usize,
        0,
        0,
        0,
    );
    info
}

pub fn vm_mmap(hint: usize, len: usize, prot: u32) -> isize {
    syscall4(SYS_VM_MMAP, hint, len, prot as usize, 0)
}

pub fn vm_unmap(va: usize, len: usize) -> isize {
    syscall4(SYS_VM_UNMAP, va, len, 0, 0)
}

pub fn vm_map_file(
    path: &str,
    va_hint: u64,
    len: u64,
    file_off: u64,
    file_bytes: u64,
    prot: u32,
    flags: u32,
) -> isize {
    let req = VmMapFileReq {
        va_hint,
        len,
        file_off,
        file_bytes,
        prot,
        flags,
    };
    syscall4(
        SYS_VM_MAP_FILE,
        path.as_ptr() as usize,
        path.len(),
        &req as *const VmMapFileReq as usize,
        0,
    )
}

pub fn vm_protect(va: usize, len: usize, prot: u32) -> isize {
    syscall4(SYS_VM_PROTECT, va, len, prot as usize, 0)
}

pub fn vm_dontneed(va: usize, len: usize) -> isize {
    syscall4(SYS_VM_DONTNEED, va, len, 0, 0)
}

pub fn vm_stats() -> [u64; 6] {
    let mut st = VmStatsAbi::default();
    let _ = syscall4(SYS_VM_STATS, &mut st as *mut VmStatsAbi as usize, 0, 0, 0);
    [
        st.total_frames,
        st.free_frames,
        st.mapped_user_pages,
        st.clean_file_pages,
        st.file_faults,
        st.reclaimed_file_pages,
    ]
}

pub fn vm_msync(va: usize, len: usize, flags: u32) -> isize {
    syscall4(SYS_MSYNC, va, len, flags as usize, 0)
}

pub fn open(path: &str, flags: u32, mode: u32) -> isize {
    syscall4(
        SYS_OPEN,
        path.as_ptr() as usize,
        path.len(),
        flags as usize,
        mode as usize,
    )
}

pub fn close(fd: i32) -> isize {
    syscall4(SYS_CLOSE, fd as usize, 0, 0, 0)
}

pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    syscall4(
        SYS_READ,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        0,
    )
}

pub fn write(fd: i32, buf: &[u8]) -> isize {
    syscall4(SYS_WRITE, fd as usize, buf.as_ptr() as usize, buf.len(), 0)
}

pub fn pread(fd: i32, buf: &mut [u8], off: u64) -> isize {
    syscall4(
        SYS_PREAD,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        off as usize,
    )
}

pub fn pwrite(fd: i32, buf: &[u8], off: u64) -> isize {
    syscall4(
        SYS_PWRITE,
        fd as usize,
        buf.as_ptr() as usize,
        buf.len(),
        off as usize,
    )
}

pub fn stat(path: &str, out: &mut FileStat) -> isize {
    syscall4(
        SYS_STAT,
        path.as_ptr() as usize,
        path.len(),
        out as *mut FileStat as usize,
        0,
    )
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
    syscall4(
        SYS_MKDIR,
        path.as_ptr() as usize,
        path.len(),
        mode as usize,
        0,
    )
}

pub fn rmdir(path: &str) -> isize {
    syscall4(SYS_RMDIR, path.as_ptr() as usize, path.len(), 0, 0)
}

pub fn unlink(path: &str) -> isize {
    syscall4(SYS_UNLINK, path.as_ptr() as usize, path.len(), 0, 0)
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
    syscall4(SYS_TRUNCATE, fd as usize, size as usize, 0, 0)
}

pub fn fsync(fd: i32) -> isize {
    syscall4(SYS_FSYNC, fd as usize, 0, 0, 0)
}

pub fn fstat(fd: i32, out: &mut FileStat) -> isize {
    syscall4(SYS_FSTAT, fd as usize, out as *mut FileStat as usize, 0, 0)
}

pub fn statx(path: &str, out: &mut FileStatEx) -> isize {
    syscall4(
        SYS_STATX,
        path.as_ptr() as usize,
        path.len(),
        out as *mut FileStatEx as usize,
        0,
    )
}

pub fn fstatx(fd: i32, out: &mut FileStatEx) -> isize {
    syscall4(
        SYS_FSTATX,
        fd as usize,
        out as *mut FileStatEx as usize,
        0,
        0,
    )
}

pub fn cap_get() -> u64 {
    syscall4(SYS_CAP_GET, 0, 0, 0, 0) as u64
}

pub fn cap_set(mask: u64) -> isize {
    syscall4(SYS_CAP_SET, mask as usize, 0, 0, 0)
}

pub fn lseek(fd: i32, offset: i64, whence: u32) -> isize {
    syscall4(SYS_LSEEK, fd as usize, offset as usize, whence as usize, 0)
}

pub fn dup(fd: i32) -> isize {
    syscall4(SYS_DUP, fd as usize, 0, 0, 0)
}

pub fn dup2(oldfd: i32, newfd: i32) -> isize {
    syscall4(SYS_DUP2, oldfd as usize, newfd as usize, 0, 0)
}

pub fn pipe(fds: &mut [i32; 2]) -> isize {
    syscall4(SYS_PIPE, fds.as_mut_ptr() as usize, 0, 0, 0)
}

pub fn pipe2(fds: &mut [i32; 2], flags: u32) -> isize {
    syscall4(SYS_PIPE, fds.as_mut_ptr() as usize, flags as usize, 0, 0)
}

pub fn poll(fds: &mut [PollFd], timeout_ms: i64) -> isize {
    syscall4(
        SYS_POLL,
        fds.as_mut_ptr() as usize,
        fds.len(),
        timeout_ms as usize,
        0,
    )
}

pub fn fcntl(fd: i32, cmd: u32, arg: u32) -> isize {
    syscall4(SYS_FCNTL, fd as usize, cmd as usize, arg as usize, 0)
}

pub fn flock(fd: i32, op: u32) -> isize {
    syscall4(SYS_FLOCK, fd as usize, op as usize, 0, 0)
}

pub fn fd_path(fd: i32, buf: &mut [u8]) -> isize {
    syscall4(
        SYS_FD_PATH,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        0,
    )
}

pub fn statvfs(out: &mut [u64; 7]) -> isize {
    syscall4(SYS_STATVFS, out.as_mut_ptr() as usize, 0, 0, 0)
}

pub fn getrandom(buf: &mut [u8]) -> isize {
    syscall4(SYS_GETRANDOM, buf.as_mut_ptr() as usize, buf.len(), 0, 0)
}

pub fn spawn_raw(path: &str, spec: &SpawnSpec) -> isize {
    syscall4(
        SYS_SPAWN,
        path.as_ptr() as usize,
        path.len(),
        spec as *const SpawnSpec as usize,
        0,
    )
}

/// Convenience spawn with argv only (inherits env/cwd/fds from parent).
pub fn spawn(path: &str, argv: &[&str]) -> isize {
    let mut refs = [SpawnStrRef::default(); 16];
    let n = argv.len().min(refs.len());
    for i in 0..n {
        refs[i].ptr = argv[i].as_ptr() as u64;
        refs[i].len = argv[i].len() as u32;
    }
    let spec = SpawnSpec {
        argv_ptr: refs.as_ptr() as u64,
        argv_count: n as u32,
        ..SpawnSpec::default()
    };
    spawn_raw(path, &spec)
}

pub fn wait_pid(pid: i64, status: &mut i32, options: u32) -> isize {
    syscall4(
        SYS_WAIT,
        pid as usize,
        status as *mut i32 as usize,
        options as usize,
        0,
    )
}

pub fn wait(status: &mut i32) -> isize {
    wait_pid(-1, status, 0)
}

pub fn kill(pid: u64, sig: u32) -> isize {
    syscall4(SYS_KILL, pid as usize, sig as usize, 0, 0)
}

pub fn getppid() -> u64 {
    syscall4(SYS_GETPPID, 0, 0, 0, 0) as u64
}

#[inline(never)]
extern "C" fn ffff_sigreturn_trampoline() -> ! {
    unsafe {
        core::arch::asm!(
            "addi a0, sp, 16",
            "li a7, {nr}",
            "ecall",
            "unimp",
            nr = const SYS_SIGRETURN,
            options(noreturn)
        );
    }
}

pub fn sigaction(sig: u32, act: &SigAction, old: Option<&mut SigAction>) -> isize {
    let old_ptr = match old {
        Some(o) => o as *mut SigAction as usize,
        None => 0,
    };
    syscall4(
        SYS_SIGACTION,
        sig as usize,
        act as *const SigAction as usize,
        old_ptr,
        0,
    )
}

pub fn signal(sig: u32, handler: u64) -> isize {
    let act = SigAction {
        handler,
        restorer: ffff_sigreturn_trampoline as usize as u64,
        flags: 0,
        mask: 0,
    };
    syscall4(
        SYS_SIGACTION,
        sig as usize,
        &act as *const SigAction as usize,
        0,
        0,
    )
}

pub fn sigprocmask(how: u32, set: u32) -> isize {
    syscall4(SYS_SIGPROCMASK, how as usize, set as usize, 0, 0)
}

pub fn udp_open() -> isize {
    syscall4(SYS_UDP_OPEN, 0, 0, 0, 0)
}

pub fn udp_bind(sock_id: u32, port: u16) -> isize {
    syscall4(SYS_UDP_BIND, sock_id as usize, port as usize, 0, 0)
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
    syscall4(SYS_UDP_CLOSE, sock_id as usize, 0, 0, 0)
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
        let _ = write(1, s.as_bytes());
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
