"""Send identifiable, limited-broadcast IPv4 UDP test frames on the Minisys cable."""
import argparse
from pathlib import Path
import socket
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--interval", type=float, default=0.23)
    args = parser.parse_args()
    name = "enp0s20f0u1u2c2"
    net = Path("/sys/class/net") / name
    if (net / "address").read_text().strip() != "e4:66:e5:82:4f:55":
        parser.error("unexpected Minisys adapter")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, name.encode() + b"\0")
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_TTL, 1)
        sock.bind(("0.0.0.0", 44551))
        for _ in range(args.rounds):
            for size in (64, 512, 1472):
                if (net / "carrier").read_text().strip() != "1":
                    raise SystemExit("lost carrier")
                sent = sock.sendto(b"\x55" * size, ("255.255.255.255", 44552))
                print(time.time(), sent, flush=True)
                time.sleep(args.interval)


if __name__ == "__main__":
    main()
