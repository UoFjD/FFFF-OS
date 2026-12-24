"""IPv4 PageFS front end with a private Unix socket to qcow2."""

import argparse
import atexit
import os
import select
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from tools.nbd_cow import export_command, wal_path

ROOT = Path(__file__).resolve().parents[1]


def build_server():
    out = ROOT / "build/pagefs"
    out.mkdir(exist_ok=True)
    abi_out = ROOT / "build/abi_gen"
    abi_out.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [sys.executable, "-B", ROOT / "tools/abi_gen.py", "--out", abi_out],
        cwd=ROOT,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    sources = list((ROOT / "tools/pagefs").glob("*.rs"))
    sources += [
        ROOT / "os/src/fs/page_wire.rs",
        ROOT / "os/src/errno.rs",
        ROOT / "abi/ffff_abi.json",
        abi_out / "ffff_abi.rs",
    ]
    binary = out / "server"
    if not binary.exists() or any(
        p.stat().st_mtime_ns > binary.stat().st_mtime_ns for p in sources
    ):
        with tempfile.TemporaryDirectory(dir=out) as tmp:
            target = Path(tmp) / "server"
            env = os.environ.copy()
            env["OUT_DIR"] = str(abi_out)
            subprocess.run(
                [
                    ROOT / "toolchains/rust/bin/rustc",
                    "--edition=2021",
                    "-O",
                    ROOT / "tools/pagefs/main.rs",
                    "-o",
                    target,
                ],
                check=True,
                env=env,
            )
            target.replace(binary)
    return binary


class PageServer:
    def __init__(self, base, run, port, bind="127.0.0.1", fault=None):
        self.base, self.run, self.port, self.bind = base, run, port, bind
        self.fault = fault
        self.backend = self.front = self.tmp = None

    def start(self):
        binary = build_server()
        cmd = export_command(self.base, self.run, self.port, self.bind)
        identity = (self.run / "base.id").read_text().splitlines()[0]
        self.tmp = tempfile.TemporaryDirectory(dir=ROOT / "build", prefix="pg-")
        sock = Path(self.tmp.name) / "nbd"
        atexit.register(self.stop)
        try:
            self.backend = subprocess.Popen(
                [
                    cmd[0],
                    "--socket",
                    sock,
                    "--cache=writeback",
                    "--format=qcow2",
                    self.run / "disk.qcow2",
                ]
            )
            for _ in range(200):
                if self.backend.poll() is not None:
                    raise RuntimeError("private qemu-nbd failed")
                if sock.exists():
                    break
                time.sleep(0.01)
            env = os.environ.copy()
            env.pop("FFFF_PAGEFS_FAULT", None)
            if self.fault:
                env["FFFF_PAGEFS_FAULT"] = self.fault
            self.front = subprocess.Popen(
                [
                    binary,
                    sock,
                    f"{self.bind}:{int(self.port)}",
                    identity,
                    str(wal_path(self.run)),
                ],
                stdout=subprocess.PIPE,
                env=env,
            )
            if (
                not select.select([self.front.stdout], [], [], 5)[0]
                or self.front.stdout.readline() != b"PageFS ready\n"
            ):
                raise RuntimeError("PageFS did not start")
        except BaseException:
            self.stop()
            raise

    def stop(self, hard=False):
        atexit.unregister(self.stop)
        for p in (self.front, self.backend):
            if p is not None:
                if p.poll() is None:
                    if hard:
                        p.kill()
                    else:
                        p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(timeout=5)
                if p.stdout is not None:
                    p.stdout.close()
        self.front = self.backend = None
        if self.tmp:
            self.tmp.cleanup()
            self.tmp = None


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("run", type=Path)
    parser.add_argument(
        "--bind", choices=["127.0.0.1", "10.77.0.1"], default="127.0.0.1"
    )
    parser.add_argument("--port", type=int, default=10820)
    args = parser.parse_args()
    service = PageServer(args.base, args.run, args.port, args.bind)
    service.start()
    try:
        raise SystemExit(service.front.wait())
    finally:
        service.stop()
