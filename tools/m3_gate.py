#!/usr/bin/env python3
"""Automated M3 512 MiB QEMU Factorio 2.1.24 Headless end-to-end gate.

Uses the canonical 192x192 pregenerated Vanilla save
(`assets/factorio/vanilla-192-pregenerated.zip`), packed with the native AOT
runtime into `build/m3/factorio-m3.ext2`. The pinned ARM64 server is
translated automatically into `build/m3/aot/` when needed.

Stages:
  - smoke:  Boot 512 MiB FFFF-OS -> mount Factorio PageFS -> run native `aot_runner --version`.
  - bench:  + `--benchmark /rw/saves/vanilla.zip --benchmark-ticks 100` -> bit-exact ARM64 checksum match.
  - server: + `--start-server /rw/saves/vanilla.zip` on the configured UDP game port -> `InGame` + UDP probe + `ps`/`free`/`stop`.
  - full:   All stages end-to-end inside 512 MiB QEMU (`-m 512M -bios none`).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools import ext2_image, vanilla_small
from tools.factorio_asset import (
    AOT_BASELINE_FLAGS,
    aot_variant_for_qemu,
    ensure_extracted,
)
from tools.m1_gate import (
    SerialSession,
    assert_contains,
    audit_m1_kernel_elf,
    build_env,
    run_checked,
    sha256_file,
)
from tools.m2_gate import pick_free_udp_port, wait_unix_socket
from tools.nbd_cow import image_id
from tools.page_server import PageServer


def build_aot_runner(
    repo: Path, env: dict[str, str], objcopy: Path, readelf: Path
) -> Path:
    rt_dir = repo / "aot" / "runtime-native"
    target_dir = repo / "build" / "m3" / "target-aot-rt"
    run_checked(
        [
            env["CARGO"],
            "build",
            "--release",
            "--target-dir",
            str(target_dir),
        ],
        cwd=rt_dir,
        env=env,
    )
    raw_elf = target_dir / "riscv64gc-unknown-none-elf" / "release" / "aot_runner"
    out_elf = repo / "build" / "m3" / "aot_runner.elf"
    out_elf.parent.mkdir(parents=True, exist_ok=True)
    run_checked(
        [str(objcopy), "--strip-debug", str(raw_elf), str(out_elf)], cwd=repo, env=env
    )
    hdr = run_checked(
        [str(readelf), "-h", "-A", str(out_elf)], cwd=repo, env=env
    ).stdout
    if "EXEC (Executable file)" not in hdr or "double-float ABI" not in hdr:
        raise RuntimeError(f"aot_runner failed ET_EXEC/lp64d check:\n{hdr}")
    return out_elf


M3_AOT_FILES = (
    "pie-meta.bin",
    "pie-code.bin",
    "pie-fp-signals.bin",
    "guest0.page.bin",
    "guest1.page.bin",
    "guest2.page.bin",
    "guest3.page.bin",
)
M3_QEMU_AOT_VARIANT = aot_variant_for_qemu("baseline")
M3_AOT_FLAGS = AOT_BASELINE_FLAGS
assert "--hw-aot-lookup" not in M3_AOT_FLAGS


def qemu_aot_flags() -> tuple[str, ...]:
    """Return only the portable baseline flags allowed inside QEMU gates."""
    if aot_variant_for_qemu(M3_QEMU_AOT_VARIANT) != "baseline":
        raise RuntimeError("M3 QEMU gate must select the baseline AOT variant")
    flags = tuple(M3_AOT_FLAGS)
    if "--hw-aot-lookup" in flags:
        raise RuntimeError(
            "M3 QEMU gate must not use --hw-aot-lookup (CUSTOM-0 instructions)"
        )
    return flags


def build_m3_aot(repo: Path, env: dict[str, str]) -> Path:
    """Build the AOT compiler and translate the pinned ARM64 server into build/m3/aot."""
    flags = qemu_aot_flags()
    m3_dir = repo / "build" / "m3"
    build_dir = m3_dir / "aot-build"
    aot_dir = m3_dir / "aot"
    capstone = repo / "toolchains" / "capstone"
    cap_lib = f"-L{capstone / 'lib'} -Wl,-rpath,{capstone / 'lib'} -l:libcapstone.so.5"
    run_checked(
        [
            "make",
            "-C",
            "aot",
            "-j1",
            "all",
            f"BUILD={build_dir}",
            f"CAPSTONE_INCLUDE={capstone / 'include'}",
            f"CAPSTONE_LIB={cap_lib}",
        ],
        cwd=repo,
        env=env,
        timeout=300.0,
    )
    compiler = build_dir / "aot"
    arm_elf = ensure_extracted(repo) / "bin/arm64/factorio"
    stamp_path = m3_dir / "aot.stamp.json"
    stamp = {
        "compiler_sha256": sha256_file(compiler),
        "arm_elf_sha256": sha256_file(arm_elf),
        "flags": list(flags),
    }
    if (aot_dir.is_dir()) and stamp_path.is_file():
        try:
            if json.loads(stamp_path.read_text(encoding="utf-8")) == stamp and all(
                (aot_dir / name).is_file() for name in M3_AOT_FILES
            ):
                return aot_dir
        except (OSError, ValueError):
            pass
    if aot_dir.exists():
        shutil.rmtree(aot_dir)
    aot_dir.mkdir(parents=True, exist_ok=True)
    print("[M3] Translating Factorio 2.1.24 ARM64 Headless to RV64 AOT...", flush=True)
    result = run_checked(
        [str(compiler), "pie", str(arm_elf), str(aot_dir), *flags],
        cwd=repo,
        env=env,
        timeout=600.0,
    )
    log_path = m3_dir / "aot-translate.log"
    log_path.write_text(result.stdout, encoding="utf-8")
    if "0 untranslated instruction sites" not in result.stdout:
        raise RuntimeError(f"AOT translation incomplete; see {log_path}")
    for name in M3_AOT_FILES:
        if not (aot_dir / name).is_file():
            raise RuntimeError(
                f"Missing M3 AOT artifact after translation: {aot_dir / name}"
            )
    stamp_path.write_text(json.dumps(stamp, indent=2) + "\n", encoding="utf-8")
    return aot_dir


def collect_m3_ext2_items(
    repo: Path,
    aot_dir: Path,
    aot_runner_elf: Path,
    *,
    aot_files: tuple[str, ...] = M3_AOT_FILES,
    extra_items: list[ext2_image.PackItem] | tuple[ext2_image.PackItem, ...] = (),
    save_zip: Path | None = None,
    factorio_dir: Path | None = None,
) -> list[ext2_image.PackItem]:
    """Build the shared Factorio/PageFS ext2 item list for M3 variants."""
    if save_zip is None:
        save_zip = vanilla_small.require_file(
            repo / vanilla_small.VANILLA_PREGEN_SAVE,
            "192x192 pregenerated Vanilla save",
            "restore assets/factorio/vanilla-192-pregenerated.zip",
        )
    if factorio_dir is None:
        factorio_dir = ensure_extracted(repo)
    for f in aot_files:
        if not (aot_dir / f).is_file():
            raise RuntimeError(f"Missing M3 AOT artifact: {aot_dir / f}")

    items: list[ext2_image.PackItem] = [
        ext2_image.PackItem(
            "bin/aot_runner", ext2_image.KIND_FILE, 0o755, aot_runner_elf.read_bytes()
        ),
        ext2_image.PackItem(
            "factorio/bin/arm64/factorio",
            ext2_image.KIND_FILE,
            0o755,
            b"FFFF-AOT-VIRTUAL\n",
        ),
    ]
    for fname in aot_files:
        items.append(
            ext2_image.PackItem(
                f"factorio/aot/{fname}",
                ext2_image.KIND_FILE,
                0o644,
                (aot_dir / fname).read_bytes(),
            )
        )

    data_root = factorio_dir / "data"
    for top in sorted(data_root.iterdir()):
        if top.is_file():
            items.append(
                ext2_image.PackItem(
                    f"factorio/data/{top.name}",
                    ext2_image.KIND_FILE,
                    0o644,
                    top.read_bytes(),
                )
            )
    for sub in ("core", "base"):
        items.extend(
            ext2_image.collect_directory(data_root / sub, prefix=f"factorio/data/{sub}")
        )

    if (factorio_dir / "config-path.cfg").is_file():
        items.append(
            ext2_image.PackItem(
                "factorio/config-path.cfg",
                ext2_image.KIND_FILE,
                0o644,
                (factorio_dir / "config-path.cfg").read_bytes(),
            )
        )

    mod_list = vanilla_small.mod_list()
    items.append(
        ext2_image.PackItem(
            "mods/mod-list.json",
            ext2_image.KIND_FILE,
            0o644,
            json.dumps(mod_list, indent=2).encode("utf-8"),
        )
    )
    config_ini = (
        b"[path]\n"
        b"read-data=/rw/factorio/data\n"
        b"write-data=/rw/write-data\n"
        b"[other]\n"
        b"max-threads=1\n"
        b"check-updates=false\n"
    )
    items.append(
        ext2_image.PackItem(
            "config/config.ini", ext2_image.KIND_FILE, 0o644, config_ini
        )
    )
    items.append(
        ext2_image.PackItem(
            "map-gen-settings.json",
            ext2_image.KIND_FILE,
            0o644,
            json.dumps(vanilla_small.map_gen_settings(), indent=2).encode("utf-8"),
        )
    )
    items.append(
        ext2_image.PackItem(
            "server-settings.json",
            ext2_image.KIND_FILE,
            0o644,
            json.dumps(vanilla_small.server_settings(), indent=2).encode("utf-8"),
        )
    )
    items.append(
        ext2_image.PackItem(
            f"saves/{vanilla_small.VANILLA_SAVE_NAME}",
            ext2_image.KIND_FILE,
            0o644,
            save_zip.read_bytes(),
        )
    )
    for d in ("saves", "tmp", "write-data"):
        items.append(ext2_image.PackItem(d, ext2_image.KIND_DIR, 0o755))
    items.extend(extra_items)

    deduped: list[ext2_image.PackItem] = []
    seen_paths: set[str] = set()
    for it in items:
        norm = it.rel_path.strip("/")
        if norm in seen_paths:
            if it.kind == ext2_image.KIND_DIR:
                continue
            raise ValueError(f"Duplicate non-dir path in M3 ext2: {norm}")
        seen_paths.add(norm)
        deduped.append(it)
    return deduped


def build_m3_ext2(
    repo: Path, aot_runner_elf: Path
) -> tuple[Path, ext2_image.PackSummary]:
    m3_dir = repo / "build" / "m3"
    aot_dir = m3_dir / "aot"
    save_zip = vanilla_small.require_file(
        repo / vanilla_small.VANILLA_PREGEN_SAVE,
        "192x192 pregenerated Vanilla save",
        "restore assets/factorio/vanilla-192-pregenerated.zip",
    )
    factorio_dir = ensure_extracted(repo)
    pack_path = m3_dir / "factorio-m3.ext2"
    stamp_path = m3_dir / "factorio-m3.ext2.stamp.json"

    for f in M3_AOT_FILES:
        if not (aot_dir / f).is_file():
            raise RuntimeError(f"Missing M3 AOT artifact: {aot_dir / f}")

    stamp = {
        "builder_sha256": sha256_file(repo / "tools/ext2_image.py"),
        "runner_sha256": sha256_file(aot_runner_elf),
        "save_rel": str(vanilla_small.VANILLA_PREGEN_SAVE),
        "save_sha256": sha256_file(save_zip),
        "save_bytes": save_zip.stat().st_size,
        "map_size": vanilla_small.VANILLA_MAP_SIZE,
        "seed": vanilla_small.VANILLA_SEED,
        "meta_sha256": sha256_file(aot_dir / "pie-meta.bin"),
        "code_size": (aot_dir / "pie-code.bin").stat().st_size,
        "code_mtime": int((aot_dir / "pie-code.bin").stat().st_mtime),
    }
    if pack_path.is_file() and stamp_path.is_file():
        try:
            old = json.loads(stamp_path.read_text(encoding="utf-8"))
            if old.get("stamp") == stamp and image_id(pack_path) == old["image_id_hex"]:
                summary = ext2_image.PackSummary(
                    output=pack_path,
                    image_id_hex=old["image_id_hex"],
                    entry_count=old["entry_count"],
                    total_image_bytes=old["total_image_bytes"],
                )
                return pack_path, summary
        except Exception:
            pass

    print("[M3] Packing Factorio 2.1.24 Vanilla + AOT into ext2...", flush=True)
    deduped = collect_m3_ext2_items(
        repo,
        aot_dir,
        aot_runner_elf,
        save_zip=save_zip,
        factorio_dir=factorio_dir,
    )

    summary = ext2_image.build(deduped, pack_path)
    stamp_path.write_text(
        json.dumps(
            {
                "stamp": stamp,
                "image_id_hex": summary.image_id_hex,
                "entry_count": summary.entry_count,
                "total_image_bytes": summary.total_image_bytes,
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    print(
        f"[M3] Built {pack_path.name}: {summary.total_image_bytes / (1024 * 1024):.1f} MiB, "
        f"{summary.entry_count} entries, image_id={summary.image_id_hex[:16]}...",
        flush=True,
    )
    return pack_path, summary


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--stage", choices=("smoke", "bench", "server", "full"), default="full"
    )
    ap.add_argument("--timeout", type=float, default=120.0)
    args = ap.parse_args()

    repo = REPO_ROOT
    env = build_env(repo)
    rv_bin = repo / "toolchains" / "rv64" / "bin"
    objcopy = rv_bin / "riscv64-buildroot-linux-gnu-objcopy"
    objdump = rv_bin / "riscv64-buildroot-linux-gnu-objdump"
    readelf = rv_bin / "riscv64-buildroot-linux-gnu-readelf"
    qemu = repo / "tools" / "bin" / "qemu-system-riscv64"

    # Read BSP ports + entry point from single-source generated JSON
    gen_dir = repo / "build" / "gen" / "minisys_v1"
    env["FFFF_GEN_DIR"] = str(gen_dir)
    bsp = json.loads((gen_dir / "soc_bsp.json").read_text(encoding="utf-8"))
    expected_entry = int(bsp["spec"]["cpu"]["reset_vector"])
    nbd_port = int(bsp["spec"]["network"]["nbd_port"])
    game_udp_port = int(bsp["spec"]["network"]["game_udp_port"])

    # 1. Build kernel (M2/M3 OS without embedded binaries) + audit 0 disallowed FP
    os_build_dir = repo / "build" / "os"
    empty_embed = os_build_dir / "empty-embed"
    empty_embed.mkdir(parents=True, exist_ok=True)
    k_env = dict(env)
    k_env["FFFF_USER_BINS_DIR"] = str(empty_embed)
    run_checked(
        [
            env["CARGO"],
            "build",
            "--release",
            "--target",
            "riscv64imac-unknown-none-elf",
            "--target-dir",
            str(os_build_dir / "target-m2"),
        ],
        cwd=repo / "os",
        env=k_env,
    )
    built_elf = (
        os_build_dir
        / "target-m2"
        / "riscv64imac-unknown-none-elf"
        / "release"
        / "ffff-os"
    )
    kernel_elf = os_build_dir / "ffff-os-m2.elf"
    kernel_bin = os_build_dir / "ffff-os-m2.bin"
    shutil.copy2(built_elf, kernel_elf)
    run_checked(
        [str(objcopy), "-O", "binary", str(kernel_elf), str(kernel_bin)],
        cwd=repo,
        env=env,
    )
    fp_audit = audit_m1_kernel_elf(kernel_elf, objdump, readelf, expected_entry, env)

    # 2. Build native AOT runner, translate the pinned server, and pack Factorio ext2
    build_m3_aot(repo, env)
    aot_runner_elf = build_aot_runner(repo, env, objcopy, readelf)
    pack_path, pack_sum = build_m3_ext2(repo, aot_runner_elf)

    run_dir = repo / "build" / "m3" / "run"
    if run_dir.exists():
        shutil.rmtree(run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    nbd_srv = PageServer(pack_path, run_dir / "cow", nbd_port)
    nbd_srv.start()

    host_udp_port = pick_free_udp_port()
    passt_sock = Path(f"/tmp/ffff_m3_passt_{os.getpid()}.sock")
    passt_sock.unlink(missing_ok=True)
    passt_proc = subprocess.Popen(
        [
            "/usr/bin/passt",
            "-4",
            "-f",
            "-1",
            "-q",
            "-m",
            "1500",
            "-a",
            "10.77.0.2",
            "-n",
            "24",
            "-g",
            "10.77.0.1",
            "--no-dhcp",
            "-u",
            f"127.0.0.1/{host_udp_port}:{game_udp_port}",
            "-s",
            str(passt_sock),
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )

    qemu_proc = None
    sess: SerialSession | None = None
    uart_log = repo / "build" / "m3" / "m3_serial.log"
    t0 = time.monotonic()

    try:
        wait_unix_socket(passt_sock, timeout=5.0)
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
            "-global",
            "virtio-mmio.force-legacy=false",
            "-netdev",
            f"stream,id=net0,server=off,addr.type=unix,addr.path={passt_sock}",
            "-device",
            "virtio-net-device,netdev=net0,mac=02:46:46:46:00:02",
            "-kernel",
            str(kernel_elf),
        ]
        qemu_proc = subprocess.Popen(
            qemu_cmd,
            cwd=str(repo),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        sess = SerialSession(qemu_proc, timeout=args.timeout)

        boot_out = sess.expect("ffff> ", timeout=20.0)
        assert_contains(
            boot_out, r"\[M2\] vfs: ok mount=/rw backend=PageFS", "M3 PageFS mount"
        )
        assert_contains(boot_out, r"\[M1\] SHELL_READY", "M3 shell ready")
        print("[M3] FFFF-OS booted & mounted Factorio PageFS!", flush=True)

        # Stage 1: Factorio --version
        ver_out = sess.run_cmd("run /rw/bin/aot_runner --version", timeout=60.0)
        print(ver_out, flush=True)
        assert_contains(ver_out, r"Version: 2\.1\.24", "Factorio 2.1.24 --version")
        assert_contains(ver_out, r"exited code=0", "Factorio --version rc=0")
        print(
            "[M3] Stage 1 PASS: Factorio 2.1.24 --version succeeded on FFFF-OS!",
            flush=True,
        )

        report: dict[str, Any] = {
            "stage": args.stage,
            "result": "PASS",
            "kernel_fp_audit": fp_audit,
            "pack_bytes": pack_sum.total_image_bytes,
            "pack_entries": pack_sum.entry_count,
            "image_id": pack_sum.image_id_hex,
            "save_rel": str(vanilla_small.VANILLA_PREGEN_SAVE),
            "save_sha256": sha256_file(repo / vanilla_small.VANILLA_PREGEN_SAVE),
            "map_size": vanilla_small.VANILLA_MAP_SIZE,
            "version_ok": True,
        }

        if args.stage in ("bench", "full"):
            save_zip = repo / vanilla_small.VANILLA_PREGEN_SAVE
            bench_ticks = vanilla_small.VANILLA_BENCHMARK_TICKS
            bench_cmd = vanilla_small.benchmark_command(bench_ticks)
            print(
                f"[M3] Stage 2a: Running {bench_ticks}-tick 192x192 Vanilla benchmark "
                "inside 512 MiB QEMU...",
                flush=True,
            )
            bench_out = sess.run_cmd(bench_cmd, timeout=args.timeout)
            print(bench_out[-1500:], flush=True)
            assert_contains(
                bench_out,
                re.escape(vanilla_small.LOADING_MARKER),
                "Vanilla save loaded",
            )
            assert_contains(bench_out, r"exited code=0", "Factorio --benchmark rc=0")
            m = re.search(r"(?m)^\s*checksum:\s*(\d+)", bench_out)
            checksum = m.group(1) if m else None
            report["checksum"] = checksum
            report["benchmark_ticks"] = bench_ticks
            m_exit = re.search(
                r"\[AOT-EXIT\] code=0 free_frames=(\d+)/(\d+) file_faults=(\d+) reclaimed=(\d+) clean_resident=(\d+)",
                bench_out,
            )
            if m_exit:
                report["bench_vm_stats"] = {
                    "free_frames": int(m_exit.group(1)),
                    "total_frames": int(m_exit.group(2)),
                    "file_faults": int(m_exit.group(3)),
                    "reclaimed_file_pages": int(m_exit.group(4)),
                    "clean_resident": int(m_exit.group(5)),
                }
            if not checksum:
                raise RuntimeError("Missing benchmark checksum in FFFF-OS output!")

            # Cross-check bit-for-bit against native ARM64 Factorio 2.1.24 on the exact same Vanilla save.
            arm_dir = run_dir / "arm64_ref"
            arm_write = arm_dir / "write-data"
            arm_mods = arm_dir / "mods"
            arm_write.mkdir(parents=True, exist_ok=True)
            arm_mods.mkdir(parents=True, exist_ok=True)
            (arm_mods / "mod-list.json").write_text(
                json.dumps(vanilla_small.mod_list(), indent=2),
                encoding="utf-8",
            )
            arm_cfg = arm_dir / "config.ini"
            arm_cfg.write_text(
                f"[path]\nread-data={repo / 'build' / 'a0' / 'factorio' / 'data'}\n"
                f"write-data={arm_write}\n[other]\nmax-threads=1\ncheck-updates=false\n",
                encoding="utf-8",
            )
            qemu_arm = repo / "toolchains" / "arm64" / "bin" / "qemu-aarch64"
            arm_sysroot = repo / "toolchains" / "arm64" / "sysroot"
            arm_elf = repo / "build" / "a0" / "factorio" / "bin" / "arm64" / "factorio"
            print(
                f"[M3] Stage 2b: Cross-checking 192x192 Vanilla {bench_ticks}-tick checksum "
                "on native ARM64 reference...",
                flush=True,
            )
            arm_res = run_checked(
                [
                    str(qemu_arm),
                    "-L",
                    str(arm_sysroot),
                    str(arm_elf),
                    "-c",
                    str(arm_cfg),
                    "--mod-directory",
                    str(arm_mods),
                    "--benchmark",
                    str(save_zip),
                    "--benchmark-ticks",
                    str(bench_ticks),
                    "--no-log-rotation",
                ],
                cwd=arm_dir,
                env=env,
                timeout=180.0,
            )
            m_arm = re.search(
                r"(?m)^\s*checksum:\s*(\d+)", arm_res.stdout + arm_res.stderr
            )
            arm_checksum = m_arm.group(1) if m_arm else None
            report["arm64_checksum"] = arm_checksum
            if checksum != arm_checksum:
                raise RuntimeError(
                    f"Determinism mismatch! FFFF-OS RV64={checksum!r} vs ARM64={arm_checksum!r}"
                )
            print(
                f"[M3] Stage 2 PASS: 192x192 Vanilla {bench_ticks}-tick checksum={checksum} "
                f"matches native ARM64 bit-for-bit!",
                flush=True,
            )

        if args.stage in ("server", "full"):
            srv_cmd = vanilla_small.server_command(game_udp_port)
            print(
                "[M3] Stage 3: Starting Factorio 2.1.24 192x192 Vanilla UDP server "
                f"on port {game_udp_port}...",
                flush=True,
            )
            sess.send_raw(srv_cmd)
            sess.expect("ffff> ", timeout=10.0)
            try:
                srv_out = sess.expect("Hosting game at IP ADDR", timeout=90.0)
                srv_out += sess.expect(
                    "changing state from(CreatingGame) to(InGame)", timeout=15.0
                )
            except RuntimeError:
                print(
                    "[M3] Stage 3 timed out; querying live shell ps & free (x2)...",
                    flush=True,
                )
                try:
                    print(sess.run_cmd("ps", timeout=5.0), flush=True)
                    print(sess.run_cmd("free", timeout=5.0), flush=True)
                    time.sleep(2.0)
                    print(sess.run_cmd("ps", timeout=5.0), flush=True)
                    print(sess.run_cmd("free", timeout=5.0), flush=True)
                except Exception as diag_exc:
                    print(f"[M3] Shell diagnostic failed: {diag_exc}", flush=True)
                raise
            assert_contains(
                srv_out, re.escape(vanilla_small.LOADING_MARKER), "Vanilla save loaded"
            )
            print(srv_out[-1500:], flush=True)
            # Send a UDP datagram to the server port through passt to exercise live UDP RX.
            probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            try:
                probe.sendto(b"\x02\x00FFFF-M3-UDP-PROBE", ("127.0.0.1", host_udp_port))
            finally:
                probe.close()
            time.sleep(0.5)
            ps_out = sess.run_cmd("ps", timeout=15.0)
            free_out = sess.run_cmd("free", timeout=15.0)
            print(ps_out + free_out, flush=True)
            assert_contains(ps_out, r"aot_runner", "server process running")
            stop_out = sess.run_cmd("stop", timeout=15.0)
            assert_contains(stop_out, r"stopped pid=", "stop server cleanly")
            report["server_hosted"] = True
            report["server_port"] = game_udp_port
            report["server_save"] = f"/rw/saves/{vanilla_small.VANILLA_SAVE_NAME}"
            report["server_free_out"] = free_out.strip()

        sess.send_raw("shutdown")
        qemu_proc.wait(timeout=10.0)
        elapsed = time.monotonic() - t0
        report["elapsed_s"] = round(elapsed, 3)

        uart_log.write_text(sess.text(), encoding="utf-8")
        rep_path = repo / "build" / "m3" / "m3_gate.report.json"
        rep_path.write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(
            f"PASS: M3 gate ({args.stage}) succeeded in {elapsed:.2f}s | "
            f"kernel={fp_audit['total_instructions']} insns, 0 disallowed FP | report={rep_path}",
            flush=True,
        )
        return 0
    except Exception:
        if sess is not None:
            try:
                uart_log.write_text(sess.text(), encoding="utf-8")
            except Exception:
                pass
        raise
    finally:
        if qemu_proc is not None and qemu_proc.poll() is None:
            qemu_proc.kill()
            qemu_proc.wait()
        if passt_proc.poll() is None:
            passt_proc.terminate()
            try:
                passt_proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                passt_proc.kill()
        passt_sock.unlink(missing_ok=True)
        nbd_srv.stop()


if __name__ == "__main__":
    raise SystemExit(main())
