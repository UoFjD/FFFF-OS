#!/usr/bin/env python3
"""FFSP v1 SPI NOR Flash packager & verifier for FFFF-OS Artix-7 spi_autoboot_a7.sv.

Binary layout (little-endian, strictly matching `rtl/spi-boot/spi_autoboot_a7.sv`):
  Header at TOC_FLASH_ADDR (20 bytes):
    +0x00  u32  magic       = 0x50534646 ("FFSP")
    +0x04  u32  version     = 1
    +0x08  u32  entry_count = 1..64
    +0x0C  u32  body_len    = entry_count * 40
    +0x10  u32  hdr_crc32   = IEEE CRC32 over header[0..20) (hdr_crc32 field zeroed) + descriptors
  Descriptor[i] at TOC_FLASH_ADDR + 20 + i*40 (40 bytes):
    +0x00  16B  name        (NUL-padded ASCII, 1..15 bytes)
    +0x10  u64  flash_off   (absolute byte offset in SPI Flash, 24-bit 0x03 READ -> < 16 MiB)
    +0x18  u64  ddr_addr    (within [DDR_BASE, DDR_BASE + DDR_SIZE))
    +0x20  u32  length      (payload byte length > 0)
    +0x24  u32  crc32       (IEEE CRC32 of payload bytes)

Layout rules enforced by both builder and verifier:
  - TOC header + descriptors fit inside [TOC_FLASH_ADDR, flash_size), flash_size <= 16 MiB.
  - Every payload lies in [TOC_FLASH_ADDR, flash_size), does not overlap the TOC
    header/descriptor table, and does not overlap another payload in flash.
  - Every DDR range lies within [DDR_BASE, DDR_BASE + DDR_SIZE) and partitions
    do not overlap in DDR either.
  - Partition names are unique, non-empty NUL-padded ASCII (<= 15 bytes).
  - Output is deterministic: same inputs => byte-identical image.
"""

from __future__ import annotations

import argparse
import hashlib
import pathlib
import struct
import sys
import zlib
from typing import Any, Iterable, Sequence

import yaml

FFSP_MAGIC = 0x5053_4646  # "FFSP" LE
FFSP_VERSION = 1
HDR_BYTES = 20
DESC_BYTES = 40
MAX_ENTRIES = 64
DDR_BASE_DEFAULT = 0x8000_0000
DDR_SIZE_DEFAULT = 0x2000_0000  # 512 MiB
PAGE_ALIGN = 0x1000  # 4 KiB sector/page alignment in flash
SPI_24BIT_LIMIT = 0x0100_0000  # 16 MiB
MAX_NAME_BYTES = 15
U32_MAX = 0xFFFF_FFFF


class FfspError(ValueError):
    """Raised when FFSP layout/descriptor/payload validation fails."""


def align_up(val: int, align: int) -> int:
    return (val + align - 1) & ~(align - 1)


def ieee_crc32(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFF_FFFF


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _validate_name(name: Any) -> str:
    if not isinstance(name, str) or not name:
        raise FfspError("partition name must be a non-empty string")
    try:
        encoded = name.encode("ascii")
    except UnicodeEncodeError as exc:
        raise FfspError(f"partition name {name!r} must be ASCII") from exc
    if len(encoded) > MAX_NAME_BYTES:
        raise FfspError(
            f"partition name {name!r} is {len(encoded)} bytes; max is {MAX_NAME_BYTES}"
        )
    if b"\x00" in encoded or any(b < 0x21 or b > 0x7E for b in encoded):
        raise FfspError(f"partition name {name!r} contains invalid characters")
    return name


def _check_layout_args(
    toc_addr: Any, flash_size: Any, ddr_base: Any, ddr_size: Any
) -> None:
    if (
        not _is_int(toc_addr)
        or not _is_int(flash_size)
        or not _is_int(ddr_base)
        or not _is_int(ddr_size)
    ):
        raise FfspError("toc_addr, flash_size, ddr_base and ddr_size must be integers")
    if flash_size <= 0 or flash_size > SPI_24BIT_LIMIT:
        raise FfspError(
            f"invalid flash_size=0x{flash_size:x} (must be in 1..0x{SPI_24BIT_LIMIT:x} for 3-byte 0x03 READ)"
        )
    if toc_addr < 0 or toc_addr >= flash_size:
        raise FfspError(
            f"invalid toc_addr=0x{toc_addr:x} for flash_size=0x{flash_size:x}"
        )
    if ddr_size <= 0 or ddr_base < 0:
        raise FfspError(f"invalid DDR range base=0x{ddr_base:x} size=0x{ddr_size:x}")


def _check_pairs_overlap(ranges: Sequence[tuple[int, int, str]], domain: str) -> None:
    ordered = sorted(ranges, key=lambda r: (r[0], r[1]))
    for (s0, e0, n0), (s1, e1, n1) in zip(ordered, ordered[1:]):
        if e0 > s1:
            raise FfspError(
                f"partitions '{n0}' [0x{s0:x},0x{e0:x}) and '{n1}' [0x{s1:x},0x{e1:x}) "
                f"overlap in {domain}"
            )


def parse_part_spec(spec: str) -> tuple[str, pathlib.Path, int]:
    """Parse '[name:]path@0xADDR'."""
    if "@" not in spec:
        raise FfspError(f"invalid --part '{spec}': expected [name:]path@0xADDR")
    left, addr_str = spec.rsplit("@", 1)
    try:
        ddr_addr = int(addr_str, 0)
    except ValueError as exc:
        raise FfspError(f"invalid DDR address in --part '{spec}'") from exc
    if ":" in left and not pathlib.Path(left).exists():
        name, path_str = left.split(":", 1)
    else:
        path_str = left
        name = pathlib.Path(path_str).name
    _validate_name(name)
    path = pathlib.Path(path_str)
    if not path.is_file():
        raise FileNotFoundError(f"partition file not found: {path}")
    return name, path, ddr_addr


def build_ffsp_image(
    parts: Sequence[tuple[str, bytes, int]] | Iterable[tuple[str, bytes, int]],
    toc_addr: int,
    flash_size: int,
    ddr_base: int = DDR_BASE_DEFAULT,
    ddr_size: int = DDR_SIZE_DEFAULT,
) -> tuple[bytes, list[dict[str, Any]]]:
    """Build a deterministic FFSP v1 region binary and manifest from in-memory partitions."""
    _check_layout_args(toc_addr, flash_size, ddr_base, ddr_size)
    part_list = list(parts)
    if not (1 <= len(part_list) <= MAX_ENTRIES):
        raise FfspError(f"entry_count {len(part_list)} must be in 1..{MAX_ENTRIES}")

    body_len = len(part_list) * DESC_BYTES
    toc_total = HDR_BYTES + body_len
    if toc_addr + toc_total > flash_size:
        raise FfspError(
            f"TOC header+descriptors end 0x{toc_addr + toc_total:x} exceeds flash_size 0x{flash_size:x}"
        )

    cur_flash_off = align_up(toc_addr + toc_total, PAGE_ALIGN)
    prepared: list[tuple[str, bytes, int, int]] = []
    seen_names: set[str] = set()
    ddr_ranges: list[tuple[int, int, str]] = []
    flash_ranges: list[tuple[int, int, str]] = []

    for raw in part_list:
        if not isinstance(raw, (tuple, list)) or len(raw) != 3:
            raise FfspError("each partition must be a (name, data, ddr_addr) triple")
        name, data, ddr_addr = raw
        _validate_name(name)
        if name in seen_names:
            raise FfspError(f"duplicate partition name '{name}'")
        seen_names.add(name)
        if not isinstance(data, (bytes, bytearray, memoryview)):
            raise FfspError(f"partition '{name}' payload must be bytes-like")
        payload = bytes(data)
        if len(payload) == 0:
            raise FfspError(f"partition '{name}' is empty")
        if len(payload) > U32_MAX:
            raise FfspError(f"partition '{name}' length {len(payload)} exceeds u32")
        if not _is_int(ddr_addr) or ddr_addr < 0:
            raise FfspError(f"partition '{name}' has invalid DDR address {ddr_addr!r}")
        if ddr_addr < ddr_base or ddr_addr + len(payload) > ddr_base + ddr_size:
            raise FfspError(
                f"partition '{name}' [0x{ddr_addr:x}..0x{ddr_addr + len(payload):x}) "
                f"outside DDR3 [0x{ddr_base:x}..0x{ddr_base + ddr_size:x})"
            )
        if cur_flash_off + len(payload) > flash_size:
            raise FfspError(
                f"partition '{name}' end 0x{cur_flash_off + len(payload):x} "
                f"exceeds flash_size 0x{flash_size:x}"
            )
        ddr_ranges.append((ddr_addr, ddr_addr + len(payload), name))
        flash_ranges.append((cur_flash_off, cur_flash_off + len(payload), name))
        prepared.append((name, payload, ddr_addr, cur_flash_off))
        cur_flash_off = align_up(cur_flash_off + len(payload), PAGE_ALIGN)

    _check_pairs_overlap(ddr_ranges, "DDR")
    _check_pairs_overlap(flash_ranges, "flash")

    descs = bytearray()
    manifest: list[dict[str, Any]] = []
    for name, payload, ddr_addr, flash_off in prepared:
        name_bytes = name.encode("ascii").ljust(16, b"\x00")
        p_crc = ieee_crc32(payload)
        descs += struct.pack(
            "<16sQQII", name_bytes, flash_off, ddr_addr, len(payload), p_crc
        )
        manifest.append(
            {
                "name": name,
                "flash_off": flash_off,
                "ddr_addr": ddr_addr,
                "length": len(payload),
                "crc32": p_crc,
            }
        )

    hdr_zero_crc = struct.pack(
        "<IIIII", FFSP_MAGIC, FFSP_VERSION, len(part_list), body_len, 0
    )
    hdr_crc = ieee_crc32(bytes(hdr_zero_crc) + bytes(descs))
    hdr_final = struct.pack(
        "<IIIII", FFSP_MAGIC, FFSP_VERSION, len(part_list), body_len, hdr_crc
    )

    region_size = cur_flash_off - toc_addr
    out = bytearray(b"\xff" * region_size)
    out[0:HDR_BYTES] = hdr_final
    out[HDR_BYTES : HDR_BYTES + body_len] = descs
    for _name, payload, _ddr_addr, flash_off in prepared:
        rel = flash_off - toc_addr
        out[rel : rel + len(payload)] = payload
    image = bytes(out)
    verified = verify_ffsp_image(image, toc_addr, flash_size, ddr_base, ddr_size)
    if verified != manifest:
        raise AssertionError(
            f"internal FFSP manifest mismatch: {verified!r} != {manifest!r}"
        )
    return image, manifest


def _decode_name(raw_name: bytes) -> str:
    if b"\x00" in raw_name:
        name_bytes, pad = raw_name.split(b"\x00", 1)
        if any(pad):
            raise FfspError("partition name has non-zero bytes after NUL padding")
    else:
        name_bytes = raw_name
    try:
        name = name_bytes.decode("ascii")
    except UnicodeDecodeError as exc:
        raise FfspError("partition name is not ASCII") from exc
    return _validate_name(name)


def verify_ffsp_image(
    img: bytes,
    toc_addr: int,
    flash_size: int,
    ddr_base: int = DDR_BASE_DEFAULT,
    ddr_size: int = DDR_SIZE_DEFAULT,
) -> list[dict[str, Any]]:
    """Verify an FFSP v1 region binary and return its manifest entries."""
    _check_layout_args(toc_addr, flash_size, ddr_base, ddr_size)
    if len(img) < HDR_BYTES:
        raise FfspError("image shorter than 20-byte FFSP header")
    if len(img) > flash_size - toc_addr:
        raise FfspError(
            f"image length {len(img)} exceeds flash region 0x{flash_size - toc_addr:x} "
            f"at toc_addr=0x{toc_addr:x}"
        )

    magic, version, count, body_len, hdr_crc = struct.unpack_from("<IIIII", img, 0)
    if magic != FFSP_MAGIC:
        raise FfspError(f"bad FFSP magic: 0x{magic:08x}")
    if version != FFSP_VERSION:
        raise FfspError(f"unsupported FFSP version: {version}")
    if not (1 <= count <= MAX_ENTRIES):
        raise FfspError(f"invalid entry_count={count}")
    if body_len != count * DESC_BYTES:
        raise FfspError(f"invalid body_len={body_len} for entry_count={count}")
    if HDR_BYTES + body_len > len(img):
        raise FfspError("image truncated inside descriptor table")
    if toc_addr + HDR_BYTES + body_len > flash_size:
        raise FfspError("TOC header+descriptors exceed flash_size")

    zeroed = bytearray(img[0 : HDR_BYTES + body_len])
    zeroed[16:20] = b"\x00\x00\x00\x00"
    calc_hdr_crc = ieee_crc32(bytes(zeroed))
    if calc_hdr_crc != hdr_crc:
        raise FfspError(
            f"header CRC mismatch: got 0x{calc_hdr_crc:08x}, expected 0x{hdr_crc:08x}"
        )

    toc_end = toc_addr + HDR_BYTES + body_len
    entries: list[dict[str, Any]] = []
    seen_names: set[str] = set()
    ddr_ranges: list[tuple[int, int, str]] = []
    flash_ranges: list[tuple[int, int, str]] = []

    for i in range(count):
        off = HDR_BYTES + i * DESC_BYTES
        raw_name, foff, ddr_addr, length, expected_crc = struct.unpack_from(
            "<16sQQII", img, off
        )
        name = _decode_name(raw_name)
        if name in seen_names:
            raise FfspError(f"duplicate partition name '{name}'")
        seen_names.add(name)
        if length == 0:
            raise FfspError(f"partition {i} ('{name}') has zero length")
        if ddr_addr < ddr_base or ddr_addr + length > ddr_base + ddr_size:
            raise FfspError(f"partition {i} ('{name}') DDR range out of bounds")
        if foff < toc_end:
            raise FfspError(
                f"partition {i} ('{name}') flash_off 0x{foff:x} overlaps TOC table [0x{toc_addr:x},0x{toc_end:x})"
            )
        if foff + length > flash_size:
            raise FfspError(f"partition {i} ('{name}') flash range out of bounds")
        if foff > 0xFFFFFF:
            raise FfspError(
                f"partition {i} ('{name}') flash_off 0x{foff:x} exceeds 24-bit SPI address"
            )
        rel = foff - toc_addr
        if rel < 0 or rel + length > len(img):
            raise FfspError(f"partition {i} ('{name}') exceeds image buffer")
        calc_crc = ieee_crc32(img[rel : rel + length])
        if calc_crc != expected_crc:
            raise FfspError(
                f"partition {i} ('{name}') CRC mismatch: got 0x{calc_crc:08x}, expected 0x{expected_crc:08x}"
            )
        ddr_ranges.append((ddr_addr, ddr_addr + length, name))
        flash_ranges.append((foff, foff + length, name))
        entries.append(
            {
                "name": name,
                "flash_off": foff,
                "ddr_addr": ddr_addr,
                "length": length,
                "crc32": expected_crc,
            }
        )

    _check_pairs_overlap(ddr_ranges, "DDR")
    _check_pairs_overlap(flash_ranges, "flash")
    return entries


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Build or verify FFSP v1 QSPI cold-boot image"
    )
    ap.add_argument(
        "--spec",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parents[1] / "config/minisys.yaml",
    )
    ap.add_argument("--toc-addr", type=lambda s: int(s, 0))
    ap.add_argument("--flash-size", type=lambda s: int(s, 0))
    ap.add_argument(
        "--part", action="append", default=[], help="[name:]path@0xDDR_ADDR"
    )
    ap.add_argument(
        "-o", "--output", type=pathlib.Path, help="Output FFSP region binary"
    )
    ap.add_argument(
        "--verify", type=pathlib.Path, help="Verify an existing FFSP region binary"
    )
    args = ap.parse_args(argv)

    try:
        spec = yaml.safe_load(args.spec.read_text(encoding="utf-8"))
        if not isinstance(spec, dict) or "boot" not in spec:
            raise FfspError("spec missing boot mapping")
        boot = spec["boot"]
        if args.toc_addr is None:
            args.toc_addr = int(boot["toc_flash_addr"])
        if args.flash_size is None:
            args.flash_size = int(boot["flash_bytes_min"])
        _check_layout_args(
            args.toc_addr, args.flash_size, DDR_BASE_DEFAULT, DDR_SIZE_DEFAULT
        )

        if args.verify:
            if args.output or args.part:
                ap.error("--verify cannot be combined with --part/-o")
            img = args.verify.read_bytes()
            entries = verify_ffsp_image(img, args.toc_addr, args.flash_size)
            digest = hashlib.sha256(img).hexdigest()
            print(
                f"PASS: verified FFSP v1 image {args.verify} ({len(entries)} partition(s), "
                f"{len(img)} bytes, sha256={digest}):"
            )
            for e in entries:
                print(
                    f"  {e['name']:16s} flash=0x{e['flash_off']:06x} "
                    f"ddr=0x{e['ddr_addr']:08x} len={e['length']} crc32=0x{e['crc32']:08x}"
                )
            return 0

        if not args.part or not args.output:
            ap.error("provide --part ... -o OUTPUT, or --verify IMAGE")

        loaded = []
        for spec_str in args.part:
            name, path, ddr_addr = parse_part_spec(spec_str)
            loaded.append((name, path.read_bytes(), ddr_addr))

        img, manifest = build_ffsp_image(loaded, args.toc_addr, args.flash_size)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(img)
        digest = hashlib.sha256(img).hexdigest()
        print(
            f"BUILT: {args.output} ({len(img)} B, flash region "
            f"0x{args.toc_addr:06x}..0x{args.toc_addr + len(img):06x}, sha256={digest})"
        )
        for e in manifest:
            print(
                f"  {e['name']:16s} flash=0x{e['flash_off']:06x} "
                f"ddr=0x{e['ddr_addr']:08x} len={e['length']} crc32=0x{e['crc32']:08x}"
            )
        return 0
    except (OSError, ValueError, yaml.YAMLError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
