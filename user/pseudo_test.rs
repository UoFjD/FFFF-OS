//! User ELF: minimal `/dev` and `/proc/self` pseudo filesystem contract.
//!
//! Covers `stat`/`readdir`/`open`/`read`/`write`/`fstat`/`close` plus explicit
//! rejection of write/create/mutate operations on the read-only pseudo tree.

#![no_std]
#![no_main]

extern crate libffff;

use libffff::{
    close, cstr_as_str, fstat, getpid, getppid, mkdir, open, read, readdir, rename, rmdir, stat,
    unlink, uprintln, write, DirEntry, FileStat, EACCES, EBADF, EINVAL, EISDIR, ENOENT, EROFS,
    O_CREAT, O_RDONLY, O_RDWR, O_WRONLY,
};

fn ck(cond: bool, tag: &str) -> bool {
    if !cond {
        uprintln!("[pseudo_test] FAIL {}", tag);
    }
    cond
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    for i in 0..=hay.len() - needle.len() {
        if &hay[i..i + needle.len()] == needle {
            return true;
        }
    }
    false
}

fn fmt_u64(mut v: u64, buf: &mut [u8; 24]) -> &str {
    if v == 0 {
        buf[0] = b'0';
        return core::str::from_utf8(&buf[..1]).unwrap_or("");
    }
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("")
}

fn read_small(path: &str, buf: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 {
        return fd;
    }
    let mut total = 0usize;
    loop {
        if total >= buf.len() {
            break;
        }
        let n = read(fd as i32, &mut buf[total..]);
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

fn name_eq(ent: &DirEntry, want: &str) -> bool {
    let n = ent.name_len as usize;
    n == want.len() && &ent.name[..n] == want.as_bytes()
}

fn list_has(path: &str, want: &str) -> (bool, usize) {
    let mut ent = DirEntry::default();
    let mut idx = 0usize;
    let mut found = false;
    loop {
        let rc = readdir(path, idx, &mut ent);
        if rc <= 0 {
            break;
        }
        if name_eq(&ent, want) {
            found = true;
        }
        idx += 1;
    }
    (found, idx)
}

fn test_dev() -> bool {
    // /dev directory lists the minimal set.
    let (has_null, count) = list_has("/dev", "null");
    let (has_zero, _) = list_has("/dev", "zero");
    let (has_console, _) = list_has("/dev", "console");
    if !ck(
        has_null && has_zero && has_console && count == 3,
        "dev_readdir",
    ) {
        uprintln!("[pseudo_test] dev count={}", count);
        return false;
    }
    let mut st = FileStat::default();
    if !ck(
        stat("/dev/null", &mut st) == 0
            && st.kind == 1
            && st.size == 0
            && (st.mode & 0o777) == 0o666,
        "dev_null_stat",
    ) {
        return false;
    }

    // /dev/null: read EOF, write accepted and discarded, fstat/fd path works.
    let fd = open("/dev/null", O_RDWR, 0);
    if !ck(fd >= 3, "dev_null_open") {
        return false;
    }
    let fd = fd as i32;
    let mut buf = [0xAAu8; 8];
    if !ck(read(fd, &mut buf) == 0, "dev_null_read_eof") {
        let _ = close(fd);
        return false;
    }
    if !ck(write(fd, b"discard-me") == 10, "dev_null_write") {
        let _ = close(fd);
        return false;
    }
    let mut fst = FileStat::default();
    if !ck(
        fstat(fd, &mut fst) == 0 && fst.kind == 1 && fst.file_id == st.file_id,
        "dev_null_fstat",
    ) {
        let _ = close(fd);
        return false;
    }
    if !ck(close(fd) == 0, "dev_null_close") {
        return false;
    }

    // /dev/zero: fills with zeros and accepts discarded writes.
    let fd = open("/dev/zero", O_RDWR, 0);
    if !ck(fd >= 3, "dev_zero_open") {
        return false;
    }
    let fd = fd as i32;
    let mut zbuf = [0x55u8; 8];
    if !ck(
        read(fd, &mut zbuf) == 8 && zbuf.iter().all(|&b| b == 0),
        "dev_zero_read",
    ) {
        let _ = close(fd);
        return false;
    }
    if !ck(write(fd, b"xyz") == 3, "dev_zero_write") {
        let _ = close(fd);
        return false;
    }
    let _ = close(fd);

    // Non-seekable/truncatable devices report explicit errors.
    let fd = open("/dev/null", O_RDONLY, 0);
    if !ck(fd >= 3, "dev_null_ro_open") {
        return false;
    }
    if !ck(
        libffff::truncate(fd as i32, 0) == EBADF,
        "dev_null_ro_truncate_ebadf",
    ) {
        let _ = close(fd as i32);
        return false;
    }
    let _ = close(fd as i32);
    let fd = open("/dev/null", O_RDWR, 0);
    if !ck(fd >= 3, "dev_null_rw_open") {
        return false;
    }
    if !ck(
        libffff::truncate(fd as i32, 0) == EINVAL,
        "dev_null_truncate_einval",
    ) {
        let _ = close(fd as i32);
        return false;
    }
    let _ = close(fd as i32);

    // Console node exists; directory cannot be opened for writing.
    if !ck(
        stat("/dev/console", &mut st) == 0 && st.kind == 1,
        "dev_console_stat",
    ) {
        return false;
    }
    if !ck(open("/dev", O_WRONLY, 0) == EISDIR, "dev_dir_write_eisdir") {
        return false;
    }
    true
}

fn test_proc() -> bool {
    let mut st = FileStat::default();
    if !ck(
        stat("/proc/self/status", &mut st) == 0 && st.kind == 1 && (st.mode & 0o777) == 0o444,
        "proc_status_stat",
    ) {
        return false;
    }
    let mut buf = [0u8; 2048];
    let n = read_small("/proc/self/status", &mut buf);
    if !ck(n > 0, "proc_status_read") {
        return false;
    }
    let text = &buf[..n as usize];
    let mut pid_buf = [0u8; 24];
    let pid_s = fmt_u64(getpid(), &mut pid_buf);
    let mut ppid_buf = [0u8; 24];
    let ppid_s = fmt_u64(getppid(), &mut ppid_buf);
    if !ck(contains(text, b"Name:\tpseudo_test\n"), "proc_status_name") {
        return false;
    }
    if !ck(
        contains_kv(text, b"Pid:\t", pid_s.as_bytes()),
        "proc_status_pid",
    ) {
        uprintln!("[pseudo_test] expected pid {}", pid_s);
        return false;
    }
    if !ck(
        contains_kv(text, b"PPid:\t", ppid_s.as_bytes()),
        "proc_status_ppid",
    ) {
        return false;
    }
    if !ck(
        contains(text, b"FDs:\t") && contains(text, b"MappedPages:\t"),
        "proc_status_fields",
    ) {
        return false;
    }

    // cmdline exposes the NUL-terminated process name.
    let n = read_small("/proc/self/cmdline", &mut buf);
    if !ck(
        n > 0 && contains(&buf[..n as usize], b"pseudo_test\0"),
        "proc_cmdline",
    ) {
        return false;
    }

    // /proc/self/fd lists the exact open descriptor numbers (stdio only now).
    let (has0, fd_count) = list_has("/proc/self/fd", "0");
    let (has1, _) = list_has("/proc/self/fd", "1");
    let (has2, _) = list_has("/proc/self/fd", "2");
    if !ck(has0 && has1 && has2 && fd_count == 3, "proc_fd_listing") {
        uprintln!("[pseudo_test] fd_count={}", fd_count);
        return false;
    }
    if !ck(
        stat("/proc/self/fd", &mut st) == 0 && st.kind == 2,
        "proc_fd_stat",
    ) {
        return false;
    }
    true
}

fn contains_kv(text: &[u8], prefix: &[u8], value: &[u8]) -> bool {
    let mut tmp = [0u8; 64];
    let total = prefix.len() + value.len() + 1;
    if total > tmp.len() {
        return false;
    }
    tmp[..prefix.len()].copy_from_slice(prefix);
    tmp[prefix.len()..prefix.len() + value.len()].copy_from_slice(value);
    tmp[total - 1] = b'\n';
    contains(text, &tmp[..total])
}

fn test_reject() -> bool {
    if !ck(
        open("/proc/self/status", O_WRONLY, 0) == EACCES,
        "proc_open_wronly_eacces",
    ) {
        return false;
    }
    if !ck(
        open("/proc/self/status", O_RDWR, 0) == EACCES,
        "proc_open_rdwr_eacces",
    ) {
        return false;
    }
    if !ck(
        open("/proc/self/status", O_RDONLY | O_CREAT, 0) == EACCES,
        "proc_open_creat_eacces",
    ) {
        return false;
    }
    let fd = open("/proc/self/status", O_RDONLY, 0);
    if !ck(fd >= 3, "proc_status_read_open") {
        return false;
    }
    let fd = fd as i32;
    if !ck(write(fd, b"x") == EBADF, "proc_readonly_write_ebadf") {
        let _ = close(fd);
        return false;
    }
    if !ck(
        libffff::truncate(fd, 0) == EBADF,
        "proc_readonly_truncate_ebadf",
    ) {
        let _ = close(fd);
        return false;
    }
    let _ = close(fd);
    if !ck(mkdir("/dev/x", 0o755) == EROFS, "pseudo_mkdir_erofs") {
        return false;
    }
    if !ck(unlink("/proc/self/status") == EROFS, "pseudo_unlink_erofs") {
        return false;
    }
    if !ck(rmdir("/proc") == EROFS, "pseudo_rmdir_erofs") {
        return false;
    }
    if !ck(
        rename("/dev/null", "/dev/x") == EROFS,
        "pseudo_rename_erofs",
    ) {
        return false;
    }
    if !ck(
        open("/dev/missing", O_RDONLY, 0) == ENOENT,
        "pseudo_missing_enoent",
    ) {
        return false;
    }
    // Opening a proc directory read-only is allowed but reads fail with EISDIR.
    let fd = open("/proc/self/fd", O_RDONLY, 0);
    if !ck(fd >= 3, "proc_fd_dir_open") {
        return false;
    }
    let mut b = [0u8; 4];
    if !ck(read(fd as i32, &mut b) == EISDIR, "proc_fd_dir_read_eisdir") {
        let _ = close(fd as i32);
        return false;
    }
    let _ = close(fd as i32);
    true
}

fn test_envcheck() -> bool {
    let mut buf = [0u8; 2048];
    let n = read_small("/proc/self/status", &mut buf);
    if !ck(
        n > 0 && contains(&buf[..n as usize], b"FOO=bar"),
        "proc_status_env_override",
    ) {
        uprintln!("[pseudo_test] FOO=bar missing in /proc/self/status");
        return false;
    }
    true
}

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc >= 2 {
        let mode = unsafe { cstr_as_str(*argv.add(1)) };
        if mode == "envcheck" {
            if test_envcheck() {
                uprintln!("[pseudo_test] PASS env=bar");
                return 0;
            }
            return 9;
        }
    }
    if !test_dev() {
        return 1;
    }
    if !test_proc() {
        return 2;
    }
    if !test_reject() {
        return 3;
    }
    uprintln!("[pseudo_test] PASS dev=ok proc=ok fdlist=ok reject=ok");
    0
}
