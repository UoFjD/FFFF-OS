"""Build/extract SPEC CPU 2017 531 deepsjeng_r AOT runtime artifact sets.

Each set is the exact on-disk ``aot pie`` output consumed by
``aot_runner --aot-dir <dir>`` (``pie-meta.bin``, ``pie-code.bin``,
``pie-fp-signals.bin`` and the guest page files).  The archive is pinned in
``assets/spec2017/aot-lookup.json``; compressed size is tiny because the
guest's large BSS is not stored in the page files.

No QEMU or hardware is launched here.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import shutil
import struct
import subprocess
import tarfile
import tempfile
from pathlib import Path
from typing import Any

from tools.m1_gate import build_env

REPO = Path(__file__).resolve().parents[1]

GUEST_ELF = Path("assets/spec2017/bin/deepsjeng_r.arm64.board")
UNALIGNED_PROFILE = Path("assets/spec2017/profiles/deepsjeng_r.unaligned.pcs")
ARCHIVE = Path("assets/spec2017/aot/deepsjeng_r-aot-sets.tar.xz")
MANIFEST = Path("assets/spec2017/aot-lookup.json")
DEFAULT_EXTRACT = Path("build/spec2017/aot-sets")

AOT_FILES = (
    "pie-meta.bin",
    "pie-code.bin",
    "pie-fp-signals.bin",
    "guest0.page.bin",
    "guest1.page.bin",
)

BASE_FLAGS = ("--register-cache", "--eager-flags")
LOOKUP_FLAG = "--hw-aot-lookup"
UNALIGNED_FLAGS = ("--unaligned-profile", str(UNALIGNED_PROFILE))
SETS: dict[str, dict[str, Any]] = {
    "baseline": {
        "guest_dir": "/rw/spec/aot-baseline",
        "flags": BASE_FLAGS,
        "lookup": False,
    },
    "baseline-unaligned": {
        "guest_dir": "/rw/spec/aot-baseline-unaligned",
        "flags": (*BASE_FLAGS, *UNALIGNED_FLAGS),
        "lookup": False,
    },
    "lookup": {
        "guest_dir": "/rw/spec/aot-lookup",
        "flags": (*BASE_FLAGS, LOOKUP_FLAG),
        "lookup": True,
    },
    "lookup-unaligned": {
        "guest_dir": "/rw/spec/aot-lookup-unaligned",
        "flags": (*BASE_FLAGS, LOOKUP_FLAG, *UNALIGNED_FLAGS),
        "lookup": True,
    },
}

LOOKUP = 0x0006878B
FILL_TRANSLATED = 0x02F6900B
FILL_NATIVE = 0x02D6900B
FLUSH = 0x0400200B
LOOKUP_MASK, LOOKUP_VALUE = 0xFFF0707F, 0x0000000B
FILL_MASK, FILL_VALUE = 0xFE007FFF, 0x0200100B
FLUSH_MASK, FLUSH_VALUE = 0xFFFFFFFF, 0x0400200B
EXPECTED_LOOKUP = {LOOKUP: 172, FILL_TRANSLATED: 1, FILL_NATIVE: 1}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def load_manifest(repo: Path) -> dict[str, Any]:
    path = repo / MANIFEST
    if not path.is_file():
        raise RuntimeError(f"missing SPEC manifest: {path}")
    return json.loads(path.read_text(encoding="utf-8"))


def inspect_set(directory: Path, *, expect_lookup: bool) -> dict[str, Any]:
    missing = [name for name in AOT_FILES if not (directory / name).is_file()]
    if missing:
        raise RuntimeError(f"missing AOT files in {directory}: {missing}")
    meta = (directory / "pie-meta.bin").read_bytes()
    if len(meta) < 240 or meta[:8] != b"AOTMETA1":
        raise RuntimeError(f"invalid pie-meta.bin in {directory}")
    version, header_bytes = struct.unpack_from("<II", meta, 8)
    if version != 1 or header_bytes != 240:
        raise RuntimeError(f"unexpected pie-meta.bin version/layout in {directory}")
    lo, count, map_offset, rx_size = struct.unpack_from("<4Q", meta, 16)
    load_count, import_count = struct.unpack_from("<II", meta, 216)
    if load_count != 2 or import_count != 30:
        raise RuntimeError(
            f"unexpected SPEC load/import count in {directory}: "
            f"{load_count}/{import_count}"
        )
    code = (directory / "pie-code.bin").read_bytes()
    if len(code) != rx_size or map_offset + count * 4 != rx_size:
        raise RuntimeError(f"inconsistent SPEC PC map metadata in {directory}")
    words: collections.Counter[int] = collections.Counter()
    pc = 0
    while pc < map_offset:
        half = struct.unpack_from("<H", code, pc)[0]
        if half & 3 == 3:
            word = struct.unpack_from("<I", code, pc)[0]
            if word & 0x7F == 0x0B:
                words[word] += 1
            pc += 4
        else:
            pc += 2
    if pc != map_offset:
        raise RuntimeError(f"instruction stream boundary mismatch in {directory}")
    for word in words:
        matches = sum(
            (
                word & LOOKUP_MASK == LOOKUP_VALUE,
                word & FILL_MASK == FILL_VALUE,
                word & FLUSH_MASK == FLUSH_VALUE,
            )
        )
        if matches != 1:
            raise RuntimeError(
                f"CUSTOM-0 word {word:#010x} does not match plugin decode in {directory}"
            )
    if expect_lookup:
        if dict(words) != EXPECTED_LOOKUP:
            raise RuntimeError(
                f"unexpected lookup CUSTOM-0 encodings in {directory}: {dict(words)}"
            )
    elif words:
        raise RuntimeError(
            f"baseline AOT set contains CUSTOM-0 words in {directory}: {dict(words)}"
        )
    files = {
        name: {
            "bytes": (directory / name).stat().st_size,
            "sha256": sha256_file(directory / name),
        }
        for name in AOT_FILES
    }
    return {
        "files": files,
        "image": {
            "lo": lo,
            "count": count,
            "map_offset": map_offset,
            "rx_size": rx_size,
            "load_count": load_count,
            "import_count": import_count,
        },
        "custom0": {
            "total": sum(words.values()),
            "encoded_words": {f"{k:#010x}": v for k, v in sorted(words.items())},
            "lookup_sites": words[LOOKUP],
        },
    }


def _write_deterministic_archive(source_root: Path, archive: Path) -> None:
    archive.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "w:xz", preset=6) as tf:
        for set_name in sorted(SETS):
            directory = source_root / set_name
            info = tarfile.TarInfo(set_name)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            info.mtime = 0
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            tf.addfile(info)
            for name in sorted(AOT_FILES):
                path = directory / name
                info = tarfile.TarInfo(f"{set_name}/{name}")
                info.size = path.stat().st_size
                info.mode = 0o644
                info.mtime = 0
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                with path.open("rb") as stream:
                    tf.addfile(info, stream)


def ensure_compiler(repo: Path = REPO, build_root: Path | None = None) -> Path:
    compiler = repo / "build/aot/aot"
    if compiler.is_file():
        return compiler
    if build_root is None:
        build_root = repo / "build/spec2017/aot-compiler"
    build_root.mkdir(parents=True, exist_ok=True)
    capstone = repo / "toolchains/capstone"
    env = build_env(repo)
    env["CAPSTONE_INCLUDE"] = str(capstone / "include")
    env["CAPSTONE_LIB"] = (
        f"-L{capstone / 'lib'} -Wl,-rpath,{capstone / 'lib'} -l:libcapstone.so.5"
    )
    proc = subprocess.run(
        ["make", "-C", "aot", "-j1", "all", f"BUILD={build_root}"],
        cwd=repo,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"failed to build AOT compiler:\n{proc.stdout[-2000:]}")
    compiler = build_root / "aot"
    if not compiler.is_file():
        raise RuntimeError(f"AOT compiler missing after build: {compiler}")
    return compiler


def _build_one_set(
    repo: Path, set_name: str, compiler: Path, build_root: Path
) -> Path:
    spec = SETS[set_name]
    out = build_root / set_name
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    flags = [str(flag) for flag in spec["flags"]]
    cmd = [
        str(compiler),
        "pie",
        str(repo / GUEST_ELF),
        str(out),
        *flags,
    ]
    proc = subprocess.run(
        cmd,
        cwd=repo,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        check=False,
    )
    (build_root / f"{set_name}.log").write_text(proc.stdout, encoding="utf-8")
    if proc.returncode != 0:
        raise RuntimeError(
            f"SPEC AOT set {set_name} failed (rc={proc.returncode}):\n"
            + proc.stdout[-2000:]
        )
    if "0 untranslated instruction sites" not in proc.stdout:
        raise RuntimeError(f"SPEC AOT set {set_name} translation incomplete")
    if spec["lookup"]:
        if "Hardware AOT lookup enabled at 172 indirect jump sites" not in proc.stdout:
            raise RuntimeError(f"SPEC AOT set {set_name} missing lookup sites")
    elif "Hardware AOT lookup" in proc.stdout:
        raise RuntimeError(f"baseline SPEC AOT set {set_name} unexpectedly enabled lookup")
    inspect_set(out, expect_lookup=spec["lookup"])
    return out


def build_sets(
    repo: Path = REPO,
    *,
    archive: Path | None = None,
    manifest_path: Path | None = None,
    compiler: Path | None = None,
    build_root: Path | None = None,
) -> dict[str, Any]:
    """Translate all four sets and write the deterministic archive + manifest."""
    if not (repo / GUEST_ELF).is_file():
        raise RuntimeError(f"missing SPEC guest ELF: {repo / GUEST_ELF}")
    if not (repo / UNALIGNED_PROFILE).is_file():
        raise RuntimeError(f"missing SPEC unaligned profile: {repo / UNALIGNED_PROFILE}")
    if compiler is None:
        compiler = ensure_compiler(repo, build_root)
    if build_root is None:
        build_root = repo / "build/spec2017/aot-sets"
    else:
        build_root = Path(build_root)
    build_root.mkdir(parents=True, exist_ok=True)
    archive = repo / ARCHIVE if archive is None else Path(archive)
    manifest_path = repo / MANIFEST if manifest_path is None else Path(manifest_path)

    metadata: dict[str, Any] = {}
    source_root = build_root / "extracted"
    source_root.mkdir(parents=True, exist_ok=True)
    for set_name, spec in SETS.items():
        out = _build_one_set(repo, set_name, compiler, build_root)
        if (source_root / set_name).exists():
            shutil.rmtree(source_root / set_name)
        shutil.copytree(out, source_root / set_name)
        inspected = inspect_set(out, expect_lookup=spec["lookup"])
        metadata[set_name] = {
            "guest_dir": spec["guest_dir"],
            "flags": list(spec["flags"]),
            **inspected,
        }
    _write_deterministic_archive(source_root, archive)
    section = {
        "archive": str(archive.relative_to(repo))
        if archive.is_relative_to(repo)
        else str(archive),
        "archive_sha256": sha256_file(archive),
        "archive_bytes": archive.stat().st_size,
        "sets": metadata,
    }
    if manifest_path == repo / MANIFEST:
        manifest = load_manifest(repo)
    elif manifest_path.is_file():
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    else:
        manifest = {}
    manifest["aot_sets"] = section
    manifest_path.write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    return section


def extract_sets(
    repo: Path = REPO, dest: Path | None = None, *, verify: bool = True
) -> Path:
    """Extract and verify the pinned SPEC AOT archive into ``dest``."""
    archive = repo / ARCHIVE
    if not archive.is_file():
        raise RuntimeError(f"missing SPEC AOT sets archive: {archive}")
    manifest = load_manifest(repo)
    section = manifest.get("aot_sets")
    if not isinstance(section, dict):
        raise RuntimeError("manifest missing aot_sets section")
    if sha256_file(archive) != section.get("archive_sha256"):
        raise RuntimeError(f"SPEC AOT sets archive SHA-256 mismatch: {archive}")
    if archive.stat().st_size != section.get("archive_bytes"):
        raise RuntimeError(f"SPEC AOT sets archive size mismatch: {archive}")
    expected_files = {
        f"{set_name}/{name}" for set_name in SETS for name in AOT_FILES
    }
    out = repo / DEFAULT_EXTRACT if dest is None else Path(dest)
    if not out.is_absolute():
        out = repo / out

    def matching_existing() -> bool:
        if not out.is_dir():
            return False
        try:
            for set_name, spec in SETS.items():
                info = inspect_set(out / set_name, expect_lookup=spec["lookup"])
                pinned = section["sets"][set_name]
                if (
                    info["files"] != pinned["files"]
                    or info["image"] != pinned["image"]
                    or info["custom0"] != pinned["custom0"]
                ):
                    return False
        except Exception:
            return False
        return True

    if verify and matching_existing():
        return out
    out.parent.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="spec-aot-sets-", dir=out.parent))
    try:
        with tarfile.open(archive, "r:xz") as tf:
            members = {}
            for member in tf.getmembers():
                if member.isdir():
                    if member.name not in SETS:
                        raise RuntimeError(
                            f"unexpected directory in {archive.name}: {member.name}"
                        )
                    continue
                if not member.isfile():
                    raise RuntimeError(
                        f"unexpected archive member in {archive.name}: {member.name}"
                    )
                parts = Path(member.name).parts
                if (
                    Path(member.name).is_absolute()
                    or ".." in parts
                    or member.name not in expected_files
                ):
                    raise RuntimeError(
                        f"unexpected member in {archive.name}: {member.name}"
                    )
                members[member.name] = member
            if set(members) != expected_files:
                raise RuntimeError(
                    f"incomplete SPEC AOT sets archive: {archive.name}"
                )
            for set_name in SETS:
                set_dir = tmp / set_name
                set_dir.mkdir()
                for name in AOT_FILES:
                    target = set_dir / name
                    with tf.extractfile(members[f"{set_name}/{name}"]) as src, target.open(
                        "wb"
                    ) as dst:
                        assert src is not None
                        shutil.copyfileobj(src, dst)
                    os.chmod(target, 0o644)
        if verify:
            for set_name, spec in SETS.items():
                info = inspect_set(tmp / set_name, expect_lookup=spec["lookup"])
                pinned = section["sets"][set_name]
                if info["files"] != pinned["files"] or info["image"] != pinned["image"]:
                    raise RuntimeError(
                        f"extracted SPEC AOT set metadata mismatch: {set_name}"
                    )
                if info["custom0"] != pinned["custom0"]:
                    raise RuntimeError(
                        f"extracted SPEC AOT set custom encoding mismatch: {set_name}"
                    )
        if out.exists():
            shutil.rmtree(out)
        tmp.rename(out)
    finally:
        if tmp.exists():
            shutil.rmtree(tmp)
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    build = sub.add_parser("build", help="build all four AOT sets + pinned archive")
    build.add_argument("--archive", type=Path, default=None)
    build.add_argument("--manifest", type=Path, default=None)
    build.add_argument("--compiler", type=Path, default=None)
    build.add_argument("--build-root", type=Path, default=None)
    extract = sub.add_parser("extract", help="extract + verify pinned AOT archive")
    extract.add_argument("--dest", type=Path, default=None)
    verify = sub.add_parser("verify", help="verify archive and print set metadata")
    verify.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)

    if args.command == "build":
        section = build_sets(
            REPO,
            archive=args.archive,
            manifest_path=args.manifest,
            compiler=args.compiler,
            build_root=args.build_root,
        )
        print(
            f"{section['archive']} sha256={section['archive_sha256']} "
            f"bytes={section['archive_bytes']}"
        )
        for name, info in section["sets"].items():
            print(
                f"  {name}: custom0={info['custom0']['total']} "
                f"lookup_sites={info['custom0']['lookup_sites']} "
                f"rx={info['image']['rx_size']}"
            )
        return 0
    if args.command == "extract":
        dest = extract_sets(REPO, args.dest)
        print(dest)
        return 0
    if args.command == "verify":
        with tempfile.TemporaryDirectory(dir=REPO / "build") as td:
            extract_sets(REPO, Path(td) / "aot-sets")
            section = load_manifest(REPO)["aot_sets"]
        if args.json:
            print(json.dumps(section, indent=2))
        else:
            print(
                f"{section['archive']} sha256={section['archive_sha256']} "
                f"bytes={section['archive_bytes']}"
            )
            for name, info in section["sets"].items():
                print(
                    f"  {name}: custom0={info['custom0']['total']} "
                    f"lookup_sites={info['custom0']['lookup_sites']}"
                )
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
