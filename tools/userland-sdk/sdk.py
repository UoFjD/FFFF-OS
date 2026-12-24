#!/usr/bin/env python3
"""FFFF-OS user-land SDK orchestration (offline, standard-library only).

This module backs the four uniform entry points in this directory:
  build-app  - compile a Rust no_std, freestanding C, or C++ static app
  pack-ext2  - stage apps into a deterministic restricted ext2 rev1 image
  qemu-run   - run an app from an ext2 image under offline QEMU system mode
  board-run  - guarded board handoff entry (dry-run by default, explicit opt-in)

It never downloads dependencies, never touches Flash/JTAG/UART/board devices,
and never starts host PageFS/Factorio services except the private loopback
PageFS front-end required by `qemu-run` system mode.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SDK_DIR = Path(__file__).resolve().parent
REPO_ROOT = SDK_DIR.parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

SDK_NAME = "ffff-userland-sdk"
LOCK_PATH = SDK_DIR / "toolchain-lock.json"
ABI_DIR_DEFAULT = REPO_ROOT / "build" / "userland-sdk" / "abi"
APPS_DIR_DEFAULT = REPO_ROOT / "build" / "userland-sdk" / "apps"
BOARD_OPT_IN_ENV = "FFFF_SDK_BOARD_OPT_IN"
BOARD_OPT_IN_VALUE = "1"


class SdkError(RuntimeError):
    """User-facing SDK failure with a stable exit code."""

    def __init__(self, message: str, code: int = 2) -> None:
        super().__init__(message)
        self.code = code


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


def run_checked(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 120.0,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd or REPO_ROOT),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
    )
    if proc.returncode != 0:
        raise SdkError(
            f"command failed (rc={proc.returncode}): {shlex.join(cmd)}\n"
            f"--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}".rstrip(),
            code=1,
        )
    return proc


def sdk_env(repo: Path = REPO_ROOT) -> dict[str, str]:
    """Explicit offline toolchain environment matching tools/env.sh variables."""
    sdk = repo / "toolchains"
    rust_bin = sdk / "rust" / "bin"
    env = os.environ.copy()
    env["FFFF_OS_ROOT"] = str(repo)
    env["FFFF_SDK"] = str(sdk)
    env["RUST_TOOLCHAIN"] = str(sdk / "rust")
    env["RUSTC"] = str(rust_bin / "rustc")
    env["CARGO"] = str(rust_bin / "cargo")
    env["RV_CROSS"] = str(sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-")
    env["RV_SYSROOT"] = str(sdk / "rv64" / "riscv64-buildroot-linux-gnu" / "sysroot")
    env["QEMU_RV"] = str(sdk / "qemu-rv64" / "bin" / "qemu-riscv64")
    env["QEMU_SYSTEM_RV"] = str(repo / "tools" / "bin" / "qemu-system-riscv64")
    env["PATH"] = ":".join(
        [
            str(repo / "tools" / "bin"),
            str(rust_bin),
            str(sdk / "qemu-rv64" / "bin"),
            str(sdk / "arm64" / "bin"),
            str(sdk / "rv64" / "bin"),
            str(sdk / "host" / "bin"),
            env.get("PATH", ""),
        ]
    )
    return env


def tool_paths(repo: Path = REPO_ROOT) -> dict[str, Path]:
    sdk = repo / "toolchains"
    return {
        "rustc": sdk / "rust" / "bin" / "rustc",
        "cargo": sdk / "rust" / "bin" / "cargo",
        "gcc": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-gcc",
        "g++": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-g++",
        "ld": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-ld",
        "as": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-as",
        "objcopy": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-objcopy",
        "readelf": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-readelf",
        "objdump": sdk / "rv64" / "bin" / "riscv64-buildroot-linux-gnu-objdump",
        "qemu_rv": sdk / "qemu-rv64" / "bin" / "qemu-riscv64",
        "qemu_system": sdk / "qemu-rv64" / "bin" / "qemu-system-riscv64",
    }


def verify_toolchain_lock(
    repo: Path = REPO_ROOT, lock_path: Path | None = None
) -> dict[str, Any]:
    path = lock_path or (repo / "tools" / "userland-sdk" / "toolchain-lock.json")
    if not path.is_file():
        raise SdkError(f"missing toolchain lock file: {path}")
    lock = json.loads(path.read_text(encoding="utf-8"))
    entries = lock.get("entries")
    if not isinstance(entries, list) or not entries:
        raise SdkError(f"invalid toolchain lock {path}: missing entries")
    errors: list[str] = []
    for entry in entries:
        rel = entry.get("path")
        expected = entry.get("sha256")
        if (
            not isinstance(rel, str)
            or not isinstance(expected, str)
            or len(expected) != 64
        ):
            errors.append(f"malformed lock entry: {entry!r}")
            continue
        target = repo / rel
        if not target.is_file():
            errors.append(f"missing toolchain path: {rel}")
            continue
        actual = sha256_file(target)
        if actual != expected:
            errors.append(
                f"toolchain hash mismatch for {rel}: expected {expected}, got {actual}"
            )
    if errors:
        raise SdkError(
            "toolchain lock verification failed:\n"
            + "\n".join(f"  - {e}" for e in errors),
            code=3,
        )
    return lock


def ensure_abi(repo: Path, abi_dir: Path) -> dict[str, Any]:
    abi_json = repo / "abi" / "ffff_abi.json"
    if not abi_json.is_file():
        raise SdkError(f"missing ABI single source: {abi_json}")
    abi_dir.mkdir(parents=True, exist_ok=True)
    run_checked(
        [
            sys.executable,
            "-B",
            str(repo / "tools" / "abi_gen.py"),
            "--out",
            str(abi_dir),
        ],
        cwd=repo,
    )
    required = ("ffff_abi.rs", "ffff_abi_user.rs", "ffff_abi.h")
    for name in required:
        if not (abi_dir / name).is_file():
            raise SdkError(f"ABI generator did not emit {name} in {abi_dir}", code=1)
    abi = json.loads(abi_json.read_text(encoding="utf-8"))
    return {
        "abi_version": abi.get("abi_version"),
        "abi_json": str(abi_json),
        "abi_json_sha256": sha256_file(abi_json),
        "artifacts": {name: sha256_file(abi_dir / name) for name in required},
    }


def validate_user_elf(elf: Path, repo: Path = REPO_ROOT) -> dict[str, Any]:
    if not elf.is_file():
        raise SdkError(f"missing ELF: {elf}")
    if elf.read_bytes()[:4] != b"\x7fELF":
        raise SdkError(f"not an ELF file: {elf}")
    readelf = tool_paths(repo)["readelf"]
    out = run_checked([str(readelf), "-h", "-A", str(elf)], cwd=repo).stdout
    if "EXEC (Executable file)" not in out:
        raise SdkError(f"user ELF {elf.name} is not a static ET_EXEC:\n{out}")
    if "double-float ABI" not in out:
        raise SdkError(f"user ELF {elf.name} is not lp64d double-float ABI:\n{out}")
    m_arch = re.search(r'Tag_RISCV_arch:\s+"([^"]+)"', out)
    arch = m_arch.group(1) if m_arch else ""
    missing = [
        req
        for req in ("f2p2", "d2p2", "zba1p0", "zbb1p0", "zbs1p0", "zicond1p0")
        if req not in arch
    ]
    if missing:
        raise SdkError(f"user ELF {elf.name} missing arch tags {missing}: {arch}")
    m_entry = re.search(r"Entry point address:\s+0x([0-9a-fA-F]+)", out)
    entry = int(m_entry.group(1), 16) if m_entry else None
    if entry != 0x400000:
        raise SdkError(
            f"user ELF {elf.name} entry mismatch: got {entry!r}, expected 0x400000"
        )
    ld_out = run_checked([str(readelf), "-l", str(elf)], cwd=repo).stdout
    if "INTERP" in ld_out:
        raise SdkError(f"user ELF {elf.name} unexpectedly has PT_INTERP:\n{ld_out}")
    return {
        "arch": arch,
        "entry": f"0x{entry:x}",
        "elf_bytes": elf.stat().st_size,
        "sha256": sha256_file(elf),
    }


def _infer_lang(src: Path, explicit: str | None) -> str:
    if explicit:
        return explicit
    suffix = src.suffix.lower()
    if suffix == ".rs":
        return "rust"
    if suffix == ".c":
        return "c"
    if suffix in (".cpp", ".cc", ".cxx"):
        return "cpp"
    raise SdkError(f"cannot infer language from {src}; pass --lang rust|c|cpp")


def _sanitize_name(name: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9_.-]+", name) or name in (".", ".."):
        raise SdkError(f"invalid app name: {name!r}")
    return name


def build_app(args: argparse.Namespace) -> int:
    repo = REPO_ROOT
    src = Path(args.src).resolve()
    if not src.is_file():
        raise SdkError(f"source file not found: {src}")
    lang = _infer_lang(src, args.lang)
    name = _sanitize_name(args.name or src.stem)
    out_dir = (
        Path(args.out).resolve()
        if args.out
        else (repo / "build" / "userland-sdk" / "apps" / name)
    )
    abi_dir = (
        Path(args.abi_dir).resolve()
        if args.abi_dir
        else (repo / "build" / "userland-sdk" / "abi")
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    env = sdk_env(repo)

    lock = None if args.skip_toolchain_check else verify_toolchain_lock(repo)
    lock_file = repo / "tools" / "userland-sdk" / "toolchain-lock.json"
    abi_info = ensure_abi(repo, abi_dir)

    tools = tool_paths(repo)
    opt = str(args.opt)
    if opt not in ("0", "1", "2", "3", "s", "z"):
        raise SdkError(f"unsupported optimization level: {opt}")

    final_elf = out_dir / f"{name}.elf"
    raw_elf = out_dir / f"{name}.raw.elf"
    linker_ld = repo / "tools" / "userland-sdk" / "ld" / "user.ld"

    if lang == "rust":
        env_rust = env.copy()
        env_rust["FFFF_SDK_ABI_DIR"] = str(abi_dir.resolve())
        rlib = out_dir / "liblibffff.rlib"
        run_checked(
            [
                str(tools["rustc"]),
                "--edition",
                "2021",
                "--crate-name",
                "libffff",
                "--crate-type",
                "rlib",
                "--target",
                "riscv64gc-unknown-none-elf",
                "-C",
                f"opt-level={opt}",
                "-C",
                "target-feature=+zba,+zbb,+zbs,+zicond",
                "-C",
                "panic=abort",
                str(repo / "tools" / "userland-sdk" / "rust" / "libffff.rs"),
                "-o",
                str(rlib),
            ],
            cwd=repo,
            env=env_rust,
        )
        crate_name = re.sub(r"[^A-Za-z0-9_]", "_", name)
        if not crate_name or crate_name[0].isdigit():
            crate_name = "app_" + crate_name
        run_checked(
            [
                str(tools["rustc"]),
                "--edition",
                "2021",
                "--crate-name",
                crate_name,
                "--crate-type",
                "bin",
                "--target",
                "riscv64gc-unknown-none-elf",
                "-C",
                f"opt-level={opt}",
                "-C",
                "target-feature=+zba,+zbb,+zbs,+zicond",
                "-C",
                "panic=abort",
                "-C",
                f"link-arg=-T{linker_ld}",
                "--extern",
                f"libffff={rlib}",
                str(src),
                "-o",
                str(raw_elf),
            ],
            cwd=repo,
            env=env_rust,
        )
        run_checked(
            [str(tools["objcopy"]), "--strip-debug", str(raw_elf), str(final_elf)],
            cwd=repo,
            env=env,
        )
        raw_elf.unlink(missing_ok=True)
        libc_mode = "no_std"
    else:
        is_cpp = lang == "cpp"
        compiler = tools["g++"] if is_cpp else tools["gcc"]
        obj_dir = out_dir / "obj"
        obj_dir.mkdir(exist_ok=True)
        common_flags = [
            "-march=rv64gc_zba_zbb_zbs_zicond",
            "-mabi=lp64d",
            "-mstrict-align",
            "-mcmodel=medlow",
            f"-O{opt}",
            "-ffreestanding",
            "-fno-builtin",
            "-fno-stack-protector",
            "-fno-pic",
            "-fno-pie",
            "-fno-asynchronous-unwind-tables",
            "-fno-unwind-tables",
            "-Wall",
            "-Wextra",
            "-I",
            str(abi_dir),
            "-I",
            str(repo / "tools" / "userland-sdk" / "include"),
        ]
        c_flags = list(common_flags)
        if is_cpp:
            c_flags += [
                "-std=c++17",
                "-fno-exceptions",
                "-fno-rtti",
                "-fno-threadsafe-statics",
                "-fno-use-cxa-atexit",
            ]
        else:
            c_flags += ["-std=c11"]
        c_flags += list(args.extra_cflags or [])

        musl_libc = Path(args.musl_libc).resolve() if args.musl_libc else None
        if args.c_libc == "musl":
            if musl_libc is None or not musl_libc.is_file():
                raise SdkError(
                    "--c-libc musl requires an existing patched static archive via --musl-libc PATH"
                )
            libc_mode = "musl"
            c_sources = [
                repo / "tools/userland-sdk/c/musl_adapter.c",
                repo / "tools/userland-sdk/c/syscall.c",
                src,
            ]
            link_extra = [str(musl_libc)]
        else:
            libc_mode = "freestanding"
            c_sources = [
                repo / "tools/userland-sdk/c/syscall.c",
                repo / "tools/userland-sdk/c/crt0.c",
                repo / "tools/userland-sdk/c/ffff_libc.c",
                src,
            ]
            link_extra = []

        objects: list[Path] = []
        asm_obj = obj_dir / "start.o"
        run_checked(
            [
                str(tools["gcc"]),
                *common_flags,
                "-c",
                str(repo / "tools/userland-sdk/c/start.S"),
                "-o",
                str(asm_obj),
            ],
            cwd=repo,
            env=env,
        )
        objects.append(asm_obj)
        for idx, source in enumerate(c_sources):
            obj = obj_dir / f"src{idx}_{source.stem}.o"
            # SDK support sources are C; only a C++ application source uses the C++ driver.
            use_cpp = is_cpp and source == src
            src_compiler = tools["g++"] if use_cpp else tools["gcc"]
            src_flags = (
                c_flags
                if use_cpp
                else [
                    f
                    for f in c_flags
                    if not f.startswith("-std=")
                    and f
                    not in (
                        "-fno-exceptions",
                        "-fno-rtti",
                        "-fno-threadsafe-statics",
                        "-fno-use-cxa-atexit",
                    )
                ]
                + ["-std=c11"]
            )
            run_checked(
                [str(src_compiler), *src_flags, "-c", str(source), "-o", str(obj)],
                cwd=repo,
                env=env,
            )
            objects.append(obj)

        libgcc_proc = run_checked(
            [str(compiler), *common_flags, "-print-libgcc-file-name"], cwd=repo, env=env
        )
        libgcc = Path(libgcc_proc.stdout.strip())
        if not libgcc.is_file():
            raise SdkError(f"compiler reported missing libgcc: {libgcc}")

        raw_elf = out_dir / f"{name}.raw.elf"
        link_cmd = [
            str(compiler),
            "-march=rv64gc_zba_zbb_zbs_zicond",
            "-mabi=lp64d",
            "-mcmodel=medlow",
            "-nostdlib",
            "-nostartfiles",
            "-static",
            "-no-pie",
            "-Wl,--build-id=none",
            "-Wl,--no-relax",
            "-Wl,-T," + str(linker_ld),
            *map(str, objects),
            *link_extra,
            str(libgcc),
            *list(args.extra_ldflags or []),
            "-o",
            str(raw_elf),
        ]
        run_checked(link_cmd, cwd=repo, env=env)
        run_checked(
            [str(tools["objcopy"]), "--strip-debug", str(raw_elf), str(final_elf)],
            cwd=repo,
            env=env,
        )
        raw_elf.unlink(missing_ok=True)

    elf_info = validate_user_elf(final_elf, repo)
    manifest = {
        "schema": 1,
        "sdk": SDK_NAME,
        "name": name,
        "lang": lang,
        "libc_mode": libc_mode,
        "source": str(src),
        "elf": str(final_elf),
        "elf_bytes": elf_info["elf_bytes"],
        "elf_sha256": elf_info["sha256"],
        "arch": elf_info["arch"],
        "entry": elf_info["entry"],
        "abi": abi_info,
        "toolchain_lock": {
            "path": str(lock_file),
            "sha256": sha256_file(lock_file),
            "verified": lock is not None,
        },
        "rustc_version": (
            run_checked(
                [str(tools["rustc"]), "--version"], cwd=repo, env=env
            ).stdout.strip()
            if lang == "rust"
            else None
        ),
    }
    manifest_path = out_dir / f"{name}.manifest.json"
    manifest_path.write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    if args.json:
        print(json.dumps(manifest, indent=2, sort_keys=True))
    else:
        print(
            f"BUILT: {lang} app {name} -> {final_elf} "
            f"({elf_info['elf_bytes']} B, sha256={elf_info['sha256'][:16]}) "
            f"manifest={manifest_path}"
        )
    return 0


def _parse_install_spec(spec: str, default_prefix: str = "bin") -> tuple[Path, str]:
    if "=" in spec:
        src_s, dest_s = spec.split("=", 1)
        if not src_s or not dest_s:
            raise SdkError(f"invalid install spec: {spec!r}")
        src = Path(src_s)
        dest = dest_s.lstrip("/")
        if not dest.startswith(default_prefix + "/") and "/" not in dest:
            dest = f"{default_prefix}/{dest}"
        return src, dest
    src = Path(spec)
    stem = src.name[:-4] if src.name.endswith(".elf") else src.name
    if not stem:
        raise SdkError(f"invalid app path: {spec!r}")
    return src, f"{default_prefix}/{stem}"


def pack_ext2(args: argparse.Namespace) -> int:
    from tools import ext2_image

    out = Path(args.out).resolve()
    out.parent.mkdir(parents=True, exist_ok=True)
    app_specs = list(args.apps or []) + list(args.app or [])
    if not app_specs:
        raise SdkError("pack-ext2 requires at least one app (positional or --app)")
    items = []
    files_meta = []
    seen_dests: set[str] = set()
    for spec in app_specs:
        src, dest = _parse_install_spec(spec, "bin")
        src = src.resolve()
        if not src.is_file() or src.is_symlink():
            raise SdkError(f"app ELF not found or not a regular file: {src}")
        if src.read_bytes()[:4] != b"\x7fELF":
            raise SdkError(f"app is not an ELF: {src}")
        try:
            dest = ext2_image.normalize_rel_path(dest)
        except ValueError as exc:
            raise SdkError(f"invalid destination path: {dest!r}") from exc
        if dest in seen_dests:
            raise SdkError(f"duplicate destination in image: /{dest}")
        seen_dests.add(dest)
        data = src.read_bytes()
        items.append(ext2_image.PackItem(dest, ext2_image.KIND_FILE, 0o755, data))
        files_meta.append(
            {
                "path": "/" + dest,
                "source": str(src),
                "bytes": len(data),
                "mode": "0755",
                "sha256": hashlib.sha256(data).hexdigest(),
            }
        )
    for spec in args.add_file or []:
        if "=" not in spec:
            raise SdkError(f"--add-file expects DEST=SRC, got {spec!r}")
        dest_s, src_s = spec.split("=", 1)
        src = Path(src_s).resolve()
        if not src.is_file() or src.is_symlink():
            raise SdkError(f"extra file not found or not regular: {src}")
        try:
            dest = ext2_image.normalize_rel_path(dest_s.lstrip("/"))
        except ValueError as exc:
            raise SdkError(f"invalid --add-file destination: {dest_s!r}") from exc
        if dest in seen_dests:
            raise SdkError(f"duplicate destination in image: /{dest}")
        seen_dests.add(dest)
        data = src.read_bytes()
        items.append(ext2_image.PackItem(dest, ext2_image.KIND_FILE, 0o644, data))
        files_meta.append(
            {
                "path": "/" + dest,
                "source": str(src),
                "bytes": len(data),
                "mode": "0644",
                "sha256": hashlib.sha256(data).hexdigest(),
            }
        )

    summary = ext2_image.build(items, out)
    e2fsck = shutil.which("e2fsck")
    fsck_ok = False
    if e2fsck:
        proc = subprocess.run(
            [e2fsck, "-fn", str(out)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        if proc.returncode != 0:
            raise SdkError(
                f"e2fsck failed for {out}:\n{proc.stdout}\n{proc.stderr}", code=1
            )
        fsck_ok = True
    manifest = {
        "schema": 1,
        "sdk": SDK_NAME,
        "out": str(out),
        "image_id": summary.image_id_hex,
        "image_bytes": summary.total_image_bytes,
        "entry_count": summary.entry_count,
        "files": files_meta,
        "e2fsck_checked": fsck_ok,
        "image_sha256": sha256_file(out),
    }
    if args.manifest:
        mpath = Path(args.manifest).resolve()
        mpath.parent.mkdir(parents=True, exist_ok=True)
        mpath.write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        manifest["manifest"] = str(mpath)
    if args.json:
        print(json.dumps(manifest, indent=2, sort_keys=True))
    else:
        print(
            f"PACKED: {out} ({summary.total_image_bytes} B, entries={summary.entry_count}, "
            f"image_id={summary.image_id_hex[:16]}...) files={','.join(f['path'] for f in files_meta)}"
        )
    return 0


def _planned_passt_socket(name: str) -> Path:
    safe = re.sub(r"[^A-Za-z0-9_.-]", "_", name)[:24] or "app"
    tag = hashlib.sha256(name.encode("utf-8")).hexdigest()[:8]
    return _short_socket_dir() / f"ffff-sdk-{os.getpid()}-{safe}-{tag}.sock"


def _qemu_passt_commands(
    repo: Path, kernel: Path, passt_sock: Path, net: dict[str, int]
) -> tuple[list[str], list[str]]:
    qemu_cmd = [
        str(repo / "tools" / "bin" / "qemu-system-riscv64"),
        "-M",
        "virt",
        "-cpu",
        "rv64,zba=true,zbb=true,zbs=true,zicond=true",
        "-m",
        "512M",
        "-bios",
        "none",
        "-nographic",
        "-global",
        "virtio-mmio.force-legacy=false",
        "-netdev",
        f"stream,id=net0,server=off,addr.type=unix,addr.path={passt_sock}",
        "-device",
        "virtio-net-device,netdev=net0,mac=02:46:46:46:00:02",
        "-kernel",
        str(kernel),
    ]
    passt_cmd = [
        "/usr/bin/passt",
        "-4",
        "-f",
        "-1",
        "-q",
        "-m",
        "1500",
        "-a",
        "10.77.0.2",
        "-n",
        "24",
        "-g",
        "10.77.0.1",
        "--no-dhcp",
        "-u",
        f"127.0.0.1/{net['host_udp_port']}:{net['game_udp_port']}",
        "-s",
        str(passt_sock),
    ]
    return qemu_cmd, passt_cmd


def _planned_system(args: argparse.Namespace, *, board: bool) -> dict[str, Any]:
    repo = REPO_ROOT
    app = Path(args.app).resolve()
    if not app.is_file():
        raise SdkError(f"app not found: {app}")
    if app.read_bytes()[:4] != b"\x7fELF":
        raise SdkError(f"app is not an ELF: {app}")
    image = Path(args.image).resolve() if args.image else None
    if image is not None and not image.is_file():
        raise SdkError(f"ext2 image not found: {image}")
    kernel = (
        Path(args.kernel).resolve()
        if args.kernel
        else (repo / "build/os/ffff-os-m2.elf")
    )
    name = args.name or (app.name[:-4] if app.name.endswith(".elf") else app.name)
    app_path = args.app_path or f"/rw/bin/{name}"
    if not app_path.startswith("/"):
        app_path = "/" + app_path
    net = _network_defaults(repo)
    run_dir = (
        repo / "build" / "userland-sdk" / ("board-run" if board else "qemu-run") / name
    )
    passt_sock = _planned_passt_socket(name)
    qemu_cmd, passt_cmd = _qemu_passt_commands(repo, kernel, passt_sock, net)
    serial_cmd = app_path + (
        " " + " ".join(shlex.quote(a) for a in args.arg) if args.arg else ""
    )
    return {
        "schema": 1,
        "sdk": SDK_NAME,
        "mode": "board-plan" if board else "qemu-system",
        "touches_board": False,
        "app": str(app),
        "app_path": app_path,
        "image": str(image) if image else None,
        "kernel": str(kernel),
        "kernel_exists": kernel.is_file(),
        "image_exists": bool(image and image.is_file()),
        "run_dir": str(run_dir),
        "passt_sock": str(passt_sock),
        "pagefs": {
            "bind": "127.0.0.1",
            "port": net["nbd_port"],
            "base_image": str(image) if image else None,
            "cow": str(run_dir / "cow"),
        },
        "passt_cmd": passt_cmd,
        "qemu_cmd": qemu_cmd,
        "serial_command": f"run {serial_cmd}",
        "network": net,
    }


def _planned_smoke(args: argparse.Namespace) -> dict[str, Any]:
    repo = REPO_ROOT
    kernel = (
        Path(args.kernel).resolve()
        if args.kernel
        else (repo / "build/os/ffff-os-m2.elf")
    )
    net = _network_defaults(repo)
    run_dir = (
        repo / "build" / "userland-sdk" / "qemu-run" / f"smoke-dryrun-{os.getpid()}"
    )
    passt_sock = _planned_passt_socket("smoke")
    qemu_cmd, passt_cmd = _qemu_passt_commands(repo, kernel, passt_sock, net)
    return {
        "schema": 1,
        "sdk": SDK_NAME,
        "mode": "smoke",
        "touches_board": False,
        "smoke": True,
        "dry_run": True,
        "executed": False,
        "kernel": str(kernel),
        "kernel_exists": kernel.is_file(),
        "run_dir": str(run_dir),
        "passt_sock": str(passt_sock),
        "pagefs": {
            "bind": "127.0.0.1",
            "port": net["nbd_port"],
            "base_image": None,
            "cow": str(run_dir / "cow"),
        },
        "passt_cmd": passt_cmd,
        "qemu_cmd": qemu_cmd,
        "serial_commands": [
            "run /rw/bin/rust-hello smoke --code 0",
            "run /rw/bin/c-hello smoke --code 0",
            "run /rw/bin/cpp-hello smoke --code 0",
            "run /rw/bin/c-hello --code 7",
        ],
        "network": net,
    }


def _network_defaults(repo: Path) -> dict[str, int]:
    bsp_path = repo / "build" / "gen" / "minisys_v1" / "soc_bsp.json"
    nbd_port = 10820
    game_udp_port = 34197
    if bsp_path.is_file():
        try:
            bsp = json.loads(bsp_path.read_text(encoding="utf-8"))
            net = bsp.get("spec", {}).get("network", {})
            nbd_port = int(net.get("nbd_port", nbd_port))
            game_udp_port = int(net.get("game_udp_port", game_udp_port))
        except Exception:
            pass
    return {
        "nbd_port": nbd_port,
        "game_udp_port": game_udp_port,
        "host_udp_port": 34198,
    }


def _pick_free_udp_port() -> int:
    import socket

    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
    finally:
        s.close()


def _short_socket_dir() -> Path:
    """Return a short writable directory for AF_UNIX sockets."""
    preferred = Path("/tmp/opencode")
    if preferred.is_dir() and os.access(preferred, os.W_OK):
        return preferred
    return Path(tempfile.gettempdir())


def _check_loopback_port_free(port: int) -> None:
    import socket

    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", int(port)))
    except OSError as exc:
        raise SdkError(
            f"loopback TCP port {port} is already in use ({exc}); "
            "stop any host PageFS/game service using it, or wait for it to release the port"
        ) from exc
    finally:
        s.close()


def _require_qemu_prerequisites(kernel: Path) -> None:
    if not kernel.is_file():
        raise SdkError(
            f"kernel ELF not found: {kernel}; build one (e.g. make m2-gate, or the offline "
            "gen + cargo build steps in README.md) or pass --kernel PATH"
        )
    if not Path("/usr/bin/passt").is_file():
        raise SdkError(
            "qemu-run system mode requires /usr/bin/passt (IPv4 stream networking)"
        )

    for tool in (
        REPO_ROOT / "tools" / "bin" / "qemu-system-riscv64",
        REPO_ROOT / "toolchains" / "qemu-tools" / "qemu-nbd",
        REPO_ROOT / "toolchains" / "qemu-tools" / "qemu-img",
        REPO_ROOT / "tools" / "abi_gen.py",
    ):
        if not tool.exists():
            raise SdkError(f"qemu-run prerequisite missing: {tool}")


def _new_run_dir(prefix: str = "run-") -> Path:
    run_parent = REPO_ROOT / "build" / "userland-sdk" / "qemu-run"
    run_parent.mkdir(parents=True, exist_ok=True)
    return Path(tempfile.mkdtemp(prefix=prefix, dir=run_parent))


def _execute_qemu_session(
    *,
    kernel: Path,
    image: Path,
    commands: list[dict[str, Any]],
    timeout: float,
    run_dir: Path,
    result_meta: dict[str, Any],
) -> dict[str, Any]:
    from tools.m1_gate import SerialSession
    from tools.page_server import PageServer

    net_cfg = _network_defaults(REPO_ROOT)
    _check_loopback_port_free(net_cfg["nbd_port"])
    host_udp_port = _pick_free_udp_port()
    net = dict(net_cfg)
    net["host_udp_port"] = host_udp_port
    sock_dir = _short_socket_dir()
    fd, sock_name = tempfile.mkstemp(
        prefix="ffff-sdk-passt-", suffix=".sock", dir=sock_dir
    )
    os.close(fd)
    passt_sock = Path(sock_name)
    passt_sock.unlink(missing_ok=True)
    qemu_cmd, passt_cmd = _qemu_passt_commands(REPO_ROOT, kernel, passt_sock, net)

    nbd = PageServer(image, run_dir / "cow", net["nbd_port"], "127.0.0.1")
    passt_proc = None
    qemu_proc = None
    sess = None
    result: dict[str, Any] = {
        "schema": 1,
        "sdk": SDK_NAME,
        "touches_board": False,
        "run_dir": str(run_dir),
        "kernel": str(kernel),
        "image": str(image),
        "network": net,
        "passt_sock": str(passt_sock),
        "commands": commands,
        "results": [],
        "clean_exit": False,
        "clean_shutdown": False,
    }
    result.update(result_meta)
    failure: SdkError | None = None
    serial_log = run_dir / "serial.log"
    try:
        nbd.start()
        passt_proc = subprocess.Popen(
            passt_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not passt_sock.exists():
            if passt_proc.poll() is not None:
                err = (
                    passt_proc.stderr.read().decode("utf-8", "replace")
                    if passt_proc.stderr
                    else ""
                )
                raise SdkError(
                    f"passt exited early (rc={passt_proc.returncode}): {err.strip()}",
                    code=1,
                )
            time.sleep(0.02)
        if not passt_sock.exists():
            time.sleep(0.5)
            if not passt_sock.exists():
                raise SdkError("timed out waiting for passt Unix socket", code=1)
        qemu_proc = subprocess.Popen(
            qemu_cmd,
            cwd=str(REPO_ROOT),
            env=sdk_env(REPO_ROOT),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        sess = SerialSession(qemu_proc, timeout=timeout)
        boot = sess.expect("ffff> ", timeout=timeout)
        if "[M1] SHELL_READY" not in boot or "backend=PageFS" not in boot:
            raise SdkError(f"QEMU boot did not reach PageFS shell:\n{boot}", code=1)
        result["boot_ok"] = True

        for spec in commands:
            label = str(spec.get("label") or spec["command"])
            out = sess.run_cmd(spec["command"], timeout=timeout)
            m = re.search(r"\[shell\] pid=\d+ exited code=(-?\d+)", out)
            if not m:
                raise SdkError(
                    f"{label}: command did not report a process exit code:\n{out}",
                    code=1,
                )
            exit_code = int(m.group(1))
            expected_code = int(spec.get("expected_exit_code", 0))
            if exit_code != expected_code:
                raise SdkError(
                    f"{label}: app exited code={exit_code}, expected {expected_code}:\n{out}",
                    code=1,
                )
            for marker in spec.get("expects", []):
                if marker not in out:
                    raise SdkError(
                        f"{label}: expected marker {marker!r} not found in app output:\n{out}",
                        code=1,
                    )
            entry = {
                "label": label,
                "command": spec["command"],
                "output": out,
                "exit_code": exit_code,
                "expected_exit_code": expected_code,
                "expects": list(spec.get("expects", [])),
                "pass": True,
            }
            result["results"].append(entry)
        result["clean_exit"] = True
        sess.send_raw("shutdown")
        try:
            sess.expect("[M1] SHUTDOWN_OK", timeout=5.0)
            result["clean_shutdown"] = True
        except Exception:
            pass
        if qemu_proc is not None:
            try:
                qemu_proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                pass
    except SdkError as exc:
        failure = exc
    except Exception as exc:  # SerialSession timeout/panic/QEMU/passt/PageServer errors
        failure = SdkError(f"{type(exc).__name__}: {exc}", code=1)
    finally:
        serial_text = sess.text() if sess is not None else ""
        serial_log.write_text(serial_text, encoding="utf-8")
        result["serial_log"] = str(serial_log)
        if qemu_proc is not None and qemu_proc.poll() is None:
            qemu_proc.kill()
            qemu_proc.wait(timeout=5)
        if passt_proc is not None and passt_proc.poll() is None:
            passt_proc.terminate()
            try:
                passt_proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                passt_proc.kill()
                passt_proc.wait(timeout=2)
        passt_sock.unlink(missing_ok=True)
        try:
            nbd.stop()
        except Exception:
            pass
    if failure is not None:
        raise SdkError(f"{failure}\nserial_log={serial_log}", code=failure.code)
    return result


def _smoke_commands() -> list[dict[str, Any]]:
    return [
        {
            "label": "rust-hello",
            "command": "run /rw/bin/rust-hello smoke --code 0",
            "expects": ["[sdk-rust] argv[1]=smoke", "[sdk-rust] PASS", "exited code=0"],
            "expected_exit_code": 0,
        },
        {
            "label": "c-hello",
            "command": "run /rw/bin/c-hello smoke --code 0",
            "expects": ["[sdk-c] argv[1]=smoke", "[sdk-c] PASS", "exited code=0"],
            "expected_exit_code": 0,
        },
        {
            "label": "cpp-hello",
            "command": "run /rw/bin/cpp-hello smoke --code 0",
            "expects": ["[sdk-cpp] argv[1]=smoke", "[sdk-cpp] PASS", "exited code=0"],
            "expected_exit_code": 0,
        },
        {
            "label": "c-hello-exit-code",
            "command": "run /rw/bin/c-hello --code 7",
            "expects": ["[sdk-c] PASS"],
            "expected_exit_code": 7,
        },
    ]


def _prepare_smoke_workdir(run_dir: Path) -> tuple[Path, dict[str, Any]]:
    import io
    from contextlib import redirect_stdout

    examples = [
        ("rust-hello", "rust", REPO_ROOT / "tools/userland-sdk/examples/rust-hello.rs"),
        ("c-hello", "c", REPO_ROOT / "tools/userland-sdk/examples/c-hello.c"),
        ("cpp-hello", "cpp", REPO_ROOT / "tools/userland-sdk/examples/cpp-hello.cpp"),
    ]
    abi_dir = run_dir / "abi"
    apps_dir = run_dir / "apps"
    builds: dict[str, Any] = {}
    for name, lang, src in examples:
        out_dir = apps_dir / name
        build_args = argparse.Namespace(
            src=str(src),
            lang=lang,
            name=name,
            out=str(out_dir),
            abi_dir=str(abi_dir),
            opt="2",
            c_libc="freestanding",
            musl_libc=None,
            extra_cflags=[],
            extra_ldflags=[],
            skip_toolchain_check=False,
            json=False,
        )
        with redirect_stdout(io.StringIO()):
            build_app(build_args)
        manifest = json.loads(
            (out_dir / f"{name}.manifest.json").read_text(encoding="utf-8")
        )
        builds[name] = {
            "lang": lang,
            "elf": manifest["elf"],
            "elf_bytes": manifest["elf_bytes"],
            "elf_sha256": manifest["elf_sha256"],
        }
    image = run_dir / "smoke.ext2"
    pack_args = argparse.Namespace(
        out=str(image),
        apps=[builds[name]["elf"] for name, _, _ in examples],
        app=[],
        add_file=[],
        manifest=None,
        json=False,
    )
    with redirect_stdout(io.StringIO()):
        pack_ext2(pack_args)
    return image, builds


def qemu_run(args: argparse.Namespace) -> int:
    if getattr(args, "smoke", False):
        if args.app or args.image or args.arg or args.app_path or args.name:
            raise SdkError(
                "--smoke runs the built-in SDK examples and cannot be combined with "
                "--app/--image/--arg/--app-path/--name"
            )
        plan = _planned_smoke(args)
        if args.dry_run:
            if args.json:
                print(json.dumps(plan, indent=2, sort_keys=True))
            else:
                print("QEMU-RUN SMOKE DRY RUN (no QEMU/PageFS/passt process started)")
                print(f"  kernel: {plan['kernel']} (exists={plan['kernel_exists']})")
                print(f"  qemu: {shlex.join(plan['qemu_cmd'])}")
                for command in plan["serial_commands"]:
                    print(f"  serial: {command}")
            return 0
        if int(args.expect_exit_code) != 0:
            raise SdkError(
                "--expect-exit-code is only valid with --app; --smoke checks fixed exit codes"
            )
        kernel = Path(plan["kernel"])
        _require_qemu_prerequisites(kernel)
        run_dir = _new_run_dir(prefix="smoke-")
        image, builds = _prepare_smoke_workdir(run_dir)
        result = _execute_qemu_session(
            kernel=kernel,
            image=image,
            commands=_smoke_commands(),
            timeout=args.timeout,
            run_dir=run_dir,
            result_meta={"mode": "smoke", "apps": builds},
        )
        if args.json:
            print(json.dumps(result, indent=2, sort_keys=True))
        else:
            print(
                f"QEMU-RUN SMOKE PASS: {', '.join(builds)} "
                f"serial_log={result['serial_log']}"
            )
        return 0

    if not args.app:
        raise SdkError("qemu-run requires --app PATH (or use --smoke)")
    plan = _planned_system(args, board=False)
    if args.dry_run:
        if args.json:
            print(json.dumps(plan, indent=2, sort_keys=True))
        else:
            print("QEMU-RUN DRY RUN (no QEMU/PageFS/passt process started)")
            print(f"  app: {plan['app']} -> {plan['app_path']}")
            print(f"  image: {plan['image']} (exists={plan['image_exists']})")
            print(f"  kernel: {plan['kernel']} (exists={plan['kernel_exists']})")
            print(f"  qemu: {shlex.join(plan['qemu_cmd'])}")
            print(f"  serial: {plan['serial_command']}")
        return 0

    if not plan["image_exists"]:
        raise SdkError(
            "qemu-run requires an existing --image ext2 image (pass --image PATH)"
        )
    kernel = Path(plan["kernel"])
    _require_qemu_prerequisites(kernel)
    run_dir = _new_run_dir(prefix="run-")
    expected_code = int(args.expect_exit_code)
    command_spec = {
        "label": plan["app_path"],
        "command": plan["serial_command"],
        "expects": [args.expect] if args.expect else [],
        "expected_exit_code": expected_code,
    }
    result = _execute_qemu_session(
        kernel=kernel,
        image=Path(plan["image"]),
        commands=[command_spec],
        timeout=args.timeout,
        run_dir=run_dir,
        result_meta={
            "mode": "qemu-system",
            "app": plan["app"],
            "app_path": plan["app_path"],
            "image": plan["image"],
            "serial_command": plan["serial_command"],
            "expect": args.expect,
            "expected_exit_code": expected_code,
        },
    )
    entry = result["results"][0]
    result["output"] = entry["output"]
    result["exit_code"] = entry["exit_code"]
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(
            f"QEMU-RUN PASS: {plan['app_path']} exit_code={entry['exit_code']} "
            f"serial_log={result['serial_log']}"
        )
    return 0


def board_run(args: argparse.Namespace) -> int:
    if not args.app:
        raise SdkError("board-run requires --app PATH")
    if args.dry_run:
        plan = _planned_system(args, board=True)
        plan["dry_run"] = True
        plan["executed"] = False
        if args.json:
            print(json.dumps(plan, indent=2, sort_keys=True))
        else:
            print("BOARD-RUN DRY RUN (no board/UART/JTAG/Flash access)")
            print(f"  app: {plan['app']} -> {plan['app_path']}")
            print(f"  image: {plan['image']} (exists={plan['image_exists']})")
            print(f"  serial command: {plan['serial_command']}")
        return 0

    env_value = os.environ.get(BOARD_OPT_IN_ENV, "")
    if not args.allow_board or env_value != BOARD_OPT_IN_VALUE:
        raise SdkError(
            "refusing to access the board: board-run requires explicit opt-in via "
            f"--allow-board AND {BOARD_OPT_IN_ENV}={BOARD_OPT_IN_VALUE}; "
            "use --dry-run for an offline plan (no UART/JTAG/Flash access)",
            code=2,
        )

    # Even with explicit opt-in this offline SDK revision intentionally does not
    # open UART/JTAG/Flash devices or start host board services. The plan is
    # returned for a reviewed downstream board workflow.
    if not args.image:
        raise SdkError("board-run requires --image PATH", code=2)
    plan = _planned_system(args, board=True)
    plan["dry_run"] = False
    plan["executed"] = False
    plan["note"] = (
        "live board deployment is intentionally disabled in this offline SDK revision; "
        "no UART/JTAG/Flash/network device was opened"
    )
    if args.json:
        print(json.dumps(plan, indent=2, sort_keys=True))
    else:
        print("BOARD-RUN REFUSED LIVE STEP: " + plan["note"])
    return 4


def main_build_app(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="build-app",
        description="Build a FFFF-OS user ELF (Rust no_std, freestanding C, or C++).",
    )
    parser.add_argument("--src", required=True, help="application source file")
    parser.add_argument("--lang", choices=["rust", "c", "cpp"], default=None)
    parser.add_argument(
        "--name", default=None, help="output app name (defaults to source stem)"
    )
    parser.add_argument(
        "--out",
        default=None,
        help="output directory (default build/userland-sdk/apps/<name>)",
    )
    parser.add_argument(
        "--abi-dir", default=None, help="generated ABI artifact directory"
    )
    parser.add_argument("--opt", default="2", help="optimization level: 0,1,2,3,s,z")
    parser.add_argument(
        "--c-libc", choices=["freestanding", "musl"], default="freestanding"
    )
    parser.add_argument(
        "--musl-libc", default=None, help="existing patched static musl archive"
    )
    parser.add_argument("--extra-cflags", action="append", default=[])
    parser.add_argument("--extra-ldflags", action="append", default=[])
    parser.add_argument("--skip-toolchain-check", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    try:
        return build_app(args)
    except SdkError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return exc.code


def main_pack_ext2(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="pack-ext2",
        description="Stage FFFF-OS user ELFs and extra files into a restricted ext2 rev1 image.",
    )
    parser.add_argument("--out", required=True, help="output ext2 image path")
    parser.add_argument(
        "apps", nargs="*", help="app ELF paths, optionally SRC=NAME or SRC=/path"
    )
    parser.add_argument(
        "--app", action="append", default=[], help="app ELF path (repeatable)"
    )
    parser.add_argument(
        "--add-file",
        action="append",
        default=[],
        help="extra file DEST=SRC (repeatable)",
    )
    parser.add_argument(
        "--manifest", default=None, help="optional JSON manifest output path"
    )
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    try:
        return pack_ext2(args)
    except SdkError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return exc.code


def main_qemu_run(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="qemu-run",
        description="Plan or run a FFFF-OS app from an ext2 image under offline QEMU system mode.",
    )
    parser.add_argument(
        "--app", default=None, help="user ELF to run (not used with --smoke)"
    )
    parser.add_argument(
        "--image",
        default=None,
        help="ext2 image containing the app (not used with --smoke)",
    )
    parser.add_argument("--kernel", default=None, help="FFFF-OS QEMU kernel ELF")
    parser.add_argument(
        "--smoke",
        action="store_true",
        help="build and run the built-in Rust/C/C++ SDK examples in one QEMU session",
    )
    parser.add_argument(
        "--name", default=None, help="app basename inside /rw/bin (default source stem)"
    )
    parser.add_argument(
        "--app-path",
        default=None,
        help="guest path to execute (default /rw/bin/<name>)",
    )
    parser.add_argument(
        "--arg", action="append", default=[], help="argument appended to guest command"
    )
    parser.add_argument(
        "--expect", default=None, help="required substring in app serial output"
    )
    parser.add_argument(
        "--expect-exit-code",
        type=int,
        default=0,
        help="required app exit code reported by the shell (default 0)",
    )
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print planned commands only; start nothing",
    )
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    try:
        return qemu_run(args)
    except SdkError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return exc.code


def main_board_run(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="board-run",
        description="Guarded board handoff entry; requires explicit opt-in and never touches the board by default.",
    )
    parser.add_argument("--app", required=True, help="user ELF to deploy")
    parser.add_argument("--image", default=None, help="ext2 image containing the app")
    parser.add_argument("--kernel", default=None, help="FFFF-OS kernel ELF")
    parser.add_argument("--name", default=None)
    parser.add_argument("--app-path", default=None)
    parser.add_argument("--arg", action="append", default=[])
    parser.add_argument(
        "--dry-run", action="store_true", help="offline plan only (no device access)"
    )
    parser.add_argument(
        "--allow-board", action="store_true", help="explicit board-access opt-in flag"
    )
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    try:
        return board_run(args)
    except SdkError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return exc.code
