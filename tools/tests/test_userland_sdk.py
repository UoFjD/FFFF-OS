"""Offline acceptance tests for the FFFF-OS user-land SDK (Wave 2a W2A-SDK)."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SDK = REPO / "tools" / "userland-sdk"
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))

from tools.nbd_cow import image_id


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env.pop("FFFF_SDK_BOARD_OPT_IN", None)
    if extra:
        env.update(extra)
    return env


def run_sdk(
    entry: str, *args: str, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", str(SDK / entry), *map(str, args)],
        cwd=str(REPO),
        env=clean_env(env),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=180,
    )


def ensure_m2_kernel() -> Path:
    """Reuse a built M2 kernel ELF or build it offline via gen + cargo (no board access)."""
    kernel = REPO / "build/os/ffff-os-m2.elf"
    if kernel.is_file():
        return kernel
    from tools.m1_gate import build_env

    gen_dir = REPO / "build/gen/minisys_v1"
    gen_dir.mkdir(parents=True, exist_ok=True)
    env = build_env(REPO)
    env["FFFF_GEN_DIR"] = str(gen_dir)

    have_gen = (gen_dir / "bsp_gen.rs").is_file() and (
        gen_dir / "soc_bsp.json"
    ).is_file()
    if have_gen:
        check = subprocess.run(
            [
                sys.executable,
                "-B",
                "-m",
                "tools.ffff_build.gen",
                "--out",
                str(gen_dir),
                "--check",
            ],
            cwd=str(REPO),
            env=env,
            capture_output=True,
            text=True,
        )
        have_gen = check.returncode == 0
    if not have_gen:
        gen = subprocess.run(
            [sys.executable, "-B", "-m", "tools.ffff_build.gen", "--out", str(gen_dir)],
            cwd=str(REPO),
            env=env,
            capture_output=True,
            text=True,
        )
        if gen.returncode != 0:
            raise AssertionError(f"BSP generation failed:\n{gen.stdout}\n{gen.stderr}")

    os_build_dir = REPO / "build/os"
    empty_embed = os_build_dir / "empty-embed"
    empty_embed.mkdir(parents=True, exist_ok=True)
    env["FFFF_USER_BINS_DIR"] = str(empty_embed)
    target_dir = os_build_dir / "target-m2"
    build = subprocess.run(
        [
            str(REPO / "toolchains/rust/bin/cargo"),
            "build",
            "--release",
            "--target",
            "riscv64imac-unknown-none-elf",
            "--target-dir",
            str(target_dir),
        ],
        cwd=str(REPO / "os"),
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if build.returncode != 0:
        raise AssertionError(f"M2 kernel build failed:\n{build.stdout}\n{build.stderr}")
    built = target_dir / "riscv64imac-unknown-none-elf/release/ffff-os"
    if not built.is_file():
        raise AssertionError(f"M2 kernel cargo output missing: {built}")
    os_build_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built, kernel)
    return kernel


class TestUserlandSDK(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.TemporaryDirectory(prefix="sdk-test-", dir=REPO / "build")
        cls.root = Path(cls.tmp.name)
        cls.abi_dir = cls.root / "abi"
        cls.apps: dict[str, dict] = {}
        examples = {
            "rust-hello": ("rust", REPO / "tools/userland-sdk/examples/rust-hello.rs"),
            "c-hello": ("c", REPO / "tools/userland-sdk/examples/c-hello.c"),
            "cpp-hello": ("cpp", REPO / "tools/userland-sdk/examples/cpp-hello.cpp"),
        }
        for name, (lang, src) in examples.items():
            out = cls.root / "apps" / name
            proc = run_sdk(
                "build-app",
                "--lang",
                lang,
                "--src",
                str(src),
                "--name",
                name,
                "--out",
                str(out),
                "--abi-dir",
                str(cls.abi_dir),
                "--json",
            )
            if proc.returncode != 0:
                raise AssertionError(
                    f"build-app failed for {name} (rc={proc.returncode})\n"
                    f"--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}"
                )
            manifest = json.loads(proc.stdout)
            cls.apps[name] = manifest

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmp.cleanup()

    def test_layout_entries_and_docs(self) -> None:
        for name in ("build-app", "pack-ext2", "qemu-run", "board-run"):
            path = SDK / name
            self.assertTrue(path.is_file(), f"missing SDK entry {name}")
            self.assertTrue(
                os.access(path, os.X_OK), f"SDK entry {name} is not executable"
            )
        for rel in (
            "sdk.py",
            "toolchain-lock.json",
            "ld/user.ld",
            "rust/libffff.rs",
            "include/ffff.h",
            "c/start.S",
            "c/syscall.c",
            "c/crt0.c",
            "c/ffff_libc.c",
            "c/musl_adapter.c",
            "examples/rust-hello.rs",
            "examples/c-hello.c",
            "examples/cpp-hello.cpp",
        ):
            self.assertTrue((SDK / rel).is_file(), f"missing SDK file {rel}")
        docs = (REPO / "README.md").read_text(encoding="utf-8")
        for needle in (
            "build-app",
            "pack-ext2",
            "qemu-run",
            "board-run",
            "FFFF_SDK_BOARD_OPT_IN",
            "toolchain-lock.json",
            "musl_adapter.c",
        ):
            self.assertIn(needle, docs)
        for entry in ("build-app", "pack-ext2", "qemu-run", "board-run"):
            proc = run_sdk(entry, "--help")
            self.assertEqual(
                proc.returncode, 0, f"{entry} --help failed: {proc.stderr}"
            )
            self.assertIn("usage:", proc.stdout.lower())

    def test_toolchain_lock_matches_actual_files_and_versions(self) -> None:
        lock = json.loads((SDK / "toolchain-lock.json").read_text(encoding="utf-8"))
        entries = {e["id"]: e for e in lock["entries"]}
        for required in (
            "rustc",
            "cargo",
            "gcc",
            "gcc.br_real",
            "g++",
            "g++.br_real",
            "as",
            "ld",
            "objcopy",
            "readelf",
            "objdump",
            "qemu-riscv64",
            "qemu-system-riscv64",
        ):
            self.assertIn(required, entries, f"toolchain lock missing {required}")
        for entry in lock["entries"]:
            target = REPO / entry["path"]
            self.assertTrue(target.is_file(), f"missing toolchain path {entry['path']}")
            self.assertEqual(
                sha256_file(target),
                entry["sha256"],
                f"hash mismatch for {entry['path']}",
            )
            self.assertTrue(
                entry.get("version"), f"missing version for {entry['path']}"
            )
        self.assertIn("rustc 1.100.1", entries["rustc"]["version"])
        self.assertIn("13.3.0", entries["gcc"]["version"])
        self.assertIn("10.2.2", entries["qemu-system-riscv64"]["version"])
        self.assertIn("2.41", entries["ld"]["version"])
        for rel, expected in lock["source_manifests"].items():
            self.assertTrue((REPO / rel).is_file(), f"missing manifest {rel}")
            self.assertEqual(
                sha256_file(REPO / rel), expected, f"manifest hash mismatch {rel}"
            )
        self.assertEqual(
            lock["host_tools_recorded_versions"]["mke2fs"].split()[0], "mke2fs"
        )
        for name, manifest in self.apps.items():
            self.assertTrue(
                manifest["toolchain_lock"]["verified"],
                f"{name} did not verify toolchain lock",
            )
            self.assertEqual(
                manifest["toolchain_lock"]["sha256"],
                sha256_file(SDK / "toolchain-lock.json"),
                f"{name} manifest lock hash mismatch",
            )

    def test_abi_is_single_source_consumed_without_hand_copies(self) -> None:
        abi = json.loads((REPO / "abi/ffff_abi.json").read_text(encoding="utf-8"))
        abi_sha = sha256_file(REPO / "abi/ffff_abi.json")
        check = subprocess.run(
            [
                sys.executable,
                "-B",
                str(REPO / "tools/abi_gen.py"),
                "--check",
                "--out",
                str(self.abi_dir),
            ],
            cwd=str(REPO),
            capture_output=True,
            text=True,
        )
        self.assertEqual(check.returncode, 0, check.stderr)
        source_check = subprocess.run(
            [sys.executable, "-B", str(REPO / "tools/abi_gen.py"), "--check-source"],
            cwd=str(REPO),
            capture_output=True,
            text=True,
        )
        self.assertEqual(source_check.returncode, 0, source_check.stderr)

        header = (self.abi_dir / "ffff_abi.h").read_text(encoding="utf-8")
        rust_user = (self.abi_dir / "ffff_abi_user.rs").read_text(encoding="utf-8")
        for item in abi["syscalls"]:
            self.assertIn(f"#define {item['name']} {item['number']}u", header)
            self.assertIn(
                f"pub const {item['name']}: usize = {item['number']};", rust_user
            )
        self.assertIn(f"#define FFFF_ABI_VERSION {abi['abi_version']}u", header)
        self.assertIn(f"pub const ABI_VERSION: u32 = {abi['abi_version']};", rust_user)

        lib = (SDK / "rust/libffff.rs").read_text(encoding="utf-8")
        self.assertIn(
            'include!(concat!(env!("FFFF_SDK_ABI_DIR"), "/ffff_abi_user.rs"));', lib
        )
        self.assertIsNone(re.search(r"(?m)^\s*pub\s+const\s+SYS_", lib))
        self.assertIsNone(re.search(r"(?m)^\s*pub\s+const\s+E[A-Z0-9_]+\s*:", lib))
        header_sdk = (SDK / "include/ffff.h").read_text(encoding="utf-8")
        self.assertIn('#include "ffff_abi.h"', header_sdk)
        hand_files = [
            SDK / "include/ffff.h",
            SDK / "rust/libffff.rs",
            *(SDK / "c").glob("*.c"),
            *(SDK / "examples").glob("*.[ch]*"),
        ]
        for path in hand_files:
            if path.suffix not in (".c", ".h", ".cpp", ".rs"):
                continue
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(
                re.search(
                    r"(?m)^\s*#define\s+(SYS_[A-Z0-9_]+|O_[A-Z]+|PROT_[A-Z]+)\s+[0-9]",
                    text,
                ),
                f"hand-written ABI constant in {path}",
            )
        for manifest in self.apps.values():
            self.assertEqual(manifest["abi"]["abi_version"], abi["abi_version"])
            self.assertEqual(manifest["abi"]["abi_json_sha256"], abi_sha)
            for name, digest in manifest["abi"]["artifacts"].items():
                self.assertEqual(digest, sha256_file(self.abi_dir / name))

    def test_examples_build_as_static_et_exec_and_audit_symbols(self) -> None:
        readelf = REPO / "toolchains/rv64/bin/riscv64-buildroot-linux-gnu-readelf"
        nm = REPO / "toolchains/rv64/bin/riscv64-buildroot-linux-gnu-nm"
        for name, manifest in self.apps.items():
            elf = Path(manifest["elf"])
            self.assertTrue(elf.is_file(), f"missing built ELF {elf}")
            self.assertEqual(elf.read_bytes()[:4], b"\x7fELF")
            self.assertEqual(manifest["elf_sha256"], sha256_file(elf))
            hdr = subprocess.run(
                [str(readelf), "-h", "-A", "-l", str(elf)],
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            self.assertIn("EXEC (Executable file)", hdr)
            self.assertIn("double-float ABI", hdr)
            self.assertIn("Entry point address:               0x400000", hdr)
            self.assertNotIn("INTERP", hdr)
            arch = re.search(r'Tag_RISCV_arch:\s+"([^"]+)"', hdr)
            self.assertIsNotNone(arch)
            for tag in ("f2p2", "d2p2", "zba1p0", "zbb1p0", "zbs1p0", "zicond1p0"):
                self.assertIn(tag, arch.group(1), f"{name} missing {tag}")
            syms = subprocess.run(
                [str(nm), str(elf)], capture_output=True, text=True, check=True
            ).stdout
            self.assertRegex(syms, r"(?m)\b[0-9a-f]+ [Tt] _start$")
            if name == "rust-hello":
                self.assertRegex(syms, r"(?m)\b[0-9a-f]+ [Tt] user_main$")
                self.assertEqual(manifest["libc_mode"], "no_std")
            else:
                self.assertRegex(syms, r"(?m)\b[0-9a-f]+ [Tt] ffff_start$")
                self.assertRegex(syms, r"(?m)\b[0-9a-f]+ [Tt] main$")
                self.assertRegex(syms, r"(?m)\b[0-9a-f]+ [Tt] ffff_syscall6$")
                self.assertEqual(manifest["libc_mode"], "freestanding")
            if name == "cpp-hello":
                # C++ app must not pull libstdc++/exceptions.
                self.assertNotIn("libstdc++", syms)
                self.assertNotIn("__gxx_personality", syms)
        # Build errors are clean and do not leave an ELF behind.
        bad = run_sdk("build-app", "--src", str(REPO / "does-not-exist.rs"))
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("source file not found", bad.stderr)
        bad_name = run_sdk(
            "build-app",
            "--lang",
            "c",
            "--name",
            "../escape",
            "--src",
            str(SDK / "examples/c-hello.c"),
            "--out",
            str(self.root / "bad"),
            "--abi-dir",
            str(self.abi_dir),
        )
        self.assertNotEqual(bad_name.returncode, 0)
        self.assertIn("invalid app name", bad_name.stderr)
        bad_musl = run_sdk(
            "build-app",
            "--lang",
            "c",
            "--c-libc",
            "musl",
            "--src",
            str(SDK / "examples/c-hello.c"),
            "--out",
            str(self.root / "bad-musl"),
            "--abi-dir",
            str(self.abi_dir),
        )
        self.assertNotEqual(bad_musl.returncode, 0)
        self.assertIn("--musl-libc", bad_musl.stderr)

    def test_musl_adapter_compiles_and_exports_bridge_symbols(self) -> None:
        gcc = REPO / "toolchains/rv64/bin/riscv64-buildroot-linux-gnu-gcc"
        nm = REPO / "toolchains/rv64/bin/riscv64-buildroot-linux-gnu-nm"
        obj = self.root / "musl_adapter.o"
        proc = subprocess.run(
            [
                str(gcc),
                "-march=rv64gc_zba_zbb_zbs_zicond",
                "-mabi=lp64d",
                "-mstrict-align",
                "-O2",
                "-ffreestanding",
                "-fno-builtin",
                "-fno-stack-protector",
                "-I",
                str(self.abi_dir),
                "-I",
                str(SDK / "include"),
                "-c",
                str(SDK / "c/musl_adapter.c"),
                "-o",
                str(obj),
            ],
            cwd=str(REPO),
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        syms = subprocess.run(
            [str(nm), str(obj)], capture_output=True, text=True, check=True
        ).stdout
        for n in range(7):
            self.assertRegex(syms, rf"(?m)^[0-9a-f]+ T __ffff_syscall{n}$")
        self.assertRegex(syms, r"(?m)^[0-9a-f]+ T ffff_start$")
        self.assertRegex(syms, r"(?m)\bU __libc_start_main$")
        # syscall.c also builds standalone in musl mode (no freestanding libc dependency).
        obj2 = self.root / "musl_syscall.o"
        proc2 = subprocess.run(
            [
                str(gcc),
                "-march=rv64gc_zba_zbb_zbs_zicond",
                "-mabi=lp64d",
                "-mstrict-align",
                "-O2",
                "-ffreestanding",
                "-fno-builtin",
                "-fno-stack-protector",
                "-I",
                str(self.abi_dir),
                "-I",
                str(SDK / "include"),
                "-c",
                str(SDK / "c/syscall.c"),
                "-o",
                str(obj2),
            ],
            cwd=str(REPO),
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc2.returncode, 0, proc2.stderr)

    def test_pack_ext2_image_content_modes_and_validation(self) -> None:
        image = self.root / "apps.ext2"
        manifest_path = self.root / "apps.ext2.json"
        extra = self.root / "note.txt"
        extra.write_text("sdk-extra\n", encoding="utf-8")
        args = [
            "--out",
            str(image),
            "--manifest",
            str(manifest_path),
            "--add-file",
            f"extra/note.txt={extra}",
            "--json",
        ]
        for name in ("rust-hello", "c-hello", "cpp-hello"):
            args.append(self.apps[name]["elf"])
        proc = run_sdk("pack-ext2", *args)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest = json.loads(proc.stdout)
        self.assertEqual(manifest["out"], str(image.resolve()))
        self.assertTrue(image.is_file())
        self.assertTrue(manifest["e2fsck_checked"])
        self.assertEqual(manifest["image_id"], image_id(image))
        self.assertEqual(manifest["image_sha256"], sha256_file(image))
        self.assertEqual(len(manifest["files"]), 4)
        self.assertEqual(manifest_path.is_file(), True)
        self.assertEqual(
            json.loads(manifest_path.read_text(encoding="utf-8"))["image_id"],
            manifest["image_id"],
        )

        fsck = subprocess.run(
            ["e2fsck", "-fn", str(image)], capture_output=True, text=True
        )
        self.assertEqual(fsck.returncode, 0, fsck.stdout + fsck.stderr)
        for name in ("rust-hello", "c-hello", "cpp-hello"):
            src = Path(self.apps[name]["elf"])
            dump = self.root / f"dump-{name}"
            subprocess.run(
                ["debugfs", "-R", f"dump /bin/{name} {dump}", str(image)],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(
                dump.read_bytes(), src.read_bytes(), f"packed ELF mismatch for {name}"
            )
            stat = subprocess.run(
                ["debugfs", "-R", f"stat /bin/{name}", str(image)],
                check=True,
                capture_output=True,
                text=True,
            ).stdout
            self.assertRegex(stat, r"Mode:\s+0755\b")
        dump_extra = self.root / "dump-extra"
        subprocess.run(
            ["debugfs", "-R", f"dump /extra/note.txt {dump_extra}", str(image)],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertEqual(dump_extra.read_text(encoding="utf-8"), "sdk-extra\n")
        stat_extra = subprocess.run(
            ["debugfs", "-R", "stat /extra/note.txt", str(image)],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        self.assertRegex(stat_extra, r"Mode:\s+0644\b")

        dup = run_sdk(
            "pack-ext2",
            "--out",
            str(self.root / "dup.ext2"),
            self.apps["rust-hello"]["elf"],
            self.apps["rust-hello"]["elf"],
        )
        self.assertNotEqual(dup.returncode, 0)
        self.assertIn("duplicate destination", dup.stderr)
        escape = run_sdk(
            "pack-ext2",
            "--out",
            str(self.root / "escape.ext2"),
            f"{self.apps['rust-hello']['elf']}=../escape",
        )
        self.assertNotEqual(escape.returncode, 0)
        self.assertIn("invalid destination path", escape.stderr)
        not_elf = run_sdk("pack-ext2", "--out", str(self.root / "no.ext2"), str(extra))
        self.assertNotEqual(not_elf.returncode, 0)
        self.assertIn("not an ELF", not_elf.stderr)

    def test_qemu_run_dry_run_and_fail_before_launch(self) -> None:
        image = self.root / "apps.ext2"
        pack = run_sdk(
            "pack-ext2",
            "--out",
            str(image),
            self.apps["rust-hello"]["elf"],
            self.apps["c-hello"]["elf"],
            self.apps["cpp-hello"]["elf"],
        )
        self.assertEqual(pack.returncode, 0, pack.stderr)
        unique_name = f"dryrun-{os.getpid()}"
        dry = run_sdk(
            "qemu-run",
            "--app",
            self.apps["rust-hello"]["elf"],
            "--image",
            str(image),
            "--name",
            unique_name,
            "--arg=--code",
            "--arg",
            "7",
            "--dry-run",
            "--json",
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        plan = json.loads(dry.stdout)
        self.assertFalse(plan["touches_board"])
        self.assertEqual(plan["mode"], "qemu-system")
        self.assertTrue(plan["image_exists"])
        self.assertEqual(plan["app_path"], f"/rw/bin/{unique_name}")
        self.assertEqual(
            plan["serial_command"], "run /rw/bin/" + unique_name + " --code 7"
        )
        qemu = plan["qemu_cmd"]
        self.assertIn("qemu-system-riscv64", qemu[0])
        self.assertEqual(qemu[qemu.index("-M") + 1], "virt")
        self.assertIn("rv64,zba=true,zbb=true,zbs=true,zicond=true", qemu)
        self.assertEqual(qemu[qemu.index("-kernel") + 1], plan["kernel"])
        self.assertIn(
            "stream,id=net0,server=off",
            plan["qemu_cmd"][plan["qemu_cmd"].index("-netdev") + 1],
        )
        self.assertIn("--no-dhcp", plan["passt_cmd"])
        self.assertIn("-4", plan["passt_cmd"])
        self.assertFalse(
            Path(plan["run_dir"]).exists(), "dry-run must not create a run directory"
        )
        self.assertFalse(
            Path(plan["pagefs"]["cow"]).exists(), "dry-run must not create cow dir"
        )

        # Actual run must fail before starting PageServer/passt when the kernel is missing.
        missing_kernel = self.root / "missing-kernel.elf"
        actual = run_sdk(
            "qemu-run",
            "--app",
            self.apps["rust-hello"]["elf"],
            "--image",
            str(image),
            "--kernel",
            str(missing_kernel),
            "--json",
        )
        self.assertNotEqual(actual.returncode, 0)
        self.assertIn("kernel ELF not found", actual.stderr)
        bad_app = run_sdk(
            "qemu-run",
            "--app",
            str(self.root / "nope.elf"),
            "--image",
            str(image),
            "--dry-run",
        )
        self.assertNotEqual(bad_app.returncode, 0)
        self.assertIn("app not found", bad_app.stderr)

    def test_qemu_run_actual_offline_system_examples_and_smoke(self) -> None:
        kernel = ensure_m2_kernel()
        image = self.root / "qemu-actual.ext2"
        pack = run_sdk(
            "pack-ext2",
            "--out",
            str(image),
            self.apps["rust-hello"]["elf"],
            self.apps["c-hello"]["elf"],
            self.apps["cpp-hello"]["elf"],
        )
        self.assertEqual(pack.returncode, 0, pack.stderr)

        expectations = {
            "rust-hello": "[sdk-rust] PASS",
            "c-hello": "[sdk-c] PASS",
            "cpp-hello": "[sdk-cpp] PASS",
        }
        for name, marker in expectations.items():
            proc = run_sdk(
                "qemu-run",
                "--app",
                self.apps[name]["elf"],
                "--image",
                str(image),
                "--kernel",
                str(kernel),
                "--arg=smoke",
                "--expect",
                marker,
                "--timeout",
                "30",
                "--json",
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"qemu-run failed for {name}\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}",
            )
            result = json.loads(proc.stdout)
            self.assertFalse(result["touches_board"])
            self.assertEqual(result["mode"], "qemu-system")
            self.assertTrue(result["boot_ok"])
            self.assertTrue(result["clean_exit"])
            self.assertTrue(result["clean_shutdown"])
            self.assertEqual(result["exit_code"], 0)
            self.assertEqual(result["expected_exit_code"], 0)
            self.assertIn(marker, result["output"])
            self.assertIn("[shell] pid=", result["output"])
            self.assertIn("exited code=0", result["output"])
            serial_log = Path(result["serial_log"])
            self.assertTrue(serial_log.is_file())
            serial = serial_log.read_text(encoding="utf-8")
            self.assertIn("backend=PageFS", serial)
            self.assertIn(marker, serial)
            self.assertIn("exited code=0", serial)
            self.assertIn("[M1] SHUTDOWN_OK", serial)

        # Non-zero app exit code is checked explicitly and reported verbatim.
        nonzero = run_sdk(
            "qemu-run",
            "--app",
            self.apps["c-hello"]["elf"],
            "--image",
            str(image),
            "--kernel",
            str(kernel),
            "--arg=--code",
            "--arg",
            "7",
            "--expect",
            "[sdk-c] PASS",
            "--expect-exit-code",
            "7",
            "--timeout",
            "30",
            "--json",
        )
        self.assertEqual(nonzero.returncode, 0, nonzero.stderr)
        nonzero_result = json.loads(nonzero.stdout)
        self.assertEqual(nonzero_result["exit_code"], 7)
        self.assertEqual(nonzero_result["expected_exit_code"], 7)
        self.assertIn("exited code=7", nonzero_result["output"])

        # Wrong expected exit code fails clearly and preserves the serial log path.
        wrong_code = run_sdk(
            "qemu-run",
            "--app",
            self.apps["c-hello"]["elf"],
            "--image",
            str(image),
            "--kernel",
            str(kernel),
            "--arg=--code",
            "--arg",
            "7",
            "--expect-exit-code",
            "3",
            "--timeout",
            "30",
        )
        self.assertNotEqual(wrong_code.returncode, 0)
        self.assertIn("app exited code=7, expected 3", wrong_code.stderr)
        self.assertIn("serial_log=", wrong_code.stderr)

        # Missing --image fails before QEMU/PageFS/passt are started.
        missing_image = run_sdk(
            "qemu-run",
            "--app",
            self.apps["c-hello"]["elf"],
            "--kernel",
            str(kernel),
        )
        self.assertNotEqual(missing_image.returncode, 0)
        self.assertIn("requires an existing --image", missing_image.stderr)

        # One-shot smoke builds Rust/C/C++ examples, packs them, and runs all of
        # them plus a non-zero exit-code check in a single offline QEMU session.
        smoke = run_sdk(
            "qemu-run",
            "--smoke",
            "--kernel",
            str(kernel),
            "--timeout",
            "30",
            "--json",
        )
        self.assertEqual(
            smoke.returncode,
            0,
            f"qemu-run --smoke failed\nstdout:\n{smoke.stdout}\nstderr:\n{smoke.stderr}",
        )
        smoke_result = json.loads(smoke.stdout)
        self.assertEqual(smoke_result["mode"], "smoke")
        self.assertFalse(smoke_result["touches_board"])
        self.assertTrue(smoke_result["boot_ok"])
        self.assertTrue(smoke_result["clean_exit"])
        self.assertTrue(smoke_result["clean_shutdown"])
        self.assertEqual(
            [r["label"] for r in smoke_result["results"]],
            ["rust-hello", "c-hello", "cpp-hello", "c-hello-exit-code"],
        )
        self.assertEqual(
            [r["exit_code"] for r in smoke_result["results"]], [0, 0, 0, 7]
        )
        self.assertTrue(all(r["pass"] for r in smoke_result["results"]))
        self.assertTrue(Path(smoke_result["serial_log"]).is_file())
        self.assertTrue(Path(smoke_result["image"]).is_file())
        for app_name in ("rust-hello", "c-hello", "cpp-hello"):
            self.assertIn(app_name, smoke_result["apps"])
            self.assertTrue(Path(smoke_result["apps"][app_name]["elf"]).is_file())

        # Smoke dry-run plans everything without creating run/cow directories or processes.
        smoke_dry = run_sdk(
            "qemu-run",
            "--smoke",
            "--kernel",
            str(kernel),
            "--dry-run",
            "--json",
        )
        self.assertEqual(smoke_dry.returncode, 0, smoke_dry.stderr)
        smoke_plan = json.loads(smoke_dry.stdout)
        self.assertEqual(smoke_plan["mode"], "smoke")
        self.assertFalse(smoke_plan["touches_board"])
        self.assertTrue(smoke_plan["dry_run"])
        self.assertFalse(smoke_plan["executed"])
        self.assertEqual(len(smoke_plan["serial_commands"]), 4)
        self.assertFalse(Path(smoke_plan["run_dir"]).exists())
        self.assertFalse(Path(smoke_plan["pagefs"]["cow"]).exists())

        combo = run_sdk(
            "qemu-run",
            "--smoke",
            "--app",
            self.apps["c-hello"]["elf"],
            "--dry-run",
        )
        self.assertNotEqual(combo.returncode, 0)
        self.assertIn("cannot be combined", combo.stderr)

    def test_board_run_requires_explicit_opt_in_and_dry_run_never_touches_board(
        self,
    ) -> None:
        app = self.apps["c-hello"]["elf"]
        image = self.root / "board-args.ext2"
        pack = run_sdk("pack-ext2", "--out", str(image), app)
        self.assertEqual(pack.returncode, 0, pack.stderr)

        # No opt-in at all: refused before any plan/device work.
        refused = run_sdk("board-run", "--app", app, "--image", str(image))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("refusing to access the board", refused.stderr)
        self.assertIn("FFFF_SDK_BOARD_OPT_IN=1", refused.stderr)
        self.assertIn("--allow-board", refused.stderr)

        # Flag alone without env token is still refused.
        flag_only = run_sdk(
            "board-run", "--app", app, "--image", str(image), "--allow-board"
        )
        self.assertEqual(flag_only.returncode, 2)
        self.assertIn("refusing to access the board", flag_only.stderr)

        # Env alone without flag is still refused.
        env_only = run_sdk(
            "board-run",
            "--app",
            app,
            "--image",
            str(image),
            env={"FFFF_SDK_BOARD_OPT_IN": "1"},
        )
        self.assertEqual(env_only.returncode, 2)
        self.assertIn("refusing to access the board", env_only.stderr)

        # Dry-run works with no opt-in and reports no board access.
        dry = run_sdk(
            "board-run",
            "--app",
            app,
            "--image",
            str(image),
            "--dry-run",
            "--json",
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        plan = json.loads(dry.stdout)
        self.assertFalse(plan["touches_board"])
        self.assertTrue(plan["dry_run"])
        self.assertFalse(plan["executed"])
        self.assertEqual(plan["mode"], "board-plan")
        self.assertEqual(plan["serial_command"], "run /rw/bin/c-hello")

        # Both opt-ins only produce a guarded plan; live device access stays disabled.
        opted = run_sdk(
            "board-run",
            "--app",
            app,
            "--image",
            str(image),
            "--allow-board",
            "--json",
            env={"FFFF_SDK_BOARD_OPT_IN": "1"},
        )
        self.assertEqual(opted.returncode, 4, opted.stderr)
        opted_plan = json.loads(opted.stdout)
        self.assertFalse(opted_plan["touches_board"])
        self.assertFalse(opted_plan["executed"])
        self.assertIn("no UART/JTAG/Flash", opted_plan["note"])


if __name__ == "__main__":
    unittest.main()
