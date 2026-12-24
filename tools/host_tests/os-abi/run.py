#!/usr/bin/env python3
"""Compile and run the offline host UserPtr tests with the repository toolchain."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]


def find_rustc() -> str:
    candidates = [
        os.environ.get("RUSTC"),
        str(REPO / "toolchains/rust/bin/rustc"),
        shutil.which("rustc"),
    ]
    for candidate in candidates:
        if candidate and Path(candidate).is_file():
            return candidate
    raise SystemExit(
        "error: rustc not found; run `source tools/env.sh` or `make gen` first"
    )


def main() -> int:
    rustc = find_rustc()
    src = REPO / "tools/host_tests/os-abi/src/lib.rs"
    out_dir = Path(tempfile.gettempdir()) / "opencode" / "os-abi-host-tests"
    out_dir.mkdir(parents=True, exist_ok=True)
    abi_dir = out_dir / "abi_gen"
    abi_cmd = [
        sys.executable,
        "-B",
        str(REPO / "tools/abi_gen.py"),
        "--out",
        str(abi_dir),
    ]
    print("+ " + " ".join(abi_cmd))
    rc = subprocess.run(abi_cmd, cwd=str(REPO)).returncode
    if rc != 0:
        return rc
    env = os.environ.copy()
    # `os/src/errno.rs` includes the generated kernel ABI from OUT_DIR.
    env["OUT_DIR"] = str(abi_dir)
    test_bin = out_dir / "userptr_tests"

    compile_cmd = [
        rustc,
        "--edition=2021",
        "--test",
        str(src),
        "-C",
        "opt-level=1",
        "-o",
        str(test_bin),
    ]
    print("+ " + " ".join(compile_cmd))
    rc = subprocess.run(compile_cmd, cwd=str(REPO), env=env).returncode
    if rc != 0:
        return rc

    run_cmd = [str(test_bin), "--test-threads=1", "--nocapture"]
    print("+ " + " ".join(run_cmd))
    return subprocess.run(run_cmd, cwd=str(REPO)).returncode


if __name__ == "__main__":
    raise SystemExit(main())
