#!/usr/bin/env python3
"""Automated M0 bare-metal boot, zero-FP audit, and QEMU virt gate."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

# Complete set of RV32/RV64 F/D and compressed C-F/C-D instruction mnemonics & FP CSRs.
FP_MNEMONICS = {
    # Loads / stores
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
    # Single-precision arithmetic / compare / convert / move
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
    # Double-precision arithmetic / compare / convert / move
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
    # FP CSR pseudoinstructions
    "frcsr",
    "fscsr",
    "frrm",
    "fsrm",
    "fsrmi",
    "frflags",
    "fsflags",
    "fsflagsi",
}

FP_CSR_RE = re.compile(r"\b(fcsr|frm|fflags)\b")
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


def audit_kernel_elf(
    elf: Path, objdump: Path, readelf: Path, expected_entry: int, env: dict[str, str]
) -> dict[str, Any]:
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
    fp_hits: list[str] = []
    for line in disasm.splitlines():
        m = DISASM_LINE_RE.match(line)
        if not m:
            continue
        total_insns += 1
        mnem = m.group(1).lower()
        ops = (m.group(2) or "").lower()
        if mnem in FP_MNEMONICS:
            fp_hits.append(line.strip())
        elif mnem.startswith("csr") and FP_CSR_RE.search(ops):
            fp_hits.append(line.strip())

    if total_insns == 0:
        raise RuntimeError("Disassembly yielded 0 instructions")
    if fp_hits:
        sample = "\n".join(fp_hits[:20])
        raise RuntimeError(
            f"Found {len(fp_hits)} hardware FP instruction(s) in kernel ELF:\n{sample}"
        )

    return {
        "entry_point": f"{entry_addr:#x}",
        "arch": arch_str,
        "soft_float_abi": True,
        "total_instructions": total_insns,
        "fp_instructions": 0,
    }


def verify_gc_target(repo: Path, env: dict[str, str], readelf: Path) -> dict[str, Any]:
    """Smoke-compile a tiny no_std U-mode binary for riscv64gc-unknown-none-elf + B + Zicond."""
    with tempfile.TemporaryDirectory(
        prefix="ffff_gc_smoke_", dir=str(repo / "build" / "os")
    ) as tmp:
        tmp_dir = Path(tmp)
        src = tmp_dir / "smoke.rs"
        out = tmp_dir / "smoke.elf"
        src.write_text(
            "#![no_std]\n#![no_main]\n"
            "#[panic_handler]\nfn panic(_: &core::panic::PanicInfo) -> ! { loop {} }\n"
            '#[no_mangle]\npub extern "C" fn _start(a: f64, b: f64, c: u64) -> f64 {\n'
            "    (if c != 0 { a + b } else { a * b }) + (c.count_ones() as f64)\n"
            "}\n",
            encoding="utf-8",
        )
        run_checked(
            [
                env["RUSTC"],
                "--edition",
                "2021",
                "--crate-type",
                "bin",
                "--target",
                "riscv64gc-unknown-none-elf",
                "-C",
                "opt-level=2",
                "-C",
                "target-feature=+zba,+zbb,+zbs,+zicond",
                "-C",
                "link-arg=-e_start",
                "-C",
                "panic=abort",
                str(src),
                "-o",
                str(out),
            ],
            cwd=repo,
            env=env,
        )
        hdr = run_checked(
            [str(readelf), "-h", "-A", str(out)], cwd=repo, env=env
        ).stdout
        m_arch = re.search(r'Tag_RISCV_arch:\s+"([^"]+)"', hdr)
        arch_str = m_arch.group(1) if m_arch else ""
        if "double-float ABI" not in hdr:
            raise RuntimeError(
                f"riscv64gc smoke binary missing double-float ABI:\n{hdr}"
            )
        for required in ("f2p2", "d2p2", "zba1p0", "zbb1p0", "zbs1p0", "zicond1p0"):
            if required not in arch_str:
                raise RuntimeError(
                    f"riscv64gc smoke binary missing {required} in {arch_str}"
                )
        return {"target": "riscv64gc-unknown-none-elf", "arch": arch_str, "pass": True}


def assert_serial_markers(serial_text: str) -> dict[str, Any]:
    for bad in ("[M-PANIC]", "[S-PANIC]", "[M0] FAIL"):
        if bad in serial_text:
            raise RuntimeError(f"Failure marker {bad!r} found in serial output")

    required_patterns = [
        (
            "kernel_main",
            r"\[M0\] FFFF-OS kernel_main hart=0 profile=minisys_v1 m_ctx_pa=0x[0-9a-f]+",
        ),
        (
            "bootinfo",
            r"\[M0\] bootinfo: platform=QEMU_VIRT ram=0x80000000\+0x20000000 mtime_hz=\d+ uart_irq=10 pmp=enabled",
        ),
        (
            "sv39",
            r"\[M0\] sv39: ok satp=0x8[0-9a-f]{15} leaves=(\d+) ad_violations=0 high_half=0xffffffff80000000 phys_map=0xffffffc000000000",
        ),
        ("mcall_putchar", r"\[M0\] mcall_putchar: ok"),
        ("plic", r"\[M0\] plic: ok uart_irq=10 prio=1 threshold=0"),
        ("timer", r"\[M0\] timer: ok ticks=(\d+) period_ticks=\d+ mono_errs=0"),
        (
            "umode_rdtime_ecall",
            r"\[M0\] umode_rdtime_ecall: ok scause=8 t0=\d+ t1=\d+ delta=(\d+)",
        ),
        (
            "umode_page_fault",
            r"\[M0\] umode_page_fault: ok lpf_stval=0x420000 spf_stval=0x400000",
        ),
        (
            "umode_illegal_insn",
            r"\[M0\] umode_illegal_insn: ok scause=2 sepc=0x[0-9a-f]+ m_inject=1",
        ),
        (
            "umode_misaligned",
            r"\[M0\] umode_misaligned: ok emulated old=0x1122334455667788 new=0x1122334455667789 m_inject=1",
        ),
        (
            "recovery",
            r"\[M0\] recovery: ok result=0x486e total_ticks=(\d+) total_m_inject=1",
        ),
        ("all_pass", r"\[M0\] ALL_PASS"),
    ]

    matched: dict[str, Any] = {}
    cursor = 0
    for name, pat in required_patterns:
        m = re.search(pat, serial_text[cursor:])
        if not m:
            raise RuntimeError(
                f"Missing or out-of-order marker '{name}' (pattern: {pat})"
            )
        cursor += m.end()
        matched[name] = m.group(0)
        if name == "timer":
            ticks = int(m.group(1))
            if ticks < 5:
                raise RuntimeError(f"Expected >= 5 timer ticks, got {ticks}")
        elif name == "umode_rdtime_ecall":
            delta = int(m.group(1))
            if delta <= 0:
                raise RuntimeError(
                    f"Expected positive U-mode rdtime delta, got {delta}"
                )

    return matched


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build FFFF-OS M0 kernel, audit zero-FP, and run QEMU virt gate."
    )
    parser.add_argument(
        "--profile",
        default="minisys_v1",
        help="Generated BSP profile under build/gen/<profile>",
    )
    parser.add_argument(
        "--timeout", type=float, default=15.0, help="QEMU execution timeout in seconds"
    )
    parser.add_argument(
        "--skip-gc-check",
        action="store_true",
        help="Skip riscv64gc-unknown-none-elf smoke check",
    )
    args = parser.parse_args(argv)

    repo = Path(__file__).resolve().parents[1]
    env = build_env(repo)
    gen_dir = repo / "build" / "gen" / args.profile
    os_build_dir = repo / "build" / "os"
    os_build_dir.mkdir(parents=True, exist_ok=True)

    # 1. Verify single-source-of-truth generated artifacts exist and have no drift.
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

    # 2. Build M+S kernel with riscv64imac-unknown-none-elf + -C code-model=medium.
    t0 = time.monotonic()
    run_checked(
        [
            env["CARGO"],
            "build",
            "--release",
            "--features",
            "m0-selftest",
            "--target",
            "riscv64imac-unknown-none-elf",
            "--target-dir",
            str(os_build_dir / "target-m0"),
        ],
        cwd=repo / "os",
        env=env,
    )
    build_sec = round(time.monotonic() - t0, 3)

    built_elf = (
        os_build_dir
        / "target-m0"
        / "riscv64imac-unknown-none-elf"
        / "release"
        / "ffff-os"
    )
    elf_out = os_build_dir / "ffff-os.elf"
    bin_out = os_build_dir / "ffff-os.bin"
    shutil.copy2(built_elf, elf_out)

    rv_bin = repo / "toolchains" / "rv64" / "bin"
    objcopy = rv_bin / "riscv64-buildroot-linux-gnu-objcopy"
    objdump = rv_bin / "riscv64-buildroot-linux-gnu-objdump"
    readelf = rv_bin / "riscv64-buildroot-linux-gnu-readelf"

    run_checked(
        [str(objcopy), "-O", "binary", str(elf_out), str(bin_out)], cwd=repo, env=env
    )

    # 3. Audit zero hardware FP instructions and ELF ABI/entry invariants.
    fp_audit = audit_kernel_elf(elf_out, objdump, readelf, expected_entry, env)

    # 4. Smoke-verify riscv64gc-unknown-none-elf target for U-mode / AOT runtime.
    gc_audit = None if args.skip_gc_check else verify_gc_target(repo, env, readelf)

    # 5. Boot kernel on QEMU virt (-bios none) and verify all M0 markers + rc == 0.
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
    t1 = time.monotonic()
    try:
        qproc = subprocess.run(
            qemu_cmd,
            cwd=str(repo),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=args.timeout,
        )
    except subprocess.TimeoutExpired as exc:
        partial = (
            (exc.stdout or "")
            if isinstance(exc.stdout, str)
            else (exc.stdout or b"").decode("utf-8", "replace")
        )
        (os_build_dir / "m0_serial.log").write_text(partial, encoding="utf-8")
        print(
            f"FAIL: QEMU timed out after {args.timeout}s\n--- serial ---\n{partial}",
            file=sys.stderr,
        )
        return 1
    run_sec = round(time.monotonic() - t1, 3)

    serial_clean = qproc.stdout.replace("\r\n", "\n")
    (os_build_dir / "m0_serial.log").write_text(serial_clean, encoding="utf-8")

    if qproc.returncode != 0:
        print(
            f"FAIL: QEMU exited with rc={qproc.returncode}\n"
            f"--- serial ---\n{serial_clean}\n--- stderr ---\n{qproc.stderr}",
            file=sys.stderr,
        )
        return 1

    try:
        matched = assert_serial_markers(serial_clean)
    except RuntimeError as exc:
        print(f"FAIL: {exc}\n--- serial ---\n{serial_clean}", file=sys.stderr)
        return 1

    report = {
        "gate": "m0",
        "pass": True,
        "profile": args.profile,
        "spec_sha256": soc_bsp["_generated"]["sha256"],
        "build_seconds": build_sec,
        "qemu_seconds": run_sec,
        "qemu_exit_code": qproc.returncode,
        "artifacts": {
            "elf": str(elf_out.relative_to(repo)),
            "elf_bytes": elf_out.stat().st_size,
            "elf_sha256": sha256_file(elf_out),
            "bin": str(bin_out.relative_to(repo)),
            "bin_bytes": bin_out.stat().st_size,
            "bin_sha256": sha256_file(bin_out),
        },
        "kernel_audit": fp_audit,
        "gc_target_audit": gc_audit,
        "markers": matched,
    }
    report_path = os_build_dir / "m0_gate.report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    print(serial_clean, end="")
    print(
        f"PASS: M0 gate succeeded in {run_sec}s (build {build_sec}s) | "
        f"kernel={fp_audit['total_instructions']} insns, 0 FP | "
        f"bin={bin_out.stat().st_size} B | report={report_path.relative_to(repo)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
