"""Validate LAN8720A probe packets from the isolated Minisys interface."""
import argparse
from pathlib import Path
import socket
import struct
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=float, default=145)
    args = parser.parse_args()
    name = "enp0s20f0u1u2c2"
    net = Path("/sys/class/net") / name
    if (net / "address").read_text().strip() != "e4:66:e5:82:4f:55":
        parser.error("unexpected Minisys adapter")
    start = time.monotonic()
    expected = 0
    seen = set()
    sequence_errors = 0
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, name.encode() + b"\0")
        group = "239.255.77.2"
        sock.bind((group, 44553))
        membership = struct.pack("=4s4si", socket.inet_aton(group), bytes(4),
                                 socket.if_nametoindex(name))
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, membership)
        sock.settimeout(1)
        while time.monotonic() - start < args.seconds:
            try:
                packet, addr = sock.recvfrom(2048)
            except TimeoutError:
                continue
            if addr != ("10.77.0.2", 44552):
                continue
            if len(packet) != 18:
                raise SystemExit("invalid probe payload length")
            magic, seq, inverse = struct.unpack("<14sHH", packet)
            if magic != b"FFFF-OS-IVIPv4" or seq ^ inverse != 0xffff:
                raise SystemExit("invalid probe payload")
            print(f"{time.monotonic()-start:.3f} seq={seq}", flush=True)
            if seq != expected:
                sequence_errors += 1
                print(f"expected {expected}, got {seq}", flush=True)
            seen.add(seq)
            expected = seq + 1
            if expected == 1200:
                if sequence_errors:
                    raise SystemExit(f"{len(seen)} unique datagrams, {sequence_errors} sequence errors")
                print("PASS 1200 consecutive probe datagrams")
                return
    raise SystemExit(f"timeout after {len(seen)} unique datagrams")


if __name__ == "__main__":
    main()
