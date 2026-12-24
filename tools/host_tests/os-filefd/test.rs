//! Host-side offline tests for the Wave 1 file-object / FD / pipe skeleton.
//!
//! Run with `tools/host_tests/os-filefd/run.sh` (or compile this file directly
//! with `rustc --edition=2021 --test`).

#![allow(dead_code)]

extern crate alloc;

#[path = "../../../os/src/errno.rs"]
mod errno;

#[path = "../../../os/src/sync/mod.rs"]
mod sync;

#[path = "../../../os/src/fs/fileobj.rs"]
mod fileobj;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fileobj::{
    EventMask, EventState, FdTable, FileIdentity, FileKind, FileOps, FileStat, FlockMode, InodeId,
    MemFile, OpenFile, OpenFlags, Path, Pipe, SeekWhence,
};

const EAGAIN: i32 = -errno::EAGAIN;
const EBADF: i32 = -errno::EBADF;
const EINVAL: i32 = -errno::EINVAL;
const EMFILE: i32 = -errno::EMFILE;
const ENAMETOOLONG: i32 = -errno::ENAMETOOLONG;
const EPIPE: i32 = -32;

/// Counting in-memory backend used to observe last-close `release`.
struct CountingOps {
    data: Mutex<Vec<u8>>,
    releases: AtomicUsize,
    inode: InodeId,
}

impl CountingOps {
    fn new(inode: u64, initial: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(initial.to_vec()),
            releases: AtomicUsize::new(0),
            inode: InodeId(inode),
        })
    }

    fn releases(&self) -> usize {
        self.releases.load(Ordering::SeqCst)
    }
}

impl FileOps for CountingOps {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let data = self.data.lock().unwrap();
        let off = offset as usize;
        if off >= data.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (data.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        let mut data = self.data.lock().unwrap();
        let off = offset as usize;
        let end = off.checked_add(buf.len()).ok_or(-errno::ENOSPC)?;
        if end > data.len() {
            data.resize(end, 0);
        }
        data[off..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn stat(&self) -> Result<FileStat, i32> {
        let data = self.data.lock().unwrap();
        Ok(FileStat {
            inode: self.inode,
            kind: FileKind::File,
            size: data.len() as u64,
            mode: 0o644,
        })
    }

    fn truncate(&self, size: u64) -> Result<(), i32> {
        self.data.lock().unwrap().resize(size as usize, 0);
        Ok(())
    }

    fn poll_events(&self) -> EventMask {
        EventMask::READABLE | EventMask::WRITABLE
    }

    fn identity(&self) -> Option<FileIdentity> {
        Some(FileIdentity {
            inode: self.inode,
            path: None,
        })
    }

    fn release(&self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn path_and_identity_rules() {
    assert_eq!(Path::root().as_str(), "");
    assert_eq!(Path::from_relative("").unwrap(), Path::root());
    assert_eq!(
        Path::from_relative("saves/a.zip").unwrap().as_str(),
        "saves/a.zip"
    );
    assert_eq!(Path::from_relative("/abs").unwrap_err(), EINVAL);
    assert_eq!(Path::from_relative("a//b").unwrap_err(), EINVAL);
    assert_eq!(Path::from_relative("a/./b").unwrap_err(), EINVAL);
    assert_eq!(Path::from_relative("a/../b").unwrap_err(), EINVAL);
    assert_eq!(Path::from_relative("a\0b").unwrap_err(), EINVAL);
    let long = "x".repeat(513);
    assert_eq!(Path::from_relative(&long).unwrap_err(), ENAMETOOLONG);

    let shared = Path::from_relative("README.txt").unwrap();
    let id = FileIdentity {
        inode: InodeId(7),
        path: Some(shared.clone()),
    };
    let unlinked = FileIdentity {
        inode: InodeId(7),
        path: None,
    };
    assert_eq!(id.inode, unlinked.inode);
    assert_ne!(id, unlinked);
}

#[test]
fn open_flags_access_modes() {
    assert!(OpenFlags::RDONLY.can_read());
    assert!(!OpenFlags::RDONLY.can_write());
    assert!(!OpenFlags::WRONLY.can_read());
    assert!(OpenFlags::WRONLY.can_write());
    assert!(OpenFlags::RDWR.can_read());
    assert!(OpenFlags::RDWR.can_write());
    assert!(!OpenFlags::RDWR.is_append());
    assert!((OpenFlags::WRONLY | OpenFlags::APPEND).is_append());
    assert_eq!(OpenFlags::RDWR.access_mode(), OpenFlags::RDWR.0 & 3);
}

#[test]
fn openfile_read_write_pread_pwrite_seek_append() {
    let file_ops = MemFile::new_file(
        11,
        Some(Path::from_relative("notes.txt").unwrap()),
        0o644,
        b"hello".to_vec(),
    );
    let file = OpenFile::new(file_ops.clone(), OpenFlags::RDWR);
    assert_eq!(file.offset(), 0);

    let mut buf = [0u8; 2];
    assert_eq!(file.read(&mut buf).unwrap(), 2);
    assert_eq!(&buf, b"he");
    assert_eq!(file.offset(), 2);

    assert_eq!(file.pwrite(4, b"XY").unwrap(), 2);
    assert_eq!(file.offset(), 2, "pwrite must not move the shared cursor");
    assert_eq!(file.pread(0, &mut buf[..]).unwrap(), 2);
    assert_eq!(&buf, b"he");

    let mut full = [0u8; 6];
    assert_eq!(file.pread(0, &mut full).unwrap(), 6);
    assert_eq!(&full, b"hellXY");
    assert_eq!(file.offset(), 2);

    // Seek Current/Set/End and negative result rejection.
    assert_eq!(file.seek(-1, SeekWhence::Current).unwrap(), 1);
    assert_eq!(file.offset(), 1);
    assert_eq!(file.seek(3, SeekWhence::Set).unwrap(), 3);
    assert_eq!(file.seek(-2, SeekWhence::End).unwrap(), 4);
    assert_eq!(file.read(&mut buf).unwrap(), 2);
    assert_eq!(&buf, b"XY");
    assert_eq!(file.seek(-100, SeekWhence::Set).unwrap_err(), EINVAL);

    // Access-mode enforcement.
    let ro = OpenFile::new(file_ops.clone(), OpenFlags::RDONLY);
    assert_eq!(ro.write(b"nope").unwrap_err(), EBADF);
    assert_eq!(ro.pwrite(0, b"nope").unwrap_err(), EBADF);
    assert_eq!(ro.truncate(0).unwrap_err(), EBADF);
    let wo = OpenFile::new(file_ops.clone(), OpenFlags::WRONLY);
    assert_eq!(wo.read(&mut buf).unwrap_err(), EBADF);
    assert_eq!(wo.pread(0, &mut buf).unwrap_err(), EBADF);

    // O_APPEND writes at EOF and leaves the cursor at the new end.
    let app = OpenFile::new(file_ops.clone(), OpenFlags::WRONLY | OpenFlags::APPEND);
    assert_eq!(app.write(b"!").unwrap(), 1);
    assert_eq!(app.offset(), 7);
    assert_eq!(file_ops.data(), b"hellXY!");

    // Metadata / identity / truncate / sync.
    let st = file.stat().unwrap();
    assert_eq!(st.inode, InodeId(11));
    assert_eq!(st.kind, FileKind::File);
    assert_eq!(st.size, 7);
    assert_eq!(file.identity().unwrap().path.unwrap().as_str(), "notes.txt");
    file.truncate(3).unwrap();
    assert_eq!(file.stat().unwrap().size, 3);
    file.sync().unwrap();
}

#[test]
fn fdtable_dup_dup2_recycles_lowest_fd() {
    let ops = CountingOps::new(21, b"abcdef");
    let dyn_ops: Arc<dyn FileOps> = ops.clone();
    let file = OpenFile::new(dyn_ops.clone(), OpenFlags::RDWR);
    let mut table = FdTable::new();
    assert!(table.is_empty());

    let fd3 = table.insert(file.clone(), false).unwrap();
    assert_eq!(fd3, 3);
    let fd4 = table.dup(fd3).unwrap();
    assert_eq!(fd4, 4);
    assert!(Arc::ptr_eq(
        &table.get(fd3).unwrap().file,
        &table.get(fd4).unwrap().file
    ));
    let fd5 = table.dup_cloexec(fd4).unwrap();
    assert_eq!(fd5, 5);
    assert!(table.get(fd3).unwrap().cloexec == false);
    assert!(table.get(fd4).unwrap().cloexec == false);
    assert!(table.get(fd5).unwrap().cloexec == true);

    // Shared offset through dup.
    let mut buf = [0u8; 2];
    let mut moved = 0u64;
    for fd in [fd3, fd4] {
        let f = table.get(fd).unwrap().file.clone();
        assert_eq!(f.read(&mut buf).unwrap(), 2);
        assert_eq!(f.offset(), moved + 2);
        moved += 2;
    }
    assert_eq!(&buf, b"cd");
    assert_eq!(table.get(fd5).unwrap().file.offset(), 4);
    {
        let f = table.get(fd3).unwrap().file.clone();
        assert_eq!(f.pread(0, &mut buf).unwrap(), 2);
        assert_eq!(&buf, b"ab");
        assert_eq!(f.offset(), 4);
    }

    // Closing the middle slot recycles the lowest free fd.
    table.close(fd4).unwrap();
    assert_eq!(table.close(fd4).unwrap_err(), EBADF);
    let fd4b = table.insert(file.clone(), false).unwrap();
    assert_eq!(fd4b, 4);
    assert_eq!(table.len(), 3);

    // dup2 replaces target, clears cloexec, shares the same OpenFile arc.
    let other_ops = CountingOps::new(22, b"zz");
    let other_dyn: Arc<dyn FileOps> = other_ops.clone();
    let other = OpenFile::new(other_dyn, OpenFlags::RDWR);
    let fd6 = table.insert(other.clone(), true).unwrap();
    drop(other);
    assert_eq!(fd6, 6);
    assert_eq!(table.dup2(fd3, fd6).unwrap(), 6);
    assert!(Arc::ptr_eq(
        &table.get(fd3).unwrap().file,
        &table.get(fd6).unwrap().file
    ));
    assert!(!table.get(fd6).unwrap().cloexec);
    assert_eq!(
        other_ops.releases(),
        1,
        "replacing the last fd releases old file"
    );
    assert_eq!(table.dup2(fd3, fd3).unwrap(), fd3);
    assert_eq!(table.dup2(999, fd6).unwrap_err(), EBADF);
    assert_eq!(table.dup2(fd3, -1).unwrap_err(), EBADF);
    assert_eq!(table.set_cloexec(fd6, true).unwrap(), ());
    assert!(table.is_cloexec(fd6).unwrap());
    assert_eq!(table.set_cloexec(999, true).unwrap_err(), EBADF);
    assert_eq!(table.dup2(fd3, fd3).unwrap(), fd3);
    assert!(
        table.is_cloexec(fd6).unwrap(),
        "dup2(fd, fd) leaves the descriptor unchanged"
    );
    assert_eq!(ops.releases(), 0, "dups keep the open file alive");
}

#[test]
fn fdtable_cloexec_close_all_and_limit_no_leak() {
    let mut table = FdTable::with_limit(3);
    let mut ops = Vec::new();
    let mut fds = Vec::new();
    for i in 0..3u64 {
        let backend = CountingOps::new(100 + i, b"");
        let dyn_ops: Arc<dyn FileOps> = backend.clone();
        let file = OpenFile::new(dyn_ops, OpenFlags::RDWR);
        let fd = table.insert(file, i == 1).unwrap();
        assert_eq!(fd, 3 + i as i32);
        ops.push(backend);
        fds.push(fd);
    }
    assert_eq!(table.len(), table.limit());
    let extra_ops = CountingOps::new(200, b"");
    let extra_dyn: Arc<dyn FileOps> = extra_ops.clone();
    let extra = OpenFile::new(extra_dyn, OpenFlags::RDWR);
    assert_eq!(table.insert(extra.clone(), false).unwrap_err(), EMFILE);

    // Close-cloexec only closes marked entries (fd 4 here).
    assert_eq!(table.close_cloexec(), 1);
    assert!(!table.contains(fds[1]));
    assert!(table.contains(fds[0]));
    assert!(table.contains(fds[2]));
    assert_eq!(ops[1].releases(), 1);
    assert_eq!(ops[0].releases(), 0);
    assert_eq!(ops[2].releases(), 0);

    // Freed slot is immediately reusable, so no FD leak under limit pressure.
    let fd_recycled = table.insert(extra.clone(), false).unwrap();
    assert_eq!(fd_recycled, fds[1]);
    drop(extra);

    // Last close releases the backend exactly once.
    assert_eq!(table.close(fd_recycled).unwrap(), ());
    assert_eq!(extra_ops.releases(), 1);
    assert_eq!(table.close_all(), 2);
    assert!(table.is_empty());
    assert_eq!(ops[0].releases(), 1);
    assert_eq!(ops[2].releases(), 1);
}

#[test]
fn independent_open_files_have_independent_offsets() {
    let ops = CountingOps::new(31, b"0123456789");
    let dyn_ops: Arc<dyn FileOps> = ops.clone();
    let a = OpenFile::new(dyn_ops.clone(), OpenFlags::RDWR);
    let b = OpenFile::new(dyn_ops, OpenFlags::RDWR);
    assert!(!Arc::ptr_eq(&a, &b));
    let mut one = [0u8; 1];
    a.read(&mut one).unwrap();
    a.read(&mut one).unwrap();
    assert_eq!(&one, b"1");
    assert_eq!(a.offset(), 2);
    assert_eq!(b.offset(), 0);
    b.read(&mut one).unwrap();
    assert_eq!(&one, b"0");
    assert_eq!(a.offset(), 2);
    assert_eq!(b.offset(), 1);

    // Independent open files have no shared event state by default.
    assert!(a.wait_state().is_none());
    assert!(b.wait_state().is_none());
}

#[test]
fn flock_shared_exclusive_dup_and_drop_semantics() {
    let ops = CountingOps::new(41, b"");
    let dyn_ops: Arc<dyn FileOps> = ops.clone();
    let file = OpenFile::new(dyn_ops, OpenFlags::RDWR);
    let mut table = FdTable::new();
    let fd1 = table.insert(file, false).unwrap();
    let fd2 = table.dup(fd1).unwrap();

    let f = table.get(fd1).unwrap().file.clone();
    assert!(!f.flock_state().is_locked());
    f.flock(1, FlockMode::Shared).unwrap();
    f.flock(2, FlockMode::Shared).unwrap();
    assert_eq!(f.flock_state().shared_owners(), &[1, 2]);
    assert_eq!(f.flock_state().owner_mode(1), Some(FlockMode::Shared));

    // Shared locks conflict with exclusive acquisition by another owner.
    assert_eq!(f.flock(2, FlockMode::Exclusive).unwrap_err(), EAGAIN);
    assert_eq!(f.flock(3, FlockMode::Exclusive).unwrap_err(), EAGAIN);
    assert_eq!(
        table.get(fd2).unwrap().file.flock_state(),
        f.flock_state(),
        "dup shares flock state"
    );

    // Unlock owner 2, then owner 1 upgrades to exclusive.
    f.flock(2, FlockMode::Unlock).unwrap();
    f.flock(1, FlockMode::Exclusive).unwrap();
    assert_eq!(f.flock_state().exclusive_owner(), Some(1));
    assert!(f.flock_state().shared_owners().is_empty());
    assert_eq!(f.flock(2, FlockMode::Shared).unwrap_err(), EAGAIN);
    assert_eq!(f.flock(2, FlockMode::Exclusive).unwrap_err(), EAGAIN);

    // Exclusive owner downgrades to shared; another shared owner can then join.
    f.flock(1, FlockMode::Shared).unwrap();
    assert_eq!(f.flock_state().exclusive_owner(), None);
    f.flock(2, FlockMode::Shared).unwrap();
    assert_eq!(f.flock(2, FlockMode::Exclusive).unwrap_err(), EAGAIN);

    // Non-owner unlock does not disturb existing locks.
    f.flock(99, FlockMode::Unlock).unwrap();
    assert_eq!(f.flock_state().shared_owners(), &[1, 2]);

    // Both owners unlock; closure of one dup keeps the OpenFile (and lock) alive.
    f.flock(2, FlockMode::Unlock).unwrap();
    table.close(fd1).unwrap();
    assert_eq!(f.flock_state().shared_owners(), &[1]);
    table.close(fd2).unwrap();
    let weak = Arc::downgrade(&f);
    drop(f);
    assert!(weak.upgrade().is_none(), "last close releases OpenFile");
    assert_eq!(
        ops.releases(),
        1,
        "only the final close calls backend release"
    );
}

#[test]
fn pipe_read_write_eof_peer_closed_and_partial_io() {
    assert_eq!(Pipe::new(0).err(), Some(EINVAL));

    let ends = Pipe::new(4).unwrap();
    let read = ends.read;
    let write = ends.write;

    // Empty pipe with live writer: neither readable nor peer closed.
    assert_eq!(read.poll_events(), EventMask::NONE);
    assert!(write.poll_events().contains(EventMask::WRITABLE));
    assert!(!write.poll_events().contains(EventMask::PEER_CLOSED));
    let mut buf = [0u8; 8];
    assert_eq!(read.read(&mut buf).unwrap_err(), EAGAIN);
    assert_eq!(read.poll_events(), EventMask::NONE);

    // Write fills the buffer; partial writes and EAGAIN at capacity.
    assert_eq!(write.write(b"ab").unwrap(), 2);
    assert!(read.poll_events().contains(EventMask::READABLE));
    assert!(!read.poll_events().contains(EventMask::PEER_CLOSED));
    assert!(write.poll_events().contains(EventMask::WRITABLE));
    assert_eq!(write.write(b"cdef").unwrap(), 2);
    assert!(!write.poll_events().contains(EventMask::WRITABLE));
    assert_eq!(write.write(b"x").unwrap_err(), EAGAIN);

    // Reader drains some; writer becomes writable again.
    assert_eq!(read.read(&mut buf[..3]).unwrap(), 3);
    assert_eq!(&buf[..3], b"abc");
    assert!(write.poll_events().contains(EventMask::WRITABLE));
    assert_eq!(write.write(b"XY").unwrap(), 2);
    assert_eq!(read.read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..3], b"dXY");
    assert_eq!(read.stat().unwrap().kind, FileKind::Pipe);
    assert_eq!(read.stat().unwrap().size, 0);
    assert!(!read.poll_events().contains(EventMask::READABLE));

    // Writer close sets PEER_CLOSED/EOF; read returns 0 forever.
    drop(write);
    let events = read.poll_events();
    assert!(events.contains(EventMask::READABLE));
    assert!(events.contains(EventMask::PEER_CLOSED));
    assert_eq!(read.read(&mut buf).unwrap(), 0);
    assert_eq!(read.read(&mut buf).unwrap(), 0);
    assert_eq!(read.truncate(0).unwrap_err(), EBADF);
    assert_eq!(read.write(b"x").unwrap_err(), EBADF);

    // Reader close notifies writer via PEER_CLOSED and writes fail with EPIPE.
    let ends = Pipe::new(4).unwrap();
    let read = ends.read;
    let write = ends.write;
    drop(read);
    let events = write.poll_events();
    assert!(events.contains(EventMask::PEER_CLOSED));
    assert!(!events.contains(EventMask::WRITABLE));
    assert_eq!(write.write(b"x").unwrap_err(), EPIPE);
}

#[test]
fn pipe_event_state_bits_follow_readiness() {
    let ends = Pipe::new(8).unwrap();
    let read = ends.read;
    let write = ends.write;
    let read_events = read.wait_state().expect("pipe read end has event state");
    let write_events = write.wait_state().expect("pipe write end has event state");
    assert_eq!(read_events.bits(), EventMask::NONE);
    assert!(write_events.bits().contains(EventMask::WRITABLE));

    assert_eq!(write.write(b"hello").unwrap(), 5);
    assert!(read_events.bits().contains(EventMask::READABLE));
    let mut buf = [0u8; 8];
    assert_eq!(read.read(&mut buf[..5]).unwrap(), 5);
    assert!(!read_events.bits().contains(EventMask::READABLE));

    drop(write);
    assert!(read_events.bits().contains(EventMask::PEER_CLOSED));
    assert!(read_events.bits().contains(EventMask::READABLE));

    // EventState direct notify/clear behavior (level-triggered bits).
    let state = EventState::new();
    let batch = state.notify(EventMask::WRITABLE);
    assert!(batch.is_empty());
    assert_eq!(state.try_wait(EventMask::WRITABLE), EventMask::WRITABLE);
    state.clear(EventMask::WRITABLE);
    assert_eq!(state.try_wait(EventMask::WRITABLE), EventMask::NONE);
}

#[test]
fn mock_memfile_backend_semantics() {
    let file = MemFile::new_file(55, None, 0o640, b"data".to_vec());
    let open = OpenFile::new(file.clone(), OpenFlags::RDWR);
    assert_eq!(
        open.poll_events(),
        EventMask::READABLE | EventMask::WRITABLE
    );
    let st = open.stat().unwrap();
    assert_eq!(st.inode, InodeId(55));
    assert_eq!(st.kind, FileKind::File);
    assert_eq!(st.size, 4);
    assert_eq!(open.identity().unwrap().inode, InodeId(55));

    let dir = MemFile::new_dir(56, Some(Path::root()), 0o755);
    assert_eq!(dir.stat().unwrap().kind, FileKind::Dir);
    let mut buf = [0u8; 4];
    assert_eq!(dir.read_at(0, &mut buf).unwrap_err(), -errno::EISDIR);
    assert_eq!(dir.write_at(0, b"x").unwrap_err(), -errno::EISDIR);
}
