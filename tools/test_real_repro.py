#!/usr/bin/env python3
"""Real-kernel reproducible build + FFSP acceptance for FFFF-OS.

This entry builds the *actual* M1 kernel (not a synthetic fixture), never
touches Flash/JTAG/UART/board hardware or host services, and verifies:

1. Two clean builds with the same fixed ``FFFF_BUILD_ID`` produce byte-identical
   ``build/os/ffff-os-m1.elf`` and ``build/os/ffff-os-m1.bin`` (and the embedded
   user ELFs are reproducible too).
2. Switching ``FFFF_BUILD_ID`` without cleaning the target dir forces cargo to
   recompile (``os/build.rs`` ``rerun-if-env-changed=FFFF_BUILD_ID``), changes
   the kernel image, embeds the new marker, and switching back restores the
   original bytes.
3. Packing the real kernel into the dual-partition FFSP image twice through
   ``tools/build_ffsp.py`` produces byte-identical images with the expected
   layout/CRC32, and ``tools/test_reproducible_flash.py`` verifies the same
   image.
4. Tampered/truncated/corrupted FFSP and BootInfo images are rejected, and a
   kernel built with a different build id produces a different FFSP hash.

Examples:
  source tools/env.sh
  python3 -B tools/test_real_repro.py --write-dir build/test_real_repro \\
      --json build/test_real_repro/report.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path
from typing import Any, Callable

# Allow direct execution (`python3 -B tools/test_real_repro.py`) from any cwd.
_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from tools.build_bootinfo import (
    BOOTINFO_PAGE_BYTES,
    BootInfoError,
)
from tools.build_ffsp import (
    DESC_BYTES,
    HDR_BYTES,
    PAGE_ALIGN,
    FfspError,
    align_up,
    ieee_crc32,
    verify_ffsp_image,
)
from tools.m1_gate import build_env, build_user_elfs
from tools.reproducible_flash import (
    DEFAULT_SPEC,
    build_firmware,
    load_spec,
    run_reproducibility_check,
    sha256_bytes,
    validate_firmware_config,
    verify_firmware_image,
)

REPO_ROOT = _REPO_ROOT
DEFAULT_BUILD_ID = "fixed00000000"
DEFAULT_ALT_BUILD_ID = "fixed00000001"
GEN_PROFILE = "minisys_v1"
BUILD_SEQUENCE_KEYS = ("clean_a1", "clean_a2", "switch_b", "back_a")


class RealReproError(RuntimeError):
    """Raised when a real-kernel reproducibility/rejection check fails."""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with Path(path).open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def kernel_marker(build_id: str) -> bytes:
    """Embedded kernel log marker used to confirm the compiled build id."""
    return f"[M1] build: id={build_id}".encode()


def validate_build_ids(build_id: str, alt_build_id: str) -> None:
    for label, value in (("--build-id", build_id), ("--alt-build-id", alt_build_id)):
        if not isinstance(value, str) or not value:
            raise ValueError(f"{label} must be a non-empty string")
        if "\n" in value or "\r" in value:
            raise ValueError(f"{label} must be a single-line string")
        try:
            value.encode("utf-8")
        except UnicodeEncodeError as exc:
            raise ValueError(f"{label} must be valid UTF-8") from exc
    if build_id == alt_build_id:
        raise ValueError("--build-id and --alt-build-id must differ")


def _run(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str] | None = None,
    timeout: float = 900.0,
) -> str:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=timeout,
    )
    if proc.returncode != 0:
        raise RealReproError(
            f"Command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"--- output ---\n{proc.stdout}"
        )
    return proc.stdout


def _brief_version(cmd: list[str], cwd: Path) -> str | None:
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=30.0,
        )
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    return lines[0] if lines else None


def ensure_generated_bsp(
    repo: Path, env: dict[str, str], spec_path: Path | None = None
) -> Path:
    gen_dir = repo / "build" / "gen" / GEN_PROFILE
    spec_path = spec_path or repo / "config" / "minisys.yaml"
    cmd = [
        sys.executable,
        "-B",
        "-m",
        "tools.ffff_build.gen",
        "--spec",
        str(spec_path),
        "--schema",
        str(repo / "config" / "schema.json"),
        "--out",
        str(gen_dir),
    ]
    if (
        not (gen_dir / "bsp_gen.rs").is_file()
        or not (gen_dir / "soc_bsp.json").is_file()
    ):
        _run(cmd, cwd=repo, env=env)
    else:
        _run(cmd + ["--check"], cwd=repo, env=env)
    return gen_dir


def make_real_kernel_builder(
    repo: Path,
    env: dict[str, str],
    gen_dir: Path,
    *,
    target_dir: Path | None = None,
    elf_out: Path | None = None,
    bin_out: Path | None = None,
    user_out_dir: Path | None = None,
    objcopy: Path | None = None,
    readelf: Path | None = None,
) -> Callable[[str, bool], dict[str, Any]]:
    """Return a builder mirroring tools/m1_gate.py's kernel compilation steps."""
    os_build_dir = repo / "build" / "os"
    target_dir = target_dir or os_build_dir / "target-m1"
    elf_out = elf_out or os_build_dir / "ffff-os-m1.elf"
    bin_out = bin_out or os_build_dir / "ffff-os-m1.bin"
    user_out_dir = user_out_dir or os_build_dir / "user"
    rv_bin = repo / "toolchains" / "rv64" / "bin"
    objcopy = objcopy or rv_bin / "riscv64-buildroot-linux-gnu-objcopy"
    readelf = readelf or rv_bin / "riscv64-buildroot-linux-gnu-readelf"

    def build(build_id: str, clean: bool) -> dict[str, Any]:
        if clean:
            shutil.rmtree(target_dir, ignore_errors=True)
        os_build_dir.mkdir(parents=True, exist_ok=True)

        # Build the exact embedded user ELFs each round so their determinism is
        # exercised alongside the kernel build.
        user_results = build_user_elfs(repo, env, user_out_dir, objcopy, readelf)

        build_env_local = dict(env)
        build_env_local["FFFF_GEN_DIR"] = str(gen_dir)
        build_env_local["FFFF_USER_BINS_DIR"] = str(user_out_dir)
        build_env_local["FFFF_BUILD_ID"] = build_id
        output = _run(
            [
                env["CARGO"],
                "build",
                "--release",
                "--target",
                "riscv64imac-unknown-none-elf",
                "--target-dir",
                str(target_dir),
            ],
            cwd=repo / "os",
            env=build_env_local,
        )
        recompiled = "Compiling ffff-os" in output

        built_elf = target_dir / "riscv64imac-unknown-none-elf" / "release" / "ffff-os"
        if not built_elf.is_file():
            raise RealReproError(
                f"cargo did not produce expected kernel ELF: {built_elf}"
            )
        elf_out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(built_elf, elf_out)
        _run(
            [str(objcopy), "-O", "binary", str(elf_out), str(bin_out)],
            cwd=repo,
            env=env,
        )

        elf_bytes = elf_out.read_bytes()
        bin_bytes = bin_out.read_bytes()
        return {
            "build_id": build_id,
            "clean": clean,
            "elf_bytes": len(elf_bytes),
            "bin_bytes": len(bin_bytes),
            "elf_sha256": sha256_bytes(elf_bytes),
            "bin_sha256": sha256_bytes(bin_bytes),
            "recompiled": recompiled,
            "marker_present": kernel_marker(build_id) in bin_bytes,
            "user_elfs": user_results,
            "_elf": elf_bytes,
            "_bin": bin_bytes,
        }

    return build


def verify_build_sequence(
    builds: dict[str, dict[str, Any]], build_id: str, alt_build_id: str
) -> dict[str, str]:
    """Validate the four-build sequence: clean A, clean A, switch B, switch back A."""
    missing = [key for key in BUILD_SEQUENCE_KEYS if key not in builds]
    if missing:
        raise RealReproError(f"missing build results: {missing}")

    a1 = builds["clean_a1"]
    a2 = builds["clean_a2"]
    b = builds["switch_b"]
    back = builds["back_a"]

    def need(condition: bool, message: str) -> None:
        if not condition:
            raise RealReproError(message)

    a1_bin = a1.get("_bin")
    a1_elf = a1.get("_elf")
    need(
        isinstance(a1_bin, (bytes, bytearray)) and bool(a1_bin),
        "clean_a1 missing _bin bytes",
    )
    need(
        isinstance(a1_elf, (bytes, bytearray)) and bool(a1_elf),
        "clean_a1 missing _elf bytes",
    )

    for key, result in (
        ("clean_a1", a1),
        ("clean_a2", a2),
        ("switch_b", b),
        ("back_a", back),
    ):
        need(
            result.get("build_id") == (alt_build_id if key == "switch_b" else build_id),
            f"{key}: unexpected build_id {result.get('build_id')!r}",
        )
        data = result.get("_bin")
        need(
            isinstance(data, (bytes, bytearray)) and bool(data),
            f"{key} missing _bin bytes",
        )
        need(
            sha256_bytes(bytes(data)) == result.get("bin_sha256"),
            f"{key}: bin_sha256 metadata does not match _bin bytes",
        )

    need(
        a1.get("recompiled") is True,
        "clean_a1: clean build did not report recompilation",
    )
    need(
        a2.get("recompiled") is True,
        "clean_a2: clean rebuild did not report recompilation",
    )

    # 1) Same fixed build id + clean rebuild => byte-identical ELF and raw binary.
    need(
        bytes(a1_bin) == bytes(a2["_bin"]),
        "clean rebuild with fixed build id changed ffff-os-m1.bin",
    )
    need(
        bytes(a1_elf) == bytes(a2["_elf"]),
        "clean rebuild with fixed build id changed ffff-os-m1.elf",
    )
    need(a1["bin_sha256"] == a2["bin_sha256"], "clean rebuild bin SHA-256 mismatch")
    need(a1["elf_sha256"] == a2["elf_sha256"], "clean rebuild ELF SHA-256 mismatch")

    # 2) Switching FFFF_BUILD_ID without cleaning forces recompilation and changes image.
    need(
        b.get("recompiled") is True,
        "switching FFFF_BUILD_ID without clean did not recompile ffff-os",
    )
    need(
        bytes(b["_bin"]) != bytes(a1_bin),
        "switching FFFF_BUILD_ID did not change kernel binary",
    )
    need(
        bytes(b["_elf"]) != bytes(a1_elf),
        "switching FFFF_BUILD_ID did not change kernel ELF",
    )
    need(
        b["bin_sha256"] != a1["bin_sha256"],
        "switching FFFF_BUILD_ID kept same bin SHA-256",
    )
    need(
        kernel_marker(alt_build_id) in bytes(b["_bin"]),
        f"alt kernel missing embedded marker for {alt_build_id}",
    )
    need(
        kernel_marker(build_id) not in bytes(b["_bin"]),
        f"alt kernel still contains embedded marker for {build_id}",
    )
    need(
        kernel_marker(build_id) in bytes(a1_bin),
        f"kernel missing embedded marker for {build_id}",
    )

    # 3) Switching back without cleaning restores the original bytes.
    need(
        back.get("recompiled") is True,
        "switching back to fixed FFFF_BUILD_ID without clean did not recompile ffff-os",
    )
    need(
        bytes(back["_bin"]) == bytes(a1_bin),
        "switching back did not restore ffff-os-m1.bin",
    )
    need(
        bytes(back["_elf"]) == bytes(a1_elf),
        "switching back did not restore ffff-os-m1.elf",
    )
    need(
        kernel_marker(build_id) in bytes(back["_bin"]),
        f"restored kernel missing embedded marker for {build_id}",
    )

    # 4) Embedded user ELFs are reproducible across all four builds.
    def user_hashes(result: dict[str, Any]) -> dict[str, str]:
        raw = result.get("user_elfs")
        need(
            isinstance(raw, dict) and bool(raw),
            "build result missing user_elfs metadata",
        )
        return {name: str(entry["sha256"]) for name, entry in sorted(raw.items())}

    reference_user = user_hashes(a1)
    for key in ("clean_a2", "switch_b", "back_a"):
        need(
            user_hashes(builds[key]) == reference_user,
            f"{key}: embedded user ELF hashes changed",
        )

    return {
        "fixed_build_id_clean_repeat_bin": "PASS",
        "fixed_build_id_clean_repeat_elf": "PASS",
        "build_id_switch_recompiled": "PASS",
        "build_id_switch_changes_image": "PASS",
        "build_id_switch_back_restores_image": "PASS",
        "embedded_build_id_marker": "PASS",
        "user_elf_repeat": "PASS",
    }


def pack_ffsp_twice(
    repo: Path,
    spec_path: Path,
    os_path: Path,
    bootinfo_path: Path,
    out_a: Path,
    out_b: Path,
    *,
    env: dict[str, str] | None = None,
    build_id: str | None = None,
) -> dict[str, Any]:
    """Run tools/build_bootinfo.py + tools/build_ffsp.py twice and verify result."""
    _run(
        [
            sys.executable,
            "-B",
            str(repo / "tools" / "build_bootinfo.py"),
            "--spec",
            str(spec_path),
            "-o",
            str(bootinfo_path),
        ],
        cwd=repo,
        env=env,
    )
    pack_cmd = [
        sys.executable,
        "-B",
        str(repo / "tools" / "build_ffsp.py"),
        "--spec",
        str(spec_path),
        "--part",
        f"ffff_os:{os_path}@0x80000000",
        "--part",
        f"bootinfo:{bootinfo_path}@0x801FF000",
    ]
    _run(pack_cmd + ["-o", str(out_a)], cwd=repo, env=env)
    _run(pack_cmd + ["-o", str(out_b)], cwd=repo, env=env)
    verify_output = _run(
        [
            sys.executable,
            "-B",
            str(repo / "tools" / "build_ffsp.py"),
            "--spec",
            str(spec_path),
            "--verify",
            str(out_a),
        ],
        cwd=repo,
        env=env,
    )

    image_a = out_a.read_bytes()
    image_b = out_b.read_bytes()
    if image_a != image_b:
        raise RealReproError(
            "two tools/build_ffsp.py runs produced different FFSP bytes"
        )
    if "PASS: verified FFSP v1 image" not in verify_output:
        raise RealReproError(
            f"unexpected build_ffsp.py --verify output: {verify_output!r}"
        )

    spec = load_spec(spec_path)
    layout = validate_firmware_config(spec)
    toc = layout["toc_addr"]
    entries = verify_ffsp_image(
        image_a, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
    )
    os_bytes = os_path.read_bytes()
    bootinfo_bytes = bootinfo_path.read_bytes()
    if len(bootinfo_bytes) != BOOTINFO_PAGE_BYTES:
        raise RealReproError(
            f"bootinfo.bin length {len(bootinfo_bytes)} != {BOOTINFO_PAGE_BYTES}"
        )
    if [e["name"] for e in entries] != ["ffff_os", "bootinfo"]:
        raise RealReproError(f"unexpected FFSP partition order/names: {entries}")

    os_entry, boot_entry = entries
    first_payload = align_up(toc + HDR_BYTES + len(entries) * DESC_BYTES, PAGE_ALIGN)
    expected_boot_off = align_up(os_entry["flash_off"] + os_entry["length"], PAGE_ALIGN)
    expected_image_len = align_up(
        boot_entry["flash_off"] - toc + boot_entry["length"], PAGE_ALIGN
    )
    if os_entry["flash_off"] != first_payload:
        raise RealReproError(
            f"ffff_os flash_off 0x{os_entry['flash_off']:x} != expected 0x{first_payload:x}"
        )
    if os_entry["ddr_addr"] != layout["ddr_base"]:
        raise RealReproError(f"ffff_os ddr_addr 0x{os_entry['ddr_addr']:x} mismatch")
    if os_entry["length"] != len(os_bytes):
        raise RealReproError(
            f"ffff_os length {os_entry['length']} != input {len(os_bytes)}"
        )
    if os_entry["crc32"] != ieee_crc32(os_bytes):
        raise RealReproError(
            f"ffff_os CRC32 0x{os_entry['crc32']:08x} != 0x{ieee_crc32(os_bytes):08x}"
        )
    if boot_entry["flash_off"] != expected_boot_off:
        raise RealReproError(
            f"bootinfo flash_off 0x{boot_entry['flash_off']:x} != expected 0x{expected_boot_off:x}"
        )
    if boot_entry["ddr_addr"] != layout["bootinfo_pa"]:
        raise RealReproError(f"bootinfo ddr_addr 0x{boot_entry['ddr_addr']:x} mismatch")
    if boot_entry["length"] != len(bootinfo_bytes):
        raise RealReproError(
            f"bootinfo length {boot_entry['length']} != input {len(bootinfo_bytes)}"
        )
    if boot_entry["crc32"] != ieee_crc32(bootinfo_bytes):
        raise RealReproError(
            f"bootinfo CRC32 0x{boot_entry['crc32']:08x} != 0x{ieee_crc32(bootinfo_bytes):08x}"
        )
    if len(image_a) != expected_image_len:
        raise RealReproError(
            f"FFSP length {len(image_a)} != expected {expected_image_len}"
        )

    verified = verify_firmware_image(image_a, spec, bootinfo_bytes, os_bytes)
    if verified["image_sha256"] != sha256_bytes(image_a):
        raise RealReproError(
            "verify_firmware_image SHA-256 disagrees with packed image"
        )

    # Cross-check the higher-level acceptance CLI/report path on the same real bytes.
    report = run_reproducibility_check(
        spec_path,
        os_image=os_bytes,
        os_label=str(os_path),
        build_id=build_id,
        rounds=2,
    )
    if report["ffsp"]["sha256"] != sha256_bytes(image_a):
        raise RealReproError(
            "run_reproducibility_check FFSP SHA-256 disagrees with CLI pack"
        )
    if report["ffsp"]["entries"] != entries:
        raise RealReproError(
            "run_reproducibility_check FFSP manifest disagrees with CLI pack"
        )
    if report["bootinfo"]["sha256"] != sha256_bytes(bootinfo_bytes):
        raise RealReproError(
            "bootinfo.bin SHA-256 disagrees with run_reproducibility_check"
        )

    return {
        "bytes": len(image_a),
        "sha256": sha256_bytes(image_a),
        "repeat": "2/2",
        "verify_cli": "PASS",
        "toc_addr": toc,
        "flash_size": layout["flash_size"],
        "entries": entries,
        "bootinfo": {
            "bytes": len(bootinfo_bytes),
            "sha256": sha256_bytes(bootinfo_bytes),
        },
        "os": {
            "bytes": len(os_bytes),
            "sha256": sha256_bytes(os_bytes),
        },
        "_image": image_a,
        "_bootinfo": bootinfo_bytes,
    }


def resign_ffsp_header(image: bytes) -> bytes:
    """Recompute the FFSP header CRC after descriptor/payload test mutations."""
    b = bytearray(image)
    body_len = struct.unpack_from("<I", b, 12)[0]
    b[16:20] = b"\x00\x00\x00\x00"
    crc = zlib.crc32(bytes(b[: HDR_BYTES + body_len])) & 0xFFFF_FFFF
    struct.pack_into("<I", b, 16, crc)
    return bytes(b)


def patch_ffsp_partition(
    image: bytes,
    entries: list[dict[str, Any]],
    toc_addr: int,
    desc_idx: int,
    payload_offset: int,
    new_bytes: bytes,
) -> bytes:
    """Patch partition payload bytes and update partition + FFSP header CRC."""
    entry = entries[desc_idx]
    rel = entry["flash_off"] - toc_addr
    if payload_offset < 0 or payload_offset + len(new_bytes) > entry["length"]:
        raise ValueError("patch exceeds partition payload")
    b = bytearray(image)
    b[rel + payload_offset : rel + payload_offset + len(new_bytes)] = new_bytes
    new_crc = zlib.crc32(bytes(b[rel : rel + entry["length"]])) & 0xFFFF_FFFF
    desc_off = HDR_BYTES + desc_idx * DESC_BYTES
    struct.pack_into("<I", b, desc_off + 36, new_crc)
    return resign_ffsp_header(bytes(b))


def expect_rejected(
    label: str,
    fn: Callable[[], Any],
    expected_type: type[BaseException] = ValueError,
) -> str:
    """Assert that a tamper/corruption case is rejected with the expected error."""
    try:
        fn()
    except expected_type as exc:
        message = str(exc).replace("\n", " ")
        if len(message) > 180:
            message = message[:177] + "..."
        return f"rejected ({type(exc).__name__}: {message})"
    except Exception as exc:
        raise RealReproError(
            f"tamper case '{label}' failed with unexpected {type(exc).__name__}: {exc}"
        ) from exc
    raise RealReproError(f"tamper case '{label}' was unexpectedly accepted")


def run_tamper_checks(
    spec_path: Path,
    image: bytes,
    bootinfo: bytes,
    os_image: bytes,
) -> dict[str, str]:
    """Verify the actual packed image rejects corruption/truncation/mismatches."""
    spec = load_spec(spec_path)
    layout = validate_firmware_config(spec)
    toc = layout["toc_addr"]
    entries = verify_ffsp_image(
        image, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
    )
    if [e["name"] for e in entries] != ["ffff_os", "bootinfo"]:
        raise RealReproError("tamper checks require ffff_os + bootinfo partition order")
    results: dict[str, str] = {}

    # 1) Raw payload corruption breaks the partition CRC.
    bad = bytearray(image)
    os_rel = entries[0]["flash_off"] - toc
    bad[os_rel] ^= 0xFF
    results["payload_bitflip"] = expect_rejected(
        "payload_bitflip",
        lambda bad=bytes(bad): verify_ffsp_image(
            bad, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
        ),
        FfspError,
    )

    # 2) Truncated image is rejected.
    results["truncated_image"] = expect_rejected(
        "truncated_image",
        lambda: verify_ffsp_image(
            image[:-1],
            toc,
            layout["flash_size"],
            layout["ddr_base"],
            layout["ddr_size"],
        ),
        FfspError,
    )

    # 3) Corrupted FFSP header CRC is rejected.
    bad_hdr = bytearray(image)
    bad_hdr[16] ^= 1
    results["header_crc"] = expect_rejected(
        "header_crc",
        lambda bad=bytes(bad_hdr): verify_ffsp_image(
            bad, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
        ),
        FfspError,
    )

    # 4) Valid FFSP framing/CRC with corrupted BootInfo magic must fail BootInfo validation.
    bad_boot = patch_ffsp_partition(image, entries, toc, 1, 0, struct.pack("<I", 0))
    verify_ffsp_image(
        bad_boot, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
    )
    results["embedded_bootinfo_magic"] = expect_rejected(
        "embedded_bootinfo_magic",
        lambda: verify_firmware_image(bad_boot, spec, bootinfo, os_image),
        BootInfoError,
    )

    # 5) Valid FFSP framing/CRC with modified ffff_os bytes must fail payload comparison.
    bad_os = patch_ffsp_partition(image, entries, toc, 0, 0x40, b"\x00\x01\x02\x03")
    verify_ffsp_image(
        bad_os, toc, layout["flash_size"], layout["ddr_base"], layout["ddr_size"]
    )
    results["embedded_os_payload"] = expect_rejected(
        "embedded_os_payload",
        lambda: verify_firmware_image(bad_os, spec, bootinfo, os_image),
        FfspError,
    )

    # 6) Caller-supplied expected inputs inconsistent with the verified image are rejected.
    results["expected_os_mismatch"] = expect_rejected(
        "expected_os_mismatch",
        lambda: verify_firmware_image(image, spec, bootinfo, os_image + b"\x00"),
        FfspError,
    )
    results["expected_bootinfo_mismatch"] = expect_rejected(
        "expected_bootinfo_mismatch",
        lambda: verify_firmware_image(image, spec, bootinfo + b"\x00", os_image),
        BootInfoError,
    )
    bad_bootinfo_input = bytearray(bootinfo)
    bad_bootinfo_input[0] ^= 1
    results["bootinfo_input_magic"] = expect_rejected(
        "bootinfo_input_magic",
        lambda: verify_firmware_image(image, spec, bytes(bad_bootinfo_input), os_image),
        BootInfoError,
    )

    return results


def _format_report(report: dict[str, Any]) -> str:
    b = report["builds"]
    a1 = b["clean_a1"]
    a2 = b["clean_a2"]
    sb = b["switch_b"]
    back = b["back_a"]
    ffsp = report["ffsp"]
    lines = [
        "PASS real-kernel reproducible build + FFSP "
        "(offline only; no Flash/JTAG/UART touched)",
        f"  repo: {report['repo']}",
        f"  FFFF_BUILD_ID={report['build_id']}  alt={report['alt_build_id']}",
        (
            f"  clean build #1: bin={a1['bin_bytes']} B sha256={a1['bin_sha256']} "
            f"elf={a1['elf_bytes']} B sha256={a1['elf_sha256']}"
        ),
        f"  clean build #2: bin sha256={a2['bin_sha256']} {b['checks']['fixed_build_id_clean_repeat_bin']}",
        (
            f"  build-id switch (no clean): recompiled={sb['recompiled']} "
            f"bin sha256={sb['bin_sha256']}"
        ),
        f"  switch back (no clean): bin sha256={back['bin_sha256']}",
        (
            f"  real ffff_os: {report['ffsp']['os']['bytes']} B "
            f"sha256={report['ffsp']['os']['sha256']}"
        ),
        (
            f"  bootinfo: {ffsp['bootinfo']['bytes']} B "
            f"sha256={ffsp['bootinfo']['sha256']}"
        ),
        (
            f"  real FFSP: {ffsp['bytes']} B sha256={ffsp['sha256']} "
            f"repeats={ffsp['repeat']} verify_cli={ffsp['verify_cli']}"
        ),
        (f"    toc=0x{ffsp['toc_addr']:06x} flash_size=0x{ffsp['flash_size']:08x}"),
    ]
    for entry in ffsp["entries"]:
        lines.append(
            f"    {entry['name']:16s} flash=0x{entry['flash_off']:06x} "
            f"ddr=0x{entry['ddr_addr']:08x} len={entry['length']} "
            f"crc32=0x{entry['crc32']:08x}"
        )
    lines.append(
        "  checks: " + " ".join(f"{k}={v}" for k, v in report["checks"].items())
    )
    lines.append(
        "  tamper: "
        + " ".join(
            f"{key}={'rejected' if value.startswith('rejected') else value}"
            for key, value in report["tamper"].items()
        )
    )
    for key, path in report.get("written", {}).items():
        lines.append(f"  wrote {key}: {path}")
    return "\n".join(lines)


def run_real_repro(
    repo: Path | str = REPO_ROOT,
    spec_path: Path | str | None = None,
    *,
    build_id: str = DEFAULT_BUILD_ID,
    alt_build_id: str = DEFAULT_ALT_BUILD_ID,
    write_dir: Path | str | None = None,
) -> dict[str, Any]:
    """Run the complete offline real-kernel reproducibility acceptance."""
    validate_build_ids(build_id, alt_build_id)
    repo = Path(repo).resolve()
    spec_path = (
        Path(spec_path) if spec_path is not None else repo / "config" / "minisys.yaml"
    )
    validate_firmware_config(load_spec(spec_path))
    env = build_env(repo)
    gen_dir = ensure_generated_bsp(repo, env, spec_path)

    objcopy = (
        repo / "toolchains" / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-objcopy"
    )
    readelf = (
        repo / "toolchains" / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-readelf"
    )
    builder = make_real_kernel_builder(
        repo, env, gen_dir, objcopy=objcopy, readelf=readelf
    )

    builds: dict[str, dict[str, Any]] = {}
    for key, bid, clean in (
        ("clean_a1", build_id, True),
        ("clean_a2", build_id, True),
        ("switch_b", alt_build_id, False),
        ("back_a", build_id, False),
    ):
        builds[key] = builder(bid, clean)

    build_checks = verify_build_sequence(builds, build_id, alt_build_id)
    canonical_bin = repo / "build" / "os" / "ffff-os-m1.bin"
    canonical_elf = repo / "build" / "os" / "ffff-os-m1.elf"
    if canonical_bin.read_bytes() != bytes(builds["clean_a1"]["_bin"]):
        raise RealReproError(
            "final build/os/ffff-os-m1.bin does not match clean fixed-build-id bytes"
        )
    if canonical_elf.read_bytes() != bytes(builds["clean_a1"]["_elf"]):
        raise RealReproError(
            "final build/os/ffff-os-m1.elf does not match clean fixed-build-id bytes"
        )

    with tempfile.TemporaryDirectory(prefix="ffff-real-repro-") as td:
        tdir = Path(td)
        bootinfo_path = tdir / "bootinfo.bin"
        ffsp_a = tdir / "ffff-os-m1.ffsp.a.bin"
        ffsp_b = tdir / "ffff-os-m1.ffsp.b.bin"
        ffsp = pack_ffsp_twice(
            repo,
            spec_path,
            canonical_bin,
            bootinfo_path,
            ffsp_a,
            ffsp_b,
            env=env,
            build_id=build_id,
        )
        image = ffsp["_image"]
        bootinfo = ffsp["_bootinfo"]
        os_bytes = bytes(builds["clean_a1"]["_bin"])
        alt_os_bytes = bytes(builds["switch_b"]["_bin"])
        alt_ffsp_sha = sha256_bytes(build_alt_ffsp(spec_path, bootinfo, alt_os_bytes))
        if alt_ffsp_sha == ffsp["sha256"]:
            raise RealReproError(
                "FFSP built from alt FFFF_BUILD_ID kernel has same SHA-256 as fixed build"
            )
        tamper = run_tamper_checks(spec_path, image, bootinfo, os_bytes)
        tamper["alt_os_against_fixed_ffsp"] = expect_rejected(
            "alt_os_against_fixed_ffsp",
            lambda: verify_firmware_image(
                image, load_spec(spec_path), bootinfo, alt_os_bytes
            ),
            FfspError,
        )

        written: dict[str, str] = {}
        if write_dir is not None:
            out_dir = Path(write_dir)
            out_dir.mkdir(parents=True, exist_ok=True)
            paths = {
                "ffff_os": out_dir / "ffff-os-m1.bin",
                "bootinfo": out_dir / "bootinfo.bin",
                "ffsp": out_dir / "ffff-os-m1.ffsp.bin",
            }
            paths["ffff_os"].write_bytes(os_bytes)
            paths["bootinfo"].write_bytes(bootinfo)
            paths["ffsp"].write_bytes(image)
            written = {k: str(v) for k, v in paths.items()}

        def public_build(result: dict[str, Any]) -> dict[str, Any]:
            return {k: v for k, v in result.items() if not k.startswith("_")}

        checks = dict(build_checks)
        checks.update(
            {
                "real_ffsp_repeat": ffsp["repeat"],
                "real_ffsp_verify_cli": ffsp["verify_cli"],
                "bootinfo_fields": "PASS",
                "ffsp_crc_bounds": "PASS",
                "zero_overlap": "PASS",
                "partition_payload_match": "PASS",
                "build_id_changes_ffsp": "PASS",
                "tamper_rejected": f"{len(tamper)}/{len(tamper)}",
            }
        )
        for value in tamper.values():
            if not value.startswith("rejected"):
                raise RealReproError(f"tamper check did not reject: {value}")

        report: dict[str, Any] = {
            "repo": str(repo),
            "spec": str(spec_path),
            "build_id": build_id,
            "alt_build_id": alt_build_id,
            "toolchain": {
                "rustc": _brief_version([env["RUSTC"], "--version"], repo),
                "cargo": _brief_version([env["CARGO"], "--version"], repo),
                "objcopy": _brief_version([str(objcopy), "--version"], repo),
            },
            "builds": {
                **{key: public_build(builds[key]) for key in BUILD_SEQUENCE_KEYS},
                "checks": build_checks,
            },
            "ffsp": {
                "bytes": ffsp["bytes"],
                "sha256": ffsp["sha256"],
                "repeat": ffsp["repeat"],
                "verify_cli": ffsp["verify_cli"],
                "toc_addr": ffsp["toc_addr"],
                "flash_size": ffsp["flash_size"],
                "entries": ffsp["entries"],
                "os": ffsp["os"],
                "bootinfo": ffsp["bootinfo"],
                "alt_os": {
                    "bytes": len(alt_os_bytes),
                    "sha256": sha256_bytes(alt_os_bytes),
                },
                "alt_ffsp_sha256": alt_ffsp_sha,
            },
            "tamper": tamper,
            "written": written,
            "checks": checks,
        }
    return report


def build_alt_ffsp(spec_path: Path, bootinfo: bytes, os_image: bytes) -> bytes:
    """Build an FFSP from supplied inputs for alt-build-id comparison."""
    spec = load_spec(spec_path)
    bootinfo_bytes = bytes(bootinfo)
    pkg = build_firmware(spec, bootinfo_bytes, bytes(os_image))
    verify_firmware_image(pkg.image, spec, bootinfo_bytes, bytes(os_image))
    return pkg.image


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Offline real-kernel reproducible build + FFSP acceptance"
    )
    ap.add_argument("--spec", type=Path, default=DEFAULT_SPEC)
    ap.add_argument("--build-id", default=DEFAULT_BUILD_ID)
    ap.add_argument("--alt-build-id", default=DEFAULT_ALT_BUILD_ID)
    ap.add_argument(
        "--write-dir", type=Path, help="Optionally copy kernel/bootinfo/FFSP outputs"
    )
    ap.add_argument("--json", type=Path, help="Write machine-readable report JSON")
    ap.add_argument("--quiet", action="store_true", help="Only print the summary line")
    args = ap.parse_args(argv)

    try:
        report = run_real_repro(
            REPO_ROOT,
            args.spec,
            build_id=args.build_id,
            alt_build_id=args.alt_build_id,
            write_dir=args.write_dir,
        )
        if args.json is not None:
            text = json.dumps(report, indent=2, sort_keys=True) + "\n"
            if str(args.json) == "-":
                print(text, end="")
            else:
                args.json.parent.mkdir(parents=True, exist_ok=True)
                args.json.write_text(text, encoding="utf-8")
        if args.quiet:
            print(
                f"PASS real-repro os={report['ffsp']['os']['sha256']} "
                f"ffsp={report['ffsp']['sha256']}"
            )
        elif args.json is None or str(args.json) != "-":
            print(_format_report(report))
        return 0
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
