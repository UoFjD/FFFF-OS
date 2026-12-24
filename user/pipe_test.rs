//! User ELF: FD semantics (`dup`/`dup2`/`fcntl`/`lseek`), bounded pipes,
//! blocking read, `poll` multi-object/timeout and child EINTR delivery.

#![no_std]
#![no_main]

extern crate libffff;

use core::sync::atomic::{AtomicU32, Ordering};

use libffff::{
    clock_info, close, cstr_as_str, dup, dup2, exit, fcntl, fsync, kill, lseek, open, pipe, pipe2,
    poll, read, signal, sleep_until, spawn, thread_create, thread_exit, thread_join, unlink,
    uprintln, wait_pid, write, write as write_fd, PollFd, EAGAIN, EBADF, EINTR, FD_CLOEXEC,
    F_GETFD, F_SETFD, O_CREAT, O_NONBLOCK, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, POLL_PEER_CLOSED,
    POLL_READABLE, SIGTERM, WNOHANG,
};

static GOT_TERM: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_term(_sig: i32) {
    GOT_TERM.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn reader_thread(arg: usize) -> ! {
    let fd = arg as i32;
    let mut buf = [0u8; 8];
    let n = read(fd, &mut buf);
    let code = if n > 0 {
        ((n as i32) << 8) | (buf[0] as i32)
    } else {
        n as i32
    };
    thread_exit(code)
}

fn ck(cond: bool, tag: &str) -> bool {
    if !cond {
        uprintln!("[pipe_test] FAIL {}", tag);
    }
    cond
}

fn test_pipe_basic() -> bool {
    let mut fds = [0i32; 2];
    if !ck(pipe(&mut fds) == 0, "pipe") {
        return false;
    }
    let (r, w) = (fds[0], fds[1]);
    if !ck(r >= 3 && w >= 3 && r != w, "pipe_fds") {
        return false;
    }
    // Empty blocking pipe: poll timeout returns 0.
    let mut p = [PollFd {
        fd: r,
        _pad: 0,
        events: POLL_READABLE,
        revents: 0,
    }];
    let t0 = clock_info().monotonic_ns;
    let rc = poll(&mut p, 25);
    let dt_ms = (clock_info().monotonic_ns.saturating_sub(t0)) / 1_000_000;
    if !ck(rc == 0, "poll_timeout_rc") || !ck(dt_ms >= 18, "poll_timeout_ms") {
        return false;
    }
    if !ck(p[0].revents == 0, "poll_not_ready") {
        return false;
    }
    // Write then read partial / remaining with poll readiness.
    if !ck(write(w, b"abcdef") == 6, "pipe_write") {
        return false;
    }
    let mut buf = [0u8; 8];
    if !ck(
        read(r, &mut buf[..4]) == 4 && &buf[..4] == b"abcd",
        "pipe_read4",
    ) {
        return false;
    }
    p[0].revents = 0;
    if !ck(poll(&mut p, 25) == 1, "poll_pipe_ready_rc") {
        return false;
    }
    if !ck((p[0].revents & POLL_READABLE) != 0, "poll_pipe_ready_bit") {
        return false;
    }
    if !ck(read(r, &mut buf) == 2 && &buf[..2] == b"ef", "pipe_read2") {
        return false;
    }
    // Writer close -> EOF + PEER_CLOSED readiness.
    if !ck(close(w) == 0, "pipe_close_w") {
        return false;
    }
    if !ck(read(r, &mut buf) == 0, "pipe_eof") {
        return false;
    }
    p[0].revents = 0;
    if !ck(poll(&mut p, 25) == 1, "poll_eof_rc") {
        return false;
    }
    if !ck(
        (p[0].revents & (POLL_READABLE | POLL_PEER_CLOSED)) == (POLL_READABLE | POLL_PEER_CLOSED),
        "poll_eof_bits",
    ) {
        return false;
    }
    if !ck(close(r) == 0, "pipe_close_r") {
        return false;
    }

    // Reader close -> write returns EPIPE.
    if !ck(pipe(&mut fds) == 0, "pipe2") {
        return false;
    }
    let (r2, w2) = (fds[0], fds[1]);
    close(r2);
    if !ck(write(w2, b"x") == -32, "pipe_epipe") {
        return false;
    }
    close(w2);
    true
}

fn test_pipe_nonblock_and_blocking_thread() -> bool {
    let mut fds = [0i32; 2];
    if !ck(pipe2(&mut fds, O_NONBLOCK) == 0, "pipe_nonblock") {
        return false;
    }
    let (r, w) = (fds[0], fds[1]);
    let mut buf = [0u8; 1024];
    if !ck(read(r, &mut buf) == EAGAIN, "pipe_nonblock_empty") {
        return false;
    }
    let chunk = [0x5Au8; 1024];
    let mut total = 0usize;
    let mut saw_eagain = false;
    for i in 0..80 {
        let data = [((i & 0x3f) as u8); 1024];
        let n = write(w, &data);
        if n == EAGAIN {
            saw_eagain = true;
            break;
        }
        if n <= 0 {
            uprintln!("[pipe_test] FAIL nonblock write rc={}", n);
            return false;
        }
        total += n as usize;
    }
    if !ck(saw_eagain && total >= 4096, "pipe_nonblock_fill") {
        return false;
    }
    let mut got = 0usize;
    loop {
        let n = read(r, &mut buf);
        if n == EAGAIN {
            break;
        }
        if n < 0 {
            uprintln!("[pipe_test] FAIL drain rc={}", n);
            return false;
        }
        got += n as usize;
    }
    if !ck(got == total, "pipe_drain_count") {
        return false;
    }
    close(r);
    close(w);

    // Blocking read in another thread returns immediately when data arrives.
    if !ck(pipe(&mut fds) == 0, "pipe_block") {
        return false;
    }
    let (r3, w3) = (fds[0], fds[1]);
    let tid = thread_create(reader_thread, r3 as usize);
    if !ck(tid > 0, "reader_thread") {
        return false;
    }
    sleep_until(clock_info().monotonic_ns + 12_000_000);
    if !ck(write(w3, b"Z") == 1, "write_wake_reader") {
        return false;
    }
    let mut code = 0i32;
    if !ck(thread_join(tid as u64, &mut code) == 0, "join_reader") {
        return false;
    }
    if !ck(code == ((1 << 8) | (b'Z' as i32)), "reader_code") {
        uprintln!("[pipe_test] reader_code got={}", code);
        return false;
    }
    close(r3);
    close(w3);
    let _ = chunk;
    true
}

fn test_dup_dup2_fcntl() -> bool {
    let path = "/rw/pipe_dup_test.txt";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if !ck(fd >= 3, "dup_open") {
        return false;
    }
    let fd = fd as i32;
    if !ck(write_fd(fd, b"abcdef") == 6, "dup_write") {
        return false;
    }
    if !ck(fsync(fd) == 0, "dup_fsync") {
        return false;
    }
    let fd2 = dup(fd);
    if !ck(fd2 >= 3 && fd2 != fd as isize, "dup_fd") {
        return false;
    }
    let fd2 = fd2 as i32;
    if !ck(lseek(fd, 0, 0) == 0, "dup_lseek") {
        return false;
    }
    let mut b = [0u8; 1];
    if !ck(read(fd, &mut b) == 1 && b[0] == b'a', "dup_read_a") {
        return false;
    }
    if !ck(read(fd2, &mut b) == 1 && b[0] == b'b', "dup_shared_offset") {
        return false;
    }
    if !ck(fcntl(fd2, F_SETFD, FD_CLOEXEC) == 0, "fcntl_setfd") {
        return false;
    }
    if !ck(fcntl(fd2, F_GETFD, 0) == FD_CLOEXEC as isize, "fcntl_getfd") {
        return false;
    }
    if !ck(dup2(fd, fd2) == fd2 as isize, "dup2") {
        return false;
    }
    if !ck(fcntl(fd2, F_GETFD, 0) == 0, "dup2_clears_cloexec") {
        return false;
    }
    if !ck(read(fd2, &mut b) == 1 && b[0] == b'c', "dup2_shared_offset") {
        return false;
    }
    if !ck(close(fd) == 0, "dup_close_orig") {
        return false;
    }
    if !ck(read(fd2, &mut b) == 1 && b[0] == b'd', "dup2_still_alive") {
        return false;
    }
    close(fd2);
    if !ck(unlink(path) == 0, "dup_unlink") {
        return false;
    }
    if !ck(fstat_bad(99), "fstat_bad_fd") {
        return false;
    }
    true
}

fn fstat_bad(fd: i32) -> bool {
    let mut st = libffff::FileStat::default();
    libffff::fstat(fd, &mut st) == EBADF
}

fn test_poll_multi() -> bool {
    let mut p1 = [0i32; 2];
    let mut p2 = [0i32; 2];
    if !ck(pipe(&mut p1) == 0 && pipe(&mut p2) == 0, "poll_pipes") {
        return false;
    }
    let path = "/rw/pipe_poll_file.txt";
    let _ = unlink(path);
    let fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if !ck(fd >= 3, "poll_open") {
        return false;
    }
    let fd = fd as i32;
    let _ = write_fd(fd, b"Q");
    let _ = lseek(fd, 0, 0);
    let mut p = [
        PollFd {
            fd: p1[0],
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
        PollFd {
            fd: p2[0],
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
        PollFd {
            fd,
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
        PollFd {
            fd: -1,
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
        PollFd {
            fd: 999,
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
    ];
    let rc = poll(&mut p, 30);
    if !ck(rc == 2, "poll_mixed_rc") {
        uprintln!("[pipe_test] poll_mixed_rc={}", rc);
        return false;
    }
    if !ck((p[2].revents & POLL_READABLE) != 0, "poll_file_ready") {
        return false;
    }
    if !ck(
        p[0].revents == 0 && p[1].revents == 0 && p[4].revents == libffff::POLL_ERROR,
        "poll_other_revents",
    ) {
        return false;
    }
    // Only empty pipes: timeout with no ready events.
    let mut q = [
        PollFd {
            fd: p1[0],
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
        PollFd {
            fd: p2[0],
            _pad: 0,
            events: POLL_READABLE,
            revents: 0,
        },
    ];
    if !ck(poll(&mut q, 20) == 0, "poll_empty_timeout") {
        return false;
    }
    // Write p2 only -> bit index 1 ready.
    let _ = write(p2[1], b"xy");
    if !ck(poll(&mut q, 20) == 1, "poll_one_ready") {
        return false;
    }
    if !ck(
        (q[1].revents & POLL_READABLE) != 0 && q[0].revents == 0,
        "poll_one_bits",
    ) {
        return false;
    }
    close(p1[0]);
    close(p1[1]);
    close(p2[0]);
    close(p2[1]);
    close(fd);
    let _ = unlink(path);
    true
}

fn shell_producer() -> i32 {
    let msg = b"shell-pipe-line\n";
    if write(1, msg) != msg.len() as isize {
        return 30;
    }
    0
}

fn shell_upper() -> i32 {
    let mut buf = [0u8; 64];
    loop {
        let n = read(0, &mut buf);
        if n <= 0 {
            break;
        }
        for b in &mut buf[..n as usize] {
            if *b >= b'a' && *b <= b'z' {
                *b = *b - b'a' + b'A';
            }
        }
        if write(1, &buf[..n as usize]) != n {
            return 31;
        }
    }
    0
}

fn child_poll() -> i32 {
    GOT_TERM.store(0, Ordering::SeqCst);
    if signal(SIGTERM, on_term as *const () as usize as u64) != 0 {
        return 20;
    }
    let mut fds = [0i32; 2];
    if pipe(&mut fds) != 0 {
        return 21;
    }
    let mut p = [PollFd {
        fd: fds[0],
        _pad: 0,
        events: POLL_READABLE,
        revents: 0,
    }];
    let rc = poll(&mut p, -1);
    uprintln!(
        "[pipe_test] child_poll rc={} got={}",
        rc,
        GOT_TERM.load(Ordering::SeqCst)
    );
    if rc == EINTR && GOT_TERM.load(Ordering::SeqCst) == 1 {
        11
    } else {
        12
    }
}

fn test_poll_eintr_child() -> bool {
    let rc = spawn("/rw/bin/pipe_test", &["pipe_test", "child_poll"]);
    if !ck(rc > 0, "spawn_child_poll") {
        return false;
    }
    let pid = rc as u64;
    sleep_until(clock_info().monotonic_ns + 60_000_000);
    if !ck(kill(pid, SIGTERM) == 0, "kill_child_poll") {
        return false;
    }
    let mut status = 0i32;
    let w = wait_pid(pid as i64, &mut status, 0);
    if !ck(w == pid as isize, "wait_child_poll") {
        unlink("/rw/pipe_poll_file.txt");
        return false;
    }
    if !ck(status == 11, "child_poll_status") {
        uprintln!("[pipe_test] child_poll status={}", status);
        return false;
    }
    true
}

#[no_mangle]
fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc >= 2 {
        let mode = unsafe { cstr_as_str(*argv.add(1)) };
        if mode == "child_poll" {
            return child_poll();
        }
        if mode == "shell_producer" {
            return shell_producer();
        }
        if mode == "shell_upper" {
            return shell_upper();
        }
    }
    if !test_pipe_basic() {
        return 1;
    }
    if !test_pipe_nonblock_and_blocking_thread() {
        return 2;
    }
    if !test_dup_dup2_fcntl() {
        return 3;
    }
    if !test_poll_multi() {
        return 4;
    }
    if !test_poll_eintr_child() {
        return 5;
    }
    uprintln!("[pipe_test] PASS pipe=ok dup=ok fcntl=ok poll=ok eintr=ok");
    0
}
