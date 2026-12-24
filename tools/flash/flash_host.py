#!/usr/bin/env python3
"""Serial protocol host for the Minisys flash writer probe bitstream."""

from __future__ import annotations

import os
import select
import termios
import time
import tty

PORT = "/dev/serial/by-id/usb-Xilinx_TUL_1234-tul-if01-port0"


class FlashHost:
    def __init__(self, baud: int = termios.B230400):
        self.fd = os.open(PORT, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        self.old = termios.tcgetattr(self.fd)
        try:
            tty.setraw(self.fd)
            cfg = termios.tcgetattr(self.fd)
            cfg[4] = cfg[5] = baud
            termios.tcsetattr(self.fd, termios.TCSAFLUSH, cfg)
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        try:
            termios.tcsetattr(self.fd, termios.TCSANOW, self.old)
        finally:
            os.close(self.fd)

    def write(self, data: bytes) -> None:
        os.write(self.fd, data)

    def read_exact(self, n: int, timeout: float = 5.0) -> bytes:
        buf = bytearray()
        end = time.monotonic() + timeout
        while len(buf) < n:
            rem = end - time.monotonic()
            if rem <= 0:
                raise TimeoutError(
                    f"timeout waiting {n} bytes got {len(buf)} {bytes(buf[:32]).hex()}"
                )
            if select.select([self.fd], [], [], min(rem, 0.2))[0]:
                b = os.read(self.fd, n - len(buf))
                if not b:
                    raise EOFError("UART disconnected")
                buf.extend(b)
        return bytes(buf)

    def read_some(self, timeout: float = 0.5) -> bytes:
        buf = bytearray()
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if select.select([self.fd], [], [], 0.05)[0]:
                b = os.read(self.fd, 4096)
                if not b:
                    break
                buf.extend(b)
        return bytes(buf)


def id_cmd(host: FlashHost) -> bytes:
    host.write(b"I")
    r = host.read_exact(4, 3.0)
    if r[3:4] != b"K":
        raise RuntimeError(f"bad ID response {r.hex()}")
    return r[:3]


def cmd_erase(host: FlashHost, addr: int, timeout: float = 30.0) -> None:
    host.write(b"E" + int(addr).to_bytes(3, "big"))
    r = host.read_exact(1, timeout)
    if r != b"K":
        raise RuntimeError(f"erase 0x{addr:06x} failed: {r!r}")


def cmd_page(host: FlashHost, addr: int, data: bytes, timeout: float = 5.0) -> None:
    if len(data) != 256:
        raise ValueError("flash page must be 256 bytes")
    host.write(b"P" + int(addr).to_bytes(3, "big") + data)
    r = host.read_exact(1, timeout)
    if r != b"K":
        raise RuntimeError(f"page 0x{addr:06x} failed: {r!r}")


def cmd_read(host: FlashHost, addr: int, timeout: float = 5.0) -> bytes:
    host.write(b"R" + int(addr).to_bytes(3, "big"))
    r = host.read_exact(257, timeout)
    if r[256:257] != b"K":
        raise RuntimeError(f"read 0x{addr:06x} bad trailer {r[256:].hex()}")
    return r[:256]
