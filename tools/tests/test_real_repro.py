"""Host-side tests for the real-kernel reproducibility acceptance script."""

from __future__ import annotations

import contextlib
import copy
import io
import os
import tempfile
import unittest
from pathlib import Path

from tools.build_bootinfo import BootInfoError, build_bootinfo
from tools.build_ffsp import FfspError, ieee_crc32
from tools.reproducible_flash import (
    build_firmware,
    load_spec,
    make_os_fixture,
    sha256_bytes,
    verify_firmware_image,
)
from tools.test_real_repro import (
    DEFAULT_ALT_BUILD_ID,
    DEFAULT_BUILD_ID,
    RealReproError,
    build_alt_ffsp,
    expect_rejected,
    kernel_marker,
    pack_ffsp_twice,
    run_tamper_checks,
    validate_build_ids,
    verify_build_sequence,
)
from tools.test_real_repro import main as real_main

REPO = Path(__file__).resolve().parents[2]
SPEC_PATH = REPO / "config/minisys.yaml"
EXPECTED_BOOTINFO_SHA256 = (
    "809b165094237f39c85713c0034640cecf3e23279353bb91658fceee49cc8397"
)


def fake_build(
    build_id: str,
    *,
    clean: bool,
    payload: bytes,
    elf_payload: bytes | None = None,
    recompiled: bool = True,
    user_sha: str = "user-ok",
) -> dict:
    elf = elf_payload if elf_payload is not None else b"ELF" + payload
    return {
        "build_id": build_id,
        "clean": clean,
        "elf_bytes": len(elf),
        "bin_bytes": len(payload),
        "elf_sha256": sha256_bytes(elf),
        "bin_sha256": sha256_bytes(payload),
        "recompiled": recompiled,
        "marker_present": kernel_marker(build_id) in payload,
        "user_elfs": {"hello": {"sha256": user_sha}},
        "_elf": elf,
        "_bin": payload,
    }


def valid_build_sequence() -> dict:
    bin_a = b"\x11" * 32 + kernel_marker(DEFAULT_BUILD_ID) + b"\xaa" * 32
    bin_b = b"\x22" * 32 + kernel_marker(DEFAULT_ALT_BUILD_ID) + b"\xbb" * 32
    elf_a = b"ELF" + bin_a
    elf_b = b"ELF" + bin_b
    return {
        "clean_a1": fake_build(
            DEFAULT_BUILD_ID, clean=True, payload=bin_a, elf_payload=elf_a
        ),
        "clean_a2": fake_build(
            DEFAULT_BUILD_ID, clean=True, payload=bin_a, elf_payload=elf_a
        ),
        "switch_b": fake_build(
            DEFAULT_ALT_BUILD_ID, clean=False, payload=bin_b, elf_payload=elf_b
        ),
        "back_a": fake_build(
            DEFAULT_BUILD_ID, clean=False, payload=bin_a, elf_payload=elf_a
        ),
    }


class TestRealBuildSequence(unittest.TestCase):
    def test_positive_sequence_checks_pass(self) -> None:
        checks = verify_build_sequence(
            valid_build_sequence(), DEFAULT_BUILD_ID, DEFAULT_ALT_BUILD_ID
        )
        self.assertTrue(checks)
        self.assertTrue(all(v == "PASS" for v in checks.values()))
        self.assertIn("build_id_switch_recompiled", checks)
        self.assertIn("user_elf_repeat", checks)

    def test_negative_build_sequence_failures(self) -> None:
        def mutate(fn):
            builds = copy.deepcopy(valid_build_sequence())
            fn(builds)
            return builds

        cases = {
            "clean bin differs": lambda b: b["clean_a2"].update(
                _bin=b["clean_a2"]["_bin"] + b"x",
                bin_sha256=sha256_bytes(b["clean_a2"]["_bin"] + b"x"),
            ),
            "clean elf differs": lambda b: b["clean_a2"].update(
                _elf=b["clean_a2"]["_elf"] + b"x",
                elf_sha256=sha256_bytes(b["clean_a2"]["_elf"] + b"x"),
            ),
            "switch did not recompile": lambda b: b["switch_b"].update(
                recompiled=False
            ),
            "switch did not change bin": lambda b: b["switch_b"].update(
                _bin=b["clean_a1"]["_bin"],
                bin_sha256=b["clean_a1"]["bin_sha256"],
            ),
            "alt marker missing": lambda b: b["switch_b"].update(
                _bin=b["switch_b"]["_bin"].replace(
                    kernel_marker(DEFAULT_ALT_BUILD_ID), b"X" * 32
                ),
            ),
            "back did not restore": lambda b: b["back_a"].update(
                _bin=b["back_a"]["_bin"] + b"y",
                bin_sha256=sha256_bytes(b["back_a"]["_bin"] + b"y"),
            ),
            "user elf changed": lambda b: b["switch_b"]["user_elfs"]["hello"].update(
                sha256="other"
            ),
            "missing key": lambda b: b.pop("back_a"),
            "hash metadata mismatch": lambda b: b["clean_a1"].update(
                bin_sha256="0" * 64
            ),
        }
        for label, fn in cases.items():
            with self.subTest(label=label):
                with self.assertRaises(RealReproError):
                    verify_build_sequence(
                        mutate(fn), DEFAULT_BUILD_ID, DEFAULT_ALT_BUILD_ID
                    )

    def test_build_id_validation_and_cli_rejects_equal_ids(self) -> None:
        validate_build_ids("fixed00000000", "fixed00000001")
        for a, b in [("", "x"), ("x", ""), ("x\n", "y"), ("x", "x"), ("x\ry", "z")]:
            with self.subTest(a=a, b=b):
                with self.assertRaises(ValueError):
                    validate_build_ids(a, b)

        stdout = io.StringIO()
        stderr = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            rc = real_main(
                ["--build-id", DEFAULT_BUILD_ID, "--alt-build-id", DEFAULT_BUILD_ID]
            )
        self.assertEqual(rc, 1)
        self.assertIn("ERROR:", stderr.getvalue())


class TestRealFfspPackagingAndTamper(unittest.TestCase):
    def test_pack_ffsp_twice_cli_reproducible(self) -> None:
        os_image = make_os_fixture("real-like-unit", size=300_000)
        with tempfile.TemporaryDirectory() as td:
            t = Path(td)
            os_path = t / "os.bin"
            os_path.write_bytes(os_image)
            result = pack_ffsp_twice(
                REPO,
                SPEC_PATH,
                os_path,
                t / "bootinfo.bin",
                t / "ffsp.a.bin",
                t / "ffsp.b.bin",
                env=os.environ.copy(),
                build_id=DEFAULT_BUILD_ID,
            )
            a = (t / "ffsp.a.bin").read_bytes()
            b = (t / "ffsp.b.bin").read_bytes()
            self.assertEqual(a, b)
            self.assertEqual(result["_image"], a)
            self.assertEqual(result["sha256"], sha256_bytes(a))
            self.assertEqual(result["repeat"], "2/2")
            self.assertEqual(result["verify_cli"], "PASS")
            self.assertEqual(result["os"]["sha256"], sha256_bytes(os_image))
            self.assertEqual(result["bootinfo"]["sha256"], EXPECTED_BOOTINFO_SHA256)
            entries = result["entries"]
            self.assertEqual([e["name"] for e in entries], ["ffff_os", "bootinfo"])
            self.assertEqual(entries[0]["length"], len(os_image))
            self.assertEqual(entries[0]["crc32"], ieee_crc32(os_image))
            self.assertEqual(entries[1]["ddr_addr"], 0x801F_F000)
            self.assertEqual(entries[1]["crc32"], 0xE432_1862)

    def test_tamper_and_mismatch_cases_rejected(self) -> None:
        spec = load_spec(SPEC_PATH)
        bootinfo = build_bootinfo(spec)
        os_image = make_os_fixture("tamper-unit", size=0x4000)
        image = build_firmware(spec, bootinfo, os_image).image
        results = run_tamper_checks(SPEC_PATH, image, bootinfo, os_image)
        expected = {
            "payload_bitflip",
            "truncated_image",
            "header_crc",
            "embedded_bootinfo_magic",
            "embedded_os_payload",
            "expected_os_mismatch",
            "expected_bootinfo_mismatch",
            "bootinfo_input_magic",
        }
        self.assertEqual(set(results), expected)
        for label, detail in results.items():
            with self.subTest(label=label):
                self.assertTrue(detail.startswith("rejected"), detail)

        # A corrupted image must not be accepted as the "valid" input to tamper checks.
        with self.assertRaises(ValueError):
            run_tamper_checks(SPEC_PATH, image[:-1], bootinfo, os_image)

    def test_alt_build_ffsp_differs_and_mismatch_rejected(self) -> None:
        spec = load_spec(SPEC_PATH)
        bootinfo = build_bootinfo(spec)
        os_a = make_os_fixture("alt-a", size=0x4000)
        os_b = make_os_fixture("alt-b", size=0x4000)
        img_a = build_firmware(spec, bootinfo, os_a).image
        img_b = build_alt_ffsp(SPEC_PATH, bootinfo, os_b)
        self.assertNotEqual(sha256_bytes(img_a), sha256_bytes(img_b))
        verify_firmware_image(img_b, spec, bootinfo, os_b)
        detail = expect_rejected(
            "alt_vs_fixed",
            lambda: verify_firmware_image(img_a, spec, bootinfo, os_b),
            FfspError,
        )
        self.assertTrue(detail.startswith("rejected (FfspError:"))

    def test_expect_rejected_failure_paths(self) -> None:
        detail = expect_rejected(
            "boom", lambda: (_ for _ in ()).throw(FfspError("bad image")), FfspError
        )
        self.assertEqual(detail, "rejected (FfspError: bad image)")
        with self.assertRaises(RealReproError):
            expect_rejected("accepted", lambda: None, FfspError)
        with self.assertRaises(RealReproError):
            expect_rejected(
                "wrong type",
                lambda: (_ for _ in ()).throw(BootInfoError("boot")),
                FfspError,
            )

    def test_marker_helper_requires_exact_build_id(self) -> None:
        self.assertIn(
            kernel_marker("fixed00000000"),
            b"prefix [M1] build: id=fixed00000000 suffix",
        )
        self.assertNotIn(
            kernel_marker("fixed00000000"),
            b"prefix [M1] build: id=fixed00000001 suffix",
        )


if __name__ == "__main__":
    unittest.main()
