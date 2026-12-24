#!/usr/bin/env python3
"""Generate and strictly validate the FFSP `bootinfo.bin` (FFBI) for MinisysSoC.

Layout matches `os/src/bootinfo.rs` and SPEC §2.4 (little-endian,
4 KiB page aligned, `BootInfo` payload = 404 bytes padded with zeroes to 4096):

    offset  size  field
    0x000   16B   magic/version/size/platform_id (4 x u32)
    0x010   96B   ram_base..sysctrl_base (12 x u64, see BOOTINFO_STRUCT)
    0x070   16B   uart_irq/net_irq/flags/reserved0 (4 x u32)
    0x080    6B   mac_addr
    0x086    2B   nbd_port (u16)
    0x088    4B   ipv4_addr
    0x08C    4B   host_ipv4
    0x090    2B   overlay_port (reserved, not used by PageFS)
    0x092    2B   game_udp_port
    0x094  256B   cmdline
    0x194  3692B  zero padding to 4 KiB
"""

from __future__ import annotations

import argparse
import hashlib
import ipaddress
import struct
import sys
from pathlib import Path
from typing import Any

import yaml

BOOTINFO_MAGIC = 0x4646_4249  # little-endian value of "FFBI" in memory
BOOTINFO_VERSION = 1
BOOTINFO_PLATFORM_QEMU_VIRT = 1
BOOTINFO_PLATFORM_MINISYS_SOC = 2
PLATFORM_MINISYS_SOC = BOOTINFO_PLATFORM_MINISYS_SOC  # backwards-compatible export
BOOTINFO_PAYLOAD_BYTES = 404
BOOTINFO_PAGE_BYTES = 4096

FLAG_NONE = 0
FLAG_PMP_SUPPORTED = 1 << 0
FLAG_FROM_DTB = 1 << 1
FLAG_FROM_FFBI = 1 << 2
FLAG_BOOTINFO_DEFAULT = 1 << 3
KNOWN_FLAGS = (
    FLAG_PMP_SUPPORTED | FLAG_FROM_DTB | FLAG_FROM_FFBI | FLAG_BOOTINFO_DEFAULT
)

DEFAULT_DDR_BASE = 0x8000_0000
DEFAULT_DDR_SIZE = 0x2000_0000
DEFAULT_BOOTINFO_PA = 0x801F_F000
MIN_RESERVED_SIZE = 0x0020_0000

# Kernel BSP constants validated by `BootInfo::validate()`.
MINISYS_MMIO = {
    "uart_base": 0x1000_0000,
    "clint_base": 0x0200_0000,
    "plic_base": 0x0C00_0000,
    "net_base": 0x1001_0000,
    "sysctrl_base": 0x1002_0000,
}
QEMU_NET_BASE = 0x1000_1000

BOOTINFO_STRUCT = struct.Struct("<IIIIQQQQQQQQQQQQIIII6sH4s4sHH256s")
assert BOOTINFO_STRUCT.size == BOOTINFO_PAYLOAD_BYTES


class BootInfoError(ValueError):
    """Raised when a BootInfo image or input spec violates the BootInfo contract."""


def _require_mapping(parent: dict[str, Any], key: str) -> dict[str, Any]:
    value = parent.get(key)
    if not isinstance(value, dict):
        raise BootInfoError(f"spec missing mapping '{key}'")
    return value


def _require_int(
    parent: dict[str, Any],
    key: str,
    where: str,
    *,
    lo: int | None = None,
    hi: int | None = None,
) -> int:
    value = parent.get(key)
    if isinstance(value, bool) or not isinstance(value, int):
        raise BootInfoError(f"{where}.{key} must be an integer")
    if lo is not None and value < lo:
        raise BootInfoError(f"{where}.{key}={value:#x} below minimum {lo:#x}")
    if hi is not None and value > hi:
        raise BootInfoError(f"{where}.{key}={value:#x} exceeds maximum {hi:#x}")
    return value


def _parse_mac(value: Any) -> bytes:
    if not isinstance(value, str):
        raise BootInfoError("network.mac must be a colon-separated string")
    parts = value.split(":")
    if len(parts) != 6 or any(len(p) != 2 for p in parts):
        raise BootInfoError(f"invalid MAC address '{value}'")
    try:
        mac = bytes(int(p, 16) for p in parts)
    except ValueError as exc:
        raise BootInfoError(f"invalid MAC address '{value}'") from exc
    if mac == bytes(6):
        raise BootInfoError("MAC address must not be all zero")
    if mac[0] & 1:
        raise BootInfoError(f"MAC address '{value}' must be unicast (I/G bit clear)")
    return mac


def _parse_ipv4(value: Any, field: str) -> bytes:
    if not isinstance(value, str):
        raise BootInfoError(f"network.{field} must be a dotted IPv4 string")
    try:
        addr = ipaddress.IPv4Address(value)
    except ipaddress.AddressValueError as exc:
        raise BootInfoError(f"invalid network.{field} '{value}'") from exc
    packed = addr.packed
    if packed[0] == 0 or packed == bytes(4):
        raise BootInfoError(
            f"network.{field} '{value}' is not a usable unicast IPv4 address"
        )
    return packed


def _reserved_range(memory: dict[str, Any]) -> tuple[int, int]:
    ddr_base = _require_int(memory, "ddr_base", "memory", lo=0)
    ddr_size = _require_int(memory, "ddr_size", "memory", lo=1)
    bootinfo_pa = _require_int(memory, "bootinfo_pa", "memory", lo=0)
    bootinfo_size = _require_int(memory, "bootinfo_size", "memory", lo=1)
    if ddr_base != DEFAULT_DDR_BASE:
        raise BootInfoError(
            f"memory.ddr_base must be 0x{DEFAULT_DDR_BASE:x} for MinisysSoC"
        )
    if ddr_size == 0 or ddr_size > DEFAULT_DDR_SIZE or (ddr_size & 0xFFF) != 0:
        raise BootInfoError(
            f"memory.ddr_size=0x{ddr_size:x} invalid (must be 4 KiB aligned and <= 512 MiB)"
        )
    if (
        bootinfo_pa < ddr_base
        or bootinfo_pa + BOOTINFO_PAGE_BYTES > ddr_base + ddr_size
    ):
        raise BootInfoError(f"memory.bootinfo_pa=0x{bootinfo_pa:x} outside DDR range")
    if (bootinfo_pa & 0xFFF) != 0:
        raise BootInfoError(
            f"memory.bootinfo_pa=0x{bootinfo_pa:x} must be 4 KiB aligned"
        )
    if bootinfo_size != BOOTINFO_PAGE_BYTES:
        raise BootInfoError(
            f"memory.bootinfo_size=0x{bootinfo_size:x} must equal 0x{BOOTINFO_PAGE_BYTES:x}"
        )
    reserved_base = ddr_base
    reserved_size = max(MIN_RESERVED_SIZE, bootinfo_pa - ddr_base + bootinfo_size)
    if reserved_size & 0xFFF:
        reserved_size = (reserved_size + 0xFFF) & ~0xFFF
    if reserved_size > ddr_size:
        raise BootInfoError(
            f"reserved range 0x{reserved_base:x}+0x{reserved_size:x} exceeds DDR 0x{ddr_size:x}"
        )
    if not (
        reserved_base <= bootinfo_pa
        and bootinfo_pa + BOOTINFO_PAGE_BYTES <= reserved_base + reserved_size
    ):
        raise BootInfoError("bootinfo_pa outside reserved range")
    return reserved_base, reserved_size


def validate_bootinfo_spec(spec: dict[str, Any]) -> dict[str, Any]:
    """Validate config/minisys.yaml fields consumed by `bootinfo.bin` and derive expected fields."""
    if not isinstance(spec, dict):
        raise BootInfoError("spec must be a mapping")
    memory = _require_mapping(spec, "memory")
    clocks = _require_mapping(spec, "clocks")
    mmio = _require_mapping(spec, "mmio")
    net = _require_mapping(spec, "network")
    boot = _require_mapping(spec, "boot")

    boot_version = boot.get("version", 1)
    if boot_version != BOOTINFO_VERSION:
        raise BootInfoError(f"unsupported boot.version {boot_version!r}")
    flash_bytes_min = _require_int(boot, "flash_bytes_min", "boot", lo=1)
    if flash_bytes_min > 0x0100_0000:
        raise BootInfoError("flash_bytes_min exceeds 24-bit SPI window")
    toc_flash_addr = _require_int(boot, "toc_flash_addr", "boot", lo=0)
    if toc_flash_addr >= flash_bytes_min:
        raise BootInfoError("boot.toc_flash_addr must be below boot.flash_bytes_min")

    reserved_base, reserved_size = _reserved_range(memory)
    ddr_base = int(memory["ddr_base"])
    ddr_size = int(memory["ddr_size"])
    bootinfo_pa = int(memory["bootinfo_pa"])

    cpu_hz = _require_int(clocks, "cpu_hz", "clocks", lo=1)
    mtime_hz = _require_int(clocks, "mtime_hz", "clocks", lo=1)

    mmio_bases: dict[str, int] = {}
    mmio_ranges: list[tuple[str, int, int]] = []
    for dev in ("uart", "clint", "plic", "eth", "sysctrl"):
        entry = _require_mapping(mmio, dev)
        base = _require_int(entry, "base", f"mmio.{dev}", lo=1)
        size = _require_int(entry, "size", f"mmio.{dev}", lo=1)
        if base < 0x1_0000_0000 and base + size > 0x1_0000_0000:
            raise BootInfoError(f"mmio.{dev} range wraps 32-bit address space")
        mmio_bases[f"{dev}_base"] = base
        mmio_ranges.append((dev, base, base + size))
    mmio_ranges.sort(key=lambda r: r[1])
    for (n0, b0, e0), (n1, b1, e1) in zip(mmio_ranges, mmio_ranges[1:]):
        if e0 > b1:
            raise BootInfoError(
                f"mmio ranges overlap: {n0} [0x{b0:x},0x{e0:x}) and {n1} [0x{b1:x},0x{e1:x})"
            )

    uart_irq = _require_int(mmio["uart"], "irq", "mmio.uart", lo=1)
    net_irq = _require_int(mmio["eth"], "irq", "mmio.eth", lo=1)
    if uart_irq == net_irq:
        raise BootInfoError("mmio.uart.irq and mmio.eth.irq must differ")

    mac = _parse_mac(net.get("mac"))
    board_ip = _parse_ipv4(net.get("board_ip"), "board_ip")
    host_ip = _parse_ipv4(net.get("host_ip"), "host_ip")
    if board_ip == host_ip:
        raise BootInfoError("network.board_ip and network.host_ip must differ")

    nbd_port = _require_int(net, "nbd_port", "network", lo=1, hi=0xFFFF)
    overlay_port = _require_int(net, "overlay_port", "network", lo=0, hi=0xFFFF)
    game_udp_port = _require_int(net, "game_udp_port", "network", lo=1, hi=0xFFFF)
    if nbd_port == game_udp_port:
        raise BootInfoError("network.nbd_port and network.game_udp_port must differ")

    return {
        "magic": BOOTINFO_MAGIC,
        "version": BOOTINFO_VERSION,
        "size": BOOTINFO_PAYLOAD_BYTES,
        "platform_id": BOOTINFO_PLATFORM_MINISYS_SOC,
        "ram_base": ddr_base,
        "ram_size": ddr_size,
        "reserved_base": reserved_base,
        "reserved_size": reserved_size,
        "cpu_hz": cpu_hz,
        "mtime_hz": mtime_hz,
        "boot_unix_sec": 0,
        "uart_base": mmio_bases["uart_base"],
        "clint_base": mmio_bases["clint_base"],
        "plic_base": mmio_bases["plic_base"],
        "net_base": mmio_bases["eth_base"],
        "sysctrl_base": mmio_bases["sysctrl_base"],
        "uart_irq": uart_irq,
        "net_irq": net_irq,
        "flags": FLAG_NONE,
        "reserved0": 0,
        "mac_addr": mac,
        "nbd_port": nbd_port,
        "ipv4_addr": board_ip,
        "host_ipv4": host_ip,
        "overlay_port": overlay_port,
        "game_udp_port": game_udp_port,
        "cmdline": bytes(256),
        "bootinfo_pa": bootinfo_pa,
    }


def _format_mac(mac: bytes) -> str:
    return ":".join(f"{b:02x}" for b in mac)


def _format_ipv4(addr: bytes) -> str:
    return str(ipaddress.IPv4Address(addr))


def parse_bootinfo(data: bytes) -> dict[str, Any]:
    """Parse a 4096-byte BootInfo page without semantic policy checks."""
    if not isinstance(data, (bytes, bytearray, memoryview)):
        raise BootInfoError("BootInfo image must be bytes-like")
    raw = bytes(data)
    if len(raw) != BOOTINFO_PAGE_BYTES:
        raise BootInfoError(
            f"BootInfo image length {len(raw)} != {BOOTINFO_PAGE_BYTES}"
        )
    if any(raw[BOOTINFO_PAYLOAD_BYTES:]):
        raise BootInfoError("BootInfo padding after payload must be all zero")
    values = BOOTINFO_STRUCT.unpack_from(raw, 0)
    names = (
        "magic",
        "version",
        "size",
        "platform_id",
        "ram_base",
        "ram_size",
        "reserved_base",
        "reserved_size",
        "cpu_hz",
        "mtime_hz",
        "boot_unix_sec",
        "uart_base",
        "clint_base",
        "plic_base",
        "net_base",
        "sysctrl_base",
        "uart_irq",
        "net_irq",
        "flags",
        "reserved0",
        "mac_addr",
        "nbd_port",
        "ipv4_addr",
        "host_ipv4",
        "overlay_port",
        "game_udp_port",
        "cmdline",
    )
    fields = dict(zip(names, values))
    fields["mac"] = _format_mac(fields["mac_addr"])
    fields["board_ip"] = _format_ipv4(fields["ipv4_addr"])
    fields["host_ip"] = _format_ipv4(fields["host_ipv4"])
    fields["cmdline_str"] = (
        fields["cmdline"].split(b"\x00", 1)[0].decode("ascii", errors="replace")
    )
    return fields


def validate_bootinfo(
    data: bytes, spec: dict[str, Any] | None = None
) -> dict[str, Any]:
    """Strictly validate a bootinfo page, mirroring `BootInfo::validate()` plus spec matching."""
    fields = parse_bootinfo(data)
    expected = validate_bootinfo_spec(spec) if spec is not None else None

    def fail(msg: str) -> None:
        raise BootInfoError(f"invalid BootInfo: {msg}")

    if fields["magic"] != BOOTINFO_MAGIC:
        fail(f"bad magic 0x{fields['magic']:08x}")
    if fields["version"] != BOOTINFO_VERSION:
        fail(f"unsupported version {fields['version']}")
    if fields["size"] != BOOTINFO_PAYLOAD_BYTES:
        fail(f"bad payload size {fields['size']}")
    platform = fields["platform_id"]
    if platform not in (BOOTINFO_PLATFORM_QEMU_VIRT, BOOTINFO_PLATFORM_MINISYS_SOC):
        fail(f"unknown platform_id {platform}")
    if (
        fields["ram_base"] != DEFAULT_DDR_BASE
        or fields["ram_size"] == 0
        or fields["ram_size"] > DEFAULT_DDR_SIZE
        or (fields["ram_size"] & 0xFFF) != 0
    ):
        fail("invalid RAM range")
    res_base = fields["reserved_base"]
    res_size = fields["reserved_size"]
    if (
        (res_base & 0xFFF) != 0
        or (res_size & 0xFFF) != 0
        or res_size == 0
        or res_base < fields["ram_base"]
        or res_base + res_size > fields["ram_base"] + fields["ram_size"]
    ):
        fail("invalid reserved range")
    bootinfo_pa = (
        expected["bootinfo_pa"] if expected is not None else DEFAULT_BOOTINFO_PA
    )
    if not (
        res_base <= bootinfo_pa
        and bootinfo_pa + BOOTINFO_PAGE_BYTES <= res_base + res_size
    ):
        fail(f"BOOTINFO_PA 0x{bootinfo_pa:x} outside reserved range")
    if fields["cpu_hz"] == 0 or fields["mtime_hz"] == 0:
        fail("zero CPU/mtime frequency")
    if (
        fields["uart_base"] == 0
        or fields["clint_base"] == 0
        or fields["plic_base"] == 0
    ):
        fail("missing MMIO base")
    if fields["uart_irq"] == 0:
        fail("missing UART IRQ")
    if (
        fields["net_base"] == 0
        or fields["net_irq"] == 0
        or fields["net_irq"] == fields["uart_irq"]
    ):
        fail("invalid network base/IRQ")
    mac = fields["mac_addr"]
    if mac == bytes(6) or (mac[0] & 1) != 0:
        fail("invalid MAC address")
    if (
        fields["nbd_port"] == 0
        or fields["game_udp_port"] == 0
        or fields["nbd_port"] == fields["game_udp_port"]
    ):
        fail("invalid service ports")
    ip = fields["ipv4_addr"]
    hip = fields["host_ipv4"]
    if ip == bytes(4) or hip == bytes(4) or ip == hip or ip[0] == 0 or hip[0] == 0:
        fail("invalid IPv4 addresses")
    if fields["flags"] & ~KNOWN_FLAGS:
        fail(f"unknown flags 0x{fields['flags']:08x}")
    if fields["flags"] & FLAG_BOOTINFO_DEFAULT:
        fail("serialized BootInfo must not set FLAG_BOOTINFO_DEFAULT")
    if platform == BOOTINFO_PLATFORM_MINISYS_SOC:
        for key, expected_base in MINISYS_MMIO.items():
            if fields[key] != expected_base:
                fail(f"Minisys MMIO base mismatch for {key}: 0x{fields[key]:x}")
    else:
        if fields["sysctrl_base"] != 0 or fields["net_base"] != QEMU_NET_BASE:
            fail("QEMU MMIO bases mismatch platform")

    if expected is not None:
        for key in (
            "magic",
            "version",
            "size",
            "platform_id",
            "ram_base",
            "ram_size",
            "reserved_base",
            "reserved_size",
            "cpu_hz",
            "mtime_hz",
            "boot_unix_sec",
            "uart_base",
            "clint_base",
            "plic_base",
            "net_base",
            "sysctrl_base",
            "uart_irq",
            "net_irq",
            "flags",
            "reserved0",
            "mac_addr",
            "nbd_port",
            "ipv4_addr",
            "host_ipv4",
            "overlay_port",
            "game_udp_port",
            "cmdline",
        ):
            if fields[key] != expected[key]:
                raise BootInfoError(
                    f"BootInfo field {key} mismatch: got {fields[key]!r}, expected {expected[key]!r}"
                )
    return fields


def build_bootinfo(spec: dict[str, Any]) -> bytes:
    """Deterministically generate the 4096-byte bootinfo.bin from the single source config."""
    fields = validate_bootinfo_spec(spec)
    body = BOOTINFO_STRUCT.pack(
        fields["magic"],
        fields["version"],
        fields["size"],
        fields["platform_id"],
        fields["ram_base"],
        fields["ram_size"],
        fields["reserved_base"],
        fields["reserved_size"],
        fields["cpu_hz"],
        fields["mtime_hz"],
        fields["boot_unix_sec"],
        fields["uart_base"],
        fields["clint_base"],
        fields["plic_base"],
        fields["net_base"],
        fields["sysctrl_base"],
        fields["uart_irq"],
        fields["net_irq"],
        fields["flags"],
        fields["reserved0"],
        fields["mac_addr"],
        fields["nbd_port"],
        fields["ipv4_addr"],
        fields["host_ipv4"],
        fields["overlay_port"],
        fields["game_udp_port"],
        fields["cmdline"],
    )
    if len(body) != BOOTINFO_PAYLOAD_BYTES:
        raise AssertionError(
            f"layout mismatch: {len(body)} != {BOOTINFO_PAYLOAD_BYTES}"
        )
    image = body + bytes(BOOTINFO_PAGE_BYTES - len(body))
    validate_bootinfo(image, spec)
    return image


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Generate or verify MinisysSoC FFSP bootinfo.bin"
    )
    ap.add_argument(
        "--spec",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "config/minisys.yaml",
    )
    group = ap.add_mutually_exclusive_group(required=True)
    group.add_argument("-o", "--output", type=Path, help="Write generated bootinfo.bin")
    group.add_argument(
        "--verify", type=Path, help="Strictly verify an existing bootinfo.bin"
    )
    args = ap.parse_args(argv)

    try:
        spec = yaml.safe_load(args.spec.read_text(encoding="utf-8"))
        if not isinstance(spec, dict):
            raise BootInfoError("spec root must be a mapping")
        if args.verify:
            data = args.verify.read_bytes()
            fields = validate_bootinfo(data, spec)
            digest = hashlib.sha256(data).hexdigest()
            print(
                f"PASS: verified BootInfo {args.verify} ({len(data)} bytes, payload={BOOTINFO_PAYLOAD_BYTES}, "
                f"platform={fields['platform_id']} mac={fields['mac']} ip={fields['board_ip']} "
                f"host={fields['host_ip']} nbd_port={fields['nbd_port']} "
                f"game_udp_port={fields['game_udp_port']} sha256={digest})"
            )
            return 0
        image = build_bootinfo(spec)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(image)
        digest = hashlib.sha256(image).hexdigest()
        print(
            f"BUILT: {args.output} ({len(image)} bytes, payload={BOOTINFO_PAYLOAD_BYTES}, sha256={digest})"
        )
        return 0
    except (OSError, ValueError, yaml.YAMLError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
