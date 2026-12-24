//! Host-managed filesystem. A miss fetches only pages touched by the caller.
//!
//! Protocol v2 (`page_wire.rs`) adds durable commit acknowledgements, explicit FLUSH,
//! real metadata (mode/uid/gid/mtime/ctime/atime/blocks/links), and retry rules for
//! reconnect after an ambiguous transport failure.
use super::{page_wire::*, *};
use crate::{
    bootinfo::BootInfo,
    errno::*,
    net::{self, TcpConn},
};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    vec,
};
use core::cell::RefCell;
type R<T> = Result<T, i32>;
const TIMEOUT: u64 = 5000;
#[derive(Default, Clone, Copy)]
pub struct CacheStats {
    pub cached_pages: usize,
    pub max_pages: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub bytes_served: u64,
}
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub stale: bool,
    pub protocol_version: u32,
    pub durable_seq: u64,
    pub inodes: usize,
    pub image_bytes: u64,
    pub image_id_prefix: [u8; 8],
    pub page_reads: u64,
    pub page_bytes: u64,
    pub reconnects: u64,
    pub calls: u64,
    pub cache: CacheStats,
}
type Key = (u32, u32);

/// Full metadata carried by the wire protocol. The frozen native `FileStat` ABI is
/// derived from it without changing its layout; `mode` exposes the 12 permission bits
/// for compatibility while `Meta::mode` retains the full ext2 `i_mode`.
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct Meta {
    file_id: u32,
    mode: u32,
    size: u64,
    mtime: u32,
    ctime: u32,
    atime: u32,
    blocks: u32,
    kind: u8,
    uid: u16,
    gid: u16,
    links: u16,
}
impl Meta {
    fn stat(&self) -> FileStat {
        FileStat {
            file_id: self.file_id as u64,
            size: self.size,
            mode: self.mode & 0o7777,
            kind: self.kind,
            _pad: [0; 3],
        }
    }
    fn stat_ex(&self) -> FileStatEx {
        FileStatEx {
            version: crate::errno::STATX_VERSION,
            kind: self.kind,
            _pad0: [0; 3],
            mode: self.mode & 0o7777,
            _pad1: 0,
            file_id: self.file_id as u64,
            size: self.size,
            blocks: self.blocks as u64,
            mtime: self.mtime as u64,
            ctime: self.ctime as u64,
            atime: self.atime as u64,
            uid: self.uid as u32,
            gid: self.gid as u32,
            links: self.links as u32,
            raw_mode: self.mode,
        }
    }
}

fn parse_meta(data: &[u8]) -> R<Meta> {
    if data.len() < ATTR_LEN {
        return Err(-EIO);
    }
    Ok(Meta {
        file_id: word(data, 0),
        mode: word(data, 4),
        size: long(data, 8),
        mtime: word(data, 16),
        ctime: word(data, 20),
        atime: word(data, 24),
        blocks: word(data, 28),
        kind: data[32],
        uid: half(data, 36),
        gid: half(data, 38),
        links: half(data, 40),
    })
}

fn current_pagefs_cache_budget() -> usize {
    let bs = crate::mm::buddy::stats();
    let low = crate::mm::accounting::default_low_watermark_frames(bs.total_pages);
    crate::mm::cache_budget::pagefs_cache_budget(bs.total_pages, bs.free_pages, low).pages
}

struct Client {
    addr: [u8; 4],
    port: u16,
    conn: Option<TcpConn>,
    seq: u32,
    identity: [u8; 32],
    stats: Stats,
    paths: BTreeMap<String, u32>,
    attrs: BTreeMap<u32, Meta>,
    listing: Option<(String, Vec<DirEntry>)>,
    pages: BTreeMap<Key, Vec<u8>>,
    clock: VecDeque<Key>,
    used: BTreeSet<Key>,
}

impl Client {
    fn live(&self) -> R<()> {
        if self.stats.stale {
            Err(-ESTALE)
        } else {
            Ok(())
        }
    }
    fn connect(&mut self) -> R<()> {
        self.live()?;
        if let Some(mut c) = self.conn.take() {
            c.close();
        }
        let mut c = TcpConn::connect(self.addr, self.port, 3000)?;
        let mut hello = [0u8; HELLO_LEN];
        c.recv_exact(&mut hello, TIMEOUT)?;
        if &hello[..8] != MAGIC {
            if &hello[..8] == LEGACY_MAGIC {
                crate::kprintln!("PageFS legacy v1 server rejected (-EIO)");
            } else {
                crate::kprintln!("PageFS bad magic (-EIO)");
            }
            c.close();
            return Err(-EIO);
        }
        let size = word(&hello, 40) as u64 * 4096;
        let version = word(&hello, 48);
        let features = word(&hello, 52);
        let max_payload = word(&hello, 56) as usize;
        let max_batch = word(&hello, 60) as usize;
        if version != PROTOCOL_VERSION
            || features & FEATURES != FEATURES
            || max_payload < MAX
            || max_batch < BATCH
        {
            crate::kprintln!("PageFS unsupported protocol version/features");
            c.close();
            return Err(-EIO);
        }
        self.stats.cache.max_pages = current_pagefs_cache_budget();
        if self.stats.image_bytes != 0 {
            if self.identity != hello[8..40] || self.stats.image_bytes != size {
                self.stats.stale = true;
                self.pages.clear();
                self.clock.clear();
                self.used.clear();
                self.attrs.clear();
                self.paths.clear();
                self.listing = None;
                c.close();
                crate::kprintln!("image_id DRIFT detected! -ESTALE");
                return Err(-ESTALE);
            }
            self.stats.reconnects += 1;
        }
        self.identity.copy_from_slice(&hello[8..40]);
        self.stats.image_id_prefix.copy_from_slice(&hello[8..16]);
        self.stats.protocol_version = version;
        self.stats.image_bytes = size;
        self.stats.inodes = word(&hello, 44) as usize;
        self.conn = Some(c);
        Ok(())
    }
    fn exchange(&mut self, frame: &[u8]) -> R<(i32, u64, Vec<u8>)> {
        let c = self.conn.as_mut().ok_or(-ENOTCONN)?;
        c.send_all(frame, TIMEOUT)?;
        let mut h = [0u8; RESPONSE_LEN];
        c.recv_exact(&mut h, TIMEOUT)?;
        let len = word(&h, 8) as usize;
        if word(&h, 0) != self.seq || len > MAX {
            return Err(-EIO);
        }
        let ack = long(&h, 12);
        let mut out = vec![0; len];
        if len > 0 {
            c.recv_exact(&mut out, TIMEOUT)?;
        }
        Ok((word(&h, 4) as i32, ack, out))
    }
    fn call(&mut self, op: u32, id: u32, arg: u32, data: &[u8]) -> R<Vec<u8>> {
        self.live()?;
        if data.len() > MAX {
            return Err(-EINVAL);
        }
        self.seq = self.seq.wrapping_add(1);
        self.stats.calls += 1;
        let mut frame = Vec::with_capacity(REQUEST_LEN + data.len());
        for x in [self.seq, op, id, arg, data.len() as u32] {
            frame.extend(x.to_le_bytes());
        }
        frame.extend_from_slice(data);
        let budget = if op == READV {
            data.len() / 4 * PAGE
        } else {
            data.len()
        };
        net::qos_acquire_nbd(budget);
        let mut result = self.exchange(&frame);
        net::qos_release_nbd(budget);
        if result.is_err() {
            self.connect()?;
            // RET-1: only replay reads and absolute-position/size mutations; ambiguous
            // namespace mutations (mkdir/remove/rename/release/creat/trunc/excl) fail.
            if !retryable(op, id) {
                return Err(-EIO);
            }
            net::qos_acquire_nbd(budget);
            result = self.exchange(&frame);
            net::qos_release_nbd(budget);
        }
        let (status, ack, out) = result?;
        self.stats.durable_seq = ack;
        if status != 0 {
            return Err(status);
        }
        Ok(out)
    }
    fn remember(&mut self, p: &str, m: Meta) {
        if self.paths.len() >= 8192 {
            self.paths.clear();
        }
        self.paths.insert(p.into(), m.file_id);
        self.attrs.insert(m.file_id, m);
    }
    fn stat_meta(&mut self, p: &str) -> R<Meta> {
        self.live()?;
        if let Some(m) = self.paths.get(p).and_then(|id| self.attrs.get(id)) {
            return Ok(*m);
        }
        let data = self.call(STAT, 0, 0, p.as_bytes())?;
        let m = parse_meta(&data)?;
        self.remember(p, m);
        Ok(m)
    }
    fn stat(&mut self, p: &str) -> R<FileStat> {
        Ok(self.stat_meta(p)?.stat())
    }
    fn invalidate_pages(&mut self, i: u32) {
        self.pages.retain(|k, _| k.0 != i);
        self.used.retain(|k| k.0 != i);
        self.clock.retain(|k| k.0 != i);
        self.listing = None;
    }
    fn drop_inode(&mut self, i: u32) {
        self.invalidate_pages(i);
        self.attrs.remove(&i);
    }
    /// Drop every non-open cached inode and all path/list entries after a namespace
    /// mutation (mkdir/remove/rename/create). This guarantees recycled inodes or
    /// replaced rename destinations can never surface stale attributes or pages.
    fn flush_namespace(&mut self, keep: &BTreeSet<u32>) {
        self.paths.clear();
        self.listing = None;
        self.attrs.retain(|k, _| keep.contains(k));
        self.pages.retain(|k, _| keep.contains(&k.0));
        self.used.retain(|k| keep.contains(&k.0));
        self.clock.retain(|k| keep.contains(&k.0));
    }
    fn list(&mut self, p: &str) -> R<Vec<DirEntry>> {
        self.live()?;
        if let Some((dir, items)) = &self.listing {
            if dir == p {
                return Ok(items.clone());
            }
        }
        let mut entries = Vec::new();
        let mut cursor = 0;
        loop {
            let data = self.call(LIST, 0, cursor, p.as_bytes())?;
            if data.len() < 4 {
                return Err(-EIO);
            }
            cursor = word(&data, 0);
            let mut rest = &data[4..];
            while !rest.is_empty() {
                if rest.len() < ATTR_LEN + 1 {
                    return Err(-EIO);
                }
                let m = parse_meta(rest)?;
                let end = ATTR_LEN + 1 + rest[ATTR_LEN] as usize;
                let n = core::str::from_utf8(rest.get(ATTR_LEN + 1..end).ok_or(-EIO)?)
                    .map_err(|_| -EIO)?;
                let mut path = String::from(p);
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(n);
                self.remember(&path, m);
                entries.push(DirEntry {
                    name: n.into(),
                    kind: if m.kind == 2 {
                        FileKind::Dir
                    } else {
                        FileKind::File
                    },
                    size: m.size,
                });
                rest = &rest[end..];
            }
            if cursor == 0 {
                break;
            }
        }
        self.listing = Some((p.into(), entries.clone()));
        Ok(entries)
    }
    fn refresh_cache_budget(&mut self) {
        self.stats.cache.max_pages = current_pagefs_cache_budget();
    }

    fn evict_to_budget(&mut self, budget: usize) {
        if budget == 0 {
            self.pages.clear();
            self.clock.clear();
            self.used.clear();
            return;
        }
        let mut guard = self
            .clock
            .len()
            .saturating_add(self.pages.len())
            .saturating_mul(2)
            .max(1);
        while self.pages.len() >= budget && guard > 0 {
            guard -= 1;
            let old = match self.clock.pop_front() {
                Some(k) => k,
                None => match self.pages.iter().next() {
                    Some((&k, _)) => k,
                    None => break,
                },
            };
            if !self.pages.contains_key(&old) {
                self.used.remove(&old);
                continue;
            }
            if self.used.remove(&old) {
                self.clock.push_back(old);
            } else {
                self.pages.remove(&old);
                self.stats.cache.evictions += 1;
            }
        }
        if self.pages.len() >= budget {
            // Deterministic fallback for corrupted clock state: drop map order.
            while self.pages.len() >= budget {
                let old = match self.pages.iter().next() {
                    Some((&k, _)) => k,
                    None => break,
                };
                self.pages.remove(&old);
                self.used.remove(&old);
                self.stats.cache.evictions += 1;
            }
            self.clock.clear();
            self.used.clear();
        }
    }

    fn insert(&mut self, key: Key, page: &[u8]) {
        self.refresh_cache_budget();
        let budget = self.stats.cache.max_pages;
        if budget == 0 {
            // Critical memory pressure: bypass the page cache entirely (evict any
            // existing cached pages) so faults keep priority over cache allocations.
            self.pages.clear();
            self.clock.clear();
            self.used.clear();
            return;
        }
        if self.pages.contains_key(&key) {
            self.pages.insert(key, page.to_vec());
            self.used.insert(key);
            return;
        }
        self.evict_to_budget(budget);
        if self.pages.len() >= budget {
            return;
        }
        self.pages.insert(key, page.to_vec());
        self.clock.push_back(key);
    }
    fn read_fault_page(&mut self, id: u32, page: u32, dst: &mut [u8; PAGE]) -> R<()> {
        self.live()?;
        self.refresh_cache_budget();
        let key = (id, page);
        if let Some(buf) = self.pages.get(&key) {
            self.stats.cache.hits += 1;
            self.used.insert(key);
            dst.copy_from_slice(buf);
            return Ok(());
        }
        let mut missing = Vec::with_capacity(4);
        missing.extend(page.to_le_bytes());
        let bytes = self.call(READV, id, 0, &missing)?;
        if bytes.len() != PAGE {
            return Err(-EIO);
        }
        self.stats.page_reads += 1;
        self.stats.page_bytes += PAGE as u64;
        self.stats.cache.misses += 1;
        self.insert(key, &bytes);
        dst.copy_from_slice(&bytes);
        Ok(())
    }

    fn read(&mut self, id: u32, pos: u64, dst: &mut [u8]) -> R<usize> {
        self.live()?;
        self.refresh_cache_budget();
        let st = *self.attrs.get(&id).ok_or(-ESTALE)?;
        if st.kind != 1 {
            return Err(-EISDIR);
        }
        let len = dst.len().min(st.size.saturating_sub(pos) as usize);
        let mut done = 0;
        while done < len {
            let start = pos as usize + done;
            let first = start / PAGE;
            let end = (first + BATCH).min((pos as usize + len).div_ceil(PAGE));
            let mut missing = Vec::new();
            for page in first..end {
                let key = (id, page as u32);
                if let Some(buf) = self.pages.get(&key) {
                    self.stats.cache.hits += 1;
                    self.used.insert(key);
                    let lo = (page * PAGE).max(start);
                    let hi = ((page + 1) * PAGE).min(pos as usize + len);
                    dst[lo - pos as usize..hi - pos as usize]
                        .copy_from_slice(&buf[lo - page * PAGE..hi - page * PAGE]);
                } else {
                    missing.extend((page as u32).to_le_bytes());
                }
            }
            if !missing.is_empty() {
                let bytes = self.call(READV, id, 0, &missing)?;
                if bytes.len() != missing.len() / 4 * PAGE {
                    return Err(-EIO);
                }
                self.stats.page_reads += 1;
                self.stats.page_bytes += bytes.len() as u64;
                self.stats.cache.misses += (missing.len() / 4) as u64;
                for (idx, buf) in missing.chunks_exact(4).zip(bytes.chunks_exact(PAGE)) {
                    let page = word(idx, 0) as usize;
                    let lo = (page * PAGE).max(start);
                    let hi = ((page + 1) * PAGE).min(pos as usize + len);
                    dst[lo - pos as usize..hi - pos as usize]
                        .copy_from_slice(&buf[lo - page * PAGE..hi - page * PAGE]);
                    self.insert((id, page as u32), buf);
                }
            }
            done = (end * PAGE - pos as usize).min(len);
        }
        self.stats.cache.bytes_served += done as u64;
        Ok(done)
    }
}
struct Fd {
    i: u32,
    path: String,
    pos: u64,
    flags: u32,
}
struct PageFs {
    disk: RefCell<Client>,
    fds: BTreeMap<u32, Fd>,
    next: u32,
    orphans: BTreeSet<u32>,
}
impl PageFs {
    fn fd(&self, h: u32) -> R<&Fd> {
        self.fds.get(&h).ok_or(-EBADF)
    }
    fn writable(&self, h: u32) -> R<u32> {
        let f = self.fd(h)?;
        if f.flags & O_ACCMODE == 0 {
            Err(-EBADF)
        } else {
            Ok(f.i)
        }
    }
    fn keep_set(&self) -> BTreeSet<u32> {
        self.fds
            .values()
            .map(|f| f.i)
            .chain(self.orphans.iter().copied())
            .collect()
    }
    fn change(&mut self, op: u32, p: &str, dest: Option<&str>, dir: bool) -> R<()> {
        let target = dest.unwrap_or(p);
        let held = self
            .fds
            .values()
            .find(|f| f.path == target && !self.orphans.contains(&f.i))
            .map(|f| f.i);
        let keep = self.keep_set();
        let mut body = Vec::new();
        if let Some(i) = held {
            body.extend(i.to_le_bytes());
        }
        let n = body.len();
        body.extend_from_slice(p.as_bytes());
        if let Some(b) = dest {
            body.push(0);
            body.extend_from_slice(b.as_bytes());
        }
        let d = self.disk.get_mut();
        d.flush_namespace(&keep);
        d.call(op, n as u32, dir as u32, &body)?;
        if let Some(i) = held {
            self.orphans.insert(i);
        }
        if let Some(b) = dest {
            if !p.is_empty() {
                for f in self.fds.values_mut() {
                    if f.path == p || f.path.strip_prefix(p).is_some_and(|s| s.starts_with('/')) {
                        f.path.replace_range(..p.len(), b);
                    }
                }
            }
        }
        Ok(())
    }
}
impl OverlayFs for PageFs {
    fn backend_name(&self) -> &'static str {
        "PageFS"
    }
    fn space(&self) -> R<(u64, u64, u64, u64)> {
        let x = self.disk.borrow_mut().call(SPACE, 0, 0, &[])?;
        if x.len() != 16 {
            return Err(-EIO);
        }
        Ok((
            word(&x, 0) as u64,
            word(&x, 4) as u64,
            word(&x, 8) as u64,
            word(&x, 12) as u64,
        ))
    }
    fn remote_stats(&self) -> Option<Stats> {
        let d = self.disk.borrow();
        let mut st = d.stats;
        st.cache.cached_pages = d.pages.len();
        st.cache.max_pages = current_pagefs_cache_budget();
        Some(st)
    }
    fn force_reconnect(&mut self) -> R<()> {
        self.disk.get_mut().connect()
    }
    fn stat(&self, p: &str) -> R<FileStat> {
        self.disk.borrow_mut().stat(p)
    }
    fn stat_meta(&self, p: &str) -> R<FileStatEx> {
        Ok(self.disk.borrow_mut().stat_meta(p)?.stat_ex())
    }
    fn readdir(&self, p: &str) -> R<Vec<DirEntry>> {
        self.disk.borrow_mut().list(p)
    }
    fn mkdir(&mut self, p: &str, mode: u32) -> R<()> {
        let keep = self.keep_set();
        let d = self.disk.get_mut();
        d.flush_namespace(&keep);
        d.call(MKDIR, 0, mode, p.as_bytes())?;
        Ok(())
    }
    fn rmdir(&mut self, p: &str) -> R<()> {
        self.change(REMOVE, p, None, true)
    }
    fn unlink(&mut self, p: &str) -> R<()> {
        self.change(REMOVE, p, None, false)
    }
    fn rename(&mut self, a: &str, b: &str) -> R<()> {
        if a == b {
            return self.stat(a).map(|_| ());
        }
        self.change(RENAME, a, Some(b), false)
    }
    fn open(&mut self, path: &str, flags: u32, mode: u32) -> R<u32> {
        if flags & O_ACCMODE == 3 || flags & O_TRUNC != 0 && flags & O_ACCMODE == 0 {
            return Err(-EINVAL);
        }
        let changing = flags & (O_CREAT | O_TRUNC) != 0;
        let keep = self.keep_set();
        let d = self.disk.get_mut();
        let st = if !changing {
            d.stat_meta(path)?
        } else {
            let out = d.call(OPEN, flags, mode, path.as_bytes())?;
            let m = parse_meta(&out)?;
            if flags & O_CREAT != 0 {
                d.flush_namespace(&keep);
            }
            d.invalidate_pages(m.file_id);
            d.remember(path, m);
            m
        };
        if st.kind == 2 && flags & O_ACCMODE != 0 {
            return Err(-EISDIR);
        }
        let h = self.next;
        self.next = self.next.checked_add(1).ok_or(-EMFILE)?;
        self.fds.insert(
            h,
            Fd {
                i: st.file_id,
                path: path.into(),
                pos: 0,
                flags,
            },
        );
        Ok(h)
    }
    fn close(&mut self, h: u32) -> R<()> {
        let f = self.fds.remove(&h).ok_or(-EBADF)?;
        if !self.fds.values().any(|x| x.i == f.i) && self.orphans.contains(&f.i) {
            let d = self.disk.get_mut();
            d.call(RELEASE, f.i, 0, &[])?;
            self.orphans.remove(&f.i);
            d.drop_inode(f.i);
        }
        Ok(())
    }
    fn read(&mut self, h: u32, out: &mut [u8]) -> R<usize> {
        let n = self.pread(h, self.fd(h)?.pos, out)?;
        self.fds.get_mut(&h).unwrap().pos += n as u64;
        Ok(n)
    }
    fn write(&mut self, h: u32, buf: &[u8]) -> R<usize> {
        let f = self.fd(h)?;
        let pos = if f.flags & O_APPEND != 0 {
            self.fstat(h)?.size
        } else {
            f.pos
        };
        let n = self.pwrite(h, pos, buf)?;
        self.fds.get_mut(&h).unwrap().pos = pos + n as u64;
        Ok(n)
    }
    fn pread(&mut self, h: u32, pos: u64, out: &mut [u8]) -> R<usize> {
        let f = self.fd(h)?;
        if f.flags & O_ACCMODE == O_WRONLY {
            return Err(-EBADF);
        }
        self.disk.borrow_mut().read(f.i, pos, out)
    }
    fn pwrite(&mut self, h: u32, pos: u64, data: &[u8]) -> R<usize> {
        let i = self.writable(h)?;
        let d = self.disk.get_mut();
        if pos.checked_add(data.len() as u64).ok_or(-EINVAL)? > u32::MAX as u64 {
            return Err(-EINVAL);
        }
        d.invalidate_pages(i);
        let mut done = 0;
        for chunk in data.chunks(MAX) {
            let at = pos + done as u64;
            let out = d.call(WRITE, i, at as u32, chunk)?;
            let m = parse_meta(&out)?;
            if m.file_id != i {
                return Err(-EIO);
            }
            d.attrs.insert(i, m);
            done += chunk.len();
        }
        Ok(done)
    }
    fn truncate(&mut self, h: u32, size: u64) -> R<()> {
        let i = self.writable(h)?;
        let d = self.disk.get_mut();
        d.invalidate_pages(i);
        let out = d.call(TRUNCATE, i, size.try_into().map_err(|_| -EINVAL)?, &[])?;
        let m = parse_meta(&out)?;
        if m.file_id != i {
            return Err(-EIO);
        }
        d.attrs.insert(i, m);
        Ok(())
    }
    fn fsync(&mut self, h: u32) -> R<()> {
        self.fd(h)?;
        self.disk.get_mut().call(FLUSH, 0, 0, &[])?;
        Ok(())
    }
    fn fstat(&self, h: u32) -> R<FileStat> {
        let d = self.disk.borrow();
        d.live()?;
        Ok(d.attrs.get(&self.fd(h)?.i).ok_or(-ESTALE)?.stat())
    }
    fn lseek(&mut self, h: u32, off: i64, w: u32) -> R<u64> {
        let p = match w {
            0 => 0,
            1 => self.fd(h)?.pos,
            2 => self.fstat(h)?.size,
            _ => return Err(-EINVAL),
        }
        .checked_add_signed(off)
        .ok_or(-EINVAL)?;
        self.fds.get_mut(&h).ok_or(-EBADF)?.pos = p;
        Ok(p)
    }
    fn handle_path(&self, h: u32) -> R<String> {
        Ok(self.fd(h)?.path.clone())
    }
    fn file_backing(&self, path: &str) -> R<(u64, u64)> {
        let st = self.stat(path)?;
        if st.kind != 1 {
            return Err(-EISDIR);
        }
        Ok((st.file_id << 32, st.size))
    }
    fn read_file_page(&mut self, off: u64, dst: &mut [u8; 4096]) -> R<()> {
        let id = (off >> 32) as u32;
        let pos = off as u32 as u64;
        if (pos & 0xFFF) != 0 {
            return Err(-EINVAL);
        }
        self.disk
            .get_mut()
            .read_fault_page(id, (pos >> 12) as u32, dst)?;
        Ok(())
    }
}
pub fn try_init_and_mount(info: &BootInfo) -> R<Stats> {
    let mut d = Client {
        addr: info.host_ipv4,
        port: info.nbd_port,
        conn: None,
        seq: 0,
        identity: [0; 32],
        stats: Stats::default(),
        paths: BTreeMap::new(),
        attrs: BTreeMap::new(),
        listing: None,
        pages: BTreeMap::new(),
        clock: VecDeque::new(),
        used: BTreeSet::new(),
    };
    d.connect()?;
    let st = d.stats;
    super::mount(Box::new(PageFs {
        disk: RefCell::new(d),
        fds: BTreeMap::new(),
        next: 1,
        orphans: BTreeSet::new(),
    }));
    Ok(st)
}
