// Host-only ext2 subset. No guest path ever touches the host namespace.
const B: usize = 4096;
const ROOT: u32 = 2;
type R<T> = Result<T, i32>;
fn u16at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn get(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn short(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_le_bytes())
}
fn put(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes())
}
fn check(ok: bool) -> R<()> {
    if ok {
        Ok(())
    } else {
        Err(-EIO)
    }
}
struct Disk {
    dev: NbdClient,
    wal: Wal,
    blocks: u32,
    ipg: u32,
    bpg: u32,
    isize: usize,
    nin: u32,
    cache: BTreeMap<u32, Vec<u8>>,
    dirty: BTreeSet<u32>,
    stage: BTreeMap<u32, Vec<u8>>,
    clock: std::collections::VecDeque<u32>,
    used: BTreeSet<u32>,
}

fn now_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}
impl Disk {
    fn evict(&mut self) {
        let mut limit = self.clock.len() * 2;
        while self.cache.len() > 1024 && limit > 0 {
            limit -= 1;
            let Some(k) = self.clock.pop_front() else {
                break;
            };
            if self.dirty.contains(&k) || self.stage.contains_key(&k) || self.used.remove(&k) {
                self.clock.push_back(k)
            } else {
                self.cache.remove(&k);
            }
        }
    }
    fn page(&mut self, k: u32) -> R<&[u8]> {
        check(k < self.blocks)?;
        if self.stage.contains_key(&k) {
            return Ok(&self.stage[&k]);
        }
        if !self.cache.contains_key(&k) {
            let n = 1;
            let mut data = vec![0; n as usize * B];
            self.dev.read_at(k as u64 * 4096, &mut data)?;
            for (i, chunk) in data.chunks_exact(B).enumerate() {
                let key = k + i as u32;
                if !self.cache.contains_key(&key) {
                    self.cache.insert(key, chunk.to_vec());
                    self.clock.push_back(key);
                }
            }
        }
        self.used.insert(k);
        Ok(&self.cache[&k])
    }
    fn edit(&mut self, k: u32) -> R<&mut [u8]> {
        if !self.stage.contains_key(&k) {
            let copy = self.page(k)?.to_vec();
            self.stage.insert(k, copy);
        }
        Ok(self.stage.get_mut(&k).unwrap())
    }
    fn txn<T>(&mut self, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        let res = f(self);
        if res.is_ok() {
            for (k, b) in core::mem::take(&mut self.stage) {
                self.cache.insert(k, b);
                self.dirty.insert(k);
            }
        } else {
            self.stage.clear();
        }
        self.evict();
        res
    }
    fn commit_dirty(&mut self) -> R<u64> {
        if self.dirty.is_empty() {
            self.dev.flush()?;
            self.wal.sync_host()?;
            return Ok(self.wal.last_seq());
        }
        let keys: Vec<u32> = self.dirty.iter().copied().collect();
        let mut entries = Vec::with_capacity(keys.len());
        for k in &keys {
            check(*k < self.blocks)?;
            entries.push((*k, self.cache[k].clone()));
        }
        // 1. WAL transaction data + commit marker, each host-fsynced.
        let seq = self.wal.begin(&entries)?;
        wal_fault("crash_before_commit");
        self.wal.commit_marker(seq)?;
        wal_fault("crash_after_commit");
        // 2. Checkpoint block payloads into qcow2 through NBD and FLUSH.
        let mut i = 0;
        while i < keys.len() {
            let first = keys[i];
            let mut data = Vec::new();
            while i < keys.len() && keys[i] == first + (data.len() / B) as u32 && data.len() < 65536
            {
                data.extend_from_slice(&self.cache[&keys[i]]);
                i += 1;
            }
            self.dev.write_at(first as u64 * 4096, &data)?;
            wal_fault("crash_mid_checkpoint");
        }
        self.dev.flush()?;
        wal_fault("crash_after_checkpoint");
        // 3. Compact WAL (previous committed txn is now durable in qcow2), then ACK.
        self.wal.finish(seq)?;
        wal_fault("crash_before_ack");
        self.dirty.clear();
        self.evict();
        Ok(seq)
    }
    fn mount(dev: NbdClient, wal: Wal) -> R<Self> {
        let blocks = u32::try_from(dev.size() / 4096).map_err(|_| -EINVAL)?;
        let mut d = Self {
            dev,
            wal,
            blocks,
            ipg: 0,
            bpg: 0,
            isize: 0,
            nin: 0,
            cache: BTreeMap::new(),
            dirty: BTreeSet::new(),
            stage: BTreeMap::new(),
            clock: Default::default(),
            used: BTreeSet::new(),
        };
        let s = &d.page(0)?[1024..];
        check(
            u16at(s, 56) == 0xef53
                && get(s, 76) == 1
                && get(s, 24) == 2
                && get(s, 20) == 0
                && get(s, 4) == blocks
                && get(s, 92) == 0
                && get(s, 96) == 2
                && get(s, 100) & !3 == 0,
        )?;
        let (ipg, bpg, isize, nin) = (get(s, 40), get(s, 32), u16at(s, 88) as usize, get(s, 0));
        check(
            (1..=32768).contains(&ipg)
                && (1..=32768).contains(&bpg)
                && [128, 256].contains(&isize)
                && nin >= 11
                && nin.div_ceil(ipg) == blocks.div_ceil(bpg),
        )?;
        d.ipg = ipg;
        d.bpg = bpg;
        d.isize = isize;
        d.nin = nin;
        check(d.stat(ROOT)?.kind == 2)?;
        Ok(d)
    }
    fn loc(&mut self, i: u32) -> R<(u32, usize)> {
        check(i > 0 && i <= self.nin)?;
        let g = (i - 1) / self.ipg;
        let start = get(self.page(1 + g / 128)?, (g % 128 * 32 + 8) as usize);
        let off = ((i - 1) % self.ipg) as usize * self.isize;
        check(start > 1 && start < self.blocks)?;
        Ok((start + (off / B) as u32, off % B))
    }
    fn node(&mut self, i: u32) -> R<&[u8]> {
        let (k, o) = self.loc(i)?;
        Ok(&self.page(k)?[o..o + 128])
    }
    fn change(&mut self, i: u32) -> R<&mut [u8]> {
        let (k, o) = self.loc(i)?;
        let n = self.isize;
        Ok(&mut self.edit(k)?[o..o + n])
    }
    fn stat(&mut self, i: u32) -> R<FileStat> {
        let n = self.node(i)?;
        let m = u16at(n, 0);
        let kind = match m >> 12 {
            8 => 1,
            4 => 2,
            _ => return Err(-EINVAL),
        };
        check(get(n, 104) == 0 && get(n, 108) == 0 && get(n, 96) == 0)?;
        Ok(FileStat {
            file_id: i,
            kind,
            mode: m as u32,
            size: get(n, 4) as u64,
            mtime: get(n, 16),
            ctime: get(n, 12),
            atime: get(n, 8),
            blocks: get(n, 28),
            uid: u16at(n, 2),
            gid: u16at(n, 24),
            links: u16at(n, 26),
        })
    }
    /// Update inode ctime/mtime on mutation (ext2 stores 32-bit UNIX seconds).
    fn stamp(&mut self, i: u32, touch_mtime: bool) -> R<()> {
        let now = now_secs();
        let n = self.change(i)?;
        put(n, 12, now);
        if touch_mtime {
            put(n, 16, now);
        }
        Ok(())
    }
    // Adjust the primary superblock, group descriptor and allocation bitmap together.
    fn bitmap(&mut self, inode: bool, free: Option<u32>, dir: bool) -> R<u32> {
        let (total, per, base, field) = if inode {
            (self.nin, self.ipg, 1, 4)
        } else {
            (self.blocks, self.bpg, 0, 0)
        };
        let delta = if free.is_some() { 1i32 } else { -1 };
        for g in 0..total.div_ceil(per) {
            let first = g * per + base;
            let count = per.min(total - g * per);
            if let Some(x) = free {
                if x < first || x - first >= count {
                    continue;
                }
            }
            let desc = 1 + g / 128;
            let o = (g % 128 * 32) as usize;
            let gd = self.page(desc)?;
            let c = o + 12 + field / 2;
            let avail = u16at(gd, c);
            if free.is_none() && avail == 0 {
                continue;
            }
            let map = get(gd, o + field);
            check(map > 1)?;
            let bits = self.page(map)?;
            let idx = match free {
                Some(x) => x - first,
                None => (0..count)
                    .find(|&j| bits[j as usize / 8] & (1 << (j % 8)) == 0)
                    .ok_or(-EIO)?,
            };
            let id = first + idx;
            check(if inode { id >= 11 } else { id > 1 })?;
            let b = &mut self.edit(map)?[idx as usize / 8];
            let mask = 1 << (idx % 8);
            check((*b & mask != 0) == free.is_some())?;
            *b ^= mask;
            let gd = self.edit(desc)?;
            short(gd, c, avail.checked_add_signed(delta as i16).ok_or(-EIO)?);
            if dir {
                let v = u16at(gd, o + 16)
                    .checked_add_signed(-delta as i16)
                    .ok_or(-EIO)?;
                short(gd, o + 16, v);
            }
            let sb = self.edit(0)?;
            let x = 1024 + 12 + field;
            let v = get(sb, x).checked_add_signed(delta).ok_or(-EIO)?;
            put(sb, x, v);
            return Ok(id);
        }
        Err(-ENOSPC)
    }
    fn block(&mut self, i: u32, logical: u32, create: bool) -> R<u32> {
        let (slot, depth, indices) = match logical {
            0..12 => (logical, 0, [0, 0]),
            12..1036 => (12, 1, [logical - 12, 0]),
            _ => {
                let x = logical - 1036;
                (13, 2, [x / 1024, x % 1024])
            }
        };
        let mut parent = 0;
        let mut off = 40 + slot as usize * 4;
        for level in 0..=depth {
            let mut k = if parent == 0 {
                get(self.node(i)?, off)
            } else {
                get(self.page(parent)?, off)
            };
            if k == 0 {
                if !create {
                    return Ok(0);
                }
                k = self.bitmap(false, None, false)?;
                self.edit(k)?.fill(0);
                if parent == 0 {
                    put(self.change(i)?, off, k)
                } else {
                    put(self.edit(parent)?, off, k)
                }
                self.sectors(i, 8)?;
            }
            check(k > 1 && k < self.blocks)?;
            if level == depth {
                return Ok(k);
            }
            parent = k;
            off = indices[level] as usize * 4;
        }
        Err(-EIO)
    }
    fn sectors(&mut self, i: u32, delta: i32) -> R<()> {
        let n = self.change(i)?;
        let v = get(n, 28).checked_add_signed(delta).ok_or(-EIO)?;
        put(n, 28, v);
        Ok(())
    }
    fn prune(&mut self, i: u32, k: u32, depth: u32, keep: u32) -> R<bool> {
        if k == 0 {
            return Ok(false);
        }
        if depth > 0 {
            let span = 1024u32.pow(depth - 1);
            let mut empty = true;
            for j in 0..1024 {
                let off = j as usize * 4;
                let child = get(self.page(k)?, off);
                if child == 0 {
                    continue;
                }
                if (j + 1) * span > keep
                    && self.prune(i, child, depth - 1, keep.saturating_sub(j * span))?
                {
                    put(self.edit(k)?, off, 0)
                } else {
                    empty = false
                }
            }
            if !empty {
                return Ok(false);
            }
        }
        self.bitmap(false, Some(k), false)?;
        self.sectors(i, -8)?;
        Ok(true)
    }
    fn resize(&mut self, i: u32, len: u32) -> R<()> {
        let old_len = get(self.node(i)?, 4);
        if len < old_len {
            let keep = len.div_ceil(4096);
            for slot in 0..14 {
                let (base, depth) = match slot {
                    12 => (12, 1),
                    13 => (1036, 2),
                    _ => (slot, 0),
                };
                if base + 1024u32.pow(depth) <= keep {
                    continue;
                }
                let o = 40 + 4 * slot as usize;
                let k = get(self.node(i)?, o);
                if self.prune(i, k, depth, keep.saturating_sub(base))? {
                    put(self.change(i)?, o, 0)
                }
            }
            if len % 4096 != 0 {
                let k = self.block(i, len / 4096, false)?;
                if k != 0 {
                    self.edit(k)?[len as usize % B..].fill(0);
                }
            }
        }
        put(self.change(i)?, 4, len);
        self.stamp(i, true)?;
        Ok(())
    }
    fn read(&mut self, i: u32, pos: u64, out: &mut [u8]) -> R<usize> {
        let stat = self.stat(i)?;
        if stat.kind == 2 {
            return Err(-EISDIR);
        }
        let size = stat.size;
        let len = out.len().min(size.saturating_sub(pos) as usize);
        let mut done = 0;
        while done < len {
            let at = pos as usize + done;
            let n = (B - at % B).min(len - done);
            let k = self.block(i, (at / B) as u32, false)?;
            let dst = &mut out[done..done + n];
            if k == 0 {
                dst.fill(0)
            } else {
                dst.copy_from_slice(&self.page(k)?[at % B..at % B + n]);
            }
            done += n;
            self.evict();
        }

        Ok(done)
    }
    fn write(&mut self, i: u32, pos: u64, data: &[u8]) -> R<usize> {
        let end = pos
            .checked_add(data.len() as u64)
            .filter(|&n| n <= u32::MAX as u64)
            .ok_or(-EINVAL)?;
        let mut done = 0;
        while done < data.len() {
            let at = pos as usize + done;
            let n = (B - at % B).min(data.len() - done);
            let k = self.block(i, (at / B) as u32, true)?;
            self.edit(k)?[at % B..at % B + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
        if done > 0 && end > self.stat(i)?.size {
            put(self.change(i)?, 4, end as u32);
        }
        if done > 0 {
            self.stamp(i, true)?;
        }
        Ok(done)
    }
    fn scan(&mut self, i: u32, mut visit: impl FnMut(u32, usize, u32, &str) -> bool) -> R<()> {
        let st = self.stat(i)?;
        if st.kind != 2 {
            return Err(-ENOTDIR);
        }
        check(st.size % 4096 == 0)?;
        for j in 0..st.size as u32 / 4096 {
            let k = self.block(i, j, false)?;
            check(k != 0)?;
            let page = self.page(k)?;
            let mut o = 0;
            while o < B {
                check(o + 8 <= B)?;
                let len = u16at(page, o + 4) as usize;
                let n = page[o + 6] as usize;
                check(len % 4 == 0 && len >= 8 + n && o + len <= B)?;
                let name = core::str::from_utf8(&page[o + 8..o + 8 + n]).map_err(|_| -EIO)?;
                if visit(k, o, get(page, o), name) {
                    return Ok(());
                }
                o += len;
            }
            self.evict();
        }
        Ok(())
    }
    fn find(&mut self, i: u32, name: &str) -> R<(u32, u32, usize)> {
        let mut result = None;
        self.scan(i, |k, o, id, s| {
            if id != 0 && name == s {
                result = Some((id, k, o));
                true
            } else {
                false
            }
        })?;
        result.ok_or(-ENOENT)
    }
    fn lookup(&mut self, path: &str) -> R<u32> {
        let mut i = ROOT;
        for name in path.split('/').filter(|s| !s.is_empty()) {
            i = self.find(i, name)?.0;
        }
        Ok(i)
    }
    fn parent<'a>(&mut self, path: &'a str) -> R<(u32, &'a str)> {
        let (p, n) = path.rsplit_once('/').unwrap_or(("", path));
        if n.is_empty() || n == "." || n == ".." || n.contains('\0') {
            return Err(-EINVAL);
        }
        if n.len() > 255 {
            return Err(-ENAMETOOLONG);
        }
        Ok((self.lookup(p)?, n))
    }
    fn add(&mut self, dir: u32, name: &str, id: u32, kind: u8) -> R<()> {
        let mut hole = None;
        // Validate record lengths before searching for reusable space.
        self.scan(dir, |_, _, _, _| false)?;
        let count = get(self.node(dir)?, 4) / 4096;
        for j in 0..count {
            let k = self.block(dir, j, false)?;
            let page = self.page(k)?;
            let mut o = 0;
            while o < B {
                let len = u16at(page, o + 4) as usize;
                let used = if get(page, o) == 0 {
                    0
                } else {
                    (11 + page[o + 6] as usize) & !3
                };
                if len >= used + 8 + name.len() {
                    hole = Some((k, o, used, len));
                    break;
                }
                o += len;
            }
            if hole.is_some() {
                break;
            }
        }
        let (k, mut o, used, len) = if let Some(h) = hole {
            h
        } else {
            let k = self.block(dir, count, true)?;
            put(self.change(dir)?, 4, (count + 1) * 4096);
            (k, 0, 0, B)
        };
        let p = self.edit(k)?;
        if used > 0 {
            short(p, o + 4, used as u16);
            o += used;
        }
        put(p, o, id);
        short(p, o + 4, (len - used) as u16);
        p[o + 6] = name.len() as u8;
        p[o + 7] = kind;
        p[o + 8..o + 8 + name.len()].copy_from_slice(name.as_bytes());
        self.stamp(dir, true)?;
        Ok(())
    }
    fn links(&mut self, i: u32, delta: i16) -> R<u16> {
        let v = {
            let n = self.change(i)?;
            let v = u16at(n, 26).checked_add_signed(delta).ok_or(-EIO)?;
            short(n, 26, v);
            v
        };
        self.stamp(i, false)?;
        Ok(v)
    }
    fn create(&mut self, path: &str, mode: u32, dir: bool) -> R<u32> {
        let (p, name) = self.parent(path)?;
        match self.find(p, name) {
            Ok(_) => return Err(-EEXIST),
            Err(e) if e == -ENOENT => {}
            Err(e) => return Err(e),
        }
        let i = self.bitmap(true, None, dir)?;
        let now = now_secs();
        let n = self.change(i)?;
        n.fill(0);
        short(
            n,
            0,
            (if dir { 0x4000 } else { 0x8000 }) | (mode as u16 & 4095),
        );
        short(n, 26, if dir { 2 } else { 1 });
        put(n, 8, now);
        put(n, 12, now);
        put(n, 16, now);
        if dir {
            self.add(i, ".", i, 2)?;
            self.add(i, "..", p, 2)?;
            self.links(p, 1)?;
        }
        self.add(p, name, i, if dir { 2 } else { 1 })?;
        Ok(i)
    }
    fn destroy(&mut self, i: u32, dir: bool) -> R<()> {
        self.resize(i, 0)?;
        self.bitmap(true, Some(i), dir)?;
        self.change(i)?.fill(0);
        Ok(())
    }
    fn remove(&mut self, path: &str, dir: bool, open: &BTreeSet<u32>) -> R<()> {
        let (p, name) = self.parent(path)?;
        let (i, k, o) = self.find(p, name)?;
        if (self.stat(i)?.kind == 2) != dir {
            return Err(if dir { -ENOTDIR } else { -EISDIR });
        }
        if dir {
            let mut busy = false;
            self.scan(i, |_, _, id, n| {
                busy = id != 0 && n != "." && n != "..";
                busy
            })?;
            if busy {
                return Err(-ENOTEMPTY);
            }
            self.links(p, -1)?;
        }
        put(self.edit(k)?, o, 0);
        self.stamp(p, true)?;
        if self.links(i, if dir { -2 } else { -1 })? == 0 && !open.contains(&i) {
            self.destroy(i, dir)?;
        }
        Ok(())
    }
    fn rename(&mut self, a: &str, b: &str, open: &BTreeSet<u32>) -> R<()> {
        let (p, name) = self.parent(a)?;
        let (i, k, o) = self.find(p, name)?;
        let (q, new) = self.parent(b)?;
        let kind = self.stat(i)?.kind;
        if kind == 2 && b.strip_prefix(a).is_some_and(|s| s.starts_with('/')) {
            return Err(-EINVAL);
        }
        match self.find(q, new) {
            Ok((x, _, _)) if x == i => return Ok(()),
            Ok(_) => self.remove(b, kind == 2, open)?,
            Err(e) if e == -ENOENT => {}
            Err(e) => return Err(e),
        }
        put(self.edit(k)?, o, 0);
        self.stamp(p, true)?;
        self.add(q, new, i, kind)?;
        self.stamp(i, false)?;
        if kind == 2 && p != q {
            let (_, k, o) = self.find(i, "..")?;
            put(self.edit(k)?, o, q);
            self.links(p, -1)?;
            self.links(q, 1)?;
        }
        Ok(())
    }
}
