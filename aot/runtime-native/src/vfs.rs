//! POSIX FD, in-process pipe/socketpair, buffered `FILE*` stdio, directory streaming,
//! and `/rw` Overlay VFS adaptation for Factorio 2.1.24.

#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::abi::{
    LinuxDirent, LinuxStat, LinuxStatVfs, EAGAIN, EBADF, EINVAL, ENOENT, ENOMEM, ENOTDIR, ESPIPE,
};
use crate::allocator::{alloc_aligned, free_ptr};
use crate::strings::{aot_memcpy, aot_strlen};
use crate::sync::set_errno;
use crate::sys::{
    sys_close, sys_console_write, sys_fd_path, sys_flock, sys_fstat, sys_fsync, sys_lseek,
    sys_mkdir, sys_open, sys_pread, sys_read, sys_readdir, sys_rename, sys_rmdir, sys_stat,
    sys_statvfs, sys_truncate, sys_unlink, sys_write, sys_yield, OsDirEntry, OsFileStat, OsStatVfs,
    O_APPEND, O_CREAT, O_EXCL, O_RDWR, O_TRUNC,
};

pub const FD_UDP_BASE: i32 = 1_000_000;
pub const FD_UDP_LIMIT: i32 = 1_000_512;
pub const FD_PIPE_BASE: i32 = 1_001_000;
pub const FD_PIPE_LIMIT: i32 = 1_001_256;

const AT_FDCWD: i32 = -100;

// ---------------------------------------------------------------------------
// Spinlock helper
// ---------------------------------------------------------------------------

struct Lock(AtomicBool);
impl Lock {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }
    fn lock(&self) {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            sys_yield();
        }
    }
    fn unlock(&self) {
        self.0.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// CWD & path normalization
// ---------------------------------------------------------------------------

static CWD_LOCK: Lock = Lock::new();
static mut CWD_BUF: [u8; 256] = {
    let mut b = [0u8; 256];
    b[0] = b'/';
    b[1] = b'r';
    b[2] = b'w';
    b
};
static mut CWD_LEN: usize = 3;

pub fn get_cwd_string() -> String {
    CWD_LOCK.lock();
    let s = unsafe { String::from(core::str::from_utf8_unchecked(&CWD_BUF[..CWD_LEN])) };
    CWD_LOCK.unlock();
    s
}

pub unsafe fn cstr_to_str<'a>(p: *const u8) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    let len = aot_strlen(p);
    core::str::from_utf8(core::slice::from_raw_parts(p, len)).ok()
}

pub fn normalize_path(base: &str, raw: &str) -> String {
    let combined = if raw.starts_with('/') {
        String::from(raw)
    } else if base.ends_with('/') {
        alloc::format!("{}{}", base, raw)
    } else {
        alloc::format!("{}/{}", base, raw)
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    let mut out = String::from("/");
    for (i, s) in parts.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(s);
    }
    out
}

pub fn resolve_guest_path(dirfd: i32, raw: &str) -> Result<String, i32> {
    if raw.starts_with('/') {
        let norm = normalize_path("/", raw);
        // Map common Linux temp/config/proc paths gracefully if accessed.
        if norm == "/tmp" || norm.starts_with("/tmp/") {
            let suffix = &norm[4..];
            return Ok(alloc::format!("/rw/tmp{}", suffix));
        }
        return Ok(norm);
    }
    let base = if dirfd == AT_FDCWD {
        get_cwd_string()
    } else {
        let mut buf = [0u8; 512];
        let n = sys_fd_path(dirfd, &mut buf);
        if n < 0 {
            return Err((-n) as i32);
        }
        String::from(core::str::from_utf8(&buf[..n as usize]).unwrap_or("/rw"))
    };
    Ok(normalize_path(&base, raw))
}

/// Translate AArch64 Linux `O_*` flags into platform-independent FFFF-OS open flags.
pub fn translate_aarch64_open_flags(arm_flags: i32) -> u32 {
    let mut out = (arm_flags & 3) as u32; // O_RDONLY=0, O_WRONLY=1, O_RDWR=2
    if (arm_flags & 0o100) != 0 {
        out |= O_CREAT;
    }
    if (arm_flags & 0o200) != 0 {
        out |= O_EXCL;
    }
    if (arm_flags & 0o1000) != 0 {
        out |= O_TRUNC;
    }
    if (arm_flags & 0o2000) != 0 {
        out |= O_APPEND;
    }
    out
}

fn fill_linux_stat(st: &OsFileStat, out: &mut LinuxStat) {
    *out = LinuxStat::default();
    out.st_dev = 1;
    out.st_ino = st.file_id.max(1);
    let type_bits: u32 = if st.kind == 2 { 0o040000 } else { 0o100000 };
    let perm = if st.mode == 0 {
        if st.kind == 2 {
            0o755
        } else {
            0o644
        }
    } else {
        st.mode & 0o7777
    };
    out.st_mode = type_bits | perm;
    out.st_nlink = if st.kind == 2 { 2 } else { 1 };
    out.st_size = st.size as i64;
    out.st_blksize = 4096;
    out.st_blocks = ((st.size + 511) / 512) as i64;
    let now_sec = (crate::time::now_realtime_ns() / 1_000_000_000) as i64;
    out.st_atim.tv_sec = now_sec;
    out.st_mtim.tv_sec = now_sec;
    out.st_ctim.tv_sec = now_sec;
}

// ---------------------------------------------------------------------------
// In-process Pipe / Socketpair FDs (FD_PIPE_BASE .. FD_PIPE_LIMIT)
// ---------------------------------------------------------------------------

struct PipeBuf {
    data: VecDeque<u8>,
    closed_ends: u8,
    seq: AtomicU32,
}

struct PipeSlot {
    rx: *mut PipeBuf,
    tx: *mut PipeBuf,
    nonblock: bool,
}

static PIPE_LOCK: Lock = Lock::new();
static mut PIPE_SLOTS: [Option<PipeSlot>; 256] = [const { None }; 256];

pub fn create_pipe_pair(bidirectional: bool, nonblock: bool) -> Result<(i32, i32), i32> {
    PIPE_LOCK.lock();
    unsafe {
        let mut idx0 = None;
        let mut idx1 = None;
        for i in 0..256 {
            if PIPE_SLOTS[i].is_none() {
                if idx0.is_none() {
                    idx0 = Some(i);
                } else {
                    idx1 = Some(i);
                    break;
                }
            }
        }
        let (Some(i0), Some(i1)) = (idx0, idx1) else {
            PIPE_LOCK.unlock();
            return Err(ENOMEM);
        };
        let b0 = Box::into_raw(Box::new(PipeBuf {
            data: VecDeque::with_capacity(256),
            closed_ends: 0,
            seq: AtomicU32::new(0),
        }));
        let b1 = if bidirectional {
            Box::into_raw(Box::new(PipeBuf {
                data: VecDeque::with_capacity(256),
                closed_ends: 0,
                seq: AtomicU32::new(0),
            }))
        } else {
            ptr::null_mut()
        };
        if bidirectional {
            PIPE_SLOTS[i0] = Some(PipeSlot {
                rx: b0,
                tx: b1,
                nonblock,
            });
            PIPE_SLOTS[i1] = Some(PipeSlot {
                rx: b1,
                tx: b0,
                nonblock,
            });
        } else {
            PIPE_SLOTS[i0] = Some(PipeSlot {
                rx: b0,
                tx: ptr::null_mut(),
                nonblock,
            });
            PIPE_SLOTS[i1] = Some(PipeSlot {
                rx: ptr::null_mut(),
                tx: b0,
                nonblock,
            });
        }
        PIPE_LOCK.unlock();
        Ok((FD_PIPE_BASE + i0 as i32, FD_PIPE_BASE + i1 as i32))
    }
}

pub fn pipe_is_readable(fd: i32) -> bool {
    if fd < FD_PIPE_BASE || fd >= FD_PIPE_LIMIT {
        return false;
    }
    PIPE_LOCK.lock();
    let ready = unsafe {
        if let Some(ref s) = PIPE_SLOTS[(fd - FD_PIPE_BASE) as usize] {
            !s.rx.is_null() && (!(*s.rx).data.is_empty() || (*s.rx).closed_ends > 0)
        } else {
            false
        }
    };
    PIPE_LOCK.unlock();
    ready
}

pub fn pipe_set_nonblock(fd: i32, nb: bool) {
    if fd < FD_PIPE_BASE || fd >= FD_PIPE_LIMIT {
        return;
    }
    PIPE_LOCK.lock();
    unsafe {
        if let Some(ref mut s) = PIPE_SLOTS[(fd - FD_PIPE_BASE) as usize] {
            s.nonblock = nb;
        }
    }
    PIPE_LOCK.unlock();
}

fn pipe_read(fd: i32, buf: &mut [u8]) -> isize {
    let idx = (fd - FD_PIPE_BASE) as usize;
    loop {
        PIPE_LOCK.lock();
        unsafe {
            let Some(ref s) = PIPE_SLOTS[idx] else {
                PIPE_LOCK.unlock();
                set_errno(EBADF);
                return -1;
            };
            if s.rx.is_null() {
                PIPE_LOCK.unlock();
                set_errno(EBADF);
                return -1;
            }
            let p = &mut *s.rx;
            if !p.data.is_empty() {
                let mut n = 0;
                while n < buf.len() {
                    if let Some(b) = p.data.pop_front() {
                        buf[n] = b;
                        n += 1;
                    } else {
                        break;
                    }
                }
                PIPE_LOCK.unlock();
                return n as isize;
            }
            if p.closed_ends > 0 {
                PIPE_LOCK.unlock();
                return 0;
            }
            if s.nonblock {
                PIPE_LOCK.unlock();
                set_errno(EAGAIN);
                return -1;
            }
            PIPE_LOCK.unlock();
        }
        sys_yield();
    }
}

fn pipe_write(fd: i32, buf: &[u8]) -> isize {
    let idx = (fd - FD_PIPE_BASE) as usize;
    PIPE_LOCK.lock();
    unsafe {
        let Some(ref s) = PIPE_SLOTS[idx] else {
            PIPE_LOCK.unlock();
            set_errno(EBADF);
            return -1;
        };
        if s.tx.is_null() {
            PIPE_LOCK.unlock();
            set_errno(EBADF);
            return -1;
        }
        let p = &mut *s.tx;
        for &b in buf {
            p.data.push_back(b);
        }
        p.seq.fetch_add(1, Ordering::Release);
        PIPE_LOCK.unlock();
    }
    buf.len() as isize
}

fn pipe_close(fd: i32) -> i32 {
    let idx = (fd - FD_PIPE_BASE) as usize;
    PIPE_LOCK.lock();
    unsafe {
        if let Some(s) = PIPE_SLOTS[idx].take() {
            for ptr_buf in [s.rx, s.tx] {
                if !ptr_buf.is_null() {
                    (*ptr_buf).closed_ends += 1;
                    if (*ptr_buf).closed_ends >= 2 {
                        drop(Box::from_raw(ptr_buf));
                    }
                }
            }
        }
    }
    PIPE_LOCK.unlock();
    0
}

// ---------------------------------------------------------------------------
// Low-level POSIX FD functions
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn openat(dirfd: i32, pathname: *const u8, flags: i32, mode: u32) -> i32 {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(dirfd, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    // /dev/null and /dev/urandom handled cleanly
    if path == "/dev/null" {
        return 2; // benign sink fd
    }
    if path == "/dev/urandom" || path == "/dev/random" {
        return -1; // guest falls back or uses getentropy
    }
    let os_flags = translate_aarch64_open_flags(flags);
    let eff_mode = if (os_flags & crate::sys::O_CREAT) != 0 {
        (mode & 0o777) | 0o600
    } else {
        0o644
    };
    let r = sys_open(&path, os_flags, eff_mode);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        r as i32
    }
}

#[no_mangle]
pub unsafe extern "C" fn open(pathname: *const u8, flags: i32, mode: u32) -> i32 {
    openat(AT_FDCWD, pathname, flags, mode)
}

#[no_mangle]
pub extern "C" fn close(fd: i32) -> i32 {
    if fd >= FD_UDP_BASE && fd < FD_UDP_LIMIT {
        return crate::net::close_udp_fd(fd);
    }
    if fd >= FD_PIPE_BASE && fd < FD_PIPE_LIMIT {
        return pipe_close(fd);
    }
    if fd <= 2 {
        return 0;
    }
    let r = sys_close(fd);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn read(fd: i32, buf: *mut u8, count: usize) -> isize {
    if count == 0 {
        return 0;
    }
    let slice = core::slice::from_raw_parts_mut(buf, count);
    if fd >= FD_PIPE_BASE && fd < FD_PIPE_LIMIT {
        return pipe_read(fd, slice);
    }
    if fd >= FD_UDP_BASE && fd < FD_UDP_LIMIT {
        return crate::net::recv(fd, buf, count, 0);
    }
    let mut done = 0usize;
    while done < count {
        let chunk = (count - done).min(65536);
        let r = sys_read(fd, &mut slice[done..done + chunk]);
        if r < 0 {
            if done > 0 {
                return done as isize;
            }
            set_errno((-r) as i32);
            return -1;
        }
        if r == 0 {
            break;
        }
        done += r as usize;
        if (r as usize) < chunk {
            break;
        }
    }
    done as isize
}

#[no_mangle]
pub unsafe extern "C" fn write(fd: i32, buf: *const u8, count: usize) -> isize {
    if count == 0 {
        return 0;
    }
    let slice = core::slice::from_raw_parts(buf, count);
    if fd >= FD_PIPE_BASE && fd < FD_PIPE_LIMIT {
        return pipe_write(fd, slice);
    }
    if fd >= FD_UDP_BASE && fd < FD_UDP_LIMIT {
        return crate::net::send(fd, buf, count, 0);
    }
    if fd == 1 || fd == 2 {
        sys_console_write(slice);
        return count as isize;
    }
    let mut done = 0usize;
    while done < count {
        let chunk = (count - done).min(65536);
        let r = sys_write(fd, &slice[done..done + chunk]);
        if r < 0 {
            if done > 0 {
                return done as isize;
            }
            set_errno((-r) as i32);
            return -1;
        }
        done += r as usize;
    }
    done as isize
}

#[repr(C)]
pub struct IoVec {
    pub iov_base: *const u8,
    pub iov_len: usize,
}

#[no_mangle]
pub unsafe extern "C" fn writev(fd: i32, iov: *const IoVec, iovcnt: i32) -> isize {
    let mut total = 0isize;
    for i in 0..iovcnt.max(0) as usize {
        let v = &*iov.add(i);
        if v.iov_len > 0 {
            let r = write(fd, v.iov_base, v.iov_len);
            if r < 0 {
                return if total > 0 { total } else { -1 };
            }
            total += r;
        }
    }
    total
}

#[no_mangle]
pub extern "C" fn lseek(fd: i32, offset: i64, whence: i32) -> i64 {
    if fd >= FD_UDP_BASE {
        set_errno(ESPIPE);
        return -1;
    }
    let r = sys_lseek(fd, offset, whence as u32);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        r as i64
    }
}

#[no_mangle]
pub extern "C" fn ftruncate(fd: i32, length: i64) -> i32 {
    if length < 0 {
        set_errno(EINVAL);
        return -1;
    }
    let r = sys_truncate(fd, length as u64);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn truncate(path: *const u8, length: i64) -> i32 {
    let fd = open(path, 2, 0o644);
    if fd < 0 {
        return -1;
    }
    let r = ftruncate(fd, length);
    close(fd);
    r
}

#[no_mangle]
pub extern "C" fn fdatasync(fd: i32) -> i32 {
    let r = sys_fsync(fd);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn stat(pathname: *const u8, statbuf: *mut LinuxStat) -> i32 {
    if statbuf.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let mut ost = OsFileStat::default();
    let r = sys_stat(&path, &mut ost);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        fill_linux_stat(&ost, &mut *statbuf);
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn lstat(pathname: *const u8, statbuf: *mut LinuxStat) -> i32 {
    stat(pathname, statbuf)
}

#[no_mangle]
pub unsafe extern "C" fn fstat(fd: i32, statbuf: *mut LinuxStat) -> i32 {
    if statbuf.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let mut ost = OsFileStat::default();
    let r = sys_fstat(fd, &mut ost);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        fill_linux_stat(&ost, &mut *statbuf);
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn access(pathname: *const u8, _mode: i32) -> i32 {
    let mut st = LinuxStat::default();
    stat(pathname, &mut st)
}

#[no_mangle]
pub unsafe extern "C" fn mkdir(pathname: *const u8, mode: u32) -> i32 {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let r = sys_mkdir(&path, if mode == 0 { 0o755 } else { mode & 0o777 });
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn unlink(pathname: *const u8) -> i32 {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let r = sys_unlink(&path);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn unlinkat(dirfd: i32, pathname: *const u8, flags: i32) -> i32 {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(dirfd, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let r = if (flags & 0x200) != 0 {
        sys_rmdir(&path)
    } else {
        sys_unlink(&path)
    };
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn remove(pathname: *const u8) -> i32 {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let mut ost = OsFileStat::default();
    if sys_stat(&path, &mut ost) < 0 {
        set_errno(ENOENT);
        return -1;
    }
    let r = if ost.kind == 2 {
        sys_rmdir(&path)
    } else {
        sys_unlink(&path)
    };
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn rename(oldp: *const u8, newp: *const u8) -> i32 {
    let (Some(o), Some(n)) = (cstr_to_str(oldp), cstr_to_str(newp)) else {
        set_errno(EINVAL);
        return -1;
    };
    let (Ok(op), Ok(np)) = (
        resolve_guest_path(AT_FDCWD, o),
        resolve_guest_path(AT_FDCWD, n),
    ) else {
        set_errno(EINVAL);
        return -1;
    };
    let r = sys_rename(&op, &np);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn realpath(path: *const u8, resolved: *mut u8) -> *mut u8 {
    let Some(raw) = cstr_to_str(path) else {
        set_errno(EINVAL);
        return ptr::null_mut();
    };
    let norm = if raw == "/proc/self/exe" {
        String::from("/rw/factorio/bin/arm64/factorio")
    } else {
        match resolve_guest_path(AT_FDCWD, raw) {
            Ok(p) => p,
            Err(e) => {
                set_errno(e);
                return ptr::null_mut();
            }
        }
    };
    let mut ost = OsFileStat::default();
    if sys_stat(&norm, &mut ost) < 0 {
        set_errno(ENOENT);
        return ptr::null_mut();
    }
    let bytes = norm.as_bytes();
    let dst = if resolved.is_null() {
        alloc_aligned(bytes.len() + 1, 16)
    } else {
        resolved
    };
    if dst.is_null() {
        set_errno(ENOMEM);
        return ptr::null_mut();
    }
    aot_memcpy(dst, bytes.as_ptr(), bytes.len());
    *dst.add(bytes.len()) = 0;
    dst
}

#[no_mangle]
pub unsafe extern "C" fn readlink(pathname: *const u8, buf: *mut u8, bufsiz: usize) -> isize {
    let Some(raw) = cstr_to_str(pathname) else {
        set_errno(EINVAL);
        return -1;
    };
    if raw == "/proc/self/exe" {
        let target = b"/rw/factorio/bin/arm64/factorio";
        let n = target.len().min(bufsiz);
        aot_memcpy(buf, target.as_ptr(), n);
        return n as isize;
    }
    // No symlinks in /rw Overlay -> EINVAL per POSIX for non-symlinks
    set_errno(EINVAL);
    -1
}

#[no_mangle]
pub unsafe extern "C" fn getcwd(buf: *mut u8, size: usize) -> *mut u8 {
    let cwd = get_cwd_string();
    let bytes = cwd.as_bytes();
    if buf.is_null() {
        let p = alloc_aligned(bytes.len() + 1, 16);
        if p.is_null() {
            set_errno(ENOMEM);
            return ptr::null_mut();
        }
        aot_memcpy(p, bytes.as_ptr(), bytes.len());
        *p.add(bytes.len()) = 0;
        return p;
    }
    if size < bytes.len() + 1 {
        set_errno(crate::abi::ERANGE);
        return ptr::null_mut();
    }
    aot_memcpy(buf, bytes.as_ptr(), bytes.len());
    *buf.add(bytes.len()) = 0;
    buf
}

#[no_mangle]
pub unsafe extern "C" fn chdir(path: *const u8) -> i32 {
    let Some(raw) = cstr_to_str(path) else {
        set_errno(EINVAL);
        return -1;
    };
    let norm = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let mut ost = OsFileStat::default();
    if sys_stat(&norm, &mut ost) < 0 {
        set_errno(ENOENT);
        return -1;
    }
    if ost.kind != 2 {
        set_errno(ENOTDIR);
        return -1;
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 256 {
        set_errno(EINVAL);
        return -1;
    }
    CWD_LOCK.lock();
    CWD_BUF[..bytes.len()].copy_from_slice(bytes);
    CWD_LEN = bytes.len();
    CWD_LOCK.unlock();
    0
}

#[no_mangle]
pub unsafe extern "C" fn dirname(path: *mut u8) -> *mut u8 {
    static DOT: &[u8] = b".\0";
    static SLASH: &[u8] = b"/\0";
    if path.is_null() || *path == 0 {
        return DOT.as_ptr() as *mut u8;
    }
    let mut len = aot_strlen(path);
    while len > 1 && *path.add(len - 1) == b'/' {
        len -= 1;
    }
    while len > 0 && *path.add(len - 1) != b'/' {
        len -= 1;
    }
    while len > 1 && *path.add(len - 1) == b'/' {
        len -= 1;
    }
    if len == 0 {
        return DOT.as_ptr() as *mut u8;
    }
    if len == 1 && *path == b'/' {
        return SLASH.as_ptr() as *mut u8;
    }
    *path.add(len) = 0;
    path
}

#[no_mangle]
pub unsafe extern "C" fn __xpg_basename(path: *mut u8) -> *mut u8 {
    static DOT: &[u8] = b".\0";
    static SLASH: &[u8] = b"/\0";
    if path.is_null() || *path == 0 {
        return DOT.as_ptr() as *mut u8;
    }
    let mut len = aot_strlen(path);
    while len > 1 && *path.add(len - 1) == b'/' {
        *path.add(len - 1) = 0;
        len -= 1;
    }
    if len == 1 && *path == b'/' {
        return SLASH.as_ptr() as *mut u8;
    }
    let mut i = len;
    while i > 0 && *path.add(i - 1) != b'/' {
        i -= 1;
    }
    path.add(i)
}

#[no_mangle]
pub unsafe extern "C" fn sendfile(
    out_fd: i32,
    in_fd: i32,
    offset: *mut i64,
    count: usize,
) -> isize {
    let mut total = 0usize;
    let mut buf = vec![0u8; count.min(32768).max(1)];
    while total < count {
        let want = (count - total).min(buf.len());
        let n = if !offset.is_null() {
            let r = sys_pread(in_fd, &mut buf[..want], *offset as u64);
            if r > 0 {
                *offset += r as i64;
            }
            r
        } else {
            sys_read(in_fd, &mut buf[..want])
        };
        if n < 0 {
            if total > 0 {
                return total as isize;
            }
            set_errno((-n) as i32);
            return -1;
        }
        if n == 0 {
            break;
        }
        let w = write(out_fd, buf.as_ptr(), n as usize);
        if w < 0 {
            return if total > 0 { total as isize } else { -1 };
        }
        total += w as usize;
    }
    total as isize
}

#[no_mangle]
pub extern "C" fn flock(fd: i32, op: i32) -> i32 {
    let r = sys_flock(fd, op as u32);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn statvfs(_path: *const u8, out: *mut LinuxStatVfs) -> i32 {
    if out.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let mut os = OsStatVfs::default();
    let _ = sys_statvfs(&mut os);
    *out = LinuxStatVfs {
        f_bsize: os.bsize,
        f_frsize: os.frsize,
        f_blocks: os.blocks,
        f_bfree: os.bfree,
        f_bavail: os.bavail,
        f_files: os.files,
        f_ffree: os.ffree,
        f_favail: os.ffree,
        f_fsid: 0x4646_4646,
        f_flag: 0,
        f_namemax: 255,
        __f_spare: [0; 6],
    };
    0
}

#[no_mangle]
pub extern "C" fn chmod(_p: *const u8, _m: u32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn fchmod(_fd: i32, _m: u32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn fchmodat(_d: i32, _p: *const u8, _m: u32, _f: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn chown(_p: *const u8, _u: u32, _g: u32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn utimensat(_d: i32, _p: *const u8, _t: *const u8, _f: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn posix_fallocate(_fd: i32, _off: i64, _len: i64) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn fcntl(fd: i32, cmd: i32, arg: u64) -> i32 {
    match cmd {
        1 | 2 => 0, // F_GETFD / F_SETFD (FD_CLOEXEC)
        3 => 0,     // F_GETFL
        4 => {
            // F_SETFL: O_NONBLOCK = 0o4000
            let nb = (arg & 0o4000) != 0;
            if fd >= FD_UDP_BASE && fd < FD_UDP_LIMIT {
                crate::net::set_udp_nonblock(fd, nb);
            } else if fd >= FD_PIPE_BASE && fd < FD_PIPE_LIMIT {
                pipe_set_nonblock(fd, nb);
            }
            0
        }
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pipe(fds: *mut i32) -> i32 {
    pipe2(fds, 0)
}

#[no_mangle]
pub unsafe extern "C" fn pipe2(fds: *mut i32, flags: i32) -> i32 {
    if fds.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let nb = (flags & 0o4000) != 0;
    match create_pipe_pair(false, nb) {
        Ok((r, w)) => {
            *fds = r;
            *fds.add(1) = w;
            0
        }
        Err(e) => {
            set_errno(e);
            -1
        }
    }
}

static MKOSTEMP_SEQ: AtomicU32 = AtomicU32::new(1);

#[no_mangle]
pub unsafe extern "C" fn mkostemp(template: *mut u8, flags: i32) -> i32 {
    let len = aot_strlen(template);
    if len < 6 {
        set_errno(EINVAL);
        return -1;
    }
    let seq = MKOSTEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let hex = b"0123456789abcdef";
    for i in 0..6 {
        let nib = ((seq >> (i * 4)) & 0xF) as usize;
        *template.add(len - 6 + i) = hex[nib];
    }
    let Some(raw) = cstr_to_str(template) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let os_flags = O_RDWR | O_CREAT | O_EXCL | (translate_aarch64_open_flags(flags) & O_APPEND);
    let r = sys_open(&path, os_flags, 0o600);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        r as i32
    }
}

// ---------------------------------------------------------------------------
// Directory streaming (DIR*, opendir, fdopendir, readdir, closedir, scandir)
// ---------------------------------------------------------------------------

pub struct NativeDir {
    fd: i32,
    entries: Vec<LinuxDirent>,
    idx: usize,
}

fn build_dir_entries(path: &str) -> Result<Vec<LinuxDirent>, i32> {
    let mut ost = OsFileStat::default();
    let r = sys_stat(path, &mut ost);
    if r < 0 {
        return Err((-r) as i32);
    }
    if ost.kind != 2 {
        return Err(ENOTDIR);
    }
    let mut list = Vec::new();
    // Standard "." and ".." entries
    for (idx, dot) in [b"." as &[u8], b".."].iter().enumerate() {
        let mut d = LinuxDirent {
            d_ino: (idx as u64) + 1,
            d_off: (idx as i64) + 1,
            d_reclen: core::mem::size_of::<LinuxDirent>() as u16,
            d_type: 4, // DT_DIR
            d_name: [0; 256],
        };
        d.d_name[..dot.len()].copy_from_slice(dot);
        list.push(d);
    }
    let mut idx = 0usize;
    loop {
        let mut ent = OsDirEntry::default();
        let rc = sys_readdir(path, idx, &mut ent);
        if rc <= 0 {
            break;
        }
        let nlen = (ent.name_len as usize).min(255);
        let mut d = LinuxDirent {
            d_ino: (idx as u64) + 100,
            d_off: (idx as i64) + 3,
            d_reclen: core::mem::size_of::<LinuxDirent>() as u16,
            d_type: if ent.kind == 2 { 4 } else { 8 }, // DT_DIR=4, DT_REG=8
            d_name: [0; 256],
        };
        d.d_name[..nlen].copy_from_slice(&ent.name[..nlen]);
        list.push(d);
        idx += 1;
    }
    Ok(list)
}

#[no_mangle]
pub unsafe extern "C" fn opendir(name: *const u8) -> *mut NativeDir {
    let Some(raw) = cstr_to_str(name) else {
        set_errno(EINVAL);
        return ptr::null_mut();
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return ptr::null_mut();
        }
    };
    match build_dir_entries(&path) {
        Ok(entries) => Box::into_raw(Box::new(NativeDir {
            fd: -1,
            entries,
            idx: 0,
        })),
        Err(e) => {
            set_errno(e);
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fdopendir(fd: i32) -> *mut NativeDir {
    let mut buf = [0u8; 512];
    let n = sys_fd_path(fd, &mut buf);
    if n < 0 {
        set_errno((-n) as i32);
        return ptr::null_mut();
    }
    let path = core::str::from_utf8(&buf[..n as usize]).unwrap_or("/rw");
    match build_dir_entries(path) {
        Ok(entries) => Box::into_raw(Box::new(NativeDir {
            fd,
            entries,
            idx: 0,
        })),
        Err(e) => {
            set_errno(e);
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn readdir(dirp: *mut NativeDir) -> *mut LinuxDirent {
    if dirp.is_null() {
        return ptr::null_mut();
    }
    let d = &mut *dirp;
    if d.idx >= d.entries.len() {
        return ptr::null_mut();
    }
    let ptr_ent = &mut d.entries[d.idx] as *mut LinuxDirent;
    d.idx += 1;
    ptr_ent
}

#[no_mangle]
pub unsafe extern "C" fn closedir(dirp: *mut NativeDir) -> i32 {
    if dirp.is_null() {
        set_errno(EBADF);
        return -1;
    }
    let d = Box::from_raw(dirp);
    if d.fd >= 0 {
        let _ = sys_close(d.fd);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn dirfd(dirp: *mut NativeDir) -> i32 {
    if dirp.is_null() {
        -1
    } else {
        (*dirp).fd
    }
}

#[no_mangle]
pub unsafe extern "C" fn alphasort(
    a: *const *const LinuxDirent,
    b: *const *const LinuxDirent,
) -> i32 {
    crate::strings::aot_strcmp((**a).d_name.as_ptr(), (**b).d_name.as_ptr())
}

pub unsafe fn guest_scandir(
    dirp: *const u8,
    namelist: *mut *mut *mut LinuxDirent,
    filter_pc: u64,
    cmp_pc: u64,
) -> i32 {
    let Some(raw) = cstr_to_str(dirp) else {
        set_errno(EINVAL);
        return -1;
    };
    let path = match resolve_guest_path(AT_FDCWD, raw) {
        Ok(p) => p,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let entries = match build_dir_entries(&path) {
        Ok(v) => v,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    let mut kept: Vec<*mut LinuxDirent> = Vec::new();
    for ent in entries {
        let p = alloc_aligned(core::mem::size_of::<LinuxDirent>(), 8) as *mut LinuxDirent;
        if p.is_null() {
            set_errno(ENOMEM);
            return -1;
        }
        *p = ent;
        if filter_pc != 0 && (crate::callback(filter_pc, p as u64, 0, 0) as i32) == 0 {
            free_ptr(p as *mut u8);
            continue;
        }
        kept.push(p);
    }
    let arr = alloc_aligned(kept.len().max(1) * 8, 8) as *mut *mut LinuxDirent;
    if arr.is_null() {
        set_errno(ENOMEM);
        return -1;
    }
    for (i, p) in kept.iter().enumerate() {
        *arr.add(i) = *p;
    }
    if cmp_pc != 0 && kept.len() > 1 {
        crate::strings::guest_qsort(arr as *mut u8, kept.len(), 8, cmp_pc);
    }
    *namelist = arr;
    kept.len() as i32
}

// ---------------------------------------------------------------------------
// Buffered `FILE*` stdio (`stdin`, `stdout`, `stderr`, `fopen`, `fread`, `fwrite`, ...)
// ---------------------------------------------------------------------------

const FILE_BUF_SIZE: usize = 8192;

pub struct NativeFile {
    pub fd: i32,
    pub readable: bool,
    pub writable: bool,
    pub eof: bool,
    pub err: bool,
    pub unget: i32, // -1 if empty
    pub mem_buf: Option<Vec<u8>>,
    pub mem_pos: usize,
    pub rbuf: Vec<u8>,
    pub rpos: usize,
    pub rlen: usize,
    pub wbuf: Vec<u8>,
}

impl NativeFile {
    fn from_fd(fd: i32, readable: bool, writable: bool) -> *mut Self {
        Box::into_raw(Box::new(Self {
            fd,
            readable,
            writable,
            eof: false,
            err: false,
            unget: -1,
            mem_buf: None,
            mem_pos: 0,
            rbuf: Vec::new(),
            rpos: 0,
            rlen: 0,
            wbuf: Vec::new(),
        }))
    }

    fn from_mem(data: Vec<u8>) -> *mut Self {
        Box::into_raw(Box::new(Self {
            fd: -1,
            readable: true,
            writable: false,
            eof: false,
            err: false,
            unget: -1,
            mem_buf: Some(data),
            mem_pos: 0,
            rbuf: Vec::new(),
            rpos: 0,
            rlen: 0,
            wbuf: Vec::new(),
        }))
    }

    fn flush_write(&mut self) -> i32 {
        if self.wbuf.is_empty() {
            return 0;
        }
        let n = unsafe { write(self.fd, self.wbuf.as_ptr(), self.wbuf.len()) };
        self.wbuf.clear();
        if n < 0 {
            self.err = true;
            -1
        } else {
            0
        }
    }
}

static mut STDIN_FILE: Option<*mut NativeFile> = None;
static mut STDOUT_FILE: Option<*mut NativeFile> = None;
static mut STDERR_FILE: Option<*mut NativeFile> = None;

#[no_mangle]
pub static mut stdin: *mut NativeFile = ptr::null_mut();
#[no_mangle]
pub static mut stdout: *mut NativeFile = ptr::null_mut();
#[no_mangle]
pub static mut stderr: *mut NativeFile = ptr::null_mut();

pub unsafe fn init_stdio() {
    let f_in = NativeFile::from_fd(0, true, false);
    let f_out = NativeFile::from_fd(1, false, true);
    let f_err = NativeFile::from_fd(2, false, true);
    STDIN_FILE = Some(f_in);
    STDOUT_FILE = Some(f_out);
    STDERR_FILE = Some(f_err);
    stdin = f_in;
    stdout = f_out;
    stderr = f_err;
}

fn parse_fopen_mode(mode: &str) -> (i32, bool, bool) {
    let b = mode.as_bytes();
    let plus = b.contains(&b'+');
    match b.first().copied() {
        Some(b'r') => (if plus { 2 } else { 0 }, true, plus),
        Some(b'w') => ((if plus { 2 } else { 1 }) | 0o100 | 0o1000, plus, true),
        Some(b'a') => ((if plus { 2 } else { 1 }) | 0o100 | 0o2000, plus, true),
        _ => (0, true, false),
    }
}

#[no_mangle]
pub unsafe extern "C" fn fopen(pathname: *const u8, mode: *const u8) -> *mut NativeFile {
    let Some(mstr) = cstr_to_str(mode) else {
        set_errno(EINVAL);
        return ptr::null_mut();
    };
    let (flags, rd, wr) = parse_fopen_mode(mstr);
    let fd = open(pathname, flags, 0o644);
    if fd < 0 {
        return ptr::null_mut();
    }
    NativeFile::from_fd(fd, rd, wr)
}

#[no_mangle]
pub unsafe extern "C" fn fopen64(pathname: *const u8, mode: *const u8) -> *mut NativeFile {
    fopen(pathname, mode)
}

#[no_mangle]
pub unsafe extern "C" fn fdopen(fd: i32, mode: *const u8) -> *mut NativeFile {
    if fd < 0 {
        set_errno(EBADF);
        return ptr::null_mut();
    }
    let mstr = cstr_to_str(mode).unwrap_or("r");
    let (_, rd, wr) = parse_fopen_mode(mstr);
    NativeFile::from_fd(fd, rd, wr)
}

#[no_mangle]
pub unsafe extern "C" fn popen(cmd: *const u8, _mode: *const u8) -> *mut NativeFile {
    // Factorio calls `popen` for OS/distro identification (e.g. `lsb_release`, `uname`).
    let s = cstr_to_str(cmd).unwrap_or("");
    let resp: Vec<u8> = if s.contains("uname") {
        b"Linux riscv64 FFFF-OS\n".to_vec()
    } else {
        b"FFFF-OS 0.1\n".to_vec()
    };
    NativeFile::from_mem(resp)
}

#[no_mangle]
pub unsafe extern "C" fn pclose(stream: *mut NativeFile) -> i32 {
    fclose(stream)
}

#[no_mangle]
pub unsafe extern "C" fn fflush(stream: *mut NativeFile) -> i32 {
    if stream.is_null() {
        if !stdout.is_null() {
            (*stdout).flush_write();
        }
        if !stderr.is_null() {
            (*stderr).flush_write();
        }
        return 0;
    }
    (*stream).flush_write()
}

#[no_mangle]
pub unsafe extern "C" fn fclose(stream: *mut NativeFile) -> i32 {
    if stream.is_null() {
        return 0;
    }
    let mut f = Box::from_raw(stream);
    let r = f.flush_write();
    if f.fd > 2 {
        let _ = close(f.fd);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn fread(
    ptr_out: *mut u8,
    size: usize,
    nmemb: usize,
    stream: *mut NativeFile,
) -> usize {
    if stream.is_null() || size == 0 || nmemb == 0 {
        return 0;
    }
    let total = match size.checked_mul(nmemb) {
        Some(t) => t,
        None => return 0,
    };
    let f = &mut *stream;
    let mut done = 0usize;

    if f.unget >= 0 {
        *ptr_out = f.unget as u8;
        f.unget = -1;
        done = 1;
    }

    if let Some(ref mb) = f.mem_buf {
        let avail = mb.len().saturating_sub(f.mem_pos).min(total - done);
        if avail > 0 {
            aot_memcpy(ptr_out.add(done), mb.as_ptr().add(f.mem_pos), avail);
            f.mem_pos += avail;
            done += avail;
        }
        if done < total {
            f.eof = true;
        }
        return done / size;
    }

    // Drain internal read buffer first
    if f.rpos < f.rlen && done < total {
        let take = (f.rlen - f.rpos).min(total - done);
        aot_memcpy(ptr_out.add(done), f.rbuf.as_ptr().add(f.rpos), take);
        f.rpos += take;
        done += take;
    }

    // Large remaining read goes directly to kernel without double-copying
    if total - done >= FILE_BUF_SIZE {
        let n = read(f.fd, ptr_out.add(done), total - done);
        if n > 0 {
            done += n as usize;
        } else if n == 0 {
            f.eof = true;
        } else {
            f.err = true;
        }
        return done / size;
    }

    // Small reads refill the 8 KiB stdio buffer to keep fread() super fast!
    while done < total {
        if f.rbuf.is_empty() {
            f.rbuf.resize(FILE_BUF_SIZE, 0);
        }
        let n = read(f.fd, f.rbuf.as_mut_ptr(), FILE_BUF_SIZE);
        if n <= 0 {
            if n == 0 {
                f.eof = true;
            } else {
                f.err = true;
            }
            break;
        }
        f.rpos = 0;
        f.rlen = n as usize;
        let take = f.rlen.min(total - done);
        aot_memcpy(ptr_out.add(done), f.rbuf.as_ptr(), take);
        f.rpos = take;
        done += take;
    }
    done / size
}

#[no_mangle]
pub unsafe extern "C" fn fwrite(
    ptr_in: *const u8,
    size: usize,
    nmemb: usize,
    stream: *mut NativeFile,
) -> usize {
    if stream.is_null() || size == 0 || nmemb == 0 {
        return 0;
    }
    let total = match size.checked_mul(nmemb) {
        Some(t) => t,
        None => return 0,
    };
    let f = &mut *stream;
    let slice = core::slice::from_raw_parts(ptr_in, total);
    if f.fd == 1 || f.fd == 2 {
        sys_console_write(slice);
        return nmemb;
    }
    if f.wbuf.len() + total <= FILE_BUF_SIZE {
        f.wbuf.extend_from_slice(slice);
        return nmemb;
    }
    if f.flush_write() < 0 {
        return 0;
    }
    let n = write(f.fd, ptr_in, total);
    if n < 0 {
        f.err = true;
        0
    } else {
        (n as usize) / size
    }
}

#[no_mangle]
pub unsafe extern "C" fn fseeko(stream: *mut NativeFile, offset: i64, whence: i32) -> i32 {
    if stream.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let f = &mut *stream;
    f.flush_write();
    f.unget = -1;
    f.eof = false;
    if let Some(ref mb) = f.mem_buf {
        let base: i64 = match whence {
            0 => 0,
            1 => f.mem_pos as i64,
            2 => mb.len() as i64,
            _ => {
                set_errno(EINVAL);
                return -1;
            }
        };
        let next = base + offset;
        if next < 0 {
            set_errno(EINVAL);
            return -1;
        }
        f.mem_pos = next as usize;
        return 0;
    }
    let mut eff_off = offset;
    if whence == 1 {
        let buffered = (f.rlen - f.rpos) as i64;
        eff_off -= buffered;
    }
    f.rpos = 0;
    f.rlen = 0;
    if lseek(f.fd, eff_off, whence) < 0 {
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn fseek(s: *mut NativeFile, o: i64, w: i32) -> i32 {
    fseeko(s, o, w)
}
#[no_mangle]
pub unsafe extern "C" fn fseeko64(s: *mut NativeFile, o: i64, w: i32) -> i32 {
    fseeko(s, o, w)
}

#[no_mangle]
pub unsafe extern "C" fn ftello(stream: *mut NativeFile) -> i64 {
    if stream.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let f = &mut *stream;
    f.flush_write();
    if f.mem_buf.is_some() {
        return f.mem_pos as i64;
    }
    let pos = lseek(f.fd, 0, 1);
    if pos < 0 {
        return -1;
    }
    let buffered = (f.rlen - f.rpos) as i64 + if f.unget >= 0 { 1 } else { 0 };
    pos - buffered
}

#[no_mangle]
pub unsafe extern "C" fn ftell(s: *mut NativeFile) -> i64 {
    ftello(s)
}
#[no_mangle]
pub unsafe extern "C" fn ftello64(s: *mut NativeFile) -> i64 {
    ftello(s)
}

#[no_mangle]
pub unsafe extern "C" fn getc(stream: *mut NativeFile) -> i32 {
    let mut b = 0u8;
    if fread(&mut b, 1, 1, stream) == 1 {
        b as i32
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn ungetc(c: i32, stream: *mut NativeFile) -> i32 {
    if c < 0 || stream.is_null() {
        return -1;
    }
    (*stream).unget = c & 0xFF;
    (*stream).eof = false;
    c & 0xFF
}

#[no_mangle]
pub unsafe extern "C" fn fputc(c: i32, stream: *mut NativeFile) -> i32 {
    let b = c as u8;
    if fwrite(&b, 1, 1, stream) == 1 {
        b as i32
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn putc(c: i32, s: *mut NativeFile) -> i32 {
    fputc(c, s)
}
#[no_mangle]
pub unsafe extern "C" fn putchar(c: i32) -> i32 {
    fputc(c, stdout)
}
#[no_mangle]
pub unsafe extern "C" fn putwc(c: u32, s: *mut NativeFile) -> u32 {
    fputc((c & 0xFF) as i32, s) as u32
}
#[no_mangle]
pub unsafe extern "C" fn getwc(s: *mut NativeFile) -> i32 {
    getc(s)
}
#[no_mangle]
pub unsafe extern "C" fn ungetwc(c: u32, s: *mut NativeFile) -> u32 {
    ungetc(c as i32, s) as u32
}

#[no_mangle]
pub unsafe extern "C" fn fputs(s: *const u8, stream: *mut NativeFile) -> i32 {
    if s.is_null() {
        return -1;
    }
    let n = aot_strlen(s);
    if n == 0 || fwrite(s, 1, n, stream) == n {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn puts(s: *const u8) -> i32 {
    if fputs(s, stdout) < 0 {
        return -1;
    }
    fputc(b'\n' as i32, stdout)
}

#[no_mangle]
pub unsafe extern "C" fn fgets(buf: *mut u8, size: i32, stream: *mut NativeFile) -> *mut u8 {
    if buf.is_null() || size <= 0 || stream.is_null() {
        return ptr::null_mut();
    }
    let max = (size - 1) as usize;
    let mut i = 0;
    while i < max {
        let c = getc(stream);
        if c < 0 {
            break;
        }
        *buf.add(i) = c as u8;
        i += 1;
        if c == b'\n' as i32 {
            break;
        }
    }
    if i == 0 {
        return ptr::null_mut();
    }
    *buf.add(i) = 0;
    buf
}

#[no_mangle]
pub unsafe extern "C" fn ferror(s: *mut NativeFile) -> i32 {
    if !s.is_null() && (*s).err {
        1
    } else {
        0
    }
}
#[no_mangle]
pub unsafe extern "C" fn feof(s: *mut NativeFile) -> i32 {
    if !s.is_null() && (*s).eof {
        1
    } else {
        0
    }
}
#[no_mangle]
pub unsafe extern "C" fn clearerr(s: *mut NativeFile) {
    if !s.is_null() {
        (*s).err = false;
        (*s).eof = false;
    }
}
#[no_mangle]
pub unsafe extern "C" fn fileno(s: *mut NativeFile) -> i32 {
    if s.is_null() {
        -1
    } else {
        (*s).fd
    }
}
#[no_mangle]
pub extern "C" fn setvbuf(_s: *mut NativeFile, _b: *mut u8, _m: i32, _sz: usize) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn setbuf(_s: *mut NativeFile, _b: *mut u8) {}
