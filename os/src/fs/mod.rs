//! Unified `OverlayFs` trait and `/rw` mount point.
//!
//! Guest applications and the shell see a single read/write tree rooted at `/rw`.
//! M1 backs `/rw` with `RamOverlay`; M2 replaces the mounted backend with
//! `PageFS` implementing the exact same trait.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::errno;
use crate::task::TaskMutex;

pub mod fileobj;
pub mod objects;
mod page_wire;
pub mod pagefs;
pub mod pseudo;

pub mod ram_overlay;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FileKind {
    File = 1,
    Dir = 2,
}

pub use crate::errno::FileStat;
pub use crate::errno::FileStatEx;

/// Platform-independent open flags.
/// The values come from the single-source generated ABI (`crate::errno`).
pub mod open_flags {
    #[allow(unused_imports)]
    pub use crate::errno::{
        O_ACCMODE, O_APPEND, O_CLOEXEC, O_CREAT, O_EXCL, O_NONBLOCK, O_RDONLY, O_RDWR, O_TRUNC,
        O_WRONLY,
    };
}

/// Build the versioned extended metadata record from the legacy 24-byte `FileStat`.
///
/// Backends without richer metadata (RamOverlay, pseudo FS, pipes/sockets/console) get
/// deterministic defaults: zero timestamps, root uid/gid, synthesized POSIX type bits and
/// `links = 2` for directories else `1`.
pub fn file_stat_ex_from_basic(st: FileStat) -> FileStatEx {
    let (type_bits, links) = match st.kind {
        k if k == FileKind::Dir as u8 => (0o040000u32, 2u32),
        3 => (0o010000u32, 1u32), // FIFO / pipe
        4 => (0o140000u32, 1u32), // socket
        5 => (0u32, 1u32),        // other
        _ => (0o100000u32, 1u32), // regular file
    };
    FileStatEx {
        version: crate::errno::STATX_VERSION,
        kind: st.kind,
        _pad0: [0; 3],
        mode: st.mode,
        _pad1: 0,
        file_id: st.file_id,
        size: st.size,
        blocks: st.size.saturating_add(511) / 512,
        mtime: 0,
        ctime: 0,
        atime: 0,
        uid: 0,
        gid: 0,
        links,
        raw_mode: type_bits | (st.mode & 0o7777),
    }
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
}

pub type FsHandle = u32;

/// Unified Overlay VFS backend contract shared between M1 (`RamOverlay`) and M2 (`PageFS`).
pub trait OverlayFs: Send {
    fn backend_name(&self) -> &'static str {
        "RamOverlay"
    }
    fn space(&self) -> Result<(u64, u64, u64, u64), i32> {
        Ok((4 * 1024 * 1024, 2 * 1024 * 1024, 1_000_000, 900_000))
    }
    fn remote_stats(&self) -> Option<pagefs::Stats> {
        None
    }
    fn force_reconnect(&mut self) -> Result<(), i32> {
        Err(-errno::ENOSYS)
    }
    fn stat(&self, rel_path: &str) -> Result<FileStat, i32>;
    /// Versioned extended metadata (real mode/mtime/ctime/atime/blocks/uid/gid/links when the
    /// backend provides them; deterministic defaults derived from `stat` otherwise).
    fn stat_meta(&self, rel_path: &str) -> Result<FileStatEx, i32> {
        Ok(file_stat_ex_from_basic(self.stat(rel_path)?))
    }
    fn readdir(&self, rel_path: &str) -> Result<Vec<DirEntry>, i32>;
    fn mkdir(&mut self, rel_path: &str, mode: u32) -> Result<(), i32>;
    fn rmdir(&mut self, rel_path: &str) -> Result<(), i32>;
    fn unlink(&mut self, rel_path: &str) -> Result<(), i32>;
    fn rename(&mut self, src_rel: &str, dst_rel: &str) -> Result<(), i32>;
    fn open(&mut self, rel_path: &str, flags: u32, mode: u32) -> Result<FsHandle, i32>;
    fn close(&mut self, handle: FsHandle) -> Result<(), i32>;
    fn read(&mut self, handle: FsHandle, buf: &mut [u8]) -> Result<usize, i32>;
    fn write(&mut self, handle: FsHandle, buf: &[u8]) -> Result<usize, i32>;
    fn pread(&mut self, handle: FsHandle, offset: u64, buf: &mut [u8]) -> Result<usize, i32>;
    fn pwrite(&mut self, handle: FsHandle, offset: u64, buf: &[u8]) -> Result<usize, i32>;
    fn truncate(&mut self, handle: FsHandle, size: u64) -> Result<(), i32>;
    fn fsync(&mut self, handle: FsHandle) -> Result<(), i32>;
    fn fstat(&self, _handle: FsHandle) -> Result<FileStat, i32> {
        Err(-errno::ENOSYS)
    }
    fn lseek(&mut self, _handle: FsHandle, _offset: i64, _whence: u32) -> Result<u64, i32> {
        Err(-errno::ENOSYS)
    }
    fn handle_path(&self, _handle: FsHandle) -> Result<String, i32> {
        Err(-errno::ENOSYS)
    }
    /// Return opaque page base (inode in upper 32 bits) and file size.
    fn file_backing(&self, _rel_path: &str) -> Result<(u64, u64), i32> {
        Err(-errno::ENODEV)
    }
    /// Read a single 4 KiB page from inode backing at 4 KiB-aligned byte offset `backing_off`.
    fn read_file_page(&mut self, _backing_off: u64, _dst: &mut [u8; 4096]) -> Result<(), i32> {
        Err(-errno::ENODEV)
    }
}

/// Normalize a guest path into a canonical relative key inside `/rw` (without leading `/`).
///
/// Examples:
/// - `"/rw"` or `""` or `"."` -> `""`
/// - `"/rw/bin/hello"` -> `"bin/hello"`
/// - `"note.txt"` -> `"note.txt"` (default working directory is `/rw`)
/// - `"/etc/passwd"` or `"/rw/../etc"` -> `Err(-ENOENT)` / `Err(-EINVAL)`
pub fn normalize_rw_path(raw: &str) -> Result<String, i32> {
    if raw.len() > 512 {
        return Err(-errno::ENAMETOOLONG);
    }
    let trimmed = raw.trim();
    // Already-canonical internal pseudo key (e.g. when `objects::open_file`
    // re-enters `fs::open` with the normalized path).
    if let Some(rest) = trimmed.strip_prefix(pseudo::PREFIX) {
        let mut out = String::from(pseudo::PREFIX);
        out.push_str(rest);
        return Ok(out);
    }
    // `/dev...` and `/proc...` live in the pseudo namespace beside `/rw`.
    if let Some(canon) = pseudo::recognize(trimmed) {
        let mut out = String::from(pseudo::PREFIX);
        out.push_str(&canon);
        return Ok(out);
    }
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == "/rw"
        || trimmed == "/rw/"
        || trimmed == "/"
    {
        return Ok(String::new());
    }

    let rel_input = if let Some(rest) = trimmed.strip_prefix("/rw/") {
        rest
    } else if trimmed.starts_with('/') {
        return Err(-errno::ENOENT);
    } else {
        trimmed
    };

    let mut parts: Vec<&str> = Vec::new();
    for seg in rel_input.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(-errno::EINVAL);
            }
            continue;
        }
        if seg.contains('\0') {
            return Err(-errno::EINVAL);
        }
        parts.push(seg);
    }

    let mut out = String::new();
    for (i, seg) in parts.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(seg);
    }
    Ok(out)
}

static MOUNTED_FS: TaskMutex<Option<Box<dyn OverlayFs>>> = TaskMutex::new(None);

/// Mount an `OverlayFs` implementation at `/rw`.
pub fn mount(fs: Box<dyn OverlayFs>) {
    *MOUNTED_FS.lock() = Some(fs);
}

pub fn backend_name() -> &'static str {
    let guard = MOUNTED_FS.lock();
    guard
        .as_deref()
        .map(|f| f.backend_name())
        .unwrap_or("unmounted")
}

pub fn remote_stats() -> Option<pagefs::Stats> {
    let guard = MOUNTED_FS.lock();
    guard.as_deref().and_then(|f| f.remote_stats())
}

pub fn force_reconnect() -> Result<(), i32> {
    with_fs_mut(|fs| fs.force_reconnect())
}

pub fn with_fs<R>(f: impl FnOnce(&dyn OverlayFs) -> Result<R, i32>) -> Result<R, i32> {
    let guard = MOUNTED_FS.lock();
    let fs = guard.as_deref().ok_or(-errno::EIO)?;
    f(fs)
}

pub fn with_fs_mut<R>(f: impl FnOnce(&mut dyn OverlayFs) -> Result<R, i32>) -> Result<R, i32> {
    let mut guard = MOUNTED_FS.lock();
    let fs = guard.as_deref_mut().ok_or(-errno::EIO)?;
    f(fs)
}

fn pseudo_path<'a>(rel: &'a str) -> Option<&'a str> {
    rel.strip_prefix(pseudo::PREFIX)
}

fn reject_pseudo_write(rel: &str) -> Result<(), i32> {
    if pseudo_path(rel).is_some() {
        Err(-errno::EROFS)
    } else {
        Ok(())
    }
}

pub fn stat(path: &str) -> Result<FileStat, i32> {
    let rel = normalize_rw_path(path)?;
    if let Some(p) = pseudo_path(&rel) {
        return pseudo::stat_path(p);
    }
    with_fs(|fs| fs.stat(&rel))
}

/// Versioned extended metadata query (`SYS_STATX`).  Pseudo/legacy backends synthesize the
/// extended fields from `stat`; PageFS returns the real wire-protocol metadata.
pub fn statx(path: &str) -> Result<FileStatEx, i32> {
    let rel = normalize_rw_path(path)?;
    if let Some(p) = pseudo_path(&rel) {
        return pseudo::stat_path(p).map(file_stat_ex_from_basic);
    }
    with_fs(|fs| fs.stat_meta(&rel))
}

pub fn readdir(path: &str) -> Result<Vec<DirEntry>, i32> {
    let rel = normalize_rw_path(path)?;
    if let Some(p) = pseudo_path(&rel) {
        return pseudo::readdir_path(p);
    }
    with_fs(|fs| fs.readdir(&rel))
}

pub fn mkdir(path: &str, mode: u32) -> Result<(), i32> {
    let rel = normalize_rw_path(path)?;
    reject_pseudo_write(&rel)?;
    with_fs_mut(|fs| fs.mkdir(&rel, mode))
}

pub fn rmdir(path: &str) -> Result<(), i32> {
    let rel = normalize_rw_path(path)?;
    reject_pseudo_write(&rel)?;
    with_fs_mut(|fs| fs.rmdir(&rel))
}

pub fn unlink(path: &str) -> Result<(), i32> {
    let rel = normalize_rw_path(path)?;
    reject_pseudo_write(&rel)?;
    with_fs_mut(|fs| fs.unlink(&rel))
}

pub fn rename(src: &str, dst: &str) -> Result<(), i32> {
    let s = normalize_rw_path(src)?;
    let d = normalize_rw_path(dst)?;
    reject_pseudo_write(&s)?;
    reject_pseudo_write(&d)?;
    with_fs_mut(|fs| fs.rename(&s, &d))
}

pub fn open(path: &str, flags: u32, mode: u32) -> Result<FsHandle, i32> {
    let rel = normalize_rw_path(path)?;
    if let Some(p) = pseudo_path(&rel) {
        return pseudo::open_path(p, flags, mode);
    }
    with_fs_mut(|fs| fs.open(&rel, flags, mode))
}

pub fn close(handle: FsHandle) -> Result<(), i32> {
    if pseudo::is_handle(handle) {
        return pseudo::close(handle);
    }
    with_fs_mut(|fs| fs.close(handle))
}

pub fn read(handle: FsHandle, buf: &mut [u8]) -> Result<usize, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::read(handle, buf);
    }
    with_fs_mut(|fs| fs.read(handle, buf))
}

pub fn write(handle: FsHandle, buf: &[u8]) -> Result<usize, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::write(handle, buf);
    }
    with_fs_mut(|fs| fs.write(handle, buf))
}

pub fn pread(handle: FsHandle, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::pread(handle, offset, buf);
    }
    with_fs_mut(|fs| fs.pread(handle, offset, buf))
}

pub fn pwrite(handle: FsHandle, offset: u64, buf: &[u8]) -> Result<usize, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::pwrite(handle, offset, buf);
    }
    with_fs_mut(|fs| fs.pwrite(handle, offset, buf))
}

pub fn truncate(handle: FsHandle, size: u64) -> Result<(), i32> {
    if pseudo::is_handle(handle) {
        return pseudo::truncate(handle, size);
    }
    with_fs_mut(|fs| fs.truncate(handle, size))
}

pub fn fsync(handle: FsHandle) -> Result<(), i32> {
    if pseudo::is_handle(handle) {
        return pseudo::fsync(handle);
    }
    with_fs_mut(|fs| fs.fsync(handle))
}

pub fn fstat(handle: FsHandle) -> Result<FileStat, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::fstat(handle);
    }
    with_fs(|fs| fs.fstat(handle))
}

pub fn lseek(handle: FsHandle, offset: i64, whence: u32) -> Result<u64, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::lseek(handle, offset, whence);
    }
    with_fs_mut(|fs| fs.lseek(handle, offset, whence))
}

pub fn handle_path(handle: FsHandle) -> Result<String, i32> {
    if pseudo::is_handle(handle) {
        return pseudo::handle_path(handle);
    }
    with_fs(|fs| fs.handle_path(handle))
}

pub fn file_backing(path: &str) -> Result<(u64, u64), i32> {
    let rel = normalize_rw_path(path)?;
    if pseudo_path(&rel).is_some() {
        return Err(-errno::ENODEV);
    }
    with_fs(|fs| fs.file_backing(&rel))
}

pub fn read_file_page(backing_off: u64, dst: &mut [u8; 4096]) -> Result<(), i32> {
    with_fs_mut(|fs| fs.read_file_page(backing_off, dst))
}

/// Convenience helper: read an entire file from `/rw` into a `Vec<u8>`.
pub fn read_all(path: &str) -> Result<Vec<u8>, i32> {
    let st = stat(path)?;
    if st.kind != FileKind::File as u8 {
        return Err(-errno::EISDIR);
    }
    let h = open(path, open_flags::O_RDONLY, 0)?;
    let mut out = Vec::new();
    let total = st.size as usize;
    out.resize(total, 0);
    let mut off = 0usize;
    while off < total {
        match read(h, &mut out[off..]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(e) => {
                let _ = close(h);
                return Err(e);
            }
        }
    }
    let _ = close(h);
    out.truncate(off);
    Ok(out)
}

/// Convenience helper: create or overwrite a file in `/rw` with `data`.
pub fn write_all(path: &str, data: &[u8]) -> Result<(), i32> {
    let flags = open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_TRUNC;
    let h = open(path, flags, 0o644)?;
    let mut off = 0usize;
    while off < data.len() {
        match write(h, &data[off..]) {
            Ok(n) => off += n,
            Err(e) => {
                let _ = close(h);
                return Err(e);
            }
        }
    }
    let _ = fsync(h);
    close(h)
}
