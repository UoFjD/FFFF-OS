"""Typed single-source-of-truth platform model and derivation-time invariants."""

from __future__ import annotations

import hashlib
import ipaddress
import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import yaml

from . import schema as schema_mod

BY = "tools.ffff_build.gen v1"


@dataclass(frozen=True)
class Region:
    name: str
    base: int
    size: int

    @property
    def end(self) -> int:
        return self.base + self.size

    @property
    def is_page_aligned(self) -> bool:
        return (self.base & 0xFFF) == 0 and (self.size & 0xFFF) == 0

    @property
    def is_pow2_size(self) -> bool:
        return self.size > 0 and (self.size & (self.size - 1)) == 0

    def overlaps(self, other: "Region") -> bool:
        return self.base < other.end and other.base < self.end

    def contains(self, addr: int, length: int = 1) -> bool:
        return self.base <= addr and (addr + length) <= self.end


@dataclass(frozen=True)
class PlatformModel:
    raw: dict[str, Any]
    spec_rel: str
    spec_sha256: str

    @property
    def profile(self) -> str:
        return self.raw["profile"]

    @property
    def board(self) -> str:
        return self.raw["board"]

    @property
    def cpu(self) -> dict[str, Any]:
        return self.raw["cpu"]

    @property
    def clocks(self) -> dict[str, Any]:
        return self.raw["clocks"]

    @property
    def memory(self) -> dict[str, Any]:
        return self.raw["memory"]

    @property
    def mmio(self) -> dict[str, Any]:
        return self.raw["mmio"]

    @property
    def boot(self) -> dict[str, Any]:
        return self.raw["boot"]

    @property
    def network(self) -> dict[str, Any]:
        return self.raw["network"]

    @property
    def ddr_region(self) -> Region:
        return Region("ddr", self.memory["ddr_base"], self.memory["ddr_size"])

    @property
    def cpu_period_ns(self) -> str:
        return f"{1e9 / self.clocks['cpu_hz']:.3f}"

    @property
    def aot_hw_flags(self) -> str:
        return "--hw-aot-lookup" if self.cpu["aot_lookup"] else ""

    @property
    def all_regions(self) -> list[Region]:
        regs = [self.ddr_region]
        if self.memory["debug_rom_enabled"]:
            regs.append(
                Region(
                    "debug_rom",
                    self.memory["debug_rom_base"],
                    self.memory["debug_rom_size"],
                )
            )
        for name, cfg in self.mmio.items():
            regs.append(Region(name, cfg["base"], cfg["size"]))
        return regs


def load_model(spec_path: Path, schema_path: Path, repo_root: Path) -> PlatformModel:
    spec_bytes = spec_path.read_bytes()
    spec_sha = hashlib.sha256(spec_bytes).hexdigest()
    raw = yaml.safe_load(spec_bytes.decode("utf-8"))
    schema_doc = json.loads(schema_path.read_text(encoding="utf-8"))
    schema_errors = schema_mod.validate(raw, schema_doc)
    if schema_errors:
        raise ValueError("Schema validation failed:\n  " + "\n  ".join(schema_errors))
    try:
        rel = spec_path.resolve().relative_to(repo_root.resolve()).as_posix()
    except ValueError:
        rel = str(spec_path)
    return PlatformModel(raw=raw, spec_rel=rel, spec_sha256=spec_sha)


def check_invariants(model: PlatformModel) -> list[str]:
    """Collect every cross-layer hardware/software invariant violation."""
    errors: list[str] = []
    if model.clocks["cpu_hz"] != model.clocks["mtime_hz"]:
        errors.append("clocks: CPU and CLINT share MIG ui_clk")
    cpu = model.cpu
    mem = model.memory
    mmio = model.mmio
    boot = model.boot
    net = model.network
    ddr = model.ddr_region

    # 1. VIPT L1 invariant (P0): NaxRiscv indexes read/evict by VA and write/refill by PA.
    if (
        cpu["l1i_bytes"] % cpu["l1i_ways"] != 0
        or (cpu["l1i_bytes"] // cpu["l1i_ways"]) > 4096
    ):
        errors.append(
            f"cpu.l1i: way size {cpu['l1i_bytes']} / {cpu['l1i_ways']} exceeds 4096 B Sv39 page size"
        )
    if (
        cpu["l1d_bytes"] % cpu["l1d_ways"] != 0
        or (cpu["l1d_bytes"] // cpu["l1d_ways"]) > 4096
    ):
        errors.append(
            f"cpu.l1d: way size {cpu['l1d_bytes']} / {cpu['l1d_ways']} exceeds 4096 B Sv39 page size"
        )
    if cpu["pipe_ways_write"] and cpu["with_distributed_ram"]:
        errors.append(
            "cpu: pipe_ways_write=true is incompatible with with_distributed_ram=true (async tags)"
        )
    if cpu["ext_sram_aot"] and not cpu["aot_lookup"]:
        errors.append("cpu: ext_sram_aot=true requires on-chip aot_lookup=true")

    # 2. Address regions: page-aligned, pow2 size, 32-bit PA, non-overlapping.
    regions = model.all_regions
    for reg in regions:
        if not reg.is_page_aligned:
            errors.append(
                f"region.{reg.name}: 0x{reg.base:08x}+0x{reg.size:x} not 4 KiB aligned"
            )
        if not reg.is_pow2_size:
            errors.append(f"region.{reg.name}: size 0x{reg.size:x} is not power-of-two")
        if reg.end > 0x1_0000_0000:
            errors.append(f"region.{reg.name}: end 0x{reg.end:x} exceeds 32-bit PA")
    for i, left in enumerate(regions):
        for right in regions[i + 1 :]:
            if left.overlaps(right):
                errors.append(
                    f"region overlap: {left.name}[0x{left.base:08x}..0x{left.end:08x}) "
                    f"and {right.name}[0x{right.base:08x}..0x{right.end:08x})"
                )

    # 3. CLINT 64-bit requirement (P1) & distinct PLIC IRQs.
    if mmio["clint"]["data_width"] != 64:
        errors.append(
            f"mmio.clint.data_width must be 64 to avoid split mtimecmp writes, got {mmio['clint']['data_width']}"
        )
    if mmio["uart"]["irq"] == mmio["eth"]["irq"]:
        errors.append(
            f"mmio IRQs collide: uart={mmio['uart']['irq']} eth={mmio['eth']['irq']}"
        )

    # 4. Ethernet MTU 1500 queue bounds.
    eth = mmio["eth"]
    if eth["max_frame"] > eth["slot_bytes"] - 4:
        errors.append(
            f"mmio.eth: max_frame {eth['max_frame']} exceeds slot_bytes-4 ({eth['slot_bytes'] - 4})"
        )
    if eth["max_frame"] < eth["mtu"] + 18:
        errors.append(
            f"mmio.eth: max_frame {eth['max_frame']} < mtu+18 ({eth['mtu'] + 18})"
        )

    # 5. Reset vector, BootInfo, and FFSP partitions strictly inside DDR & Flash.
    if not ddr.contains(cpu["reset_vector"], 4):
        if not (
            mem["debug_rom_enabled"]
            and Region(
                "debug_rom", mem["debug_rom_base"], mem["debug_rom_size"]
            ).contains(cpu["reset_vector"], 4)
        ):
            errors.append(
                f"cpu.reset_vector 0x{cpu['reset_vector']:08x} outside DDR (and debug_rom disabled)"
            )
    if not ddr.contains(mem["bootinfo_pa"], mem["bootinfo_size"]):
        errors.append(f"memory.bootinfo_pa 0x{mem['bootinfo_pa']:08x} outside DDR")
    if (mem["bootinfo_pa"] & 0xFFF) != 0:
        errors.append(
            f"memory.bootinfo_pa 0x{mem['bootinfo_pa']:08x} not 4 KiB aligned"
        )

    if boot["spi_read_opcode"] != 0x03:
        errors.append(
            f"boot.spi_read_opcode must be 0x03 (3-byte universal read for 4/16 MiB Flash), got 0x{boot['spi_read_opcode']:02x}"
        )
    if boot["flash_bytes_min"] > 0x0100_0000:
        errors.append("boot.flash_bytes_min exceeds the 24-bit SPI address window")
    if boot["toc_flash_addr"] < 0x0040_0000:
        errors.append(
            "boot.toc_flash_addr overlaps the 4 MiB FPGA configuration region"
        )
    if (boot["toc_flash_addr"] & 0xFFF) != 0 or boot["toc_flash_addr"] >= boot[
        "flash_bytes_min"
    ]:
        errors.append(
            f"boot.toc_flash_addr 0x{boot['toc_flash_addr']:08x} invalid for flash_bytes_min 0x{boot['flash_bytes_min']:08x}"
        )
    seen_parts: set[str] = set()
    for part in boot["partitions"]:
        if part["name"] in seen_parts:
            errors.append(f"boot.partitions: duplicate name {part['name']!r}")
        seen_parts.add(part["name"])
        if not ddr.contains(part["load"], 4096):
            errors.append(
                f"boot.partitions.{part['name']}: load 0x{part['load']:08x} outside 512 MiB DDR"
            )

    # 6. Isolated lab network sanity.
    subnet = ipaddress.ip_network(net["subnet"], strict=False)
    host_ip = ipaddress.ip_address(net["host_ip"])
    board_ip = ipaddress.ip_address(net["board_ip"])
    if host_ip not in subnet or board_ip not in subnet:
        errors.append(f"network: host_ip/board_ip not inside subnet {net['subnet']}")
    if host_ip == board_ip:
        errors.append("network: host_ip and board_ip must differ")
    ports = [
        net["game_udp_port"],
        net["nbd_port"],
        net["overlay_port"],
        net["shell_port"],
    ]
    if len(set(ports)) != len(ports):
        errors.append(f"network: duplicate service ports {ports}")

    return errors
