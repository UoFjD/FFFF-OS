//! Minimal pseudo filesystem for `/dev` and `/proc/self`.
//!
//! The pseudo tree is mounted beside `/rw` (never inside the `OverlayFs`
//! backend).  Paths under `/dev` and `/proc` are canonicalized into an
//! internal `@pseudo:/dev/...` key by `fs::normalize_rw_path`, so the existing
//! `FsHandle`/`OpenFile`/`FileOps` pipeline (`objects::OverlayFileOps`) can
//! carry handles for both backends without touching syscall dispatch.
//!
//! Exposed nodes (deliberately minimal):
//!
//! * `/dev` (dir): `null` (read EOF, write discard), `zero` (read zeros,
//!   write discard), `console` (UART RX/TX, non-blocking reads return EAGAIN).
//! * `/proc` (dir) / `/proc/self` (dir):
//!   - `status`: dynamic read-only text with pid/ppid/name/state/threads/fd
//!     count/cwd/env/memory accounting/uptime;
//!   - `cmdline`: read-only NUL-terminated process name (the kernel
//!     `ProcessInner` keeps `name` but not the original argv, see shell documentation);
//!   - `fd` (dir): one entry per open descriptor number (for the kernel shell
//!     task the logical stdio descriptors 0/1/2 are listed).
//!
//! `/proc` files are read-only: write/create/truncate opens fail with
//! `-EACCES`; mutating directory operations (`mkdir`/`rmdir`/`unlink`/`rename`)
//! on the pseudo namespace fail with `-EROFS`.  `/dev` handles are allowed to
//! be opened for read/write and discard or act as described above; seek and
//! truncate on non-seekable devices report `-EINVAL`.
//!
//! Dynamic proc files report a conservative `FileStat.size` of 4096 bytes so
//! the generic `fs::read_all` helper (which sizes its buffer from `stat`)
//! reads them to EOF correctly even though their generated text may change
//! length between `stat` and `read`.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::drivers::uart;
use crate::errno;
use crate::fs::{open_flags, DirEntry, FileKind, FileStat, FsHandle};
use crate::mm::{buddy, heap};
use crate::task::TaskMutex;

/// Internal canonical-key prefix used between `normalize_rw_path` and the
/// `/rw` overlay backend selection in `fs/mod.rs`.
pub const PREFIX: &str = "@pseudo:";

/// Handles in this range belong to the pseudo backend; overlay handles start
/// at 1 and are never expected to collide.
pub const HANDLE_BASE: u32 = 0x8000_0000;

/// Conservative size reported for dynamically generated `/proc` files.
pub const MAX_PROC_FILE_BYTES: u64 = 4096;

const INODE_DEV_DIR: u64 = 0x5053_0001;
const INODE_DEV_NULL: u64 = 0x5053_0002;
const INODE_DEV_ZERO: u64 = 0x5053_0003;
const INODE_DEV_CONSOLE: u64 = 0x5053_0004;
const INODE_PROC_DIR: u64 = 0x5053_0010;
const INODE_PROC_SELF: u64 = 0x5053_0011;
const INODE_PROC_STATUS: u64 = 0x5053_0012;
const INODE_PROC_CMDLINE: u64 = 0x5053_0013;
const INODE_PROC_FD: u64 = 0x5053_0014;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    DevDir,
    DevNull,
    DevZero,
    DevConsole,
    ProcDir,
    ProcSelfDir,
    ProcStatus,
    ProcCmdline,
    ProcFdDir,
}

impl NodeKind {
    fn is_dir(self) -> bool {
        matches!(
            self,
            NodeKind::DevDir | NodeKind::ProcDir | NodeKind::ProcSelfDir | NodeKind::ProcFdDir
        )
    }

    fn is_proc(self) -> bool {
        matches!(
            self,
            NodeKind::ProcDir
                | NodeKind::ProcSelfDir
                | NodeKind::ProcStatus
                | NodeKind::ProcCmdline
                | NodeKind::ProcFdDir
        )
    }

    fn inode(self) -> u64 {
        match self {
            NodeKind::DevDir => INODE_DEV_DIR,
            NodeKind::DevNull => INODE_DEV_NULL,
            NodeKind::DevZero => INODE_DEV_ZERO,
            NodeKind::DevConsole => INODE_DEV_CONSOLE,
            NodeKind::ProcDir => INODE_PROC_DIR,
            NodeKind::ProcSelfDir => INODE_PROC_SELF,
            NodeKind::ProcStatus => INODE_PROC_STATUS,
            NodeKind::ProcCmdline => INODE_PROC_CMDLINE,
            NodeKind::ProcFdDir => INODE_PROC_FD,
        }
    }

    fn mode(self) -> u32 {
        if self.is_dir() {
            0o555
        } else if self.is_proc() {
            0o444
        } else {
            0o666
        }
    }

    fn size(self) -> u64 {
        match self {
            NodeKind::ProcStatus | NodeKind::ProcCmdline => MAX_PROC_FILE_BYTES,
            _ => 0,
        }
    }
}

fn classify(path: &str) -> Option<NodeKind> {
    Some(match path {
        "/dev" => NodeKind::DevDir,
        "/dev/null" => NodeKind::DevNull,
        "/dev/zero" => NodeKind::DevZero,
        "/dev/console" => NodeKind::DevConsole,
        "/proc" => NodeKind::ProcDir,
        "/proc/self" => NodeKind::ProcSelfDir,
        "/proc/self/status" => NodeKind::ProcStatus,
        "/proc/self/cmdline" => NodeKind::ProcCmdline,
        "/proc/self/fd" => NodeKind::ProcFdDir,
        _ => return None,
    })
}

/// Recognize a raw absolute path in the pseudo namespace (`/dev...` or
/// `/proc...`) and return its lexically normalized canonical form, or `None`
/// for every `/rw` path.
pub fn recognize(raw: &str) -> Option<String> {
    if raw.len() > 512 {
        return None;
    }
    let starts_dev = raw == "/dev" || raw.starts_with("/dev/");
    let starts_proc = raw == "/proc" || raw.starts_with("/proc/");
    if !starts_dev && !starts_proc {
        return None;
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    if segs.is_empty() {
        return None;
    }
    if segs[0] != "dev" && segs[0] != "proc" {
        // Escaped the pseudo namespace via `..`; treat as a non-pseudo path
        // so `/dev/../etc` follows the normal `/rw` rejection rules.
        return None;
    }
    let mut out = String::new();
    for seg in segs {
        out.push('/');
        out.push_str(seg);
    }
    Some(out)
}

pub fn is_handle(handle: FsHandle) -> bool {
    (handle & HANDLE_BASE) != 0
}

struct PseudoHandle {
    path: String,
    kind: NodeKind,
    flags: u32,
    cursor: u64,
}

static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static HANDLES: TaskMutex<BTreeMap<u32, PseudoHandle>> = TaskMutex::new(BTreeMap::new());

fn handle_id(handle: FsHandle) -> Option<u32> {
    if is_handle(handle) {
        Some(handle & !HANDLE_BASE)
    } else {
        None
    }
}

fn make_stat(kind: NodeKind) -> FileStat {
    FileStat {
        file_id: kind.inode(),
        size: kind.size(),
        mode: kind.mode(),
        kind: if kind.is_dir() {
            FileKind::Dir as u8
        } else {
            FileKind::File as u8
        },
        _pad: [0; 3],
    }
}

pub fn stat_path(path: &str) -> Result<FileStat, i32> {
    let kind = classify(path).ok_or(-errno::ENOENT)?;
    Ok(make_stat(kind))
}

/// Snapshot of the pseudo-current process. User processes come from the
/// current `ProcessInner`; the kernel shell task (no `ProcessRef`) reports a
/// logical pid 0 with stdio descriptors 0/1/2.
struct ProcSnapshot {
    pid: u64,
    ppid: u64,
    name: String,
    state: &'static str,
    threads: usize,
    fds: Vec<i32>,
    cwd: String,
    env: Vec<String>,
    mapped_pages: usize,
    clean_pages: usize,
    file_faults: u64,
    reclaimed: u64,
}

fn snapshot() -> ProcSnapshot {
    if let Some(proc) = crate::task::current_process() {
        let p = proc.lock();
        let state = if p.exit_code.is_some() {
            "Z"
        } else if p.killed {
            "T"
        } else {
            "R"
        };
        let fds = p.fds.iter().map(|(fd, _)| fd).collect();
        let mapped_pages = p.space.mapped_pages();
        ProcSnapshot {
            pid: p.pid,
            ppid: p.parent_pid,
            name: p.name.clone(),
            state,
            threads: p.live_threads,
            fds,
            cwd: p.cwd.clone(),
            env: p.envp.clone(),
            mapped_pages,
            clean_pages: p.account.usage.clean_file_pages,
            file_faults: p.account.usage.file_faults,
            reclaimed: p.account.usage.reclaimed_file_pages,
        }
    } else {
        ProcSnapshot {
            pid: 0,
            ppid: 0,
            name: "shell".to_string(),
            state: "R",
            threads: 1,
            fds: vec![0, 1, 2],
            cwd: "/rw".to_string(),
            env: Vec::new(),
            mapped_pages: 0,
            clean_pages: 0,
            file_faults: 0,
            reclaimed: 0,
        }
    }
}

fn status_content() -> String {
    let snap = snapshot();
    let bs = buddy::stats();
    let hs = heap::stats();
    let env_joined = snap.env.join(" ");
    let uptime_ms = crate::task::monotonic_ns() / 1_000_000;
    let mut s = String::new();
    s.push_str(&format!("Name:\t{}\n", snap.name));
    s.push_str(&format!("State:\t{}\n", snap.state));
    s.push_str(&format!("Pid:\t{}\n", snap.pid));
    s.push_str(&format!("PPid:\t{}\n", snap.ppid));
    s.push_str(&format!("Threads:\t{}\n", snap.threads));
    s.push_str(&format!("FDs:\t{}\n", snap.fds.len()));
    s.push_str(&format!("Cwd:\t{}\n", snap.cwd));
    s.push_str(&format!("EnvCount:\t{}\n", snap.env.len()));
    s.push_str(&format!("Env:\t{}\n", env_joined));
    s.push_str(&format!("MappedPages:\t{}\n", snap.mapped_pages));
    s.push_str(&format!("CleanFilePages:\t{}\n", snap.clean_pages));
    s.push_str(&format!("FileFaults:\t{}\n", snap.file_faults));
    s.push_str(&format!("ReclaimedFilePages:\t{}\n", snap.reclaimed));
    s.push_str(&format!("MemTotalPages:\t{}\n", bs.total_pages));
    s.push_str(&format!("MemFreePages:\t{}\n", bs.free_pages));
    s.push_str(&format!("HeapLiveAllocs:\t{}\n", hs.live_allocs));
    s.push_str(&format!("HeapLiveBytes:\t{}\n", hs.live_bytes));
    s.push_str(&format!("UptimeMs:\t{}\n", uptime_ms));
    s
}

fn cmdline_content() -> String {
    let snap = snapshot();
    let mut s = snap.name;
    s.push('\0');
    s
}

fn content_for(kind: NodeKind) -> Option<String> {
    match kind {
        NodeKind::ProcStatus => Some(status_content()),
        NodeKind::ProcCmdline => Some(cmdline_content()),
        _ => None,
    }
}

pub fn readdir_path(path: &str) -> Result<Vec<DirEntry>, i32> {
    let kind = classify(path).ok_or(-errno::ENOENT)?;
    let mut out = Vec::new();
    match kind {
        NodeKind::DevDir => {
            for name in ["null", "zero", "console"] {
                out.push(DirEntry {
                    name: String::from(name),
                    kind: FileKind::File,
                    size: 0,
                });
            }
        }
        NodeKind::ProcDir => {
            out.push(DirEntry {
                name: String::from("self"),
                kind: FileKind::Dir,
                size: 0,
            });
        }
        NodeKind::ProcSelfDir => {
            out.push(DirEntry {
                name: String::from("status"),
                kind: FileKind::File,
                size: MAX_PROC_FILE_BYTES,
            });
            out.push(DirEntry {
                name: String::from("cmdline"),
                kind: FileKind::File,
                size: MAX_PROC_FILE_BYTES,
            });
            out.push(DirEntry {
                name: String::from("fd"),
                kind: FileKind::Dir,
                size: 0,
            });
        }
        NodeKind::ProcFdDir => {
            for fd in snapshot().fds {
                out.push(DirEntry {
                    name: format!("{}", fd),
                    kind: FileKind::File,
                    size: 0,
                });
            }
        }
        other if other.is_dir() => {}
        _ => return Err(-errno::ENOTDIR),
    }
    Ok(out)
}

fn open_check(kind: NodeKind, flags: u32) -> Result<(), i32> {
    let acc = flags & open_flags::O_ACCMODE;
    let wants_write = acc == open_flags::O_WRONLY || acc == open_flags::O_RDWR;
    if kind.is_dir() {
        if wants_write || (flags & (open_flags::O_CREAT | open_flags::O_TRUNC)) != 0 {
            return Err(-errno::EISDIR);
        }
        return Ok(());
    }
    if kind.is_proc() {
        if wants_write
            || (flags & (open_flags::O_CREAT | open_flags::O_TRUNC | open_flags::O_APPEND)) != 0
        {
            return Err(-errno::EACCES);
        }
        return Ok(());
    }
    // /dev devices accept read/write/create/truncate/append; writes are
    // discarded or forwarded to the console.
    Ok(())
}

pub fn open_path(path: &str, flags: u32, _mode: u32) -> Result<FsHandle, i32> {
    let kind = classify(path).ok_or(-errno::ENOENT)?;
    open_check(kind, flags)?;
    let idx = loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id >= HANDLE_BASE {
            NEXT_ID.store(1, Ordering::Relaxed);
            continue;
        }
        if !HANDLES.lock().contains_key(&id) {
            break id;
        }
    };
    HANDLES.lock().insert(
        idx,
        PseudoHandle {
            path: String::from(path),
            kind,
            flags,
            cursor: 0,
        },
    );
    Ok(idx | HANDLE_BASE)
}

pub fn close(handle: FsHandle) -> Result<(), i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    HANDLES.lock().remove(&id).map(|_| ()).ok_or(-errno::EBADF)
}

fn can_read(flags: u32) -> bool {
    (flags & open_flags::O_ACCMODE) != open_flags::O_WRONLY
}

fn can_write(flags: u32) -> bool {
    let acc = flags & open_flags::O_ACCMODE;
    acc == open_flags::O_WRONLY || acc == open_flags::O_RDWR
}

fn read_at_kind(kind: NodeKind, cursor: u64, buf: &mut [u8]) -> Result<usize, i32> {
    if buf.is_empty() {
        return Ok(0);
    }
    match kind {
        NodeKind::DevNull => Ok(0),
        NodeKind::DevZero => {
            buf.fill(0);
            Ok(buf.len())
        }
        NodeKind::DevConsole => match uart::try_pop_rx() {
            Some(b) => {
                buf[0] = b;
                Ok(1)
            }
            None => Err(-errno::EAGAIN),
        },
        NodeKind::ProcStatus | NodeKind::ProcCmdline => {
            let content = content_for(kind).unwrap_or_default();
            let bytes = content.as_bytes();
            let off = usize::try_from(cursor).map_err(|_| -errno::EINVAL)?;
            if off >= bytes.len() {
                return Ok(0);
            }
            let n = (bytes.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&bytes[off..off + n]);
            Ok(n)
        }
        other if other.is_dir() => Err(-errno::EISDIR),
        _ => Err(-errno::ENODEV),
    }
}

fn write_at_kind(kind: NodeKind, buf: &[u8]) -> Result<usize, i32> {
    match kind {
        NodeKind::DevNull | NodeKind::DevZero => Ok(buf.len()),
        NodeKind::DevConsole => {
            uart::write_bytes(buf);
            Ok(buf.len())
        }
        other if other.is_dir() => Err(-errno::EISDIR),
        _ => Err(-errno::EACCES),
    }
}

pub fn read(handle: FsHandle, buf: &mut [u8]) -> Result<usize, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let (kind, cursor, flags) = {
        let tbl = HANDLES.lock();
        let h = tbl.get(&id).ok_or(-errno::EBADF)?;
        (h.kind, h.cursor, h.flags)
    };
    if !can_read(flags) {
        return Err(-errno::EBADF);
    }
    let n = read_at_kind(kind, cursor, buf)?;
    if n > 0 {
        if let Some(h) = HANDLES.lock().get_mut(&id) {
            h.cursor = h.cursor.saturating_add(n as u64);
        }
    }
    Ok(n)
}

pub fn pread(handle: FsHandle, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let (kind, flags) = {
        let tbl = HANDLES.lock();
        let h = tbl.get(&id).ok_or(-errno::EBADF)?;
        (h.kind, h.flags)
    };
    if !can_read(flags) {
        return Err(-errno::EBADF);
    }
    read_at_kind(kind, offset, buf)
}

pub fn write(handle: FsHandle, buf: &[u8]) -> Result<usize, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let (kind, flags) = {
        let tbl = HANDLES.lock();
        let h = tbl.get(&id).ok_or(-errno::EBADF)?;
        (h.kind, h.flags)
    };
    if !can_write(flags) {
        return Err(-errno::EBADF);
    }
    let n = write_at_kind(kind, buf)?;
    if n > 0 {
        if let Some(h) = HANDLES.lock().get_mut(&id) {
            h.cursor = h.cursor.saturating_add(n as u64);
        }
    }
    Ok(n)
}

pub fn pwrite(handle: FsHandle, _offset: u64, buf: &[u8]) -> Result<usize, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let (kind, flags) = {
        let tbl = HANDLES.lock();
        let h = tbl.get(&id).ok_or(-errno::EBADF)?;
        (h.kind, h.flags)
    };
    if !can_write(flags) {
        return Err(-errno::EBADF);
    }
    write_at_kind(kind, buf)
}

pub fn truncate(handle: FsHandle, _size: u64) -> Result<(), i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let kind = {
        let tbl = HANDLES.lock();
        tbl.get(&id).ok_or(-errno::EBADF)?.kind
    };
    if kind.is_proc() {
        Err(-errno::EACCES)
    } else if kind.is_dir() {
        Err(-errno::EISDIR)
    } else {
        Err(-errno::EINVAL)
    }
}

pub fn fsync(handle: FsHandle) -> Result<(), i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    HANDLES.lock().get(&id).ok_or(-errno::EBADF).map(|_| ())
}

pub fn fstat(handle: FsHandle) -> Result<FileStat, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let kind = {
        let tbl = HANDLES.lock();
        tbl.get(&id).ok_or(-errno::EBADF)?.kind
    };
    Ok(make_stat(kind))
}

pub fn lseek(handle: FsHandle, offset: i64, whence: u32) -> Result<u64, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let (path, kind, cursor) = {
        let tbl = HANDLES.lock();
        let h = tbl.get(&id).ok_or(-errno::EBADF)?;
        (h.path.clone(), h.kind, h.cursor)
    };
    let _ = path;
    match kind {
        NodeKind::ProcStatus | NodeKind::ProcCmdline => {
            let base: i64 = match whence {
                0 => 0,
                1 => cursor as i64,
                2 => content_for(kind).map(|c| c.len() as i64).unwrap_or(0),
                _ => return Err(-errno::EINVAL),
            };
            let next = base.checked_add(offset).ok_or(-errno::EINVAL)?;
            if next < 0 {
                return Err(-errno::EINVAL);
            }
            let next = next as u64;
            if let Some(h) = HANDLES.lock().get_mut(&id) {
                h.cursor = next;
            }
            Ok(next)
        }
        _ => Err(-errno::EINVAL),
    }
}

pub fn handle_path(handle: FsHandle) -> Result<String, i32> {
    let id = handle_id(handle).ok_or(-errno::EBADF)?;
    let path = {
        let tbl = HANDLES.lock();
        tbl.get(&id).ok_or(-errno::EBADF)?.path.clone()
    };
    Ok(path)
}
