"""Check the exact little-endian ROM words used by the RMII probe."""

import re
import socket
import struct
import unittest
from pathlib import Path


def checksum_valid(data):
    total = sum(word for (word,) in struct.iter_unpack("!H", data))
    while total > 0xFFFF:
        total = (total & 0xFFFF) + (total >> 16)
    return total == 0xFFFF


class ProbeTest(unittest.TestCase):
    def test_ipv4_frame(self):
        rtl = Path(__file__).resolve().parents[2] / "rtl/board/rmii_live_probe.sv"
        src = rtl.read_text()
        words = re.findall(r"mac_tx_data <= 64'h([0-9a-fA-F]+)", src)
        base = b"".join(bytes.fromhex(word)[::-1] for word in words)
        self.assertEqual(len(base), 56)
        self.assertEqual(base[:14], bytes.fromhex("01005e7f4d020246464600020800"))
        ip = base[14:34]
        self.assertEqual(ip[0], 0x45)
        self.assertEqual(ip[8:10], bytes([1, 17]))
        self.assertEqual(ip[12:16], socket.inet_aton("10.77.0.2"))
        self.assertEqual(ip[16:], socket.inet_aton("239.255.77.2"))
        self.assertEqual(int.from_bytes(ip[2:4], "big"), 46)
        self.assertTrue(checksum_valid(ip))
        self.assertEqual(struct.unpack("!HHH", base[34:40]), (44552, 44553, 26))
        self.assertEqual(base[42:], b"FFFF-OS-IVIPv4")
        pseudo = ip[12:] + struct.pack("!HH", 17, 26)
        for seq in range(1200):
            udp = base[34:] + struct.pack("<HH", seq, seq ^ 0xFFFF)
            self.assertTrue(checksum_valid(pseudo + udp), seq)
