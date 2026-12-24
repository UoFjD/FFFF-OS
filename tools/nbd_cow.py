"""Single-writer IPv4 NBD export backed by an immutable ext2 image."""

import argparse
import hashlib
import os
import subprocess
from pathlib import Path

QEMU = Path(__file__).resolve().parents[1] / "toolchains/qemu-tools"


def image_id(base):
    with base.open("rb") as f:
        f.seek(1024)
        sb = f.read(1024)
        if sb[56:58] != b"\x53\xef" or int.from_bytes(sb[24:28], "little") != 2:
            raise ValueError("expected a 4 KiB ext2 image")
        f.seek(0)
        return hashlib.sha256(
            sb[104:120] + hashlib.file_digest(f, "sha256").digest()
        ).hexdigest()


def wal_path(run):
    """Sidecar WAL/redo file paired with `<run>/disk.qcow2` (DEC-1)."""
    return Path(run) / "disk.wal"


def export_command(base, run, port, bind="127.0.0.1"):
    if bind not in ("127.0.0.1", "10.77.0.1"):
        raise ValueError("unexpected IPv4 bind address")
    base = base.resolve(strict=True)
    identity = image_id(base)
    disk = run / "disk.qcow2"
    manifest = run / "base.id"
    if not run.exists():
        run.mkdir(parents=True)
        subprocess.run(
            [
                QEMU / "qemu-img",
                "create",
                "-q",
                "-f",
                "qcow2",
                "-o",
                "cluster_size=4096",
                "-F",
                "raw",
                "-b",
                base,
                disk,
            ],
            check=True,
        )
        manifest.write_text(identity + "\n" + str(base) + "\n")
    elif manifest.read_text().splitlines() != [identity, str(base)]:
        raise ValueError("overlay/base mismatch")
    return [
        str(QEMU / "qemu-nbd"),
        "--persistent",
        "--shared=1",
        "--bind",
        bind,
        "--port",
        str(port),
        "--description",
        "ffff:" + identity,
        "--cache=writeback",
        "--discard=unmap",
        "--format=qcow2",
        str(disk),
    ]


class CowServer:
    def __init__(self, base, run, port, bind="127.0.0.1"):
        self.args = base, run, port, bind
        self.proc = None

    def start(self):
        import atexit

        self.proc = subprocess.Popen(export_command(*self.args))
        atexit.register(self.stop)
        import socket
        import time

        _, _, port, bind = self.args
        for _ in range(200):
            if self.proc.poll() is not None:
                raise RuntimeError("NBD export failed")
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
                sock.settimeout(2)
                try:
                    sock.connect((bind, port))
                except ConnectionRefusedError:
                    time.sleep(0.01)
                    continue
                if sock.recv(8, socket.MSG_WAITALL) != b"NBDMAGIC":
                    raise RuntimeError("invalid greeting")
                return
        raise TimeoutError("NBD server startup")

    def stop(self):
        if self.proc is not None:
            self.proc.terminate()
            self.proc.wait(timeout=5)
            self.proc = None


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument(
        "run", type=Path, help="new directory or matching previous export"
    )
    parser.add_argument(
        "--bind", choices=["127.0.0.1", "10.77.0.1"], default="127.0.0.1"
    )
    parser.add_argument("--port", type=int, default=10820)
    args = parser.parse_args()
    command = export_command(args.base, args.run, args.port, args.bind)
    os.execv(command[0], command)
