"""Pinned Factorio 2.1.24 ARM64 headless server asset and AOT variant helpers.

The baseline AOT translation is intentionally built on demand from the pinned
server ELF (see ``tools/m3_gate.py``) so QEMU gates always use the portable
baseline image without CUSTOM-0 instructions.  The hardware AOT-lookup variant
is stored as a pinned compressed archive and must only be used on hardware
that implements ``NaxAotLookupPlugin``; never run it under QEMU.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import tarfile
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
ARCHIVE = REPO / "assets/factorio/factorio-headless_linux-arm64_2.1.24.tar.xz"
ARCHIVE_SHA256 = "141bd7aaa199fcf7e223dcaca8877aec1d6deaa9c4ac03b7a8c60ef37b6afb98"
ARM_ELF_SHA256 = "cda871c258914ec16270c3f99ac2d971dffd28d0535c9e7dc639e52eb3189db8"
SAVE_ARCHIVE = REPO / "assets/factorio/vanilla-192-pregenerated.zip"

AOT_BASELINE_FLAGS = ("--register-cache", "--eager-flags")
AOT_LOOKUP_FLAGS = ("--register-cache", "--eager-flags", "--hw-aot-lookup")
AOT_LOOKUP_ARCHIVE = REPO / "assets/factorio/factorio-aot-lookup.tar.xz"
AOT_LOOKUP_ARCHIVE_SHA256 = (
    "477b8b6cb2f4c067fef6d636429b4307f7fe15f42ef0dd0680343762876e5f15"
)
AOT_LOOKUP_MANIFEST = REPO / "assets/factorio/factorio-aot-lookup.json"
AOT_LOOKUP_FILES = (
    "guest0.page.bin",
    "guest1.page.bin",
    "guest2.page.bin",
    "guest3.page.bin",
    "pie-code.bin",
    "pie-fp-signals.bin",
    "pie-meta.bin",
)
AOT_LOOKUP_FILE_BYTES = {
    "guest0.page.bin": 18318249,
    "guest1.page.bin": 41863184,
    "guest2.page.bin": 3149928,
    "guest3.page.bin": 2167112,
    "pie-code.bin": 166223276,
    "pie-fp-signals.bin": 3809212,
    "pie-meta.bin": 12008,
}
AOT_LOOKUP_FILE_SHA256 = {
    "guest0.page.bin": "cd8501267e7ef42a5b41624f97ca9e503d6a0243db6856421568e20c28423cb2",
    "guest1.page.bin": "89b352b6b7960a9209e58c1dfc03256d88a406c822feb31f918706fa97ed137e",
    "guest2.page.bin": "8228079739e09070526021843ab72a4dfb5f792928fc36969882d32e960975e1",
    "guest3.page.bin": "cc9347eb326a57f55dc582df4ae1bca20187fab7ec2157cc2dc0c04a8fa80ee6",
    "pie-code.bin": "e2939e326e9750173722e3ad598d46f8d5d8b0dd12ee9734c6fdf867710d3805",
    "pie-fp-signals.bin": "b1c673dac44c83d4222965701bd8a83c6c00bab3c946171c28a6a76c23f9ce30",
    "pie-meta.bin": "db460c75811dfb1a54cb36f2a3d6e8dae420825cbb9acd3747d403baea5d1bea",
}
AOT_LOOKUP_DEFAULT_DEST = Path("build/m3/aot-lookup")

AOT_VARIANTS = {
    "baseline": {
        "flags": AOT_BASELINE_FLAGS,
        "stored_archive": None,
        "manifest": None,
        "qemu_compatible": True,
    },
    "lookup": {
        "flags": AOT_LOOKUP_FLAGS,
        "stored_archive": AOT_LOOKUP_ARCHIVE,
        "manifest": AOT_LOOKUP_MANIFEST,
        "qemu_compatible": False,
    },
}


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def aot_flags(variant: str) -> tuple[str, ...]:
    try:
        return tuple(AOT_VARIANTS[variant]["flags"])
    except KeyError as exc:
        raise ValueError(f"unknown Factorio AOT variant: {variant}") from exc


def aot_variant_for_qemu(variant: str = "baseline") -> str:
    """Validate that a QEMU gate only ever selects the baseline translation."""
    if variant not in AOT_VARIANTS:
        raise ValueError(f"unknown Factorio AOT variant: {variant}")
    if not AOT_VARIANTS[variant]["qemu_compatible"]:
        raise RuntimeError(
            f"Factorio AOT variant {variant!r} uses CUSTOM-0 instructions and "
            "cannot run under QEMU; use the baseline variant for QEMU gates "
            "and the lookup variant only on hardware with AOT lookup enabled"
        )
    return variant


def require_aot_lookup_archive(repo: Path = REPO) -> Path:
    archive = repo / AOT_LOOKUP_ARCHIVE.relative_to(REPO)
    if not archive.is_file():
        raise RuntimeError(
            f"Missing Factorio hardware AOT-lookup archive: {archive}; "
            "restore assets/factorio/factorio-aot-lookup.tar.xz"
        )
    if sha256(archive) != AOT_LOOKUP_ARCHIVE_SHA256:
        raise RuntimeError(f"Factorio AOT-lookup archive SHA-256 mismatch: {archive}")
    return archive


def verify_aot_lookup_manifest(repo: Path = REPO) -> dict:
    manifest_path = repo / AOT_LOOKUP_MANIFEST.relative_to(REPO)
    if not manifest_path.is_file():
        raise RuntimeError(f"Missing Factorio AOT-lookup manifest: {manifest_path}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    require_aot_lookup_archive(repo)
    if manifest.get("stored_archive_sha256") != AOT_LOOKUP_ARCHIVE_SHA256:
        raise RuntimeError("Factorio AOT-lookup manifest archive SHA-256 mismatch")
    if manifest.get("stored_archive_bytes") != (
        repo / AOT_LOOKUP_ARCHIVE.relative_to(REPO)
    ).stat().st_size:
        raise RuntimeError("Factorio AOT-lookup manifest archive size mismatch")
    if tuple(manifest.get("flags", ())) != AOT_LOOKUP_FLAGS:
        raise RuntimeError("Factorio AOT-lookup manifest flags mismatch")
    files = manifest.get("files", {})
    if set(files) != set(AOT_LOOKUP_FILES):
        raise RuntimeError("Factorio AOT-lookup manifest file set mismatch")
    for name in AOT_LOOKUP_FILES:
        entry = files[name]
        if entry.get("sha256") != AOT_LOOKUP_FILE_SHA256[name]:
            raise RuntimeError(f"Factorio AOT-lookup manifest hash mismatch: {name}")
        if entry.get("bytes") != AOT_LOOKUP_FILE_BYTES[name]:
            raise RuntimeError(f"Factorio AOT-lookup manifest size mismatch: {name}")
    return manifest


def _verify_aot_lookup_dir(directory: Path) -> bool:
    for name in AOT_LOOKUP_FILES:
        path = directory / name
        if (
            not path.is_file()
            or path.stat().st_size != AOT_LOOKUP_FILE_BYTES[name]
            or sha256(path) != AOT_LOOKUP_FILE_SHA256[name]
        ):
            return False
    return True


def extract_aot_lookup(
    repo: Path = REPO, dest: Path | None = None
) -> Path:
    """Extract the pinned hardware-only AOT-lookup translation to ``dest``."""
    archive = require_aot_lookup_archive(repo)
    verify_aot_lookup_manifest(repo)
    out = Path(dest) if dest is not None else repo / AOT_LOOKUP_DEFAULT_DEST
    if not out.is_absolute():
        out = repo / out
    if _verify_aot_lookup_dir(out):
        return out
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="aot-lookup-", dir=out.parent))
    try:
        with tarfile.open(archive, "r:xz") as tf:
            members = {}
            for member in tf.getmembers():
                if (
                    not member.isfile()
                    or Path(member.name).name != member.name
                    or member.name not in AOT_LOOKUP_FILES
                ):
                    raise RuntimeError(
                        f"Unexpected member in {AOT_LOOKUP_ARCHIVE.name}: {member.name}"
                    )
                members[member.name] = member
            if set(members) != set(AOT_LOOKUP_FILES):
                raise RuntimeError(
                    f"Incomplete Factorio AOT-lookup archive: {AOT_LOOKUP_ARCHIVE.name}"
                )
            for name in AOT_LOOKUP_FILES:
                target = tmp / name
                with tf.extractfile(members[name]) as src, target.open("wb") as dst:
                    assert src is not None
                    shutil.copyfileobj(src, dst)
                os.chmod(target, 0o644)
                if (
                    target.stat().st_size != AOT_LOOKUP_FILE_BYTES[name]
                    or sha256(target) != AOT_LOOKUP_FILE_SHA256[name]
                ):
                    raise RuntimeError(
                        f"Extracted Factorio AOT-lookup hash mismatch: {name}"
                    )
        if out.exists():
            shutil.rmtree(out)
        tmp.rename(out)
    finally:
        if tmp.exists():
            shutil.rmtree(tmp)
    return out


def ensure_extracted(repo: Path = REPO) -> Path:
    """Return build/a0/factorio, extracting the pinned archive if needed."""
    out = repo / "build/a0"
    elf = out / "factorio/bin/arm64/factorio"
    if elf.is_file() and sha256(elf) == ARM_ELF_SHA256:
        return out / "factorio"
    archive = repo / ARCHIVE.relative_to(REPO)
    if not archive.is_file():
        raise RuntimeError(f"Missing Factorio server asset: {archive}")
    if sha256(archive) != ARCHIVE_SHA256:
        raise RuntimeError("Factorio server archive SHA-256 mismatch")
    out.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "r:xz") as tf:
        tf.extractall(out, filter="data")
    if not elf.is_file() or sha256(elf) != ARM_ELF_SHA256:
        raise RuntimeError("Extracted Factorio ARM64 server ELF SHA-256 mismatch")
    return out / "factorio"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    verify = sub.add_parser(
        "verify-lookup", help="verify the pinned hardware AOT-lookup archive/manifest"
    )
    verify.add_argument("--json", action="store_true")
    extract = sub.add_parser(
        "extract-lookup",
        help="extract the hardware-only AOT-lookup translation for board packaging",
    )
    extract.add_argument("--dest", type=Path, default=None)
    args = parser.parse_args(argv)
    if args.command == "verify-lookup":
        manifest = verify_aot_lookup_manifest(REPO)
        if args.json:
            print(json.dumps(manifest, indent=2))
        else:
            print(
                f"{AOT_LOOKUP_ARCHIVE.relative_to(REPO)} "
                f"sha256={AOT_LOOKUP_ARCHIVE_SHA256} "
                f"bytes={manifest['stored_archive_bytes']}"
            )
        return 0
    if args.command == "extract-lookup":
        out = extract_aot_lookup(REPO, args.dest)
        print(out)
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
