//! Native FFFF-OS U-mode `ecall` ABI dispatcher.
//!
//! Calling convention: `a7` = service ID, `a0..a5` = arguments, `a0` = return value or `-errno`.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::arch::trap::TrapFrame;
use crate::bootinfo;
use crate::drivers::uart;
use crate::errno;
use crate::errno::*;
use crate::fs::fileobj::{
    self, EventMask, FileOps, FileStat as ObjFileStat, OpenFile, OpenFlags, Pipe, SeekWhence,
};
use crate::fs::{self, objects};

pub use crate::errno::SignalFrameAbi;
use crate::mm::accounting::ResourceUsage;
use crate::mm::buddy;
use crate::mm::sv39::{PTE_R, PTE_W, PTE_X};
use crate::mm::vm::{ENOTSUP, MS_ASYNC, MS_INVALIDATE, MS_SYNC};
use crate::sync::{Deadline, WaitError};
use crate::task::{self, ProcessRef};
use crate::userptr::{In, Out, UserPtr, MAX_USER_TRANSFER_BYTES};
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};

pub(crate) const FRAME_MAGIC: u64 = 0x4646_5349_4746_5241; // "FFSIGFRA"

pub struct FpRestore {
    pub f: [u64; 32],
    pub fcsr: u32,
}

static FLOCK_TABLE: task::TaskMutex<BTreeMap<String, (u64, bool)>> =
    task::TaskMutex::new(BTreeMap::new());
static RNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

pub fn release_flocks_for_pid(pid: u64) {
    let mut tbl = FLOCK_TABLE.lock();
    tbl.retain(|_, &mut (owner, _)| owner != pid);
}

fn release_flock_path(pid: u64, path: &str) {
    let mut tbl = FLOCK_TABLE.lock();
    if tbl
        .get(path)
        .map(|&(owner, _)| owner == pid)
        .unwrap_or(false)
    {
        tbl.remove(path);
    }
}

fn prot_to_pte(prot: u32) -> u64 {
    let mut flags = 0u64;
    if (prot & PROT_READ) != 0 {
        flags |= PTE_R;
    }
    if (prot & PROT_WRITE) != 0 {
        flags |= PTE_R | PTE_W;
    }
    if (prot & PROT_EXEC) != 0 {
        flags |= PTE_R | PTE_X;
    }
    if flags == 0 {
        flags = PTE_R;
    }
    flags
}

fn read_user_path(proc: &ProcessRef, ptr: u64, len: usize) -> Result<String, i32> {
    if len == 0 || len > 512 {
        return Err(-errno::EINVAL);
    }
    let mut buf = vec![0u8; len];
    UserPtr::<u8, In>::new(ptr).read_array(proc, &mut buf)?;
    if buf.contains(&0) {
        return Err(-errno::EINVAL);
    }
    let s = core::str::from_utf8(&buf).map_err(|_| -errno::EINVAL)?;
    Ok(String::from(s))
}

fn read_user_string(proc: &ProcessRef, ptr: u64, len: usize) -> Result<String, i32> {
    if len > 4096 {
        return Err(-errno::EINVAL);
    }
    if len == 0 {
        return Ok(String::new());
    }
    let mut buf = vec![0u8; len];
    UserPtr::<u8, In>::new(ptr).read_array(proc, &mut buf)?;
    if buf.contains(&0) {
        return Err(-errno::EINVAL);
    }
    let s = core::str::from_utf8(&buf).map_err(|_| -errno::EINVAL)?;
    Ok(String::from(s))
}

fn read_user_str_ref_array(proc: &ProcessRef, ptr: u64, count: u32) -> Result<Vec<String>, i32> {
    if count > 64 {
        return Err(-errno::EINVAL);
    }
    let count = count as usize;
    let mut refs = vec![
        SpawnStrRefAbi {
            ptr: 0,
            len: 0,
            _pad: 0,
        };
        count
    ];
    if count > 0 {
        UserPtr::<SpawnStrRefAbi, In>::new(ptr).read_array(proc, &mut refs)?;
    }
    let mut out = Vec::with_capacity(count);
    for r in refs {
        out.push(read_user_string(proc, r.ptr, r.len as usize)?);
    }
    Ok(out)
}

fn read_user_struct<T: crate::userptr::Pod>(proc: &ProcessRef, src_va: u64) -> Result<T, i32> {
    UserPtr::<T, In>::new(src_va).read(proc)
}

fn write_user_struct<T: crate::userptr::Pod>(
    proc: &ProcessRef,
    dst_va: u64,
    val: &T,
) -> Result<(), i32> {
    UserPtr::<T, Out>::new(dst_va).write(proc, val)
}

pub enum SyscallOutcome {
    Return(isize),
    ExitThread(i32),
    ExitProcess(i32),
    SigReturn(FpRestore),
}

pub fn dispatch(tf: &mut TrapFrame, proc: &ProcessRef) -> SyscallOutcome {
    let nr = tf.regs[17]; // a7
    let a0 = tf.regs[10];
    let a1 = tf.regs[11];
    let a2 = tf.regs[12];
    let a3 = tf.regs[13];
    let a4 = tf.regs[14];
    let a5 = tf.regs[15];

    if nr == SYS_EXIT {
        return SyscallOutcome::ExitProcess(a0 as i32);
    }
    if nr == SYS_THREAD_EXIT {
        return SyscallOutcome::ExitThread(a0 as i32);
    }
    if nr == SYS_SIGRETURN {
        return match do_sigreturn(tf, proc, a0 as u64) {
            Ok(fp) => SyscallOutcome::SigReturn(fp),
            Err(e) => SyscallOutcome::Return(e as isize),
        };
    }
    SyscallOutcome::Return(dispatch_inner(nr, a0, a1, a2, a3, a4, a5, proc))
}

fn get_file(proc: &ProcessRef, fd: i32) -> Result<Arc<OpenFile>, i32> {
    proc.lock().get_file(fd).ok_or(-errno::EBADF)
}

fn wait_mask_error(err: WaitError) -> i32 {
    match err {
        WaitError::TimedOut => -errno::ETIMEDOUT,
        WaitError::Canceled => -errno::EINTR,
    }
}

fn blocking_read(file: &Arc<OpenFile>, buf: &mut [u8]) -> Result<usize, i32> {
    loop {
        match file.read(buf) {
            Err(e) if e == -errno::EAGAIN => {
                if file.flags().is_nonblock() {
                    return Err(e);
                }
                let Some(ev) = file.wait_state() else {
                    return Err(e);
                };
                let interest = (EventMask::READABLE | EventMask::PEER_CLOSED | EventMask::ERROR)
                    .intersection(file.access_event_mask());
                if interest.is_empty() {
                    return Err(e);
                }
                match task::wait_events_current(&ev, interest, Deadline::Infinite) {
                    Ok(_) => continue,
                    Err(we) => return Err(wait_mask_error(we)),
                }
            }
            other => return other,
        }
    }
}

fn blocking_write(file: &Arc<OpenFile>, buf: &[u8]) -> Result<usize, i32> {
    loop {
        match file.write(buf) {
            Err(e) if e == -errno::EAGAIN => {
                if file.flags().is_nonblock() {
                    return Err(e);
                }
                let Some(ev) = file.wait_state() else {
                    return Err(e);
                };
                let interest = (EventMask::WRITABLE | EventMask::PEER_CLOSED | EventMask::ERROR)
                    .intersection(file.access_event_mask());
                if interest.is_empty() {
                    return Err(e);
                }
                match task::wait_events_current(&ev, interest, Deadline::Infinite) {
                    Ok(_) => continue,
                    Err(we) => return Err(wait_mask_error(we)),
                }
            }
            other => return other,
        }
    }
}

fn close_entry(proc: &ProcessRef, fd: i32) -> Result<fileobj::FdEntry, i32> {
    if fd < 0 {
        return Err(-errno::EBADF);
    }
    let entry = {
        let mut p = proc.lock();
        let removed = p.fds.remove(fd).ok_or(-errno::EBADF)?;
        p.sync_account();
        removed
    };
    let pid = proc.lock().pid;
    let path = entry
        .file
        .identity()
        .and_then(|id| id.path)
        .map(|p| String::from(p.as_str()));
    if let Some(ref path) = path {
        let still_open = {
            let p = proc.lock();
            let found = p.fds.iter().any(|(_, e)| {
                e.file
                    .identity()
                    .and_then(|id| id.path)
                    .map(|p| p.as_str() == path.as_str())
                    .unwrap_or(false)
            });
            found
        };
        if !still_open {
            release_flock_path(pid, path.as_str());
        }
    }
    Ok(entry)
}

fn obj_stat_to_abi(st: ObjFileStat) -> FileStat {
    FileStat {
        file_id: st.inode.0,
        size: st.size,
        mode: st.mode,
        kind: st.kind as u8,
        _pad: [0; 3],
    }
}

fn fstatx_for_file(file: &Arc<OpenFile>) -> Result<FileStatEx, i32> {
    let st = file.stat()?;
    if let Some(ident) = file.identity() {
        if let Some(path) = ident.path {
            if let Ok(ex) = fs::statx(path.as_str()) {
                return Ok(ex);
            }
        }
    }
    let basic = FileStat {
        file_id: st.inode.0,
        size: st.size,
        mode: st.mode,
        kind: st.kind as u8,
        _pad: [0; 3],
    };
    Ok(fs::file_stat_ex_from_basic(basic))
}

fn seek_whence(whence: u32) -> Result<SeekWhence, i32> {
    match whence {
        0 => Ok(SeekWhence::Set),
        1 => Ok(SeekWhence::Current),
        2 => Ok(SeekWhence::End),
        _ => Err(-errno::EINVAL),
    }
}

fn write_poll_revents(proc: &ProcessRef, ptr: u64, entries: &[PollFdAbi]) -> Result<(), i32> {
    UserPtr::<PollFdAbi, Out>::new(ptr).write_array(proc, entries)
}

fn udp_sock_id_for_fd(proc: &ProcessRef, fd: i32) -> Result<u32, i32> {
    let file = get_file(proc, fd)?;
    file.udp_socket_id().ok_or(-errno::EBADF)
}

fn do_sigreturn(tf: &mut TrapFrame, proc: &ProcessRef, frame_ptr: u64) -> Result<FpRestore, i32> {
    let frame = read_user_struct::<SignalFrameAbi>(proc, frame_ptr)?;
    if frame.magic != FRAME_MAGIC {
        return Err(-errno::EINVAL);
    }
    for i in 0..32 {
        tf.regs[i] = frame.regs[i] as usize;
    }
    tf.sepc = frame.sepc as usize;
    tf.sstatus = ((frame.sstatus as usize) & !crate::arch::SSTATUS_SPP) | crate::arch::SSTATUS_SPIE;
    task::set_current_sigmask(frame.saved_mask as u32);
    Ok(FpRestore {
        f: frame.fp_f,
        fcsr: frame.fcsr,
    })
}

const ENOSYS_LOG_BUDGET: u64 = 8;
static ENOSYS_SEEN: AtomicU64 = AtomicU64::new(0);

fn enosys(nr: usize, proc: &ProcessRef) -> isize {
    let seen = ENOSYS_SEEN.fetch_add(1, Ordering::Relaxed);
    if seen < ENOSYS_LOG_BUDGET {
        let pid = proc.lock().pid;
        let tid = task::current_tid();
        crate::kprintln!(
            "[ENOSYS] nr={} pid={} tid={} count={} (rate-limited)",
            nr,
            pid,
            tid,
            seen + 1
        );
    } else if seen == ENOSYS_LOG_BUDGET {
        crate::kprintln!("[SYSCALL] further ENOSYS log suppressed");
    }
    -errno::ENOSYS as isize
}

/// Minimal category capability mask required before entering a syscall body.
fn required_caps(nr: usize, a2: usize) -> u64 {
    match nr {
        SYS_OPEN => {
            let acc = (a2 as u32) & O_ACCMODE;
            match acc {
                O_RDONLY => CAP_FS_READ,
                O_WRONLY => CAP_FS_WRITE,
                _ => CAP_FS_READ | CAP_FS_WRITE,
            }
        }
        SYS_READ | SYS_PREAD | SYS_STAT | SYS_READDIR | SYS_FSTAT | SYS_STATX | SYS_FSTATX
        | SYS_STATVFS | SYS_FD_PATH => CAP_FS_READ,
        SYS_WRITE | SYS_PWRITE | SYS_MKDIR | SYS_RMDIR | SYS_UNLINK | SYS_RENAME | SYS_TRUNCATE
        | SYS_FSYNC => CAP_FS_WRITE,
        SYS_VM_MMAP | SYS_VM_UNMAP | SYS_VM_MAP_FILE | SYS_VM_PROTECT | SYS_VM_DONTNEED
        | SYS_MSYNC => CAP_VM_MAP,
        SYS_UDP_OPEN | SYS_UDP_BIND | SYS_UDP_SENDTO | SYS_UDP_RECVFROM | SYS_UDP_CLOSE
        | SYS_UDP_GETSOCKNAME | SYS_UDP_POLL => CAP_NET_UDP,
        SYS_SPAWN | SYS_WAIT | SYS_KILL | SYS_SIGACTION | SYS_SIGPROCMASK | SYS_THREAD_CREATE
        | SYS_THREAD_JOIN => CAP_TASK,
        SYS_CONSOLE_WRITE | SYS_CONSOLE_READ => CAP_CONSOLE,
        SYS_SLEEP_UNTIL | SYS_CLOCK_INFO | SYS_PARK => CAP_TIME,
        SYS_GETRANDOM => CAP_RANDOM,
        _ => 0,
    }
}

fn dispatch_inner(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    _a5: usize,
    proc: &ProcessRef,
) -> isize {
    let need_caps = required_caps(nr, a2);
    if need_caps != 0 {
        let caps = proc.lock().caps;
        if (caps & need_caps) != need_caps {
            return -errno::EACCES as isize;
        }
    }
    match nr {
        SYS_YIELD => {
            task::yield_now();
            0
        }
        SYS_GETTID => task::current_tid() as isize,
        SYS_GETPID => task::current_pid() as isize,
        SYS_THREAD_CREATE => match task::spawn_user_thread(a0 as u64, a1) {
            Ok(tid) => tid as isize,
            Err(e) => e as isize,
        },
        SYS_THREAD_JOIN => match task::join_thread(a0 as u64) {
            Ok(code) => {
                if a1 != 0 {
                    if let Err(e) = write_user_struct(proc, a1 as u64, &code) {
                        return e as isize;
                    }
                }
                0
            }
            Err(e) => e as isize,
        },
        SYS_PARK => task::sys_park(a0 as u64, a1 as u32, a2 as u64),
        SYS_WAKE => task::sys_wake(a0 as u64, a1 as u32),
        SYS_SLEEP_UNTIL => {
            task::sleep_until_ns(a0 as u64);
            0
        }
        SYS_CLOCK_INFO => {
            let info = bootinfo::get();
            let abi = ClockInfoAbi {
                mtime_hz: info.mtime_hz,
                boot_unix_sec: info.boot_unix_sec,
                monotonic_ns: task::monotonic_ns(),
            };
            match write_user_struct(proc, a0 as u64, &abi) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_VM_MMAP => {
            let flags = prot_to_pte(a2 as u32);
            match proc.lock().mmap_anon(a0 as u64, a1, flags) {
                Ok(va) => va as isize,
                Err(e) => e as isize,
            }
        }
        SYS_VM_UNMAP => match proc.lock().munmap_anon(a0 as u64, a1) {
            Ok(()) => 0,
            Err(e) => e as isize,
        },
        SYS_VM_MAP_FILE => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let req = match read_user_struct::<VmMapFileReq>(proc, a2 as u64) {
                Ok(r) => r,
                Err(e) => return e as isize,
            };
            if (req.file_off & 0xFFF) != 0
                || (req.flags & !(MAP_FILE_PRIVATE | MAP_FILE_SHARED)) != 0
            {
                return -errno::EINVAL as isize;
            }
            if (req.flags & MAP_FILE_SHARED) != 0 {
                // Shared writable file mappings / writeback cache are not implemented.
                return -ENOTSUP as isize;
            }
            let (data_off, size) = match fs::file_backing(&path) {
                Ok(v) => v,
                Err(e) => return e as isize,
            };
            if req.file_off > u32::MAX as u64 {
                return -errno::EINVAL as isize;
            }
            let avail = size.saturating_sub(req.file_off);
            let file_bytes = if req.file_bytes == 0 {
                avail.min(req.len)
            } else {
                req.file_bytes.min(avail)
            };
            let pte_flags = prot_to_pte(req.prot);
            let writable_private =
                (req.flags & MAP_FILE_PRIVATE) != 0 || (req.prot & PROT_WRITE) != 0;
            match proc.lock().map_file_vma(
                req.va_hint,
                req.len,
                pte_flags,
                data_off + req.file_off,
                file_bytes,
                writable_private,
            ) {
                Ok(va) => va as isize,
                Err(e) => e as isize,
            }
        }
        SYS_VM_PROTECT => {
            let flags = prot_to_pte(a2 as u32);
            match proc.lock().mprotect_range(a0 as u64, a1, flags) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_VM_DONTNEED => match proc.lock().madvise_dontneed(a0 as u64, a1) {
            Ok(()) => 0,
            Err(e) => e as isize,
        },
        SYS_VM_STATS => {
            let bs = buddy::stats();
            let usage = {
                let p = proc.lock();
                ResourceUsage::from_space(&p.space, p.fds.len())
            };
            let abi = VmStatsAbi {
                total_frames: bs.total_pages as u64,
                free_frames: bs.free_pages as u64,
                mapped_user_pages: usage.resident_pages as u64,
                clean_file_pages: usage.clean_file_pages as u64,
                file_faults: usage.file_faults,
                reclaimed_file_pages: usage.reclaimed_file_pages,
            };
            match write_user_struct(proc, a0 as u64, &abi) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_MSYNC => {
            let flags = a2 as u32;
            // Validate the flag set in the VM layer (msync_range); keep constants imported
            // here so ABI-level flag values remain the mm::vm Linux values.
            let _ = (MS_ASYNC, MS_SYNC, MS_INVALIDATE);
            match proc.lock().msync_range(a0 as u64, a1, flags) {
                Ok(_) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_OPEN => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let flags = a2 as u32;
            let cloexec = (flags & fs::open_flags::O_CLOEXEC) != 0;
            let backend_flags = flags & !fs::open_flags::O_CLOEXEC;
            let (file, _rel, _inode) = match objects::open_file(&path, backend_flags, a3 as u32) {
                Ok(v) => v,
                Err(e) => return e as isize,
            };
            let fd_res = {
                let mut p = proc.lock();
                if let Err(e) = p.admit_fd_add(1) {
                    Err(e)
                } else {
                    match p.fds.insert(file, cloexec) {
                        Ok(fd) => {
                            p.sync_account();
                            Ok(fd)
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match fd_res {
                Ok(fd) => fd as isize,
                Err(e) => e as isize,
            }
        }
        SYS_CLOSE => match close_entry(proc, a0 as i32) {
            Ok(entry) => {
                drop(entry);
                0
            }
            Err(e) => e as isize,
        },
        SYS_READ => {
            let fd = a0 as i32;
            let len = a2.min(MAX_USER_TRANSFER_BYTES);
            if len == 0 {
                return 0;
            }
            let file = match get_file(proc, fd) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let mut kbuf = vec![0u8; len];
            let n = match blocking_read(&file, &mut kbuf) {
                Ok(n) => n,
                Err(e) => return e as isize,
            };
            if n > 0 {
                if let Err(e) = UserPtr::<u8, Out>::new(a1 as u64).write_array(proc, &kbuf[..n]) {
                    return e as isize;
                }
            }
            n as isize
        }
        SYS_WRITE => {
            let fd = a0 as i32;
            let len = a2.min(MAX_USER_TRANSFER_BYTES);
            if len == 0 {
                return 0;
            }
            let mut kbuf = vec![0u8; len];
            if let Err(e) = UserPtr::<u8, In>::new(a1 as u64).read_array(proc, &mut kbuf) {
                return e as isize;
            }
            let file = match get_file(proc, fd) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            match blocking_write(&file, &kbuf) {
                Ok(n) => n as isize,
                Err(e) => e as isize,
            }
        }
        SYS_PREAD => {
            let fd = a0 as i32;
            let len = a2.min(MAX_USER_TRANSFER_BYTES);
            let offset = a3 as u64;
            if len == 0 {
                return 0;
            }
            let file = match get_file(proc, fd) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let mut kbuf = vec![0u8; len];
            let n = match file.pread(offset, &mut kbuf) {
                Ok(n) => n,
                Err(e) => return e as isize,
            };
            if n > 0 {
                if let Err(e) = UserPtr::<u8, Out>::new(a1 as u64).write_array(proc, &kbuf[..n]) {
                    return e as isize;
                }
            }
            n as isize
        }
        SYS_PWRITE => {
            let fd = a0 as i32;
            let len = a2.min(MAX_USER_TRANSFER_BYTES);
            let offset = a3 as u64;
            if len == 0 {
                return 0;
            }
            let mut kbuf = vec![0u8; len];
            if let Err(e) = UserPtr::<u8, In>::new(a1 as u64).read_array(proc, &mut kbuf) {
                return e as isize;
            }
            let file = match get_file(proc, fd) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            match file.pwrite(offset, &kbuf) {
                Ok(n) => n as isize,
                Err(e) => e as isize,
            }
        }
        SYS_STAT => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let st: FileStat = match fs::stat(&path) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match write_user_struct(proc, a2 as u64, &st) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_READDIR => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let entries = match fs::readdir(&path) {
                Ok(v) => v,
                Err(e) => return e as isize,
            };
            let idx = a2;
            if idx >= entries.len() {
                return 0;
            }
            let ent = &entries[idx];
            let mut abi = DirEntryAbi {
                size: ent.size,
                kind: ent.kind as u8,
                name_len: ent.name.len().min(111) as u8,
                _pad: [0; 6],
                name: [0; 112],
            };
            let n = abi.name_len as usize;
            abi.name[..n].copy_from_slice(&ent.name.as_bytes()[..n]);
            match write_user_struct(proc, a3 as u64, &abi) {
                Ok(()) => 1,
                Err(e) => e as isize,
            }
        }
        SYS_MKDIR => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match fs::mkdir(&path, a2 as u32) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_RMDIR => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match fs::rmdir(&path) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_UNLINK => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match fs::unlink(&path) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_RENAME => {
            let src = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let dst = match read_user_path(proc, a2 as u64, a3) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match fs::rename(&src, &dst) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_TRUNCATE => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            match file.truncate(a1 as u64) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_FSYNC => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            match file.sync() {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_FSTAT => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let st = match file.stat() {
                Ok(s) => obj_stat_to_abi(s),
                Err(e) => return e as isize,
            };
            match write_user_struct(proc, a1 as u64, &st) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_STATX => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let ex = match fs::statx(&path) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match write_user_struct(proc, a2 as u64, &ex) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_FSTATX => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let ex = match fstatx_for_file(&file) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            match write_user_struct(proc, a1 as u64, &ex) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_CAP_GET => {
            let caps = proc.lock().caps;
            if a0 != 0 {
                if let Err(e) = UserPtr::<u64, Out>::new(a0 as u64).write(proc, &caps) {
                    return e as isize;
                }
            }
            caps as isize
        }
        SYS_CAP_SET => {
            let req = a0 as u64;
            let mut p = proc.lock();
            if (req & !p.caps) != 0 {
                return -errno::EACCES as isize;
            }
            p.caps = req;
            0
        }
        SYS_LSEEK => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let whence = match seek_whence(a2 as u32) {
                Ok(w) => w,
                Err(e) => return e as isize,
            };
            match file.seek(a1 as i64, whence) {
                Ok(pos) => pos as isize,
                Err(e) => e as isize,
            }
        }
        SYS_FLOCK => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let path = match file.identity().and_then(|id| id.path) {
                Some(p) => String::from(p.as_str()),
                None => return -errno::EBADF as isize,
            };
            let op = a1 as u32;
            let pid = proc.lock().pid;
            let mut tbl = FLOCK_TABLE.lock();
            if (op & 8) != 0 {
                if tbl.get(&path).map(|&(p, _)| p == pid).unwrap_or(false) {
                    tbl.remove(&path);
                }
                0
            } else {
                let excl = (op & 2) != 0;
                if let Some(&(owner, owner_excl)) = tbl.get(&path) {
                    if owner != pid && (excl || owner_excl) {
                        return -errno::EAGAIN as isize;
                    }
                }
                tbl.insert(path, (pid, excl));
                0
            }
        }
        SYS_STATVFS => {
            let (blocks, bfree, files, ffree) = match fs::with_fs(|fs| fs.space()) {
                Ok(v) => v,
                Err(e) => return e as isize,
            };
            let abi = StatVfsAbi {
                bsize: 4096,
                frsize: 4096,
                blocks,
                bfree,
                bavail: bfree,
                files,
                ffree,
            };
            match write_user_struct(proc, a0 as u64, &abi) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_FD_PATH => {
            let file = match get_file(proc, a0 as i32) {
                Ok(f) => f,
                Err(e) => return e as isize,
            };
            let rel = match file.identity().and_then(|id| id.path) {
                Some(p) => String::from(p.as_str()),
                None => return -errno::EBADF as isize,
            };
            let full = if rel.is_empty() {
                String::from("/rw")
            } else {
                alloc::format!("/rw/{}", rel)
            };
            let bytes = full.as_bytes();
            let cap = a2;
            if cap < bytes.len() {
                return -errno::EINVAL as isize;
            }
            if let Err(e) = UserPtr::<u8, Out>::new(a1 as u64).write_array(proc, bytes) {
                return e as isize;
            }
            bytes.len() as isize
        }
        SYS_DUP => {
            let mut p = proc.lock();
            match p.admit_fd_add(1) {
                Err(e) => e as isize,
                Ok(()) => match p.fds.dup(a0 as i32) {
                    Ok(fd) => {
                        p.sync_account();
                        fd as isize
                    }
                    Err(e) => e as isize,
                },
            }
        }
        SYS_DUP2 => {
            let oldfd = a0 as i32;
            let newfd = a1 as i32;
            let res = {
                let mut p = proc.lock();
                if p.fds.get(oldfd).is_none() {
                    Err(-errno::EBADF)
                } else {
                    let add = if p.fds.contains(newfd) { 0 } else { 1 };
                    match p.admit_fd_add(add) {
                        Err(e) => Err(e),
                        Ok(()) => match p.fds.dup2_replacing(oldfd, newfd) {
                            Ok((fd, old)) => {
                                p.sync_account();
                                Ok((fd, old))
                            }
                            Err(e) => Err(e),
                        },
                    }
                }
            };
            match res {
                Ok((fd, old_entry)) => {
                    drop(old_entry);
                    fd as isize
                }
                Err(e) => e as isize,
            }
        }
        SYS_PIPE => {
            let ptr = a0 as u64;
            let flags = a1 as u32 & (OpenFlags::NONBLOCK.0);
            if let Err(e) = UserPtr::<PipeFdsAbi, Out>::new(ptr).ensure(proc) {
                return e as isize;
            }
            let ends = match Pipe::new_with_flags(Pipe::DEFAULT_CAPACITY, flags) {
                Ok(e) => e,
                Err(e) => return e as isize,
            };
            let (rfd, wfd, failed_entry): (
                Result<i32, i32>,
                Result<i32, i32>,
                Option<fileobj::FdEntry>,
            ) = {
                let mut p = proc.lock();
                if let Err(e) = p.admit_fd_add(2) {
                    (Err(e), Ok(0), None)
                } else {
                    let r = p.fds.insert(ends.read.clone(), false);
                    match r {
                        Ok(rfd) => match p.fds.insert(ends.write.clone(), false) {
                            Ok(wfd) => {
                                p.sync_account();
                                (Ok(rfd), Ok(wfd), None)
                            }
                            Err(e) => {
                                let old = p.fds.remove(rfd);
                                p.sync_account();
                                (Err(e), Ok(0), old)
                            }
                        },
                        Err(e) => (Err(e), Ok(0), None),
                    }
                }
            };
            drop(ends);
            drop(failed_entry);
            let (Ok(read_fd), Ok(write_fd)) = (rfd, wfd) else {
                return match rfd {
                    Err(e) => e as isize,
                    Ok(_) => match wfd {
                        Err(e) => e as isize,
                        Ok(_) => 0,
                    },
                };
            };
            let abi = PipeFdsAbi { read_fd, write_fd };
            match write_user_struct(proc, ptr, &abi) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_POLL => {
            let fds_ptr = a0 as u64;
            let nfds = a1;
            let timeout_ms = a2 as i64;
            if nfds > 64 {
                return -errno::EINVAL as isize;
            }
            let mut entries = vec![
                PollFdAbi {
                    fd: 0,
                    _pad: 0,
                    events: 0,
                    revents: 0,
                };
                nfds
            ];
            if nfds > 0 {
                if let Err(e) =
                    UserPtr::<PollFdAbi, In>::new(fds_ptr).read_array(proc, &mut entries)
                {
                    return e as isize;
                }
                for ent in entries.iter_mut() {
                    ent.revents = 0;
                }
            }
            let now = task::monotonic_ns();
            let deadline = if timeout_ms < 0 {
                Deadline::Infinite
            } else if timeout_ms == 0 {
                Deadline::at(now)
            } else {
                Deadline::at(now.saturating_add((timeout_ms as u64).saturating_mul(1_000_000)))
            };
            loop {
                let mut ready_count = 0usize;
                let mut events_keep: Vec<Arc<fileobj::EventState>> = Vec::new();
                let mut interests: Vec<EventMask> = Vec::new();
                for ent in entries.iter_mut() {
                    if ent.fd < 0 {
                        ent.revents = 0;
                        continue;
                    }
                    let file = match get_file(proc, ent.fd) {
                        Ok(f) => f,
                        Err(_) => {
                            ent.revents = POLL_ERROR;
                            ready_count += 1;
                            continue;
                        }
                    };
                    let want_raw = EventMask::from_bits(ent.events | POLL_PEER_CLOSED | POLL_ERROR);
                    let ready = file.poll_events().intersection(want_raw);
                    ent.revents = ready.bits();
                    if ready.is_empty() {
                        let interest = EventMask::from_bits(ent.events)
                            .union(EventMask::PEER_CLOSED | EventMask::ERROR)
                            .intersection(file.access_event_mask());
                        if !interest.is_empty() {
                            if let Some(ev) = file.wait_state() {
                                events_keep.push(ev);
                                interests.push(interest);
                            }
                        }
                    } else {
                        ready_count += 1;
                    }
                }
                let expired = timeout_ms == 0
                    || (timeout_ms > 0
                        && task::monotonic_ns() >= deadline_at_ns(now, timeout_ms as u64));
                if ready_count > 0 || expired {
                    if let Err(e) = write_poll_revents(proc, fds_ptr, &entries) {
                        return e as isize;
                    }
                    return ready_count as isize;
                }
                if events_keep.is_empty() {
                    if timeout_ms < 0 {
                        // No event source and infinite timeout: nothing can ever wake us.
                        if let Err(e) = write_poll_revents(proc, fds_ptr, &entries) {
                            return e as isize;
                        }
                        return -errno::EINVAL as isize;
                    }
                    let target_ns = deadline_at_ns(now, timeout_ms as u64);
                    if task::monotonic_ns() < target_ns {
                        task::sleep_until_ns(target_ns);
                    }
                    if let Err(e) = write_poll_revents(proc, fds_ptr, &entries) {
                        return e as isize;
                    }
                    return 0;
                }
                let targets: Vec<(&fileobj::EventState, EventMask)> = events_keep
                    .iter()
                    .zip(interests.iter())
                    .map(|(ev, mask)| (ev.as_ref(), *mask))
                    .collect();
                match task::wait_events_current_multi(&targets, deadline) {
                    Ok(_) => continue,
                    Err(WaitError::TimedOut) => {
                        for ent in entries.iter_mut() {
                            ent.revents = 0;
                        }
                        if let Err(e) = write_poll_revents(proc, fds_ptr, &entries) {
                            return e as isize;
                        }
                        return 0;
                    }
                    Err(WaitError::Canceled) => return -errno::EINTR as isize,
                }
            }
        }
        SYS_FCNTL => {
            let fd = a0 as i32;
            let cmd = a1 as u32;
            match cmd {
                F_GETFD => {
                    let p = proc.lock();
                    match p.fds.is_cloexec(fd) {
                        Ok(c) => {
                            if c {
                                FD_CLOEXEC as isize
                            } else {
                                0
                            }
                        }
                        Err(e) => e as isize,
                    }
                }
                F_SETFD => {
                    let mut p = proc.lock();
                    match p.fds.set_cloexec(fd, (a2 as u32 & FD_CLOEXEC) != 0) {
                        Ok(()) => 0,
                        Err(e) => e as isize,
                    }
                }
                F_GETFL => {
                    let file = match get_file(proc, fd) {
                        Ok(f) => f,
                        Err(e) => return e as isize,
                    };
                    file.flags().bits() as isize
                }
                F_SETFL => {
                    let file = match get_file(proc, fd) {
                        Ok(f) => f,
                        Err(e) => return e as isize,
                    };
                    let raw = a2 as u32;
                    let cur = file.flags().bits();
                    let keep = cur & !OpenFlags::NONBLOCK.0;
                    file.set_flags(OpenFlags::from_raw(keep | (raw & OpenFlags::NONBLOCK.0)));
                    0
                }
                _ => -errno::EINVAL as isize,
            }
        }
        SYS_UDP_OPEN => match crate::net::udp_open() {
            Ok(id) => {
                let events = match crate::net::udp_event_state(id) {
                    Some(e) => e,
                    None => {
                        let _ = crate::net::udp_close(id);
                        return -errno::EIO as isize;
                    }
                };
                let ops: Arc<dyn FileOps> = Arc::new(objects::UdpSocketOps::new(id, events));
                let file = OpenFile::new(ops, OpenFlags::RDWR);
                let fd_res = {
                    let mut p = proc.lock();
                    if let Err(e) = p.admit_fd_add(1) {
                        Err(e)
                    } else {
                        match p.fds.insert(file, false) {
                            Ok(fd) => {
                                p.sync_account();
                                Ok(fd)
                            }
                            Err(e) => Err(e),
                        }
                    }
                };
                match fd_res {
                    Ok(fd) => fd as isize,
                    Err(e) => {
                        let _ = crate::net::udp_close(id);
                        e as isize
                    }
                }
            }
            Err(e) => e as isize,
        },
        SYS_UDP_BIND => {
            let sock_id = match udp_sock_id_for_fd(proc, a0 as i32) {
                Ok(id) => id,
                Err(e) => return e as isize,
            };
            if a1 > u16::MAX as usize {
                return -errno::EINVAL as isize;
            }
            match crate::net::udp_bind(sock_id, a1 as u16) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_UDP_SENDTO => {
            let sock_id = match udp_sock_id_for_fd(proc, a0 as i32) {
                Ok(id) => id,
                Err(e) => return e as isize,
            };
            if a1 > u32::MAX as usize || a2 > u16::MAX as usize {
                return -errno::EINVAL as isize;
            }
            let dst_ip = (a1 as u32).to_be_bytes();
            let dst_port = a2 as u16;
            let len = a4.min(1472);
            let mut kbuf = vec![0u8; len];
            if len > 0 {
                if let Err(e) = UserPtr::<u8, In>::new(a3 as u64).read_array(proc, &mut kbuf) {
                    return e as isize;
                }
            }
            match crate::net::udp_sendto(sock_id, dst_ip, dst_port, &kbuf) {
                Ok(n) => n as isize,
                Err(e) => e as isize,
            }
        }
        SYS_UDP_RECVFROM => {
            let sock_id = match udp_sock_id_for_fd(proc, a0 as i32) {
                Ok(id) => id,
                Err(e) => return e as isize,
            };
            let len = a2.min(1500);
            let timeout_ms = a3 as u64;
            let mut kbuf = vec![0u8; len.max(1)];
            match crate::net::udp_recvfrom(sock_id, &mut kbuf[..len], timeout_ms) {
                Ok((n, src_ip, src_port)) => {
                    if n > 0 {
                        if let Err(e) =
                            UserPtr::<u8, Out>::new(a1 as u64).write_array(proc, &kbuf[..n])
                        {
                            return e as isize;
                        }
                    }
                    if a4 != 0 {
                        let peer = UdpPeerAbi {
                            ip: src_ip,
                            port: src_port,
                            _pad: 0,
                        };
                        if let Err(e) = write_user_struct(proc, a4 as u64, &peer) {
                            return e as isize;
                        }
                    }
                    n as isize
                }
                Err(e) => e as isize,
            }
        }
        SYS_UDP_CLOSE => match close_entry(proc, a0 as i32) {
            Ok(entry) => {
                drop(entry);
                0
            }
            Err(e) => e as isize,
        },
        SYS_UDP_GETSOCKNAME => {
            let sock_id = match udp_sock_id_for_fd(proc, a0 as i32) {
                Ok(id) => id,
                Err(e) => return e as isize,
            };
            match crate::net::udp_getsockname(sock_id) {
                Ok((ip, port)) => {
                    let peer = UdpPeerAbi { ip, port, _pad: 0 };
                    match write_user_struct(proc, a1 as u64, &peer) {
                        Ok(()) => 0,
                        Err(e) => e as isize,
                    }
                }
                Err(e) => e as isize,
            }
        }
        SYS_UDP_POLL => {
            let count = a1.min(64);
            let timeout_ms = a2 as u64;
            let mut ids = vec![0u32; count];
            if count > 0 {
                if let Err(e) = UserPtr::<u32, In>::new(a0 as u64).read_array(proc, &mut ids) {
                    return e as isize;
                }
            }
            let now = task::monotonic_ns();
            let deadline = if timeout_ms == 0 {
                Deadline::at(now)
            } else {
                Deadline::at(now.saturating_add(timeout_ms.saturating_mul(1_000_000)))
            };
            loop {
                let mut ready_mask = 0u64;
                let mut events_keep: Vec<Arc<fileobj::EventState>> = Vec::with_capacity(count);
                for (idx, &fd) in ids.iter().enumerate() {
                    let Ok(file) = get_file(proc, fd as i32) else {
                        continue;
                    };
                    let Some(sock_id) = file.udp_socket_id() else {
                        continue;
                    };
                    let mask = crate::net::udp_ready(sock_id).unwrap_or(EventMask::NONE);
                    if mask.contains(EventMask::READABLE) {
                        ready_mask |= 1u64 << idx;
                    } else if let Some(ev) = file.wait_state() {
                        events_keep.push(ev);
                    }
                }
                if ready_mask != 0 || timeout_ms == 0 {
                    return ready_mask as isize;
                }
                if events_keep.is_empty() {
                    return 0;
                }
                let mask = EventMask::READABLE | EventMask::PEER_CLOSED | EventMask::ERROR;
                let targets: Vec<(&fileobj::EventState, EventMask)> =
                    events_keep.iter().map(|ev| (ev.as_ref(), mask)).collect();
                match task::wait_events_current_multi(&targets, deadline) {
                    Ok(_) => continue,
                    Err(WaitError::TimedOut) => return 0,
                    Err(WaitError::Canceled) => return -errno::EINTR as isize,
                }
            }
        }
        SYS_SPAWN => {
            let path = match read_user_path(proc, a0 as u64, a1) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            let spec = match read_user_struct::<SpawnSpecAbi>(proc, a2 as u64) {
                Ok(s) => s,
                Err(e) => return e as isize,
            };
            if spec.argv_count > 64 || spec.envp_count > 64 || spec.actions_count > 32 {
                return -errno::EINVAL as isize;
            }
            let mut argv = match read_user_str_ref_array(proc, spec.argv_ptr, spec.argv_count) {
                Ok(v) => v,
                Err(e) => return e as isize,
            };
            if argv.is_empty() {
                argv.push(path.clone());
            }
            let envp = if spec.envp_ptr == 0 && spec.envp_count == 0 {
                None
            } else {
                match read_user_str_ref_array(proc, spec.envp_ptr, spec.envp_count) {
                    Ok(v) => Some(v),
                    Err(e) => return e as isize,
                }
            };
            let cwd = if spec.cwd_ptr == 0 && spec.cwd_len == 0 {
                None
            } else {
                match read_user_string(proc, spec.cwd_ptr, spec.cwd_len as usize) {
                    Ok(s) => Some(s),
                    Err(e) => return e as isize,
                }
            };
            let actions_count = spec.actions_count as usize;
            let mut raw_actions = vec![
                SpawnFdActionAbi {
                    kind: 0,
                    flags: 0,
                    fd: 0,
                    src_fd: 0,
                    mode: 0,
                    _pad: 0,
                    path_ptr: 0,
                    path_len: 0,
                    _pad2: 0,
                };
                actions_count
            ];
            if actions_count > 0 {
                if let Err(e) = UserPtr::<SpawnFdActionAbi, In>::new(spec.actions_ptr)
                    .read_array(proc, &mut raw_actions)
                {
                    return e as isize;
                }
            }
            let mut actions: Vec<task::SpawnFdAction> = Vec::with_capacity(actions_count);
            for act in raw_actions {
                match act.kind {
                    SPAWN_FD_CLOSE => actions.push(task::SpawnFdAction::Close(act.fd)),
                    SPAWN_FD_DUP2 => actions.push(task::SpawnFdAction::Dup2 {
                        oldfd: act.src_fd,
                        newfd: act.fd,
                    }),
                    SPAWN_FD_OPEN => {
                        let apath =
                            match read_user_string(proc, act.path_ptr, act.path_len as usize) {
                                Ok(s) => s,
                                Err(e) => return e as isize,
                            };
                        let backend_flags = act.flags & !fs::open_flags::O_CLOEXEC;
                        actions.push(task::SpawnFdAction::Open {
                            newfd: act.fd,
                            path: apath,
                            flags: backend_flags,
                            mode: act.mode,
                        });
                    }
                    _ => return -errno::EINVAL as isize,
                }
            }
            let req = task::SpawnRequest {
                path,
                argv,
                envp,
                cwd,
                actions,
                parent: Some(proc.clone()),
            };
            match task::spawn_process(req) {
                Ok(pid) => pid as isize,
                Err(e) => e as isize,
            }
        }
        SYS_WAIT => {
            let pid_arg = a0 as i64;
            let target_pid = if pid_arg <= 0 {
                u64::MAX
            } else {
                pid_arg as u64
            };
            let status_ptr = a1 as u64;
            let nohang = (a2 as u32 & WNOHANG) != 0;
            let parent_pid = proc.lock().pid;
            match task::wait_child(parent_pid, target_pid, nohang) {
                Ok(Some((cpid, code))) => {
                    if status_ptr != 0 {
                        if let Err(e) = write_user_struct(proc, status_ptr, &code) {
                            return e as isize;
                        }
                    }
                    cpid as isize
                }
                Ok(None) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_KILL => {
            let pid = a0 as u64;
            let sig = a1 as u32;
            match task::kill_pid(pid, sig) {
                Ok(()) => 0,
                Err(e) => e as isize,
            }
        }
        SYS_GETPPID => proc.lock().parent_pid as isize,
        SYS_SIGACTION => {
            let sig = a0 as u32;
            if sig == 0 || sig > 64 || sig == SIGKILL {
                return -errno::EINVAL as isize;
            }
            if a2 != 0 {
                let cur = proc
                    .lock()
                    .sig_actions
                    .get(&sig)
                    .copied()
                    .map(|a| SigActionAbi {
                        handler: a.handler,
                        restorer: a.restorer,
                        flags: a.flags,
                        mask: a.mask,
                    })
                    .unwrap_or(SigActionAbi {
                        handler: SIG_DFL,
                        restorer: 0,
                        flags: 0,
                        mask: 0,
                    });
                if let Err(e) = write_user_struct(proc, a2 as u64, &cur) {
                    return e as isize;
                }
            }
            if a1 != 0 {
                let act = match read_user_struct::<SigActionAbi>(proc, a1 as u64) {
                    Ok(v) => v,
                    Err(e) => return e as isize,
                };
                if act.handler > 1 && act.restorer == 0 {
                    return -errno::EINVAL as isize;
                }
                proc.lock().sig_actions.insert(
                    sig,
                    task::SigAction {
                        handler: act.handler,
                        restorer: act.restorer,
                        flags: act.flags,
                        mask: act.mask & !(1u32 << (9 - 1)),
                    },
                );
            }
            0
        }
        SYS_SIGPROCMASK => match task::update_sigmask(a0 as u32, a1 as u32) {
            Ok(old) => old as isize,
            Err(e) => e as isize,
        },
        SYS_CONSOLE_WRITE => {
            let len = a1.min(MAX_USER_TRANSFER_BYTES);
            if len == 0 {
                return 0;
            }
            let mut kbuf = vec![0u8; len];
            if let Err(e) = UserPtr::<u8, In>::new(a0 as u64).read_array(proc, &mut kbuf) {
                return e as isize;
            }
            uart::write_bytes(&kbuf);
            len as isize
        }
        SYS_CONSOLE_READ => {
            let len = a1.min(1024);
            if len == 0 {
                return 0;
            }
            let dst = UserPtr::<u8, Out>::new(a0 as u64);
            if let Err(e) = dst.ensure(proc) {
                return e as isize;
            }
            let b = task::wait_uart_rx();
            match dst.write_array(proc, &[b]) {
                Ok(()) => 1,
                Err(e) => e as isize,
            }
        }
        SYS_GETRANDOM => {
            let len = a1.min(4096);
            if len == 0 {
                return 0;
            }
            let mut kbuf = vec![0u8; len];
            let mut s = RNG_STATE.load(Ordering::Relaxed) ^ crate::arch::rdtime();
            for chunk in kbuf.chunks_mut(8) {
                s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = s;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let b = z.to_le_bytes();
                chunk.copy_from_slice(&b[..chunk.len()]);
            }
            RNG_STATE.store(s, Ordering::Relaxed);
            match UserPtr::<u8, Out>::new(a0 as u64).write_array(proc, &kbuf) {
                Ok(()) => len as isize,
                Err(e) => e as isize,
            }
        }
        _ => enosys(nr, proc),
    }
}

#[inline]
fn deadline_at_ns(start_ns: u64, timeout_ms: u64) -> u64 {
    start_ns.saturating_add(timeout_ms.saturating_mul(1_000_000))
}
