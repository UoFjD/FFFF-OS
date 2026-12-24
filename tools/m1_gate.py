#!/usr/bin/env python3
"""Automated M1 general-purpose OS build, user ELF build, zero-FP audit, and interactive QEMU gate."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import select
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

# Complete set of RV32/RV64 F/D and compressed C-F/C-D instruction mnemonics & FP CSRs.
FP_MNEMONICS = {
    "flw",
    "fld",
    "flq",
    "fsw",
    "fsd",
    "fsq",
    "c.flw",
    "c.fld",
    "c.flwsp",
    "c.fldsp",
    "c.fsw",
    "c.fsd",
    "c.fswsp",
    "c.fsdsp",
    "fadd.s",
    "fsub.s",
    "fmul.s",
    "fdiv.s",
    "fsqrt.s",
    "fsgnj.s",
    "fsgnjn.s",
    "fsgnjx.s",
    "fmin.s",
    "fmax.s",
    "fmadd.s",
    "fmsub.s",
    "fnmadd.s",
    "fnmsub.s",
    "feq.s",
    "flt.s",
    "fle.s",
    "fclass.s",
    "fcvt.w.s",
    "fcvt.wu.s",
    "fcvt.l.s",
    "fcvt.lu.s",
    "fcvt.s.w",
    "fcvt.s.wu",
    "fcvt.s.l",
    "fcvt.s.lu",
    "fmv.x.w",
    "fmv.w.x",
    "fmv.x.s",
    "fmv.s.x",
    "fmv.s",
    "fabs.s",
    "fneg.s",
    "fadd.d",
    "fsub.d",
    "fmul.d",
    "fdiv.d",
    "fsqrt.d",
    "fsgnj.d",
    "fsgnjn.d",
    "fsgnjx.d",
    "fmin.d",
    "fmax.d",
    "fmadd.d",
    "fmsub.d",
    "fnmadd.d",
    "fnmsub.d",
    "feq.d",
    "flt.d",
    "fle.d",
    "fclass.d",
    "fcvt.w.d",
    "fcvt.wu.d",
    "fcvt.l.d",
    "fcvt.lu.d",
    "fcvt.d.w",
    "fcvt.d.wu",
    "fcvt.d.l",
    "fcvt.d.lu",
    "fcvt.s.d",
    "fcvt.d.s",
    "fmv.x.d",
    "fmv.d.x",
    "fmv.d",
    "fabs.d",
    "fneg.d",
    "frcsr",
    "fscsr",
    "frrm",
    "fsrm",
    "fsrmi",
    "frflags",
    "fsflags",
    "fsflagsi",
}

ALLOWED_FP_SYMBOLS = {
    "fp_ctx_save",
    "fp_ctx_restore",
    "m_misaligned_fp_save",
    "m_misaligned_fp_restore",
}
ALLOWED_FP_MNEMONICS_IN_CTX = {"fsd", "fld", "frcsr", "fscsr", "csrr", "csrw"}

FP_CSR_RE = re.compile(r"\b(fcsr|frm|fflags)\b")
SYMBOL_HDR_RE = re.compile(r"^[0-9a-fA-F]+\s+<([^>]+)>:\s*$")
DISASM_LINE_RE = re.compile(
    r"^\s*[0-9a-fA-F]+:\s+[0-9a-fA-F ]+\t([a-zA-Z0-9_.]+)(?:\s+(.*))?$"
)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def build_env(repo: Path) -> dict[str, str]:
    sdk = repo / "toolchains"
    rust_bin = sdk / "rust" / "bin"
    env = os.environ.copy()
    env["FFFF_OS_ROOT"] = str(repo)
    env["FFFF_SDK"] = str(sdk)
    env["RUST_TOOLCHAIN"] = str(sdk / "rust")
    env["RUSTC"] = str(rust_bin / "rustc")
    env["CARGO"] = str(rust_bin / "cargo")
    env["PATH"] = ":".join(
        [
            str(repo / "tools" / "bin"),
            str(rust_bin),
            str(sdk / "qemu-rv64" / "bin"),
            str(sdk / "rv64" / "bin"),
            str(sdk / "host" / "bin"),
            env.get("PATH", ""),
        ]
    )
    return env


def run_checked(
    cmd: list[str], *, cwd: Path, env: dict[str, str], timeout: float = 120.0
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}"
        )
    return proc


def ensure_abi_dir(repo: Path, env: dict[str, str]) -> Path:
    """Generate the single-source ABI kernel/user/header artifacts and export FFFF_ABI_DIR."""
    abi_dir = repo / "build" / "abi_gen"
    run_checked(
        [
            sys.executable,
            "-B",
            str(repo / "tools" / "abi_gen.py"),
            "--out",
            str(abi_dir),
        ],
        cwd=repo,
        env=env,
    )
    env["FFFF_ABI_DIR"] = str(abi_dir)
    return abi_dir


def build_user_elfs(
    repo: Path, env: dict[str, str], user_out_dir: Path, objcopy: Path, readelf: Path
) -> dict[str, Any]:
    """Compile all RV64GC+Zba/Zbb/Zbs/Zicond user-space ET_EXEC test ELFs."""
    if not env.get("FFFF_ABI_DIR"):
        ensure_abi_dir(repo, env)
    user_dir = repo / "user"
    user_out_dir.mkdir(parents=True, exist_ok=True)
    linker_ld = user_dir / "user.ld"

    rlib_out = user_out_dir / "liblibffff.rlib"
    run_checked(
        [
            env["RUSTC"],
            "--edition",
            "2021",
            "--crate-name",
            "libffff",
            "--crate-type",
            "rlib",
            "--target",
            "riscv64gc-unknown-none-elf",
            "-C",
            "opt-level=2",
            "-C",
            "target-feature=+zba,+zbb,+zbs,+zicond",
            "-C",
            "panic=abort",
            str(user_dir / "libffff.rs"),
            "-o",
            str(rlib_out),
        ],
        cwd=repo,
        env=env,
    )

    bins = [
        "hello",
        "fp_race",
        "sync_test",
        "fault_test",
        "proc_test",
        "pipe_test",
        "pseudo_test",
        "vm_test",
        "abi_test",
    ]
    results: dict[str, Any] = {}
    for name in bins:
        src = user_dir / f"{name}.rs"
        raw_elf = user_out_dir / f"{name}.raw.elf"
        final_elf = user_out_dir / f"{name}.elf"
        run_checked(
            [
                env["RUSTC"],
                "--edition",
                "2021",
                "--crate-name",
                name,
                "--crate-type",
                "bin",
                "--target",
                "riscv64gc-unknown-none-elf",
                "-C",
                "opt-level=2",
                "-C",
                "target-feature=+zba,+zbb,+zbs,+zicond",
                "-C",
                "panic=abort",
                "-C",
                f"link-arg=-T{linker_ld}",
                "--extern",
                f"libffff={rlib_out}",
                str(src),
                "-o",
                str(raw_elf),
            ],
            cwd=repo,
            env=env,
        )
        run_checked(
            [str(objcopy), "--strip-debug", str(raw_elf), str(final_elf)],
            cwd=repo,
            env=env,
        )
        raw_elf.unlink(missing_ok=True)

        hdr = run_checked(
            [str(readelf), "-h", "-A", str(final_elf)], cwd=repo, env=env
        ).stdout
        if "EXEC (Executable file)" not in hdr:
            raise RuntimeError(f"User binary {name} is not ET_EXEC:\n{hdr}")
        if "double-float ABI" not in hdr:
            raise RuntimeError(f"User binary {name} is not double-float ABI:\n{hdr}")
        m_arch = re.search(r'Tag_RISCV_arch:\s+"([^"]+)"', hdr)
        arch_str = m_arch.group(1) if m_arch else ""
        for req in ("f2p2", "d2p2", "zba1p0", "zbb1p0", "zbs1p0", "zicond1p0"):
            if req not in arch_str:
                raise RuntimeError(f"User binary {name} missing {req} in {arch_str}")

        results[name] = {
            "path": str(final_elf.relative_to(repo)),
            "bytes": final_elf.stat().st_size,
            "sha256": sha256_file(final_elf),
            "arch": arch_str,
        }
    return results


def audit_m1_kernel_elf(
    elf: Path, objdump: Path, readelf: Path, expected_entry: int, env: dict[str, str]
) -> dict[str, Any]:
    """Audit M1 kernel ELF: soft-float ABI, clean Tag_RISCV_arch, and 0 FP insns outside fp_ctx_save/fp_ctx_restore."""
    hdr = run_checked(
        [str(readelf), "-h", "-A", str(elf)], cwd=elf.parent, env=env
    ).stdout

    m_entry = re.search(r"Entry point address:\s+0x([0-9a-fA-F]+)", hdr)
    if not m_entry:
        raise RuntimeError("Could not parse ELF entry point")
    entry_addr = int(m_entry.group(1), 16)
    if entry_addr != expected_entry:
        raise RuntimeError(
            f"ELF entry mismatch: got {entry_addr:#x}, expected {expected_entry:#x}"
        )

    if "soft-float ABI" not in hdr:
        raise RuntimeError(f"Kernel ELF is NOT soft-float ABI:\n{hdr}")

    m_arch = re.search(r'Tag_RISCV_arch:\s+"([^"]+)"', hdr)
    arch_str = m_arch.group(1) if m_arch else ""
    if any(
        ext in arch_str.split("_")
        for ext in ("f2p2", "d2p2", "f2p0", "d2p0", "zcf1p0", "zcd1p0")
    ):
        raise RuntimeError(
            f"Kernel ELF Tag_RISCV_arch advertises FP extension: {arch_str}"
        )

    disasm = run_checked([str(objdump), "-d", str(elf)], cwd=elf.parent, env=env).stdout
    total_insns = 0
    current_sym = "<unknown>"
    disallowed_fp_hits: list[str] = []
    allowed_fp_counts: dict[str, int] = {sym: 0 for sym in ALLOWED_FP_SYMBOLS}

    for line in disasm.splitlines():
        msym = SYMBOL_HDR_RE.match(line)
        if msym:
            current_sym = msym.group(1)
            continue
        m = DISASM_LINE_RE.match(line)
        if not m:
            continue
        total_insns += 1
        mnem = m.group(1).lower()
        ops = (m.group(2) or "").lower()
        is_fp = (mnem in FP_MNEMONICS) or (
            mnem.startswith("csr") and bool(FP_CSR_RE.search(ops))
        )
        if not is_fp:
            continue

        if current_sym in ALLOWED_FP_SYMBOLS:
            if mnem not in ALLOWED_FP_MNEMONICS_IN_CTX:
                disallowed_fp_hits.append(
                    f"[{current_sym}] unexpected FP insn: {line.strip()}"
                )
            else:
                allowed_fp_counts[current_sym] += 1
        else:
            disallowed_fp_hits.append(f"[{current_sym}] {line.strip()}")

    if total_insns == 0:
        raise RuntimeError("Disassembly yielded 0 instructions")
    if disallowed_fp_hits:
        sample = "\n".join(disallowed_fp_hits[:25])
        raise RuntimeError(
            f"Found {len(disallowed_fp_hits)} disallowed FP instruction(s) outside "
            f"{sorted(ALLOWED_FP_SYMBOLS)}:\n{sample}"
        )
    for sym, cnt in allowed_fp_counts.items():
        if cnt != 33:
            raise RuntimeError(
                f"Expected 33 FP insns (32 fsd/fld + 1 fcsr) in {sym}, found {cnt}"
            )

    return {
        "entry_point": f"{entry_addr:#x}",
        "arch": arch_str,
        "soft_float_abi": True,
        "total_instructions": total_insns,
        "fp_instructions_outside_ctx": 0,
        "fp_ctx_symbol_counts": allowed_fp_counts,
    }


class SerialSession:
    """Interactive QEMU stdin/stdout session with strict prompt synchronization & timeouts."""

    def __init__(self, proc: subprocess.Popen[bytes], timeout: float) -> None:
        self.proc = proc
        self.timeout = timeout
        self.transcript = bytearray()
        self.cursor = 0
        assert self.proc.stdout is not None and self.proc.stdin is not None
        os.set_blocking(self.proc.stdout.fileno(), False)

    def _read_more(self, deadline: float) -> bool:
        assert self.proc.stdout is not None
        rem = deadline - time.monotonic()
        if rem <= 0:
            return False
        rlist, _, _ = select.select([self.proc.stdout], [], [], min(rem, 0.25))
        if not rlist:
            return self.proc.poll() is None
        chunk = os.read(self.proc.stdout.fileno(), 4096)
        if not chunk:
            return False
        self.transcript.extend(chunk)
        return True

    def text(self) -> str:
        return self.transcript.decode("utf-8", "replace").replace("\r\n", "\n")

    def expect(self, needle: str, timeout: float | None = None) -> str:
        deadline = time.monotonic() + (timeout or self.timeout)
        while True:
            cur = self.text()
            idx = cur.find(needle, self.cursor)
            if idx != -1:
                segment = cur[self.cursor : idx + len(needle)]
                self.cursor = idx + len(needle)
                return segment
            for bad in ("[M-PANIC]", "[S-PANIC]"):
                if bad in cur[self.cursor :]:
                    raise RuntimeError(
                        f"Kernel panic {bad!r} detected!\n--- serial ---\n{cur}"
                    )
            if not self._read_more(deadline):
                if time.monotonic() >= deadline:
                    raise RuntimeError(
                        f"Timed out waiting for {needle!r}\n--- serial so far ---\n{self.text()}"
                    )
                if self.proc.poll() is not None:
                    # Drain any remaining buffered bytes
                    cur = self.text()
                    idx = cur.find(needle, self.cursor)
                    if idx != -1:
                        segment = cur[self.cursor : idx + len(needle)]
                        self.cursor = idx + len(needle)
                        return segment
                    raise RuntimeError(
                        f"QEMU exited prematurely (rc={self.proc.returncode}) while waiting for {needle!r}\n"
                        f"--- serial ---\n{cur}"
                    )

    def run_cmd(self, cmd: str, timeout: float | None = None) -> str:
        assert self.proc.stdin is not None
        self.proc.stdin.write((cmd + "\n").encode("utf-8"))
        self.proc.stdin.flush()
        return self.expect("ffff> ", timeout=timeout)

    def send_raw(self, cmd: str) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((cmd + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def run_raw(self, data: bytes, timeout: float | None = None) -> str:
        assert self.proc.stdin is not None
        self.proc.stdin.write(data)
        self.proc.stdin.flush()
        return self.expect("ffff> ", timeout=timeout)

    def run_raw_redraw(self, data: bytes, timeout: float | None = None) -> str:
        """Send raw bytes whose edit causes a prompt redraw, then sync at final prompt."""
        assert self.proc.stdin is not None
        self.proc.stdin.write(data)
        self.proc.stdin.flush()
        first = self.expect("ffff> ", timeout=timeout)
        second = self.expect("ffff> ", timeout=timeout)
        return first + second


def assert_contains(output: str, pattern: str, label: str) -> re.Match[str]:
    m = re.search(pattern, output)
    if not m:
        raise RuntimeError(
            f"Assertion failed for '{label}': missing pattern {pattern!r}\n--- output ---\n{output}"
        )
    return m


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build FFFF-OS M1 kernel + user ELFs, audit zero-FP, and run interactive QEMU shell gate."
    )
    parser.add_argument(
        "--profile",
        default="minisys_v1",
        help="Generated BSP profile under build/gen/<profile>",
    )
    parser.add_argument(
        "--timeout", type=float, default=20.0, help="Per-step QEMU timeout in seconds"
    )
    args = parser.parse_args(argv)

    repo = Path(__file__).resolve().parents[1]
    env = build_env(repo)
    gen_dir = repo / "build" / "gen" / args.profile
    os_build_dir = repo / "build" / "os"
    user_out_dir = os_build_dir / "user"
    os_build_dir.mkdir(parents=True, exist_ok=True)

    # 1. Verify single-source-of-truth generated BSP artifacts.
    if (
        not (gen_dir / "bsp_gen.rs").is_file()
        or not (gen_dir / "soc_bsp.json").is_file()
    ):
        run_checked(
            [sys.executable, "-B", "-m", "tools.ffff_build.gen", "--out", str(gen_dir)],
            cwd=repo,
            env=env,
        )
    else:
        run_checked(
            [
                sys.executable,
                "-B",
                "-m",
                "tools.ffff_build.gen",
                "--out",
                str(gen_dir),
                "--check",
            ],
            cwd=repo,
            env=env,
        )

    soc_bsp = json.loads((gen_dir / "soc_bsp.json").read_text(encoding="utf-8"))
    expected_entry = int(soc_bsp["spec"]["cpu"]["reset_vector"])
    env["FFFF_GEN_DIR"] = str(gen_dir)

    rv_bin = repo / "toolchains" / "rv64" / "bin"
    objcopy = rv_bin / "riscv64-buildroot-linux-gnu-objcopy"
    objdump = rv_bin / "riscv64-buildroot-linux-gnu-objdump"
    readelf = rv_bin / "riscv64-buildroot-linux-gnu-readelf"

    # 1b. Generate single-source ABI bindings consumed by user/libffff.rs and the kernel build.
    ensure_abi_dir(repo, env)

    # 2. Build & audit RV64GC+B+Zicond user-space ET_EXEC test ELFs.
    t_user = time.monotonic()
    user_bins = build_user_elfs(repo, env, user_out_dir, objcopy, readelf)
    user_build_sec = round(time.monotonic() - t_user, 3)

    # 3. Build default M1 kernel embedding the user ELFs into RamOverlay `/rw/bin/*`.
    env["FFFF_USER_BINS_DIR"] = str(user_out_dir)
    t_kern = time.monotonic()
    run_checked(
        [
            env["CARGO"],
            "build",
            "--release",
            "--target",
            "riscv64imac-unknown-none-elf",
            "--target-dir",
            str(os_build_dir / "target-m1"),
        ],
        cwd=repo / "os",
        env=env,
    )
    kern_build_sec = round(time.monotonic() - t_kern, 3)

    built_elf = (
        os_build_dir
        / "target-m1"
        / "riscv64imac-unknown-none-elf"
        / "release"
        / "ffff-os"
    )
    elf_out = os_build_dir / "ffff-os-m1.elf"
    bin_out = os_build_dir / "ffff-os-m1.bin"
    shutil.copy2(built_elf, elf_out)
    run_checked(
        [str(objcopy), "-O", "binary", str(elf_out), str(bin_out)], cwd=repo, env=env
    )

    # 4. Audit zero FP instructions outside fp_ctx_save / fp_ctx_restore.
    fp_audit = audit_m1_kernel_elf(elf_out, objdump, readelf, expected_entry, env)

    # 5. Launch QEMU virt and execute the full interactive M1 test suite via Shell.
    qemu = repo / "tools" / "bin" / "qemu-system-riscv64"
    qemu_cmd = [
        str(qemu),
        "-M",
        "virt",
        "-cpu",
        "rv64,zba=true,zbb=true,zbs=true,zicond=true",
        "-m",
        "512M",
        "-bios",
        "none",
        "-nographic",
        "-kernel",
        str(elf_out),
    ]

    t_run = time.monotonic()
    proc = subprocess.Popen(
        qemu_cmd,
        cwd=str(repo),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    sess = SerialSession(proc, timeout=args.timeout)
    checks: dict[str, Any] = {}

    try:
        boot_out = sess.expect("ffff> ")
        assert_contains(
            boot_out,
            r"\[M1\] FFFF-OS kernel_main hart=0 profile=minisys_v1",
            "kernel_main",
        )
        assert_contains(
            boot_out,
            r"\[M1\] bootinfo: platform=QEMU_VIRT ram=0x80000000\+0x20000000 mtime_hz=\d+ uart_irq=10 pmp=enabled",
            "bootinfo",
        )
        m_buddy = assert_contains(
            boot_out,
            r"\[M1\] buddy: ok total_pages=(\d+) reserved=(\d+) free=(\d+) ram_mib=512",
            "buddy",
        )
        assert_contains(boot_out, r"\[M1\] heap: ok slab_classes=7", "heap")
        assert_contains(
            boot_out,
            r"\[M1\] sv39: ok satp=0x8[0-9a-f]{15} leaves=\d+ ad_violations=0",
            "sv39",
        )
        assert_contains(
            boot_out,
            r"\[M1\] timer: ok slice_ms=4 slice_ticks=\d+ uart_irq=10",
            "timer",
        )
        assert_contains(
            boot_out,
            r"\[M1\] vfs: ok mount=/rw backend=RamOverlay embedded_bins=9",
            "vfs",
        )
        assert_contains(boot_out, r"\[M1\] SHELL_READY", "shell_ready")
        checks["boot"] = {
            "total_pages": int(m_buddy.group(1)),
            "reserved_pages": int(m_buddy.group(2)),
            "initial_free_pages": int(m_buddy.group(3)),
        }

        # Shell: help
        out = sess.run_cmd("help")
        assert_contains(out, r"FFFF-OS M1 Shell Commands:", "help")

        # Shell: free (before user ELF runs)
        out = sess.run_cmd("free")
        m_free0 = assert_contains(
            out,
            r"RAM: total=524288 KiB \(131072 pages\).*free=\d+ KiB \((\d+) pages\)",
            "free_before",
        )
        free_before = int(m_free0.group(1))

        # Shell: ls /rw & ls /rw/bin
        out = sess.run_cmd("ls /rw")
        assert_contains(out, r"-\s+\d+\s+README\.txt", "ls_rw_readme")
        assert_contains(out, r"d\s+0\s+bin", "ls_rw_bin_dir")

        out = sess.run_cmd("ls /rw/bin")
        for bname in (
            "hello",
            "fp_race",
            "sync_test",
            "fault_test",
            "proc_test",
            "pipe_test",
            "pseudo_test",
            "vm_test",
            "abi_test",
        ):
            assert_contains(out, rf"-\s+\d+\s+{bname}", f"ls_bin_{bname}")

        # Shell: write / cat / mkdir / mv / rm
        out = sess.run_cmd("write /rw/note.txt hello-ffff-m1-overlay")
        assert_contains(out, r"\[shell\] wrote 22 bytes to /rw/note\.txt", "write_note")
        out = sess.run_cmd("cat /rw/note.txt")
        assert_contains(out, r"hello-ffff-m1-overlay", "cat_note")
        out = sess.run_cmd("mkdir /rw/demo")
        assert_contains(out, r"\[shell\] mkdir '/rw/demo' ok", "mkdir_demo")
        out = sess.run_cmd("mv /rw/note.txt /rw/demo/moved.txt")
        assert_contains(
            out, r"\[shell\] mv '/rw/note\.txt' -> '/rw/demo/moved\.txt' ok", "mv_note"
        )
        out = sess.run_cmd("cat /rw/demo/moved.txt")
        assert_contains(out, r"hello-ffff-m1-overlay", "cat_moved")
        out = sess.run_cmd("rm /rw/demo/moved.txt")
        assert_contains(out, r"\[shell\] rm '/rw/demo/moved\.txt' ok", "rm_moved")
        out = sess.run_cmd("rm /rw/demo")
        assert_contains(out, r"\[shell\] rm '/rw/demo' ok", "rmdir_demo")
        checks["ram_overlay_shell"] = "PASS"

        # User ELF #1: hello (argv + rdtime + RV64GC/Zicond + exit codes)
        out = sess.run_cmd("run /rw/bin/hello alpha beta 123")
        assert_contains(out, r"\[hello\] pid=\d+ tid=\d+ argc=4", "hello_argc")
        assert_contains(out, r"\[hello\] argv\[1\]=alpha", "hello_argv1")
        assert_contains(out, r"\[hello\] argv\[2\]=beta", "hello_argv2")
        assert_contains(out, r"\[hello\] argv\[3\]=123", "hello_argv3")
        assert_contains(
            out,
            r"\[hello\] PASS fp_bits=0x[0-9a-f]+ sel_sum=\d+ rdtime_delta=\d+",
            "hello_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "hello_rc0")

        out = sess.run_cmd("run /rw/bin/hello --code 42")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=42", "hello_rc42")
        checks["elf_hello"] = "PASS"

        # User ELF #2: fp_race (4 concurrent threads under 4 ms preemption, full f0-f31 + frm + fflags)
        out = sess.run_cmd("run /rw/bin/fp_race")
        m_fp = assert_contains(
            out,
            r"\[fp_race\] PASS threads=4 iters=(\d+) elapsed_ms=(\d+) mismatches=0",
            "fp_race_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "fp_race_rc0")
        checks["elf_fp_race"] = {
            "threads": 4,
            "iters": int(m_fp.group(1)),
            "elapsed_ms": int(m_fp.group(2)),
            "mismatches": 0,
        }

        # User ELF #3: sync_test (park/wake, timeout, sleep_until, lazy 16 MiB stack, vm_mmap, VFS syscalls)
        out = sess.run_cmd("run /rw/bin/sync_test")
        m_sync = assert_contains(
            out,
            r"\[sync_test\] PASS park_wake=ok timeout=ok lazy_stack_sum=(\d+) mmap=ok vfs=ok",
            "sync_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "sync_test_rc0")
        checks["elf_sync_test"] = {"lazy_stack_sum": int(m_sync.group(1)), "pass": True}

        # User ELF #3b: VM/accounting integration (anon maps/protect/partial unmap/dontneed,
        # MAP_FILE_SHARED/msync validation, VM_STATS accounting, FD limit admission).
        out = sess.run_cmd("run /rw/bin/vm_test")
        assert_contains(
            out,
            r"\[vm_test\] PASS anon=ok mapfile_shared=ok dontneed=ok msync_err=ok limits=ok",
            "vm_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "vm_test_rc0")
        checks["vm_test"] = "PASS"

        # User ELF #4: process model spawn/wait/kill/fd-actions/inheritance/signal handler
        out = sess.run_cmd("run /rw/bin/proc_test")
        assert_contains(
            out,
            r"\[proc_test\] PASS spawn=ok wait=ok kill=ok signal=ok fds=ok pipe=ok",
            "proc_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "proc_test_rc0")
        checks["proc_test"] = "PASS"

        # User ELF #5: fd/pipe/poll/EINTR
        out = sess.run_cmd("run /rw/bin/pipe_test")
        assert_contains(
            out,
            r"\[pipe_test\] PASS pipe=ok dup=ok fcntl=ok poll=ok eintr=ok",
            "pipe_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "pipe_test_rc0")
        checks["pipe_test"] = "PASS"

        # User ELF #5b: UserPtr boundary audit, ENOSYS rate limit, capabilities, statx defaults.
        out = sess.run_cmd("run /rw/bin/abi_test")
        assert_contains(
            out,
            r"\[abi_test\] PASS userptr=ok enosys=ok statx=ok cap=ok",
            "abi_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "abi_test_rc0")
        enosys_lines = re.findall(r"\[ENOSYS\] nr=4242 pid=\d+ tid=\d+ count=\d+", out)
        if len(enosys_lines) != 8:
            raise RuntimeError(
                f"Expected rate-limited 8 ENOSYS log lines, got {len(enosys_lines)}\n--- output ---\n{out}"
            )
        assert_contains(
            out, r"\[SYSCALL\] further ENOSYS log suppressed", "enosys_suppressed"
        )
        checks["abi_userptr_enosys_cap_statx"] = {
            "enosys_lines": len(enosys_lines),
            "pass": True,
        }

        # Shell spawn redirection + pipeline + background wait/kill
        out = sess.run_cmd(
            "run /rw/bin/proc_test child_write_stdout > /rw/shell_redir.txt"
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "shell_redirect_rc")
        out = sess.run_cmd("cat /rw/shell_redir.txt")
        assert_contains(out, r"SPAWN-REDIR-OK", "shell_redirect_content")
        out = sess.run_cmd("rm /rw/shell_redir.txt")
        assert_contains(
            out, r"\[shell\] rm '/rw/shell_redir\.txt' ok", "shell_redirect_rm"
        )

        out = sess.run_cmd(
            "run /rw/bin/pipe_test shell_producer | run /rw/bin/pipe_test shell_upper"
        )
        assert_contains(out, r"SHELL-PIPE-LINE", "shell_pipeline_output")
        assert_contains(out, r"\[shell\] pipeline exited code=0", "shell_pipeline_rc")

        out = sess.run_cmd("run -b /rw/bin/proc_test child_sleep 40")
        m_bgw = assert_contains(
            out, r"\[shell\] spawned background pid=(\d+)", "shell_bg_wait_spawn"
        )
        bgw_pid = int(m_bgw.group(1))
        out = sess.run_cmd(f"wait {bgw_pid}")
        assert_contains(
            out, rf"\[shell\] wait pid={bgw_pid} code=3", "shell_bg_wait_rc"
        )
        out = sess.run_cmd("run -b /rw/bin/proc_test child_sleep 500")
        m_bgk = assert_contains(
            out, r"\[shell\] spawned background pid=(\d+)", "shell_bg_kill_spawn"
        )
        bgk_pid = int(m_bgk.group(1))
        out = sess.run_cmd(f"kill {bgk_pid}")
        assert_contains(
            out, rf"\[shell\] kill pid={bgk_pid} sig=15 ok", "shell_bg_kill_ok"
        )
        out = sess.run_cmd(f"wait {bgk_pid}")
        assert_contains(
            out, rf"\[shell\] wait pid={bgk_pid} code=-15", "shell_bg_kill_rc"
        )
        checks["shell_spawn_pipe_redirect"] = "PASS"

        # ---- W2B-SHELL-FS: parser-driven shell executor + pseudo FS ----
        # Environment variables: persistent assignment, expansion, quoting, prefix override.
        out = sess.run_cmd("FOO=persist-1")
        out = sess.run_cmd("echo pre-$FOO-${FOO}-post")
        assert_contains(out, r"pre-persist-1-persist-1-post", "shell_env_expand")
        out = sess.run_cmd("export QUOTED=value2")
        out = sess.run_cmd("echo \"$QUOTED\" '$QUOTED' > /rw/qtest.txt")
        out = sess.run_cmd("cat /rw/qtest.txt")
        assert_contains(out, r"value2 \$QUOTED", "shell_quote_expansion")
        out = sess.run_cmd("FOO=bar run /rw/bin/pseudo_test envcheck")
        assert_contains(out, r"\[pseudo_test\] PASS env=bar", "shell_prefix_env_child")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "shell_prefix_env_rc")
        out = sess.run_cmd("echo after[$FOO]")
        assert_contains(out, r"after\[persist-1\]", "shell_prefix_env_not_persistent")
        out = sess.run_cmd("unset FOO; echo unset[$FOO]")
        assert_contains(out, r"unset\[\]", "shell_unset_env")
        checks["shell_env"] = "PASS"

        # cd/pwd + cwd-relative path resolution with VFS directory validation.
        out = sess.run_cmd("pwd")
        assert_contains(out, r"\n/rw\n", "shell_pwd_initial")
        out = sess.run_cmd("mkdir /rw/sub")
        assert_contains(out, r"\[shell\] mkdir '/rw/sub' ok", "shell_cd_mkdir")
        out = sess.run_cmd("cd /rw/sub")
        out = sess.run_cmd("pwd")
        assert_contains(out, r"\n/rw/sub\n", "shell_pwd_after_cd")
        out = sess.run_cmd("write rel.txt cwd-relative")
        assert_contains(
            out,
            r"\[shell\] wrote 13 bytes to /rw/sub/rel\.txt",
            "shell_cwd_relative_write",
        )
        out = sess.run_cmd("cat rel.txt")
        assert_contains(out, r"cwd-relative", "shell_cwd_relative_cat")
        out = sess.run_cmd("cd ..")
        out = sess.run_cmd("pwd")
        assert_contains(out, r"\n/rw\n", "shell_cd_dotdot")
        out = sess.run_cmd("cd /")
        out = sess.run_cmd("pwd")
        assert_contains(out, r"\n/rw\n", "shell_cd_root_alias")
        out = sess.run_cmd("cd /rw/does-not-exist")
        assert_contains(
            out,
            r"\[shell\] cd '/rw/does-not-exist' failed: errno=-2",
            "shell_cd_missing_dir",
        )
        out = sess.run_cmd("pwd")
        assert_contains(out, r"\n/rw\n", "shell_cd_failure_keeps_cwd")
        checks["shell_cd_pwd"] = "PASS"

        # Redirections (<, >, >>, 2>, 2>>), sequence, && / || short-circuit.
        out = sess.run_cmd(
            "echo redir-one > /rw/rfile.txt; echo redir-two >> /rw/rfile.txt; cat < /rw/rfile.txt"
        )
        assert_contains(out, r"redir-one", "shell_redirect_out")
        assert_contains(out, r"redir-two", "shell_redirect_append")
        out = sess.run_cmd("cat /rw/rfile.txt")
        assert_contains(out, r"redir-one\nredir-two", "shell_redirect_persist")
        out = sess.run_cmd("ls /rw/no-such-entry 2> /rw/err.txt; cat /rw/err.txt")
        assert_contains(
            out,
            r"\[shell\] ls '/rw/no-such-entry' failed: errno=-2",
            "shell_redirect_stderr",
        )
        out = sess.run_cmd("ls /rw/no-such-entry-2 2>> /rw/err.txt; cat /rw/err.txt")
        assert_contains(
            out, r"/rw/no-such-entry' failed", "shell_redirect_stderr_append_1"
        )
        assert_contains(
            out, r"/rw/no-such-entry-2' failed", "shell_redirect_stderr_append_2"
        )
        out = sess.run_cmd(
            "true && echo and-ok > /rw/and.txt; false && echo and-bad > /rw/andbad.txt; "
            "false || echo or-ok > /rw/or.txt; true || echo or-bad > /rw/orbad.txt"
        )
        out = sess.run_cmd("cat /rw/and.txt")
        assert_contains(out, r"and-ok", "shell_and_true")
        out = sess.run_cmd("cat /rw/andbad.txt")
        assert_contains(
            out,
            r"\[shell\] cat '/rw/andbad\.txt' failed: errno=-2",
            "shell_and_short_circuit",
        )
        out = sess.run_cmd("cat /rw/or.txt")
        assert_contains(out, r"or-ok", "shell_or_false")
        out = sess.run_cmd("cat /rw/orbad.txt")
        assert_contains(
            out,
            r"\[shell\] cat '/rw/orbad\.txt' failed: errno=-2",
            "shell_or_short_circuit",
        )
        checks["shell_redirect_control"] = "PASS"

        # Multi-stage pipeline and new `&` background + wait/kill.
        out = sess.run_cmd(
            "run /rw/bin/pipe_test shell_producer | run /rw/bin/pipe_test shell_upper | "
            "run /rw/bin/pipe_test shell_upper"
        )
        assert_contains(out, r"SHELL-PIPE-LINE", "shell_pipeline_multi_output")
        assert_contains(
            out, r"\[shell\] pipeline exited code=0", "shell_pipeline_multi_rc"
        )
        out = sess.run_cmd("run /rw/bin/proc_test child_sleep 40 &")
        m_bgamp = assert_contains(
            out,
            r"\[shell\] spawned background pid=(\d+) path=/rw/bin/proc_test",
            "shell_bg_amp_spawn",
        )
        bgamp_pid = int(m_bgamp.group(1))
        out = sess.run_cmd(f"wait {bgamp_pid}")
        assert_contains(
            out, rf"\[shell\] wait pid={bgamp_pid} code=3", "shell_bg_amp_wait"
        )
        out = sess.run_cmd("run /rw/bin/proc_test child_sleep 500 &")
        m_bgamp2 = assert_contains(
            out,
            r"\[shell\] spawned background pid=(\d+) path=/rw/bin/proc_test",
            "shell_bg_amp_spawn2",
        )
        bgamp_pid2 = int(m_bgamp2.group(1))
        out = sess.run_cmd(f"kill {bgamp_pid2}")
        assert_contains(
            out, rf"\[shell\] kill pid={bgamp_pid2} sig=15 ok", "shell_bg_amp_kill"
        )
        out = sess.run_cmd(f"wait {bgamp_pid2}")
        assert_contains(
            out,
            rf"\[shell\] wait pid={bgamp_pid2} code=-15",
            "shell_bg_amp_wait_killed",
        )
        checks["shell_pipeline_bg"] = "PASS"

        # Basic script execution via source.
        sess.run_cmd("echo 'echo script-line-a' > /rw/script.sh")
        sess.run_cmd("echo 'SCRIPTVAR=sv' >> /rw/script.sh")
        sess.run_cmd("echo 'echo script-$SCRIPTVAR' >> /rw/script.sh")
        out = sess.run_cmd("source /rw/script.sh")
        assert_contains(out, r"script-line-a", "shell_source_line1")
        assert_contains(out, r"script-sv", "shell_source_line3")
        out = sess.run_cmd("echo post-$SCRIPTVAR")
        assert_contains(out, r"post-sv", "shell_source_persists_env")
        checks["shell_source"] = "PASS"

        # Minimal pseudo FS: /dev and /proc/self.
        out = sess.run_cmd("ls /dev")
        assert_contains(out, r"-\s+0\s+null", "shell_dev_null")
        assert_contains(out, r"-\s+0\s+zero", "shell_dev_zero")
        assert_contains(out, r"-\s+0\s+console", "shell_dev_console")
        out = sess.run_cmd("cat /dev/null")
        assert_contains(out, r"cat /dev/null\n\nffff> ", "shell_cat_dev_null")
        out = sess.run_cmd("cat /proc/self/status")
        assert_contains(out, r"Name:\tshell", "shell_proc_status_name")
        assert_contains(out, r"Pid:\t0", "shell_proc_status_pid")
        assert_contains(out, r"FDs:\t3", "shell_proc_status_fds")
        out = sess.run_cmd("ls /proc/self")
        assert_contains(out, r"-\s+\d+\s+status", "shell_proc_self_status")
        assert_contains(out, r"-\s+\d+\s+cmdline", "shell_proc_self_cmdline")
        assert_contains(out, r"d\s+0\s+fd", "shell_proc_self_fd")
        out = sess.run_cmd("ls /proc/self/fd")
        assert_contains(out, r"-\s+0\s+0", "shell_proc_fd_0")
        assert_contains(out, r"-\s+0\s+1", "shell_proc_fd_1")
        assert_contains(out, r"-\s+0\s+2", "shell_proc_fd_2")
        out = sess.run_cmd("run /rw/bin/pseudo_test")
        assert_contains(
            out,
            r"\[pseudo_test\] PASS dev=ok proc=ok fdlist=ok reject=ok",
            "shell_pseudo_test_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "shell_pseudo_test_rc")
        checks["pseudo_fs"] = "PASS"

        # History listing, up-arrow recall and Tab completion (command + path).
        out = sess.run_cmd("history")
        assert_contains(out, r"source /rw/script\.sh", "shell_history_lists_source")
        out = sess.run_cmd("echo recall-marker")
        assert_contains(out, r"recall-marker", "shell_recall_prime")
        out = sess.run_raw_redraw(b"\x1b[A\n")
        assert_contains(out, r"ffff> echo recall-marker", "shell_history_up_arrow")
        assert_contains(out, r"recall-marker", "shell_history_executed")
        out = sess.run_raw_redraw(b"pw\t\n")
        assert_contains(out, r"ffff> pwd", "shell_tab_command_complete")
        assert_contains(out, r"\n/rw\n", "shell_tab_command_pwd")
        sess.run_cmd("mkdir /rw/sub2")
        sess.run_cmd("write /rw/sub2/comp.txt completion-hit")
        out = sess.run_raw_redraw(b"cat /rw/sub2/co\t\n")
        assert_contains(out, r"ffff> cat /rw/sub2/comp\.txt", "shell_tab_path_complete")
        assert_contains(out, r"completion-hit", "shell_tab_path_content")
        checks["shell_history_completion"] = "PASS"

        # Cleanup shell/FS test files and directories.
        for f in [
            "/rw/qtest.txt",
            "/rw/sub/rel.txt",
            "/rw/sub2/comp.txt",
            "/rw/script.sh",
            "/rw/rfile.txt",
            "/rw/err.txt",
            "/rw/and.txt",
            "/rw/or.txt",
        ]:
            sess.run_cmd(f"rm {f}")
        sess.run_cmd("rm /rw/sub")
        sess.run_cmd("rm /rw/sub2")

        # User ELF #6: Fault isolation suite (LPF, SPF, Guard Page, M->S Illegal Insn, M->S Misaligned AMO)
        fault_cases = [
            ("lpf", r"\[FAULT\] pid=\d+ tid=\d+ scause=13 .* \(killed\)", -141),
            ("spf", r"\[FAULT\] pid=\d+ tid=\d+ scause=15 .* \(killed\)", -143),
            ("guard", r"\[FAULT\] pid=\d+ tid=\d+ scause=15 .* \(killed\)", -143),
            (
                "illegal",
                r"\[FAULT\] pid=\d+ tid=\d+ scause=2 .* m_inject=1 \(killed\)",
                -130,
            ),
        ]
        fault_diag = []
        for idx, (mode, fault_pat, expected_code) in enumerate(fault_cases):
            out = sess.run_cmd(f"run /rw/bin/fault_test {mode}")
            assert_contains(out, fault_pat, f"fault_{mode}")
            kind = "full" if idx < 2 else "summary"
            assert_contains(
                out,
                rf"\[FAULT\] pid=\d+ tid=\d+ scause=\d+ sepc=0x[0-9a-f]+ stval=0x[0-9a-f]+ "
                rf"reason=\S+ m_inject=\d+ \(killed\) minidump={kind} seq=\d+ .+",
                f"fault_{mode}_diag",
            )
            assert_contains(
                out,
                rf"\[shell\] pid=\d+ exited code={expected_code}\b",
                f"fault_{mode}_rc",
            )
            fault_diag.append({"mode": mode, "minidump": kind})
        checks["fault_isolation"] = [c[0] for c in fault_cases]
        checks["fault_diagnostics"] = fault_diag

        # Misaligned U-mode AMO must be emulated in M-mode (QEMU traps misaligned AMO).
        out = sess.run_cmd("run /rw/bin/fault_test misaligned")
        assert_contains(
            out,
            r"\[fault_test\] misaligned emulation ok old=0x1122334455667788 new=0x1122334455667789",
            "misaligned_emulated",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0\b", "misaligned_rc0")
        checks["misaligned_emulated"] = True

        # Invalid ELF rejection (shell survives)
        out = sess.run_cmd("run /rw/README.txt")
        assert_contains(
            out,
            r"\[shell\] run '/rw/README\.txt' failed: errno=-8",
            "invalid_elf_reject",
        )
        checks["invalid_elf_rejected"] = True

        # Background process + ps + stop
        out = sess.run_cmd("run -b /rw/bin/fault_test spin")
        m_bg = assert_contains(
            out, r"\[shell\] spawned background pid=(\d+)", "bg_spawn"
        )
        bg_pid = int(m_bg.group(1))
        out = sess.run_cmd("ps")
        assert_contains(out, r"0\s+0\s+kern\s+\w+\s+idle", "ps_idle")
        assert_contains(out, r"0\s+1\s+kern\s+\w+\s+shell", "ps_shell")
        assert_contains(out, rf"{bg_pid}\s+\d+\s+user\s+\w+\s+fault_test", "ps_bg")
        out = sess.run_cmd("stop")
        assert_contains(out, rf"\[shell\] stopped pid={bg_pid} code=-15", "stop_bg")
        checks["bg_ps_stop"] = {"stopped_pid": bg_pid, "pass": True}

        # Post-fault recovery + free frame reclamation + preemption count verification
        out = sess.run_cmd("run /rw/bin/hello post_fault_recovery")
        assert_contains(out, r"\[hello\] PASS", "post_fault_hello")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "post_fault_rc0")

        out = sess.run_cmd("free")
        m_free1 = assert_contains(
            out,
            r"RAM: total=524288 KiB \(131072 pages\).*free=\d+ KiB \((\d+) pages\)",
            "free_after",
        )
        m_heap1 = assert_contains(
            out,
            r"HEAP: live_allocs=\d+ live_bytes=\d+ slab_pages=(\d+) large_pages=(\d+) switches=(\d+) preempt=(\d+)",
            "heap_after",
        )
        free_after = int(m_free1.group(1))
        total_switches = int(m_heap1.group(3))
        preempt_switches = int(m_heap1.group(4))
        if preempt_switches < 2:
            raise RuntimeError(
                f"Expected >= 2 hardware 4ms preemptive switches, got {preempt_switches}"
            )
        page_delta = free_before - free_after
        if page_delta > 32:
            raise RuntimeError(
                f"Physical frame leak detected: free_before={free_before}, free_after={free_after} (delta={page_delta} pages)"
            )
        checks["memory_reclamation"] = {
            "free_pages_before": free_before,
            "free_pages_after": free_after,
            "page_delta": page_delta,
            "total_switches": total_switches,
            "preempt_switches": preempt_switches,
        }

        # Clean shutdown
        sess.send_raw("shutdown")
        sess.expect("[M1] SHUTDOWN_OK")
        proc.wait(timeout=args.timeout)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        (os_build_dir / "m1_serial.log").write_text(sess.text(), encoding="utf-8")

    run_sec = round(time.monotonic() - t_run, 3)
    serial_clean = sess.text()
    (os_build_dir / "m1_serial.log").write_text(serial_clean, encoding="utf-8")

    if proc.returncode != 0:
        print(
            f"FAIL: QEMU exited with rc={proc.returncode}\n--- serial ---\n{serial_clean}",
            file=sys.stderr,
        )
        return 1

    report = {
        "gate": "m1",
        "pass": True,
        "profile": args.profile,
        "spec_sha256": soc_bsp["_generated"]["sha256"],
        "user_build_seconds": user_build_sec,
        "kernel_build_seconds": kern_build_sec,
        "qemu_seconds": run_sec,
        "qemu_exit_code": proc.returncode,
        "artifacts": {
            "elf": str(elf_out.relative_to(repo)),
            "elf_bytes": elf_out.stat().st_size,
            "elf_sha256": sha256_file(elf_out),
            "bin": str(bin_out.relative_to(repo)),
            "bin_bytes": bin_out.stat().st_size,
            "bin_sha256": sha256_file(bin_out),
            "user_elfs": user_bins,
        },
        "kernel_audit": fp_audit,
        "checks": checks,
    }
    report_path = os_build_dir / "m1_gate.report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    print(
        f"PASS: M1 gate succeeded in {run_sec}s (user {user_build_sec}s, kernel {kern_build_sec}s) | "
        f"kernel={fp_audit['total_instructions']} insns, 0 disallowed FP "
        f"(fp_ctx_save={fp_audit['fp_ctx_symbol_counts']['fp_ctx_save']}, "
        f"fp_ctx_restore={fp_audit['fp_ctx_symbol_counts']['fp_ctx_restore']}) | "
        f"preempt={checks['memory_reclamation']['preempt_switches']} | "
        f"frame_delta={checks['memory_reclamation']['page_delta']} pages | "
        f"bin={bin_out.stat().st_size} B | report={report_path.relative_to(repo)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
