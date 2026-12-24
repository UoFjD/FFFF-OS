"""Canonical artifacts and settings for the 192x192 pregenerated Vanilla map.

Both the QEMU M3 gate and the Minisys board entry (`--serve-small`) use these
paths and settings. Historical larger maps are intentionally not referenced.
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

FACTORIO_VERSION = "2.1.24"
VANILLA_SAVE_NAME = "vanilla.zip"
VANILLA_MAP_SIZE = 192
VANILLA_SEED = 424242

VANILLA_PREGEN_SAVE = Path("assets/factorio/vanilla-192-pregenerated.zip")
M2_BASE_EXT2 = Path("build/os/m2_run/lower_v1.ext2")
M3_BASE_EXT2 = Path("build/m3/factorio-m3.ext2")
SMALL_EXT2 = M3_BASE_EXT2
KERNEL_ELF = Path("build/os/ffff-os-m2.elf")
KERNEL_BIN = Path("build/os/ffff-os-m2.bin")
BOOTINFO_BIN = Path("build/os/bootinfo.bin")
HOST_CLIENT_DIR = Path(os.environ.get("FFFF_FACTORIO_CLIENT", "assets/factorio/client"))
HOST_CLIENT_BIN = HOST_CLIENT_DIR / "bin/x64/factorio"

VANILLA_BENCHMARK_TICKS = 100
LOADING_MARKER = f"Loading map /rw/saves/{VANILLA_SAVE_NAME}"


def require_file(path: Path, label: str, hint: str | None = None) -> Path:
    if not path.is_file():
        message = f"Missing {label}: {path}"
        if hint:
            message += f" ({hint})"
        raise RuntimeError(message)
    return path


def mod_list() -> dict[str, Any]:
    """Vanilla-only mod list shared by the guest server and host client."""
    return {
        "mods": [
            {"name": "base", "enabled": True},
            {"name": "elevated-rails", "enabled": False},
            {"name": "quality", "enabled": False},
            {"name": "recycler", "enabled": False},
            {"name": "space-age", "enabled": False},
        ]
    }


def map_gen_settings() -> dict[str, int]:
    return {
        "width": VANILLA_MAP_SIZE,
        "height": VANILLA_MAP_SIZE,
        "seed": VANILLA_SEED,
    }


def server_settings() -> dict[str, Any]:
    return {
        "name": "FFFF-OS M3 Server",
        "description": "Factorio 2.1.24 Headless on FFFF-OS RV64",
        "max_players": 4,
        "visibility": {"public": False, "lan": True},
        "require_user_verification": False,
        "autosave_interval": 0,
        "auto_pause": False,
        "allow_commands": "admins-only",
    }


def server_command(port: int, bind: str = "0.0.0.0") -> str:
    """Guest shell command that starts the canonical Vanilla save in background."""
    return (
        "run -b /rw/bin/aot_runner -c /rw/config/config.ini "
        "--mod-directory /rw/mods "
        f"--start-server /rw/saves/{VANILLA_SAVE_NAME} "
        f"--server-settings /rw/server-settings.json --port {int(port)} --bind {bind}"
    )


def benchmark_command(ticks: int = VANILLA_BENCHMARK_TICKS) -> str:
    return (
        "run /rw/bin/aot_runner -c /rw/config/config.ini "
        f"--mod-directory /rw/mods --benchmark /rw/saves/{VANILLA_SAVE_NAME} "
        f"--benchmark-ticks {int(ticks)} --no-log-rotation"
    )
