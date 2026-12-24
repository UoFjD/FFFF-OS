//! Interactive serial shell for FFFF-OS.
//!
//! Execution is driven by the side-effect-free parser in [`crate::shell_parse`]:
//! quoting/escapes, `$VAR`/`${VAR}` expansion, assignments, `cd`/`pwd`,
//! redirections (`<`, `>`, `>>`, `2>`, `2>>`), pipelines `|`, sequences `;`,
//! short-circuit `&&`/`||`, background `&`, `wait`/`kill`, scripts `source`,
//! and line history/completion are all layered over `spawn`/`wait`/`kill` and
//! the file-object/FD/pseudo-FS interfaces.  See shell documentation for the exact
//! dialect and builtins.

#![cfg(not(feature = "m0-selftest"))]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::{self, Write};

use crate::arch;
use crate::bootinfo;
use crate::bsp::PAGE_SIZE;
use crate::drivers::uart;
use crate::fs::fileobj::{OpenFile, Pipe};
use crate::fs::{self, open_flags, DirEntry, FileKind, FileStat, FsHandle, OverlayFs};
use crate::mm::{buddy, heap};
use crate::net;
use crate::shell_parse::{
    self, complete_line, AndOrOp, CompletionContext, DirEntryInfo, ExpandedCommand,
    ExpandedRedirect, List, RedirectOp, ShellState,
};
use crate::task;
use crate::{kprint, kprintln};

// ---------------------------------------------------------------------------
// Output sinks and builtin I/O redirection
// ---------------------------------------------------------------------------

enum Sink {
    Console,
    File { handle: FsHandle, failed: bool },
}

impl Sink {
    fn write_bytes(&mut self, mut bytes: &[u8]) -> Result<(), i32> {
        match self {
            Sink::Console => {
                uart::write_bytes(bytes);
                Ok(())
            }
            Sink::File { handle, failed } => {
                if *failed {
                    return Err(-crate::errno::EIO);
                }
                while !bytes.is_empty() {
                    match fs::write(*handle, bytes) {
                        Ok(0) => {
                            *failed = true;
                            return Err(-crate::errno::EIO);
                        }
                        Ok(n) if n <= bytes.len() => bytes = &bytes[n..],
                        Ok(_) => {
                            *failed = true;
                            return Err(-crate::errno::EIO);
                        }
                        Err(e) => {
                            *failed = true;
                            return Err(e);
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

impl Write for Sink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Sink::File { handle, .. } = self {
            let _ = fs::close(*handle);
        }
    }
}

struct ShellOut {
    stdout: Sink,
    stderr: Sink,
}

impl ShellOut {
    fn console() -> Self {
        Self {
            stdout: Sink::Console,
            stderr: Sink::Console,
        }
    }

    fn outln(&mut self, args: fmt::Arguments<'_>) {
        let _ = self.stdout.write_fmt(args);
        let _ = self.stdout.write_bytes(b"\n");
    }

    fn errln(&mut self, args: fmt::Arguments<'_>) {
        let _ = self.stderr.write_fmt(args);
        let _ = self.stderr.write_bytes(b"\n");
    }

    fn out_bytes(&mut self, bytes: &[u8]) {
        let _ = self.stdout.write_bytes(bytes);
    }
}

struct ShellIo {
    out: ShellOut,
    stdin_path: Option<String>,
}

impl ShellIo {
    fn console() -> Self {
        Self {
            out: ShellOut::console(),
            stdin_path: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Path resolution and line editing
// ---------------------------------------------------------------------------

/// Resolve a shell path against `cwd`.  The visible VFS root is `/rw`; the
/// abstract root `/` is accepted as an alias for `/rw`.  `/dev...` and
/// `/proc...` remain pseudo-FS paths.
fn resolve_shell_path(state: &ShellState, raw: &str) -> String {
    if raw == "/" {
        return String::from("/rw");
    }
    let abs = state.resolve_path(raw);
    if abs == "/" {
        String::from("/rw")
    } else {
        abs
    }
}

fn canonical_shell_cwd(target: String) -> String {
    if target == "/" {
        String::from("/rw")
    } else {
        target
    }
}

fn redraw_prompt_line(line: &str) {
    kprint!("\r\x1b[Kffff> {}", line);
}

fn collect_extra_commands() -> Vec<String> {
    let mut extras = Vec::new();
    if let Ok(entries) = fs::readdir("/rw/bin") {
        for e in entries {
            if e.kind == FileKind::File {
                extras.push(e.name);
            }
        }
    }
    extras
}

fn read_line(state: &ShellState) -> String {
    let mut line = String::new();
    let mut cursor = shell_parse::HistoryCursor::new();
    loop {
        let ch = task::wait_uart_rx();
        match ch {
            b'\r' | b'\n' => {
                kprintln!();
                cursor.reset();
                return line;
            }
            0x08 | 0x7F => {
                if !line.is_empty() {
                    line.pop();
                    kprint!("\x08 \x08");
                }
                cursor.reset();
            }
            b'\t' => {
                let extras = collect_extra_commands();
                let mut lookup = |path: &str| -> Vec<DirEntryInfo> {
                    match fs::readdir(path) {
                        Ok(entries) => entries
                            .into_iter()
                            .map(|e| DirEntryInfo {
                                is_dir: e.kind == FileKind::Dir,
                                name: e.name,
                            })
                            .collect(),
                        Err(_) => Vec::new(),
                    }
                };
                let comp = {
                    let ctx = CompletionContext {
                        cwd: &state.cwd,
                        extra_commands: &extras,
                    };
                    complete_line(&line, line.len(), &ctx, &mut lookup)
                };
                if comp.candidates.is_empty() {
                    continue;
                }
                if comp.is_unique() {
                    let cand = comp.candidates[0].clone();
                    line.replace_range(comp.start..comp.end, &cand);
                    redraw_prompt_line(&line);
                } else if comp.common_prefix.len() > comp.end.saturating_sub(comp.start) {
                    line.replace_range(comp.start..comp.end, &comp.common_prefix);
                    redraw_prompt_line(&line);
                } else {
                    kprintln!();
                    for (i, cand) in comp.candidates.iter().enumerate() {
                        if i > 0 {
                            kprint!("  ");
                        }
                        kprint!("{}", cand);
                    }
                    kprintln!();
                    redraw_prompt_line(&line);
                }
            }
            0x1B => {
                let next = task::wait_uart_rx();
                if next == b'[' {
                    let code = task::wait_uart_rx();
                    let recalled = match code {
                        b'A' => cursor.prev(&state.history, &line),
                        b'B' => cursor.next(&state.history),
                        _ => None,
                    };
                    if let Some(h) = recalled {
                        line = h;
                        redraw_prompt_line(&line);
                    }
                }
            }
            0x20..=0x7E => {
                if line.len() < 1024 {
                    line.push(ch as char);
                    uart::put_byte(ch);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Builtin commands
// ---------------------------------------------------------------------------

fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "help"
            | "history"
            | "ls"
            | "cat"
            | "write"
            | "mkdir"
            | "rm"
            | "mv"
            | "ps"
            | "free"
            | "net"
            | "cd"
            | "pwd"
            | "echo"
            | "export"
            | "unset"
            | "source"
            | "sh"
            | "true"
            | "false"
            | "wait"
            | "kill"
            | "stop"
            | "shutdown"
    )
}

fn cmd_help(out: &mut ShellOut) {
    out.outln(format_args!("FFFF-OS M1 Shell Commands:"));
    out.outln(format_args!(
        "  help                    - Show this help message"
    ));
    out.outln(format_args!(
        "  ls [path]               - List directory (relative to cwd)"
    ));
    out.outln(format_args!(
        "  cat [path]              - Print file contents (or redirected stdin)"
    ));
    out.outln(format_args!(
        "  write <path> <text...>  - Create or overwrite file with text"
    ));
    out.outln(format_args!("  mkdir <path>            - Create directory"));
    out.outln(format_args!(
        "  rm <path>               - Remove file or empty directory"
    ));
    out.outln(format_args!(
        "  mv <src> <dst>          - Atomically rename file or directory"
    ));
    out.outln(format_args!(
        "  cd [path] / pwd         - Change/show shell working directory"
    ));
    out.outln(format_args!("  echo <text...>          - Print arguments"));
    out.outln(format_args!("  export NAME=VALUE / unset NAME"));
    out.outln(format_args!(
        "  NAME=VALUE              - Persist shell variable (prefix: child env)"
    ));
    out.outln(format_args!(
        "  source <file>           - Execute shell script lines from file"
    ));
    out.outln(format_args!(
        "  history                 - Show command history"
    ));
    out.outln(format_args!(
        "  ps                      - List kernel and user tasks"
    ));
    out.outln(format_args!(
        "  free                    - Show 512 MiB Buddy and Slab memory stats"
    ));
    out.outln(format_args!(
        "  net [reconnect|mount]   - Show NIC/smoltcp/PageCache/Overlay stats or reconnect"
    ));
    out.outln(format_args!(
        "  run [-b] <elf> [args..] - Spawn RV64 ET_EXEC ELF (-b = background)"
    ));
    out.outln(format_args!(
        "  run ... <in >out        - Spawn with stdin/stdout/stderr redirection"
    ));
    out.outln(format_args!(
        "  run a ... | run b ...   - Spawn pipeline (shell pipes)"
    ));
    out.outln(format_args!(
        "  a; b / a && b / a || b  - Sequence and short-circuit lists"
    ));
    out.outln(format_args!(
        "  cmd &                   - Background a spawned job"
    ));
    out.outln(format_args!(
        "  wait [pid]              - Wait for a background child process"
    ));
    out.outln(format_args!(
        "  kill <pid> [sig]        - Send SIGTERM (15) or SIGKILL (9)"
    ));
    out.outln(format_args!(
        "  stop [pid]              - Terminate a running user process (SIGTERM)"
    ));
    out.outln(format_args!(
        "  shutdown                - Power off platform cleanly"
    ));
}

fn cmd_ls(state: &ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    let display = args
        .get(0)
        .map(|s| s.as_str())
        .unwrap_or_else(|| state.pwd());
    let resolved = resolve_shell_path(state, display);
    match fs::readdir(&resolved) {
        Ok(entries) => {
            for e in entries {
                let kind_ch = match e.kind {
                    FileKind::Dir => 'd',
                    FileKind::File => '-',
                };
                out.outln(format_args!("{} {:>8} {}", kind_ch, e.size, e.name));
            }
            0
        }
        Err(e) => {
            out.errln(format_args!("[shell] ls '{}' failed: errno={}", display, e));
            e
        }
    }
}

fn cmd_cat(state: &ShellState, args: &[String], io: &mut ShellIo) -> i32 {
    let arg_display: String;
    let path = if let Some(a) = args.get(0) {
        arg_display = a.clone();
        resolve_shell_path(state, a)
    } else if let Some(ref stdin) = io.stdin_path {
        arg_display = stdin.clone();
        stdin.clone()
    } else {
        io.out.errln(format_args!("[shell] usage: cat <path>"));
        return -crate::errno::EINVAL;
    };
    match fs::read_all(&path) {
        Ok(bytes) => {
            io.out.out_bytes(&bytes);
            if !bytes.ends_with(b"\n") {
                io.out.out_bytes(b"\n");
            }
            0
        }
        Err(e) => {
            io.out.errln(format_args!(
                "[shell] cat '{}' failed: errno={}",
                arg_display, e
            ));
            e
        }
    }
}

fn cmd_write(state: &ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if args.len() < 2 {
        out.errln(format_args!("[shell] usage: write <path> <text...>"));
        return -crate::errno::EINVAL;
    }
    let raw_path = &args[0];
    let path = resolve_shell_path(state, raw_path);
    let mut data = Vec::new();
    for (i, word) in args[1..].iter().enumerate() {
        if i > 0 {
            data.push(b' ');
        }
        data.extend_from_slice(word.as_bytes());
    }
    data.push(b'\n');
    match fs::write_all(&path, &data) {
        Ok(()) => {
            out.outln(format_args!(
                "[shell] wrote {} bytes to {}",
                data.len(),
                path
            ));
            0
        }
        Err(e) => {
            out.errln(format_args!(
                "[shell] write '{}' failed: errno={}",
                raw_path, e
            ));
            e
        }
    }
}

fn cmd_mkdir(state: &ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if let Some(raw) = args.get(0) {
        let path = resolve_shell_path(state, raw);
        match fs::mkdir(&path, 0o755) {
            Ok(()) => {
                out.outln(format_args!("[shell] mkdir '{}' ok", raw));
                0
            }
            Err(e) => {
                out.errln(format_args!("[shell] mkdir '{}' failed: errno={}", raw, e));
                e
            }
        }
    } else {
        out.errln(format_args!("[shell] usage: mkdir <path>"));
        -crate::errno::EINVAL
    }
}

fn cmd_rm(state: &ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if let Some(raw) = args.get(0) {
        let path = resolve_shell_path(state, raw);
        let res = match fs::unlink(&path) {
            Ok(()) => Ok(()),
            Err(e) if e == -crate::errno::EISDIR => fs::rmdir(&path),
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => {
                out.outln(format_args!("[shell] rm '{}' ok", raw));
                0
            }
            Err(e) => {
                out.errln(format_args!("[shell] rm '{}' failed: errno={}", raw, e));
                e
            }
        }
    } else {
        out.errln(format_args!("[shell] usage: rm <path>"));
        -crate::errno::EINVAL
    }
}

fn cmd_mv(state: &ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if args.len() >= 2 {
        let src = resolve_shell_path(state, &args[0]);
        let dst = resolve_shell_path(state, &args[1]);
        match fs::rename(&src, &dst) {
            Ok(()) => {
                out.outln(format_args!("[shell] mv '{}' -> '{}' ok", args[0], args[1]));
                0
            }
            Err(e) => {
                out.errln(format_args!("[shell] mv failed: errno={}", e));
                e
            }
        }
    } else {
        out.errln(format_args!("[shell] usage: mv <src> <dst>"));
        -crate::errno::EINVAL
    }
}

fn cmd_ps(out: &mut ShellOut) {
    task::reap_finished_processes();
    let list = task::ps_snapshot();
    out.outln(format_args!(
        "{:<5} {:<5} {:<6} {:<7} {:<16} SEPC",
        "PID", "TID", "KIND", "STATE", "NAME"
    ));
    for e in list {
        out.outln(format_args!(
            "{:<5} {:<5} {:<6} {:<7} {:<16} {:#010x}",
            e.pid, e.tid, e.kind, e.state, e.name, e.sepc
        ));
    }
}

fn cmd_free(out: &mut ShellOut) {
    task::reap_finished_processes();
    let bs = buddy::stats();
    let hs = heap::stats();
    let page_kib = PAGE_SIZE / 1024;
    out.outln(format_args!(
        "RAM: total={} KiB ({} pages) reserved={} KiB used={} KiB free={} KiB ({} pages)",
        bs.total_pages * page_kib,
        bs.total_pages,
        bs.reserved_pages * page_kib,
        bs.used_pages * page_kib,
        bs.free_pages * page_kib,
        bs.free_pages
    ));
    out.outln(format_args!(
        "HEAP: live_allocs={} live_bytes={} slab_pages={} large_pages={} switches={} preempt={}",
        hs.live_allocs,
        hs.live_bytes,
        hs.slab_pages,
        hs.large_pages,
        task::total_switches(),
        task::preempt_switches()
    ));
}

fn cmd_net(state: &mut ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    let _ = state;
    match args.get(0).map(|s| s.as_str()) {
        Some("reconnect") => match fs::force_reconnect() {
            Ok(()) => {
                out.outln(format_args!("[shell] net reconnect ok"));
                0
            }
            Err(e) => {
                out.errln(format_args!("[shell] net reconnect failed: errno={}", e));
                e
            }
        },
        Some("mount") => {
            if !net::is_available() {
                out.errln(format_args!("[shell] net mount failed: no network device"));
                return -crate::errno::ENODEV;
            }
            match fs::pagefs::try_init_and_mount(bootinfo::get()) {
                Ok(st) => {
                    out.outln(format_args!(
                        "[shell] net mount ok inodes={} image_bytes={}",
                        st.inodes, st.image_bytes
                    ));
                    0
                }
                Err(e) => {
                    out.errln(format_args!("[shell] net mount failed: errno={}", e));
                    e
                }
            }
        }
        Some(other) => {
            out.errln(format_args!(
                "[shell] usage: net [reconnect|mount] (unknown '{}')",
                other
            ));
            -crate::errno::EINVAL
        }
        None => {
            let ns = net::stats();
            if !ns.present {
                out.outln(format_args!(
                    "NET: offline (no NIC detected), /rw backend={}",
                    fs::backend_name()
                ));
                return 0;
            }
            out.outln(format_args!(
                "NET: dev={} link={} irq={} irqs={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip={}.{}.{}.{} host={}.{}.{}.{}",
                ns.dev_name,
                if ns.link_up { "up" } else { "down" },
                ns.irq,
                ns.irq_count,
                ns.mac[0], ns.mac[1], ns.mac[2], ns.mac[3], ns.mac[4], ns.mac[5],
                ns.local_ip[0], ns.local_ip[1], ns.local_ip[2], ns.local_ip[3],
                ns.host_ip[0], ns.host_ip[1], ns.host_ip[2], ns.host_ip[3],
            ));
            out.outln(format_args!(
                "PKT: rx_pkts={} tx_pkts={} rx_bytes={} tx_bytes={} tx_err={} udp_rx={} udp_tx={} qos_yields={} polls={}",
                ns.rx_packets,
                ns.tx_packets,
                ns.rx_bytes,
                ns.tx_bytes,
                ns.tx_errors,
                ns.udp_rx_pkts,
                ns.udp_tx_pkts,
                ns.nbd_throttled_yields,
                ns.poll_cycles,
            ));
            if let Some(ov) = fs::remote_stats() {
                out.outln(format_args!(
                    "PAGEFS: backend={} stale={} inodes={} img_bytes={} id={:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    fs::backend_name(),
                    ov.stale,
                    ov.inodes,
                    ov.image_bytes,
                    ov.image_id_prefix[0], ov.image_id_prefix[1], ov.image_id_prefix[2], ov.image_id_prefix[3],
                    ov.image_id_prefix[4], ov.image_id_prefix[5], ov.image_id_prefix[6], ov.image_id_prefix[7],
                ));
                out.outln(format_args!(
                    "IO: page_reads={} page_bytes={} reconnects={} calls={}",
                    ov.page_reads, ov.page_bytes, ov.reconnects, ov.calls,
                ));
                out.outln(format_args!(
                    "PAGECACHE: pages={}/{} hits={} misses={} evictions={} served_bytes={}",
                    ov.cache.cached_pages,
                    ov.cache.max_pages,
                    ov.cache.hits,
                    ov.cache.misses,
                    ov.cache.evictions,
                    ov.cache.bytes_served,
                ));
            } else {
                out.outln(format_args!("PAGEFS: backend={}", fs::backend_name()));
            }
            0
        }
    }
}

fn cmd_cd(state: &mut ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if args.len() > 1 {
        out.errln(format_args!("[shell] usage: cd [path]"));
        return -crate::errno::EINVAL;
    }
    let arg = args.get(0).map(|s| s.as_str());
    let target = match state.cd_target(arg) {
        Ok(t) => canonical_shell_cwd(t),
        Err(e) => {
            out.errln(format_args!("[shell] cd: {}", e));
            return -crate::errno::ENOENT;
        }
    };
    match fs::stat(&target) {
        Ok(st) if st.kind == FileKind::Dir as u8 => {
            state.apply_cwd(target);
            0
        }
        Ok(_) => {
            let e = -crate::errno::ENOTDIR;
            out.errln(format_args!("[shell] cd '{}' failed: errno={}", target, e));
            e
        }
        Err(e) => {
            out.errln(format_args!("[shell] cd '{}' failed: errno={}", target, e));
            e
        }
    }
}

fn cmd_export(state: &mut ShellState, args: &[String], out: &mut ShellOut) -> i32 {
    if args.is_empty() {
        for (k, v) in &state.env {
            out.outln(format_args!("{}={}", k, v));
        }
        return 0;
    }
    let mut status = 0;
    for arg in args {
        match arg.split_once('=') {
            Some((name, value)) => {
                if let Err(e) = state.set_env(name, value) {
                    out.errln(format_args!("[shell] export: {}", e));
                    status = -crate::errno::EINVAL;
                }
            }
            None => {
                if shell_parse::is_valid_var_name(arg) {
                    if state.get_env(arg).is_none() {
                        let _ = state.set_env(arg, "");
                    }
                } else {
                    out.errln(format_args!(
                        "[shell] export: invalid variable name '{}'",
                        arg
                    ));
                    status = -crate::errno::EINVAL;
                }
            }
        }
    }
    status
}

fn cmd_history(state: &ShellState, out: &mut ShellOut) -> i32 {
    for (i, line) in state.history.entries().enumerate() {
        out.outln(format_args!("{:>4}  {}", i + 1, line));
    }
    0
}

fn cmd_source(state: &mut ShellState, args: &[String], io: &mut ShellIo, depth: usize) -> i32 {
    let raw = match args.get(0) {
        Some(p) => p,
        None => {
            io.out.errln(format_args!("[shell] usage: source <file>"));
            return -crate::errno::EINVAL;
        }
    };
    if depth >= 4 {
        io.out
            .errln(format_args!("[shell] source: nesting too deep"));
        return -crate::errno::EINVAL;
    }
    let path = resolve_shell_path(state, raw);
    let bytes = match fs::read_all(&path) {
        Ok(b) => b,
        Err(e) => {
            io.out
                .errln(format_args!("[shell] source '{}' failed: errno={}", raw, e));
            return e;
        }
    };
    let text = match core::str::from_utf8(&bytes) {
        Ok(t) => t,
        Err(_) => {
            io.out
                .errln(format_args!("[shell] source '{}': invalid utf8", raw));
            return -crate::errno::EINVAL;
        }
    };
    let list = match shell_parse::parse_line(text) {
        Ok(l) => l,
        Err(e) => {
            io.out
                .errln(format_args!("[shell] source syntax error: {}", e));
            return -crate::errno::EINVAL;
        }
    };
    execute_list(state, &list, depth + 1)
}

fn cmd_wait(args: &[String], out: &mut ShellOut) -> i32 {
    let target_pid = match args.get(0) {
        Some(s) => match s.parse::<u64>() {
            Ok(p) if p > 0 => p,
            _ => {
                out.errln(format_args!("[shell] wait: invalid pid '{}'", s));
                return -crate::errno::EINVAL;
            }
        },
        None => match task::latest_user_pid() {
            Some(p) => p,
            None => {
                out.errln(format_args!("[shell] wait: no running user process"));
                return -crate::errno::ECHILD;
            }
        },
    };
    match task::wait_process(target_pid) {
        Ok(code) => {
            out.outln(format_args!(
                "[shell] wait pid={} code={}",
                target_pid, code
            ));
            code
        }
        Err(e) => {
            out.errln(format_args!(
                "[shell] wait pid={} failed: errno={}",
                target_pid, e
            ));
            e
        }
    }
}

fn cmd_kill(args: &[String], out: &mut ShellOut) -> i32 {
    // `args` excludes the command word: `<pid> [signal]`.
    if args.len() < 1 {
        out.errln(format_args!("[shell] usage: kill <pid> [signal]"));
        return -crate::errno::EINVAL;
    }
    let pid = match args[0].parse::<u64>() {
        Ok(p) if p > 0 => p,
        _ => {
            out.errln(format_args!("[shell] kill: invalid pid '{}'", args[0]));
            return -crate::errno::EINVAL;
        }
    };
    let sig = match args.get(1) {
        Some(s) => match s.parse::<u32>() {
            Ok(v) => v,
            Err(_) => {
                out.errln(format_args!("[shell] kill: invalid signal '{}'", s));
                return -crate::errno::EINVAL;
            }
        },
        None => 15,
    };
    match task::kill_pid(pid, sig) {
        Ok(()) => {
            out.outln(format_args!("[shell] kill pid={} sig={} ok", pid, sig));
            0
        }
        Err(e) => {
            out.errln(format_args!("[shell] kill pid={} failed: errno={}", pid, e));
            e
        }
    }
}

fn cmd_stop(args: &[String], out: &mut ShellOut) -> i32 {
    let target_pid = match args.get(0) {
        Some(s) => match s.parse::<u64>() {
            Ok(p) if p > 0 => p,
            _ => {
                out.errln(format_args!("[shell] stop: invalid pid '{}'", s));
                return -crate::errno::EINVAL;
            }
        },
        None => match task::latest_user_pid() {
            Some(p) => p,
            None => {
                out.errln(format_args!("[shell] stop: no running user process"));
                return -crate::errno::ECHILD;
            }
        },
    };
    match task::kill_process(target_pid, -15) {
        Ok(()) => {
            let code = task::wait_process(target_pid).unwrap_or(-15);
            out.outln(format_args!(
                "[shell] stopped pid={} code={}",
                target_pid, code
            ));
            0
        }
        Err(e) => {
            out.errln(format_args!(
                "[shell] stop pid={} failed: errno={}",
                target_pid, e
            ));
            e
        }
    }
}

fn run_builtin(
    state: &mut ShellState,
    name: &str,
    args: &[String],
    io: &mut ShellIo,
    depth: usize,
) -> i32 {
    match name {
        "help" => {
            cmd_help(&mut io.out);
            0
        }
        "history" => cmd_history(state, &mut io.out),
        "ls" => cmd_ls(state, args, &mut io.out),
        "cat" => cmd_cat(state, args, io),
        "write" => cmd_write(state, args, &mut io.out),
        "mkdir" => cmd_mkdir(state, args, &mut io.out),
        "rm" => cmd_rm(state, args, &mut io.out),
        "mv" => cmd_mv(state, args, &mut io.out),
        "ps" => {
            cmd_ps(&mut io.out);
            0
        }
        "free" => {
            cmd_free(&mut io.out);
            0
        }
        "net" => cmd_net(state, args, &mut io.out),
        "cd" => cmd_cd(state, args, &mut io.out),
        "pwd" => {
            io.out.outln(format_args!("{}", state.pwd()));
            0
        }
        "echo" => {
            let mut line = String::new();
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    line.push(' ');
                }
                line.push_str(a);
            }
            io.out.outln(format_args!("{}", line));
            0
        }
        "export" => cmd_export(state, args, &mut io.out),
        "unset" => {
            let mut status = 0;
            for arg in args {
                if !shell_parse::is_valid_var_name(arg) {
                    io.out.errln(format_args!(
                        "[shell] unset: invalid variable name '{}'",
                        arg
                    ));
                    status = -crate::errno::EINVAL;
                } else {
                    state.unset_env(arg);
                }
            }
            status
        }
        "source" | "sh" => cmd_source(state, args, io, depth),
        "true" => 0,
        "false" => 1,
        "wait" => cmd_wait(args, &mut io.out),
        "kill" => cmd_kill(args, &mut io.out),
        "stop" => cmd_stop(args, &mut io.out),
        "shutdown" => {
            kprintln!("[M1] SHUTDOWN_OK");
            arch::mcall_shutdown(0);
        }
        other => {
            io.out.errln(format_args!(
                "[shell] unknown command '{}' (type 'help')",
                other
            ));
            -crate::errno::ENOENT
        }
    }
}

// ---------------------------------------------------------------------------
// Redirection and execution
// ---------------------------------------------------------------------------

fn build_builtin_io(state: &ShellState, redirects: &[ExpandedRedirect]) -> Result<ShellIo, i32> {
    let mut io = ShellIo::console();
    for r in redirects {
        let path = resolve_shell_path(state, &r.path);
        match r.op {
            RedirectOp::In => {
                if r.fd != 0 {
                    return Err(-crate::errno::EINVAL);
                }
                let h = fs::open(&path, open_flags::O_RDONLY, 0)?;
                fs::close(h)?;
                io.stdin_path = Some(path);
            }
            RedirectOp::Out | RedirectOp::Append => {
                if r.fd != 1 && r.fd != 2 {
                    return Err(-crate::errno::EINVAL);
                }
                let mut flags = open_flags::O_WRONLY | open_flags::O_CREAT;
                flags |= if r.op == RedirectOp::Append {
                    open_flags::O_APPEND
                } else {
                    open_flags::O_TRUNC
                };
                let h = fs::open(&path, flags, 0o644)?;
                let sink = Sink::File {
                    handle: h,
                    failed: false,
                };
                if r.fd == 1 {
                    io.out.stdout = sink;
                } else {
                    io.out.stderr = sink;
                }
            }
        }
    }
    Ok(io)
}

fn execute_builtin(state: &mut ShellState, cmd: &ExpandedCommand, depth: usize) -> i32 {
    let mut io = match build_builtin_io(state, &cmd.redirects) {
        Ok(io) => io,
        Err(e) => {
            kprintln!("[shell] redirection failed: errno={}", e);
            return e;
        }
    };
    let saved_env = if cmd.assignments.is_empty() {
        None
    } else {
        let old = state.env.clone();
        let _ = state.apply_assignments(&cmd.assignments);
        Some(old)
    };
    let status = run_builtin(state, &cmd.argv[0], &cmd.argv[1..], &mut io, depth);
    if let Some(old) = saved_env {
        state.env = old;
    }
    status
}

fn execute_assignment_only(state: &mut ShellState, cmd: &ExpandedCommand) -> i32 {
    for r in &cmd.redirects {
        let path = resolve_shell_path(state, &r.path);
        let flags = match r.op {
            RedirectOp::In => open_flags::O_RDONLY,
            RedirectOp::Out => open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_TRUNC,
            RedirectOp::Append => open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_APPEND,
        };
        match fs::open(&path, flags, 0o644) {
            Ok(h) => {
                let _ = fs::close(h);
            }
            Err(e) => {
                kprintln!("[shell] redirection '{}' failed: errno={}", path, e);
                return e;
            }
        }
    }
    if !cmd.assignments.is_empty() {
        if let Err(e) = state.apply_assignments(&cmd.assignments) {
            kprintln!("[shell] assignment error: {}", e);
            return -crate::errno::EINVAL;
        }
    }
    0
}

struct RunSpec {
    path: String,
    argv: Vec<String>,
    background: bool,
}

fn parse_run_spec(state: &ShellState, cmd: &ExpandedCommand) -> Result<RunSpec, i32> {
    let mut background = false;
    let mut words: Vec<String> = Vec::new();
    for arg in cmd.argv.iter().skip(1) {
        if arg == "-b" || arg == "&" {
            background = true;
        } else {
            words.push(arg.clone());
        }
    }
    if words.is_empty() {
        return Err(-crate::errno::EINVAL);
    }
    let raw_path = words.remove(0);
    let path = resolve_shell_path(state, &raw_path);
    let mut argv = Vec::with_capacity(words.len() + 1);
    argv.push(path.clone());
    argv.extend(words);
    Ok(RunSpec {
        path,
        argv,
        background,
    })
}

fn build_envp(state: &ShellState, assignments: &[(String, String)]) -> Vec<String> {
    let mut env = state.env.clone();
    for (k, v) in assignments {
        env.insert(k.clone(), v.clone());
    }
    env.iter().map(|(k, v)| format!("{}={}", k, v)).collect()
}

fn build_external_actions(
    state: &ShellState,
    cmd: &ExpandedCommand,
    pipe_in: Option<Arc<OpenFile>>,
    pipe_out: Option<Arc<OpenFile>>,
) -> Vec<task::SpawnFdAction> {
    let mut actions: Vec<task::SpawnFdAction> = Vec::new();
    if let Some(file) = pipe_in {
        actions.push(task::SpawnFdAction::Attach { newfd: 0, file });
    }
    if let Some(file) = pipe_out {
        actions.push(task::SpawnFdAction::Attach { newfd: 1, file });
    }
    for r in &cmd.redirects {
        let path = resolve_shell_path(state, &r.path);
        let flags = match r.op {
            RedirectOp::In => open_flags::O_RDONLY,
            RedirectOp::Out => open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_TRUNC,
            RedirectOp::Append => open_flags::O_WRONLY | open_flags::O_CREAT | open_flags::O_APPEND,
        };
        actions.push(task::SpawnFdAction::Open {
            newfd: r.fd as i32,
            path,
            flags,
            mode: 0o644,
        });
    }
    actions
}

fn execute_external_pipeline(
    state: &mut ShellState,
    cmds: &[ExpandedCommand],
    background: bool,
) -> i32 {
    let n = cmds.len();
    let mut specs: Vec<RunSpec> = Vec::with_capacity(n);
    for cmd in cmds {
        if cmd.argv.is_empty() || (cmd.argv[0] != "run" && cmd.argv[0] != "spawn") {
            kprintln!("[shell] pipeline: only 'run' commands are supported");
            return -crate::errno::EINVAL;
        }
        match parse_run_spec(state, cmd) {
            Ok(s) => specs.push(s),
            Err(e) => {
                if n == 1 && cmd.argv.len() <= 1 {
                    kprintln!("[shell] usage: run [-b] <path> [args...]");
                } else {
                    kprintln!("[shell] run syntax error: errno={}", e);
                }
                return e;
            }
        }
    }
    let is_pipeline = n > 1;
    let bg = background || specs.iter().any(|s| s.background);
    let mut pipes: Vec<(Arc<OpenFile>, Arc<OpenFile>)> = Vec::new();
    for _ in 0..n.saturating_sub(1) {
        match Pipe::new_with_flags(Pipe::DEFAULT_CAPACITY, 0) {
            Ok(ends) => pipes.push((ends.read, ends.write)),
            Err(e) => {
                kprintln!("[shell] pipe failed: errno={}", e);
                return e;
            }
        }
    }
    let mut pids: Vec<u64> = Vec::with_capacity(n);
    for (i, cmd) in cmds.iter().enumerate() {
        let pipe_in = if i > 0 {
            Some(Arc::clone(&pipes[i - 1].0))
        } else {
            None
        };
        let pipe_out = if i + 1 < n {
            Some(Arc::clone(&pipes[i].1))
        } else {
            None
        };
        let actions = build_external_actions(state, cmd, pipe_in, pipe_out);
        let req = task::SpawnRequest {
            path: specs[i].path.clone(),
            argv: specs[i].argv.clone(),
            envp: Some(build_envp(state, &cmd.assignments)),
            cwd: Some(state.cwd.clone()),
            actions,
            parent: None,
        };
        match task::spawn_process(req) {
            Ok(pid) => pids.push(pid),
            Err(e) => {
                kprintln!("[shell] run '{}' failed: errno={}", specs[i].path, e);
                for p in pids {
                    let _ = task::kill_process(p, -15);
                }
                return e;
            }
        }
    }
    // Drop the parent's copies of all pipe ends so EOF/PEER_CLOSED propagates.
    drop(pipes);

    if bg {
        if !is_pipeline {
            kprintln!(
                "[shell] spawned background pid={} path={}",
                pids[0],
                specs[0].path
            );
        } else {
            kprintln!("[shell] spawned background pipeline pids={:?}", pids);
        }
        return 0;
    }
    if !is_pipeline {
        match task::wait_process(pids[0]) {
            Ok(code) => {
                kprintln!("[shell] pid={} exited code={}", pids[0], code);
                code
            }
            Err(e) => {
                kprintln!("[shell] wait pid={} failed: errno={}", pids[0], e);
                e
            }
        }
    } else {
        let mut last_code = 0;
        for pid in pids {
            match task::wait_process(pid) {
                Ok(code) => last_code = code,
                Err(e) => {
                    kprintln!("[shell] wait pid={} failed: errno={}", pid, e);
                    last_code = e;
                }
            }
        }
        kprintln!("[shell] pipeline exited code={}", last_code);
        last_code
    }
}

fn execute_pipeline(
    state: &mut ShellState,
    pipeline: &shell_parse::Pipeline,
    background: bool,
    depth: usize,
) -> i32 {
    let cmds: Vec<ExpandedCommand> = pipeline
        .commands
        .iter()
        .map(|c| state.expand_command(c))
        .collect();
    if cmds.is_empty() {
        return 0;
    }
    if cmds.len() == 1 {
        let cmd = &cmds[0];
        if cmd.argv.is_empty() {
            return execute_assignment_only(state, cmd);
        }
        let name = cmd.argv[0].as_str();
        if is_builtin(name) {
            return execute_builtin(state, cmd, depth);
        }
        if name == "run" || name == "spawn" {
            return execute_external_pipeline(state, &cmds, background);
        }
        kprintln!("[shell] unknown command '{}' (type 'help')", name);
        return -crate::errno::ENOENT;
    }
    if cmds
        .iter()
        .all(|c| !c.argv.is_empty() && (c.argv[0] == "run" || c.argv[0] == "spawn"))
    {
        return execute_external_pipeline(state, &cmds, background);
    }
    kprintln!("[shell] pipeline: only 'run' commands are supported");
    -crate::errno::EINVAL
}

fn execute_and_or(
    state: &mut ShellState,
    and_or: &shell_parse::AndOr,
    background: bool,
    depth: usize,
) -> i32 {
    let mut status = execute_pipeline(state, &and_or.first, background, depth);
    for tail in &and_or.rest {
        let should_run = match tail.op {
            AndOrOp::And => status == 0,
            AndOrOp::Or => status != 0,
        };
        if should_run {
            status = execute_pipeline(state, &tail.pipeline, background, depth);
        }
    }
    status
}

fn execute_list(state: &mut ShellState, list: &List, depth: usize) -> i32 {
    let mut status = 0;
    for entry in &list.entries {
        status = execute_and_or(state, &entry.and_or, entry.background, depth);
    }
    status
}

fn execute_line(state: &mut ShellState, line: &str) {
    if line.trim().is_empty() {
        return;
    }
    match shell_parse::parse_line(line) {
        Ok(list) => {
            let _ = execute_list(state, &list, 0);
        }
        Err(e) => kprintln!("[shell] syntax error: {}", e),
    }
}

// ---------------------------------------------------------------------------
// Degraded backend and shell task entry
// ---------------------------------------------------------------------------

/// Explicit degraded backend: if M2 cannot mount PageFS, never silently keep the
/// in-memory RamOverlay. Every `/rw` operation fails with -EIO until `net mount` succeeds.
struct DegradedFs;

impl OverlayFs for DegradedFs {
    fn backend_name(&self) -> &'static str {
        "PageFS-degraded"
    }
    fn space(&self) -> Result<(u64, u64, u64, u64), i32> {
        Err(-crate::errno::EIO)
    }
    fn stat(&self, _rel_path: &str) -> Result<FileStat, i32> {
        Err(-crate::errno::EIO)
    }
    fn readdir(&self, _rel_path: &str) -> Result<Vec<DirEntry>, i32> {
        Err(-crate::errno::EIO)
    }
    fn mkdir(&mut self, _rel_path: &str, _mode: u32) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn rmdir(&mut self, _rel_path: &str) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn unlink(&mut self, _rel_path: &str) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn rename(&mut self, _src_rel: &str, _dst_rel: &str) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn open(&mut self, _rel_path: &str, _flags: u32, _mode: u32) -> Result<FsHandle, i32> {
        Err(-crate::errno::EIO)
    }
    fn close(&mut self, _handle: FsHandle) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn read(&mut self, _handle: FsHandle, _buf: &mut [u8]) -> Result<usize, i32> {
        Err(-crate::errno::EIO)
    }
    fn write(&mut self, _handle: FsHandle, _buf: &[u8]) -> Result<usize, i32> {
        Err(-crate::errno::EIO)
    }
    fn pread(&mut self, _handle: FsHandle, _offset: u64, _buf: &mut [u8]) -> Result<usize, i32> {
        Err(-crate::errno::EIO)
    }
    fn pwrite(&mut self, _handle: FsHandle, _offset: u64, _buf: &[u8]) -> Result<usize, i32> {
        Err(-crate::errno::EIO)
    }
    fn truncate(&mut self, _handle: FsHandle, _size: u64) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn fsync(&mut self, _handle: FsHandle) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
    fn fstat(&self, _handle: FsHandle) -> Result<FileStat, i32> {
        Err(-crate::errno::EIO)
    }
    fn lseek(&mut self, _handle: FsHandle, _offset: i64, _whence: u32) -> Result<u64, i32> {
        Err(-crate::errno::EIO)
    }
    fn handle_path(&self, _handle: FsHandle) -> Result<String, i32> {
        Err(-crate::errno::EIO)
    }
    fn file_backing(&self, _rel_path: &str) -> Result<(u64, u64), i32> {
        Err(-crate::errno::EIO)
    }
    fn read_file_page(&mut self, _backing_off: u64, _dst: &mut [u8; 4096]) -> Result<(), i32> {
        Err(-crate::errno::EIO)
    }
}

pub extern "C" fn shell_task_entry(_arg: usize) -> ! {
    arch::set_sstatus_bits(arch::SSTATUS_SIE);
    if net::is_available() {
        let info = bootinfo::get();
        if info.platform_id == crate::bsp::PLATFORM_MINISYS_SOC {
            let deadline = task::monotonic_ns().saturating_add(3_000_000_000);
            while !net::stats().link_up && task::monotonic_ns() < deadline {
                task::sleep_ms(20);
            }
        }
        match fs::pagefs::try_init_and_mount(info) {
            Ok(st) => {
                kprintln!(
                    "[M2] vfs: ok mount=/rw backend=PageFS inodes={} img_bytes={} id={:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    st.inodes,
                    st.image_bytes,
                    st.image_id_prefix[0], st.image_id_prefix[1], st.image_id_prefix[2], st.image_id_prefix[3],
                    st.image_id_prefix[4], st.image_id_prefix[5], st.image_id_prefix[6], st.image_id_prefix[7],
                );
            }
            Err(e) => {
                kprintln!(
                    "[M2] vfs: DEGRADED PageFS unavailable (errno={}), /rw disabled (RamOverlay NOT used); retry with 'net mount'",
                    e
                );
                fs::mount(Box::new(DegradedFs));
            }
        }
    }
    kprintln!("[M1] SHELL_READY");
    let mut state = ShellState::with_cwd("/rw");
    let _ = state.set_env("HOME", "/rw");
    let _ = state.set_env("PATH", "/rw/bin");
    loop {
        kprint!("ffff> ");
        let line = read_line(&state);
        if !line.trim().is_empty() {
            state.history.push(&line);
        }
        execute_line(&mut state, &line);
    }
}
