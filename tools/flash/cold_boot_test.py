#!/usr/bin/env python3
"""Boot the board from SPI flash and capture the Minisys UART boot log."""

from __future__ import annotations

import os
import select
import subprocess
import sys
import termios
import time
import tty
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from flash_host import PORT

REPO = Path(__file__).resolve().parents[2]
OUT = REPO / "build/flash/cold_boot_serial.log"


def main() -> int:
    OUT.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(PORT, os.O_RDONLY | os.O_NOCTTY | os.O_NONBLOCK)
    orig = termios.tcgetattr(fd)
    try:
        tty.setraw(fd)
        cfg = termios.tcgetattr(fd)
        cfg[4] = cfg[5] = termios.B115200
        termios.tcsetattr(fd, termios.TCSAFLUSH, cfg)
        proc = subprocess.Popen(
            [
                "bash",
                "-lc",
                "source ~/.bashrc.d/vivado.sh && vivado -mode batch -nojournal "
                f"-log {OUT.parent / 'boot_flash_cold.log'} -source {REPO / 'tools/flash/boot_flash.tcl'}",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )
        buf = bytearray()
        end = time.monotonic() + 25
        with OUT.open("wb") as f:
            while time.monotonic() < end:
                if select.select([fd], [], [], 0.2)[0]:
                    b = os.read(fd, 8192)
                    if b:
                        buf.extend(b)
                        f.write(b)
                        f.flush()
                        sys.stdout.buffer.write(b)
                        sys.stdout.flush()
        rc = proc.wait(timeout=30)
        print(f"\n--- cold_boot_test rc={rc} bytes={len(buf)} ---")
        return rc
    finally:
        termios.tcsetattr(fd, termios.TCSANOW, orig)
        os.close(fd)


if __name__ == "__main__":
    raise SystemExit(main())
