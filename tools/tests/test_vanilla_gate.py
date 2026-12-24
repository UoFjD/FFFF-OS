"""Offline checks for the unified 192x192 Vanilla gate entry points."""

from __future__ import annotations

import contextlib
import io
import tempfile
import unittest
from pathlib import Path

from tools import m2_board, m3_client_join_test, m3_gate, vanilla_small

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = (
    ROOT / "tools" / "m3_gate.py",
    ROOT / "tools" / "m3_client_join_test.py",
    ROOT / "tools" / "m2_board.py",
    ROOT / "tools" / "vanilla_small.py",
)


class TestVanillaGate(unittest.TestCase):
    def test_canonical_vanilla_artifacts_and_settings(self) -> None:
        self.assertEqual(vanilla_small.FACTORIO_VERSION, "2.1.24")
        self.assertEqual(vanilla_small.VANILLA_SAVE_NAME, "vanilla.zip")
        self.assertEqual(vanilla_small.VANILLA_MAP_SIZE, 192)
        self.assertEqual(vanilla_small.VANILLA_SEED, 424242)
        self.assertEqual(
            vanilla_small.VANILLA_PREGEN_SAVE,
            Path("assets/factorio/vanilla-192-pregenerated.zip"),
        )
        self.assertEqual(
            vanilla_small.SMALL_EXT2,
            Path("build/m3/factorio-m3.ext2"),
        )
        self.assertEqual(
            vanilla_small.M3_BASE_EXT2,
            Path("build/m3/factorio-m3.ext2"),
        )
        self.assertEqual(
            vanilla_small.M2_BASE_EXT2,
            Path("build/os/m2_run/lower_v1.ext2"),
        )
        self.assertEqual(
            vanilla_small.map_gen_settings(),
            {"width": 192, "height": 192, "seed": 424242},
        )
        self.assertEqual(vanilla_small.VANILLA_BENCHMARK_TICKS, 100)
        self.assertEqual(
            vanilla_small.LOADING_MARKER,
            "Loading map /rw/saves/vanilla.zip",
        )
        mods = {m["name"]: m["enabled"] for m in vanilla_small.mod_list()["mods"]}
        self.assertEqual(
            mods,
            {
                "base": True,
                "elevated-rails": False,
                "quality": False,
                "recycler": False,
                "space-age": False,
            },
        )
        settings = vanilla_small.server_settings()
        self.assertEqual(settings["max_players"], 4)
        self.assertEqual(settings["auto_pause"], False)
        self.assertEqual(settings["autosave_interval"], 0)
        self.assertEqual(settings["visibility"], {"public": False, "lan": True})

    def test_server_and_benchmark_commands_use_canonical_save_and_port(self) -> None:
        srv = vanilla_small.server_command(45678)
        self.assertTrue(srv.startswith("run -b /rw/bin/aot_runner"))
        self.assertIn("--start-server /rw/saves/vanilla.zip", srv)
        self.assertIn("--port 45678", srv)
        self.assertNotIn("34197", srv)
        self.assertNotIn("deathworld", srv.lower())

        bench = vanilla_small.benchmark_command(7)
        self.assertIn("--benchmark /rw/saves/vanilla.zip", bench)
        self.assertIn("--benchmark-ticks 7", bench)

    def test_scripts_compile_and_have_no_legacy_map_or_port_hardcoding(self) -> None:
        legacy = (
            "Deathworld",
            "deathworld",
            "deathworld.zip",
            "512x512",
            "small-512",
            "vanilla-128",
            "--deathworld",
        )
        for path in SCRIPTS:
            source = path.read_text(encoding="utf-8")
            compile(source, str(path), "exec")
            for token in legacy:
                self.assertNotIn(
                    token, source, f"{path.name} still references {token!r}"
                )
            self.assertNotIn("34197", source, f"{path.name} hardcodes game UDP port")
            self.assertNotIn("10820", source, f"{path.name} hardcodes NBD port")
        for path in SCRIPTS[:3]:
            source = path.read_text(encoding="utf-8")
            self.assertIn("nbd_port", source)
            self.assertIn("game_udp_port", source)
            self.assertIn("vanilla_small", source)

    def test_board_parser_help_and_modes(self) -> None:
        parser = m2_board.build_parser()
        help_text = parser.format_help()
        self.assertIn("192x192", help_text)
        self.assertIn("Vanilla", help_text)
        self.assertNotIn("512x512", help_text)
        self.assertEqual(m2_board.mode_from_args(parser.parse_args([])), "m2")
        self.assertEqual(
            m2_board.mode_from_args(parser.parse_args(["--aot-version"])),
            "aot-version",
        )
        self.assertEqual(
            m2_board.mode_from_args(parser.parse_args(["--serve-small"])),
            "serve-small",
        )
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                parser.parse_args(["--serve-small", "--aot-version"])

    def test_board_resolve_base_image_checks_existence_and_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with self.assertRaises(RuntimeError) as ctx:
                m2_board.resolve_base_image("serve-small", root)
            self.assertIn("factorio-m3.ext2", str(ctx.exception))
            for mode, rel in (
                ("m2", vanilla_small.M2_BASE_EXT2),
                ("aot-version", vanilla_small.M3_BASE_EXT2),
                ("serve-small", vanilla_small.SMALL_EXT2),
            ):
                image = root / rel
                image.parent.mkdir(parents=True, exist_ok=True)
                image.write_bytes(b"x")
                self.assertEqual(m2_board.resolve_base_image(mode, root), image)
            with self.assertRaises(ValueError):
                m2_board.resolve_base_image("bogus", root)

    def test_require_file_error_is_explicit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            missing = root / "missing.zip"
            with self.assertRaises(RuntimeError) as ctx:
                vanilla_small.require_file(missing, "Vanilla save", "see docs")
            message = str(ctx.exception)
            self.assertIn("missing.zip", message)
            self.assertIn("Vanilla save", message)
            self.assertIn("see docs", message)
            present = root / "present.zip"
            present.write_bytes(b"data")
            self.assertEqual(
                vanilla_small.require_file(present, "Vanilla save"),
                present,
            )

    def test_m3_gate_requires_192_save_before_packing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with self.assertRaises(RuntimeError) as ctx:
                m3_gate.build_m3_ext2(root, root / "runner.elf")
            message = str(ctx.exception)
            self.assertIn("vanilla-192-pregenerated.zip", message)
            self.assertIn("192x192 pregenerated Vanilla save", message)
            self.assertIn("assets/factorio/vanilla-192-pregenerated.zip", message)

    def test_client_join_stamp_requires_canonical_save(self) -> None:
        good = {
            "save_rel": str(vanilla_small.VANILLA_PREGEN_SAVE),
            "save_sha256": "a" * 64,
        }
        m3_client_join_test.validate_stamp(good, "a" * 64)
        with self.assertRaises(RuntimeError) as ctx:
            m3_client_join_test.validate_stamp(
                {"save_rel": "build/m3/other.zip", "save_sha256": "a" * 64},
                "a" * 64,
            )
        self.assertIn("targets", str(ctx.exception))
        with self.assertRaises(RuntimeError) as ctx:
            m3_client_join_test.validate_stamp(good, "b" * 64)
        self.assertIn("current 192x192 pregenerated Vanilla save", str(ctx.exception))

    def test_readme_documents_assets_and_entry_points(self) -> None:
        doc = (ROOT / "README.md").read_text(encoding="utf-8")
        for token in (
            "--serve-small",
            "tools/m3_gate.py",
            "tools/m3_client_join_test.py",
            "--start-server /rw/saves/vanilla.zip",
            "assets/",
        ):
            self.assertIn(token, doc)
        self.assertNotIn("--deathworld", doc)


if __name__ == "__main__":
    unittest.main()
