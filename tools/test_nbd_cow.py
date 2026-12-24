"""Exercise qemu-nbd over IPv4 with an isolated scratch filesystem."""

import socket
import struct
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from nbd_cow import QEMU, export_command, image_id


def recv(s, length):
    data = bytearray()
    while len(data) < length:
        chunk = s.recv(length - len(data))
        if not chunk:
            raise EOFError()
        data.extend(chunk)
    return bytes(data)


@contextmanager
def server(cmd):
    p = subprocess.Popen(cmd)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.terminate()
        p.wait(timeout=5)


def connect(p, port, identity, size):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(5)
    for _ in range(100):
        if p.poll() is not None:
            raise RuntimeError("qemu-nbd exited")
        try:
            s.connect(("127.0.0.1", port))
            break
        except (ConnectionRefusedError, ConnectionAbortedError):
            s.close()
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            s.settimeout(5)
            time.sleep(0.02)
    else:
        raise TimeoutError()
    magic, flags = struct.unpack(">16sH", recv(s, 18))
    assert magic == b"NBDMAGICIHAVEOPT" and flags & 1
    payload = struct.pack(">IHHH", 0, 2, 2, 3)
    s.sendall(struct.pack(">I8sII", flags & 3, b"IHAVEOPT", 7, len(payload)) + payload)
    info = {}
    while True:
        magic, opt, kind, length = struct.unpack(">QIII", recv(s, 20))
        assert (magic, opt) == (0x3E889045565A9, 7) and length <= 4096
        data = recv(s, length)
        if kind == 1:
            break
        assert kind == 3
        info[int.from_bytes(data[:2], "big")] = data[2:]
    capacity, tx = struct.unpack(">QH", info[0])
    minimum, preferred, maximum = struct.unpack(">III", info[3])
    print("export", capacity, hex(tx), "block sizes", minimum, preferred, maximum)
    assert capacity == size and tx & 0x27 == 0x25
    assert 4096 % minimum == 0 and maximum >= 65536
    assert info[2] == ("ffff:" + identity).encode()
    return s


def request(s, cmd, offset=0, length=0, data=b"", error=False):
    cookie = 0x123456789ABCDEF0 + cmd
    s.sendall(struct.pack(">IHHQQI", 0x25609513, 0, cmd, cookie, offset, length) + data)
    if cmd == 2:
        return
    magic, err, echo = struct.unpack(">IIQ", recv(s, 16))
    assert magic == 0x67446698 and echo == cookie and bool(err) == error
    if not err and cmd == 0:
        return recv(s, length)


def verify(root):
    base, run = root / "base.ext2", root / "export"
    size = 32 << 20
    stage = root / "stage"
    stage.mkdir()
    original = bytes(range(256)) * 16
    (stage / "fixture").write_bytes(original)
    subprocess.run(
        [
            "mke2fs",
            "-q",
            "-t",
            "ext2",
            "-O",
            "none,filetype,sparse_super",
            "-b",
            "4096",
            "-d",
            stage,
            base,
            "8192",
        ],
        check=True,
    )
    fixture = base.read_bytes().index(original)
    offset = size - 65536
    assert offset % 4096 == 0
    identity = image_id(base)
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    marker = b"X" * 65536
    with server(export_command(base, run, port)) as p:
        with connect(p, port, identity, size) as s:
            assert request(s, 0, fixture, 4096) == original
            assert request(s, 0, offset, 65536) == bytes(65536)
            request(s, 1, fixture, 4096, marker[:4096])
            request(s, 1, offset, 65536, marker)
            request(s, 3)
            assert request(s, 0, offset, 65536) == marker
            request(s, 2)
        with connect(p, port, identity, size) as s:
            assert request(s, 0, offset, 65536) == marker
            request(s, 2)
    with server(export_command(base, run, port)) as p:
        with connect(p, port, identity, size) as s:
            assert request(s, 0, offset, 65536) == marker
            request(s, 4, fixture, 4096)
            request(s, 3)
            trimmed = request(s, 0, fixture, 4096)
            print(
                "trim zero",
                trimmed == bytes(4096),
                "base visible",
                trimmed == original[:4096],
            )
            assert trimmed == bytes(4096)
            assert request(s, 0, offset + 4096, 4096) == marker[4096:8192]
            request(s, 0, size, 4096, error=True)
            request(s, 2)
    assert image_id(base) == identity
    subprocess.run([QEMU / "qemu-img", "check", run / "disk.qcow2"], check=True)
    with base.open("r+b") as f:
        f.seek(offset)
        f.write(b"x")
    try:
        export_command(base, run, port)
    except ValueError as e:
        assert str(e) == "overlay/base mismatch"
    else:
        raise AssertionError("base change accepted")
    print("PASS NBD CoW, reconnect, restart, flush, trim, bounds and identity")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=QEMU.parent) as tmp:
        verify(Path(tmp))
