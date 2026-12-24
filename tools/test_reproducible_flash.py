#!/usr/bin/env python3
"""Offline acceptance CLI for reproducible FFSP v1 + BootInfo firmware.

Examples:
  python3 -B tools/test_reproducible_flash.py
  FFFF_BUILD_ID=fixed00000000 make m1-gate
  python3 -B tools/test_reproducible_flash.py --os-image build/os/ffff-os-m1.bin \
      --build-id fixed00000000

For the self-contained real-kernel build + FFSP acceptance use
``tools/test_real_repro.py``.

Never touches real Flash/JTAG/UART/board hardware.
"""

from __future__ import annotations

import sys
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from tools.reproducible_flash import main

if __name__ == "__main__":
    raise SystemExit(main())
