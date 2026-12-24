#!/usr/bin/env python3
"""Live multiplayer join test: real x86_64 Factorio 2.1.24 host client joining
FFFF-OS (512 MiB QEMU RV64 + native Rust/ASM AOT Runtime) hosting the canonical
192x192 pregenerated Vanilla save over the configured UDP game port via unprivileged passt.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools import vanilla_small
from tools.m1_gate import SerialSession, assert_contains, build_env, sha256_file
from tools.m2_gate import pick_free_udp_port, wait_unix_socket
from tools.nbd_cow import image_id
from tools.page_server import PageServer


def validate_stamp(stamp: dict[str, Any], save_sha256: str) -> None:
    if stamp.get("save_rel") != str(vanilla_small.VANILLA_PREGEN_SAVE):
        raise RuntimeError(
            f"M3 ext2 stamp targets {stamp.get('save_rel')!r}, expected "
            f"{str(vanilla_small.VANILLA_PREGEN_SAVE)!r}; rebuild with tools/m3_gate.py"
        )
    if stamp.get("save_sha256") != save_sha256:
        raise RuntimeError(
            "M3 ext2 was not built from the current 192x192 pregenerated Vanilla save; "
            "rebuild with tools/m3_gate.py"
        )


def main() -> int:
    repo = REPO_ROOT
    env = build_env(repo)

    kernel_elf = repo / vanilla_small.KERNEL_ELF
    pack_path = repo / vanilla_small.M3_BASE_EXT2
    stamp_path = repo / "build" / "m3" / "factorio-m3.ext2.stamp.json"
    client_bin = repo / vanilla_small.HOST_CLIENT_BIN
    client_data = repo / vanilla_small.HOST_CLIENT_DIR / "data"
    qemu = repo / "tools" / "bin" / "qemu-system-riscv64"
    save_zip = repo / vanilla_small.VANILLA_PREGEN_SAVE

    for path, label in (
        (kernel_elf, "M2/M3 kernel ELF"),
        (pack_path, "M3 Factorio ext2 image"),
        (stamp_path, "M3 ext2 stamp"),
        (client_bin, "x86_64 host Factorio client (set FFFF_FACTORIO_CLIENT)"),
        (save_zip, "192x192 pregenerated Vanilla save"),
    ):
        vanilla_small.require_file(path, label)
    if not client_data.is_dir():
        raise RuntimeError(f"Missing host Factorio data directory: {client_data}")

    bsp = json.loads(
        (repo / "build" / "gen" / "minisys_v1" / "soc_bsp.json").read_text(
            encoding="utf-8"
        )
    )
    nbd_port = int(bsp["spec"]["network"]["nbd_port"])
    game_udp_port = int(bsp["spec"]["network"]["game_udp_port"])
    save_sha256 = sha256_file(save_zip)
    raw_stamp = json.loads(stamp_path.read_text(encoding="utf-8"))
    stamp = raw_stamp.get("stamp", raw_stamp)
    validate_stamp(stamp, save_sha256)
    image_id_hex = raw_stamp.get("image_id_hex", stamp.get("image_id_hex"))

    if image_id(pack_path) != image_id_hex:
        raise RuntimeError("M3 ext2 image changed since build")
    run_dir = repo / "build" / "m3" / "client_join_run"
    if run_dir.exists():
        shutil.rmtree(run_dir)
    client_write = run_dir / "client_write"
    client_mods = run_dir / "client_mods"
    run_dir.mkdir(parents=True, exist_ok=True)
    client_write.mkdir(parents=True)
    client_mods.mkdir(parents=True)

    # Vanilla mod-list matching FFFF-OS server (`core` + `base` only).
    (client_mods / "mod-list.json").write_text(
        json.dumps(vanilla_small.mod_list(), indent=2),
        encoding="utf-8",
    )
    # Pre-populate player-data.json so client has a username without interactive modal prompts.
    (client_write / "player-data.json").write_text(
        json.dumps(
            {
                "service-username": "ffff_player",
                "latest-multiplayer-connections": [],
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    client_cfg = run_dir / "client-config.ini"
    client_cfg.write_text(
        f"[path]\nread-data={client_data}\nwrite-data={client_write}\n"
        "[other]\ncheck-updates=false\n"
        "[sound]\nmaster-volume=0\n"
        "[graphics]\nfull-screen=false\n",
        encoding="utf-8",
    )

    nbd_srv = PageServer(pack_path, run_dir / "cow", nbd_port)
    nbd_srv.start()

    host_udp_port = pick_free_udp_port()
    passt_sock = Path(f"/tmp/ffff_m3_join_passt_{os.getpid()}.sock")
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
    client_proc = None
    sess: SerialSession | None = None
    client_lines: list[str] = []
    client_lock = threading.Lock()
    client_in_game = threading.Event()
    client_downloaded = threading.Event()
    client_connected = threading.Event()
    client_desync = threading.Event()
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
        sess = SerialSession(qemu_proc, timeout=120.0)
        boot_out = sess.expect("ffff> ", timeout=20.0)
        assert_contains(boot_out, r"backend=PageFS", "PageFS mount")
        print(
            "[JOIN] FFFF-OS booted in 512 MiB QEMU; launching 192x192 Vanilla server...",
            flush=True,
        )

        srv_cmd = vanilla_small.server_command(game_udp_port)
        sess.send_raw(srv_cmd)
        sess.expect("ffff> ", timeout=10.0)
        srv_boot = sess.expect("Hosting game at IP ADDR", timeout=100.0)
        srv_boot += sess.expect(
            "changing state from(CreatingGame) to(InGame)", timeout=15.0
        )
        assert_contains(
            srv_boot,
            re.escape(vanilla_small.LOADING_MARKER),
            "Vanilla 192x192 save loaded",
        )
        print(
            f"[JOIN] FFFF-OS server is InGame on UDP {game_udp_port} "
            f"(host forward 127.0.0.1:{host_udp_port})! "
            "Launching real x86_64 Factorio 2.1.24 client...",
            flush=True,
        )

        # Launch real x86_64 Factorio 2.1.24 host client
        client_cmd = [
            str(client_bin),
            "-c",
            str(client_cfg),
            "--mod-directory",
            str(client_mods),
            "--disable-audio",
            "--force-graphics-preset",
            "very-low",
            "--window-size",
            "640x360",
            "--mp-connect",
            f"127.0.0.1:{host_udp_port}",
        ]
        client_proc = subprocess.Popen(
            client_cmd,
            cwd=str(run_dir),
            env=os.environ.copy(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )

        def pump_client() -> None:
            assert client_proc is not None and client_proc.stdout is not None
            for line in client_proc.stdout:
                with client_lock:
                    client_lines.append(line)
                if (
                    "Multiplayer desynchronisation" in line
                    or "heuristic CRC mismatch" in line
                ):
                    client_desync.set()
                    print(f"[CLIENT] {line.strip()}", flush=True)
                elif (
                    "ConnectionAcceptOrDeny" in line
                    or "Changing state from(Connecting) to(ConnectedWaitingForMap)"
                    in line
                    or "from(Connecting) to(Connected" in line
                ):
                    client_connected.set()
                    print(f"[CLIENT] {line.strip()}", flush=True)
                elif (
                    "Finished downloading map" in line
                    or "ConnectedLoadingMap" in line
                    or "CatchingUp" in line
                ):
                    client_downloaded.set()
                    print(f"[CLIENT] {line.strip()}", flush=True)
                elif "to(InGame)" in line:
                    client_in_game.set()
                    print(f"[CLIENT] {line.strip()}", flush=True)
                elif (
                    "Error" in line
                    or "Refused" in line
                    or "Disconnected" in line
                    or "Failed" in line
                ):
                    print(f"[CLIENT] {line.strip()}", flush=True)

        t_cli = threading.Thread(target=pump_client, daemon=True)
        t_cli.start()

        # Continuously drain QEMU serial while waiting up to 150s for client to download the small map & enter InGame!
        deadline = time.monotonic() + 150.0
        while time.monotonic() < deadline:
            sess._read_more(time.monotonic() + 0.2)
            cur_text = sess.text()
            for bad in ("[M-PANIC]", "[S-PANIC]", "UNIMPLEMENTED import", "[FAULT]"):
                if bad in cur_text:
                    raise RuntimeError(
                        f"Server error {bad!r} during client join!\n--- server ---\n{cur_text[-3000:]}"
                    )
            if (
                "Multiplayer desynchronisation" in cur_text
                or "heuristic CRC mismatch" in cur_text
            ):
                raise RuntimeError(
                    f"Server desynchronisation during client join!\n--- server ---\n{cur_text[-3000:]}"
                )
            if client_desync.is_set():
                with client_lock:
                    cli_tail = "".join(client_lines[-40:])
                raise RuntimeError(
                    f"Client reported desynchronisation!\n--- client tail ---\n{cli_tail}"
                )
            if client_in_game.is_set():
                break
            if client_proc.poll() is not None:
                break

        if not client_in_game.is_set():
            with client_lock:
                cli_tail = "".join(client_lines[-40:])
            raise RuntimeError(
                f"Client did not reach InGame (connected={client_connected.is_set()}, "
                f"downloaded={client_downloaded.is_set()}, rc={client_proc.poll()})!\n"
                f"--- client tail ---\n{cli_tail}\n"
                f"--- server tail ---\n{sess.text()[-2500:]}"
            )

        print(
            "[JOIN] REAL HOST FACTORIO 2.1.24 CLIENT REACHED InGame ON FFFF-OS 192x192 VANILLA SERVER!!",
            flush=True,
        )
        # Hold multiplayer session live for 5 seconds while exchanging heartbeats/ticks.
        hold_end = time.monotonic() + 5.0
        while time.monotonic() < hold_end:
            sess._read_more(time.monotonic() + 0.2)
            if client_desync.is_set():
                with client_lock:
                    cli_tail = "".join(client_lines[-40:])
                raise RuntimeError(
                    f"Client reported desynchronisation!\n--- client tail ---\n{cli_tail}"
                )
            if (
                "Multiplayer desynchronisation" in sess.text()
                or "heuristic CRC mismatch" in sess.text()
            ):
                raise RuntimeError(
                    f"Server desynchronisation during hold!\n--- server ---\n{sess.text()[-3000:]}"
                )

        # Snapshot live FFFF-OS shell ps & free while real client is connected!
        ps_out = sess.run_cmd("ps", timeout=15.0)
        free_out = sess.run_cmd("free", timeout=15.0)
        print("[JOIN] Live FFFF-OS ps & free while client InGame:", flush=True)
        print(ps_out + free_out, flush=True)

        # Disconnect client cleanly
        client_proc.send_signal(signal.SIGINT)
        try:
            client_proc.wait(timeout=15.0)
        except subprocess.TimeoutExpired:
            client_proc.terminate()
            client_proc.wait(timeout=5.0)

        # Drain server disconnect logs briefly, then stop & shutdown cleanly
        drain_end = time.monotonic() + 2.0
        while time.monotonic() < drain_end:
            sess._read_more(time.monotonic() + 0.2)

        stop_out = sess.run_cmd("stop", timeout=15.0)
        assert_contains(stop_out, r"stopped pid=", "stop server cleanly")
        sess.send_raw("shutdown")
        qemu_proc.wait(timeout=10.0)

        elapsed = time.monotonic() - t0
        srv_log = sess.text()
        with client_lock:
            cli_log = "".join(client_lines)

        assert_contains(
            srv_log,
            re.escape(vanilla_small.LOADING_MARKER),
            "server loaded vanilla.zip",
        )
        if (
            "Multiplayer desynchronisation" in srv_log
            or "heuristic CRC mismatch" in srv_log
        ):
            raise RuntimeError(
                f"Server reported desynchronisation!\n--- server ---\n{srv_log[-3000:]}"
            )
        if (
            "Multiplayer desynchronisation" in cli_log
            or "heuristic CRC mismatch" in cli_log
        ):
            raise RuntimeError(
                f"Client reported desynchronisation!\n--- client ---\n{cli_log[-3000:]}"
            )
        server_saw_join = (
            "processed PlayerJoinGame" in srv_log
            or "joined the game" in srv_log
            or "adding peer" in srv_log
        )
        if not server_saw_join:
            raise RuntimeError(
                f"Server did not record client join!\n--- server ---\n{srv_log[-3000:]}"
            )

        (repo / "build" / "m3" / "client_join_server.log").write_text(
            srv_log, encoding="utf-8"
        )
        (repo / "build" / "m3" / "client_join_client.log").write_text(
            cli_log, encoding="utf-8"
        )

        report: dict[str, Any] = {
            "result": "PASS",
            "elapsed_s": round(elapsed, 3),
            "host_udp_port": host_udp_port,
            "server_port": game_udp_port,
            "save_rel": str(vanilla_small.VANILLA_PREGEN_SAVE),
            "save_sha256": save_sha256,
            "map_size": vanilla_small.VANILLA_MAP_SIZE,
            "client_connected": client_connected.is_set(),
            "client_downloaded": client_downloaded.is_set(),
            "client_in_game": client_in_game.is_set(),
            "server_saw_join": server_saw_join,
            "desync": False,
            "server_free_out": free_out.strip(),
        }
        rep_path = repo / "build" / "m3" / "client_join.report.json"
        rep_path.write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(
            f"PASS: Real Factorio 2.1.24 client joined FFFF-OS 192x192 Vanilla server "
            f"in {elapsed:.2f}s | report={rep_path}",
            flush=True,
        )
        return 0
    except Exception:
        if sess is not None:
            try:
                (repo / "build" / "m3" / "client_join_server.log").write_text(
                    sess.text(), encoding="utf-8"
                )
            except Exception:
                pass
        with client_lock:
            if client_lines:
                try:
                    (repo / "build" / "m3" / "client_join_client.log").write_text(
                        "".join(client_lines), encoding="utf-8"
                    )
                except Exception:
                    pass
        raise
    finally:
        if client_proc is not None and client_proc.poll() is None:
            client_proc.kill()
            client_proc.wait()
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
