//! M2 ext2, network QoS and reconnect tests.
#![no_std]
#![no_main]

extern crate libffff;

use libffff::{
    clock_info, close, cstr_as_str, fstatx, fsync, mkdir, open, poll, pread, pwrite, read, readdir,
    rename, rmdir, sleep_until, stat, statx, truncate, udp_bind, udp_close, udp_open, udp_recvfrom,
    udp_sendto, unlink, uprintln, vm_dontneed, vm_map_file, vm_mmap, vm_msync, vm_protect,
    vm_stats, vm_unmap, write, yield_now, DirEntry, FileStat, FileStatEx, PollFd, UdpPeer, EBUSY,
    EINVAL, ENOENT, MAP_FILE_PRIVATE, MAP_FILE_SHARED, O_CREAT, O_RDONLY, O_RDWR, O_TRUNC,
    O_WRONLY, POLL_READABLE, PROT_READ, PROT_WRITE, STATX_VERSION,
};

fn read_all_file(path: &str, out: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 {
        return fd;
    }
    let mut total = 0usize;
    while total < out.len() {
        let n = read(fd as i32, &mut out[total..]);
        if n < 0 {
            let _ = close(fd as i32);
            return n;
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    let _ = close(fd as i32);
    total as isize
}

fn check_bytes(label: &str, actual: &[u8], expected: &[u8]) -> bool {
    if actual != expected {
        uprintln!(
            "[m2_test] FAIL {}: len actual={} expected={}",
            label,
            actual.len(),
            expected.len()
        );
        return false;
    }
    true
}

fn cmd_ext2() -> i32 {
    let mut buf = [0u8; 256];

    // 1. Read-only Lower read (must never touch Upper)
    let n = read_all_file("/rw/lower/readonly.txt", &mut buf);
    let exp_ro = b"EXT2-READONLY-PAYLOAD-V1\n";
    if n < 0 || !check_bytes("lower_ro", &buf[..n as usize], exp_ro) {
        return 10;
    }

    // 2. Atomic Copy-Up (open Lower-only file RW without O_TRUNC, verify existing bytes, mutate)
    let fd = open("/rw/lower/copyup.txt", O_RDWR, 0o644);
    if fd < 0 {
        uprintln!("[m2_test] FAIL open copyup.txt rc={}", fd);
        return 11;
    }
    let n0 = pread(fd as i32, &mut buf[..64], 0);
    let base_exp = b"LOWER-BASE:";
    if n0 < base_exp.len() as isize || !check_bytes("copyup_base", &buf[..base_exp.len()], base_exp)
    {
        let _ = close(fd as i32);
        return 12;
    }
    let suffix = b"COPYUP-MUTATED\n";
    let w = libffff::pwrite(fd as i32, suffix, base_exp.len() as u64);
    if w != suffix.len() as isize {
        uprintln!("[m2_test] FAIL pwrite copyup rc={}", w);
        let _ = close(fd as i32);
        return 13;
    }
    if fsync(fd as i32) != 0 {
        uprintln!("[m2_test] FAIL fsync copyup");
        let _ = close(fd as i32);
        return 14;
    }
    let _ = close(fd as i32);

    let n1 = read_all_file("/rw/lower/copyup.txt", &mut buf);
    if n1 < 0
        || !check_bytes(
            "copyup_after",
            &buf[..n1 as usize],
            b"LOWER-BASE:COPYUP-MUTATED\n",
        )
    {
        return 15;
    }

    // 3. Atomic RENAME from Lower source -> Upper dest (with source whiteout)
    let rc_mv = rename("/rw/lower/move_src.txt", "/rw/lower/move_dst.txt");
    if rc_mv != 0 {
        uprintln!("[m2_test] FAIL rename lower src rc={}", rc_mv);
        return 16;
    }
    let mut st = FileStat::default();
    if stat("/rw/lower/move_src.txt", &mut st) != ENOENT {
        uprintln!("[m2_test] FAIL move_src.txt still visible after rename");
        return 17;
    }
    let n2 = read_all_file("/rw/lower/move_dst.txt", &mut buf);
    if n2 < 0 || !check_bytes("move_dst", &buf[..n2 as usize], b"LOWER-MOVE-SOURCE-DATA\n") {
        return 18;
    }

    // 4. UNLINK whiteout on Lower file
    let rc_ul = unlink("/rw/lower/delete_me.txt");
    if rc_ul != 0 {
        uprintln!("[m2_test] FAIL unlink delete_me.txt rc={}", rc_ul);
        return 19;
    }
    if stat("/rw/lower/delete_me.txt", &mut st) != ENOENT {
        uprintln!("[m2_test] FAIL delete_me.txt still visible after unlink");
        return 20;
    }
    let mut idx = 0usize;
    let mut de = DirEntry::default();
    while readdir("/rw/lower", idx, &mut de) == 1 {
        let name = core::str::from_utf8(&de.name[..de.name_len as usize]).unwrap_or("");
        if name == "delete_me.txt" || name == "move_src.txt" {
            uprintln!("[m2_test] FAIL whiteout leaked in readdir: {}", name);
            return 21;
        }
        idx += 1;
    }

    // 5. RMDIR + MKDIR opaque-dir (must prevent Lower children from resurrecting)
    if unlink("/rw/lower/olddir/ghost.txt") != 0 {
        uprintln!("[m2_test] FAIL unlink olddir/ghost.txt");
        return 22;
    }
    if rmdir("/rw/lower/olddir") != 0 {
        uprintln!("[m2_test] FAIL rmdir olddir");
        return 23;
    }
    if stat("/rw/lower/olddir", &mut st) != ENOENT {
        uprintln!("[m2_test] FAIL olddir still visible after rmdir");
        return 24;
    }
    if mkdir("/rw/lower/olddir", 0o755) != 0 {
        uprintln!("[m2_test] FAIL mkdir olddir (opaque)");
        return 25;
    }
    if readdir("/rw/lower/olddir", 0, &mut de) != 0 {
        uprintln!("[m2_test] FAIL opaque olddir not empty (ghost resurrected!)");
        return 26;
    }
    if stat("/rw/lower/olddir/ghost.txt", &mut st) != ENOENT {
        uprintln!("[m2_test] FAIL olddir/ghost.txt resurrected in opaque dir!");
        return 27;
    }
    let ffd = open(
        "/rw/lower/olddir/fresh.txt",
        O_WRONLY | O_CREAT | O_TRUNC,
        0o644,
    );
    if ffd < 0 {
        uprintln!("[m2_test] FAIL create fresh.txt in opaque dir rc={}", ffd);
        return 28;
    }
    let fresh = b"FRESH-OPAQUE-CHILD\n";
    let _ = write(ffd as i32, fresh);
    let _ = fsync(ffd as i32);
    let _ = close(ffd as i32);
    let n3 = read_all_file("/rw/lower/olddir/fresh.txt", &mut buf);
    if n3 < 0 || !check_bytes("fresh_opaque", &buf[..n3 as usize], fresh) {
        return 29;
    }

    // Sparse writes across the direct/single and single/double boundaries.
    let fd = open("/rw/boundaries", O_CREAT | O_TRUNC | O_RDWR, 0o644);
    if fd < 0 {
        return 71;
    }
    let fd = fd as i32;
    for boundary in [12u64, 1036] {
        let pos = boundary * 4096 - 4;
        let mut data = [0u8; 8];
        if pwrite(fd, b"abcdefgh", pos) != 8
            || fsync(fd) != 0
            || pread(fd, &mut data, pos) != 8
            || &data != b"abcdefgh"
            || pread(fd, &mut data, pos - 4096) != 8
            || data != [0; 8]
        {
            return 72;
        }
    }
    if truncate(fd, 12 * 4096 - 2) != 0 || truncate(fd, 1037 * 4096) != 0 {
        return 73;
    }
    let mut tail = [1u8; 8];
    if pread(fd, &mut tail, 12 * 4096 - 4) != 8
        || &tail != b"ab\0\0\0\0\0\0"
        || unlink("/rw/boundaries") != 0
        || pread(fd, &mut tail, 12 * 4096 - 4) != 8
        || close(fd) != 0
    {
        return 74;
    }
    uprintln!("[m2_test] EXT2_PASS");
    0
}

fn cmd_meta() -> i32 {
    let ro_path = "/rw/lower/readonly.txt";
    let ro_exp = b"EXT2-READONLY-PAYLOAD-V1\n";
    let mut st = FileStat::default();
    let mut ex = FileStatEx::default();
    if stat(ro_path, &mut st) != 0 || statx(ro_path, &mut ex) != 0 {
        uprintln!("[m2_test] FAIL meta stat readonly");
        return 110;
    }
    if ex.version != STATX_VERSION
        || ex.kind != 1
        || ex.file_id != st.file_id
        || ex.size != ro_exp.len() as u64
        || ex.mode != 0o644
        || ex.raw_mode != (0o100000 | 0o644)
        || ex.mode != st.mode
        || ex.links < 1
        || ex.blocks == 0
        || ex.mtime == 0
        || ex.ctime == 0
    {
        uprintln!(
            "[m2_test] FAIL meta readonly ver={} kind={} size={} mode={:#o} raw={:#o} blocks={} mtime={} ctime={} links={}",
            ex.version,
            ex.kind,
            ex.size,
            ex.mode,
            ex.raw_mode,
            ex.blocks,
            ex.mtime,
            ex.ctime,
            ex.links
        );
        return 111;
    }
    let mut dex = FileStatEx::default();
    if statx("/rw/lower", &mut dex) != 0
        || dex.version != STATX_VERSION
        || dex.kind != 2
        || (dex.raw_mode & 0o170000) != 0o040000
        || dex.links < 2
    {
        uprintln!(
            "[m2_test] FAIL meta dir kind={} raw={:#o} links={}",
            dex.kind,
            dex.raw_mode,
            dex.links
        );
        return 112;
    }

    // Real mtime/ctime/size/blocks/mode updates through PageFS metadata.
    let path = "/rw/meta_new.txt";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o600) as i32;
    if fd < 3 {
        uprintln!("[m2_test] FAIL meta open rc={}", fd);
        return 113;
    }
    let mut before = FileStatEx::default();
    if fstatx(fd, &mut before) != 0 || before.mode != 0o600 || before.size != 0 {
        uprintln!(
            "[m2_test] FAIL meta initial fstatx mode={:#o} size={}",
            before.mode,
            before.size
        );
        let _ = close(fd);
        return 114;
    }
    sleep_until(clock_info().monotonic_ns + 1_100_000_000);
    let mut payload = [0u8; 5000];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i & 0xFF) as u8;
    }
    if write(fd, &payload) != payload.len() as isize || fsync(fd) != 0 {
        uprintln!("[m2_test] FAIL meta write");
        let _ = close(fd);
        return 115;
    }
    let mut after = FileStatEx::default();
    let mut after_path = FileStatEx::default();
    if fstatx(fd, &mut after) != 0 || statx(path, &mut after_path) != 0 {
        uprintln!("[m2_test] FAIL meta after statx");
        let _ = close(fd);
        return 116;
    }
    if after.version != STATX_VERSION
        || after.kind != 1
        || after.file_id != after_path.file_id
        || after.size != payload.len() as u64
        || after.mode != 0o600
        || after.raw_mode != (0o100000 | 0o600)
        || after.blocks == 0
        || after.mtime <= before.mtime
        || after.ctime < before.ctime
        || after.links != 1
    {
        uprintln!(
            "[m2_test] FAIL meta update size={} mode={:#o} blocks={} mtime={}->{} ctime={}->{} links={}",
            after.size,
            after.mode,
            after.blocks,
            before.mtime,
            after.mtime,
            before.ctime,
            after.ctime,
            after.links
        );
        let _ = close(fd);
        let _ = unlink(path);
        return 117;
    }
    if truncate(fd, 100) != 0 {
        uprintln!("[m2_test] FAIL meta truncate");
        let _ = close(fd);
        let _ = unlink(path);
        return 118;
    }
    let mut tr = FileStatEx::default();
    if fstatx(fd, &mut tr) != 0 || tr.size != 100 {
        uprintln!("[m2_test] FAIL meta truncated size={}", tr.size);
        let _ = close(fd);
        let _ = unlink(path);
        return 119;
    }
    let _ = close(fd);
    if unlink(path) != 0 {
        uprintln!("[m2_test] FAIL meta unlink");
        return 120;
    }
    uprintln!(
        "[m2_test] META_PASS version={} mtime_delta=ok size=ok mode=ok blocks=ok dir=ok",
        after.version
    );
    0
}

#[inline]
fn pattern_byte(off: usize) -> u8 {
    ((off
        .wrapping_mul(31)
        .wrapping_add((off >> 12).wrapping_mul(17)))
        & 0xFF) as u8
}

fn cmd_stress() -> i32 {
    let fd = open("/rw/lower/big.bin", O_RDONLY, 0);
    if fd < 0 {
        uprintln!("[m2_test] FAIL open /rw/lower/big.bin rc={}", fd);
        return 30;
    }
    let mut st = FileStat::default();
    if stat("/rw/lower/big.bin", &mut st) != 0 || st.size < 1050 * 4096 {
        uprintln!("[m2_test] FAIL stat big.bin size={}", st.size);
        let _ = close(fd as i32);
        return 31;
    }

    let total_size = st.size as usize;
    let total_pages = total_size / 4096;
    let mut buf = [0u8; 512];
    let mut rng: u64 = 0x5EED_CAFE_BABE_1234;
    let mut checksum: u64 = 0;
    let mut total_bytes: usize = 0;
    let reads = total_pages + 140;

    for i in 0..reads {
        // First total_pages reads sweep all 1050 pages (guaranteed eviction over the
        // dynamic 1024-page cache cap), remaining reads perform pseudo-random
        // cross-page reads (hits + evictions).
        let off = if i < total_pages {
            (i * 4096 + 3840).min(total_size - buf.len())
        } else {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let page = ((rng >> 32) as usize) % total_pages;
            let in_page = ((rng >> 16) as usize) % 3800;
            (page * 4096 + in_page).min(total_size - buf.len())
        };

        let n = pread(fd as i32, &mut buf, off as u64);
        if n != buf.len() as isize {
            uprintln!("[m2_test] FAIL stress pread i={} off={} rc={}", i, off, n);
            let _ = close(fd as i32);
            return 32;
        }
        for (j, &b) in buf.iter().enumerate() {
            let exp = pattern_byte(off + j);
            if b != exp {
                uprintln!(
                    "[m2_test] FAIL stress data mismatch off={} got={:#x} exp={:#x}",
                    off + j,
                    b,
                    exp
                );
                let _ = close(fd as i32);
                return 33;
            }
            checksum = checksum.wrapping_add(b as u64);
        }
        total_bytes += buf.len();
        if (i & 7) == 7 {
            yield_now();
        }
    }

    let _ = close(fd as i32);
    uprintln!(
        "[m2_test] STRESS_PASS reads={} bytes={} checksum={:#x}",
        reads,
        total_bytes,
        checksum
    );
    0
}

fn cmd_udp_echo(count: usize) -> i32 {
    let sock = udp_open();
    if sock < 0 {
        uprintln!("[m2_test] FAIL udp_open rc={}", sock);
        return 40;
    }
    let rc_b = udp_bind(sock as u32, 34197);
    if rc_b != 0 {
        uprintln!("[m2_test] FAIL udp_bind rc={}", rc_b);
        let _ = udp_close(sock as u32);
        return 41;
    }
    uprintln!("[m2_test] UDP_ECHO_READY count={}", count);

    let mut rx = [0u8; 1500];
    let mut tx = [0u8; 1500];
    let mut peer = UdpPeer::default();
    let mut echoed = 0usize;
    while echoed < count {
        // Generic poll on the UDP socket descriptor must report READABLE when a
        // datagram is queued by netd; receive non-blocking afterwards.
        let mut pfd = [PollFd {
            fd: sock as i32,
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        }];
        let prc = poll(&mut pfd, 5000);
        if prc != 1 || (pfd[0].revents & POLL_READABLE) == 0 {
            uprintln!(
                "[m2_test] FAIL udp_poll echoed={} rc={} revents={}",
                echoed,
                prc,
                pfd[0].revents
            );
            let _ = udp_close(sock as u32);
            return 44;
        }
        let n = udp_recvfrom(sock as u32, &mut rx, 0, &mut peer);
        if n < 0 {
            uprintln!("[m2_test] FAIL udp_recvfrom echoed={} rc={}", echoed, n);
            let _ = udp_close(sock as u32);
            return 42;
        }
        let n = n as usize;
        tx[0] = b'U';
        tx[1] = b':';
        let copy_n = n.min(tx.len() - 2);
        tx[2..2 + copy_n].copy_from_slice(&rx[..copy_n]);
        let s = udp_sendto(sock as u32, peer.ip, peer.port, &tx[..2 + copy_n]);
        if s < 0 {
            uprintln!("[m2_test] FAIL udp_sendto rc={}", s);
            let _ = udp_close(sock as u32);
            return 43;
        }
        echoed += 1;
    }

    let _ = udp_close(sock as u32);
    uprintln!("[m2_test] UDP_ECHO_PASS count={}", echoed);
    0
}

fn cmd_dirty_fd() -> i32 {
    // 1. Create and fsync a clean Upper file, then reopen it O_RDONLY so it stays open across restart.
    let cfd = open(
        "/rw/upper_clean_ro.txt",
        O_WRONLY | O_CREAT | O_TRUNC,
        0o644,
    );
    if cfd < 0 {
        uprintln!("[m2_test] FAIL create upper_clean_ro.txt rc={}", cfd);
        return 50;
    }
    let clean_msg = b"CLEAN-UPPER-RO-DATA\n";
    let _ = write(cfd as i32, clean_msg);
    if fsync(cfd as i32) != 0 {
        uprintln!("[m2_test] FAIL fsync upper_clean_ro.txt");
        return 51;
    }
    let _ = close(cfd as i32);

    let clean_ro_fd = open("/rw/upper_clean_ro.txt", O_RDONLY, 0);
    if clean_ro_fd < 0 {
        uprintln!(
            "[m2_test] FAIL reopen upper_clean_ro.txt rc={}",
            clean_ro_fd
        );
        return 52;
    }

    // 2. Open a dirty write FD and write WITHOUT fsync.
    let dirty_fd = open(
        "/rw/dirty_unflushed.txt",
        O_WRONLY | O_CREAT | O_TRUNC,
        0o644,
    );
    if dirty_fd < 0 {
        uprintln!("[m2_test] FAIL open dirty_unflushed.txt rc={}", dirty_fd);
        return 53;
    }
    let w0 = write(dirty_fd as i32, b"UNFLUSHED-BEFORE-RESTART\n");
    if w0 <= 0 {
        uprintln!("[m2_test] FAIL initial dirty write rc={}", w0);
        return 54;
    }

    // Signal host gate to restart both NBD and Overlay servers, then wait for 1 byte on stdin.
    uprintln!("[m2_test] DIRTY_FD_READY");
    let mut ch = [0u8; 1];
    let _ = read(0, &mut ch);

    // 3. Same-image reconnect retries dirty writes and FLUSH.
    let rc_dw = write(dirty_fd as i32, b"AFTER-RESTART\n");
    let rc_df = fsync(dirty_fd as i32);
    if rc_dw != 14 || rc_df != 0 {
        uprintln!(
            "[m2_test] FAIL expected dirty FD recovery, got write={} fsync={}",
            rc_dw,
            rc_df
        );
        let _ = close(dirty_fd as i32);
        let _ = close(clean_ro_fd as i32);
        return 55;
    }
    let _ = close(dirty_fd as i32);

    // 4. Clean RO Upper FD opened BEFORE restart MUST transparently reopen and return exact data.
    let mut buf = [0u8; 128];
    let rn = pread(clean_ro_fd as i32, &mut buf, 0);
    let _ = close(clean_ro_fd as i32);
    if rn < 0 || !check_bytes("clean_ro_reopen", &buf[..rn as usize], clean_msg) {
        return 56;
    }

    // 5. Lower RO read after restart MUST succeed with matching image_id.
    let ln = read_all_file("/rw/lower/readonly.txt", &mut buf);
    if ln < 0
        || !check_bytes(
            "lower_post_reconn",
            &buf[..ln as usize],
            b"EXT2-READONLY-PAYLOAD-V1\n",
        )
    {
        return 57;
    }

    // 6. Brand new file write + fsync after reconnect MUST succeed.
    let nfd = open(
        "/rw/post_reconnect.txt",
        O_WRONLY | O_CREAT | O_TRUNC,
        0o644,
    );
    if nfd < 0 {
        uprintln!("[m2_test] FAIL post_reconnect open rc={}", nfd);
        return 58;
    }
    let msg = b"RECONNECTED-OK\n";
    let _ = write(nfd as i32, msg);
    if fsync(nfd as i32) != 0 {
        uprintln!("[m2_test] FAIL post_reconnect fsync");
        let _ = close(nfd as i32);
        return 59;
    }
    let _ = close(nfd as i32);

    uprintln!(
        "[m2_test] DIRTY_FD_RECONNECT_PASS dirty_write={} dirty_fsync={} clean_reopen=ok",
        rc_dw,
        rc_df
    );
    0
}

fn vm_check_file_bytes(va: usize, pages: usize) -> bool {
    for p in 0..pages {
        for i in 0..4096usize {
            let b = unsafe { *((va + p * 4096 + i) as *const u8) };
            if b != pattern_byte(p * 4096 + i) {
                uprintln!(
                    "[m2_test] FAIL vm mapped file byte p={} i={} got={} exp={}",
                    p,
                    i,
                    b,
                    pattern_byte(p * 4096 + i)
                );
                return false;
            }
        }
    }
    true
}

fn cmd_vm() -> i32 {
    const PAGE: usize = 4096;
    const MS_ASYNC: u32 = 1;
    const MS_INVALIDATE: u32 = 2;
    const MS_SYNC: u32 = 4;
    const ENOTSUP: isize = -95;
    let path = "/rw/vm_m2.bin";

    // Create a 2-page file in the PageFS Upper layer.
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 {
        uprintln!("[m2_test] FAIL vm create open rc={}", fd);
        return 80;
    }
    let mut page = [0u8; PAGE];
    for p in 0..2usize {
        for i in 0..PAGE {
            page[i] = pattern_byte(p * PAGE + i);
        }
        if write(fd as i32, &page) != PAGE as isize {
            uprintln!("[m2_test] FAIL vm write page={}", p);
            let _ = close(fd as i32);
            return 81;
        }
    }
    if fsync(fd as i32) != 0 {
        uprintln!("[m2_test] FAIL vm fsync");
        let _ = close(fd as i32);
        return 82;
    }
    let _ = close(fd as i32);

    let st0 = vm_stats();
    let clean0 = st0[3];
    let faults0 = st0[4];
    let mapped0 = st0[2];

    // 1. RO clean file mapping: demand paging from PageFS + msync no-op / INVALIDATE.
    let ro = vm_map_file(path, 0, (2 * PAGE) as u64, 0, 0, PROT_READ, 0);
    if ro <= 0 {
        uprintln!("[m2_test] FAIL vm_map_file ro rc={}", ro);
        return 83;
    }
    let ro = ro as usize;
    if !vm_check_file_bytes(ro, 2) {
        return 84;
    }
    let st1 = vm_stats();
    if st1[4] < faults0 + 2 || st1[3] < clean0 + 2 {
        uprintln!(
            "[m2_test] FAIL vm file stats faults={}->{} clean={}->{}",
            faults0,
            st1[4],
            clean0,
            st1[3]
        );
        return 85;
    }
    if vm_msync(ro, 2 * PAGE, MS_SYNC) != 0 || vm_msync(ro, 2 * PAGE, MS_ASYNC) != 0 {
        uprintln!("[m2_test] FAIL vm msync ro no-op");
        return 86;
    }
    let clean_before_inv = vm_stats()[3];
    let mapped_before_inv = vm_stats()[2];
    if vm_msync(ro, 2 * PAGE, MS_SYNC | MS_INVALIDATE) != 0 {
        uprintln!("[m2_test] FAIL vm msync ro invalidate");
        return 87;
    }
    let st2 = vm_stats();
    if st2[3] + 2 != clean_before_inv || st2[2] + 2 != mapped_before_inv {
        uprintln!(
            "[m2_test] FAIL vm invalidate accounting clean={}->{} mapped={}->{}",
            clean_before_inv,
            st2[3],
            mapped_before_inv,
            st2[2]
        );
        return 88;
    }
    if !vm_check_file_bytes(ro, 2) {
        return 89;
    }
    if vm_stats()[4] < st2[4] + 2 {
        uprintln!("[m2_test] FAIL vm refault count");
        return 90;
    }
    // Validation and MAP_SHARED rejection.
    if vm_msync(ro, PAGE, 0) != EINVAL as isize
        || vm_msync(ro + 1, PAGE, MS_SYNC) != EINVAL as isize
        || vm_msync(ro, PAGE, MS_ASYNC | MS_SYNC) != EINVAL as isize
        || vm_msync(ro, PAGE, 8) != EINVAL as isize
    {
        uprintln!("[m2_test] FAIL vm msync validation");
        return 91;
    }
    if vm_map_file(path, 0, (2 * PAGE) as u64, 0, 0, PROT_READ, MAP_FILE_SHARED) != ENOTSUP {
        uprintln!("[m2_test] FAIL vm MAP_FILE_SHARED not ENOTSUP");
        return 92;
    }
    if vm_unmap(ro, 2 * PAGE) != 0 {
        uprintln!("[m2_test] FAIL vm unmap ro");
        return 93;
    }

    // 2. Private writable mapping: dirty pages never write back; msync ENOTSUP/EBUSY.
    let pv = vm_map_file(
        path,
        0,
        (2 * PAGE) as u64,
        0,
        0,
        PROT_READ | PROT_WRITE,
        MAP_FILE_PRIVATE,
    );
    if pv <= 0 {
        uprintln!("[m2_test] FAIL vm_map_file private rc={}", pv);
        return 94;
    }
    let pv = pv as usize;
    if vm_msync(pv, 2 * PAGE, MS_SYNC) != 0 {
        uprintln!("[m2_test] FAIL vm msync private no dirty resident");
        return 95;
    }
    unsafe {
        *(pv as *mut u8) = 0xCC;
    }
    if vm_msync(pv, 2 * PAGE, MS_SYNC) != ENOTSUP
        || vm_msync(pv, 2 * PAGE, MS_ASYNC) != ENOTSUP
        || vm_msync(pv, 2 * PAGE, MS_SYNC | MS_INVALIDATE) != EBUSY as isize
    {
        uprintln!("[m2_test] FAIL vm private msync semantics");
        return 96;
    }
    // File on PageFS unchanged by private write.
    let fd2 = open(path, O_RDONLY, 0);
    if fd2 < 0 {
        uprintln!("[m2_test] FAIL vm reopen verify");
        return 97;
    }
    let mut raw = [0u8; 1];
    let rn = pread(fd2 as i32, &mut raw, 0);
    let _ = close(fd2 as i32);
    if rn != 1 || raw[0] != pattern_byte(0) {
        uprintln!("[m2_test] FAIL vm private write leaked to file");
        return 98;
    }
    if vm_unmap(pv, 2 * PAGE) != 0 {
        uprintln!("[m2_test] FAIL vm unmap private");
        return 99;
    }

    // 3. RO -> RW -> RO permanently private-dirty; anonymous dontneed/validate.
    let p2 = vm_map_file(path, 0, PAGE as u64, 0, 0, PROT_READ, 0);
    if p2 <= 0 {
        uprintln!("[m2_test] FAIL vm_map_file protect rc={}", p2);
        return 100;
    }
    let p2 = p2 as usize;
    if unsafe { *(p2 as *const u8) } != pattern_byte(0) {
        uprintln!("[m2_test] FAIL vm protect initial byte");
        return 101;
    }
    if vm_protect(p2, PAGE, PROT_READ | PROT_WRITE) != 0 || vm_protect(p2, PAGE, PROT_READ) != 0 {
        uprintln!("[m2_test] FAIL vm protect cycle");
        return 102;
    }
    if vm_msync(p2, PAGE, MS_SYNC) != ENOTSUP {
        uprintln!("[m2_test] FAIL vm dirty not sticky over protect");
        return 103;
    }
    if vm_unmap(p2, PAGE) != 0 {
        uprintln!("[m2_test] FAIL vm unmap protect");
        return 104;
    }

    let av = vm_mmap(0, PAGE, PROT_READ | PROT_WRITE);
    if av <= 0 {
        uprintln!("[m2_test] FAIL vm anon mmap");
        return 105;
    }
    let av = av as usize;
    unsafe {
        *(av as *mut u8) = 7;
    }
    if vm_dontneed(av, PAGE) != 0 || unsafe { *(av as *const u8) } != 0 {
        uprintln!("[m2_test] FAIL vm dontneed");
        return 106;
    }
    if vm_msync(av, PAGE, MS_SYNC) != EINVAL as isize {
        uprintln!("[m2_test] FAIL vm msync anon invalid");
        return 107;
    }
    let _ = vm_unmap(av, PAGE);

    let st3 = vm_stats();
    if st3[2] != mapped0 || st3[3] != clean0 {
        uprintln!(
            "[m2_test] FAIL vm accounting mapped={}->{} clean={}->{}",
            mapped0,
            st3[2],
            clean0,
            st3[3]
        );
        return 108;
    }
    if unlink(path) != 0 {
        uprintln!("[m2_test] FAIL vm unlink");
        return 109;
    }
    uprintln!("[m2_test] VM_PASS anon=ok file=ok msync=ok shared=ok private=ok dontneed=ok");
    0
}

#[no_mangle]
pub fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        uprintln!("usage: m2_test <ext2|stress|udp_echo|dirty_fd>");
        return 2;
    }
    let sub = unsafe { cstr_as_str(*argv.add(1)) };
    match sub {
        "ext2" => cmd_ext2(),
        "meta" => cmd_meta(),
        "stress" => cmd_stress(),
        "udp_echo" => {
            let cnt = if argc >= 3 {
                let s = unsafe { cstr_as_str(*argv.add(2)) };
                s.parse::<usize>().unwrap_or(16)
            } else {
                16
            };
            cmd_udp_echo(cnt)
        }
        "dirty_fd" => cmd_dirty_fd(),
        "vm" => cmd_vm(),
        other => {
            uprintln!("[m2_test] unknown subcommand: {}", other);
            2
        }
    }
}
