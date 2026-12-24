#!/usr/bin/env python3
"""Offline reproducible firmware acceptance for FFFF-OS FFSP/BootInfo images.

This module never touches hardware (no Flash/JTAG/UART/board operations). It
derives `bootinfo.bin` and the dual-partition FFSP image from the single source
`config/minisys.yaml`, repeats each step, compares bytes/SHA-256, and verifies
all BootInfo/FFSP layout invariants.

For acceptance against a real kernel build pass `--os-image build/os/ffff-os-m1.bin`
(built with a fixed `FFFF_BUILD_ID`); without it a deterministic synthetic
`ffff_os` fixture is used so the acceptance remains fully offline/reproducible.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import struct
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import yaml

# Allow direct execution (`python3 -B tools/reproducible_flash.py`) from any cwd.
_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from tools.build_bootinfo import (
    BOOTINFO_PAGE_BYTES,
    BOOTINFO_PAYLOAD_BYTES,
    BootInfoError,
    build_bootinfo,
    parse_bootinfo,
    validate_bootinfo,
    validate_bootinfo_spec,
)
from tools.build_ffsp import (
    DESC_BYTES,
    FFSP_VERSION,
    HDR_BYTES,
    PAGE_ALIGN,
    FfspError,
    build_ffsp_image,
    ieee_crc32,
    verify_ffsp_image,
)

REPO_ROOT = _REPO_ROOT
DEFAULT_SPEC = REPO_ROOT / "config/minisys.yaml"
FIXED_BUILD_ID = "000000000000"
OS_FIXTURE_SIZE = 0x0004_0000  # 256 KiB synthetic OS partition
EXPECTED_PARTITIONS = ("ffff_os", "bootinfo")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_spec(path: Path = DEFAULT_SPEC) -> dict[str, Any]:
    spec = yaml.safe_load(Path(path).read_text(encoding="utf-8"))
    if not isinstance(spec, dict):
        raise BootInfoError(f"spec root in {path} must be a mapping")
    return spec


def make_os_fixture(
    build_id: str = FIXED_BUILD_ID, size: int = OS_FIXTURE_SIZE
) -> bytes:
    """Return a deterministic, clearly non-bootable synthetic `ffff_os` payload."""
    if (
        not isinstance(build_id, str)
        or not build_id
        or "\n" in build_id
        or "\r" in build_id
    ):
        raise ValueError("build_id must be a non-empty single-line string")
    try:
        header = (
            b"FFFF-OS OFFLINE FLASH REPRO OS FIXTURE (NOT BOOTABLE)\n"
            + f"FFFF_BUILD_ID={build_id}\n".encode()
        )
    except UnicodeEncodeError as exc:
        raise ValueError("build_id must be valid UTF-8") from exc
    if size < len(header) + 64:
        raise ValueError(f"OS fixture size {size} too small for header")
    out = bytearray(header)
    counter = 0
    while len(out) < size:
        out.extend(hashlib.sha256(header + struct.pack("<I", counter)).digest())
        counter += 1
    return bytes(out[:size])


def validate_firmware_config(spec: dict[str, Any]) -> dict[str, Any]:
    """Validate config fields used by FFSP packaging and derive partition layout."""
    bootinfo_expected = validate_bootinfo_spec(spec)
    boot = spec.get("boot")
    memory = spec.get("memory")
    if not isinstance(boot, dict) or not isinstance(memory, dict):
        raise BootInfoError("spec missing boot/memory mapping")
    if boot.get("magic") != "FFSP":
        raise ValueError(f"boot.magic must be 'FFSP', got {boot.get('magic')!r}")
    if boot.get("version") != FFSP_VERSION:
        raise ValueError(
            f"boot.version must be {FFSP_VERSION}, got {boot.get('version')!r}"
        )
    if boot.get("spi_read_opcode") != 0x03:
        raise ValueError("boot.spi_read_opcode must be 0x03 for 24-bit SPI READ")
    if boot.get("align_bytes") != PAGE_ALIGN:
        raise ValueError(f"boot.align_bytes must equal 0x{PAGE_ALIGN:x}")
    toc_addr = boot.get("toc_flash_addr")
    flash_size = boot.get("flash_bytes_min")
    if isinstance(toc_addr, bool) or not isinstance(toc_addr, int):
        raise ValueError("boot.toc_flash_addr must be an integer")
    if isinstance(flash_size, bool) or not isinstance(flash_size, int):
        raise ValueError("boot.flash_bytes_min must be an integer")
    if not (0 <= toc_addr < flash_size <= 0x0100_0000):
        raise ValueError(
            f"invalid boot.toc_flash_addr=0x{toc_addr:x} / flash_bytes_min=0x{flash_size:x}"
        )

    raw_parts = boot.get("partitions")
    if not isinstance(raw_parts, list) or not raw_parts:
        raise ValueError("boot.partitions must be a non-empty list")
    partitions: list[tuple[str, int]] = []
    seen: set[str] = set()
    for idx, item in enumerate(raw_parts):
        if not isinstance(item, dict):
            raise ValueError(f"boot.partitions[{idx}] must be a mapping")
        name = item.get("name")
        load = item.get("load")
        if not isinstance(name, str) or not name:
            raise ValueError(f"boot.partitions[{idx}].name must be a non-empty string")
        if isinstance(load, bool) or not isinstance(load, int) or load < 0:
            raise ValueError(
                f"boot.partitions[{idx}].load must be a non-negative integer"
            )
        if name in seen:
            raise ValueError(f"duplicate boot partition '{name}'")
        seen.add(name)
        partitions.append((name, load))
    if tuple(name for name, _ in partitions) != EXPECTED_PARTITIONS:
        raise ValueError(
            f"boot.partitions must be {list(EXPECTED_PARTITIONS)} in order, got {[n for n, _ in partitions]}"
        )
    part_loads = dict(partitions)
    ddr_base = int(memory["ddr_base"])
    bootinfo_pa = int(memory["bootinfo_pa"])
    if part_loads["ffff_os"] != ddr_base:
        raise ValueError(
            f"boot partition ffff_os load 0x{part_loads['ffff_os']:x} must equal ddr_base 0x{ddr_base:x}"
        )
    if part_loads["bootinfo"] != bootinfo_pa:
        raise ValueError(
            f"boot partition bootinfo load 0x{part_loads['bootinfo']:x} must equal memory.bootinfo_pa 0x{bootinfo_pa:x}"
        )
    if bootinfo_pa % BOOTINFO_PAGE_BYTES != 0:
        raise ValueError("memory.bootinfo_pa must be 4 KiB aligned")
    if bootinfo_expected["reserved_size"] < BOOTINFO_PAGE_BYTES:
        raise ValueError("reserved range too small for BootInfo")
    table_end = toc_addr + HDR_BYTES + len(partitions) * DESC_BYTES
    if table_end > flash_size:
        raise ValueError(
            f"FFSP TOC table end 0x{table_end:x} exceeds flash_bytes_min 0x{flash_size:x}"
        )
    return {
        "toc_addr": toc_addr,
        "flash_size": flash_size,
        "align_bytes": PAGE_ALIGN,
        "ddr_base": ddr_base,
        "ddr_size": int(memory["ddr_size"]),
        "bootinfo_pa": bootinfo_pa,
        "bootinfo_size": int(memory["bootinfo_size"]),
        "partitions": partitions,
    }


def make_ffsp_parts(
    spec: dict[str, Any], bootinfo: bytes, os_image: bytes
) -> list[tuple[str, bytes, int]]:
    layout = validate_firmware_config(spec)
    validate_bootinfo(bootinfo, spec)
    if not isinstance(os_image, (bytes, bytearray, memoryview)):
        raise ValueError("os_image must be bytes-like")
    os_bytes = bytes(os_image)
    if not os_bytes:
        raise ValueError("os_image must not be empty")
    payloads = {"ffff_os": os_bytes, "bootinfo": bytes(bootinfo)}
    return [(name, payloads[name], load) for name, load in layout["partitions"]]


@dataclass
class FirmwareBuild:
    image: bytes
    manifest: list[dict[str, Any]]
    toc_addr: int
    flash_size: int
    bootinfo: bytes
    os_image: bytes


def build_firmware(
    spec: dict[str, Any], bootinfo: bytes, os_image: bytes
) -> FirmwareBuild:
    layout = validate_firmware_config(spec)
    parts = make_ffsp_parts(spec, bootinfo, os_image)
    image, manifest = build_ffsp_image(
        parts,
        layout["toc_addr"],
        layout["flash_size"],
        layout["ddr_base"],
        layout["ddr_size"],
    )
    return FirmwareBuild(
        image=image,
        manifest=manifest,
        toc_addr=layout["toc_addr"],
        flash_size=layout["flash_size"],
        bootinfo=bytes(bootinfo),
        os_image=bytes(os_image),
    )


def verify_firmware_image(
    image: bytes, spec: dict[str, Any], bootinfo: bytes, os_image: bytes
) -> dict[str, Any]:
    """Verify FFSP framing/CRC/overlap plus BootInfo fields and partition payloads."""
    layout = validate_firmware_config(spec)
    fields = validate_bootinfo(bootinfo, spec)
    if len(bootinfo) != BOOTINFO_PAGE_BYTES:
        raise BootInfoError(
            f"bootinfo partition length {len(bootinfo)} != {BOOTINFO_PAGE_BYTES}"
        )
    if len(bootinfo) != layout["bootinfo_size"]:
        raise BootInfoError(
            f"bootinfo length {len(bootinfo)} != memory.bootinfo_size {layout['bootinfo_size']}"
        )
    if not isinstance(os_image, (bytes, bytearray, memoryview)) or not os_image:
        raise ValueError("os_image must be non-empty bytes-like")
    os_bytes = bytes(os_image)
    toc_addr = layout["toc_addr"]
    flash_size = layout["flash_size"]
    if len(image) > flash_size - toc_addr:
        raise FfspError(
            f"image length {len(image)} exceeds flash region 0x{flash_size - toc_addr:x}"
        )
    entries = verify_ffsp_image(
        image, toc_addr, flash_size, layout["ddr_base"], layout["ddr_size"]
    )
    config_names = [name for name, _ in layout["partitions"]]
    entry_names = [e["name"] for e in entries]
    if entry_names != config_names:
        raise FfspError(
            f"FFSP partition order/names {entry_names} do not match config {config_names}"
        )
    loads = dict(layout["partitions"])
    payloads = {"ffff_os": os_bytes, "bootinfo": bytes(bootinfo)}
    # Validate embedded BootInfo bytes independently of caller-supplied bytes so
    # a corrupted bootinfo partition is reported as a BootInfo contract error.
    boot_entry = entries[entry_names.index("bootinfo")]
    boot_rel = boot_entry["flash_off"] - toc_addr
    embedded_bootinfo = image[boot_rel : boot_rel + boot_entry["length"]]
    validate_bootinfo(embedded_bootinfo, spec)
    for entry in entries:
        name = entry["name"]
        expected_payload = payloads[name]
        if entry["ddr_addr"] != loads[name]:
            raise FfspError(
                f"partition '{name}' ddr_addr 0x{entry['ddr_addr']:x} != config load 0x{loads[name]:x}"
            )
        if entry["length"] != len(expected_payload):
            raise FfspError(
                f"partition '{name}' length {entry['length']} != expected {len(expected_payload)}"
            )
        expected_crc = ieee_crc32(expected_payload)
        if entry["crc32"] != expected_crc:
            raise FfspError(
                f"partition '{name}' CRC32 0x{entry['crc32']:08x} != expected 0x{expected_crc:08x}"
            )
        rel = entry["flash_off"] - toc_addr
        embedded = image[rel : rel + entry["length"]]
        if embedded != expected_payload:
            raise FfspError(
                f"partition '{name}' payload bytes do not match expected input"
            )
    return {
        "toc_addr": toc_addr,
        "flash_size": flash_size,
        "image_len": len(image),
        "image_sha256": sha256_bytes(image),
        "entries": entries,
        "bootinfo_fields": bootinfo_summary(fields),
    }


def bootinfo_summary(fields: dict[str, Any]) -> dict[str, Any]:
    platform_id = fields["platform_id"]
    if platform_id == 1:
        platform_name = "QEMU_VIRT"
    elif platform_id == 2:
        platform_name = "MINISYS_SOC"
    else:
        platform_name = "UNKNOWN"
    return {
        "magic": f"0x{fields['magic']:08x}",
        "version": fields["version"],
        "size": fields["size"],
        "platform_id": platform_id,
        "platform_name": platform_name,
        "ram_base": f"0x{fields['ram_base']:x}",
        "ram_size": f"0x{fields['ram_size']:x}",
        "reserved_base": f"0x{fields['reserved_base']:x}",
        "reserved_size": f"0x{fields['reserved_size']:x}",
        "cpu_hz": fields["cpu_hz"],
        "mtime_hz": fields["mtime_hz"],
        "boot_unix_sec": fields["boot_unix_sec"],
        "uart_base": f"0x{fields['uart_base']:x}",
        "clint_base": f"0x{fields['clint_base']:x}",
        "plic_base": f"0x{fields['plic_base']:x}",
        "net_base": f"0x{fields['net_base']:x}",
        "sysctrl_base": f"0x{fields['sysctrl_base']:x}",
        "uart_irq": fields["uart_irq"],
        "net_irq": fields["net_irq"],
        "flags": fields["flags"],
        "reserved0": fields["reserved0"],
        "mac": fields["mac"],
        "nbd_port": fields["nbd_port"],
        "board_ip": fields["board_ip"],
        "host_ip": fields["host_ip"],
        "overlay_port": fields["overlay_port"],
        "game_udp_port": fields["game_udp_port"],
        "cmdline": fields["cmdline_str"],
    }


def run_reproducibility_check(
    spec_path: Path | str = DEFAULT_SPEC,
    *,
    os_image: bytes | None = None,
    os_label: str | None = None,
    build_id: str | None = None,
    rounds: int = 2,
    write_dir: Path | str | None = None,
) -> dict[str, Any]:
    """Repeat BootInfo/FFSP generation and verify byte identity plus all invariants."""
    if isinstance(rounds, bool) or not isinstance(rounds, int) or rounds < 2:
        raise ValueError("rounds must be an integer >= 2")
    spec_path = Path(spec_path)
    spec_bytes = spec_path.read_bytes()
    spec_sha = sha256_bytes(spec_bytes)

    if os_image is None:
        effective_build_id = build_id if build_id is not None else FIXED_BUILD_ID
        os_bytes = make_os_fixture(effective_build_id)
        os_fixture = True
        source_label = os_label or "synthetic-fixture"
        recorded_build_id: str | None = effective_build_id
    else:
        if not isinstance(os_image, (bytes, bytearray, memoryview)):
            raise ValueError("os_image must be bytes when provided")
        os_bytes = bytes(os_image)
        if not os_bytes:
            raise ValueError("os_image must not be empty")
        os_fixture = False
        source_label = os_label or "supplied-os-image"
        recorded_build_id = build_id

    bootinfo_ref: bytes | None = None
    image_ref: bytes | None = None
    manifest_ref: list[dict[str, Any]] | None = None
    verified_report: dict[str, Any] | None = None

    for _round in range(rounds):
        spec = yaml.safe_load(spec_bytes.decode("utf-8"))
        if not isinstance(spec, dict):
            raise BootInfoError("spec root must be a mapping")
        bootinfo = build_bootinfo(spec)
        if bootinfo_ref is None:
            bootinfo_ref = bootinfo
        elif bootinfo != bootinfo_ref:
            raise RuntimeError(
                "BootInfo generation is not byte-reproducible across rounds"
            )
        pkg = build_firmware(spec, bootinfo, os_bytes)
        if image_ref is None:
            image_ref = pkg.image
            manifest_ref = pkg.manifest
        else:
            if pkg.image != image_ref:
                raise RuntimeError(
                    "FFSP image generation is not byte-reproducible across rounds"
                )
            if pkg.manifest != manifest_ref:
                raise RuntimeError("FFSP manifest is not reproducible across rounds")
        verified = verify_firmware_image(pkg.image, spec, bootinfo, os_bytes)
        if verified_report is None:
            verified_report = verified
        elif verified != verified_report:
            raise RuntimeError(
                "FFSP verification report changed across identical rounds"
            )

    assert (
        bootinfo_ref is not None and image_ref is not None and manifest_ref is not None
    )
    assert verified_report is not None
    bootinfo_fields = parse_bootinfo(bootinfo_ref)
    bootinfo_summary_fields = bootinfo_summary(bootinfo_fields)

    written: dict[str, str] = {}
    if write_dir is not None:
        out_dir = Path(write_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
        boot_path = out_dir / "bootinfo.bin"
        ffsp_path = out_dir / "ffff-os-m1.ffsp.bin"
        boot_path.write_bytes(bootinfo_ref)
        ffsp_path.write_bytes(image_ref)
        written = {"bootinfo": str(boot_path), "ffsp": str(ffsp_path)}

    report: dict[str, Any] = {
        "spec": str(spec_path),
        "spec_sha256": spec_sha,
        "rounds": rounds,
        "build_id": recorded_build_id,
        "os_source": source_label,
        "os": {
            "fixture": os_fixture,
            "bytes": len(os_bytes),
            "sha256": sha256_bytes(os_bytes),
        },
        "bootinfo": {
            "bytes": len(bootinfo_ref),
            "payload_bytes": BOOTINFO_PAYLOAD_BYTES,
            "sha256": sha256_bytes(bootinfo_ref),
            "fields": bootinfo_summary_fields,
        },
        "ffsp": {
            "bytes": len(image_ref),
            "sha256": sha256_bytes(image_ref),
            "toc_addr": verified_report["toc_addr"],
            "flash_size": verified_report["flash_size"],
            "entries": manifest_ref,
        },
        "written": written,
        "checks": {
            "bootinfo_repeat": f"{rounds}/{rounds}",
            "ffsp_repeat": f"{rounds}/{rounds}",
            "bootinfo_fields": "PASS",
            "ffsp_crc_bounds": "PASS",
            "zero_overlap": "PASS",
            "partition_payload_match": "PASS",
        },
    }
    return report


def format_report(report: dict[str, Any]) -> str:
    boot = report["bootinfo"]
    fields = boot["fields"]
    ffsp = report["ffsp"]
    os_info = report["os"]
    lines = [
        "PASS reproducible flash (offline only; no Flash/JTAG/UART touched)",
        f"  spec: {report['spec']} sha256={report['spec_sha256']}",
        (
            f"  bootinfo: bytes={boot['bytes']} payload={boot['payload_bytes']} "
            f"sha256={boot['sha256']}"
        ),
        (
            f"    magic={fields['magic']} version={fields['version']} size={fields['size']} "
            f"platform={fields['platform_name']}({fields['platform_id']})"
        ),
        (
            f"    mac={fields['mac']} board_ip={fields['board_ip']} host_ip={fields['host_ip']} "
            f"nbd_port={fields['nbd_port']} overlay_port={fields['overlay_port']} "
            f"game_udp_port={fields['game_udp_port']} irq=(uart={fields['uart_irq']},net={fields['net_irq']})"
        ),
        (
            f"  ffff_os input ({report['os_source']}): bytes={os_info['bytes']} "
            f"sha256={os_info['sha256']}"
        ),
        f"  ffsp: bytes={ffsp['bytes']} sha256={ffsp['sha256']}",
        (
            f"    toc=0x{ffsp['toc_addr']:06x} flash_size=0x{ffsp['flash_size']:08x} "
            f"repeats={report['rounds']}"
        ),
    ]
    for e in ffsp["entries"]:
        lines.append(
            f"    {e['name']:16s} flash=0x{e['flash_off']:06x} "
            f"ddr=0x{e['ddr_addr']:08x} len={e['length']} crc32=0x{e['crc32']:08x}"
        )
    checks = " ".join(f"{k}={v}" for k, v in report["checks"].items())
    lines.append(f"  checks: {checks}")
    if report.get("build_id") is not None:
        lines.append(f"  FFFF_BUILD_ID={report['build_id']}")
    for key, path in report.get("written", {}).items():
        lines.append(f"  wrote {key}: {path}")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Offline reproducible FFSP/BootInfo acceptance"
    )
    ap.add_argument("--spec", type=Path, default=DEFAULT_SPEC)
    ap.add_argument(
        "--os-image",
        type=Path,
        help="Use this fixed ffff_os binary instead of the deterministic synthetic fixture",
    )
    ap.add_argument(
        "--build-id",
        help="FFFF_BUILD_ID used for the synthetic fixture; recorded as metadata with --os-image",
    )
    ap.add_argument("--rounds", type=int, default=2, help="Repeat count (>=2)")
    ap.add_argument(
        "--write-dir", type=Path, help="Optionally write bootinfo.bin/ffsp image"
    )
    ap.add_argument("--json", type=Path, help="Write machine-readable report JSON")
    ap.add_argument("--quiet", action="store_true", help="Only print the summary line")
    args = ap.parse_args(argv)

    try:
        os_bytes = None
        os_label = None
        if args.os_image is not None:
            os_bytes = args.os_image.read_bytes()
            os_label = str(args.os_image)
        report = run_reproducibility_check(
            args.spec,
            os_image=os_bytes,
            os_label=os_label,
            build_id=args.build_id,
            rounds=args.rounds,
            write_dir=args.write_dir,
        )
        if args.json is not None:
            text = json.dumps(report, indent=2, sort_keys=True) + "\n"
            if str(args.json) == "-":
                print(text, end="")
            else:
                args.json.parent.mkdir(parents=True, exist_ok=True)
                args.json.write_text(text, encoding="utf-8")
        if args.quiet:
            print(
                f"PASS bootinfo={report['bootinfo']['sha256']} "
                f"ffsp={report['ffsp']['sha256']}"
            )
        elif args.json is None or str(args.json) != "-":
            print(format_report(report))
        return 0
    except (OSError, ValueError, yaml.YAMLError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
