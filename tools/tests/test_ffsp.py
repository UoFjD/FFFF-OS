"""Unit tests for tools/build_ffsp.py (FFSP v1 + IEEE CRC32 cold-boot packager)."""

import unittest

from tools.build_ffsp import build_ffsp_image, verify_ffsp_image


class TestBuildFfsp(unittest.TestCase):
    def test_roundtrip_two_partitions(self):
        p0 = bytes(range(256)) * 5 + b"TAIL"
        p1 = b"FFBI" + b"\x00" * 4092
        img, manifest = build_ffsp_image(
            [("kernel", p0, 0x8000_0000), ("bootinfo", p1, 0x801F_F000)],
            toc_addr=0x28_0000,
            flash_size=0x40_0000,
        )
        self.assertEqual(len(manifest), 2)
        verified = verify_ffsp_image(img, toc_addr=0x28_0000, flash_size=0x40_0000)
        self.assertEqual(verified, manifest)

    def test_corrupted_payload_rejected(self):
        img, _ = build_ffsp_image(
            [("kernel", b"ABCD" * 32, 0x8000_0000)],
            toc_addr=0x28_0000,
            flash_size=0x40_0000,
        )
        bad = bytearray(img)
        bad[0x1005] ^= 0x01
        with self.assertRaises(ValueError):
            verify_ffsp_image(bytes(bad), toc_addr=0x28_0000, flash_size=0x40_0000)

    def test_ddr_out_of_bounds_rejected(self):
        with self.assertRaises(ValueError):
            build_ffsp_image(
                [("bad", b"X" * 16, 0x9FFF_FFF8)],
                toc_addr=0x28_0000,
                flash_size=0x40_0000,
            )


if __name__ == "__main__":
    unittest.main()
