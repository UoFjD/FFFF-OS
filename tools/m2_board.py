"""Board runner and hardware-only AOT-lookup validation entry point.

Default modes assume a baseline bitstream already on the Minisys and reset the
CPU / write DDR only.  ``--aot-lookup`` is the guarded hardware-only lookup
path: it uses build/m3/factorio-m3-lookup.ext2 and the matching
assets/board/minisys_board_top_aotlookup.bit/.ltx, requires
``FFFF_BOARD_LOOKUP_OPT_IN=1`` for real hardware access, never reflashes Flash,
and supports ``--dry-run`` with no UART/JTAG/Vivado/QEMU access.
"""

import argparse
import json
import os
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import termios
import time
import tty
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from tools import aot_lookup_board, vanilla_small
from tools.nbd_cow import image_id
from tools.page_server import PageServer

BOARD_ASSETS = Path(
    os.environ.get("FFFF_BOARD_ASSETS", str(ROOT / "assets/board"))
).resolve()
BOARD_RUNS = ROOT / "build" / "board-runs"
UART = "/dev/serial/by-id/usb-Xilinx_TUL_1234-tul-if01-port0"
IFACE = "enp0s20f0u1u2c2"
BOARD_MAC = "e4:66:e5:82:4f:55"
# SPEC deepsjeng AOT runs take ~2600-3000 s on the 90.9 MHz board.
DEFAULT_LOOKUP_TIMEOUT = 5400.0


def expect(fd, marker=b"ffff> ", timeout=22, log=None):
    deadline = time.monotonic() + timeout
    buf = bytearray()
    while marker not in buf:
        if time.monotonic() > deadline:
            raise TimeoutError(marker)
        if select.select([fd], [], [], 1)[0]:
            data = os.read(fd, 8192)
            if not data:
                raise EOFError("UART disconnected")
            buf.extend(data)
            sys.stdout.buffer.write(data)
            sys.stdout.flush()
            if log is not None:
                log.write(data)
                log.flush()
    return bytes(buf)


def command(fd, line, marker=b"ffff> ", timeout=22):
    for ch in line.encode("ascii") + b"\r":
        os.write(fd, bytes([ch]))
        time.sleep(0.004)
    return expect(fd, marker, timeout)


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def check_user(output, marker):
    check(
        marker in output and b"exited code=0" in output,
        f"missing {marker!r} or clean exit",
    )


def exercise(fd, net):
    boot = expect(fd)
    check(
        b"platform=MINISYS_SOC" in boot and b"backend=PageFS" in boot,
        "board did not mount PageFS at boot",
    )
    command(fd, "free")
    check_user(command(fd, "run /rw/bin/hello m2_lower_nbd"), b"[hello] PASS")
    check_user(command(fd, "run /rw/bin/m2_test ext2"), b"EXT2_PASS")
    command(fd, "run /rw/bin/m2_test udp_echo 8", b"UDP_ECHO_READY count=8")
    remote = (net["board_ip"], net["game_udp_port"])
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(
            socket.SOL_SOCKET, socket.SO_BINDTODEVICE, IFACE.encode() + b"\0"
        )
        sock.bind((net["host_ip"], 0))
        sock.settimeout(3)
        for i in range(8):
            payload = f"USER-UDP-{i}".encode()
            sock.sendto(payload, remote)
            data, addr = sock.recvfrom(1024)
            check(data == b"U:" + payload and addr == remote, f"unexpected reply {i}")
    check_user(expect(fd), b"UDP_ECHO_PASS count=8")
    command(fd, "net")


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group()
    group.add_argument(
        "--serve-small",
        action="store_true",
        help=(
            "host the 192x192 pregenerated Vanilla map from "
            "build/m3/factorio-m3.ext2 and keep PageFS running"
        ),
    )
    group.add_argument(
        "--aot-version",
        action="store_true",
        help="use the M3 ext2 image (192x192 Vanilla base) and run Factorio --version",
    )
    group.add_argument(
        "--aot-lookup",
        action="store_true",
        help=(
            "hardware-only AOT lookup validation using "
            "build/m3/factorio-m3-lookup.ext2 and the lookup bitstream/ltx"
        ),
    )
    parser.add_argument(
        "--lookup-benchmark",
        action="store_true",
        help="(with --aot-lookup) also run the Factorio Vanilla benchmark",
    )
    parser.add_argument(
        "--benchmark-ticks",
        type=int,
        default=vanilla_small.VANILLA_BENCHMARK_TICKS,
        help="(with --lookup-benchmark) benchmark ticks",
    )
    parser.add_argument(
        "--lookup-unaligned",
        action="store_true",
        help="(with --aot-lookup) also run unaligned lookup/baseline AOT dirs",
    )
    parser.add_argument(
        "--lookup-baseline-spec",
        action="store_true",
        help=(
            "(with --aot-lookup) compatibility alias: include baseline+unaligned "
            "SPEC AOT comparison commands"
        ),
    )
    parser.add_argument(
        "--program-bitstream",
        action="store_true",
        help=(
            "(with --aot-lookup) program the lookup bitstream via JTAG before "
            "loading DDR; never writes Flash"
        ),
    )
    parser.add_argument(
        "--build-image",
        action="store_true",
        help="(with --aot-lookup) build the lookup ext2 image before running",
    )
    parser.add_argument("--image", type=Path, default=None, help="lookup ext2 image override")
    parser.add_argument("--bitstream", type=Path, default=None, help="lookup bitstream override")
    parser.add_argument("--ltx", type=Path, default=None, help="lookup probe ltx override")
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_LOOKUP_TIMEOUT,
        help="(with --aot-lookup) per-command UART timeout in seconds",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="(with --aot-lookup) print the hardware plan without any device access",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="(with --aot-lookup --dry-run) print plan JSON",
    )
    return parser


def mode_from_args(args) -> str:
    if args.serve_small:
        return "serve-small"
    if args.aot_version:
        return "aot-version"
    if args.aot_lookup:
        return "aot-lookup"
    return "m2"


def resolve_base_image(mode: str, root: Path = ROOT) -> Path:
    choices = {
        "m2": (
            root / vanilla_small.M2_BASE_EXT2,
            "M2 base ext2 image",
            "run `make m2-gate` first",
        ),
        "aot-version": (
            root / vanilla_small.M3_BASE_EXT2,
            "M3 Factorio ext2 image",
            "build it with tools/m3_gate.py first",
        ),
        "serve-small": (
            root / vanilla_small.SMALL_EXT2,
            "192x192 Vanilla small base ext2 image",
            "build it with tools/m3_gate.py",
        ),
        "aot-lookup": (
            root / aot_lookup_board.LOOKUP_EXT2,
            "hardware AOT lookup board ext2 image",
            "build it with `python3 -B tools/aot_lookup_board.py build-image`",
        ),
    }
    if mode not in choices:
        raise ValueError(f"unknown board mode: {mode}")
    path, label, hint = choices[mode]
    return vanilla_small.require_file(path, label, hint)


def _print_lookup_plan(plan: dict) -> None:
    print(
        "AOT-LOOKUP BOARD DRY RUN (hardware-only; no UART/JTAG/Vivado/Flash/QEMU access)",
        flush=True,
    )
    print(f"image: {plan['image']} (exists={plan['image_exists']})", flush=True)
    print(
        f"bitstream: {plan['bitstream']['path']} "
        f"(exists={plan['bitstream']['exists']})",
        flush=True,
    )
    print(f"ltx: {plan['ltx']['path']} (exists={plan['ltx']['exists']})", flush=True)
    print(
        f"opt-in required for real run: {plan['opt_in_env']}={plan['opt_in_value']}",
        flush=True,
    )
    for item in plan["serial_commands"]:
        print(f"  [{item['label']}] {item['command']}", flush=True)
        print(f"    expect: {', '.join(item['expect'])}", flush=True)


def _check_lookup_output(output: bytes, item: dict) -> None:
    for marker in item["expect"]:
        if marker.encode("utf-8") not in output:
            raise RuntimeError(
                f"lookup command {item['label']} missing marker {marker!r}; "
                f"tail={output[-500:]!r}"
            )
    expected = item.get("expect_checksum")
    if expected is not None:
        match = re.search(rb"(?m)^\s*checksum:\s*(\d+)", output)
        actual = match.group(1).decode("ascii") if match else None
        if actual != expected:
            raise RuntimeError(
                f"lookup command {item['label']} checksum mismatch: "
                f"expected={expected} actual={actual!r}"
            )


def _run_lookup_board(args, plan: dict) -> None:
    check(
        (Path("/sys/class/net") / IFACE / "address").read_text().strip() == BOARD_MAC,
        "unexpected adapter",
    )
    net = json.loads((ROOT / "build/gen/minisys_v1/soc_bsp.json").read_text())["spec"][
        "network"
    ]
    pack = Path(plan["image"])
    vanilla_small.require_file(
        pack,
        "hardware AOT lookup board ext2 image",
        "build it with `python3 -B tools/aot_lookup_board.py build-image`",
    )
    vanilla_small.require_file(
        Path(plan["bitstream"]["path"]),
        "AOT lookup bitstream",
        "expected assets/board/minisys_board_top_aotlookup.bit",
    )
    ltx = vanilla_small.require_file(
        Path(plan["ltx"]["path"]),
        "AOT lookup probe ltx",
        "expected assets/board/minisys_board_top_aotlookup.ltx",
    )
    kernel_bin = vanilla_small.require_file(
        ROOT / vanilla_small.KERNEL_BIN,
        "M2/M3 kernel binary",
        "run `make m2-gate` first",
    )
    bootinfo = vanilla_small.require_file(
        ROOT / vanilla_small.BOOTINFO_BIN,
        "bootinfo.bin",
        "run `make bootinfo` first",
    )
    uart_path = Path(UART)
    if not uart_path.exists():
        raise RuntimeError(f"missing board UART: {uart_path}")
    base_id = image_id(pack)
    BOARD_RUNS.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="lookup-board-", dir=BOARD_RUNS))
    shutil.copy2(ltx, run / "minisys_board_top.ltx")
    print(f"Lookup test outputs: {run}", flush=True)
    print(
        f"Lookup image: {pack} id={base_id[:16]} cow={run / 'cow'} "
        f"bitstream={plan['bitstream']['path']} ltx={ltx}",
        flush=True,
    )
    nbd = PageServer(pack, run / "cow", net["nbd_port"], net["host_ip"])
    fd = os.open(uart_path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    old = termios.tcgetattr(fd)
    try:
        tty.setraw(fd)
        cfg = termios.tcgetattr(fd)
        cfg[4] = cfg[5] = termios.B115200
        termios.tcsetattr(fd, termios.TCSAFLUSH, cfg)
        if args.program_bitstream:
            with (run / "program.log").open("w") as log:
                subprocess.run(
                    [
                        "vivado",
                        "-mode",
                        "batch",
                        "-nojournal",
                        "-log",
                        str(run / "program_vivado.log"),
                        "-source",
                        str(ROOT / "tools/vivado/program_rmii_probe.tcl"),
                        "-tclargs",
                        str(Path(plan["bitstream"]["path"])),
                    ],
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    cwd=run,
                    check=True,
                    timeout=180,
                )
            # Let the Flash-resident FFSP kernel finish auto-booting before
            # starting the single-client PageFS server.  Otherwise that old
            # kernel can occupy the PageFS connection across the JTAG CPU
            # reset, leaving the freshly loaded kernel unable to mount /rw.
            flash_boot = expect(fd, timeout=30)
            (run / "flash-boot.log").write_bytes(flash_boot)
        nbd.start()
        with (run / "load.log").open("w") as log:
            subprocess.run(
                [
                    "vivado",
                    "-mode",
                    "batch",
                    "-source",
                    ROOT / "tools/vivado/jtag_load_ddr.tcl",
                    "-tclargs",
                    kernel_bin,
                    "0",
                    "run",
                    bootinfo,
                    str(0x1FF000),
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
                cwd=run,
                check=True,
                timeout=120,
            )
        boot = expect(fd, timeout=30)
        (run / "boot.log").write_bytes(boot)
        check(
            b"backend=PageFS" in boot and base_id[:16].encode() in boot,
            "lookup board did not mount PageFS image",
        )
        (run / "free.out").write_bytes(command(fd, "free", timeout=10))
        (run / "net.out").write_bytes(command(fd, "net", timeout=10))
        results = []
        for item in plan["serial_commands"]:
            print(f"RUN [{item['label']}] {item['command']}", flush=True)
            t0 = time.monotonic()
            out = command(fd, item["command"], timeout=args.timeout)
            elapsed = time.monotonic() - t0
            out_path = run / f"{item['label']}.out"
            out_path.write_bytes(out)
            _check_lookup_output(out, item)
            rec = {
                "label": item["label"],
                "command": item["command"],
                "seconds": round(elapsed, 3),
                "output_file": str(out_path),
                "clean_exit": True,
            }
            results.append(rec)
            print(
                f"PASS [{item['label']}] seconds={elapsed:.3f} out={out_path}",
                flush=True,
            )
        report = {
            "mode": "aot-lookup",
            "hardware_only": True,
            "result": "PASS",
            "image": str(pack),
            "image_id_hex": base_id,
            "bitstream": plan["bitstream"],
            "ltx": plan["ltx"],
            "results": results,
        }
        (run / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        print(f"PASS AOT lookup board validation report={run / 'report.json'}", flush=True)
    finally:
        termios.tcsetattr(fd, termios.TCSANOW, old)
        os.close(fd)
        nbd.stop()
        check(image_id(pack) == base_id, "lookup base image modified")


def main():
    parser = build_parser()
    args = parser.parse_args()
    mode = mode_from_args(args)
    if args.dry_run and mode != "aot-lookup":
        parser.error("--dry-run is only supported with --aot-lookup")
    lookup_only = (
        args.lookup_benchmark
        or args.lookup_unaligned
        or args.lookup_baseline_spec
        or args.program_bitstream
        or args.build_image
        or args.image is not None
        or args.bitstream is not None
        or args.ltx is not None
        or args.dry_run
        or args.json
        or args.timeout != DEFAULT_LOOKUP_TIMEOUT
    )
    if not args.aot_lookup and lookup_only:
        parser.error("lookup options require --aot-lookup")
    if args.aot_lookup:
        if args.lookup_benchmark and args.benchmark_ticks <= 0:
            parser.error("--benchmark-ticks must be positive")
        if args.build_image and not args.dry_run:
            aot_lookup_board.build_lookup_image(ROOT, args.image)
        plan = aot_lookup_board.build_lookup_plan(
            ROOT,
            image=args.image,
            board_assets=BOARD_ASSETS,
            bitstream=args.bitstream,
            ltx=args.ltx,
            benchmark=args.lookup_benchmark,
            benchmark_ticks=args.benchmark_ticks,
            unaligned=args.lookup_unaligned or args.lookup_baseline_spec,
            baseline_spec=False,
            program_bitstream=args.program_bitstream,
        )
        if args.dry_run:
            if args.json:
                print(json.dumps(plan, indent=2))
            else:
                _print_lookup_plan(plan)
            return
        try:
            aot_lookup_board.require_lookup_opt_in()
        except RuntimeError as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            raise SystemExit(2)
        if not plan["image_exists"]:
            raise RuntimeError(
                f"missing lookup image {plan['image']}; build it with "
                "`python3 -B tools/aot_lookup_board.py build-image`"
            )
        if not plan["bitstream"]["exists"] or not plan["ltx"]["exists"]:
            raise RuntimeError(
                "missing lookup bitstream/ltx: expected "
                f"{plan['bitstream']['path']} and {plan['ltx']['path']} "
                "(do not substitute baseline bitstream/ltx)"
            )
        _run_lookup_board(args, plan)
        return
    check(
        (Path("/sys/class/net") / IFACE / "address").read_text().strip() == BOARD_MAC,
        "unexpected adapter",
    )
    net = json.loads((ROOT / "build/gen/minisys_v1/soc_bsp.json").read_text())["spec"][
        "network"
    ]
    pack = resolve_base_image(mode_from_args(args))
    kernel_bin = vanilla_small.require_file(
        ROOT / vanilla_small.KERNEL_BIN,
        "M2/M3 kernel binary",
        "run `make m2-gate` first",
    )
    bootinfo = vanilla_small.require_file(
        ROOT / vanilla_small.BOOTINFO_BIN, "bootinfo.bin", "run `make bootinfo` first"
    )
    uart_path = Path(UART)
    if not uart_path.exists():
        raise RuntimeError(f"missing board UART: {uart_path}")
    base_id = image_id(pack)
    BOARD_RUNS.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="m2-board-", dir=BOARD_RUNS))
    ltx = vanilla_small.require_file(
        BOARD_ASSETS / "minisys_board_top.ltx",
        "board debug probes file",
        "see README.md assets section",
    )
    shutil.copy2(ltx, run / "minisys_board_top.ltx")
    print(f"Test outputs: {run}", flush=True)
    print(
        f"Base image: {pack} id={base_id[:16]} cow={run / 'cow'}",
        flush=True,
    )
    nbd = PageServer(pack, run / "cow", net["nbd_port"], net["host_ip"])
    fd = os.open(uart_path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    old = termios.tcgetattr(fd)
    try:
        tty.setraw(fd)
        cfg = termios.tcgetattr(fd)
        cfg[4] = cfg[5] = termios.B115200
        termios.tcsetattr(fd, termios.TCSAFLUSH, cfg)
        nbd.start()
        with (run / "load.log").open("w") as log:
            subprocess.run(
                [
                    "vivado",
                    "-mode",
                    "batch",
                    "-source",
                    ROOT / "tools/vivado/jtag_load_ddr.tcl",
                    "-tclargs",
                    kernel_bin,
                    "0",
                    "run",
                    bootinfo,
                    str(0x1FF000),
                ],
                stdout=log,
                stderr=subprocess.STDOUT,
                cwd=run,
                check=True,
                timeout=120,
            )
        if args.aot_version or args.serve_small:
            boot = expect(fd)
            check(
                b"backend=PageFS" in boot and base_id[:16].encode() in boot, "M3 mount"
            )
            start = time.monotonic()
            if args.serve_small:
                out = command(
                    fd,
                    vanilla_small.server_command(net["game_udp_port"]),
                    b"to(InGame)",
                    timeout=1200,
                )
                check(b"Hosting game at IP ADDR" in out, "missing server announcement")
                check(
                    f"Loading map /rw/saves/{vanilla_small.VANILLA_SAVE_NAME}".encode()
                    in out,
                    "wrong save loaded (expected vanilla.zip)",
                )
                print(
                    f"READY Vanilla 192x192 seconds {time.monotonic() - start:.3f}",
                    flush=True,
                )
                command(fd, "ps")
                command(fd, "free")
            else:
                check_user(
                    command(fd, "run /rw/bin/aot_runner --version", timeout=150),
                    b"Version: 2.1.24",
                )
                print(
                    f"PASS version seconds {time.monotonic() - start:.3f}", flush=True
                )
            command(fd, "net")
            if args.serve_small:
                try:
                    while nbd.front.poll() is None:
                        if select.select([fd], [], [], 5)[0]:
                            data = os.read(fd, 8192)
                            if not data:
                                break
                            sys.stdout.buffer.write(data)
                            sys.stdout.flush()
                except KeyboardInterrupt:
                    print("\n[board] Interrupted; stopping PageFS", flush=True)
        else:
            exercise(fd, net)
            print("PASS M2 board")
    finally:
        termios.tcsetattr(fd, termios.TCSANOW, old)
        os.close(fd)
        nbd.stop()
        check(image_id(pack) == base_id, "base image modified")


if __name__ == "__main__":
    main()
