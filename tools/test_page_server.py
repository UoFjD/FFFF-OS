"""Verify PageFS v2 protocol, metadata, explicit FLUSH/ack and noncontiguous READV."""

import socket
import struct
import tempfile
from pathlib import Path

from tools.ext2_image import KIND_FILE, PackItem, build
from tools.page_server import ROOT, PageServer

MAGIC = b"FFFFPG02"
ATTR_LEN = 48
FEATURES = 1 | 2 | 4


def exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        part = sock.recv(n - len(buf))
        if not part:
            raise EOFError(f"short PageFS reply: {len(buf)}/{n}")
        buf.extend(part)
    return bytes(buf)


def parse_attr(data):
    (
        file_id,
        mode,
        size,
        mtime,
        ctime,
        atime,
        blocks,
        kind,
        uid,
        gid,
        links,
    ) = struct.unpack_from("<IIQIIIIB3xHHH6x", data, 0)
    return {
        "file_id": file_id,
        "mode": mode,
        "size": size,
        "mtime": mtime,
        "ctime": ctime,
        "atime": atime,
        "blocks": blocks,
        "kind": kind,
        "uid": uid,
        "gid": gid,
        "links": links,
    }


def main(root):
    data = b"".join(bytes([i]) * 4096 for i in range(18)) + b"tail"
    base = root / "base.ext2"
    summary = build([PackItem("file", KIND_FILE, 0o640, data)], base)
    with socket.socket(socket.AF_INET) as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    srv = PageServer(base, root / "cow", port)
    srv.start()
    try:
        with socket.socket(socket.AF_INET) as sock:
            sock.settimeout(5)
            sock.connect(("127.0.0.1", port))
            hello = exact(sock, 64)
            assert hello[:8] == MAGIC and hello[8:40].hex() == summary.image_id_hex
            blocks, inodes, version, features, max_payload, max_batch = (
                struct.unpack_from("<6I", hello, 40)
            )
            assert blocks * 4096 == summary.total_image_bytes
            assert inodes > 0 and version == 2 and features & FEATURES == FEATURES
            assert max_payload >= 65536 and max_batch >= 16

            def rpc(seq, op, inode, payload, arg=0, want=0):
                sock.sendall(
                    struct.pack("<5I", seq, op, inode, arg, len(payload)) + payload
                )
                echo, rc, n, ack = struct.unpack("<IiIQ", exact(sock, 20))
                assert echo == seq, (echo, seq)
                body = exact(sock, n)
                assert n == want, (op, n, want)
                return rc, ack, body

            rc, ack, body = rpc(1, 1, 0, b"file", want=ATTR_LEN)
            assert rc == 0 and ack == 0
            st = parse_attr(body)
            assert st["size"] == len(data) and st["kind"] == 1
            assert st["mode"] == 0o100640, oct(st["mode"])
            assert st["links"] == 1 and st["mtime"] != 0 and st["ctime"] != 0
            ino = st["file_id"]

            for seq, indices in enumerate(([13], [18, 0, 12, 7], list(range(16))), 2):
                rc, ack, got = rpc(
                    seq,
                    7,
                    ino,
                    struct.pack(f"<{len(indices)}I", *indices),
                    want=len(indices) * 4096,
                )
                assert rc == 0 and ack == 0
                want = b"".join(
                    data[i * 4096 : (i + 1) * 4096].ljust(4096, b"\0") for i in indices
                )
                assert got == want

            # Absolute-position WRITE commits to WAL/qcow2 before the ACK sequence advances.
            rc, ack1, body = rpc(10, 8, ino, b"Z" * 4096, arg=0, want=ATTR_LEN)
            assert rc == 0 and ack1 > 0
            st2 = parse_attr(body)
            assert st2["file_id"] == ino and st2["size"] == len(data)
            rc, ack2, body = rpc(11, 13, 0, b"", want=0)  # explicit FLUSH barrier
            assert rc == 0 and ack2 == ack1
            rc, ack3, body = rpc(12, 1, 0, b"file", want=ATTR_LEN)
            assert rc == 0 and ack3 == ack1
            rc, ack4, body = rpc(13, 7, ino, struct.pack("<I", 0), want=4096)
            assert rc == 0 and body == b"Z" * 4096
            rc, ack5, body = rpc(14, 9, ino, b"", arg=8192 + 2, want=ATTR_LEN)
            assert rc == 0 and ack5 > ack1
            assert parse_attr(body)["size"] == 8194
            print(
                "PASS PageFS v2 handshake/ack, FLUSH, metadata, WRITE/TRUNCATE and "
                "exact READV lengths 4096/16384/65536, order and EOF padding"
            )
    finally:
        srv.stop()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=ROOT / "build") as name:
        main(Path(name))
