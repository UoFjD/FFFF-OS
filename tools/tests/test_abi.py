"""Offline unit tests for the single-source ABI description and generator (Wave 1 D)."""

from __future__ import annotations

import copy
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))

from tools import abi_gen


def load_fresh_abi():
    abi, sha = abi_gen.load_abi(abi_gen.DEFAULT_ABI)
    errors = abi_gen.validate_model(abi)
    if errors:
        raise AssertionError(f"checked-in ABI source invalid: {errors}")
    return abi, sha


class TestAbiSourceAndGenerator(unittest.TestCase):
    def test_model_valid_and_source_drift_free(self) -> None:
        abi, _ = load_fresh_abi()
        self.assertEqual(abi_gen.validate_model(abi), [])
        self.assertEqual(abi_gen.check_source_drift(abi, REPO), [])

    def test_generation_is_deterministic_and_drift_checked_cli(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out1 = Path(td) / "out1"
            out2 = Path(td) / "out2"
            cmd = [
                sys.executable,
                "-B",
                str(REPO / "tools/abi_gen.py"),
                "--out",
            ]
            r1 = subprocess.run(
                cmd + [str(out1)], cwd=str(REPO), capture_output=True, text=True
            )
            self.assertEqual(r1.returncode, 0, r1.stderr)
            r2 = subprocess.run(
                cmd + [str(out2)], cwd=str(REPO), capture_output=True, text=True
            )
            self.assertEqual(r2.returncode, 0, r2.stderr)
            files = sorted(p.name for p in out1.iterdir())
            self.assertEqual(files, sorted(abi_gen.ARTIFACT_NAMES))
            for name in abi_gen.ARTIFACT_NAMES:
                b1 = (out1 / name).read_bytes()
                b2 = (out2 / name).read_bytes()
                self.assertEqual(b1, b2, f"{name} is not deterministic")
                self.assertNotEqual(b1, b"")

            check = [
                sys.executable,
                "-B",
                str(REPO / "tools/abi_gen.py"),
                "--check",
                "--out",
                str(out1),
            ]
            ok = subprocess.run(check, cwd=str(REPO), capture_output=True, text=True)
            self.assertEqual(ok.returncode, 0, ok.stderr)

            (out1 / "ffff_abi.h").write_text("/* tampered */\n", encoding="utf-8")
            failed = subprocess.run(
                check, cwd=str(REPO), capture_output=True, text=True
            )
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("drift", failed.stderr.lower())

            source_ok = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(REPO / "tools/abi_gen.py"),
                    "--check-source",
                ],
                cwd=str(REPO),
                capture_output=True,
                text=True,
            )
            self.assertEqual(source_ok.returncode, 0, source_ok.stderr)

    def test_generated_rust_and_c_header_compile(self) -> None:
        abi, sha = load_fresh_abi()
        artifacts = abi_gen.generate_artifacts(abi, sha)
        self.assertIn("pub const SYS_EXIT: usize = 1;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const EFAULT: i32 = 14;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const PROT_WRITE: u32 = 2;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const CAP_FS_READ: u64 = 1 << 0;", artifacts["ffff_abi.rs"])
        self.assertIn("pub struct VmMapFileReq", artifacts["ffff_abi.rs"])
        abi_v = abi["abi_version"]
        self.assertIn("pub const EAGAIN: isize = -11;", artifacts["ffff_abi_user.rs"])
        self.assertIn(
            "pub type ClockInfo = ClockInfoAbi;", artifacts["ffff_abi_user.rs"]
        )
        self.assertIn("#define SYS_EXIT 1u", artifacts["ffff_abi.h"])
        self.assertIn(f"#define FFFF_ABI_VERSION {abi_v}u", artifacts["ffff_abi.h"])
        self.assertIn("typedef struct DirEntryAbi", artifacts["ffff_abi.h"])
        self.assertIn(
            f"pub const ABI_VERSION: u32 = {abi_v};", artifacts["ffff_abi.rs"]
        )
        self.assertIn("pub const SYS_STATX: usize = 79;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const SYS_FSTATX: usize = 90;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const SYS_CAP_GET: usize = 91;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const SYS_CAP_SET: usize = 92;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const STATX_VERSION: u32 = 1;", artifacts["ffff_abi.rs"])
        self.assertIn("pub const CAP_ALL: u64 = 255;", artifacts["ffff_abi.rs"])
        self.assertIn("pub struct FileStatEx", artifacts["ffff_abi.rs"])
        self.assertIn(
            "assert!(core::mem::size_of::<FileStatEx>() == 80);",
            artifacts["ffff_abi.rs"],
        )
        self.assertIn("pub struct FileStatEx", artifacts["ffff_abi_user.rs"])
        self.assertIn("typedef struct FileStatEx", artifacts["ffff_abi.h"])

        rustc = (
            path
            if (path := shutil.which("rustc"))
            else (
                str(REPO / "toolchains/rust/bin/rustc")
                if (REPO / "toolchains/rust/bin/rustc").is_file()
                else None
            )
        )
        self.assertIsNotNone(rustc, "rustc not found on PATH or repository toolchain")
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            for name, text in artifacts.items():
                (tmp / name).write_text(text, encoding="utf-8")
            for stem in ("ffff_abi.rs", "ffff_abi_user.rs"):
                wrapper = tmp / f"check_{stem}"
                wrapper.write_text(
                    f'#![allow(dead_code)]\ninclude!("{stem}");\n',
                    encoding="utf-8",
                )
                out = tmp / f"lib_{stem}.rlib"
                proc = subprocess.run(
                    [
                        str(rustc),
                        "--edition=2021",
                        "--crate-type=lib",
                        str(wrapper),
                        "-o",
                        str(out),
                    ],
                    cwd=str(tmp),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)

            cc = shutil.which("cc")
            if cc:
                check_c = tmp / "check.c"
                check_c.write_text(
                    '#include "ffff_abi.h"\n'
                    "int main(void) {\n"
                    "    VmMapFileReq req = {0};\n"
                    "    DirEntry ent = {0};\n"
                    "    FileStatEx ex = {0};\n"
                    "    return (int)(sizeof(req) + sizeof(ent) + sizeof(ex) + (int)SYS_OPEN);\n"
                    "}\n",
                    encoding="utf-8",
                )
                proc = subprocess.run(
                    [cc, "-std=c11", "-fsyntax-only", "-I", str(tmp), str(check_c)],
                    cwd=str(tmp),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_abi_mutation_is_detected_in_generated_artifacts(self) -> None:
        abi, _ = load_fresh_abi()
        cases = []
        bad = copy.deepcopy(abi)
        next(e for e in bad["syscalls"] if e["name"] == "SYS_EXIT")["number"] = 9
        cases.append(("SYS_EXIT", bad))

        bad = copy.deepcopy(abi)
        next(s for s in bad["structs"] if s["name"] == "VmMapFileReq")["fields"][0][
            "type"
        ] = "u32"
        cases.append(("VmMapFileReq", bad))

        bad = copy.deepcopy(abi)
        next(e for e in bad["errors"] if e["name"] == "EFAULT")["code"] = 99
        cases.append(("EFAULT", bad))

        bad = copy.deepcopy(abi)
        next(e for e in bad["flags"]["prot"] if e["name"] == "PROT_WRITE")["value"] = 4
        cases.append(("PROT_WRITE", bad))

        _abi, _sha = load_fresh_abi()
        artifacts = abi_gen.generate_artifacts(abi, _sha)
        for label, mutated in cases:
            errors = abi_gen.validate_model(mutated)
            self.assertEqual(errors, [], f"mutated model invalid for {label}: {errors}")
            mut_art = abi_gen.generate_artifacts(mutated, _sha)
            self.assertNotEqual(
                mut_art["ffff_abi.rs"],
                artifacts["ffff_abi.rs"],
                f"generated kernel artifact unchanged after mutating {label}",
            )
            self.assertNotEqual(
                mut_art["ffff_abi_user.rs"],
                artifacts["ffff_abi_user.rs"],
                f"generated user artifact unchanged after mutating {label}",
            )

    def test_model_validation_rejects_bad_descriptions(self) -> None:
        abi, _ = load_fresh_abi()
        expectations = []

        bad = copy.deepcopy(abi)
        next(s for s in bad["syscalls"] if s["name"] == "SYS_YIELD")["number"] = 1
        expectations.append(("duplicate syscall number", bad))

        bad = copy.deepcopy(abi)
        bad["syscalls"].append(dict(bad["syscalls"][0]))
        expectations.append(("duplicate name", bad))

        bad = copy.deepcopy(abi)
        bad["syscalls"][0]["group"] = "bogus"
        expectations.append(("invalid group", bad))

        bad = copy.deepcopy(abi)
        bad["errors"].append({"name": "EBOGUS", "code": bad["errors"][0]["code"]})
        expectations.append(("duplicate error code", bad))

        bad = copy.deepcopy(abi)
        bad["capabilities"][1]["bit"] = bad["capabilities"][0]["bit"]
        expectations.append(("duplicate capability bit", bad))

        bad = copy.deepcopy(abi)
        bad["structs"][0]["size"] += 8
        expectations.append(("declared size", bad))

        bad = copy.deepcopy(abi)
        bad["structs"][0]["fields"][0]["type"] = "u24"
        expectations.append(("unsupported ABI field type", bad))

        bad = copy.deepcopy(abi)
        bad["flags"]["prot"][0]["name"] = bad["flags"]["open"][0]["name"]
        expectations.append(("duplicate name", bad))

        for needle, mutated in expectations:
            errors = abi_gen.validate_model(mutated)
            self.assertTrue(errors, "mutated model unexpectedly validated")
            self.assertTrue(
                any(needle in err for err in errors),
                f"expected validation error mentioning {needle!r}, got {errors}",
            )

    def _copy_sources(self, dest: Path) -> None:
        for rel in (
            "os/src/syscall.rs",
            "os/src/errno.rs",
            "os/src/fs/mod.rs",
            "os/build.rs",
            "user/libffff.rs",
            "tools/userland-sdk/rust/libffff.rs",
        ):
            target = dest / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(REPO / rel, target)

    def test_mutated_source_files_are_detected(self) -> None:
        abi, _ = load_fresh_abi()
        cases = [
            (
                "os/src/errno.rs",
                'include!(concat!(env!("OUT_DIR"), "/ffff_abi.rs"));',
                "// include removed",
                "missing generated ABI include",
            ),
            (
                "os/src/errno.rs",
                "#![allow(dead_code)]",
                "#![allow(dead_code)]\npub const EFAULT: i32 = 14;",
                "hand-written ABI constant EFAULT",
            ),
            (
                "os/build.rs",
                'let script = repo.join("tools/abi_gen.py");',
                'let script = repo.join("tools/ABI_GEN_REMOVED.py");',
                "must invoke tools/abi_gen.py",
            ),
            (
                "os/src/syscall.rs",
                "use crate::errno::*;",
                "// generated import removed",
                "must import generated ABI",
            ),
            (
                "os/src/syscall.rs",
                'pub(crate) const FRAME_MAGIC: u64 = 0x4646_5349_4746_5241; // "FFSIGFRA"',
                'pub(crate) const FRAME_MAGIC: u64 = 0x4646_5349_4746_5241; // "FFSIGFRA"\n'
                "pub const SYS_OPEN: usize = 48;",
                "hand-written ABI constant SYS_OPEN",
            ),
            (
                "os/src/fs/mod.rs",
                "pub use crate::errno::FileStat;",
                "// FileStat re-export removed",
                "must re-export FileStat",
            ),
            (
                "os/src/fs/mod.rs",
                "O_CREAT, O_EXCL, O_NONBLOCK, O_RDONLY, O_RDWR, O_TRUNC,",
                "O_EXCL, O_NONBLOCK, O_RDONLY, O_RDWR, O_TRUNC,",
                "missing generated re-export O_CREAT",
            ),
            (
                "os/src/fs/mod.rs",
                "pub mod open_flags {\n",
                "pub mod open_flags {\n    pub const O_CREAT: u32 = 16;\n",
                "hand-written constant O_CREAT",
            ),
            (
                "user/libffff.rs",
                'include!(concat!(env!("FFFF_ABI_DIR"), "/ffff_abi_user.rs"));',
                "// user include removed",
                "missing generated user ABI include",
            ),
            (
                "user/libffff.rs",
                "pub fn exit(code: i32) -> ! {",
                "pub const SYS_OPEN: usize = 48;\npub fn exit(code: i32) -> ! {",
                "hand-written ABI constant SYS_OPEN",
            ),
            (
                "user/libffff.rs",
                "pub fn exit(code: i32) -> ! {",
                "#[repr(C)]\npub struct DirEntry { pub size: u64 }\n"
                "pub fn exit(code: i32) -> ! {",
                "hand-written ABI struct DirEntry",
            ),
        ]
        for rel, old, new, needle in cases:
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                self._copy_sources(root)
                target = root / rel
                text = target.read_text(encoding="utf-8")
                self.assertEqual(text.count(old), 1, f"{old!r} not unique in {rel}")
                target.write_text(text.replace(old, new), encoding="utf-8")
                errors = abi_gen.check_source_drift(abi, root)
                self.assertTrue(
                    any(needle in err for err in errors),
                    f"expected drift for {needle} after mutating {rel}, got {errors}",
                )

    def test_cli_fails_on_mutated_abi_against_existing_artifacts(self) -> None:
        abi, _ = load_fresh_abi()
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td) / "out"
            gen = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(REPO / "tools/abi_gen.py"),
                    "--out",
                    str(out_dir),
                ],
                cwd=str(REPO),
                capture_output=True,
                text=True,
            )
            self.assertEqual(gen.returncode, 0, gen.stderr)
            abi["syscalls"][0]["number"] = 9
            mutated = Path(td) / "bad_abi.json"
            mutated.write_text(json.dumps(abi), encoding="utf-8")
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(REPO / "tools/abi_gen.py"),
                    "--abi",
                    str(mutated),
                    "--check",
                    "--out",
                    str(out_dir),
                ],
                cwd=str(REPO),
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("drift", proc.stderr.lower())

    def test_kernel_and_user_sources_consume_generated_artifacts(self) -> None:
        abi, sha = load_fresh_abi()
        artifacts = abi_gen.generate_artifacts(abi, sha)
        rustc = (
            str(REPO / "toolchains/rust/bin/rustc")
            if (REPO / "toolchains/rust/bin/rustc").is_file()
            else shutil.which("rustc")
        )
        self.assertIsNotNone(rustc, "rustc not found")
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            for name, text in artifacts.items():
                (tmp / name).write_text(text, encoding="utf-8")
            # 1. os/src/errno.rs really includes OUT_DIR/ffff_abi.rs.
            wrapper = tmp / "check_kernel_abi.rs"
            wrapper.write_text(
                "#![allow(dead_code)]\n"
                f'#[path = "{REPO / "os/src/errno.rs"}"]\n'
                "mod errno;\n"
                "pub fn check() -> usize {\n"
                "    let mut ex = errno::FileStatEx {\n"
                "        version: errno::STATX_VERSION, kind: 0, _pad0: [0; 3], mode: 0,\n"
                "        _pad1: 0, file_id: 0, size: 0, blocks: 0, mtime: 0, ctime: 0,\n"
                "        atime: 0, uid: 0, gid: 0, links: 0, raw_mode: 0,\n"
                "    };\n"
                "    ex.version = errno::STATX_VERSION;\n"
                "    core::mem::size_of_val(&ex)\n"
                "        + errno::SYS_EXIT + errno::SYS_STATX + errno::SYS_FSTATX\n"
                "        + errno::SYS_CAP_GET + errno::SYS_CAP_SET\n"
                "        + errno::CAP_ALL as usize + errno::EIO as usize\n"
                "}\n",
                encoding="utf-8",
            )
            env = os.environ.copy()
            env["OUT_DIR"] = str(tmp)
            proc = subprocess.run(
                [
                    rustc,
                    "--edition=2021",
                    "--crate-type=lib",
                    str(wrapper),
                    "-o",
                    str(tmp / "libkernel_abi.rlib"),
                ],
                cwd=str(tmp),
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            # 2. user/libffff.rs really includes FFFF_ABI_DIR/ffff_abi_user.rs and compiles.
            env_user = os.environ.copy()
            env_user["FFFF_ABI_DIR"] = str(tmp)
            proc = subprocess.run(
                [
                    rustc,
                    "--edition=2021",
                    "--crate-name=libffff",
                    "--crate-type=rlib",
                    "--target=riscv64gc-unknown-none-elf",
                    "-C",
                    "opt-level=1",
                    "-C",
                    "target-feature=+zba,+zbb,+zbs,+zicond",
                    "-C",
                    "panic=abort",
                    str(REPO / "user/libffff.rs"),
                    "-o",
                    str(tmp / "liblibffff.rlib"),
                ],
                cwd=str(REPO),
                env=env_user,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_host_userptr_tests_pass(self) -> None:
        runner = REPO / "tools/host_tests/os-abi/run.py"
        proc = subprocess.run(
            [sys.executable, "-B", str(runner)],
            cwd=str(REPO),
            capture_output=True,
            text=True,
            timeout=180,
        )
        self.assertEqual(
            proc.returncode,
            0,
            f"host UserPtr tests failed\n--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}",
        )
        self.assertIn("test result: ok", proc.stderr + proc.stdout)


if __name__ == "__main__":
    unittest.main()
