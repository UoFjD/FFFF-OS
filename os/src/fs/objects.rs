//! Kernel-backed `FileOps` adapters: OverlayFS files and the serial console.
//!
//! These glue the kernel `/rw` VFS and UART to the generic file-object layer
//! (`os/src/fs/fileobj.rs`).  `FileOps::release` closes the underlying backend
//! handle exactly when the last `Arc<OpenFile>` drops, so `dup`/`spawn` sharing
//! and close-on-exec/process teardown follow POSIX last-close semantics.

use alloc::sync::Arc;

use crate::drivers::uart;
use crate::fs::fileobj::{
    EventMask, FdTable, FileIdentity, FileKind, FileOps, FileStat, InodeId, OpenFile, OpenFlags,
    Path,
};
use crate::fs::fileobj::{EventState, FileKind as ObjKind};
use crate::fs::{self, FileKind as VfsKind, FsHandle};
use crate::task;

/// `FileOps` backend for an open `/rw` file handle.
pub struct OverlayFileOps {
    handle: FsHandle,
    inode: u64,
    path: Option<Path>,
}

impl OverlayFileOps {
    pub fn new(handle: FsHandle, inode: u64, path: Option<Path>) -> Self {
        Self {
            handle,
            inode,
            path,
        }
    }

    pub fn handle(&self) -> FsHandle {
        self.handle
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_ref()
    }
}

fn convert_kind(kind: u8) -> FileKind {
    if kind == VfsKind::Dir as u8 {
        FileKind::Dir
    } else {
        FileKind::File
    }
}

impl FileOps for OverlayFileOps {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        fs::pread(self.handle, offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, i32> {
        fs::pwrite(self.handle, offset, buf)
    }

    fn stat(&self) -> Result<FileStat, i32> {
        let st = fs::fstat(self.handle)?;
        Ok(FileStat {
            inode: InodeId(st.file_id),
            kind: convert_kind(st.kind),
            size: st.size,
            mode: st.mode,
        })
    }

    fn truncate(&self, size: u64) -> Result<(), i32> {
        fs::truncate(self.handle, size)
    }

    fn sync(&self) -> Result<(), i32> {
        fs::fsync(self.handle)
    }

    fn poll_events(&self) -> EventMask {
        EventMask::READABLE | EventMask::WRITABLE
    }

    fn identity(&self) -> Option<FileIdentity> {
        Some(FileIdentity {
            inode: InodeId(self.inode),
            path: self.path.clone(),
        })
    }

    fn release(&self) {
        let _ = fs::close(self.handle);
    }
}

/// Open a `/rw` path and wrap it as a shared `OpenFile`.
///
/// Returns `(OpenFile, normalized_relative_path, inode_id)`.
pub fn open_file(
    path: &str,
    flags: u32,
    mode: u32,
) -> Result<(Arc<OpenFile>, alloc::string::String, u64), i32> {
    let rel = fs::normalize_rw_path(path)?;
    let handle = fs::open(&rel, flags, mode)?;
    let inode = match fs::fstat(handle) {
        Ok(st) => st.file_id,
        Err(e) => {
            let _ = fs::close(handle);
            return Err(e);
        }
    };
    let rel_path = if rel.is_empty() {
        Some(Path::root())
    } else {
        Path::from_relative(&rel).ok()
    };
    let ops = Arc::new(OverlayFileOps::new(handle, inode, rel_path));
    let file = OpenFile::new(ops, OpenFlags::from_raw(flags));
    Ok((file, rel, inode))
}

/// Console stdin (`fd 0`) backend: reads one byte from the IRQ-fed UART RX ring.
/// `FileOps` adapter for a kernel user-space UDP socket (`SYS_UDP_*`).
///
/// `SYS_UDP_OPEN` returns an ordinary descriptor backed by this object; generic
/// `poll`/`dup`/`close`/spawn fd-actions and the legacy UDP syscalls all reach
/// the same open-file description.  The underlying socket lives in `crate::net`
/// keyed by `udp_id`; its `EventState` is the one netd publishes readiness on.
pub struct UdpSocketOps {
    udp_id: u32,
    events: Arc<EventState>,
}

impl UdpSocketOps {
    pub fn new(udp_id: u32, events: Arc<EventState>) -> Self {
        Self { udp_id, events }
    }

    pub fn id(&self) -> u32 {
        self.udp_id
    }
}

impl FileOps for UdpSocketOps {
    fn stat(&self) -> Result<FileStat, i32> {
        Ok(FileStat {
            inode: InodeId(self.udp_id as u64),
            kind: ObjKind::Socket,
            size: 0,
            mode: 0o666,
        })
    }

    fn poll_events(&self) -> EventMask {
        crate::net::udp_ready(self.udp_id).unwrap_or_else(|_| self.events.bits())
    }

    fn wait_state(&self) -> Option<Arc<EventState>> {
        Some(Arc::clone(&self.events))
    }

    fn udp_socket_id(&self) -> Option<u32> {
        Some(self.udp_id)
    }

    fn release(&self) {
        let _ = crate::net::udp_close(self.udp_id);
    }
}

pub struct ConsoleInOps {
    inode: u64,
}

impl FileOps for ConsoleInOps {
    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        if buf.is_empty() {
            return Ok(0);
        }
        let b = task::wait_uart_rx();
        buf[0] = b;
        Ok(1)
    }

    fn stat(&self) -> Result<FileStat, i32> {
        Ok(FileStat {
            inode: InodeId(self.inode),
            kind: FileKind::File,
            size: 0,
            mode: 0o666,
        })
    }

    fn poll_events(&self) -> EventMask {
        EventMask::READABLE
    }
}

/// Console stdout/stderr (`fd 1`/`2`) backend: non-blocking UART TX ring.
pub struct ConsoleOutOps {
    inode: u64,
}

impl FileOps for ConsoleOutOps {
    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, i32> {
        uart::write_bytes(buf);
        Ok(buf.len())
    }

    fn stat(&self) -> Result<FileStat, i32> {
        Ok(FileStat {
            inode: InodeId(self.inode),
            kind: FileKind::File,
            size: 0,
            mode: 0o666,
        })
    }

    fn poll_events(&self) -> EventMask {
        EventMask::WRITABLE
    }
}

/// Build the standard descriptor table every fresh user process starts with:
/// fd 0 = console input, fd 1/2 = console output, no cloexec.
pub fn default_console_fds() -> FdTable {
    let mut fds = FdTable::new();
    let stdin = OpenFile::new(Arc::new(ConsoleInOps { inode: 1 }), OpenFlags::RDONLY);
    let stdout = OpenFile::new(Arc::new(ConsoleOutOps { inode: 2 }), OpenFlags::WRONLY);
    let stderr = OpenFile::new(Arc::new(ConsoleOutOps { inode: 3 }), OpenFlags::WRONLY);
    let _ = fds.insert_at(0, stdin, false);
    let _ = fds.insert_at(1, stdout, false);
    let _ = fds.insert_at(2, stderr, false);
    fds
}
