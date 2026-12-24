//! In-memory `RamOverlay` implementation of `OverlayFs` for M1.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::errno;
use crate::fs::{open_flags, DirEntry, FileKind, FileStat, FsHandle, OverlayFs};

struct Inode {
    id: u64,
    kind: FileKind,
    mode: u32,
    data: Vec<u8>,
}

struct OpenFile {
    inode_id: u64,
    rel_path: String,
    flags: u32,
    cursor: u64,
}

pub struct RamOverlay {
    next_inode_id: u64,
    next_handle: FsHandle,
    /// Map canonical relative path (`""` = root `/rw`, `"bin/hello"` = `/rw/bin/hello`) -> inode_id.
    paths: BTreeMap<String, u64>,
    inodes: BTreeMap<u64, Inode>,
    handles: BTreeMap<FsHandle, OpenFile>,
}

fn parent_path(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(idx) => &rel[..idx],
        None => "",
    }
}

fn base_name(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(idx) => &rel[idx + 1..],
        None => rel,
    }
}

impl RamOverlay {
    pub fn new() -> Self {
        let mut paths = BTreeMap::new();
        let mut inodes = BTreeMap::new();
        paths.insert(String::new(), 1);
        inodes.insert(
            1,
            Inode {
                id: 1,
                kind: FileKind::Dir,
                mode: 0o755,
                data: Vec::new(),
            },
        );
        Self {
            next_inode_id: 2,
            next_handle: 1,
            paths,
            inodes,
            handles: BTreeMap::new(),
        }
    }

    fn alloc_inode(&mut self, kind: FileKind, mode: u32, data: Vec<u8>) -> u64 {
        let id = self.next_inode_id;
        self.next_inode_id += 1;
        self.inodes.insert(
            id,
            Inode {
                id,
                kind,
                mode,
                data,
            },
        );
        id
    }

    fn ensure_parent_dir(&self, rel: &str) -> Result<(), i32> {
        let parent = parent_path(rel);
        let pid = self.paths.get(parent).ok_or(-errno::ENOENT)?;
        let pinode = self.inodes.get(pid).ok_or(-errno::ENOENT)?;
        if pinode.kind != FileKind::Dir {
            return Err(-errno::ENOTDIR);
        }
        Ok(())
    }

    fn has_children(&self, dir_rel: &str) -> bool {
        let prefix = if dir_rel.is_empty() {
            String::new()
        } else {
            let mut p = String::from(dir_rel);
            p.push('/');
            p
        };
        for k in self.paths.keys() {
            if k.is_empty() {
                continue;
            }
            if prefix.is_empty() || k.starts_with(&prefix) {
                return true;
            }
        }
        false
    }

    fn is_handle_open_for_inode(&self, inode_id: u64) -> bool {
        self.handles.values().any(|h| h.inode_id == inode_id)
    }

    fn maybe_gc_inode(&mut self, inode_id: u64) {
        let still_linked = self.paths.values().any(|&id| id == inode_id);
        if !still_linked && !self.is_handle_open_for_inode(inode_id) {
            self.inodes.remove(&inode_id);
        }
    }

    /// Seed an initial regular file (creating parent directories if needed).
    pub fn seed_file(&mut self, rel_path: &str, mode: u32, content: &[u8]) {
        // Ensure parent directories exist.
        if !rel_path.is_empty() {
            let mut cur = String::new();
            let parent = parent_path(rel_path);
            if !parent.is_empty() {
                for seg in parent.split('/') {
                    if !cur.is_empty() {
                        cur.push('/');
                    }
                    cur.push_str(seg);
                    if !self.paths.contains_key(&cur) {
                        let id = self.alloc_inode(FileKind::Dir, 0o755, Vec::new());
                        self.paths.insert(cur.clone(), id);
                    }
                }
            }
            let id = self.alloc_inode(FileKind::File, mode, content.to_vec());
            self.paths.insert(String::from(rel_path), id);
        }
    }
}

impl OverlayFs for RamOverlay {
    fn stat(&self, rel_path: &str) -> Result<FileStat, i32> {
        let id = self.paths.get(rel_path).ok_or(-errno::ENOENT)?;
        let inode = self.inodes.get(id).ok_or(-errno::ENOENT)?;
        Ok(FileStat {
            file_id: inode.id,
            size: inode.data.len() as u64,
            mode: inode.mode,
            kind: inode.kind as u8,
            _pad: [0; 3],
        })
    }

    fn readdir(&self, rel_path: &str) -> Result<Vec<DirEntry>, i32> {
        let id = self.paths.get(rel_path).ok_or(-errno::ENOENT)?;
        let inode = self.inodes.get(id).ok_or(-errno::ENOENT)?;
        if inode.kind != FileKind::Dir {
            return Err(-errno::ENOTDIR);
        }
        let prefix = if rel_path.is_empty() {
            String::new()
        } else {
            let mut p = String::from(rel_path);
            p.push('/');
            p
        };
        let mut entries = Vec::new();
        for (path, &cid) in &self.paths {
            if path.is_empty() || path == rel_path {
                continue;
            }
            let rest = if prefix.is_empty() {
                path.as_str()
            } else if let Some(r) = path.strip_prefix(&prefix) {
                r
            } else {
                continue;
            };
            // Direct child only (no nested '/')
            if rest.contains('/') {
                continue;
            }
            if let Some(child) = self.inodes.get(&cid) {
                entries.push(DirEntry {
                    name: String::from(rest),
                    kind: child.kind,
                    size: child.data.len() as u64,
                });
            }
        }
        Ok(entries)
    }

    fn mkdir(&mut self, rel_path: &str, mode: u32) -> Result<(), i32> {
        if rel_path.is_empty() || self.paths.contains_key(rel_path) {
            return Err(-errno::EEXIST);
        }
        self.ensure_parent_dir(rel_path)?;
        let id = self.alloc_inode(FileKind::Dir, mode & 0o777, Vec::new());
        self.paths.insert(String::from(rel_path), id);
        Ok(())
    }

    fn rmdir(&mut self, rel_path: &str) -> Result<(), i32> {
        if rel_path.is_empty() {
            return Err(-errno::EBUSY);
        }
        let id = *self.paths.get(rel_path).ok_or(-errno::ENOENT)?;
        let kind = self.inodes.get(&id).ok_or(-errno::ENOENT)?.kind;
        if kind != FileKind::Dir {
            return Err(-errno::ENOTDIR);
        }
        if self.has_children(rel_path) {
            return Err(-errno::ENOTEMPTY);
        }
        self.paths.remove(rel_path);
        self.maybe_gc_inode(id);
        Ok(())
    }

    fn unlink(&mut self, rel_path: &str) -> Result<(), i32> {
        if rel_path.is_empty() {
            return Err(-errno::EISDIR);
        }
        let id = *self.paths.get(rel_path).ok_or(-errno::ENOENT)?;
        let kind = self.inodes.get(&id).ok_or(-errno::ENOENT)?.kind;
        if kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        self.paths.remove(rel_path);
        self.maybe_gc_inode(id);
        Ok(())
    }

    fn rename(&mut self, src_rel: &str, dst_rel: &str) -> Result<(), i32> {
        if src_rel.is_empty() || dst_rel.is_empty() {
            return Err(-errno::EINVAL);
        }
        if src_rel == dst_rel {
            return Ok(());
        }
        let src_id = *self.paths.get(src_rel).ok_or(-errno::ENOENT)?;
        let src_kind = self.inodes.get(&src_id).ok_or(-errno::ENOENT)?.kind;
        self.ensure_parent_dir(dst_rel)?;

        // Forbid renaming a directory into its own descendant.
        if src_kind == FileKind::Dir {
            let mut prefix = String::from(src_rel);
            prefix.push('/');
            if dst_rel.starts_with(&prefix) {
                return Err(-errno::EINVAL);
            }
        }

        // Handle existing destination (POSIX atomic replace).
        if let Some(&dst_id) = self.paths.get(dst_rel) {
            let dst_kind = self.inodes.get(&dst_id).ok_or(-errno::ENOENT)?.kind;
            match (src_kind, dst_kind) {
                (FileKind::File, FileKind::Dir) => return Err(-errno::EISDIR),
                (FileKind::Dir, FileKind::File) => return Err(-errno::ENOTDIR),
                (FileKind::Dir, FileKind::Dir) => {
                    if self.has_children(dst_rel) {
                        return Err(-errno::ENOTEMPTY);
                    }
                    self.paths.remove(dst_rel);
                    self.maybe_gc_inode(dst_id);
                }
                (FileKind::File, FileKind::File) => {
                    self.paths.remove(dst_rel);
                    self.maybe_gc_inode(dst_id);
                }
            }
        }

        if src_kind == FileKind::File {
            self.paths.remove(src_rel);
            self.paths.insert(String::from(dst_rel), src_id);
        } else {
            // Move directory + all descendants atomically.
            let mut src_prefix = String::from(src_rel);
            src_prefix.push('/');
            let mut moves: Vec<(String, String, u64)> = Vec::new();
            for (k, &v) in &self.paths {
                if k == src_rel {
                    moves.push((k.clone(), String::from(dst_rel), v));
                } else if let Some(suffix) = k.strip_prefix(&src_prefix) {
                    let mut new_k = String::from(dst_rel);
                    new_k.push('/');
                    new_k.push_str(suffix);
                    moves.push((k.clone(), new_k, v));
                }
            }
            for (old_k, _, _) in &moves {
                self.paths.remove(old_k);
            }
            for (_, new_k, id) in moves {
                self.paths.insert(new_k, id);
            }
        }
        Ok(())
    }

    fn open(&mut self, rel_path: &str, flags: u32, mode: u32) -> Result<FsHandle, i32> {
        let acc = flags & open_flags::O_ACCMODE;
        let wants_write = acc == open_flags::O_WRONLY || acc == open_flags::O_RDWR;

        let inode_id = match self.paths.get(rel_path).copied() {
            Some(id) => {
                if (flags & open_flags::O_CREAT) != 0 && (flags & open_flags::O_EXCL) != 0 {
                    return Err(-errno::EEXIST);
                }
                let inode = self.inodes.get_mut(&id).ok_or(-errno::ENOENT)?;
                if inode.kind == FileKind::Dir && wants_write {
                    return Err(-errno::EISDIR);
                }
                if (flags & open_flags::O_TRUNC) != 0 && wants_write {
                    inode.data.clear();
                }
                id
            }
            None => {
                if (flags & open_flags::O_CREAT) == 0 {
                    return Err(-errno::ENOENT);
                }
                if rel_path.is_empty() {
                    return Err(-errno::EISDIR);
                }
                self.ensure_parent_dir(rel_path)?;
                let id = self.alloc_inode(FileKind::File, mode & 0o777, Vec::new());
                self.paths.insert(String::from(rel_path), id);
                id
            }
        };

        let handle = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.handles.insert(
            handle,
            OpenFile {
                inode_id,
                rel_path: String::from(rel_path),
                flags,
                cursor: 0,
            },
        );
        Ok(handle)
    }

    fn close(&mut self, handle: FsHandle) -> Result<(), i32> {
        let open = self.handles.remove(&handle).ok_or(-errno::EBADF)?;
        self.maybe_gc_inode(open.inode_id);
        Ok(())
    }

    fn read(&mut self, handle: FsHandle, buf: &mut [u8]) -> Result<usize, i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        let acc = open.flags & open_flags::O_ACCMODE;
        if acc == open_flags::O_WRONLY {
            return Err(-errno::EBADF);
        }
        let offset = open.cursor;
        let n = self.pread(handle, offset, buf)?;
        if let Some(o) = self.handles.get_mut(&handle) {
            o.cursor = o.cursor.saturating_add(n as u64);
        }
        Ok(n)
    }

    fn write(&mut self, handle: FsHandle, buf: &[u8]) -> Result<usize, i32> {
        let (inode_id, flags, cursor) = {
            let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
            let acc = open.flags & open_flags::O_ACCMODE;
            if acc == open_flags::O_RDONLY {
                return Err(-errno::EBADF);
            }
            (open.inode_id, open.flags, open.cursor)
        };
        let off = if (flags & open_flags::O_APPEND) != 0 {
            self.inodes.get(&inode_id).ok_or(-errno::EBADF)?.data.len() as u64
        } else {
            cursor
        };
        let n = self.pwrite(handle, off, buf)?;
        if let Some(o) = self.handles.get_mut(&handle) {
            o.cursor = off.saturating_add(n as u64);
        }
        Ok(n)
    }

    fn pread(&mut self, handle: FsHandle, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        let acc = open.flags & open_flags::O_ACCMODE;
        if acc == open_flags::O_WRONLY {
            return Err(-errno::EBADF);
        }
        let inode = self.inodes.get(&open.inode_id).ok_or(-errno::EBADF)?;
        if inode.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        let off = offset as usize;
        if off >= inode.data.len() || buf.is_empty() {
            return Ok(0);
        }
        let avail = (inode.data.len() - off).min(buf.len());
        buf[..avail].copy_from_slice(&inode.data[off..off + avail]);
        Ok(avail)
    }

    fn pwrite(&mut self, handle: FsHandle, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        let acc = open.flags & open_flags::O_ACCMODE;
        if acc == open_flags::O_RDONLY {
            return Err(-errno::EBADF);
        }
        let inode = self.inodes.get_mut(&open.inode_id).ok_or(-errno::EBADF)?;
        if inode.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        let off = offset as usize;
        let end = off.checked_add(buf.len()).ok_or(-errno::ENOSPC)?;
        if end > inode.data.len() {
            inode.data.resize(end, 0);
        }
        inode.data[off..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn truncate(&mut self, handle: FsHandle, size: u64) -> Result<(), i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        let acc = open.flags & open_flags::O_ACCMODE;
        if acc == open_flags::O_RDONLY {
            return Err(-errno::EBADF);
        }
        let inode = self.inodes.get_mut(&open.inode_id).ok_or(-errno::EBADF)?;
        if inode.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        inode.data.resize(size as usize, 0);
        Ok(())
    }

    fn fsync(&mut self, handle: FsHandle) -> Result<(), i32> {
        let _ = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        Ok(())
    }

    fn fstat(&self, handle: FsHandle) -> Result<FileStat, i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        let inode = self.inodes.get(&open.inode_id).ok_or(-errno::EBADF)?;
        Ok(FileStat {
            file_id: inode.id,
            size: inode.data.len() as u64,
            mode: inode.mode,
            kind: inode.kind as u8,
            _pad: [0; 3],
        })
    }

    fn lseek(&mut self, handle: FsHandle, offset: i64, whence: u32) -> Result<u64, i32> {
        let open = self.handles.get_mut(&handle).ok_or(-errno::EBADF)?;
        let size = self
            .inodes
            .get(&open.inode_id)
            .map(|i| i.data.len() as u64)
            .unwrap_or(0);
        let base: i64 = match whence {
            0 => 0,
            1 => open.cursor as i64,
            2 => size as i64,
            _ => return Err(-errno::EINVAL),
        };
        let next = base.checked_add(offset).ok_or(-errno::EINVAL)?;
        if next < 0 {
            return Err(-errno::EINVAL);
        }
        open.cursor = next as u64;
        Ok(open.cursor)
    }

    fn handle_path(&self, handle: FsHandle) -> Result<String, i32> {
        let open = self.handles.get(&handle).ok_or(-errno::EBADF)?;
        Ok(open.rel_path.clone())
    }
}

// Embedded user ELF binaries generated by `os/build.rs`.
include!(concat!(env!("OUT_DIR"), "/embedded_user_bins.rs"));

/// Construct and mount the default M1 `RamOverlay` at `/rw`, seeded with README + user ELFs.
pub fn init_and_mount() -> usize {
    let mut ram = RamOverlay::new();
    ram.seed_file(
        "README.txt",
        0o644,
        b"FFFF-OS M1 RamOverlay (/rw)\nRun `ls /rw/bin` and `run /rw/bin/hello` to test user ELF execution.\n",
    );
    let mut bin_count = 0usize;
    for &(name, bytes) in EMBEDDED_USER_BINS {
        let mut rel = String::from("bin/");
        rel.push_str(name);
        ram.seed_file(&rel, 0o755, bytes);
        bin_count += 1;
    }
    crate::fs::mount(Box::new(ram));
    bin_count
}
