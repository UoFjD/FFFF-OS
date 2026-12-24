"""DEC-1 PageFS WAL/redo durability, protocol v2 and fault-injection tests.

Offline only: private qemu-nbd over a Unix socket, isolated ext2 bases/run dirs,
IPv4 loopback PageFS TCP port. No board/UART/JTAG/Flash access.
"""

from __future__ import annotations

import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))

from tools.ext2_image import KIND_DIR, KIND_FILE, PackItem, build
from tools.nbd_cow import QEMU, image_id, wal_path
from tools.page_server import PageServer

MAGIC = b"FFFFPG02"
ATTR_LEN = 48
FEATURES = 1 | 2 | 4

STAT = 1
LIST = 2
OPEN = 3
MKDIR = 4
REMOVE = 5
RENAME = 6
READV = 7
WRITE = 8
TRUNCATE = 9
SPACE = 11
FLUSH = 13

O_WRONLY = 1
O_RDWR = 2
O_CREAT = 16
O_TRUNC = 32


def exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        part = sock.recv(n - len(buf))
        if not part:
            raise EOFError(f"short PageFS reply: {len(buf)}/{n}")
        buf.extend(part)
    return bytes(buf)


def parse_attr(data):
    assert len(data) == ATTR_LEN, len(data)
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


class RawClient:
    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.sock.settimeout(5)
        hello = exact(self.sock, 64)
        assert hello[:8] == MAGIC, hello[:8]
        self.identity = hello[8:40]
        (
            self.blocks,
            self.inodes,
            self.version,
            self.features,
            self.max_payload,
            self.max_batch,
        ) = struct.unpack_from("<6I", hello, 40)
        self.seq = 0
        self.ack = 0

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass

    def rpc(self, op, inode=0, arg=0, payload=b"", expect=0):
        self.seq += 1
        self.sock.sendall(
            struct.pack("<5I", self.seq, op, inode, arg, len(payload)) + payload
        )
        h = exact(self.sock, 20)
        echo, status, length, ack = struct.unpack("<IiIQ", h)
        assert echo == self.seq, (echo, self.seq)
        body = exact(self.sock, length) if length else b""
        self.ack = ack
        if expect is not None:
            assert status == expect, (op, status, expect)
        return status, ack, body

    def stat(self, path):
        _, ack, body = self.rpc(STAT, 0, 0, path.encode(), expect=0)
        return parse_attr(body), ack

    def list_names(self, path):
        cursor = 0
        names = []
        while True:
            _, _, body = self.rpc(LIST, 0, cursor, path.encode(), expect=0)
            assert len(body) >= 4
            cursor = struct.unpack_from("<I", body, 0)[0]
            rest = body[4:]
            while rest:
                assert len(rest) >= ATTR_LEN + 1
                meta = parse_attr(rest[:ATTR_LEN])
                n = rest[ATTR_LEN]
                name = rest[ATTR_LEN + 1 : ATTR_LEN + 1 + n].decode()
                names.append((name, meta))
                rest = rest[ATTR_LEN + 1 + n :]
            if cursor == 0:
                return names

    def open(self, path, flags, mode=0o644):
        _, _, body = self.rpc(OPEN, flags, mode, path.encode(), expect=0)
        return parse_attr(body)

    def write(self, inode, offset, data):
        _, ack, body = self.rpc(WRITE, inode, offset, data, expect=0)
        return parse_attr(body), ack

    def truncate(self, inode, size):
        _, ack, body = self.rpc(TRUNCATE, inode, size, b"", expect=0)
        return parse_attr(body), ack

    def flush(self):
        _, ack, _ = self.rpc(FLUSH, 0, 0, b"", expect=0)
        return ack

    def mkdir(self, path, mode=0o755):
        self.rpc(MKDIR, 0, mode, path.encode(), expect=0)

    def remove(self, path, is_dir=False):
        self.rpc(REMOVE, 0, 1 if is_dir else 0, path.encode(), expect=0)

    def rename(self, src, dst):
        self.rpc(RENAME, 0, 0, src.encode() + b"\0" + dst.encode(), expect=0)

    def read_file(self, path):
        st, _ = self.stat(path)
        return self.read_inode(st["file_id"], st["size"])

    def read_inode(self, inode, size):
        pages = (size + 4095) // 4096
        out = bytearray()
        for first in range(0, pages, 16):
            idx = list(range(first, min(first + 16, pages)))
            _, _, body = self.rpc(
                READV, inode, 0, struct.pack(f"<{len(idx)}I", *idx), expect=0
            )
            out.extend(body)
        return bytes(out[:size])


def choose_port():
    with socket.socket(socket.AF_INET) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def debugfs_cat(raw, path):
    proc = subprocess.run(["debugfs", "-R", f"cat {path}", raw], capture_output=True)
    if proc.returncode != 0 or b"File not found" in proc.stderr:
        return None
    return proc.stdout


def debugfs_exists(raw, path):
    proc = subprocess.run(["debugfs", "-R", f"stat {path}", raw], capture_output=True)
    return (
        proc.returncode == 0
        and b"File not found" not in proc.stderr
        and b"Inode:" in proc.stdout
    )


class PagefsWalBase(unittest.TestCase):
    def setUp(self):
        (REPO / "build").mkdir(exist_ok=True)
        self.tmp = tempfile.TemporaryDirectory(dir=REPO / "build", prefix="pagefs-wal-")
        self.root = Path(self.tmp.name)
        self.port = choose_port()

    def tearDown(self):
        self.tmp.cleanup()

    def make_base(self, name, items, subdir=""):
        base = self.root / subdir if subdir else self.root
        base.mkdir(parents=True, exist_ok=True)
        base_path = base / name
        summary = build(items, base_path)
        return base_path, summary

    def start(self, base, run, fault=None):
        srv = PageServer(base, run, self.port, fault=fault)
        srv.start()
        self.addCleanup(lambda: srv.stop())
        return srv

    def check_image(self, base, run, expected_files, expected_absent=()):
        before = image_id(base)
        raw = run.parent / (run.name + ".raw")
        subprocess.run(
            [
                str(QEMU / "qemu-img"),
                "convert",
                "-O",
                "raw",
                str(run / "disk.qcow2"),
                str(raw),
            ],
            check=True,
        )
        subprocess.run(
            ["e2fsck", "-fn", str(raw)],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        chk = subprocess.run(
            [str(QEMU / "qemu-img"), "check", str(run / "disk.qcow2")],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        # A simulated power loss before NBD FLUSH can leave unreferenced leaked
        # clusters in qcow2; that is harmless and repairable. Any real corruption fails.
        leak_only = (
            chk.returncode == 3
            and b"leaked clusters were found" in chk.stdout
            and b"corrupt" not in (chk.stdout + chk.stderr).lower()
        )
        self.assertTrue(
            chk.returncode == 0 or leak_only,
            f"qcow2 check failed: {chk.stdout!r} {chk.stderr!r}",
        )
        for path, expected in expected_files.items():
            actual = debugfs_cat(raw, path)
            self.assertEqual(actual, expected, f"content mismatch for /{path}")
        for path in expected_absent:
            self.assertFalse(debugfs_exists(raw, path), f"/{path} unexpectedly exists")
            self.assertIsNone(debugfs_cat(raw, path), f"/{path} unexpectedly readable")
        self.assertEqual(image_id(base), before, "immutable base image changed")
        raw.unlink(missing_ok=True)

    def crash_write(self, client, inode, offset, data):
        with self.assertRaises((EOFError, ConnectionError, OSError, TimeoutError)):
            client.rpc(WRITE, inode, offset, data, expect=None)


class TestProtocolV2(PagefsWalBase):
    def test_handshake_ack_metadata_and_cache_consistency(self):
        data = b"".join(bytes([i]) * 4096 for i in range(3)) + b"tail"
        base, summary = self.make_base(
            "base.ext2",
            [
                PackItem("file.txt", KIND_FILE, 0o640, data),
                PackItem("dir", KIND_DIR, 0o750),
            ],
        )
        srv = self.start(base, self.root / "run1")
        client = RawClient(self.port)
        try:
            self.assertEqual(client.identity.hex(), summary.image_id_hex)
            self.assertEqual(client.version, 2)
            self.assertEqual(client.features & FEATURES, FEATURES)
            self.assertGreaterEqual(client.max_payload, 65536)
            self.assertGreaterEqual(client.max_batch, 16)

            st, ack = client.stat("file.txt")
            self.assertEqual(st["mode"], 0o100640)
            self.assertEqual(st["size"], len(data))
            self.assertEqual(st["kind"], 1)
            self.assertEqual(st["links"], 1)
            self.assertGreater(st["mtime"], 0)
            self.assertGreater(st["ctime"], 0)
            self.assertGreaterEqual(st["atime"], 0)
            self.assertEqual(ack, 0)

            names = dict(client.list_names(""))
            self.assertEqual(names["file.txt"]["file_id"], st["file_id"])
            self.assertEqual(names["dir"]["kind"], 2)
            self.assertEqual(names["dir"]["mode"] & 0o7777, 0o750)

            # Real mtime advances on modification; write returns updated metadata and ack.
            time.sleep(1.05)
            updated, ack1 = client.write(st["file_id"], 0, b"Q" * 4096)
            self.assertGreater(ack1, 0)
            self.assertEqual(updated["file_id"], st["file_id"])
            self.assertEqual(updated["size"], len(data))
            self.assertGreater(updated["mtime"], st["mtime"])
            self.assertEqual(updated["mode"], 0o100640)
            self.assertEqual(client.flush(), ack1)
            self.assertEqual(client.read_file("file.txt")[:4096], b"Q" * 4096)

            st2, _ = client.stat("file.txt")
            self.assertEqual(st2["mtime"], updated["mtime"])

            _, ack2 = client.truncate(st["file_id"], 5000)
            self.assertGreater(ack2, ack1)
            st3, _ = client.stat("file.txt")
            self.assertEqual(st3["size"], 5000)
            self.assertEqual(client.read_file("file.txt")[4096:], b"\x01" * 904)
            listed = dict(client.list_names(""))
            self.assertEqual(listed["file.txt"]["size"], 5000)
            self.assertGreaterEqual(listed["file.txt"]["mtime"], st["mtime"])

            # Invalid op reports an error without advancing the durable sequence.
            status, ack, body = client.rpc(999, 0, 0, b"", expect=None)
            self.assertEqual(status, -22)  # -EINVAL
            self.assertEqual(ack, ack2)
            self.assertEqual(body, b"")

            # Namespace invalidation on host side: mkdir/list/rename/remove reflect immediately.
            client.mkdir("fresh")
            self.assertIn("fresh", dict(client.list_names("")))
            client.rename("file.txt", "renamed.txt")
            names = dict(client.list_names(""))
            self.assertNotIn("file.txt", names)
            self.assertIn("renamed.txt", names)
            self.assertEqual(client.read_file("renamed.txt")[:1], b"Q")
            status, _, _ = client.rpc(STAT, 0, 0, b"file.txt", expect=None)
            self.assertEqual(status, -2)  # stale old name -> -ENOENT
            client.remove("renamed.txt")
            status, _, _ = client.rpc(STAT, 0, 0, b"renamed.txt", expect=None)
            self.assertEqual(status, -2)
            self.assertNotIn("renamed.txt", dict(client.list_names("")))
        finally:
            client.close()
            srv.stop()
        self.check_image(base, self.root / "run1", {}, ("file.txt",))

    def test_reconnect_same_image_and_durable_sequence_monotonic(self):
        base, _ = self.make_base(
            "base.ext2", [PackItem("f", KIND_FILE, 0o644, b"OLD-CONTENT")]
        )
        run = self.root / "run"
        srv = self.start(base, run)
        client = RawClient(self.port)
        st, _ = client.stat("f")
        _, ack1 = client.write(st["file_id"], 0, b"NEW-CONTENT")
        self.assertGreater(ack1, 0)
        # Drop only the TCP connection, keep the server running: next client reconnects.
        client.close()
        client2 = RawClient(self.port)
        self.assertEqual(client2.identity, client.identity)
        self.assertEqual(client2.read_file("f"), b"NEW-CONTENT")
        # Duplicate absolute WRITE is idempotent in content (still consumes an ack seq).
        st, _ = client2.stat("f")
        _, ack2 = client2.write(st["file_id"], 0, b"NEW-CONTENT")
        self.assertGreater(ack2, ack1)
        # Non-idempotent duplicate mkdir is never silently deduplicated.
        client2.mkdir("d")
        ack3 = client2.ack
        status, ack_err, _ = client2.rpc(MKDIR, 0, 0o755, b"d", expect=None)
        self.assertEqual(status, -17)  # -EEXIST
        self.assertEqual(ack_err, ack3)
        seq_before_restart = ack3
        client2.close()
        srv.stop()

        # Restart host server with same base and overlay: content and ack sequence persist.
        srv2 = self.start(base, run)
        client3 = RawClient(self.port)
        self.assertEqual(client3.read_file("f"), b"NEW-CONTENT")
        st, _ = client3.stat("f")
        _, ack3 = client3.write(st["file_id"], 0, b"NEW-CONTENT")
        self.assertGreater(ack3, seq_before_restart)
        client3.close()
        srv2.stop()
        self.check_image(base, run, {"f": b"NEW-CONTENT"})

    def test_wal_identity_mismatch_and_corrupt_header_fail_closed(self):
        base1, _ = self.make_base(
            "base1.ext2", [PackItem("f", KIND_FILE, 0o644, b"base1")], "a"
        )
        base2, _ = self.make_base(
            "base2.ext2", [PackItem("f", KIND_FILE, 0o644, b"base2")], "b"
        )
        run1 = self.root / "run1"
        srv = self.start(base1, run1)
        srv.stop()
        # Copy base1's WAL (identity-bound) into an unrelated base2 run directory.
        run2 = self.root / "run2"
        # Initialize run2 overlay/qcow2 first, then stop before front can create its WAL.
        srv2 = self.start(base2, run2)
        srv2.stop()
        shutil.copy2(wal_path(run1), wal_path(run2))
        bad = PageServer(base2, run2, self.port)
        with self.assertRaises(RuntimeError):
            bad.start()
        bad.stop()
        # Corrupt sqlot header (neither slot valid) also fails closed.
        run3 = self.root / "run3"
        srv3 = self.start(base1, run3)
        srv3.stop()
        with open(wal_path(run3), "r+b") as f:
            f.seek(0)
            f.write(b"BADBAD!!" * 18)  # invalidate both header slots
        bad3 = PageServer(base1, run3, self.port)
        with self.assertRaises(RuntimeError):
            bad3.start()
        bad3.stop()


class TestWalFaultInjection(PagefsWalBase):
    def _crash_case(self, fault, new_data):
        base, _ = self.make_base(
            "base.ext2", [PackItem("f", KIND_FILE, 0o644, b"A" * 8192)]
        )
        run = self.root / fault
        srv = self.start(base, run, fault=fault)
        client = RawClient(self.port)
        st, _ = client.stat("f")
        self.crash_write(client, st["file_id"], 0, new_data)
        client.close()
        # Simulate power loss for qemu-nbd as well.
        srv.stop(hard=True)
        if fault in ("crash_before_commit",):
            self.assertGreater(wal_path(run).stat().st_size, 144)
        elif fault in (
            "crash_after_commit",
            "crash_mid_checkpoint",
            "crash_after_checkpoint",
        ):
            self.assertGreater(wal_path(run).stat().st_size, 144)
        elif fault == "crash_before_ack":
            self.assertEqual(wal_path(run).stat().st_size, 144)
        else:
            raise AssertionError(fault)

        srv2 = self.start(base, run)
        client2 = RawClient(self.port)
        if fault == "crash_before_commit":
            self.assertEqual(client2.read_file("f"), b"A" * 8192)
        else:
            self.assertEqual(client2.read_file("f"), new_data)
        client2.close()
        srv2.stop()
        expected = b"A" * 8192 if fault == "crash_before_commit" else new_data
        self.check_image(base, run, {"f": expected})
        return run, new_data, base

    def test_crash_before_commit_discards_uncommitted_txn(self):
        self._crash_case("crash_before_commit", b"B" * 8192)
        run = self.root / "crash_before_commit"
        self.assertEqual(wal_path(run).stat().st_size, 144)

    def test_crash_after_commit_replays_wal(self):
        run, data, base = self._crash_case("crash_after_commit", b"C" * 8192)
        self.assertEqual(wal_path(run).stat().st_size, 144)
        # Replaying the same committed WAL a second time is idempotent.
        # Re-create a committed WAL by crashing after commit once more, save a copy,
        # then restore it after a clean replay.
        srv = self.start(base, run, fault="crash_after_commit")
        client = RawClient(self.port)
        st, _ = client.stat("f")
        self.crash_write(client, st["file_id"], 0, b"D" * 8192)
        client.close()
        srv.stop(hard=True)
        saved = self.root / "saved.wal"
        shutil.copy2(wal_path(run), saved)

        srv2 = self.start(base, run)
        client2 = RawClient(self.port)
        self.assertEqual(client2.read_file("f"), b"D" * 8192)
        client2.close()
        srv2.stop()

        # Restore the same committed txn and replay it onto already-checkpointed blocks.
        shutil.copy2(saved, wal_path(run))
        srv3 = self.start(base, run)
        client3 = RawClient(self.port)
        self.assertEqual(client3.read_file("f"), b"D" * 8192)
        client3.close()
        srv3.stop()
        self.check_image(base, run, {"f": b"D" * 8192})

    def test_crash_mid_checkpoint_replays(self):
        run, data, _ = self._crash_case("crash_mid_checkpoint", b"E" * 8192)
        self.assertEqual(wal_path(run).stat().st_size, 144)

    def test_crash_after_checkpoint_before_wal_reset_replays_idempotently(self):
        run, data, _ = self._crash_case("crash_after_checkpoint", b"F" * 8192)
        self.assertEqual(wal_path(run).stat().st_size, 144)

    def test_crash_before_ack_mutation_is_durable_but_ambiguous(self):
        run, data, _ = self._crash_case("crash_before_ack", b"G" * 8192)
        self.assertEqual(wal_path(run).stat().st_size, 144)

    def test_truncated_and_corrupted_wal_tail_discarded(self):
        base, _ = self.make_base(
            "base.ext2", [PackItem("f", KIND_FILE, 0o644, b"H" * 4096)]
        )
        for mode in ("truncate", "payload_crc", "commit_crc"):
            with self.subTest(mode=mode):
                run = self.root / f"run-{mode}"
                srv = self.start(base, run, fault="crash_after_commit")
                client = RawClient(self.port)
                st, _ = client.stat("f")
                self.crash_write(client, st["file_id"], 0, b"X" * 4096)
                client.close()
                srv.stop(hard=True)
                wal = wal_path(run)
                orig = wal.read_bytes()
                self.assertGreater(len(orig), 144 + 40 + 4100 + 16)
                mutated = bytearray(orig)
                if mode == "truncate":
                    mutated = mutated[:-5]  # torn commit marker
                elif mode == "payload_crc":
                    mutated[144 + 40 + 100] ^= 0xFF
                else:
                    mutated[-1] ^= 0xFF  # commit marker CRC
                wal.write_bytes(bytes(mutated))
                srv2 = self.start(base, run)
                client2 = RawClient(self.port)
                self.assertEqual(client2.read_file("f"), b"H" * 4096)
                client2.close()
                srv2.stop()
                self.check_image(base, run, {"f": b"H" * 4096})
                self.assertEqual(wal.stat().st_size, 144)


class TestFsyncRenameTruncate(PagefsWalBase):
    def test_fsync_atomic_rename_crash_before_and_after_commit(self):
        base, _ = self.make_base(
            "base.ext2", [PackItem("keep.txt", KIND_FILE, 0o644, b"KEEP")]
        )
        run = self.root / "run"
        payload = b"RENAME-ATOMIC-PAYLOAD\n" * 200
        # Setup file /a normally.
        srv = self.start(base, run)
        client = RawClient(self.port)
        st = client.open("a", O_WRONLY | O_CREAT | O_TRUNC)
        client.write(st["file_id"], 0, payload)
        self.assertGreater(client.flush(), 0)
        client.close()
        srv.stop()

        # Case 1: rename committed in WAL but crashes before qcow2 checkpoint -> replay atomically.
        srv2 = self.start(base, run, fault="crash_after_commit")
        client = RawClient(self.port)
        with self.assertRaises((EOFError, ConnectionError, OSError)):
            client.rpc(RENAME, 0, 0, b"a\0b", expect=None)
        client.close()
        srv2.stop(hard=True)
        srv3 = self.start(base, run)
        client = RawClient(self.port)
        self.assertEqual(client.read_file("b"), payload)
        status, _, _ = client.rpc(STAT, 0, 0, b"a", expect=None)
        self.assertEqual(status, -2)  # -ENOENT
        client.close()
        srv3.stop()
        self.check_image(base, run, {"b": payload}, ("a",))

        # Case 2: crash before WAL commit -> rename must NOT apply.
        srv4 = self.start(base, run, fault="crash_before_commit")
        client = RawClient(self.port)
        with self.assertRaises((EOFError, ConnectionError, OSError)):
            client.rpc(RENAME, 0, 0, b"b\0c", expect=None)
        client.close()
        srv4.stop(hard=True)
        srv5 = self.start(base, run)
        client = RawClient(self.port)
        self.assertEqual(client.read_file("b"), payload)
        status, _, _ = client.rpc(STAT, 0, 0, b"c", expect=None)
        self.assertEqual(status, -2)
        client.close()
        srv5.stop()
        self.check_image(base, run, {"b": payload}, ("c",))

    def test_truncate_write_ordering_and_durability_without_explicit_flush(self):
        base, _ = self.make_base(
            "base.ext2", [PackItem("keep.txt", KIND_FILE, 0o644, b"KEEP")]
        )
        run = self.root / "run"
        srv = self.start(base, run)
        client = RawClient(self.port)
        st = client.open("data.bin", O_RDWR | O_CREAT | O_TRUNC)
        ino = st["file_id"]
        a = b"".join(bytes([0x10 + i]) * 4096 for i in range(3))
        client.write(ino, 0, a)
        client.truncate(ino, 5000)
        # Write after truncate: overwrite the prefix of the surviving second page.
        tail = b"TAIL-AFTER-TRUNCATE"
        updated, _ = client.write(ino, 4096, tail)
        self.assertEqual(updated["size"], 5000)
        expected = a[:4096] + tail + a[4096 + len(tail) : 5000]
        self.assertEqual(client.read_file("data.bin"), expected)
        # Grow via write beyond old end.
        grow = b"GROW"
        updated, _ = client.write(ino, 6000, grow)
        self.assertEqual(updated["size"], 6004)
        expected = expected.ljust(6000, b"\0") + grow
        # No explicit FLUSH: DEC-1 requires the write to be durable before ACK.
        client.close()
        srv.stop(hard=True)

        srv2 = self.start(base, run)
        client2 = RawClient(self.port)
        self.assertEqual(client2.read_file("data.bin"), expected)
        client2.close()
        srv2.stop()
        self.check_image(base, run, {"data.bin": expected})

    def test_rename_replaces_existing_destination_atomically(self):
        base, _ = self.make_base(
            "base.ext2",
            [
                PackItem("src", KIND_FILE, 0o644, b"SOURCE-DATA"),
                PackItem("dst", KIND_FILE, 0o644, b"OLD-DST"),
            ],
        )
        run = self.root / "run"
        srv = self.start(base, run)
        client = RawClient(self.port)
        client.rename("src", "dst")
        self.assertEqual(client.read_file("dst"), b"SOURCE-DATA")
        status, _, _ = client.rpc(STAT, 0, 0, b"src", expect=None)
        self.assertEqual(status, -2)
        client.close()
        srv.stop()
        self.check_image(base, run, {"dst": b"SOURCE-DATA"}, ("src",))


if __name__ == "__main__":
    unittest.main()
