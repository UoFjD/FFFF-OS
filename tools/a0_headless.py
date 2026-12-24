#!/usr/bin/env python3
"""A0 empirical baseline for Factorio 2.1.24 ARM64 Headless under RV64 AOT.

Runs strictly inside FFFF-OS/build/a0/ using toolchains exported by tools/env.sh.
Never touches live containers, other FFFF directories, or default port 34197.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

from tools.factorio_asset import ARCHIVE_SHA256 as EXPECTED_ARCHIVE_SHA
from tools.factorio_asset import ARM_ELF_SHA256 as EXPECTED_ELF_SHA
from tools.factorio_asset import (
    ensure_extracted,
)

REPO = Path(__file__).resolve().parents[1]
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))
OUT = REPO / "build/a0"
FACTORIO_DIR = OUT / "factorio"
ARM_ELF = FACTORIO_DIR / "bin/arm64/factorio"
RV_ELF = OUT / "factorio-headless-rv64"
PGO_PLUGIN = OUT / "rv64_pgo_plugin.so"
MAP_DIR = OUT / "map"
RUN_DIR = OUT / "run"
SERVER_PORT = 34297  # Isolated loopback port for A0 test only


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def require_env(name: str) -> str:
    val = os.environ.get(name)
    if not val:
        raise SystemExit(f"Missing env var {name}; run `source tools/env.sh` first.")
    return val


def run_logged(
    cmd: list[str],
    log_path: Path,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> str:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open("w", encoding="utf-8") as log:
        log.write("$ " + " ".join(cmd) + "\n")
        log.flush()
        res = subprocess.run(
            cmd, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT, check=False
        )
    text = log_path.read_text(encoding="utf-8", errors="replace")
    if res.returncode != 0:
        raise SystemExit(
            f"Command failed (rc={res.returncode}), see {log_path}\n{text[-3000:]}"
        )
    return text


def sample_proc_mem(pid: int) -> dict[str, int] | None:
    try:
        status = Path(f"/proc/{pid}/status").read_text(encoding="utf-8")
    except OSError:
        return None
    out: dict[str, int] = {}
    for key in (
        "VmPeak",
        "VmHWM",
        "VmRSS",
        "RssAnon",
        "RssFile",
        "RssShmem",
        "Threads",
    ):
        m = re.search(rf"^{key}:\s+(\d+)", status, re.M)
        if m:
            out[key] = int(m.group(1))
    return out


def run_monitored(
    cmd: list[str],
    log_path: Path,
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: float = 180.0,
    sigint_after_marker: str | None = None,
    post_marker_wait_s: float = 2.0,
) -> tuple[int, str, dict[str, int], float]:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    peaks: dict[str, int] = defaultdict(int)
    t0 = time.monotonic()
    sent_sigint = False
    marker_time: float | None = None
    with log_path.open("wb") as log_f:
        proc = subprocess.Popen(
            cmd, cwd=cwd, env=env, stdout=log_f, stderr=subprocess.STDOUT
        )
        while True:
            mem = sample_proc_mem(proc.pid)
            if mem:
                for k, v in mem.items():
                    if v > peaks[k]:
                        peaks[k] = v
            rc = proc.poll()
            if rc is not None:
                break
            now = time.monotonic()
            if sigint_after_marker and not sent_sigint:
                try:
                    txt = log_path.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    txt = ""
                if sigint_after_marker in txt:
                    if marker_time is None:
                        marker_time = now
                    elif now - marker_time >= post_marker_wait_s:
                        proc.send_signal(signal.SIGINT)
                        sent_sigint = True
            if now - t0 > timeout_s:
                proc.kill()
                proc.wait()
                raise SystemExit(
                    f"Timeout ({timeout_s}s) running {' '.join(cmd)}; see {log_path}"
                )
            time.sleep(0.05)
    elapsed = time.monotonic() - t0
    text = log_path.read_text(encoding="utf-8", errors="replace")
    return proc.returncode, text, dict(peaks), elapsed


def cmd_build() -> None:
    rv_cross = require_env("RV_CROSS")
    cap_inc = require_env("CAPSTONE_INCLUDE")
    cap_lib = require_env("CAPSTONE_LIB")
    qplug_inc = require_env("QEMU_PLUGIN_INCLUDE")

    OUT.mkdir(parents=True, exist_ok=True)
    logs = OUT / "logs"

    # 1. Verify & extract pinned headless archive
    print("A0: ensuring pinned Factorio 2.1.24 ARM64 Headless in build/a0/factorio ...")
    ensure_extracted(REPO)

    # 2. Build RV64 AOT binary (glibc control path, --register-cache --eager-flags)
    print("A0: building factorio-headless-rv64 ...")
    aot_log = run_logged(
        [
            "make",
            "-C",
            "aot",
            f"BUILD={OUT / 'aot-build'}",
            f"RV_CROSS={rv_cross}",
            f"CAPSTONE_INCLUDE={cap_inc}",
            f"CAPSTONE_LIB={cap_lib}",
            f"PIE_IN={ARM_ELF}",
            f"PIE_OUT={RV_ELF}",
            "PIE_FLAGS=--register-cache --eager-flags",
            "pie",
        ],
        logs / "aot.build.log",
        cwd=REPO,
    )
    if "0 untranslated instruction sites" not in aot_log:
        raise SystemExit("A0: untranslated instruction sites detected")

    # 3. Build rv64_pgo_plugin.so
    print("A0: building rv64_pgo_plugin.so ...")
    glib_cflags = subprocess.check_output(
        ["pkg-config", "--cflags", "glib-2.0"], text=True
    ).split()
    glib_libs = subprocess.check_output(
        ["pkg-config", "--libs", "glib-2.0"], text=True
    ).split()
    run_logged(
        [
            "gcc",
            "-O2",
            "-fPIC",
            "-shared",
            f"-I{qplug_inc}",
            *glib_cflags,
            str(REPO / "tools/pgo/rv64_pgo_plugin.c"),
            "-o",
            str(PGO_PLUGIN),
            *glib_libs,
        ],
        logs / "pgo_plugin.build.log",
        cwd=REPO,
    )

    # 4. Precompute rv_map.bin & bbs_meta.bin
    print("A0: generating rv_map.bin & bbs_meta.bin ...")
    MAP_DIR.mkdir(parents=True, exist_ok=True)
    run_logged(
        [
            sys.executable,
            "-B",
            str(REPO / "tools/pgo/prep_rv_map.py"),
            "--elf-rv",
            str(RV_ELF),
            "--elf-arm",
            str(ARM_ELF),
            "--out",
            str(MAP_DIR),
        ],
        logs / "prep_rv_map.log",
        cwd=REPO,
    )

    manifest = {
        "archive_sha256": EXPECTED_ARCHIVE_SHA,
        "arm_elf_sha256": EXPECTED_ELF_SHA,
        "rv_elf": {
            "path": str(RV_ELF),
            "bytes": RV_ELF.stat().st_size,
            "sha256": sha256(RV_ELF),
        },
        "pgo_plugin": {
            "path": str(PGO_PLUGIN),
            "bytes": PGO_PLUGIN.stat().st_size,
            "sha256": sha256(PGO_PLUGIN),
        },
        "rv_map": {"bytes": (MAP_DIR / "rv_map.bin").stat().st_size},
        "bbs_meta": {"bytes": (MAP_DIR / "bbs_meta.bin").stat().st_size},
    }
    (OUT / "a0.build.manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    print(f"A0 BUILD PASS: {RV_ELF} ({RV_ELF.stat().st_size:,} B)")


def parse_import_tsv(path: Path) -> tuple[dict[str, dict], dict[str, int]]:
    imports: dict[str, dict] = {}
    syscalls: dict[str, int] = {}
    if not path.is_file():
        return imports, syscalls
    for line in path.read_text(encoding="utf-8").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) != 4:
            continue
        kind, name, hits_s, first_lr = parts
        hits = int(hits_s)
        if kind == "syscall":
            syscalls[name] = syscalls.get(name, 0) + hits
        else:
            imports[name] = {"kind": kind, "hits": hits, "first_lr": first_lr}
    return imports, syscalls


def cmd_run() -> None:
    qemu_rv = require_env("QEMU_RV")
    qemu_arm = require_env("QEMU_ARM")
    rv_sysroot = require_env("RV_SYSROOT")
    arm_sysroot = require_env("ARM_SYSROOT")

    if not RV_ELF.is_file() or not PGO_PLUGIN.is_file():
        raise SystemExit("Run `make a0-build` first.")

    RUN_DIR.mkdir(parents=True, exist_ok=True)
    write_dir = RUN_DIR / "write"
    saves_dir = write_dir / "saves"
    saves_dir.mkdir(parents=True, exist_ok=True)
    save_zip = saves_dir / "steelaxe-a0.zip"
    if save_zip.exists():
        save_zip.unlink()

    config_ini = RUN_DIR / "config.ini"
    config_ini.write_text(
        "[path]\n"
        f"read-data={FACTORIO_DIR / 'data'}\n"
        f"write-data={write_dir}\n"
        "[other]\n"
        "max-threads=1\n",
        encoding="utf-8",
    )

    map_gen = RUN_DIR / "map-gen-settings.json"
    map_gen.write_text(
        json.dumps({"seed": 424242, "width": 512, "height": 512}, indent=2) + "\n",
        encoding="utf-8",
    )

    server_settings = RUN_DIR / "server-settings.json"
    server_settings.write_text(
        json.dumps(
            {
                "name": "FFFF-OS A0 Test",
                "description": "Isolated loopback A0 test",
                "max_players": 1,
                "visibility": {"public": False, "lan": False},
                "require_user_verification": False,
                "autosave_interval": 0,
                "non_blocking_saving": False,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )

    clean_env = {"PATH": "/usr/bin:/bin", "HOME": str(RUN_DIR)}
    rv_base = [
        qemu_rv,
        "-cpu",
        "rv64,zba=true,zbb=true,zbs=true,zicond=true",
        "-L",
        rv_sysroot,
    ]

    # 1. Create small map under RV64 with full import tracing
    imp_create = RUN_DIR / "imports-create.tsv"
    print(
        "A0 [1/4]: creating small map (512x512, seed=424242) under RV64 with import trace ..."
    )
    rc, txt_create, mem_create, t_create = run_monitored(
        [
            *rv_base,
            "-E",
            f"AOT_TRACE_IMPORTS={imp_create}",
            str(RV_ELF),
            "--config",
            str(config_ini),
            "--map-gen-settings",
            str(map_gen),
            "--create",
            str(save_zip),
            "--no-log-rotation",
        ],
        RUN_DIR / "01-create.log",
        cwd=RUN_DIR,
        env=clean_env,
        timeout_s=180.0,
    )
    if rc != 0 or not save_zip.is_file():
        raise SystemExit(f"A0 create failed (rc={rc}); see {RUN_DIR / '01-create.log'}")

    # 2. Cross-check 100-tick benchmark checksum: ARM64 vs RV64 (+ PGO breakdown on RV64)
    print("A0 [2/4]: running 100-tick benchmark on ARM64 reference ...")
    rc_arm, txt_arm, mem_arm, t_arm = run_monitored(
        [
            qemu_arm,
            "-L",
            arm_sysroot,
            str(ARM_ELF),
            "--config",
            str(config_ini),
            "--benchmark",
            str(save_zip),
            "--benchmark-ticks",
            "100",
            "--benchmark-runs",
            "1",
            "--no-log-rotation",
        ],
        RUN_DIR / "02-bench-arm64.log",
        cwd=RUN_DIR,
        env=clean_env,
        timeout_s=180.0,
    )
    if rc_arm != 0:
        raise SystemExit(
            f"A0 ARM64 bench failed (rc={rc_arm}); see {RUN_DIR / '02-bench-arm64.log'}"
        )
    arm_cksums = re.findall(r"checksum:\s*(\d+)", txt_arm)

    print("A0 [3/4]: running 100-tick benchmark on RV64 with rv64_pgo_plugin.so ...")
    pgo_prefix = RUN_DIR / "pgo_bench100"
    rc_rv, txt_rv, mem_rv, t_rv = run_monitored(
        [
            *rv_base,
            "-plugin",
            f"{PGO_PLUGIN},map={MAP_DIR / 'rv_map.bin'},out={pgo_prefix}",
            str(RV_ELF),
            "--config",
            str(config_ini),
            "--benchmark",
            str(save_zip),
            "--benchmark-ticks",
            "100",
            "--benchmark-runs",
            "1",
            "--no-log-rotation",
        ],
        RUN_DIR / "03-bench-rv64-pgo.log",
        cwd=RUN_DIR,
        env=clean_env,
        timeout_s=180.0,
    )
    if rc_rv != 0:
        raise SystemExit(
            f"A0 RV64 bench failed (rc={rc_rv}); see {RUN_DIR / '03-bench-rv64-pgo.log'}"
        )
    rv_cksums = re.findall(r"checksum:\s*(\d+)", txt_rv)
    if not arm_cksums or not rv_cksums or arm_cksums[-1] != rv_cksums[-1]:
        raise SystemExit(f"CHECKSUM MISMATCH: arm64={arm_cksums} vs rv64={rv_cksums}")

    # 3. Start real headless server on isolated loopback UDP 34297, save on SIGINT, reload verify
    imp_server = RUN_DIR / "imports-server.tsv"
    print(
        f"A0 [4/4]: running real headless server on 127.0.0.1:{SERVER_PORT} (import trace + SIGINT save) ..."
    )
    rc_srv, txt_srv, mem_srv, t_srv = run_monitored(
        [
            *rv_base,
            "-E",
            f"AOT_TRACE_IMPORTS={imp_server}",
            str(RV_ELF),
            "--config",
            str(config_ini),
            "--start-server",
            str(save_zip),
            "--server-settings",
            str(server_settings),
            "--bind",
            f"127.0.0.1:{SERVER_PORT}",
            "--no-log-rotation",
        ],
        RUN_DIR / "04-server-rv64.log",
        cwd=RUN_DIR,
        env=clean_env,
        timeout_s=180.0,
        sigint_after_marker="Hosting game at IP ADDR",
        post_marker_wait_s=2.0,
    )
    saved_ok = (
        "Saving map" in txt_srv or "Saving finished" in txt_srv
    ) and "Goodbye" in txt_srv

    # Verify saved map reloads cleanly
    rc_reload, txt_reload, mem_reload, t_reload = run_monitored(
        [
            *rv_base,
            str(RV_ELF),
            "--config",
            str(config_ini),
            "--benchmark",
            str(save_zip),
            "--benchmark-ticks",
            "10",
            "--benchmark-runs",
            "1",
            "--no-log-rotation",
        ],
        RUN_DIR / "05-reload-rv64.log",
        cwd=RUN_DIR,
        env=clean_env,
        timeout_s=180.0,
    )
    if rc_reload != 0:
        raise SystemExit(
            f"A0 reload failed (rc={rc_reload}); see {RUN_DIR / '05-reload-rv64.log'}"
        )

    # Merge import traces
    merged_imports: dict[str, dict] = {}
    merged_syscalls: dict[str, int] = {}
    for tsv in (imp_create, imp_server):
        imps, syss = parse_import_tsv(tsv)
        for name, info in imps.items():
            if name not in merged_imports:
                merged_imports[name] = dict(info)
            else:
                merged_imports[name]["hits"] += info["hits"]
        for nr, cnt in syss.items():
            merged_syscalls[nr] = merged_syscalls.get(nr, 0) + cnt

    pgo_breakdown = None
    bd_path = Path(str(pgo_prefix) + ".breakdown.json")
    if bd_path.is_file():
        pgo_breakdown = json.loads(bd_path.read_text(encoding="utf-8"))

    report = {
        "result": "PASS" if saved_ok and rc_reload == 0 else "WARN",
        "save_zip_bytes": save_zip.stat().st_size,
        "checksum_arm64": arm_cksums[-1],
        "checksum_rv64": rv_cksums[-1],
        "checksum_match": arm_cksums[-1] == rv_cksums[-1],
        "server_rc": rc_srv,
        "server_saved_cleanly": saved_ok,
        "reload_rc": rc_reload,
        "timings_s": {
            "create": round(t_create, 2),
            "bench_arm64": round(t_arm, 2),
            "bench_rv64_pgo": round(t_rv, 2),
            "server": round(t_srv, 2),
            "reload": round(t_reload, 2),
        },
        "memory_kb": {
            "create_rv64": mem_create,
            "bench_arm64": mem_arm,
            "bench_rv64": mem_rv,
            "server_rv64": mem_srv,
            "reload_rv64": mem_reload,
        },
        "triggered_import_count": len(merged_imports),
        "triggered_data_imports": sorted(
            k for k, v in merged_imports.items() if v["kind"] == "data"
        ),
        "triggered_func_imports": {
            k: v
            for k, v in sorted(
                merged_imports.items(), key=lambda kv: (-kv[1]["hits"], kv[0])
            )
            if v["kind"] == "func"
        },
        "triggered_syscalls": merged_syscalls,
        "pgo_breakdown": pgo_breakdown,
    }
    report_path = OUT / "a0.report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(
        f"A0 RUN DONE: checksum={rv_cksums[-1]} (ARM64==RV64), "
        f"triggered_imports={len(merged_imports)}/437, "
        f"syscalls={merged_syscalls}, server_saved={saved_ok} -> {report_path}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("build", "run"))
    args = parser.parse_args()
    if args.action == "build":
        cmd_build()
    else:
        cmd_run()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
