#!/usr/bin/env python3
"""Write assets/board/ffsp-m2-bootinfo.bin to the Minisys QSPI flash at 0x400000."""

from __future__ import annotations

import argparse
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import flash_host as fh

REPO = Path(__file__).resolve().parents[2]
DEFAULT_IMAGE = REPO / "assets/board/ffsp-m2-bootinfo.bin"
FLASH_BASE = 0x400000
PAGE = 0x100


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("image", nargs="?", type=Path, default=DEFAULT_IMAGE)
    args = ap.parse_args()
    img = args.image.read_bytes()
    if not img or len(img) % PAGE:
        raise SystemExit("image must be a non-empty multiple of 256 bytes")
    host = fh.FlashHost()
    try:
        host.read_some(0.2)
        jid = fh.id_cmd(host)
        print("JEDEC_ID", jid.hex(), flush=True)
        if jid != bytes.fromhex("20ba19"):
            raise SystemExit("unexpected JEDEC ID")
        end = FLASH_BASE + len(img)
        blocks = list(range(FLASH_BASE, (end + 0xFFFF) & ~0xFFFF, 0x10000))
        t0 = time.monotonic()
        for i, block in enumerate(blocks):
            fh.cmd_erase(host, block)
            print(
                f"ERASE {i + 1}/{len(blocks)} 0x{block:06x} t={time.monotonic() - t0:.1f}s",
                flush=True,
            )
        pages = 0
        for addr in range(FLASH_BASE, end, PAGE):
            fh.cmd_page(host, addr, img[addr - FLASH_BASE : addr - FLASH_BASE + PAGE])
            pages += 1
            if pages % 200 == 0:
                print(
                    f"WRITE {pages} page=0x{addr:06x} t={time.monotonic() - t0:.1f}s",
                    flush=True,
                )
        print(f"WRITE_DONE {pages} pages t={time.monotonic() - t0:.1f}s", flush=True)
        for addr in range(FLASH_BASE, end, PAGE):
            if (
                fh.cmd_read(host, addr)
                != img[addr - FLASH_BASE : addr - FLASH_BASE + PAGE]
            ):
                raise RuntimeError(f"verify mismatch at 0x{addr:06x}")
        print(
            f"FFSP_WRITE_VERIFY_PASS pages={pages} bytes={len(img)} t={time.monotonic() - t0:.1f}s",
            flush=True,
        )
    finally:
        host.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
