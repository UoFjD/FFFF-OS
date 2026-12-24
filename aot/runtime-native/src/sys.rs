//! Native FFFF-OS U-mode `ecall` ABI bindings for the M3 AOT Runtime.

#![allow(dead_code)]

use core::arch::asm;

// 1. Task
pub const SYS_EXIT: usize = 1;
pub const SYS_YIELD: usize = 2;
pub const SYS_GETTID: usize = 3;
pub const SYS_GETPID: usize = 4;
pub const SYS_THREAD_CREATE: usize = 5;
pub const SYS_THREAD_JOIN: usize = 6;
pub const SYS_THREAD_EXIT: usize = 7;

// 2. Sync / Time
pub const SYS_PARK: usize = 16;
pub const SYS_WAKE: usize = 17;
pub const SYS_SLEEP_UNTIL: usize = 18;
pub const SYS_CLOCK_INFO: usize = 19;

// 3. VM
pub const SYS_VM_MMAP: usize = 32;
pub const SYS_VM_UNMAP: usize = 33;
pub const SYS_VM_MAP_FILE: usize = 34;
pub const SYS_VM_PROTECT: usize = 35;
pub const SYS_VM_DONTNEED: usize = 36;
pub const SYS_VM_STATS: usize = 37;

// 4. VFS (/rw Overlay)
pub const SYS_OPEN: usize = 48;
pub const SYS_CLOSE: usize = 49;
pub const SYS_READ: usize = 50;
pub const SYS_WRITE: usize = 51;
pub const SYS_PREAD: usize = 52;
pub const SYS_PWRITE: usize = 53;
pub const SYS_STAT: usize = 54;
pub const SYS_READDIR: usize = 55;
pub const SYS_MKDIR: usize = 56;
pub const SYS_RMDIR: usize = 57;
pub const SYS_UNLINK: usize = 58;
pub const SYS_RENAME: usize = 59;
pub const SYS_TRUNCATE: usize = 60;
pub const SYS_FSYNC: usize = 61;
pub const SYS_FSTAT: usize = 62;
pub const SYS_LSEEK: usize = 63;

// 4b. Networking UDP
pub const SYS_UDP_OPEN: usize = 64;
pub const SYS_UDP_BIND: usize = 65;
pub const SYS_UDP_SENDTO: usize = 66;
pub const SYS_UDP_RECVFROM: usize = 67;
pub const SYS_UDP_CLOSE: usize = 68;
pub const SYS_UDP_GETSOCKNAME: usize = 69;
pub const SYS_UDP_POLL: usize = 70;

// 4c. Extended VFS
pub const SYS_FLOCK: usize = 75;
pub const SYS_STATVFS: usize = 76;
pub const SYS_FD_PATH: usize = 77;

// 5. Control
pub const SYS_CONSOLE_WRITE: usize = 80;
pub const SYS_CONSOLE_READ: usize = 81;
pub const SYS_GETRANDOM: usize = 82;

pub const PROT_READ: u32 = 1 << 0;
pub const PROT_WRITE: u32 = 1 << 1;
pub const PROT_EXEC: u32 = 1 << 2;
pub const MAP_FILE_PRIVATE: u32 = 1 << 0;

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 1 << 4;
pub const O_TRUNC: u32 = 1 << 5;
pub const O_APPEND: u32 = 1 << 6;
pub const O_EXCL: u32 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ClockInfo {
    pub mtime_hz: u64,
    pub boot_unix_sec: u64,
    pub monotonic_ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VmMapFileReq {
    pub va_hint: u64,
    pub len: u64,
    pub file_off: u64,
    pub file_bytes: u64,
    pub prot: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VmStats {
    pub total_frames: u64,
    pub free_frames: u64,
    pub mapped_user_pages: u64,
    pub clean_file_pages: u64,
    pub file_faults: u64,
    pub reclaimed_file_pages: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct OsFileStat {
    pub file_id: u64,
    pub size: u64,
    pub mode: u32,
    pub kind: u8,
    pub _pad: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsDirEntry {
    pub size: u64,
    pub kind: u8,
    pub name_len: u8,
    pub _pad: [u8; 6],
    pub name: [u8; 112],
}

impl Default for OsDirEntry {
    fn default() -> Self {
        Self {
            size: 0,
            kind: 0,
            name_len: 0,
            _pad: [0; 6],
            name: [0; 112],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct OsStatVfs {
    pub bsize: u64,
    pub frsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UdpPeer {
    pub ip: [u8; 4],
    pub port: u16,
    pub _pad: u16,
}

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
pub fn sys_exit(code: i32) -> ! {
    syscall5(SYS_EXIT, code as usize, 0, 0, 0, 0);
    loop {
        unsafe { asm!("ebreak") }
    }
}

#[inline(always)]
pub fn sys_thread_exit(code: i32) -> ! {
    syscall5(SYS_THREAD_EXIT, code as usize, 0, 0, 0, 0);
    loop {
        unsafe { asm!("ebreak") }
    }
}

#[inline(always)]
pub fn sys_yield() {
    syscall5(SYS_YIELD, 0, 0, 0, 0, 0);
}

#[inline(always)]
pub fn sys_gettid() -> u64 {
    syscall5(SYS_GETTID, 0, 0, 0, 0, 0) as u64
}

#[inline(always)]
pub fn sys_getpid() -> u64 {
    syscall5(SYS_GETPID, 0, 0, 0, 0, 0) as u64
}

#[inline(always)]
pub fn sys_thread_create(entry: usize, arg: usize) -> isize {
    syscall5(SYS_THREAD_CREATE, entry, arg, 0, 0, 0)
}

#[inline(always)]
pub fn sys_thread_join(tid: u64, code_out: *mut i32) -> isize {
    syscall5(SYS_THREAD_JOIN, tid as usize, code_out as usize, 0, 0, 0)
}

#[inline(always)]
pub fn sys_park(uaddr: *const u32, expected: u32, deadline_ns: u64) -> isize {
    syscall5(
        SYS_PARK,
        uaddr as usize,
        expected as usize,
        deadline_ns as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_wake(uaddr: *const u32, max_count: u32) -> isize {
    syscall5(SYS_WAKE, uaddr as usize, max_count as usize, 0, 0, 0)
}

#[inline(always)]
pub fn sys_sleep_until(deadline_ns: u64) {
    syscall5(SYS_SLEEP_UNTIL, deadline_ns as usize, 0, 0, 0, 0);
}

#[inline(always)]
pub fn sys_clock_info() -> ClockInfo {
    let mut info = ClockInfo::default();
    syscall5(
        SYS_CLOCK_INFO,
        &mut info as *mut ClockInfo as usize,
        0,
        0,
        0,
        0,
    );
    info
}

#[inline(always)]
pub fn sys_vm_mmap(hint: u64, len: usize, prot: u32) -> isize {
    syscall5(SYS_VM_MMAP, hint as usize, len, prot as usize, 0, 0)
}

#[inline(always)]
pub fn sys_vm_unmap(va: u64, len: usize) -> isize {
    syscall5(SYS_VM_UNMAP, va as usize, len, 0, 0, 0)
}

#[inline(always)]
pub fn sys_vm_map_file(path: &str, req: &VmMapFileReq) -> isize {
    syscall5(
        SYS_VM_MAP_FILE,
        path.as_ptr() as usize,
        path.len(),
        req as *const VmMapFileReq as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_vm_protect(va: u64, len: usize, prot: u32) -> isize {
    syscall5(SYS_VM_PROTECT, va as usize, len, prot as usize, 0, 0)
}

#[inline(always)]
pub fn sys_vm_dontneed(va: u64, len: usize) -> isize {
    syscall5(SYS_VM_DONTNEED, va as usize, len, 0, 0, 0)
}

#[inline(always)]
pub fn sys_vm_stats() -> VmStats {
    let mut st = VmStats::default();
    syscall5(SYS_VM_STATS, &mut st as *mut VmStats as usize, 0, 0, 0, 0);
    st
}

#[inline(always)]
pub fn sys_open(path: &str, flags: u32, mode: u32) -> isize {
    syscall5(
        SYS_OPEN,
        path.as_ptr() as usize,
        path.len(),
        flags as usize,
        mode as usize,
        0,
    )
}

#[inline(always)]
pub fn sys_close(fd: i32) -> isize {
    syscall5(SYS_CLOSE, fd as usize, 0, 0, 0, 0)
}

#[inline(always)]
pub fn sys_read(fd: i32, buf: &mut [u8]) -> isize {
    syscall5(
        SYS_READ,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_write(fd: i32, buf: &[u8]) -> isize {
    syscall5(
        SYS_WRITE,
        fd as usize,
        buf.as_ptr() as usize,
        buf.len(),
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_pread(fd: i32, buf: &mut [u8], offset: u64) -> isize {
    syscall5(
        SYS_PREAD,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        offset as usize,
        0,
    )
}

#[inline(always)]
pub fn sys_pwrite(fd: i32, buf: &[u8], offset: u64) -> isize {
    syscall5(
        SYS_PWRITE,
        fd as usize,
        buf.as_ptr() as usize,
        buf.len(),
        offset as usize,
        0,
    )
}

#[inline(always)]
pub fn sys_stat(path: &str, st: &mut OsFileStat) -> isize {
    syscall5(
        SYS_STAT,
        path.as_ptr() as usize,
        path.len(),
        st as *mut OsFileStat as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_fstat(fd: i32, st: &mut OsFileStat) -> isize {
    syscall5(
        SYS_FSTAT,
        fd as usize,
        st as *mut OsFileStat as usize,
        0,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_lseek(fd: i32, offset: i64, whence: u32) -> isize {
    syscall5(
        SYS_LSEEK,
        fd as usize,
        offset as usize,
        whence as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_readdir(path: &str, idx: usize, ent: &mut OsDirEntry) -> isize {
    syscall5(
        SYS_READDIR,
        path.as_ptr() as usize,
        path.len(),
        idx,
        ent as *mut OsDirEntry as usize,
        0,
    )
}

#[inline(always)]
pub fn sys_mkdir(path: &str, mode: u32) -> isize {
    syscall5(
        SYS_MKDIR,
        path.as_ptr() as usize,
        path.len(),
        mode as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_rmdir(path: &str) -> isize {
    syscall5(SYS_RMDIR, path.as_ptr() as usize, path.len(), 0, 0, 0)
}

#[inline(always)]
pub fn sys_unlink(path: &str) -> isize {
    syscall5(SYS_UNLINK, path.as_ptr() as usize, path.len(), 0, 0, 0)
}

#[inline(always)]
pub fn sys_rename(src: &str, dst: &str) -> isize {
    syscall5(
        SYS_RENAME,
        src.as_ptr() as usize,
        src.len(),
        dst.as_ptr() as usize,
        dst.len(),
        0,
    )
}

#[inline(always)]
pub fn sys_truncate(fd: i32, size: u64) -> isize {
    syscall5(SYS_TRUNCATE, fd as usize, size as usize, 0, 0, 0)
}

#[inline(always)]
pub fn sys_fsync(fd: i32) -> isize {
    syscall5(SYS_FSYNC, fd as usize, 0, 0, 0, 0)
}

#[inline(always)]
pub fn sys_flock(fd: i32, op: u32) -> isize {
    syscall5(SYS_FLOCK, fd as usize, op as usize, 0, 0, 0)
}

#[inline(always)]
pub fn sys_statvfs(st: &mut OsStatVfs) -> isize {
    syscall5(SYS_STATVFS, st as *mut OsStatVfs as usize, 0, 0, 0, 0)
}

#[inline(always)]
pub fn sys_fd_path(fd: i32, buf: &mut [u8]) -> isize {
    syscall5(
        SYS_FD_PATH,
        fd as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_udp_open() -> isize {
    syscall5(SYS_UDP_OPEN, 0, 0, 0, 0, 0)
}

#[inline(always)]
pub fn sys_udp_bind(sock: u32, port: u16) -> isize {
    syscall5(SYS_UDP_BIND, sock as usize, port as usize, 0, 0, 0)
}

#[inline(always)]
pub fn sys_udp_sendto(sock: u32, ip_be: u32, port: u16, buf: &[u8]) -> isize {
    syscall5(
        SYS_UDP_SENDTO,
        sock as usize,
        ip_be as usize,
        port as usize,
        buf.as_ptr() as usize,
        buf.len(),
    )
}

#[inline(always)]
pub fn sys_udp_recvfrom(sock: u32, buf: &mut [u8], timeout_ms: u64, peer: *mut UdpPeer) -> isize {
    syscall5(
        SYS_UDP_RECVFROM,
        sock as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        timeout_ms as usize,
        peer as usize,
    )
}

#[inline(always)]
pub fn sys_udp_close(sock: u32) -> isize {
    syscall5(SYS_UDP_CLOSE, sock as usize, 0, 0, 0, 0)
}

#[inline(always)]
pub fn sys_udp_getsockname(sock: u32, peer: &mut UdpPeer) -> isize {
    syscall5(
        SYS_UDP_GETSOCKNAME,
        sock as usize,
        peer as *mut UdpPeer as usize,
        0,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_udp_poll(socks: &[u32], timeout_ms: u64) -> isize {
    syscall5(
        SYS_UDP_POLL,
        socks.as_ptr() as usize,
        socks.len(),
        timeout_ms as usize,
        0,
        0,
    )
}

#[inline(always)]
pub fn sys_console_write(buf: &[u8]) -> isize {
    if buf.is_empty() {
        return 0;
    }
    let mut off = 0;
    while off < buf.len() {
        let chunk = (buf.len() - off).min(4096);
        let r = syscall5(
            SYS_CONSOLE_WRITE,
            unsafe { buf.as_ptr().add(off) } as usize,
            chunk,
            0,
            0,
            0,
        );
        if r <= 0 {
            return r;
        }
        off += r as usize;
    }
    off as isize
}

#[inline(always)]
pub fn sys_getrandom(buf: &mut [u8]) -> isize {
    let mut off = 0;
    while off < buf.len() {
        let chunk = (buf.len() - off).min(4096);
        let r = syscall5(
            SYS_GETRANDOM,
            unsafe { buf.as_mut_ptr().add(off) } as usize,
            chunk,
            0,
            0,
            0,
        );
        if r < 0 {
            return r;
        }
        off += r as usize;
    }
    off as isize
}

pub struct ConsoleWriter;

impl core::fmt::Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        sys_console_write(s.as_bytes());
        Ok(())
    }
}

#[macro_export]
macro_rules! rprint {
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = write!($crate::sys::ConsoleWriter, $($arg)*);
    }};
}

#[macro_export]
macro_rules! rprintln {
    () => { $crate::rprint!("\n"); };
    ($($arg:tt)*) => {{
        use core::fmt::Write;
        let _ = writeln!($crate::sys::ConsoleWriter, $($arg)*);
    }};
}
