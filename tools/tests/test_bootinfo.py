"""Unit tests for FFSP bootinfo.bin generation/layout."""

import struct
import unittest
from pathlib import Path

import yaml

from tools.build_bootinfo import BOOTINFO_MAGIC, BOOTINFO_PAYLOAD_BYTES, build_bootinfo

ROOT = Path(__file__).resolve().parents[2]


class TestBootInfo(unittest.TestCase):
    def test_bootinfo_layout_and_fields(self):
        spec = yaml.safe_load(
            (ROOT / "config/minisys.yaml").read_text(encoding="utf-8")
        )
        data = build_bootinfo(spec)
        self.assertEqual(len(data), 4096)
        magic, version, size, platform = struct.unpack_from("<IIII", data, 0)
        self.assertEqual(
            (magic, version, size, platform),
            (BOOTINFO_MAGIC, 1, BOOTINFO_PAYLOAD_BYTES, 2),
        )
        ram_base, ram_size, reserved_base, reserved_size = struct.unpack_from(
            "<4Q", data, 16
        )
        self.assertEqual((ram_base, ram_size), (0x80000000, 0x20000000))
        self.assertLessEqual(reserved_base, 0x801FF000)
        self.assertGreaterEqual(reserved_base + reserved_size, 0x80200000)
        cpu_hz, mtime_hz, boot_unix_sec = struct.unpack_from("<3Q", data, 48)
        self.assertEqual((cpu_hz, mtime_hz), (90909091, 90909091))
        self.assertEqual(boot_unix_sec, 0)
        uart_base, clint_base, plic_base, net_base, sysctrl_base = struct.unpack_from(
            "<5Q", data, 72
        )
        self.assertEqual(
            (uart_base, clint_base, plic_base, net_base, sysctrl_base),
            (0x10000000, 0x02000000, 0x0C000000, 0x10010000, 0x10020000),
        )
        uart_irq, net_irq, flags, reserved0 = struct.unpack_from("<4I", data, 112)
        self.assertEqual((uart_irq, net_irq, flags, reserved0), (1, 2, 0, 0))
        self.assertEqual(data[128:134], bytes.fromhex("024646460002"))
        nbd_port = struct.unpack_from("<H", data, 134)[0]
        self.assertEqual(nbd_port, 10820)
        self.assertEqual(data[136:140], bytes([10, 77, 0, 2]))
        self.assertEqual(data[140:144], bytes([10, 77, 0, 1]))
        overlay_port, game_udp_port = struct.unpack_from("<HH", data, 144)
        self.assertEqual((overlay_port, game_udp_port), (10821, 34197))
        self.assertEqual(data[148:404], bytes(256))
        self.assertEqual(data[404:], bytes(4096 - 404))


if __name__ == "__main__":
    unittest.main()
