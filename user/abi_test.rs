//! User ELF: ABI/UserPtr boundary audit, ENOSYS rate limiting, capability enforcement,
//! and versioned metadata (`statx`/`fstatx`) on RamOverlay defaults.

#![no_std]
#![no_main]

extern crate libffff;

use libffff::{
    cap_get, cap_set, clock_info, close, cstr_as_str, dup, fstat, fstatx, fsync, getpid, lseek,
    open, pipe, read, sleep_until, spawn, stat, statx, syscall4, unlink, uprintln, vm_mmap,
    vm_unmap, wait_pid, write, DirEntry, FileStat, FileStatEx, PollFd, SpawnSpec, CAP_ALL,
    CAP_FS_READ, CAP_FS_WRITE, EACCES, EBADF, EFAULT, EINVAL, ENOENT, ENOSYS, O_CREAT, O_RDONLY,
    O_RDWR, O_TRUNC, PROT_READ, PROT_WRITE, SIGTERM, STATX_VERSION, SYS_CAP_GET, SYS_CAP_SET,
    SYS_PIPE, SYS_POLL, SYS_PREAD, SYS_PWRITE, SYS_READ, SYS_READDIR, SYS_SIGACTION, SYS_SPAWN,
    SYS_STAT, SYS_STATX, SYS_UDP_POLL, SYS_VM_MAP_FILE, SYS_WRITE,
};

const MSG: &[u8] = b"ABCDEFGH";

fn ck(cond: bool, tag: &str) -> bool {
    if !cond {
        uprintln!("[abi_test] FAIL {}", tag);
    }
    cond
}

fn parse_u64(s: &str) -> u64 {
    let mut v = 0u64;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            v = v * 10 + (b - b'0') as u64;
        }
    }
    v
}

fn test_userptr_boundaries() -> bool {
    let bad = 0x1000usize;
    let path = b"/rw/README.txt";

    // Basic path validation and overflow/out-of-range user pointers.
    let mut st = FileStat::default();
    if !ck(
        syscall4(SYS_STAT, path.as_ptr() as usize, path.len(), bad, 0) == EFAULT as isize,
        "stat_bad_out",
    ) {
        return false;
    }
    if !ck(
        syscall4(
            SYS_STAT,
            bad,
            path.len(),
            &mut st as *mut FileStat as usize,
            0,
        ) == EFAULT as isize,
        "stat_bad_path",
    ) {
        return false;
    }
    if !ck(
        syscall4(
            SYS_STAT,
            usize::MAX - 3,
            path.len(),
            &mut st as *mut FileStat as usize,
            0,
        ) == EFAULT as isize,
        "stat_path_overflow",
    ) {
        return false;
    }
    if !ck(
        syscall4(
            SYS_STAT,
            path.as_ptr() as usize,
            0,
            &mut st as *mut FileStat as usize,
            0,
        ) == EINVAL as isize,
        "stat_len_zero",
    ) {
        return false;
    }
    if !ck(
        syscall4(
            SYS_STAT,
            path.as_ptr() as usize,
            513,
            &mut st as *mut FileStat as usize,
            0,
        ) == EINVAL as isize,
        "stat_len_too_long",
    ) {
        return false;
    }
    let bad_utf8 = [0xffu8, 0xfeu8];
    if !ck(
        syscall4(
            SYS_STAT,
            bad_utf8.as_ptr() as usize,
            bad_utf8.len(),
            &mut st as *mut FileStat as usize,
            0,
        ) == EINVAL as isize,
        "stat_bad_utf8",
    ) {
        return false;
    }

    // Invalid descriptors and fd operations.
    if !ck(read(9999, &mut [0u8; 1]) == EBADF as isize, "read_bad_fd")
        || !ck(close(-1) == EBADF as isize, "close_bad_fd")
        || !ck(dup(-1) == EBADF as isize, "dup_bad_fd")
        || !ck(fstat(9999, &mut st) == EBADF as isize, "fstat_bad_fd")
        || !ck(lseek(9999, 0, 0) == EBADF as isize, "lseek_bad_fd")
        || !ck(
            libffff::pread(9999, &mut [0u8; 1], 0) == EBADF as isize,
            "pread_bad_fd",
        )
        || !ck(
            libffff::pwrite(9999, &[0u8; 1], 0) == EBADF as isize,
            "pwrite_bad_fd",
        )
    {
        return false;
    }

    // Cross-page input/output buffers and partial cross-page mappings.
    let va = vm_mmap(0, 3 * 4096, PROT_READ | PROT_WRITE);
    if !ck(va > 0, "mmap") {
        return false;
    }
    let va = va as usize;
    let p = va + 4096 - 4; // crosses 0x1000 boundary
    let path = "/rw/abi_boundary.bin";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o644) as i32;
    if !ck(fd >= 3, "open_boundary") {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(MSG.as_ptr(), p as *mut u8, MSG.len());
    }
    if !ck(
        syscall4(SYS_WRITE, fd as usize, p, MSG.len(), 0) == MSG.len() as isize,
        "write_cross_page",
    ) {
        let _ = close(fd);
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    if !ck(lseek(fd, 0, 0) == 0, "lseek_rewind") {
        let _ = close(fd);
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    unsafe {
        for i in 0..MSG.len() {
            *(p as *mut u8).add(i) = 0;
        }
    }
    if !ck(
        syscall4(SYS_READ, fd as usize, p, MSG.len(), 0) == MSG.len() as isize,
        "read_cross_page",
    ) {
        let _ = close(fd);
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    let mut ok = true;
    for i in 0..MSG.len() {
        ok &= unsafe { *(p as *const u8).add(i) } == MSG[i];
    }
    if !ck(ok, "cross_page_roundtrip") {
        let _ = close(fd);
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    // Invalid user buffers for read/write/pread/pwrite.
    if !ck(lseek(fd, 0, 0) == 0, "lseek_before_bad_read")
        || !ck(
            syscall4(SYS_READ, fd as usize, bad, 4, 0) == EFAULT as isize,
            "read_bad_buf",
        )
        || !ck(
            syscall4(SYS_PREAD, fd as usize, bad, 4, 0) == EFAULT as isize,
            "pread_bad_buf",
        )
        || !ck(
            syscall4(SYS_WRITE, fd as usize, bad, 4, 0) == EFAULT as isize,
            "write_bad_buf",
        )
        || !ck(
            syscall4(SYS_PWRITE, fd as usize, bad, 4, 0) == EFAULT as isize,
            "pwrite_bad_buf",
        )
        || !ck(
            syscall4(SYS_WRITE, 1, usize::MAX - 8, 32, 0) == EFAULT as isize,
            "write_overflow_buf",
        )
    {
        let _ = close(fd);
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    let _ = close(fd);

    // Cross-page path input and cross-page FileStat / FileStatEx outputs.
    let path_cross_ptr = va + 4096 - 4;
    unsafe {
        core::ptr::copy_nonoverlapping(b"/rw/README.txt".as_ptr(), path_cross_ptr as *mut u8, 14);
    }
    if !ck(
        syscall4(
            SYS_STAT,
            path_cross_ptr,
            14,
            &mut st as *mut FileStat as usize,
            0,
        ) == 0,
        "stat_cross_page_path",
    ) {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    let out_ptr = va + 2 * 4096 - 8; // FileStat 24B and FileStatEx 80B span pages
    if !ck(
        syscall4(SYS_STAT, path.as_ptr() as usize, path.len(), out_ptr, 0) == 0,
        "stat_cross_page_out",
    ) {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    let st_cross = unsafe { core::ptr::read_unaligned(out_ptr as *const FileStat) };
    if !ck(
        st_cross.file_id != 0 && st_cross.kind == 1,
        "stat_cross_page_read",
    ) {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    if !ck(
        syscall4(SYS_STATX, path.as_ptr() as usize, path.len(), out_ptr, 0) == 0,
        "statx_cross_page_out",
    ) {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }
    let ex_cross = unsafe { core::ptr::read_unaligned(out_ptr as *const FileStatEx) };
    if !ck(
        ex_cross.version == STATX_VERSION && ex_cross.file_id == st_cross.file_id,
        "statx_cross_page_read",
    ) {
        let _ = vm_unmap(va, 3 * 4096);
        return false;
    }

    // Unmap the tail page so a cross-page transfer must fail with EFAULT.
    let _ = vm_unmap(va + 2 * 4096, 4096);
    let fd = open(path, O_RDONLY, 0) as i32;
    if !ck(fd >= 3, "reopen_boundary") {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    if !ck(
        syscall4(SYS_READ, fd as usize, va + 2 * 4096 - 2, 8, 0) == EFAULT as isize,
        "read_partial_cross_page",
    ) {
        let _ = close(fd);
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let _ = close(fd);

    // pipe/poll/readdir/sigaction/udp_poll/vm_map_file/spawn bad user pointers.
    if !ck(
        syscall4(SYS_PIPE, bad, 0, 0, 0) == EFAULT as isize,
        "pipe_bad_out",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let mut fds = [0i32; 2];
    if !ck(pipe(&mut fds) == 0, "pipe_valid_after_bad") {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let _ = close(fds[0]);
    let _ = close(fds[1]);

    if !ck(
        syscall4(SYS_POLL, bad, 1, 0, 0) == EFAULT as isize,
        "poll_bad_array",
    ) || !ck(syscall4(SYS_POLL, 0, 0, 0, 0) == 0, "poll_zero_count")
    {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let mut ent = DirEntry::default();
    if !ck(
        syscall4(SYS_READDIR, b"/rw".as_ptr() as usize, 3, 0, bad) == EFAULT as isize,
        "readdir_bad_out",
    ) || !ck(
        syscall4(SYS_READDIR, bad, 3, 0, &mut ent as *mut DirEntry as usize) == EFAULT as isize,
        "readdir_bad_path",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let mut act = libffff::SigAction::default();
    if !ck(
        syscall4(SYS_SIGACTION, SIGTERM as usize, bad, 0, 0) == EFAULT as isize,
        "sigaction_bad_new",
    ) || !ck(
        syscall4(SYS_SIGACTION, SIGTERM as usize, 0, bad, 0) == EFAULT as isize,
        "sigaction_bad_old",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    act.flags = 0;
    let _ = act;
    if !ck(
        syscall4(SYS_UDP_POLL, bad, 1, 0, 0) == EFAULT as isize,
        "udp_poll_bad_ids",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let pth = "/rw/README.txt";
    if !ck(
        syscall4(SYS_VM_MAP_FILE, pth.as_ptr() as usize, pth.len(), bad, 0) == EFAULT as isize,
        "map_file_bad_req",
    ) || !ck(
        syscall4(
            SYS_VM_MAP_FILE,
            bad,
            pth.len(),
            &mut st as *mut FileStat as usize,
            0,
        ) == EFAULT as isize,
        "map_file_bad_path",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }

    // Spawn argument/spec overflow and count limits.
    let spawn_path = "/rw/bin/abi_test";
    if !ck(
        syscall4(
            SYS_SPAWN,
            spawn_path.as_ptr() as usize,
            spawn_path.len(),
            bad,
            0,
        ) == EFAULT as isize,
        "spawn_bad_spec",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let bad_spec = SpawnSpec {
        argv_ptr: u64::MAX - 8,
        argv_count: 2,
        ..SpawnSpec::default()
    };
    if !ck(
        syscall4(
            SYS_SPAWN,
            spawn_path.as_ptr() as usize,
            spawn_path.len(),
            &bad_spec as *const SpawnSpec as usize,
            0,
        ) == EFAULT as isize,
        "spawn_argv_overflow",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }
    let huge_spec = SpawnSpec {
        argv_count: 65,
        ..SpawnSpec::default()
    };
    if !ck(
        syscall4(
            SYS_SPAWN,
            spawn_path.as_ptr() as usize,
            spawn_path.len(),
            &huge_spec as *const SpawnSpec as usize,
            0,
        ) == EINVAL as isize,
        "spawn_argv_too_many",
    ) {
        let _ = vm_unmap(va, 2 * 4096);
        return false;
    }

    let _ = vm_unmap(va, 2 * 4096);
    if !ck(unlink(path) == 0, "unlink_boundary") {
        return false;
    }
    true
}

fn test_enosys() -> bool {
    let mut all_ok = true;
    for _ in 0..10 {
        let rc = syscall4(4242, 0, 0, 0, 0);
        if rc != ENOSYS as isize {
            all_ok = false;
        }
    }
    ck(all_ok, "enosys_return")
}

fn test_statx_ram() -> bool {
    let path = "/rw/abi_statx.txt";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o640) as i32;
    if !ck(fd >= 3, "statx_open") {
        return false;
    }
    let data = b"statx-ram-payload";
    if !ck(
        write(fd, data) == data.len() as isize && fsync(fd) == 0,
        "statx_write",
    ) {
        let _ = close(fd);
        return false;
    }
    let mut st = FileStat::default();
    let mut fst = FileStat::default();
    let mut ex = FileStatEx::default();
    let mut fex = FileStatEx::default();
    if !ck(
        stat(path, &mut st) == 0
            && fstat(fd, &mut fst) == 0
            && statx(path, &mut ex) == 0
            && fstatx(fd, &mut fex) == 0,
        "statx_calls",
    ) {
        let _ = close(fd);
        return false;
    }
    let ok = ex.version == STATX_VERSION
        && ex.kind == 1
        && ex.file_id == st.file_id
        && ex.size == data.len() as u64
        && ex.mode == 0o640
        && ex.raw_mode == (0o100000 | 0o640)
        && ex.uid == 0
        && ex.gid == 0
        && ex.links == 1
        && ex.blocks == 1
        && ex.mtime == 0
        && ex.ctime == 0
        && ex.atime == 0
        && fex.version == STATX_VERSION
        && fex.file_id == ex.file_id
        && fex.size == ex.size
        && fex.mode == ex.mode
        && fex.blocks == ex.blocks;
    if !ck(ok, "statx_ram_fields") {
        uprintln!(
            "[abi_test] statx got ver={} kind={} mode={:#o} raw={:#o} size={} blocks={} links={}",
            ex.version,
            ex.kind,
            ex.mode,
            ex.raw_mode,
            ex.size,
            ex.blocks,
            ex.links
        );
        let _ = close(fd);
        return false;
    }
    let _ = close(fd);

    let mut dex = FileStatEx::default();
    let mut dst = FileStat::default();
    if !ck(
        stat("/rw", &mut dst) == 0 && statx("/rw", &mut dex) == 0,
        "statx_dir_calls",
    ) {
        let _ = unlink(path);
        return false;
    }
    let dok = dex.version == STATX_VERSION
        && dex.kind == 2
        && dex.file_id == dst.file_id
        && dex.raw_mode == (0o040000 | dst.mode)
        && dex.links == 2;
    if !ck(dok, "statx_dir_fields") {
        uprintln!(
            "[abi_test] statx dir kind={} raw={:#o} links={}",
            dex.kind,
            dex.raw_mode,
            dex.links
        );
        let _ = unlink(path);
        return false;
    }
    // Bad output pointer must return EFAULT.
    if !ck(
        syscall4(SYS_STATX, path.as_ptr() as usize, path.len(), 0x1000, 0) == EFAULT as isize,
        "statx_bad_out",
    ) {
        let _ = unlink(path);
        return false;
    }
    if !ck(unlink(path) == 0, "statx_unlink") {
        return false;
    }
    true
}

fn child_cap_inherited() -> i32 {
    let caps = cap_get();
    if caps != (CAP_ALL & !CAP_FS_READ) {
        uprintln!("[abi_test] child_cap_inherited caps={:#x}", caps);
        return 1;
    }
    let mut st = FileStat::default();
    if stat("/rw/README.txt", &mut st) != EACCES as isize {
        return 2;
    }
    0
}

fn child_cap() -> i32 {
    if cap_get() != CAP_ALL {
        return 1;
    }
    let reduced = CAP_ALL & !CAP_FS_READ;
    if cap_set(CAP_ALL | (1u64 << 40)) != EACCES as isize {
        return 2;
    }
    if cap_set(reduced) != 0 || cap_get() != reduced {
        return 3;
    }
    let mut st = FileStat::default();
    if stat("/rw/README.txt", &mut st) != EACCES as isize {
        return 4;
    }
    if open("/rw/README.txt", O_RDONLY, 0) != EACCES as isize {
        return 5;
    }
    // CAP_FS_WRITE remains: printing to fd 1 and spawning (CAP_TASK) still work.
    if cap_set(CAP_ALL) != EACCES as isize {
        return 6;
    }
    let rc = spawn("/rw/bin/abi_test", &["abi_test", "child_cap_inherited"]);
    if rc <= 0 {
        return 7;
    }
    let mut status = 0i32;
    if wait_pid(rc as i64, &mut status, 0) != rc {
        return 8;
    }
    if status != 0 {
        return 9;
    }
    0
}

fn test_capabilities() -> bool {
    if !ck(cap_get() == CAP_ALL, "cap_initial_all") {
        return false;
    }
    if !ck(
        syscall4(SYS_CAP_GET, 0x1000, 0, 0, 0) == EFAULT as isize,
        "cap_get_bad_out",
    ) {
        return false;
    }
    let rc = spawn("/rw/bin/abi_test", &["abi_test", "child_cap"]);
    if !ck(rc > 0, "cap_spawn") {
        return false;
    }
    let mut status = 0i32;
    if !ck(wait_pid(rc as i64, &mut status, 0) == rc, "cap_wait") {
        return false;
    }
    if !ck(status == 0, "cap_child_status") {
        uprintln!("[abi_test] child_cap status={}", status);
        return false;
    }
    true
}

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc >= 2 {
        let mode = unsafe { cstr_as_str(*argv.add(1)) };
        match mode {
            "child_cap" => return child_cap(),
            "child_cap_inherited" => return child_cap_inherited(),
            _ => {}
        }
    }
    let _ = (
        clock_info(),
        getpid(),
        sleep_until,
        O_TRUNC,
        CAP_FS_WRITE,
        ENOENT,
        PollFd::default(),
    );
    if !test_userptr_boundaries() {
        return 1;
    }
    if !test_enosys() {
        return 2;
    }
    if !test_statx_ram() {
        return 3;
    }
    if !test_capabilities() {
        return 4;
    }
    uprintln!("[abi_test] PASS userptr=ok enosys=ok statx=ok cap=ok");
    0
}
