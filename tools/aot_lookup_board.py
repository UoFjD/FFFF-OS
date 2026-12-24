"""Hardware-only AOT-lookup Factorio/SPEC PageFS image and board planning helpers.

This module never runs QEMU, Vivado, or opens UART/JTAG/Flash devices.  It
builds the distinct lookup board ext2 image, inspects it offline with debugfs,
and produces the plan consumed by ``tools/m2_board.py --aot-lookup``.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools import ext2_image, factorio_asset, m3_gate, spec_aot_sets, vanilla_small
from tools.m1_gate import build_env, sha256_file
from tools.nbd_cow import image_id

REPO = REPO_ROOT

LOOKUP_EXT2 = Path("build/m3/factorio-m3-lookup.ext2")
LOOKUP_AOT_DIR = Path("build/m3/aot-lookup")
LOOKUP_RUNNER_ELF = Path("build/m3/aot_runner.elf")
LOOKUP_BITSTREAM = Path("assets/board/minisys_board_top_aotlookup.bit")
LOOKUP_LTX = Path("assets/board/minisys_board_top_aotlookup.ltx")

LOOKUP_BITSTREAM_ENV = "FFFF_LOOKUP_BITSTREAM"
LOOKUP_LTX_ENV = "FFFF_LOOKUP_LTX"
LOOKUP_OPT_IN_ENV = "FFFF_BOARD_LOOKUP_OPT_IN"
LOOKUP_OPT_IN_VALUE = "1"
EXPECTED_BENCH_CHECKSUM = "4015238786"

SPEC_INPUT_GUEST = "spec/input/test.txt"
SPEC_EXPECTED_GUEST = "spec/output/test.out"
SPEC_CORE_COMMANDS = (
    (
        "spec-lookup",
        "/rw/spec/aot-lookup",
        "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-lookup /rw/spec/input/test.txt",
    ),
    (
        "spec-baseline",
        "/rw/spec/aot-baseline",
        "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-baseline /rw/spec/input/test.txt",
    ),
)
SPEC_UNALIGNED_COMMANDS = (
    (
        "spec-lookup-unaligned",
        "/rw/spec/aot-lookup-unaligned",
        "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-lookup-unaligned /rw/spec/input/test.txt",
    ),
    (
        "spec-baseline-unaligned",
        "/rw/spec/aot-baseline-unaligned",
        "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-baseline-unaligned /rw/spec/input/test.txt",
    ),
)
def _ext2_guest_path(guest_dir: str) -> str:
    path = guest_dir.strip("/")
    return path[len("rw/") :] if path.startswith("rw/") else path


SPEC_AOT_DIRS = tuple(
    _ext2_guest_path(spec["guest_dir"]) for spec in spec_aot_sets.SETS.values()
)
SPEC_MARKERS = (
    "[AOT-EXIT] code=0",
    "Deep Sjeng version 3.2 SPEC",
    "Allocated 7000000 hash entries",
    "Analyzing 15 plies...",
    "Nodes:",
    "exited code=0",
)
FACTORIO_VERSION_MARKERS = ("Version: 2.1.24", "exited code=0")

# Static extras staged beside the generated /rw/spec/aot-* directories.
SPEC_EXTRA_FILES = (
    (
        "bin/deepsjeng_r",
        "assets/spec2017/bin/deepsjeng_r.native.rv64",
        0o755,
        "baseline-native",
    ),
    (
        SPEC_INPUT_GUEST.strip("/"),
        "assets/spec2017/data/test/input/test.txt",
        0o644,
        "input",
    ),
    (
        SPEC_EXPECTED_GUEST.strip("/"),
        "assets/spec2017/data/test/output/test.out",
        0o644,
        "expected",
    ),
    (
        "spec/aot-lookup.json",
        "assets/spec2017/aot-lookup.json",
        0o644,
        "metadata",
    ),
)


def _resolve(repo: Path, path: Path | str) -> Path:
    p = Path(path)
    return p if p.is_absolute() else repo / p


def spec_items(
    repo: Path = REPO, *, aot_sets_dir: Path | None = None
) -> tuple[list[ext2_image.PackItem], dict[str, Any]]:
    """Stage aot_runner SPEC AOT directories, test input, expected and metadata."""
    items: list[ext2_image.PackItem] = []
    metadata: dict[str, Any] = {}
    sets_root = (
        spec_aot_sets.extract_sets(repo)
        if aot_sets_dir is None
        else _resolve(repo, aot_sets_dir)
    )
    for set_name, set_spec in spec_aot_sets.SETS.items():
        guest_dir = _ext2_guest_path(set_spec["guest_dir"])
        for name in spec_aot_sets.AOT_FILES:
            source = sets_root / set_name / name
            if not source.is_file():
                raise RuntimeError(f"Missing SPEC AOT set file: {source}")
            data = source.read_bytes()
            guest_path = f"{guest_dir}/{name}"
            items.append(
                ext2_image.PackItem(guest_path, ext2_image.KIND_FILE, 0o644, data)
            )
            metadata[guest_path] = {
                "source": f"{set_name}/{name}",
                "role": f"aot-set:{set_name}",
                "bytes": len(data),
                "sha256": sha256_file(source),
            }
    for guest_path, rel, mode, role in SPEC_EXTRA_FILES:
        source = repo / rel
        if not source.is_file():
            raise RuntimeError(f"Missing SPEC board asset: {source}")
        data = source.read_bytes()
        items.append(
            ext2_image.PackItem(guest_path, ext2_image.KIND_FILE, mode, data)
        )
        metadata[guest_path] = {
            "source": rel,
            "role": role,
            "bytes": len(data),
            "sha256": sha256_file(source),
        }
    return items, metadata


def ensure_runner_elf(repo: Path = REPO) -> Path:
    runner = repo / LOOKUP_RUNNER_ELF
    if runner.is_file():
        return runner
    rv_bin = repo / "toolchains" / "rv64" / "bin"
    return m3_gate.build_aot_runner(
        repo,
        build_env(repo),
        rv_bin / "riscv64-buildroot-linux-gnu-objcopy",
        rv_bin / "riscv64-buildroot-linux-gnu-readelf",
    )


def build_lookup_image(
    repo: Path = REPO,
    dest: Path | None = None,
    *,
    runner_elf: Path | None = None,
    aot_dir: Path | None = None,
    quiet: bool = False,
) -> tuple[Path, ext2_image.PackSummary]:
    """Build/inspectable deterministic lookup PageFS image (no QEMU/hardware)."""
    out = _resolve(repo, dest) if dest is not None else repo / LOOKUP_EXT2
    out.parent.mkdir(parents=True, exist_ok=True)
    stamp_path = out.with_name(out.name + ".stamp.json")
    if aot_dir is None:
        aot_dir = factorio_asset.extract_aot_lookup(repo, repo / LOOKUP_AOT_DIR)
    else:
        aot_dir = _resolve(repo, aot_dir)
    if runner_elf is None:
        runner_elf = ensure_runner_elf(repo)
    else:
        runner_elf = _resolve(repo, runner_elf)

    save_zip = vanilla_small.require_file(
        repo / vanilla_small.VANILLA_PREGEN_SAVE,
        "192x192 pregenerated Vanilla save",
        "restore assets/factorio/vanilla-192-pregenerated.zip",
    )
    spec_pack_items, spec_meta = spec_items(repo)
    for name in m3_gate.M3_AOT_FILES:
        if not (aot_dir / name).is_file():
            raise RuntimeError(f"Missing lookup AOT artifact: {aot_dir / name}")

    stamp = {
        "schema": "ffff-aot-lookup-ext2-v2",
        "variant": "lookup",
        "flags": list(factorio_asset.AOT_LOOKUP_FLAGS),
        "builder_sha256": sha256_file(repo / "tools/ext2_image.py"),
        "runner_sha256": sha256_file(runner_elf),
        "save_rel": str(vanilla_small.VANILLA_PREGEN_SAVE),
        "save_sha256": sha256_file(save_zip),
        "save_bytes": save_zip.stat().st_size,
        "map_size": vanilla_small.VANILLA_MAP_SIZE,
        "seed": vanilla_small.VANILLA_SEED,
        "aot_archive_sha256": factorio_asset.AOT_LOOKUP_ARCHIVE_SHA256,
        "spec_aot_sets_sha256": spec_aot_sets.load_manifest(repo)["aot_sets"][
            "archive_sha256"
        ],
        "meta_sha256": sha256_file(aot_dir / "pie-meta.bin"),
        "code_sha256": sha256_file(aot_dir / "pie-code.bin"),
        "code_size": (aot_dir / "pie-code.bin").stat().st_size,
        "spec_files": spec_meta,
    }
    if out.is_file() and stamp_path.is_file():
        try:
            old = json.loads(stamp_path.read_text(encoding="utf-8"))
            if old.get("stamp") == stamp and image_id(out) == old["image_id_hex"]:
                return out, ext2_image.PackSummary(
                    output=out,
                    image_id_hex=old["image_id_hex"],
                    entry_count=old["entry_count"],
                    total_image_bytes=old["total_image_bytes"],
                )
        except Exception:
            pass

    if not quiet:
        print(
            "[lookup-board] Packing hardware-only Factorio + SPEC lookup ext2...",
            flush=True,
        )
    items = m3_gate.collect_m3_ext2_items(
        repo,
        aot_dir,
        runner_elf,
        aot_files=m3_gate.M3_AOT_FILES,
        extra_items=spec_pack_items,
        save_zip=save_zip,
    )
    summary = ext2_image.build(items, out)
    stamp_path.write_text(
        json.dumps(
            {
                "stamp": stamp,
                "image_id_hex": summary.image_id_hex,
                "entry_count": summary.entry_count,
                "total_image_bytes": summary.total_image_bytes,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    if not quiet:
        print(
            f"[lookup-board] Built {out}: {summary.total_image_bytes / (1024 * 1024):.1f} MiB, "
            f"{summary.entry_count} entries, image_id={summary.image_id_hex[:16]}...",
            flush=True,
        )
    return out, summary


def _debugfs_stat(image: Path, guest_path: str) -> tuple[str, int, int]:
    proc = subprocess.run(
        ["debugfs", "-R", f"stat /{guest_path.strip('/')}", str(image)],
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    text = proc.stdout
    if proc.returncode != 0 or "Inode:" not in text:
        raise RuntimeError(
            f"missing /{guest_path} in {image}: {proc.stderr.strip() or text.strip()}"
        )
    match = re.search(r"Type:\s+(\w+)\s+Mode:\s+0([0-7]+)", text)
    if not match:
        raise RuntimeError(f"cannot parse debugfs stat for /{guest_path}")
    kind, mode = match.group(1), int(match.group(2), 8)
    size_match = re.search(r"\bSize:\s+(\d+)", text)
    size = int(size_match.group(1)) if size_match else 0
    return kind, mode, size


def verify_lookup_image(image: Path, repo: Path = REPO) -> dict[str, Any]:
    """Inspect the lookup ext2 contents offline with debugfs."""
    image = _resolve(repo, image)
    if not image.is_file():
        raise RuntimeError(f"missing lookup ext2 image: {image}")
    expected: dict[str, tuple[str, int | None]] = {
        "bin": ("directory", None),
        "bin/aot_runner": ("regular", None),
        "factorio/aot": ("directory", None),
        "spec": ("directory", None),
        "spec/input": ("directory", None),
        "spec/output": ("directory", None),
    }
    for name in m3_gate.M3_AOT_FILES:
        expected[f"factorio/aot/{name}"] = (
            "regular",
            factorio_asset.AOT_LOOKUP_FILE_BYTES[name],
        )
    for guest_dir in SPEC_AOT_DIRS:
        expected[guest_dir] = ("directory", None)
    spec_pack_items, _ = spec_items(repo)
    for item in spec_pack_items:
        expected[item.rel_path] = ("regular", len(item.data))
    checked: dict[str, Any] = {}
    for path, (kind, size) in expected.items():
        got_kind, mode, got_size = _debugfs_stat(image, path)
        if got_kind != kind:
            raise RuntimeError(f"/{path}: expected {kind}, got {got_kind}")
        if size is not None and got_size != size:
            raise RuntimeError(
                f"/{path}: expected size {size}, got {got_size}"
            )
        checked[path] = {"type": got_kind, "mode": f"{mode:o}", "size": got_size}
    return {
        "image": str(image),
        "image_id_hex": image_id(image),
        "bytes": image.stat().st_size,
        "entries": checked,
    }


def lookup_assets(
    repo: Path = REPO,
    *,
    board_assets: Path | None = None,
    bitstream: Path | None = None,
    ltx: Path | None = None,
) -> tuple[Path, Path]:
    if board_assets is None:
        board_assets = Path(
            os.environ.get("FFFF_BOARD_ASSETS", str(repo / "assets/board"))
        ).resolve()
    else:
        board_assets = _resolve(repo, board_assets)
    bit = (
        _resolve(repo, bitstream)
        if bitstream is not None
        else Path(
            os.environ.get(
                LOOKUP_BITSTREAM_ENV,
                str(board_assets / LOOKUP_BITSTREAM.name),
            )
        ).resolve()
    )
    ltx_path = (
        _resolve(repo, ltx)
        if ltx is not None
        else Path(
            os.environ.get(
                LOOKUP_LTX_ENV,
                str(board_assets / LOOKUP_LTX.name),
            )
        ).resolve()
    )
    return bit, ltx_path


def require_lookup_opt_in(env: dict[str, str] | None = None) -> None:
    env = os.environ if env is None else env
    if env.get(LOOKUP_OPT_IN_ENV) != LOOKUP_OPT_IN_VALUE:
        raise RuntimeError(
            "refusing hardware access for AOT lookup: requires explicit opt-in "
            f"{LOOKUP_OPT_IN_ENV}={LOOKUP_OPT_IN_VALUE}; use --dry-run for an "
            "offline plan (no UART/JTAG/Vivado/Flash access)"
        )


def build_lookup_plan(
    repo: Path = REPO,
    *,
    image: Path | None = None,
    board_assets: Path | None = None,
    bitstream: Path | None = None,
    ltx: Path | None = None,
    benchmark: bool = False,
    benchmark_ticks: int = vanilla_small.VANILLA_BENCHMARK_TICKS,
    unaligned: bool = False,
    baseline_spec: bool = False,
    program_bitstream: bool = False,
) -> dict[str, Any]:
    image_path = _resolve(repo, image) if image is not None else repo / LOOKUP_EXT2
    bit, ltx_path = lookup_assets(
        repo, board_assets=board_assets, bitstream=bitstream, ltx=ltx
    )
    commands: list[dict[str, Any]] = [
        {
            "label": "factorio-version",
            "command": "run /rw/bin/aot_runner --version",
            "expect": list(FACTORIO_VERSION_MARKERS),
        }
    ]
    selected = list(SPEC_CORE_COMMANDS)
    if unaligned or baseline_spec:
        selected.extend(SPEC_UNALIGNED_COMMANDS)
    for label, aot_dir, cmd in selected:
        commands.append(
            {
                "label": label,
                "command": cmd,
                "aot_dir": aot_dir,
                "expect": list(SPEC_MARKERS),
                "expected_output_file": f"/rw/{SPEC_EXPECTED_GUEST}",
            }
        )
    if benchmark:
        cmd = vanilla_small.benchmark_command(benchmark_ticks)
        entry: dict[str, Any] = {
            "label": "factorio-benchmark",
            "command": cmd,
            "expect": [
                f"Loading map /rw/saves/{vanilla_small.VANILLA_SAVE_NAME}",
                f"Performed {benchmark_ticks} updates",
                "exited code=0",
            ],
        }
        if benchmark_ticks == vanilla_small.VANILLA_BENCHMARK_TICKS:
            entry["expect_checksum"] = EXPECTED_BENCH_CHECKSUM
        commands.append(entry)

    bit_meta: dict[str, Any] = {
        "path": str(bit),
        "exists": bit.is_file(),
    }
    ltx_meta: dict[str, Any] = {
        "path": str(ltx_path),
        "exists": ltx_path.is_file(),
    }
    if bit.is_file():
        bit_meta["bytes"] = bit.stat().st_size
        bit_meta["sha256"] = sha256_file(bit)
    if ltx_path.is_file():
        ltx_meta["sha256"] = sha256_file(ltx_path)
    return {
        "mode": "aot-lookup",
        "hardware_only": True,
        "uses_qemu": False,
        "variant": "lookup",
        "image": str(image_path),
        "image_exists": image_path.is_file(),
        "bitstream": bit_meta,
        "ltx": ltx_meta,
        "program_bitstream": bool(program_bitstream),
        "opt_in_env": LOOKUP_OPT_IN_ENV,
        "opt_in_value": LOOKUP_OPT_IN_VALUE,
        "spec_input_file": f"/rw/{SPEC_INPUT_GUEST}",
        "spec_expected_output_file": f"/rw/{SPEC_EXPECTED_GUEST}",
        "spec_expected_note": (
            "stock SPEC TTSIZE=15M reference; modified TTSIZE=7M binaries print "
            "Allocated 7000000 hash entries. SPEC board commands run through "
            "aot_runner --aot-dir (lookup and baseline comparison); compare "
            "same-board outputs and verify clean exit/markers."
        ),
        "serial_commands": commands,
        "forbidden": [
            "running lookup artifacts under QEMU",
            "Flash reads/writes/programming",
            "overwriting baseline assets or assets/board/minisys_board_top.bit/.ltx",
        ],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    build = sub.add_parser(
        "build-image",
        help="pack the hardware-only lookup Factorio+SPEC board ext2 image",
    )
    build.add_argument("--image", type=Path, default=None)
    build.add_argument("--runner", type=Path, default=None)
    build.add_argument("--aot-dir", type=Path, default=None)
    build.add_argument("--verify", action="store_true")
    inspect = sub.add_parser("verify-image", help="inspect lookup ext2 via debugfs")
    inspect.add_argument("--image", type=Path, default=None)
    inspect.add_argument("--json", action="store_true")
    plan = sub.add_parser(
        "plan", help="print the offline hardware plan for m2_board --aot-lookup"
    )
    plan.add_argument("--json", action="store_true")
    plan.add_argument("--image", type=Path, default=None)
    plan.add_argument("--bitstream", type=Path, default=None)
    plan.add_argument("--ltx", type=Path, default=None)
    plan.add_argument("--benchmark", action="store_true")
    plan.add_argument(
        "--benchmark-ticks", type=int, default=vanilla_small.VANILLA_BENCHMARK_TICKS
    )
    plan.add_argument("--unaligned", action="store_true")
    plan.add_argument("--baseline-spec", action="store_true")
    args = parser.parse_args(argv)

    if args.command == "build-image":
        image, summary = build_lookup_image(
            REPO,
            args.image,
            runner_elf=args.runner,
            aot_dir=args.aot_dir,
        )
        if args.verify:
            checked = verify_lookup_image(image, REPO)
            print(f"[lookup-board] verified {len(checked['entries'])} entries")
        print(
            f"{image} entries={summary.entry_count} "
            f"image_id={summary.image_id_hex}"
        )
        return 0
    if args.command == "verify-image":
        image = args.image if args.image is not None else LOOKUP_EXT2
        checked = verify_lookup_image(image, REPO)
        if args.json:
            print(json.dumps(checked, indent=2))
        else:
            print(
                f"{checked['image']}: {len(checked['entries'])} entries, "
                f"id={checked['image_id_hex'][:16]}..."
            )
        return 0
    if args.command == "plan":
        result = build_lookup_plan(
            REPO,
            image=args.image,
            bitstream=args.bitstream,
            ltx=args.ltx,
            benchmark=args.benchmark,
            benchmark_ticks=args.benchmark_ticks,
            unaligned=args.unaligned,
            baseline_spec=args.baseline_spec,
        )
        if args.json:
            print(json.dumps(result, indent=2))
        else:
            print(f"image: {result['image']} (exists={result['image_exists']})")
            print(
                f"bitstream: {result['bitstream']['path']} "
                f"(exists={result['bitstream']['exists']})"
            )
            print(f"ltx: {result['ltx']['path']} (exists={result['ltx']['exists']})")
            for item in result["serial_commands"]:
                print(f"  {item['label']}: {item['command']}")
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
