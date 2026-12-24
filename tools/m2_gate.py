#!/usr/bin/env python3
"""Automated M2 Networking & Unified `/rw` PageFS end-to-end QEMU gate.

Exercises ext2 operations, UDP under block I/O, durable same-image reconnect
and rejection of changed exports.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

# Ensure repo root is importable when invoked as `python3 -B tools/m2_gate.py`.
REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools import ext2_image
from tools.m1_gate import (
    SerialSession,
    assert_contains,
    audit_m1_kernel_elf,
    build_env,
    ensure_abi_dir,
    run_checked,
    sha256_file,
)
from tools.nbd_cow import QEMU, image_id
from tools.page_server import PageServer


def build_m2_user_elfs(
    repo: Path, env: dict[str, str], out_dir: Path, objcopy: Path, readelf: Path
) -> dict[str, Any]:
    """Compile RV64GC+Zba/Zbb/Zbs/Zicond user ELFs (`hello`, `m2_test`) into isolated `out_dir`."""
    user_dir = repo / "user"
    out_dir.mkdir(parents=True, exist_ok=True)
    linker_ld = user_dir / "user.ld"

    rlib_out = out_dir / "liblibffff.rlib"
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

    results: dict[str, Any] = {}
    for name in ("hello", "m2_test"):
        src = user_dir / f"{name}.rs"
        raw_elf = out_dir / f"{name}.raw.elf"
        final_elf = out_dir / f"{name}.elf"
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
        if "EXEC (Executable file)" not in hdr or "double-float ABI" not in hdr:
            raise RuntimeError(
                f"User binary {name} failed ET_EXEC / lp64d audit:\n{hdr}"
            )
        results[name] = {
            "path": str(final_elf.relative_to(repo)),
            "bytes": final_elf.stat().st_size,
            "sha256": sha256_file(final_elf),
        }
    return results


def make_pattern_blob(size: int) -> bytes:
    """Deterministic multi-page pattern matching `user/m2_test.rs::pattern_byte`."""
    return bytes(((i * 31 + (i >> 12) * 17) & 0xFF) for i in range(size))


def pick_free_udp_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
    finally:
        s.close()


def wait_unix_socket(path: Path, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for passt socket {path}")


def udp_flood_worker(
    host_udp_port: int,
    stop_event: threading.Event,
    result: dict[str, int],
) -> None:
    """Continuously flood UDP datagrams to guest 10.77.0.2:34197 and verify echoed replies."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(0.05)
    sent = 0
    received = 0
    matched = 0
    try:
        while (not stop_event.is_set() or sent < 64) and sent < 300:
            payload = f"FLOOD-{sent:04d}-FFFF-M2-QOS".encode("ascii")
            sock.sendto(payload, ("127.0.0.1", host_udp_port))
            sent += 1
            try:
                data, _ = sock.recvfrom(2048)
                received += 1
                if data == payload:
                    matched += 1
            except TimeoutError:
                pass
        # Drain any in-flight replies briefly
        end_drain = time.monotonic() + 0.25
        while time.monotonic() < end_drain:
            try:
                data, _ = sock.recvfrom(2048)
                received += 1
                if data.startswith(b"FLOOD-") and data.endswith(b"-FFFF-M2-QOS"):
                    matched += 1
            except TimeoutError:
                break
    finally:
        sock.close()
        result["sent"] = sent
        result["received"] = received
        result["matched"] = matched


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build FFFF-OS M2 kernel + user ELFs and run full M2 network/ext2 QEMU gate."
    )
    parser.add_argument(
        "--profile",
        default="minisys_v1",
        help="Generated BSP profile under build/gen/<profile>",
    )
    parser.add_argument(
        "--timeout", type=float, default=25.0, help="Per-step QEMU timeout in seconds"
    )
    args = parser.parse_args(argv)

    repo = REPO_ROOT
    env = build_env(repo)
    gen_dir = repo / "build" / "gen" / args.profile
    os_build_dir = repo / "build" / "os"
    user_m2_dir = os_build_dir / "user-m2"
    empty_embed_dir = os_build_dir / "empty-embed"
    m2_work_dir = os_build_dir / "m2_run"
    os_build_dir.mkdir(parents=True, exist_ok=True)
    empty_embed_dir.mkdir(parents=True, exist_ok=True)
    if m2_work_dir.exists():
        shutil.rmtree(m2_work_dir)
    m2_work_dir.mkdir(parents=True, exist_ok=True)

    # 1. Verify generated BSP artifacts.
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
    nbd_port = int(soc_bsp["spec"]["network"]["nbd_port"])
    game_udp_port = int(soc_bsp["spec"]["network"]["game_udp_port"])
    env["FFFF_GEN_DIR"] = str(gen_dir)

    rv_bin = repo / "toolchains" / "rv64" / "bin"
    objcopy = rv_bin / "riscv64-buildroot-linux-gnu-objcopy"
    objdump = rv_bin / "riscv64-buildroot-linux-gnu-objdump"
    readelf = rv_bin / "riscv64-buildroot-linux-gnu-readelf"

    # 1b. Generate single-source ABI bindings consumed by user/libffff.rs and the kernel build.
    ensure_abi_dir(repo, env)

    # 2. Build RV64GCB user ELFs (`hello`, `m2_test`) into isolated user-m2 dir.
    t_user = time.monotonic()
    user_bins = build_m2_user_elfs(repo, env, user_m2_dir, objcopy, readelf)
    user_build_sec = round(time.monotonic() - t_user, 3)

    # 3. Build M2 kernel (with empty embedded bins so /rw/bin/* MUST come from PageFS!).
    env["FFFF_USER_BINS_DIR"] = str(empty_embed_dir)
    t_kern = time.monotonic()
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
        env=env,
    )
    kern_build_sec = round(time.monotonic() - t_kern, 3)

    built_elf = (
        os_build_dir
        / "target-m2"
        / "riscv64imac-unknown-none-elf"
        / "release"
        / "ffff-os"
    )
    elf_out = os_build_dir / "ffff-os-m2.elf"
    bin_out = os_build_dir / "ffff-os-m2.bin"
    shutil.copy2(built_elf, elf_out)
    run_checked(
        [str(objcopy), "-O", "binary", str(elf_out), str(bin_out)], cwd=repo, env=env
    )

    # 4. Audit kernel ELF: soft-float ABI + strictly 0 FP insns outside fp_ctx_save(33) & fp_ctx_restore(33).
    fp_audit = audit_m1_kernel_elf(elf_out, objdump, readelf, expected_entry, env)

    # 5. Build primary ext2 image (V1) and alternate image (V2, different image_id for anti-mixed-page check).
    big_blob = make_pattern_blob(1050 * 4096)  # 4.1 MiB > dynamic 1024-page cache cap
    items_v1 = [
        ext2_image.PackItem(
            "README.txt", ext2_image.KIND_FILE, 0o644, b"FFFF-OS M2 ext2 Root\n"
        ),
        ext2_image.PackItem(
            "bin/hello",
            ext2_image.KIND_FILE,
            0o755,
            (user_m2_dir / "hello.elf").read_bytes(),
        ),
        ext2_image.PackItem(
            "bin/m2_test",
            ext2_image.KIND_FILE,
            0o755,
            (user_m2_dir / "m2_test.elf").read_bytes(),
        ),
        ext2_image.PackItem(
            "lower/readonly.txt",
            ext2_image.KIND_FILE,
            0o644,
            b"EXT2-READONLY-PAYLOAD-V1\n",
        ),
        ext2_image.PackItem(
            "lower/copyup.txt", ext2_image.KIND_FILE, 0o644, b"LOWER-BASE:original\n"
        ),
        ext2_image.PackItem(
            "lower/move_src.txt",
            ext2_image.KIND_FILE,
            0o644,
            b"LOWER-MOVE-SOURCE-DATA\n",
        ),
        ext2_image.PackItem(
            "lower/delete_me.txt", ext2_image.KIND_FILE, 0o644, b"DELETE-ME-WHITEOUT\n"
        ),
        ext2_image.PackItem(
            "lower/olddir/ghost.txt",
            ext2_image.KIND_FILE,
            0o644,
            b"GHOST-MUST-NOT-RESURRECT\n",
        ),
        ext2_image.PackItem("lower/big.bin", ext2_image.KIND_FILE, 0o644, big_blob),
    ]
    pack_v1_path = m2_work_dir / "lower_v1.ext2"
    pack_v1 = ext2_image.build(items_v1, pack_v1_path)
    verify_v1 = {"image_id": pack_v1.image_id_hex}

    items_v2 = [
        ext2_image.PackItem(
            "lower/readonly.txt",
            ext2_image.KIND_FILE,
            0o644,
            b"EXT2-DIFFERENT-IMAGE-V2\n",
        ),
    ]
    pack_v2_path = m2_work_dir / "lower_v2.ext2"
    pack_v2 = ext2_image.build(items_v2, pack_v2_path)
    assert pack_v1.image_id_hex != pack_v2.image_id_hex

    nbd_srv = PageServer(pack_v1_path, m2_work_dir / "cow", nbd_port)
    nbd_srv.start()
    host_udp_port = pick_free_udp_port()
    passt_sock = Path(f"/tmp/ffff_m2_passt_{os.getpid()}.sock")
    passt_sock.unlink(missing_ok=True)
    passt_cmd = [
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
    ]
    passt_proc = subprocess.Popen(
        passt_cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )

    qemu = repo / "tools" / "bin" / "qemu-system-riscv64"
    qemu_proc: subprocess.Popen[bytes] | None = None
    sess: SerialSession | None = None
    checks: dict[str, Any] = {}
    t_run = time.monotonic()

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
            str(elf_out),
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

        # ---- Check 1: Boot + VirtIO-Net v2 + smoltcp + auto-mount PageFS ----
        boot_out = sess.expect("ffff> ")
        assert_contains(
            boot_out,
            r"\[M2\] net: ok dev=virtio-net-mmio-v2 irq=\d+ mac=02:46:46:46:00:02 ip=10\.77\.0\.2 host=10\.77\.0\.1",
            "net_init",
        )
        assert_contains(
            boot_out,
            rf"\[M2\] vfs: ok mount=/rw backend=PageFS inodes=\d+ img_bytes={pack_v1.total_image_bytes} id={pack_v1.image_id_hex[:16]}",
            "ext2_mount",
        )
        assert_contains(boot_out, r"\[M1\] SHELL_READY", "shell_ready")
        checks["boot_and_mount"] = {
            "image_id": pack_v1.image_id_hex,
            "entries": pack_v1.entry_count,
            "image_bytes": pack_v1.total_image_bytes,
        }

        # ---- Check 2: Run RV64GCB user ELF directly from PageFS ----
        out = sess.run_cmd("run /rw/bin/hello m2_lower_nbd")
        assert_contains(out, r"\[hello\] argv\[1\]=m2_lower_nbd", "hello_argv")
        assert_contains(out, r"\[hello\] PASS", "hello_pass")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "hello_rc0")
        checks["lower_elf_exec"] = "PASS"

        # ---- Check 3: ext2 VFS semantics ----
        out = sess.run_cmd("run /rw/bin/m2_test ext2")
        assert_contains(out, r"\[m2_test\] EXT2_PASS", "ext2_pass")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "ext2_rc0")

        # ---- Check 3a: versioned metadata ABI (statx/fstatx real PageFS metadata) ----
        out = sess.run_cmd("run /rw/bin/m2_test meta")
        assert_contains(
            out,
            r"\[m2_test\] META_PASS version=1 mtime_delta=ok size=ok mode=ok blocks=ok dir=ok",
            "meta_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "meta_rc0")
        checks["versioned_metadata_statx"] = "PASS"

        # ---- Check 3b: file-backed VM mmap/msync/private/accounting over real PageFS ----
        out = sess.run_cmd("run /rw/bin/m2_test vm")
        assert_contains(
            out,
            r"\[m2_test\] VM_PASS anon=ok file=ok msync=ok shared=ok private=ok dontneed=ok",
            "vm_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "vm_rc0")
        checks["pagefs_vm_mapping_msync"] = "PASS"

        assert image_id(pack_v1_path) == pack_v1.image_id_hex
        checks["ext2_operations"] = {"immutable_base": True}

        # ---- Check 4: User-space UDP syscalls (bind 34197 + recvfrom + sendto) ----
        sess.send_raw("run /rw/bin/m2_test udp_echo 8")
        sess.expect("[m2_test] UDP_ECHO_READY count=8")
        usock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        usock.settimeout(2.0)
        try:
            for i in range(8):
                msg = f"USER-UDP-{i}".encode("ascii")
                usock.sendto(msg, ("127.0.0.1", host_udp_port))
                rep, _ = usock.recvfrom(1024)
                if rep != b"U:" + msg:
                    raise RuntimeError(
                        f"User UDP echo mismatch: got {rep!r}, expected {b'U:' + msg!r}"
                    )
        finally:
            usock.close()
        out = sess.expect("ffff> ")
        assert_contains(out, r"\[m2_test\] UDP_ECHO_PASS count=8", "udp_user_pass")
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "udp_user_rc0")
        checks["user_udp_syscalls"] = {"echoed": 8, "pass": True}

        # ---- Check 5: Concurrent UDP flood + background random cross-page NBD reads + Shell responsiveness ----
        flood_stop = threading.Event()
        flood_res: dict[str, int] = {}
        flood_thread = threading.Thread(
            target=udp_flood_worker,
            args=(host_udp_port, flood_stop, flood_res),
            daemon=True,
        )
        flood_thread.start()
        try:
            out = sess.run_cmd("run -b /rw/bin/m2_test stress")
            assert_contains(
                out, r"\[shell\] spawned background pid=(\d+)", "stress_bg_spawn"
            )
            # While stress runs in background AND UDP flood hits port 34197, shell MUST remain responsive!
            ps_out = sess.run_cmd("ps")
            assert_contains(ps_out, r"kern\s+\w+\s+netd", "ps_netd")
            assert_contains(ps_out, r"kern\s+\w+\s+shell", "ps_shell")
            # Wait for background stress task to complete (its output streams onto serial)
            sess.expect("[m2_test] STRESS_PASS", timeout=20.0)
            # Send a fresh command to sync back to prompt cleanly
            net_out = sess.run_cmd("net")
        finally:
            flood_stop.set()
            flood_thread.join(timeout=5.0)

        m_pkt = assert_contains(
            net_out,
            r"PKT: rx_pkts=(\d+) tx_pkts=(\d+) rx_bytes=(\d+) tx_bytes=(\d+) tx_err=\d+ udp_rx=(\d+) udp_tx=(\d+) qos_yields=(\d+)",
            "net_pkt_stats",
        )
        m_pc = assert_contains(
            net_out,
            r"PAGECACHE: pages=(\d+)/(\d+) hits=(\d+) misses=(\d+) evictions=(\d+) served_bytes=(\d+)",
            "pagecache_stats",
        )
        pc_hits = int(m_pc.group(3))
        pc_misses = int(m_pc.group(4))
        pc_evictions = int(m_pc.group(5))
        pc_cached = int(m_pc.group(1))
        pc_max = int(m_pc.group(2))
        if pc_hits == 0 or pc_misses == 0:
            raise RuntimeError(
                f"UnifiedPageCache did not exercise hits+misses: hits={pc_hits} misses={pc_misses} evictions={pc_evictions}"
            )
        # Wave 2b-2: cache cap is dynamic (from Buddy free frames above the low
        # watermark); 512 MiB resolves to the 1024-page cap and the 1050-page
        # big.bin must exercise eviction while never exceeding the dynamic budget.
        if pc_max <= 64 or pc_max > 1024 or pc_cached > pc_max or pc_evictions == 0:
            raise RuntimeError(
                f"UnifiedPageCache dynamic budget invariant failed: cached={pc_cached} max={pc_max} evictions={pc_evictions}"
            )
        if flood_res.get("matched", 0) < 10:
            raise RuntimeError(f"UDP flood echo under load too low: {flood_res}")
        checks["concurrent_stress_and_qos"] = {
            "udp_flood": flood_res,
            "kernel_udp_rx": int(m_pkt.group(5)),
            "kernel_udp_tx": int(m_pkt.group(6)),
            "qos_yields": int(m_pkt.group(7)),
            "page_cache": {
                "cached_pages": int(m_pc.group(1)),
                "max_pages": int(m_pc.group(2)),
                "hits": pc_hits,
                "misses": pc_misses,
                "evictions": pc_evictions,
                "served_bytes": int(m_pc.group(6)),
            },
            "shell_responsive": True,
        }

        # ---- Check 6: Reconnect with SAME image_id (restart NBD server mid-flight) ----
        sess.send_raw("run /rw/bin/m2_test dirty_fd")
        sess.expect("[m2_test] DIRTY_FD_READY")

        # Preserve the qcow2 overlay while restarting the export.
        nbd_srv.stop()
        time.sleep(0.15)
        nbd_srv.start()
        # Resume dirty_fd test by sending newline on stdin
        sess.send_raw("")
        out = sess.expect("ffff> ")
        assert_contains(
            out,
            r"\[m2_test\] DIRTY_FD_RECONNECT_PASS dirty_write=14 dirty_fsync=0 clean_reopen=ok",
            "dirty_fd_reconnect_pass",
        )
        assert_contains(out, r"\[shell\] pid=\d+ exited code=0", "dirty_fd_rc0")
        # Validate the recreated directory after reconnect.
        out_ls = sess.run_cmd("ls /rw/lower/olddir")
        if "ghost.txt" in out_ls:
            raise RuntimeError("Deleted entry returned after reconnect!")
        assert_contains(out_ls, r"fresh\.txt", "post_restart_fresh")
        checks["reconnect_same_image_id"] = {
            "dirty_fd_recovered": True,
            "clean_ro_transparent_reopen": True,
            "directory_recreated": True,
        }

        # ---- Check 7: Anti-mixed-page guard (swap NBD export to DIFFERENT image_id) ----
        nbd_srv.stop()
        time.sleep(0.15)
        # Offline validation of the persisted filesystem, independent of guest cache.
        raw = m2_work_dir / "persisted.ext2"
        subprocess.run(
            [
                QEMU / "qemu-img",
                "convert",
                "-O",
                "raw",
                m2_work_dir / "cow/disk.qcow2",
                raw,
            ],
            check=True,
        )
        subprocess.run(["e2fsck", "-fn", raw], check=True)
        for path, expected in {
            "lower/copyup.txt": b"LOWER-BASE:COPYUP-MUTATED\n",
            "lower/move_dst.txt": b"LOWER-MOVE-SOURCE-DATA\n",
            "dirty_unflushed.txt": b"UNFLUSHED-BEFORE-RESTART\nAFTER-RESTART\n",
        }.items():
            actual = subprocess.check_output(["debugfs", "-R", "cat /" + path, raw])
            if actual != expected:
                raise RuntimeError(f"ext2 persistence failure: {path}: {actual!r}")
        checks["offline_fsck_and_content"] = True
        nbd_srv = PageServer(pack_v2_path, m2_work_dir / "cow2", nbd_port)
        nbd_srv.start()

        out_rec = sess.run_cmd("net reconnect")
        assert_contains(out_rec, r"image_id DRIFT detected!.*-ESTALE", "drift_detected")
        assert_contains(
            out_rec, r"\[shell\] net reconnect failed: errno=-116", "reconnect_estale"
        )

        out_cat = sess.run_cmd("cat /rw/lower/readonly.txt")
        assert_contains(
            out_cat,
            r"\[shell\] cat '/rw/lower/readonly\.txt' failed: errno=-116",
            "refuse_mixed_read",
        )

        out_net_stale = sess.run_cmd("net")
        assert_contains(out_net_stale, r"PAGEFS: .* stale=true", "stale_true")
        assert_contains(out_net_stale, r"PAGECACHE: pages=0/(\d+)", "cache_invalidated")
        checks["anti_mixed_page_guard"] = {
            "v1_image_id": pack_v1.image_id_hex,
            "v2_image_id": pack_v2.image_id_hex,
            "drift_errno": -116,
            "cache_invalidated": True,
            "subsequent_read_rejected": True,
        }

        # Clean shutdown
        sess.send_raw("shutdown")
        sess.expect("[M1] SHUTDOWN_OK")
        qemu_proc.wait(timeout=args.timeout)
    finally:
        if qemu_proc is not None and qemu_proc.poll() is None:
            qemu_proc.kill()
            qemu_proc.wait(timeout=5)
        if sess is not None:
            (os_build_dir / "m2_serial.log").write_text(sess.text(), encoding="utf-8")
        if passt_proc.poll() is None:
            passt_proc.terminate()
            try:
                passt_proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                passt_proc.kill()
                passt_proc.wait(timeout=2)
        passt_sock.unlink(missing_ok=True)
        nbd_srv.stop()

    run_sec = round(time.monotonic() - t_run, 3)
    assert qemu_proc is not None and sess is not None
    if qemu_proc.returncode != 0:
        print(
            f"FAIL: QEMU exited with rc={qemu_proc.returncode}\n--- serial ---\n{sess.text()}",
            file=sys.stderr,
        )
        return 1

    report = {
        "gate": "m2",
        "pass": True,
        "profile": args.profile,
        "spec_sha256": soc_bsp["_generated"]["sha256"],
        "user_build_seconds": user_build_sec,
        "kernel_build_seconds": kern_build_sec,
        "qemu_seconds": run_sec,
        "qemu_exit_code": qemu_proc.returncode,
        "artifacts": {
            "elf": str(elf_out.relative_to(repo)),
            "elf_bytes": elf_out.stat().st_size,
            "elf_sha256": sha256_file(elf_out),
            "bin": str(bin_out.relative_to(repo)),
            "bin_bytes": bin_out.stat().st_size,
            "bin_sha256": sha256_file(bin_out),
            "user_elfs": user_bins,
            "ext2_v1": verify_v1,
            "serial_log": "build/os/m2_serial.log",
        },
        "kernel_audit": fp_audit,
        "checks": checks,
    }
    report_path = os_build_dir / "m2_gate.report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    pc = checks["concurrent_stress_and_qos"]["page_cache"]
    fl = checks["concurrent_stress_and_qos"]["udp_flood"]
    print(
        f"PASS: M2 gate succeeded in {run_sec}s (user {user_build_sec}s, kernel {kern_build_sec}s) | "
        f"kernel={fp_audit['total_instructions']} insns, 0 disallowed FP "
        f"(fp_ctx_save={fp_audit['fp_ctx_symbol_counts']['fp_ctx_save']}, "
        f"fp_ctx_restore={fp_audit['fp_ctx_symbol_counts']['fp_ctx_restore']}) | "
        f"cache hits={pc['hits']} misses={pc['misses']} evictions={pc['evictions']} | "
        f"udp_flood={fl['matched']}/{fl['sent']} | "
        f"bin={bin_out.stat().st_size} B | report={report_path.relative_to(repo)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
