//! User ELF: process model (`spawn`/`wait`/`kill`), fd inheritance/cloexec,
//! fd actions (`Close`/`Dup2`/`Open`), shared offsets and signal handler.

#![no_std]
#![no_main]

extern crate libffff;

use core::sync::atomic::{AtomicU32, Ordering};

use libffff::{
    clock_info, close, cstr_as_str, dup, exit, fcntl, fstat, fsync, getpid, getppid, kill, lseek,
    open, pipe, read, signal, sleep_until, spawn, spawn_raw, unlink, uprintln, wait_pid, write,
    SpawnFdAction, SpawnSpec, SpawnStrRef, EBADF, ECHILD, FD_CLOEXEC, F_SETFD, O_CREAT, O_RDONLY,
    O_RDWR, O_TRUNC, O_WRONLY, SIGKILL, SIGTERM, WNOHANG,
};

static GOT_SIGNAL: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_term(_sig: i32) {
    GOT_SIGNAL.fetch_add(1, Ordering::SeqCst);
}

fn ck(cond: bool, tag: &str) -> bool {
    if !cond {
        uprintln!("[proc_test] FAIL {}", tag);
    }
    cond
}

fn parse_i32(s: &str) -> i32 {
    let mut v = 0i32;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            v = v * 10 + (b - b'0') as i32;
        }
    }
    v
}

fn fmt_i32(mut v: i32, buf: &mut [u8; 16]) -> &str {
    if v == 0 {
        buf[0] = b'0';
        return core::str::from_utf8(&buf[..1]).unwrap_or("");
    }
    let neg = v < 0;
    if neg {
        v = -v;
    }
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("")
}

fn spawn_actions(path: &str, argv: &[&str], actions: &[SpawnFdAction]) -> isize {
    let mut refs = [SpawnStrRef::default(); 8];
    let n = argv.len().min(refs.len());
    for i in 0..n {
        refs[i].ptr = argv[i].as_ptr() as u64;
        refs[i].len = argv[i].len() as u32;
    }
    let spec = SpawnSpec {
        argv_ptr: refs.as_ptr() as u64,
        argv_count: n as u32,
        actions_ptr: actions.as_ptr() as u64,
        actions_count: actions.len() as u32,
        ..SpawnSpec::default()
    };
    spawn_raw(path, &spec)
}

fn child_exit(arg: &str) -> i32 {
    parse_i32(arg)
}

fn child_sleep(arg: &str) -> i32 {
    let ms = parse_i32(arg) as u64;
    sleep_until(clock_info().monotonic_ns + ms * 1_000_000);
    3
}

fn child_signal() -> i32 {
    GOT_SIGNAL.store(0, Ordering::SeqCst);
    if signal(SIGTERM, on_term as *const () as usize as u64) != 0 {
        return 20;
    }
    // Wait until the handler observes SIGTERM (interrupted sleeps loop).
    for _ in 0..1000 {
        if GOT_SIGNAL.load(Ordering::SeqCst) != 0 {
            return 7;
        }
        sleep_until(clock_info().monotonic_ns + 4_000_000);
    }
    21
}

fn child_write_stdout() -> i32 {
    let msg = b"SPAWN-REDIR-OK\n";
    let n = write(1, msg);
    if n != msg.len() as isize {
        uprintln!("[proc_test] child write rc={}", n);
        return 22;
    }
    0
}

fn child_read_one(fd: i32) -> i32 {
    let mut b = [0u8; 1];
    let n = read(fd, &mut b);
    if n != 1 {
        return -1;
    }
    b[0] as i32
}

fn child_probe_fd(fd: i32) -> i32 {
    let mut st = libffff::FileStat::default();
    if fstat(fd, &mut st) == 0 {
        0
    } else {
        1
    }
}

fn test_spawn_wait_exit() -> bool {
    let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_exit", "42"]);
    if !ck(rc > 0, "spawn_exit") {
        return false;
    }
    let pid = rc as u64;
    let mut status = 0i32;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize,
        "wait_exit_pid",
    ) {
        return false;
    }
    if !ck(status == 42, "wait_exit_status") {
        uprintln!("[proc_test] exit status={}", status);
        return false;
    }
    // Already reaped: waiting again must report ECHILD.
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == ECHILD,
        "wait_echild",
    ) {
        return false;
    }
    true
}

fn test_wait_nohang() -> bool {
    let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_sleep", "50"]);
    if !ck(rc > 0, "spawn_sleep") {
        return false;
    }
    let pid = rc as u64;
    let mut status = 0i32;
    let wn = wait_pid(pid as i64, &mut status, WNOHANG);
    if !ck(wn == 0, "wait_nohang_running") {
        uprintln!("[proc_test] nohang rc={}", wn);
        return false;
    }
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize,
        "wait_sleep_pid",
    ) {
        return false;
    }
    if !ck(status == 3, "wait_sleep_status") {
        return false;
    }
    true
}

fn test_kill_default() -> bool {
    for &(sig, expected) in &[(SIGTERM, -15i32), (SIGKILL, -9i32)] {
        let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_sleep", "1000"]);
        if !ck(rc > 0, "spawn_kill") {
            return false;
        }
        let pid = rc as u64;
        sleep_until(clock_info().monotonic_ns + 20_000_000);
        if !ck(kill(pid, 0) == 0, "kill_probe0") {
            return false;
        }
        if !ck(kill(pid, sig) == 0, "kill_sig") {
            return false;
        }
        let mut status = 0i32;
        if !ck(
            wait_pid(pid as i64, &mut status, 0) == pid as isize,
            "wait_kill_pid",
        ) {
            return false;
        }
        if !ck(status == expected, "wait_kill_status") {
            uprintln!(
                "[proc_test] kill sig={} status={} expected={}",
                sig,
                status,
                expected
            );
            return false;
        }
    }
    if !ck(kill(9999, SIGTERM) == -3, "kill_esrch") {
        return false;
    }
    true
}

fn test_signal_handler() -> bool {
    let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_signal"]);
    if !ck(rc > 0, "spawn_signal") {
        return false;
    }
    let pid = rc as u64;
    sleep_until(clock_info().monotonic_ns + 60_000_000);
    if !ck(kill(pid, SIGTERM) == 0, "kill_signal_handler") {
        return false;
    }
    let mut status = 0i32;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize,
        "wait_signal_pid",
    ) {
        return false;
    }
    if !ck(status == 7, "signal_handler_status") {
        uprintln!("[proc_test] signal handler status={}", status);
        return false;
    }
    true
}

fn test_redirect_open_action() -> bool {
    let path = "/rw/proc_redir.txt";
    let _ = unlink(path);
    let actions = [SpawnFdAction {
        kind: libffff::SPAWN_FD_OPEN,
        flags: O_WRONLY | O_CREAT | O_TRUNC,
        fd: 1,
        src_fd: 0,
        mode: 0o644,
        _pad: 0,
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u32,
        _pad2: 0,
    }];
    let rc = spawn_actions(
        "/rw/bin/proc_test",
        &["proc_test", "child_write_stdout"],
        &actions,
    );
    if !ck(rc > 0, "spawn_redirect") {
        return false;
    }
    let pid = rc as u64;
    let mut status = 0i32;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize && status == 0,
        "redirect_wait",
    ) {
        return false;
    }
    let fd = open(path, O_RDONLY, 0);
    if !ck(fd >= 3, "redirect_open") {
        return false;
    }
    let mut buf = [0u8; 32];
    let n = read(fd as i32, &mut buf);
    close(fd as i32);
    let _ = unlink(path);
    if !ck(
        n == 15 && &buf[..15] == b"SPAWN-REDIR-OK\n",
        "redirect_content",
    ) {
        uprintln!("[proc_test] redirect n={}", n);
        return false;
    }
    true
}

fn test_inherit_shared_offset_and_cloexec() -> bool {
    let path = "/rw/proc_shared.txt";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if !ck(fd >= 3, "shared_open") {
        return false;
    }
    let fd = fd as i32;
    if !ck(
        write(fd, b"ABCD") == 4 && fsync(fd) == 0 && lseek(fd, 0, 0) == 0,
        "shared_setup",
    ) {
        return false;
    }
    let mut fdbuf = [0u8; 16];
    let fdstr = fmt_i32(fd, &mut fdbuf);
    let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_read_one", fdstr]);
    if !ck(rc > 0, "spawn_shared") {
        return false;
    }
    let pid = rc as u64;
    let mut status = 0i32;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize,
        "shared_wait",
    ) {
        return false;
    }
    if !ck(status == b'A' as i32, "child_read_a") {
        uprintln!("[proc_test] child read status={}", status);
        return false;
    }
    let mut b = [0u8; 1];
    if !ck(read(fd, &mut b) == 1 && b[0] == b'B', "shared_offset_b") {
        return false;
    }
    // Cloexec descriptor must not be inherited.
    let fd2 = dup(fd);
    if !ck(fd2 >= 3, "cloexec_dup") {
        return false;
    }
    let fd2 = fd2 as i32;
    if !ck(fcntl(fd2, F_SETFD, FD_CLOEXEC) == 0, "cloexec_set") {
        return false;
    }
    let mut b2buf = [0u8; 16];
    let fd2str = fmt_i32(fd2, &mut b2buf);
    let rc = spawn(
        "/rw/bin/proc_test",
        &["proc_test", "child_probe_fd", fd2str],
    );
    if !ck(rc > 0, "spawn_probe_cloexec") {
        return false;
    }
    let pid = rc as u64;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize && status == 1,
        "probe_cloexec_status",
    ) {
        uprintln!("[proc_test] probe cloexec status={}", status);
        return false;
    }
    let rc = spawn("/rw/bin/proc_test", &["proc_test", "child_probe_fd", fdstr]);
    if !ck(rc > 0, "spawn_probe_inherit") {
        return false;
    }
    let pid = rc as u64;
    if !ck(
        wait_pid(pid as i64, &mut status, 0) == pid as isize && status == 0,
        "probe_inherit_status",
    ) {
        return false;
    }
    close(fd);
    close(fd2);
    let _ = unlink(path);
    true
}

fn test_pipe_fd_actions() -> bool {
    let mut fds = [0i32; 2];
    if !ck(pipe(&mut fds) == 0, "pipe_actions_pipe") {
        return false;
    }
    let (r, w) = (fds[0], fds[1]);
    // Child: dup2(write_end, 1); close original write/read ends.
    let actions = [
        SpawnFdAction {
            kind: libffff::SPAWN_FD_DUP2,
            flags: 0,
            fd: 1,
            src_fd: w,
            mode: 0,
            _pad: 0,
            path_ptr: 0,
            path_len: 0,
            _pad2: 0,
        },
        SpawnFdAction {
            kind: libffff::SPAWN_FD_CLOSE,
            flags: 0,
            fd: w,
            src_fd: 0,
            mode: 0,
            _pad: 0,
            path_ptr: 0,
            path_len: 0,
            _pad2: 0,
        },
        SpawnFdAction {
            kind: libffff::SPAWN_FD_CLOSE,
            flags: 0,
            fd: r,
            src_fd: 0,
            mode: 0,
            _pad: 0,
            path_ptr: 0,
            path_len: 0,
            _pad2: 0,
        },
    ];
    let rc = spawn_actions(
        "/rw/bin/proc_test",
        &["proc_test", "child_write_stdout"],
        &actions,
    );
    if !ck(rc > 0, "spawn_pipe_actions") {
        close(r);
        close(w);
        return false;
    }
    let pid = rc as u64;
    close(w); // parent keeps only read end
    let mut buf = [0u8; 32];
    let mut total = 0usize;
    loop {
        let n = read(r, &mut buf[total..]);
        if n <= 0 {
            break;
        }
        total += n as usize;
        if total >= buf.len() {
            break;
        }
    }
    close(r);
    let mut status = 0i32;
    let waited = wait_pid(pid as i64, &mut status, 0);
    if !ck(waited == pid as isize && status == 0, "pipe_actions_wait") {
        return false;
    }
    if !ck(
        total == 15 && &buf[..15] == b"SPAWN-REDIR-OK\n",
        "pipe_actions_content",
    ) {
        uprintln!("[proc_test] pipe actions total={}", total);
        return false;
    }
    true
}

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc >= 2 {
        let mode = unsafe { cstr_as_str(*argv.add(1)) };
        let arg = if argc >= 3 {
            unsafe { cstr_as_str(*argv.add(2)) }
        } else {
            ""
        };
        match mode {
            "child_exit" => return child_exit(arg),
            "child_sleep" => return child_sleep(arg),
            "child_signal" => return child_signal(),
            "child_write_stdout" => return child_write_stdout(),
            "child_read_one" => return child_read_one(parse_i32(arg)),
            "child_probe_fd" => return child_probe_fd(parse_i32(arg)),
            _ => {}
        }
    }
    let _ = (getpid(), getppid(), exit);
    if !test_spawn_wait_exit() {
        return 1;
    }
    if !test_wait_nohang() {
        return 2;
    }
    if !test_kill_default() {
        return 3;
    }
    if !test_signal_handler() {
        return 4;
    }
    if !test_redirect_open_action() {
        return 5;
    }
    if !test_inherit_shared_offset_and_cloexec() {
        return 6;
    }
    if !test_pipe_fd_actions() {
        return 7;
    }
    uprintln!("[proc_test] PASS spawn=ok wait=ok kill=ok signal=ok fds=ok pipe=ok");
    0
}
