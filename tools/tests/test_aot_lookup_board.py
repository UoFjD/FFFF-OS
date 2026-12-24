"""Offline checks for the hardware-only AOT lookup board image and runner options."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from tools import aot_lookup_board, ext2_image, m2_board

ROOT = Path(__file__).resolve().parents[2]


class TestAotLookupBoard(unittest.TestCase):
    def test_parser_dry_run_plan_and_guard(self) -> None:
        parser = m2_board.build_parser()
        args = parser.parse_args(["--aot-lookup"])
        self.assertEqual(m2_board.mode_from_args(args), "aot-lookup")
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                parser.parse_args(["--serve-small", "--aot-lookup"])
            with self.assertRaises(SystemExit):
                parser.parse_args(["--aot-version", "--aot-lookup"])
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            lookup_image = root / aot_lookup_board.LOOKUP_EXT2
            with self.assertRaises(RuntimeError) as ctx:
                m2_board.resolve_base_image("aot-lookup", root)
            self.assertIn("factorio-m3-lookup.ext2", str(ctx.exception))
            lookup_image.parent.mkdir(parents=True, exist_ok=True)
            lookup_image.write_bytes(b"lookup")
            self.assertEqual(
                m2_board.resolve_base_image("aot-lookup", root), lookup_image
            )

        env = os.environ.copy()
        env.pop(aot_lookup_board.LOOKUP_OPT_IN_ENV, None)
        invalid = subprocess.run(
            [sys.executable, "-B", "tools/m2_board.py", "--lookup-benchmark"],
            cwd=ROOT,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(invalid.returncode, 2)
        self.assertIn("require --aot-lookup", invalid.stderr)
        proc = subprocess.run(
            [
                sys.executable,
                "-B",
                "tools/m2_board.py",
                "--aot-lookup",
                "--dry-run",
                "--json",
            ],
            cwd=ROOT,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        plan = json.loads(proc.stdout)
        self.assertEqual(plan["mode"], "aot-lookup")
        self.assertTrue(plan["hardware_only"])
        self.assertFalse(plan["uses_qemu"])
        self.assertTrue(plan["image"].endswith("build/m3/factorio-m3-lookup.ext2"))
        self.assertTrue(
            plan["bitstream"]["path"].endswith(
                "assets/board/minisys_board_top_aotlookup.bit"
            )
        )
        self.assertTrue(
            plan["ltx"]["path"].endswith(
                "assets/board/minisys_board_top_aotlookup.ltx"
            )
        )
        commands = [item["command"] for item in plan["serial_commands"]]
        self.assertIn("run /rw/bin/aot_runner --version", commands)
        self.assertIn(
            "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-lookup /rw/spec/input/test.txt",
            commands,
        )
        self.assertIn(
            "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-baseline /rw/spec/input/test.txt",
            commands,
        )
        self.assertTrue(all("deepsjeng_r.aot" not in cmd for cmd in commands))
        self.assertNotIn("qemu-riscv64", " ".join(commands).lower())

        extended = aot_lookup_board.build_lookup_plan(
            ROOT, benchmark=True, benchmark_ticks=100, unaligned=True
        )
        by_label = {item["label"]: item for item in extended["serial_commands"]}
        self.assertEqual(by_label["factorio-benchmark"]["expect_checksum"], "4015238786")
        self.assertIn(
            "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-lookup-unaligned /rw/spec/input/test.txt",
            [item["command"] for item in extended["serial_commands"]],
        )
        self.assertIn(
            "run /rw/bin/aot_runner --aot-dir /rw/spec/aot-baseline-unaligned /rw/spec/input/test.txt",
            [item["command"] for item in extended["serial_commands"]],
        )
        self.assertTrue(
            any("qemu" in item.lower() for item in extended["forbidden"])
        )
        self.assertTrue(
            any("Flash" in item for item in extended["forbidden"])
        )

        with self.assertRaises(RuntimeError) as ctx:
            aot_lookup_board.require_lookup_opt_in({})
        self.assertIn("FFFF_BOARD_LOOKUP_OPT_IN=1", str(ctx.exception))
        aot_lookup_board.require_lookup_opt_in({aot_lookup_board.LOOKUP_OPT_IN_ENV: "1"})
        refused = subprocess.run(
            [sys.executable, "-B", "tools/m2_board.py", "--aot-lookup"],
            cwd=ROOT,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(refused.returncode, 2)
        self.assertIn("refusing hardware access", refused.stderr)

    def test_spec_items_stage_aot_dirs_input_and_expected(self) -> None:
        items, metadata = aot_lookup_board.spec_items(ROOT)
        by_path = {item.rel_path: item for item in items}
        for set_name, set_spec in aot_lookup_board.spec_aot_sets.SETS.items():
            guest_dir = aot_lookup_board._ext2_guest_path(set_spec["guest_dir"])
            for name in aot_lookup_board.spec_aot_sets.AOT_FILES:
                guest = f"{guest_dir}/{name}"
                self.assertIn(guest, by_path)
                self.assertEqual(by_path[guest].kind, ext2_image.KIND_FILE)
                self.assertIn(guest, metadata)
                data = by_path[guest].data
                self.assertEqual(
                    metadata[guest]["sha256"], hashlib.sha256(data).hexdigest()
                )
        required = {
            "bin/deepsjeng_r": "assets/spec2017/bin/deepsjeng_r.native.rv64",
            "spec/input/test.txt": "assets/spec2017/data/test/input/test.txt",
            "spec/output/test.out": "assets/spec2017/data/test/output/test.out",
        }
        for guest, source in required.items():
            self.assertIn(guest, by_path)
            self.assertEqual(by_path[guest].kind, ext2_image.KIND_FILE)
            data = by_path[guest].data
            self.assertEqual(data, (ROOT / source).read_bytes())
            self.assertEqual(
                metadata[guest]["sha256"], hashlib.sha256(data).hexdigest()
            )
        self.assertFalse(any("deepsjeng_r.aot.lookup" in p for p in by_path))
        self.assertFalse(any("deepsjeng_r.aot.unaligned.lookup" in p for p in by_path))
        self.assertEqual(
            len(by_path["spec/aot-lookup/pie-code.bin"].data), 255716
        )
        self.assertEqual(
            len(by_path["spec/aot-baseline/pie-code.bin"].data), 254320
        )

    def test_lookup_image_builder_stamp_and_debugfs_stat(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            runner = root / "runner.elf"
            runner.write_bytes(b"RUNNER")
            aot_dir = root / "aot"
            aot_dir.mkdir()
            for name in aot_lookup_board.m3_gate.M3_AOT_FILES:
                (aot_dir / name).write_bytes(name.encode())
            fake_spec = [
                ext2_image.PackItem(
                    "spec/aot-lookup/pie-metadata.bin",
                    ext2_image.KIND_FILE,
                    0o755,
                    b"LOOKUP",
                ),
                ext2_image.PackItem(
                    "spec/input/test.txt", ext2_image.KIND_FILE, 0o644, b"input\n"
                ),
            ]
            fake_meta = {
                "spec/aot-lookup/pie-metadata.bin": {"role": "aot-set:lookup", "bytes": 6},
                "spec/input/test.txt": {"role": "input", "bytes": 6},
            }
            packed_items = [
                ext2_image.PackItem(
                    "bin/aot_runner", ext2_image.KIND_FILE, 0o755, b"RUNNER"
                ),
                *fake_spec,
            ]
            dest = root / "lookup.ext2"
            with mock.patch.object(
                aot_lookup_board, "spec_items", return_value=(fake_spec, fake_meta)
            ), mock.patch.object(
                aot_lookup_board.m3_gate,
                "collect_m3_ext2_items",
                return_value=packed_items,
            ) as collect:
                out, summary = aot_lookup_board.build_lookup_image(
                    ROOT,
                    dest,
                    runner_elf=runner,
                    aot_dir=aot_dir,
                    quiet=True,
                )
                self.assertEqual(out, dest)
                self.assertEqual(summary.entry_count, len(packed_items))
                stamp = json.loads(
                    dest.with_name(dest.name + ".stamp.json").read_text()
                )
                self.assertEqual(stamp["image_id_hex"], summary.image_id_hex)
                self.assertEqual(stamp["stamp"]["variant"], "lookup")
                self.assertEqual(
                    stamp["stamp"]["aot_archive_sha256"],
                    aot_lookup_board.factorio_asset.AOT_LOOKUP_ARCHIVE_SHA256,
                )
                out2, summary2 = aot_lookup_board.build_lookup_image(
                    ROOT,
                    dest,
                    runner_elf=runner,
                    aot_dir=aot_dir,
                    quiet=True,
                )
                self.assertEqual(out2, dest)
                self.assertEqual(summary2.image_id_hex, summary.image_id_hex)
                self.assertEqual(collect.call_count, 1)
                kind, mode, size = aot_lookup_board._debugfs_stat(
                    dest, "bin/aot_runner"
                )
                self.assertEqual((kind, mode, size), ("regular", 0o755, 6))

    def test_built_lookup_image_inspection_if_present(self) -> None:
        image = ROOT / aot_lookup_board.LOOKUP_EXT2
        if not image.is_file():
            self.skipTest(
                "build-image not present; run "
                "`python3 -B tools/aot_lookup_board.py build-image --verify`"
            )
        checked = aot_lookup_board.verify_lookup_image(image, ROOT)
        self.assertEqual(
            checked["entries"]["spec/aot-lookup/pie-code.bin"]["size"], 255716
        )
        self.assertEqual(
            checked["entries"]["spec/aot-baseline/pie-code.bin"]["size"], 254320
        )
        self.assertEqual(
            checked["entries"]["factorio/aot/pie-meta.bin"]["size"], 12008
        )
        self.assertEqual(checked["entries"]["spec/input/test.txt"]["size"], 73)
        self.assertEqual(checked["entries"]["spec/output/test.out"]["size"], 3611)
        self.assertNotIn("bin/deepsjeng_r.aot.lookup", checked["entries"])


if __name__ == "__main__":
    unittest.main()
