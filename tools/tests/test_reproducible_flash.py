"""Positive/negative tests for reproducible FFSP/BootInfo generation & validation."""

from __future__ import annotations

import contextlib
import copy
import io
import json
import struct
import tempfile
import unittest
import zlib
from pathlib import Path

import yaml

from tools.build_bootinfo import (
    BOOTINFO_MAGIC,
    BOOTINFO_PAGE_BYTES,
    BOOTINFO_PAYLOAD_BYTES,
    BOOTINFO_PLATFORM_MINISYS_SOC,
    BOOTINFO_PLATFORM_QEMU_VIRT,
    BOOTINFO_VERSION,
    FLAG_BOOTINFO_DEFAULT,
    BootInfoError,
    build_bootinfo,
    parse_bootinfo,
    validate_bootinfo,
)
from tools.build_ffsp import (
    DDR_BASE_DEFAULT,
    DDR_SIZE_DEFAULT,
    DESC_BYTES,
    FFSP_MAGIC,
    FFSP_VERSION,
    HDR_BYTES,
    PAGE_ALIGN,
    FfspError,
    align_up,
    build_ffsp_image,
    verify_ffsp_image,
)
from tools.reproducible_flash import (
    FIXED_BUILD_ID,
    build_firmware,
    format_report,
    make_os_fixture,
    run_reproducibility_check,
    sha256_bytes,
    validate_firmware_config,
    verify_firmware_image,
)
from tools.reproducible_flash import main as repro_main

REPO = Path(__file__).resolve().parents[2]
SPEC_PATH = REPO / "config/minisys.yaml"

# Pinned hashes for the current single-source config + fixed synthetic fixture.
EXPECTED_BOOTINFO_SHA256 = (
    "809b165094237f39c85713c0034640cecf3e23279353bb91658fceee49cc8397"
)
EXPECTED_OS_FIXTURE_SHA256 = (
    "a6a3855e36578a8fd4ced71ab437b26b045d24b3a7588ae235992b5c76137f65"
)
EXPECTED_FFSP_SHA256 = (
    "d39beb0e9394b4b95a3cf8f490b9904862e25ec1075c06ed8c207ef7f7df94b9"
)


def load_spec() -> dict:
    return yaml.safe_load(SPEC_PATH.read_text(encoding="utf-8"))


def resign_header(img: bytes) -> bytes:
    b = bytearray(img)
    body_len = struct.unpack_from("<I", b, 12)[0]
    b[16:20] = b"\x00\x00\x00\x00"
    crc = zlib.crc32(bytes(b[: HDR_BYTES + body_len])) & 0xFFFF_FFFF
    struct.pack_into("<I", b, 16, crc)
    return bytes(b)


def mutate_desc(img: bytes, idx: int, *, resign: bool = True, **changes) -> bytes:
    b = bytearray(img)
    off = HDR_BYTES + idx * DESC_BYTES
    name, foff, ddr, length, crc = struct.unpack_from("<16sQQII", b, off)
    if "name" in changes:
        raw = changes["name"]
        name = raw if isinstance(raw, bytes) else raw.encode("ascii").ljust(16, b"\x00")
    if "foff" in changes:
        foff = changes["foff"]
    if "ddr" in changes:
        ddr = changes["ddr"]
    if "length" in changes:
        length = changes["length"]
    if "crc" in changes:
        crc = changes["crc"]
    struct.pack_into("<16sQQII", b, off, name, foff, ddr, length, crc)
    return resign_header(bytes(b)) if resign else bytes(b)


def patch_payload(
    img: bytes, desc_idx: int, payload_offset: int, new_bytes: bytes
) -> bytes:
    """Patch payload bytes and update partition CRC + FFSP header CRC."""
    b = bytearray(img)
    off = HDR_BYTES + desc_idx * DESC_BYTES
    _name, foff, ddr, length, _crc = struct.unpack_from("<16sQQII", b, off)
    # The generated region starts at toc_addr; tests using this helper only need
    # relative offset because image byte 0 is toc_addr.
    rel = foff - 0x400000
    if rel + payload_offset + len(new_bytes) > rel + length:
        raise AssertionError("patch exceeds payload")
    b[rel + payload_offset : rel + payload_offset + len(new_bytes)] = new_bytes
    new_crc = zlib.crc32(bytes(b[rel : rel + length])) & 0xFFFF_FFFF
    struct.pack_into("<16sQQII", b, off, _name, foff, ddr, length, new_crc)
    return resign_header(bytes(b))


def patch_bootinfo(
    img: bytes, desc_idx: int, field_offset: int, new_bytes: bytes
) -> bytes:
    return patch_payload(img, desc_idx, field_offset, new_bytes)


class TestBootInfoStrict(unittest.TestCase):
    def setUp(self) -> None:
        self.spec = load_spec()
        self.data = build_bootinfo(self.spec)

    def test_build_deterministic_and_pinned_hash(self) -> None:
        again = build_bootinfo(load_spec())
        self.assertEqual(self.data, again)
        self.assertEqual(len(self.data), BOOTINFO_PAGE_BYTES)
        self.assertEqual(sha256_bytes(self.data), EXPECTED_BOOTINFO_SHA256)
        fields = validate_bootinfo(self.data, self.spec)
        self.assertEqual(fields["magic"], BOOTINFO_MAGIC)
        self.assertEqual(fields["version"], BOOTINFO_VERSION)
        self.assertEqual(fields["size"], BOOTINFO_PAYLOAD_BYTES)
        self.assertEqual(fields["platform_id"], BOOTINFO_PLATFORM_MINISYS_SOC)
        self.assertEqual(fields["mac"], "02:46:46:46:00:02")
        self.assertEqual(fields["board_ip"], "10.77.0.2")
        self.assertEqual(fields["host_ip"], "10.77.0.1")
        self.assertEqual((fields["uart_irq"], fields["net_irq"]), (1, 2))
        self.assertEqual((fields["nbd_port"], fields["game_udp_port"]), (10820, 34197))
        self.assertEqual(fields["reserved_base"], 0x8000_0000)
        self.assertEqual(fields["reserved_size"], 0x0020_0000)
        self.assertEqual(parse_bootinfo(self.data)["cmdline_str"], "")
        self.assertEqual(
            self.data[BOOTINFO_PAYLOAD_BYTES:], bytes(4096 - BOOTINFO_PAYLOAD_BYTES)
        )

    def test_qemu_platform_parse_accepted_as_framework(self) -> None:
        # Platform 1 is part of the shared contract; Minisys flash validation still
        # requires platform 2 when matching a Minisys spec.
        b = bytearray(self.data)
        struct.pack_into("<I", b, 12, BOOTINFO_PLATFORM_QEMU_VIRT)
        struct.pack_into("<Q", b, 48, 10_000_000)  # cpu_hz
        struct.pack_into("<Q", b, 56, 10_000_000)  # mtime_hz
        struct.pack_into("<Q", b, 72 + 32, 0)  # sysctrl_base = 0
        struct.pack_into("<Q", b, 72 + 24, 0x1000_1000)  # net_base = QEMU virt
        fields = validate_bootinfo(bytes(b))
        self.assertEqual(fields["platform_id"], BOOTINFO_PLATFORM_QEMU_VIRT)
        self.assertEqual(fields["net_base"], 0x1000_1000)
        with self.assertRaises(BootInfoError):
            validate_bootinfo(bytes(b), self.spec)

    def test_invalid_bootinfo_binary_rejected(self) -> None:
        u32_cases = [
            (0, BOOTINFO_MAGIC ^ 1, "magic"),
            (4, 2, "version"),
            (8, BOOTINFO_PAYLOAD_BYTES - 1, "size"),
            (12, 3, "platform"),
            (112, 0, "uart_irq"),
            (116, 0, "net_irq"),
            (116, 1, "same irq"),
            (120, 1 << 10, "unknown flags"),
            (120, FLAG_BOOTINFO_DEFAULT, "debug flag serialized"),
            (124, 1, "reserved0"),
        ]
        for off, value, label in u32_cases:
            with self.subTest(label=label):
                b = bytearray(self.data)
                struct.pack_into("<I", b, off, value)
                with self.assertRaises(ValueError):
                    validate_bootinfo(bytes(b), self.spec)

        u64_cases = [
            (16, 0x8000_1000, "ram_base"),
            (24, 0, "ram_size zero"),
            (24, DDR_SIZE_DEFAULT + 0x1000, "ram_size too large"),
            (24, 0x2000_0800, "ram_size unaligned"),
            (32, 0x8000_0100, "reserved_base unaligned"),
            (40, 0, "reserved_size zero"),
            (40, 0x0000_1000, "bootinfo_pa outside reserved"),
            (40, 0x2000_1000, "reserved exceeds ram"),
            (48, 0, "cpu_hz"),
            (56, 0, "mtime_hz"),
            (64, 123, "boot_unix_sec"),
            (72, 0, "uart_base"),
            (80, 0, "clint_base"),
            (88, 0, "plic_base"),
            (96, 0, "net_base"),
            (104, 0x1002_1000, "sysctrl_base"),
        ]
        for off, value, label in u64_cases:
            with self.subTest(label=label):
                b = bytearray(self.data)
                struct.pack_into("<Q", b, off, value)
                with self.assertRaises(ValueError):
                    validate_bootinfo(bytes(b), self.spec)

        # MAC / port / IPv4 fields.
        byte_cases = [
            (128, bytes(6), "zero mac"),
            (128, bytes([0x03, 0x46, 0x46, 0x46, 0x00, 0x02]), "multicast mac"),
            (134, struct.pack("<H", 0), "nbd port zero"),
            (146, struct.pack("<H", 0), "game udp zero"),
            (136, bytes(4), "board ip zero"),
            (136, bytes([0x00, 77, 0, 2]), "board ip leading zero"),
            (140, bytes(4), "host ip zero"),
            (140, bytes([10, 77, 0, 2]), "same ip"),
        ]
        for off, raw, label in byte_cases:
            with self.subTest(label=label):
                b = bytearray(self.data)
                b[off : off + len(raw)] = raw
                with self.assertRaises(ValueError):
                    validate_bootinfo(bytes(b), self.spec)

        # Equal service ports.
        b = bytearray(self.data)
        struct.pack_into("<H", b, 146, 10820)
        with self.assertRaises(BootInfoError):
            validate_bootinfo(bytes(b), self.spec)

        # Changed generated-only fields still valid for kernel but not matching spec.
        for off, raw, label in [
            (64, struct.pack("<Q", 1), "boot_unix_sec spec mismatch"),
            (144, struct.pack("<H", 1), "overlay_port spec mismatch"),
            (148, b"x", "cmdline spec mismatch"),
            (404, b"\x01", "padding nonzero"),
        ]:
            with self.subTest(label=label):
                b = bytearray(self.data)
                b[off : off + len(raw)] = raw
                with self.assertRaises(ValueError):
                    validate_bootinfo(bytes(b), self.spec)

        for bad_len in (
            0,
            BOOTINFO_PAYLOAD_BYTES,
            BOOTINFO_PAGE_BYTES - 1,
            BOOTINFO_PAGE_BYTES + 1,
        ):
            with self.subTest(bad_len=bad_len):
                with self.assertRaises(BootInfoError):
                    validate_bootinfo(
                        self.data[:bad_len]
                        if bad_len < len(self.data)
                        else self.data + b"\x00",
                        self.spec,
                    )

    def test_invalid_spec_rejected(self) -> None:
        def mutate(fn):
            spec = copy.deepcopy(self.spec)
            fn(spec)
            return spec

        cases = {
            "boot.version": lambda s: s["boot"].__setitem__("version", 2),
            "flash > 16MiB": lambda s: s["boot"].__setitem__(
                "flash_bytes_min", 0x0100_0001
            ),
            "toc >= flash": lambda s: s["boot"].__setitem__(
                "toc_flash_addr", s["boot"]["flash_bytes_min"]
            ),
            "ddr_base": lambda s: s["memory"].__setitem__("ddr_base", 0x8000_1000),
            "ddr_size zero": lambda s: s["memory"].__setitem__("ddr_size", 0),
            "bootinfo_pa unaligned": lambda s: s["memory"].__setitem__(
                "bootinfo_pa", 0x801F_E000 + 8
            ),
            "bootinfo_pa outside ddr": lambda s: s["memory"].__setitem__(
                "bootinfo_pa", 0xA000_0000
            ),
            "bootinfo_size wrong": lambda s: s["memory"].__setitem__(
                "bootinfo_size", 0x2000
            ),
            "cpu_hz zero": lambda s: s["clocks"].__setitem__("cpu_hz", 0),
            "mtime_hz zero": lambda s: s["clocks"].__setitem__("mtime_hz", 0),
            "mmio base zero": lambda s: s["mmio"]["uart"].__setitem__("base", 0),
            "mmio overlap": lambda s: s["mmio"]["uart"].__setitem__(
                "base", s["mmio"]["eth"]["base"]
            ),
            "uart irq zero": lambda s: s["mmio"]["uart"].__setitem__("irq", 0),
            "irq equal": lambda s: s["mmio"]["eth"].__setitem__(
                "irq", s["mmio"]["uart"]["irq"]
            ),
            "mac malformed": lambda s: s["network"].__setitem__(
                "mac", "02:46:46:46:00"
            ),
            "mac nonhex": lambda s: s["network"].__setitem__(
                "mac", "zz:46:46:46:00:02"
            ),
            "mac zero": lambda s: s["network"].__setitem__("mac", "00:00:00:00:00:00"),
            "mac multicast": lambda s: s["network"].__setitem__(
                "mac", "03:46:46:46:00:02"
            ),
            "ip malformed": lambda s: s["network"].__setitem__(
                "board_ip", "10.77.0.999"
            ),
            "ip same": lambda s: s["network"].__setitem__(
                "host_ip", s["network"]["board_ip"]
            ),
            "ip zero": lambda s: s["network"].__setitem__("host_ip", "0.0.0.0"),
            "nbd port zero": lambda s: s["network"].__setitem__("nbd_port", 0),
            "game port zero": lambda s: s["network"].__setitem__("game_udp_port", 0),
            "ports equal": lambda s: s["network"].__setitem__(
                "game_udp_port", s["network"]["nbd_port"]
            ),
            "port too large": lambda s: s["network"].__setitem__("nbd_port", 70000),
        }
        for label, fn in cases.items():
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    build_bootinfo(mutate(fn))


class TestFfspStrict(unittest.TestCase):
    def setUp(self) -> None:
        self.spec = load_spec()
        self.bootinfo = build_bootinfo(self.spec)
        self.os_image = make_os_fixture(FIXED_BUILD_ID)
        self.pkg = build_firmware(self.spec, self.bootinfo, self.os_image)
        self.img = self.pkg.image
        self.manifest = self.pkg.manifest
        self.layout = validate_firmware_config(self.spec)

    def test_build_verify_deterministic_layout(self) -> None:
        pkg2 = build_firmware(self.spec, self.bootinfo, self.os_image)
        self.assertEqual(self.img, pkg2.image)
        self.assertEqual(self.manifest, pkg2.manifest)
        self.assertEqual(sha256_bytes(self.os_image), EXPECTED_OS_FIXTURE_SHA256)
        self.assertEqual(sha256_bytes(self.img), EXPECTED_FFSP_SHA256)
        self.assertEqual(
            verify_ffsp_image(
                self.img, self.layout["toc_addr"], self.layout["flash_size"]
            ),
            self.manifest,
        )
        magic, version, count, body_len, hdr_crc = struct.unpack_from(
            "<IIIII", self.img, 0
        )
        self.assertEqual(
            (magic, version, count, body_len),
            (FFSP_MAGIC, FFSP_VERSION, 2, 2 * DESC_BYTES),
        )
        self.assertEqual(
            hdr_crc,
            zlib.crc32(
                self.img[: HDR_BYTES + body_len][:16]
                + b"\0\0\0\0"
                + self.img[20 : HDR_BYTES + body_len]
            )
            & 0xFFFF_FFFF,
        )
        toc = self.layout["toc_addr"]
        first_payload = align_up(toc + HDR_BYTES + body_len, PAGE_ALIGN)
        self.assertEqual([e["name"] for e in self.manifest], ["ffff_os", "bootinfo"])
        self.assertEqual(self.manifest[0]["flash_off"], first_payload)
        self.assertEqual(self.manifest[0]["ddr_addr"], DDR_BASE_DEFAULT)
        self.assertEqual(self.manifest[0]["length"], len(self.os_image))
        self.assertEqual(
            self.manifest[1]["flash_off"],
            align_up(first_payload + len(self.os_image), PAGE_ALIGN),
        )
        self.assertEqual(self.manifest[1]["ddr_addr"], 0x801F_F000)
        self.assertEqual(self.manifest[1]["length"], BOOTINFO_PAGE_BYTES)
        self.assertEqual(
            self.manifest[1]["crc32"], 0xE4321862
        )  # historical Flash CRC record
        self.assertEqual(
            len(self.img),
            align_up(
                self.manifest[1]["flash_off"] - toc + BOOTINFO_PAGE_BYTES, PAGE_ALIGN
            ),
        )
        self.assertTrue(
            all(b == 0xFF for b in self.img[HDR_BYTES + 2 * DESC_BYTES : PAGE_ALIGN])
        )

    def test_builder_rejects_bad_inputs(self) -> None:
        p = b"A" * 16
        ok_args = dict(toc_addr=0x40_0000, flash_size=0x100_0000)
        with self.assertRaises(FfspError):
            build_ffsp_image([], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image(
                [(f"p{i}", p, 0x8000_0000 + i * 0x100) for i in range(65)], **ok_args
            )
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", p, 0x8000_0000), ("a", p, 0x8000_1000)], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", b"", 0x8000_0000)], **ok_args)
        for bad_name in ("", "a" * 16, "bad name", "bad\x00name", "bad\x7fname", "é"):
            with self.subTest(name=bad_name):
                with self.assertRaises(FfspError):
                    build_ffsp_image([(bad_name, p, 0x8000_0000)], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", p, 0x7FFF_FFF0)], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", p, 0xA000_0000 - 8)], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", p, 0x8000_0000), ("b", p, 0x8000_0000)], **ok_args)
        with self.assertRaises(FfspError):
            build_ffsp_image([("a", p, 0x8000_0000), ("b", p, 0x8000_0008)], **ok_args)
        # Adjacent DDR ranges are valid.
        img, _ = build_ffsp_image(
            [("a", p, 0x8000_0000), ("b", p, 0x8000_0010)], **ok_args
        )
        self.assertEqual(len(verify_ffsp_image(img, **ok_args)), 2)
        # Flash overflow / TOC table overflow.
        with self.assertRaises(FfspError):
            build_ffsp_image(
                [("a", b"X" * 0x900, 0x8000_0000)], toc_addr=0x1000, flash_size=0x2800
            )
        with self.assertRaises(FfspError):
            build_ffsp_image(
                [("a", p, 0x8000_0000), ("b", p, 0x8000_1000)],
                toc_addr=0x1000,
                flash_size=0x1050,
            )
        for bad_layout in (
            dict(toc_addr=-0x1000, flash_size=0x100_0000),
            dict(toc_addr=0x100_0000, flash_size=0x100_0000),
            dict(toc_addr=0, flash_size=0),
            dict(toc_addr=0, flash_size=0x100_0001),
        ):
            with self.subTest(layout=bad_layout):
                with self.assertRaises(FfspError):
                    build_ffsp_image([("a", p, 0x8000_0000)], **bad_layout)
        with self.assertRaises(FfspError):
            build_ffsp_image(
                [("a", p, 0x8000_0000)], toc_addr=0, flash_size=0x1000, ddr_size=0
            )

    def test_verifier_rejects_header_and_payload_corruption(self) -> None:
        toc = self.layout["toc_addr"]
        flash = self.layout["flash_size"]
        cases: list[tuple[str, bytes]] = []
        cases.append(("short header", self.img[: HDR_BYTES - 1]))
        b = bytearray(self.img)
        struct.pack_into("<I", b, 0, 0x12345678)
        cases.append(("magic", bytes(b)))
        b = bytearray(self.img)
        struct.pack_into("<I", b, 4, 2)
        cases.append(("version", bytes(b)))
        b = bytearray(self.img)
        struct.pack_into("<I", b, 8, 0)
        cases.append(("count zero", bytes(b)))
        b = bytearray(self.img)
        struct.pack_into("<I", b, 8, 65)
        cases.append(("count high", bytes(b)))
        b = bytearray(self.img)
        struct.pack_into("<I", b, 12, DESC_BYTES)
        cases.append(("body len", bytes(b)))
        b = bytearray(self.img)
        b[16] ^= 1
        cases.append(("header crc", bytes(b)))
        cases.append(("truncated table", self.img[: HDR_BYTES + DESC_BYTES]))
        b = bytearray(self.img)
        b[0x1005] ^= 1
        cases.append(("payload crc", bytes(b)))
        cases.append(
            ("image too large", self.img + b"\xff" * (flash - toc - len(self.img) + 1))
        )
        cases.append(("truncated payload", self.img[:-1]))
        b = bytearray(self.img)
        b[20] = 0
        cases.append(("bad name padding", resign_header(bytes(b))))
        b = self.img[:0]
        cases.append(("empty", bytes(b)))
        for label, bad in cases:
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    verify_ffsp_image(bad, toc, flash)

        # Descriptor mutations with a re-signed header must still be rejected.
        desc_cases = [
            ("ddr low", dict(idx=0, ddr=0x7FFF_FFF0)),
            ("ddr high", dict(idx=1, ddr=0xA000_0000)),
            ("length zero", dict(idx=0, length=0)),
            ("foff into toc", dict(idx=0, foff=toc)),
            ("foff inside table", dict(idx=0, foff=toc + HDR_BYTES)),
            ("foff before toc", dict(idx=1, foff=toc - 0x1000)),
            ("foff beyond flash", dict(idx=1, foff=flash)),
            ("foff range past flash", dict(idx=1, foff=flash - 0x10, length=0x20)),
            (
                "foff beyond image buffer",
                dict(idx=1, foff=self.manifest[1]["flash_off"] + PAGE_ALIGN),
            ),
            ("name zero", dict(idx=0, name=bytes(16))),
            ("name padding nonzero", dict(idx=0, name=b"ab\x00CD" + bytes(10))),
            ("name nonascii", dict(idx=0, name=b"\xff\xfe" + bytes(14))),
            ("duplicate name", dict(idx=1, name=b"ffff_os")),
            ("ddr overlap", dict(idx=1, ddr=0x8000_0000)),
        ]
        for label, kwargs in desc_cases:
            idx = kwargs.pop("idx")
            with self.subTest(label=label):
                bad = mutate_desc(self.img, idx, **kwargs)
                with self.assertRaises(ValueError):
                    verify_ffsp_image(bad, toc, flash)

    def test_verifier_rejects_crafted_flash_overlap(self) -> None:
        # Same payload bytes in both descriptors so CRC stays valid; only flash
        # ranges overlap, which must be caught by range-overlap validation.
        p = b"same-payload-bytes" * 4
        toc = 0x40_0000
        img, manifest = build_ffsp_image(
            [("a", p, 0x8000_0000), ("b", p, 0x8000_1000)],
            toc_addr=toc,
            flash_size=0x100_0000,
        )
        bad = mutate_desc(img, 1, foff=manifest[0]["flash_off"])
        with self.assertRaises(FfspError):
            verify_ffsp_image(bad, toc, 0x100_0000)

    def test_firmware_verification_rejects_payload_and_bootinfo_mismatch(self) -> None:
        report = verify_firmware_image(
            self.img, self.spec, self.bootinfo, self.os_image
        )
        self.assertEqual(report["image_sha256"], EXPECTED_FFSP_SHA256)
        self.assertEqual(report["bootinfo_fields"]["mac"], "02:46:46:46:00:02")
        # Wrong OS bytes passed by caller.
        with self.assertRaises(FfspError):
            verify_firmware_image(
                self.img, self.spec, self.bootinfo, self.os_image + b"X"
            )
        # Invalid BootInfo input object.
        bad_bootinfo = bytearray(self.bootinfo)
        bad_bootinfo[0] ^= 1
        with self.assertRaises(ValueError):
            verify_firmware_image(
                self.img, self.spec, bytes(bad_bootinfo), self.os_image
            )
        # Corrupt embedded BootInfo magic with valid CRC/framing: FFSP CRC passes,
        # BootInfo strict validation must fail.
        boot_desc_idx = 1
        tampered = patch_bootinfo(self.img, boot_desc_idx, 0, struct.pack("<I", 0))
        verify_ffsp_image(tampered, self.layout["toc_addr"], self.layout["flash_size"])
        with self.assertRaises(BootInfoError):
            verify_firmware_image(tampered, self.spec, self.bootinfo, self.os_image)
        # Corrupt embedded ffff_os byte with re-signed CRCs: payload must match input.
        tampered_os = patch_payload(self.img, 0, 0x80, b"\x00\x01\x02\x03")
        verify_ffsp_image(
            tampered_os, self.layout["toc_addr"], self.layout["flash_size"]
        )
        with self.assertRaises(FfspError):
            verify_firmware_image(tampered_os, self.spec, self.bootinfo, self.os_image)

    def test_firmware_config_validation_rejects_bad_specs(self) -> None:
        def mutate(fn):
            spec = copy.deepcopy(self.spec)
            fn(spec)
            return spec

        cases = {
            "boot magic": lambda s: s["boot"].__setitem__("magic", "BAD!"),
            "boot version": lambda s: s["boot"].__setitem__("version", 2),
            "spi opcode": lambda s: s["boot"].__setitem__("spi_read_opcode", 0x13),
            "align": lambda s: s["boot"].__setitem__("align_bytes", 0x200),
            "toc>=flash": lambda s: s["boot"].__setitem__(
                "toc_flash_addr", s["boot"]["flash_bytes_min"]
            ),
            "flash>16M": lambda s: s["boot"].__setitem__(
                "flash_bytes_min", 0x0100_0001
            ),
            "toc table overflow": lambda s: (
                s["boot"].__setitem__("toc_flash_addr", 0x00FF_FFC0),
                s["boot"].__setitem__("flash_bytes_min", 0x0100_0000),
            ),
            "partitions missing": lambda s: s["boot"].__setitem__("partitions", []),
            "partition order": lambda s: s["boot"].__setitem__(
                "partitions", list(reversed(s["boot"]["partitions"]))
            ),
            "partition extra": lambda s: s["boot"]["partitions"].append(
                {"name": "extra", "load": 0x8000_0000}
            ),
            "partition duplicate": lambda s: s["boot"].__setitem__(
                "partitions", [s["boot"]["partitions"][0], s["boot"]["partitions"][0]]
            ),
            "ffff_os load": lambda s: s["boot"]["partitions"][0].__setitem__(
                "load", 0x8000_1000
            ),
            "bootinfo load": lambda s: s["boot"]["partitions"][1].__setitem__(
                "load", 0x801F_E000
            ),
            "partition name missing": lambda s: s["boot"]["partitions"][0].__setitem__(
                "name", ""
            ),
        }
        for label, fn in cases.items():
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    validate_firmware_config(mutate(fn))

    def test_acceptance_report_pinned_and_repeatable(self) -> None:
        report = run_reproducibility_check(SPEC_PATH, rounds=3)
        self.assertEqual(report["rounds"], 3)
        self.assertEqual(report["build_id"], FIXED_BUILD_ID)
        self.assertTrue(report["os"]["fixture"])
        self.assertTrue(report["os_source"].startswith("synthetic-fixture"))
        self.assertEqual(report["os"]["sha256"], EXPECTED_OS_FIXTURE_SHA256)
        self.assertEqual(report["bootinfo"]["sha256"], EXPECTED_BOOTINFO_SHA256)
        self.assertEqual(report["ffsp"]["sha256"], EXPECTED_FFSP_SHA256)
        self.assertEqual(report["ffsp"]["toc_addr"], 0x40_0000)
        self.assertEqual(report["ffsp"]["flash_size"], 0x100_0000)
        self.assertEqual(
            [e["name"] for e in report["ffsp"]["entries"]], ["ffff_os", "bootinfo"]
        )
        self.assertEqual(report["ffsp"]["entries"][1]["ddr_addr"], 0x801F_F000)
        self.assertEqual(report["ffsp"]["entries"][1]["crc32"], 0xE432_1862)
        self.assertEqual(report["checks"]["bootinfo_repeat"], "3/3")
        self.assertEqual(report["checks"]["ffsp_repeat"], "3/3")
        self.assertIn("PASS reproducible flash", format_report(report))
        json.dumps(report)  # must be JSON serializable

    def test_fixed_build_id_and_supplied_os_image_determinism(self) -> None:
        r1 = run_reproducibility_check(SPEC_PATH, build_id="fixed00000000", rounds=2)
        r1b = run_reproducibility_check(SPEC_PATH, build_id="fixed00000000", rounds=2)
        r2 = run_reproducibility_check(SPEC_PATH, build_id="fixed00000001", rounds=2)
        self.assertEqual(r1["ffsp"]["sha256"], r1b["ffsp"]["sha256"])
        self.assertEqual(r1["os"]["sha256"], r1b["os"]["sha256"])
        self.assertNotEqual(r1["ffsp"]["sha256"], r2["ffsp"]["sha256"])
        self.assertEqual(r1["build_id"], "fixed00000000")

        supplied = make_os_fixture("supplied-image", size=0x8000)
        r3 = run_reproducibility_check(
            SPEC_PATH,
            os_image=supplied,
            os_label="test/supplied.bin",
            build_id="supplied-image",
            rounds=2,
        )
        self.assertFalse(r3["os"]["fixture"])
        self.assertEqual(r3["os_source"], "test/supplied.bin")
        self.assertEqual(r3["os"]["sha256"], sha256_bytes(supplied))
        self.assertEqual(r3["bootinfo"]["sha256"], EXPECTED_BOOTINFO_SHA256)
        # Same supplied OS bytes produce stable FFSP hash; independent of build_id label.
        r4 = run_reproducibility_check(SPEC_PATH, os_image=supplied, rounds=2)
        self.assertEqual(r3["ffsp"]["sha256"], r4["ffsp"]["sha256"])

    def test_acceptance_invalid_inputs_rejected(self) -> None:
        with self.assertRaises(ValueError):
            run_reproducibility_check(SPEC_PATH, rounds=1)
        with self.assertRaises(ValueError):
            run_reproducibility_check(SPEC_PATH, rounds=True)
        with self.assertRaises(ValueError):
            make_os_fixture("bad\nid")
        with self.assertRaises(ValueError):
            make_os_fixture("ok", size=8)
        with tempfile.TemporaryDirectory() as td:
            bad_spec = copy.deepcopy(self.spec)
            bad_spec["boot"]["partitions"][1]["load"] = 0x801F_E000
            p = Path(td) / "bad.yaml"
            p.write_text(yaml.safe_dump(bad_spec), encoding="utf-8")
            with self.assertRaises(ValueError):
                run_reproducibility_check(p)
            bad_spec2 = copy.deepcopy(self.spec)
            bad_spec2["network"]["mac"] = "01:46:46:46:00:02"
            p2 = Path(td) / "bad2.yaml"
            p2.write_text(yaml.safe_dump(bad_spec2), encoding="utf-8")
            with self.assertRaises(ValueError):
                run_reproducibility_check(p2)

    def test_cli_writes_artifacts_and_json(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td) / "out"
            report_path = Path(td) / "report.json"
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                rc = repro_main(
                    [
                        "--spec",
                        str(SPEC_PATH),
                        "--write-dir",
                        str(out_dir),
                        "--json",
                        str(report_path),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertIn("PASS reproducible flash", stdout.getvalue())
            report = json.loads(report_path.read_text(encoding="utf-8"))
            self.assertEqual(report["ffsp"]["sha256"], EXPECTED_FFSP_SHA256)
            boot = (out_dir / "bootinfo.bin").read_bytes()
            ffsp = (out_dir / "ffff-os-m1.ffsp.bin").read_bytes()
            self.assertEqual(sha256_bytes(boot), EXPECTED_BOOTINFO_SHA256)
            self.assertEqual(sha256_bytes(ffsp), EXPECTED_FFSP_SHA256)

        stdout = io.StringIO()
        stderr = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            rc = repro_main(["--spec", str(SPEC_PATH), "--rounds", "1"])
        self.assertEqual(rc, 1)
        self.assertIn("ERROR:", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
