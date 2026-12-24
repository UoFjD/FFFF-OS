//! File objects, open-file descriptions, per-process FD tables and pipes.
//!
//! Design target: SPEC §10.5.4 / OS requirements IF-4.
//!
//! Three layers:
//! - `FileIdentity` (`InodeId` + optional normalized `Path`) identifies a VFS object.
//! - `OpenFile` is the shared open-file description (`Arc<OpenFile>` is shared by
//!   `dup` / `spawn`): it owns the access flags, cursor offset, flock state and
//!   delegates readiness/wakeup to its `Arc<dyn FileOps>` backend.  The backend
//!   owns/borrows the kernel [`EventState`] waiters sleep on.
//! - `FdEntry { file, cloexec }` is a process-local descriptor-table slot.
//!   `cloexec` belongs to the descriptor, not to the shared open-file description.

#![allow(dead_code)]

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ops::{BitOr, BitOrAssign};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::errno;
pub use crate::sync::{EventMask, EventState, WakeBatch};

/// POSIX `EPIPE`; also defined in `crate::errno` for the kernel.
const EPIPE: i32 = 32;

/// Lowest descriptor handed out by `FdTable::alloc_fd` (0/1/2 are stdio slots).
pub const FIRST_FD: i32 = 3;

/// Default per-process descriptor-table limit (including 0/1/2 stdio slots).
pub const DEFAULT_FD_LIMIT: usize = 1024;

// ---------------------------------------------------------------------------
// Minimal internal lock (leaf, never held across blocking/I/O)
// ---------------------------------------------------------------------------

/// Small spin lock used for short, non-blocking state critical sections.
///
/// It deliberately does not depend on `crate::task::TaskMutex` so this module is
/// host-testable offline.  Critical sections here never perform blocking I/O,
/// schedule, or park.
struct ModuleLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for ModuleLock<T> {}
unsafe impl<T: Send> Send for ModuleLock<T> {}

struct ModuleLockGuard<'a, T> {
    lock: &'a ModuleLock<T>,
}

impl<T> ModuleLock<T> {
    const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    fn lock(&self) -> ModuleLockGuard<'_, T> {
        while self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        ModuleLockGuard { lock: self }
    }
}

impl<T> core::ops::Deref for ModuleLockGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for ModuleLockGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for ModuleLockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Layer 1: Inode / Path / FileIdentity
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InodeId(pub u64);

/// Canonical relative path (no leading `/`, no `.`/`..`/empty segments, no NUL).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Path(alloc::string::String);

impl Path {
    pub fn root() -> Self {
        Self(alloc::string::String::new())
    }

    pub fn from_relative(rel: &str) -> Result<Self, i32> {
        if rel.len() > 512 {
            return Err(-errno::ENAMETOOLONG);
        }
        if rel.is_empty() {
            return Ok(Self(alloc::string::String::new()));
        }
        if rel.starts_with('/') || rel.contains('\0') {
            return Err(-errno::EINVAL);
        }
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(-errno::EINVAL);
            }
        }
        Ok(Self(alloc::string::String::from(rel)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub inode: InodeId,
    /// `None` once the path has been unlinked while an open file still references the inode.
    pub path: Option<Path>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FileKind {
    File = 1,
    Dir = 2,
    Pipe = 3,
    Socket = 4,
    Other = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub inode: InodeId,
    pub kind: FileKind,
    pub size: u64,
    pub mode: u32,
}

// ---------------------------------------------------------------------------
// Open flags (numeric values match `crate::fs::open_flags`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    pub const RDONLY: Self = Self(0);
    pub const WRONLY: Self = Self(1);
    pub const RDWR: Self = Self(2);
    pub const ACCMODE: u32 = 3;
    pub const APPEND: Self = Self(1 << 6);
    pub const NONBLOCK: Self = Self(1 << 11);

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn access_mode(self) -> u32 {
        self.0 & Self::ACCMODE
    }

    pub const fn can_read(self) -> bool {
        self.access_mode() != Self::WRONLY.0
    }

    pub const fn can_write(self) -> bool {
        let mode = self.access_mode();
        mode == Self::WRONLY.0 || mode == Self::RDWR.0
    }

    pub const fn is_append(self) -> bool {
        (self.0 & Self::APPEND.0) != 0
    }

    pub const fn is_nonblock(self) -> bool {
        (self.0 & Self::NONBLOCK.0) != 0
    }
}

impl BitOr for OpenFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for OpenFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

// ---------------------------------------------------------------------------
// FileOps backend contract
// ---------------------------------------------------------------------------

/// Backend operations for an open file object.
///
/// Implementations are shared through `Arc<dyn FileOps>` and must therefore be
/// `Send + Sync`; interior mutability is the implementation's responsibility.
pub trait FileOps: Send + Sync {
    /// Positional read at `offset`; does not modify any open-file cursor.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let _ = (offset, buf);
        Err(-errno::ENOSYS)
    }

    /// Positional write at `offset`; does not modify any open-file cursor.
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        let _ = (offset, buf);
        Err(-errno::ENOSYS)
    }

    fn stat(&self) -> Result<FileStat, i32> {
        Err(-errno::ENOSYS)
    }

    fn truncate(&self, size: u64) -> Result<(), i32> {
        let _ = size;
        Err(-errno::ENOSYS)
    }

    fn sync(&self) -> Result<(), i32> {
        Ok(())
    }

    /// Current raw readiness mask (before per-open-file access filtering).
    fn poll_events(&self) -> EventMask {
        EventMask::NONE
    }

    /// Kernel event queue that readiness notifications are published on.
    ///
    /// Backends that can block (pipes, sockets, console input) return the
    /// shared `EventState`; regular files return `None` and are always ready.
    fn wait_state(&self) -> Option<Arc<EventState>> {
        None
    }

    /// Optional UDP socket identifier for the kernel UDP syscall compatibility
    /// layer (`SYS_UDP_*` still accept the descriptor returned by `SYS_UDP_OPEN`).
    fn udp_socket_id(&self) -> Option<u32> {
        None
    }

    fn identity(&self) -> Option<FileIdentity> {
        None
    }

    /// Called exactly once when the last `Arc<OpenFile>` referencing this backend drops.
    fn release(&self) {}
}

// ---------------------------------------------------------------------------
// Layer 2: OpenFile (shared open-file description)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekWhence {
    Set,
    Current,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlockMode {
    Unlock,
    Shared,
    Exclusive,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FlockState {
    exclusive_owner: Option<u64>,
    shared_owners: Vec<u64>,
}

impl FlockState {
    pub fn is_locked(&self) -> bool {
        self.exclusive_owner.is_some() || !self.shared_owners.is_empty()
    }

    pub fn exclusive_owner(&self) -> Option<u64> {
        self.exclusive_owner
    }

    pub fn shared_owners(&self) -> &[u64] {
        &self.shared_owners
    }

    fn has_shared_owner(&self, owner: u64) -> bool {
        self.shared_owners.iter().any(|&o| o == owner)
    }

    pub fn owner_mode(&self, owner: u64) -> Option<FlockMode> {
        if self.exclusive_owner == Some(owner) {
            Some(FlockMode::Exclusive)
        } else if self.has_shared_owner(owner) {
            Some(FlockMode::Shared)
        } else {
            None
        }
    }

    fn apply(&mut self, owner: u64, mode: FlockMode) -> Result<(), i32> {
        match mode {
            FlockMode::Unlock => {
                if self.exclusive_owner == Some(owner) {
                    self.exclusive_owner = None;
                }
                self.shared_owners.retain(|&o| o != owner);
                Ok(())
            }
            FlockMode::Shared => {
                if let Some(excl) = self.exclusive_owner {
                    if excl != owner {
                        return Err(-errno::EAGAIN);
                    }
                    self.exclusive_owner = None;
                }
                if !self.has_shared_owner(owner) {
                    self.shared_owners.push(owner);
                }
                Ok(())
            }
            FlockMode::Exclusive => {
                if let Some(excl) = self.exclusive_owner {
                    if excl != owner {
                        return Err(-errno::EAGAIN);
                    }
                    return Ok(());
                }
                if self.shared_owners.iter().any(|&o| o != owner) {
                    return Err(-errno::EAGAIN);
                }
                self.shared_owners.retain(|&o| o != owner);
                self.exclusive_owner = Some(owner);
                Ok(())
            }
        }
    }
}

pub struct OpenFile {
    ops: Arc<dyn FileOps>,
    offset: AtomicU64,
    flags: core::sync::atomic::AtomicU32,
    flock: ModuleLock<FlockState>,
}

impl OpenFile {
    pub fn new(ops: Arc<dyn FileOps>, flags: OpenFlags) -> Arc<Self> {
        Arc::new(Self {
            ops,
            offset: AtomicU64::new(0),
            flags: core::sync::atomic::AtomicU32::new(flags.bits()),
            flock: ModuleLock::new(FlockState::default()),
        })
    }

    fn filter_events(raw: EventMask, flags: OpenFlags) -> EventMask {
        let mut mask = raw & EventMask::ALL;
        if !flags.can_read() {
            mask = mask.without(EventMask::READABLE);
        }
        if !flags.can_write() {
            mask = mask.without(EventMask::WRITABLE);
        }
        mask
    }

    /// Events this descriptor is allowed to observe, independent of backend state.
    pub fn access_event_mask(&self) -> EventMask {
        let mut mask = EventMask::PEER_CLOSED | EventMask::ERROR;
        if self.flags().can_read() {
            mask |= EventMask::READABLE;
        }
        if self.flags().can_write() {
            mask |= EventMask::WRITABLE;
        }
        mask
    }

    pub fn ops(&self) -> &Arc<dyn FileOps> {
        &self.ops
    }

    pub fn flags(&self) -> OpenFlags {
        OpenFlags::from_raw(self.flags.load(Ordering::Acquire))
    }

    pub fn set_flags(&self, flags: OpenFlags) {
        self.flags.store(flags.bits(), Ordering::Release);
    }

    pub fn set_nonblock(&self, nonblock: bool) {
        let cur = self.flags().bits();
        let next = if nonblock {
            cur | OpenFlags::NONBLOCK.0
        } else {
            cur & !OpenFlags::NONBLOCK.0
        };
        self.set_flags(OpenFlags::from_raw(next));
    }

    pub fn offset(&self) -> u64 {
        self.offset.load(Ordering::Acquire)
    }

    pub fn wait_state(&self) -> Option<Arc<EventState>> {
        self.ops.wait_state()
    }

    fn set_offset(&self, offset: u64) {
        self.offset.store(offset, Ordering::Release);
    }

    fn require_readable(&self) -> Result<(), i32> {
        if self.flags().can_read() {
            Ok(())
        } else {
            Err(-errno::EBADF)
        }
    }

    fn require_writable(&self) -> Result<(), i32> {
        if self.flags().can_write() {
            Ok(())
        } else {
            Err(-errno::EBADF)
        }
    }

    /// Read at the shared cursor and advance it by the number of bytes read.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, i32> {
        self.require_readable()?;
        let offset = self.offset();
        let n = self.ops.read_at(offset, buf)?;
        if n > 0 {
            self.set_offset(offset.saturating_add(n as u64));
        }
        Ok(n)
    }

    /// Write at the shared cursor (or EOF when `O_APPEND`) and advance it.
    pub fn write(&self, buf: &[u8]) -> Result<usize, i32> {
        self.require_writable()?;
        let offset = if self.flags().is_append() {
            self.ops.stat()?.size
        } else {
            self.offset()
        };
        let n = self.ops.write_at(offset, buf)?;
        self.set_offset(offset.saturating_add(n as u64));
        Ok(n)
    }

    /// Positional read; does not change the shared cursor.
    pub fn pread(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        self.require_readable()?;
        self.ops.read_at(offset, buf)
    }

    /// Positional write; does not change the shared cursor.
    pub fn pwrite(&self, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        self.require_writable()?;
        self.ops.write_at(offset, buf)
    }

    pub fn seek(&self, offset: i64, whence: SeekWhence) -> Result<u64, i32> {
        let base: i64 = match whence {
            SeekWhence::Set => 0,
            SeekWhence::Current => i64::try_from(self.offset()).map_err(|_| -errno::EINVAL)?,
            SeekWhence::End => i64::try_from(self.ops.stat()?.size).map_err(|_| -errno::EINVAL)?,
        };
        let next = base.checked_add(offset).ok_or(-errno::EINVAL)?;
        if next < 0 {
            return Err(-errno::EINVAL);
        }
        let next = next as u64;
        self.set_offset(next);
        Ok(next)
    }

    pub fn truncate(&self, size: u64) -> Result<(), i32> {
        self.require_writable()?;
        self.ops.truncate(size)
    }

    pub fn sync(&self) -> Result<(), i32> {
        self.ops.sync()
    }

    pub fn stat(&self) -> Result<FileStat, i32> {
        self.ops.stat()
    }

    pub fn identity(&self) -> Option<FileIdentity> {
        self.ops.identity()
    }

    pub fn udp_socket_id(&self) -> Option<u32> {
        self.ops.udp_socket_id()
    }

    /// Query current readiness (access-filtered by this descriptor's flags).
    pub fn poll_events(&self) -> EventMask {
        Self::filter_events(self.ops.poll_events(), self.flags())
    }

    pub fn flock_state(&self) -> FlockState {
        self.flock.lock().clone()
    }

    /// Apply an advisory lock operation on behalf of `owner` (typically the process id).
    pub fn flock(&self, owner: u64, mode: FlockMode) -> Result<(), i32> {
        self.flock.lock().apply(owner, mode)
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        self.ops.release();
    }
}

// ---------------------------------------------------------------------------
// Layer 3: FdEntry / FdTable
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct FdEntry {
    pub file: Arc<OpenFile>,
    pub cloexec: bool,
}

pub struct FdTable {
    entries: BTreeMap<i32, FdEntry>,
    limit: usize,
}

impl FdTable {
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_FD_LIMIT)
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            limit,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn contains(&self, fd: i32) -> bool {
        self.entries.contains_key(&fd)
    }

    pub fn get(&self, fd: i32) -> Option<&FdEntry> {
        self.entries.get(&fd)
    }

    pub fn iter(&self) -> impl Iterator<Item = (i32, &FdEntry)> {
        self.entries.iter().map(|(&fd, entry)| (fd, entry))
    }

    fn alloc_fd(&self) -> Result<i32, i32> {
        if self.entries.len() >= self.limit {
            return Err(-errno::EMFILE);
        }
        let mut fd = FIRST_FD;
        while self.entries.contains_key(&fd) {
            fd = fd.checked_add(1).ok_or(-errno::EMFILE)?;
        }
        Ok(fd)
    }

    /// Insert into the lowest free descriptor at or above `FIRST_FD`.
    pub fn insert(&mut self, file: Arc<OpenFile>, cloexec: bool) -> Result<i32, i32> {
        let fd = self.alloc_fd()?;
        self.entries.insert(fd, FdEntry { file, cloexec });
        Ok(fd)
    }

    /// Insert at an explicit descriptor slot (used by spawn fd actions / `dup2`).
    pub fn insert_at(&mut self, fd: i32, file: Arc<OpenFile>, cloexec: bool) -> Result<(), i32> {
        self.insert_at_replacing(fd, file, cloexec).map(|_| ())
    }

    /// Insert at an explicit slot, returning a replaced entry so the caller can
    /// drop it (and run any last-close backend release) outside kernel locks.
    pub fn insert_at_replacing(
        &mut self,
        fd: i32,
        file: Arc<OpenFile>,
        cloexec: bool,
    ) -> Result<Option<FdEntry>, i32> {
        if fd < 0 {
            return Err(-errno::EBADF);
        }
        if !self.entries.contains_key(&fd) && self.entries.len() >= self.limit {
            return Err(-errno::EMFILE);
        }
        Ok(self.entries.insert(fd, FdEntry { file, cloexec }))
    }

    /// `dup`: share the same `Arc<OpenFile>` in the lowest free descriptor (`cloexec = false`).
    pub fn dup(&mut self, oldfd: i32) -> Result<i32, i32> {
        self.dup_with_cloexec(oldfd, false)
    }

    /// `dup` variant that marks the new descriptor `FD_CLOEXEC`.
    pub fn dup_cloexec(&mut self, oldfd: i32) -> Result<i32, i32> {
        self.dup_with_cloexec(oldfd, true)
    }

    pub fn dup_with_cloexec(&mut self, oldfd: i32, cloexec: bool) -> Result<i32, i32> {
        let file = match self.entries.get(&oldfd) {
            Some(entry) => Arc::clone(&entry.file),
            None => return Err(-errno::EBADF),
        };
        let fd = self.alloc_fd()?;
        self.entries.insert(fd, FdEntry { file, cloexec });
        Ok(fd)
    }

    /// `dup2`: atomically point `newfd` at the same open file as `oldfd`.
    pub fn dup2(&mut self, oldfd: i32, newfd: i32) -> Result<i32, i32> {
        self.dup2_replacing(oldfd, newfd).map(|(fd, _)| fd)
    }

    /// `dup2` that returns any replaced entry for deferred drop outside locks.
    pub fn dup2_replacing(
        &mut self,
        oldfd: i32,
        newfd: i32,
    ) -> Result<(i32, Option<FdEntry>), i32> {
        if newfd < 0 {
            return Err(-errno::EBADF);
        }
        let file = match self.entries.get(&oldfd) {
            Some(entry) => Arc::clone(&entry.file),
            None => return Err(-errno::EBADF),
        };
        if oldfd == newfd {
            return Ok((newfd, None));
        }
        if !self.entries.contains_key(&newfd) && self.entries.len() >= self.limit {
            return Err(-errno::EMFILE);
        }
        let old = self.entries.insert(
            newfd,
            FdEntry {
                file,
                cloexec: false,
            },
        );
        Ok((newfd, old))
    }

    pub fn set_cloexec(&mut self, fd: i32, cloexec: bool) -> Result<(), i32> {
        let entry = self.entries.get_mut(&fd).ok_or(-errno::EBADF)?;
        entry.cloexec = cloexec;
        Ok(())
    }

    pub fn is_cloexec(&self, fd: i32) -> Result<bool, i32> {
        self.entries
            .get(&fd)
            .map(|e| e.cloexec)
            .ok_or(-errno::EBADF)
    }

    /// Close one descriptor.  Dropping the last `Arc<OpenFile>` releases the backend.
    pub fn close(&mut self, fd: i32) -> Result<(), i32> {
        self.entries.remove(&fd).map(|_| ()).ok_or(-errno::EBADF)
    }

    /// Remove one descriptor, returning the entry so it can be dropped outside locks.
    pub fn remove(&mut self, fd: i32) -> Option<FdEntry> {
        self.entries.remove(&fd)
    }

    /// Remove all `cloexec` entries, returning how many descriptors were closed.
    pub fn close_cloexec(&mut self) -> usize {
        let mut closed = 0usize;
        self.entries.retain(|_, entry| {
            if entry.cloexec {
                closed += 1;
                false
            } else {
                true
            }
        });
        closed
    }

    /// Close every descriptor (process teardown), returning how many were closed.
    pub fn close_all(&mut self) -> usize {
        let old = core::mem::take(&mut self.entries);
        old.len()
    }

    /// Build the descriptor table inherited by a spawned child: all
    /// non-`cloexec` entries sharing the same `Arc<OpenFile>` (shared offset,
    /// flock and event state), with `cloexec` cleared in the child.
    pub fn clone_inherited(&self) -> FdTable {
        let mut out = FdTable::with_limit(self.limit);
        for (&fd, entry) in &self.entries {
            if !entry.cloexec {
                out.entries.insert(
                    fd,
                    FdEntry {
                        file: Arc::clone(&entry.file),
                        cloexec: false,
                    },
                );
            }
        }
        out
    }
}

impl Default for FdTable {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Minimal in-memory file backend (useful for tests and pseudo files)
// ---------------------------------------------------------------------------

struct MemFileInner {
    inode: InodeId,
    path: Option<Path>,
    kind: FileKind,
    mode: u32,
    data: Vec<u8>,
}

pub struct MemFile {
    inner: ModuleLock<MemFileInner>,
}

impl MemFile {
    pub fn new_file(inode: u64, path: Option<Path>, mode: u32, data: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            inner: ModuleLock::new(MemFileInner {
                inode: InodeId(inode),
                path,
                kind: FileKind::File,
                mode: mode & 0o777,
                data,
            }),
        })
    }

    pub fn new_dir(inode: u64, path: Option<Path>, mode: u32) -> Arc<Self> {
        Arc::new(Self {
            inner: ModuleLock::new(MemFileInner {
                inode: InodeId(inode),
                path,
                kind: FileKind::Dir,
                mode: mode & 0o777,
                data: Vec::new(),
            }),
        })
    }

    pub fn data(&self) -> Vec<u8> {
        self.inner.lock().data.clone()
    }
}

impl FileOps for MemFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let inner = self.inner.lock();
        if inner.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        let offset = usize::try_from(offset).map_err(|_| -errno::EINVAL)?;
        if offset >= inner.data.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (inner.data.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&inner.data[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        let mut inner = self.inner.lock();
        if inner.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        let offset = usize::try_from(offset).map_err(|_| -errno::EINVAL)?;
        let end = offset.checked_add(buf.len()).ok_or(-errno::ENOSPC)?;
        if end > inner.data.len() {
            inner.data.resize(end, 0);
        }
        inner.data[offset..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn stat(&self) -> Result<FileStat, i32> {
        let inner = self.inner.lock();
        Ok(FileStat {
            inode: inner.inode,
            kind: inner.kind,
            size: inner.data.len() as u64,
            mode: inner.mode,
        })
    }

    fn truncate(&self, size: u64) -> Result<(), i32> {
        let mut inner = self.inner.lock();
        if inner.kind == FileKind::Dir {
            return Err(-errno::EISDIR);
        }
        let size = usize::try_from(size).map_err(|_| -errno::EINVAL)?;
        inner.data.resize(size, 0);
        Ok(())
    }

    fn poll_events(&self) -> EventMask {
        let inner = self.inner.lock();
        if inner.kind == FileKind::Dir {
            EventMask::READABLE
        } else {
            EventMask::READABLE | EventMask::WRITABLE
        }
    }

    fn identity(&self) -> Option<FileIdentity> {
        let inner = self.inner.lock();
        Some(FileIdentity {
            inode: inner.inode,
            path: inner.path.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// Pipe (bounded ring with level-triggered readiness events)
// ---------------------------------------------------------------------------

struct PipeInner {
    buf: VecDeque<u8>,
    capacity: usize,
    reader_alive: bool,
    writer_alive: bool,
    read_events: Arc<EventState>,
    write_events: Arc<EventState>,
}

fn pipe_masks(inner: &PipeInner) -> (EventMask, EventMask) {
    let mut read = EventMask::NONE;
    if !inner.buf.is_empty() || !inner.writer_alive {
        read |= EventMask::READABLE;
    }
    if !inner.writer_alive {
        read |= EventMask::PEER_CLOSED;
    }

    let mut write = EventMask::NONE;
    if inner.reader_alive && inner.buf.len() < inner.capacity {
        write |= EventMask::WRITABLE;
    }
    if !inner.reader_alive {
        write |= EventMask::PEER_CLOSED;
    }
    (read, write)
}

/// Publish an exact readiness mask into a level-triggered `EventState`:
/// clear bits that stopped being true, then notify bits that became true.
fn publish_one(events: &EventState, desired: EventMask, batches: &mut Vec<WakeBatch>) {
    let current = events.bits();
    let stale = current.difference(desired);
    if !stale.is_empty() {
        events.clear(stale);
    }
    if !desired.is_empty() {
        let batch = events.notify(desired);
        if !batch.is_empty() {
            batches.push(batch);
        }
    }
}

fn dispatch_batches(batches: Vec<WakeBatch>) {
    #[cfg(target_arch = "riscv64")]
    {
        for batch in batches {
            let _ = crate::task::wake_batch(batch);
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        drop(batches);
    }
}

struct PipeReadEnd {
    inner: Arc<ModuleLock<PipeInner>>,
    events: Arc<EventState>,
}

impl FileOps for PipeReadEnd {
    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (result, batches) = {
            let mut inner = self.inner.lock();
            let result = if inner.buf.is_empty() {
                if inner.writer_alive {
                    Err(-errno::EAGAIN)
                } else {
                    Ok(0)
                }
            } else {
                let n = inner.buf.len().min(buf.len());
                for slot in &mut buf[..n] {
                    *slot = inner.buf.pop_front().unwrap();
                }
                Ok(n)
            };
            let (read_mask, write_mask) = pipe_masks(&inner);
            let mut batches = Vec::new();
            publish_one(&inner.read_events, read_mask, &mut batches);
            publish_one(&inner.write_events, write_mask, &mut batches);
            (result, batches)
        };
        dispatch_batches(batches);
        result
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<usize, i32> {
        Err(-errno::EBADF)
    }

    fn stat(&self) -> Result<FileStat, i32> {
        let inner = self.inner.lock();
        Ok(FileStat {
            inode: InodeId(0),
            kind: FileKind::Pipe,
            size: inner.buf.len() as u64,
            mode: 0o600,
        })
    }

    fn truncate(&self, _size: u64) -> Result<(), i32> {
        Err(-errno::EINVAL)
    }

    fn poll_events(&self) -> EventMask {
        let inner = self.inner.lock();
        pipe_masks(&inner).0
    }

    fn wait_state(&self) -> Option<Arc<EventState>> {
        Some(Arc::clone(&self.events))
    }

    fn release(&self) {
        let batches = {
            let mut inner = self.inner.lock();
            inner.reader_alive = false;
            if !inner.reader_alive && !inner.writer_alive {
                inner.buf.clear();
            }
            let (read_mask, write_mask) = pipe_masks(&inner);
            let mut batches = Vec::new();
            publish_one(&inner.read_events, read_mask, &mut batches);
            publish_one(&inner.write_events, write_mask, &mut batches);
            batches
        };
        dispatch_batches(batches);
    }
}

struct PipeWriteEnd {
    inner: Arc<ModuleLock<PipeInner>>,
    events: Arc<EventState>,
}

impl FileOps for PipeWriteEnd {
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, i32> {
        Err(-errno::EBADF)
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, i32> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (result, batches) = {
            let mut inner = self.inner.lock();
            let result = if !inner.reader_alive {
                Err(-EPIPE)
            } else {
                let avail = inner.capacity.saturating_sub(inner.buf.len());
                if avail == 0 {
                    Err(-errno::EAGAIN)
                } else {
                    let n = avail.min(buf.len());
                    for &byte in &buf[..n] {
                        inner.buf.push_back(byte);
                    }
                    Ok(n)
                }
            };
            let (read_mask, write_mask) = pipe_masks(&inner);
            let mut batches = Vec::new();
            publish_one(&inner.read_events, read_mask, &mut batches);
            publish_one(&inner.write_events, write_mask, &mut batches);
            (result, batches)
        };
        dispatch_batches(batches);
        result
    }

    fn stat(&self) -> Result<FileStat, i32> {
        let inner = self.inner.lock();
        Ok(FileStat {
            inode: InodeId(0),
            kind: FileKind::Pipe,
            size: inner.buf.len() as u64,
            mode: 0o600,
        })
    }

    fn truncate(&self, _size: u64) -> Result<(), i32> {
        Err(-errno::EINVAL)
    }

    fn poll_events(&self) -> EventMask {
        let inner = self.inner.lock();
        pipe_masks(&inner).1
    }

    fn wait_state(&self) -> Option<Arc<EventState>> {
        Some(Arc::clone(&self.events))
    }

    fn release(&self) {
        let batches = {
            let mut inner = self.inner.lock();
            inner.writer_alive = false;
            if !inner.reader_alive && !inner.writer_alive {
                inner.buf.clear();
            }
            let (read_mask, write_mask) = pipe_masks(&inner);
            let mut batches = Vec::new();
            publish_one(&inner.read_events, read_mask, &mut batches);
            publish_one(&inner.write_events, write_mask, &mut batches);
            batches
        };
        dispatch_batches(batches);
    }
}

pub struct PipeEnds {
    pub read: Arc<OpenFile>,
    pub write: Arc<OpenFile>,
}

pub struct Pipe;

impl Pipe {
    /// Default pipe buffer capacity in bytes.
    pub const DEFAULT_CAPACITY: usize = 64 * 1024;

    /// Create a blocking pipe pair with the default buffer capacity.
    pub fn pair() -> Result<PipeEnds, i32> {
        Self::new_with_flags(Self::DEFAULT_CAPACITY, 0)
    }

    /// Create a blocking pipe pair with an explicit buffer capacity (must be non-zero).
    pub fn new(capacity: usize) -> Result<PipeEnds, i32> {
        Self::new_with_flags(capacity, 0)
    }

    /// Create a pipe pair; `flags` carries `OpenFlags` bits (e.g. `NONBLOCK`).
    pub fn new_with_flags(capacity: usize, flags: u32) -> Result<PipeEnds, i32> {
        if capacity == 0 {
            return Err(-errno::EINVAL);
        }
        let read_events = Arc::new(EventState::new());
        let write_events = Arc::new(EventState::new());
        let inner = Arc::new(ModuleLock::new(PipeInner {
            buf: VecDeque::new(),
            capacity,
            reader_alive: true,
            writer_alive: true,
            read_events: Arc::clone(&read_events),
            write_events: Arc::clone(&write_events),
        }));
        {
            let lock = inner.lock();
            let (read_mask, write_mask) = pipe_masks(&lock);
            let mut batches = Vec::new();
            publish_one(&lock.read_events, read_mask, &mut batches);
            publish_one(&lock.write_events, write_mask, &mut batches);
            drop(lock);
            dispatch_batches(batches);
        }

        let read_ops: Arc<dyn FileOps> = Arc::new(PipeReadEnd {
            inner: Arc::clone(&inner),
            events: read_events,
        });
        let write_ops: Arc<dyn FileOps> = Arc::new(PipeWriteEnd {
            inner,
            events: write_events,
        });
        let extra = OpenFlags::from_raw(flags & OpenFlags::NONBLOCK.0);
        let read = OpenFile::new(read_ops, OpenFlags::RDONLY | extra);
        let write = OpenFile::new(write_ops, OpenFlags::WRONLY | extra);
        Ok(PipeEnds { read, write })
    }
}
