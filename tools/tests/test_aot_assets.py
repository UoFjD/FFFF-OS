"""Static checks for baseline vs hardware-AOT-lookup Factorio/SPEC artifacts.

These tests never launch QEMU or hardware.  Lookup translations contain
CUSTOM-0 instructions (NaxAotLookupPlugin) and are validated by decoding the
generated RV64 instruction stream and checking the plugin decode masks.
"""

from __future__ import annotations

import collections
import hashlib
import importlib.util
import json
import struct
import tempfile
import unittest
from pathlib import Path

from tools import factorio_asset, m3_gate, spec_aot_sets

ROOT = Path(__file__).resolve().parents[2]

# NaxAotLookupPlugin decode masks/encodings.
LOOKUP = 0x0006878B
FILL_TRANSLATED = 0x02F6900B
FILL_NATIVE = 0x02D6900B
FLUSH = 0x0400200B
LOOKUP_MASK, LOOKUP_VALUE = 0xFFF0707F, 0x0000000B
FILL_MASK, FILL_VALUE = 0xFE007FFF, 0x0200100B
FLUSH_MASK, FLUSH_VALUE = 0xFFFFFFFF, 0x0400200B


def load_script(name: str):
    path = ROOT / "assets/spec2017/scripts" / f"{name}.py"
    spec = importlib.util.spec_from_file_location(f"ffff_test_{name}", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def scan_custom0(code: bytes, map_offset: int) -> collections.Counter[int]:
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
        raise AssertionError("instruction stream crossed map offset")
    return words


def assert_plugin_masks(test: unittest.TestCase, words: collections.Counter[int]) -> None:
    for word in words:
        matches = sum(
            (
                word & LOOKUP_MASK == LOOKUP_VALUE,
                word & FILL_MASK == FILL_VALUE,
                word & FLUSH_MASK == FLUSH_VALUE,
            )
        )
        test.assertEqual(matches, 1, f"CUSTOM-0 word {word:#010x} decode mismatch")


class TestAotLookupAssets(unittest.TestCase):
    def test_factorio_lookup_archive_manifest_and_custom0_encodings(self) -> None:
        manifest = factorio_asset.verify_aot_lookup_manifest(ROOT)
        self.assertEqual(manifest["variant"], "lookup")
        self.assertEqual(manifest["stored_archive"], "assets/factorio/factorio-aot-lookup.tar.xz")
        self.assertEqual(
            manifest["stored_archive_sha256"],
            "477b8b6cb2f4c067fef6d636429b4307f7fe15f42ef0dd0680343762876e5f15",
        )
        self.assertEqual(
            manifest["stored_archive_bytes"], 45031024
        )
        self.assertEqual(manifest["custom0"]["lookup_sites"], 224254)
        self.assertEqual(manifest["custom0"]["fill_translated"], 1)
        self.assertEqual(manifest["custom0"]["fill_native"], 1)
        self.assertEqual(manifest["custom0"]["flush"], 0)

        with tempfile.TemporaryDirectory() as td:
            out = factorio_asset.extract_aot_lookup(ROOT, Path(td) / "lookup")
            meta = (out / "pie-meta.bin").read_bytes()
            self.assertEqual(meta[:8], b"AOTMETA1")
            self.assertEqual(struct.unpack_from("<I", meta, 8)[0], 1)
            lo, count, map_offset, rx_size = struct.unpack_from("<4Q", meta, 16)
            self.assertEqual(
                (lo, count, map_offset, rx_size),
                (286819244, 10465561, 124361032, 166223276),
            )
            with (out / "pie-code.bin").open("rb") as stream:
                code = stream.read(map_offset)
            words = scan_custom0(code, map_offset)
            self.assertEqual(words[LOOKUP], 224254)
            self.assertEqual(words[FILL_TRANSLATED], 1)
            self.assertEqual(words[FILL_NATIVE], 1)
            self.assertNotIn(FLUSH, words)
            self.assertEqual(set(words), {LOOKUP, FILL_TRANSLATED, FILL_NATIVE})
            assert_plugin_masks(self, words)

    def test_qemu_paths_only_select_baseline_factorio_variant(self) -> None:
        self.assertEqual(factorio_asset.aot_flags("baseline"), ("--register-cache", "--eager-flags"))
        self.assertEqual(
            factorio_asset.aot_flags("lookup"),
            ("--register-cache", "--eager-flags", "--hw-aot-lookup"),
        )
        self.assertNotIn("--hw-aot-lookup", factorio_asset.AOT_BASELINE_FLAGS)
        self.assertEqual(factorio_asset.aot_variant_for_qemu("baseline"), "baseline")
        with self.assertRaises(RuntimeError) as ctx:
            factorio_asset.aot_variant_for_qemu("lookup")
        self.assertIn("CUSTOM-0", str(ctx.exception))
        with self.assertRaises(ValueError):
            factorio_asset.aot_flags("unknown")
        self.assertEqual(
            m3_gate.qemu_aot_flags(), ("--register-cache", "--eager-flags")
        )
        self.assertEqual(m3_gate.M3_QEMU_AOT_VARIANT, "baseline")
        self.assertNotIn("--hw-aot-lookup", m3_gate.M3_AOT_FLAGS)

    def test_spec_aot_lookup_binaries_and_encodings(self) -> None:
        verify = load_script("verify_aot_lookup")
        results = verify.verify_all()
        manifest_path = ROOT / "assets/spec2017/aot-lookup.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        self.assertEqual(manifest["schema"], "ffff-spec2017-aot-lookup-v1")

        expected = {
            "deepsjeng_r.aot": (0, None),
            "deepsjeng_r.aot.unaligned": (0, None),
            "deepsjeng_r.aot.lookup": (
                172,
                {
                    "0x0006878b": 172,
                    "0x02d6900b": 1,
                    "0x02f6900b": 1,
                },
            ),
            "deepsjeng_r.aot.unaligned.lookup": (
                172,
                {
                    "0x0006878b": 172,
                    "0x02d6900b": 1,
                    "0x02f6900b": 1,
                },
            ),
        }
        for name, (lookup_sites, custom) in expected.items():
            rec = results[name]
            self.assertEqual(rec["lookup_sites"], lookup_sites, name)
            if custom is None:
                self.assertEqual(rec["custom0_total"], 0, name)
            else:
                self.assertEqual(rec["custom0"], custom, name)
                self.assertEqual(rec["custom0_total"], 174, name)
            with (ROOT / rec["path"]).open("rb") as stream:
                data = stream.read()
            self.assertEqual(rec["sha256"], hashlib.sha256(data).hexdigest(), name)

        for name, ref in manifest["baseline_reference"].items():
            self.assertEqual(results[name]["sha256"], ref["sha256"])
            self.assertEqual(results[name]["aot_code_sha256"], ref["aot_code_sha256"])
            self.assertEqual(results[name]["custom0_total"], 0)
        for name, rec in manifest["lookup_binaries"].items():
            self.assertEqual(results[name], rec)
            self.assertEqual(rec["custom0"]["0x0006878b"], 172)
            self.assertEqual(rec["custom0"]["0x02d6900b"], 1)
            self.assertEqual(rec["custom0"]["0x02f6900b"], 1)

        profile = ROOT / manifest["unaligned_profile"]["path"]
        self.assertEqual(
            hashlib.sha256(profile.read_bytes()).hexdigest(),
            manifest["unaligned_profile"]["sha256"],
        )
        self.assertEqual(
            hashlib.sha256((ROOT / manifest["guest_elf"]).read_bytes()).hexdigest(),
            manifest["guest_elf_sha256"],
        )

    def test_spec_aot_sets_archive_and_custom0_encodings(self) -> None:
        manifest = json.loads(
            (ROOT / "assets/spec2017/aot-lookup.json").read_text(encoding="utf-8")
        )
        section = manifest["aot_sets"]
        archive = ROOT / section["archive"]
        self.assertTrue(archive.is_file())
        self.assertEqual(archive.stat().st_size, section["archive_bytes"])
        self.assertEqual(
            section["archive_sha256"],
            "0537fb354e40b80780abccdf5414742c269149c11b4cc693c29457f42bed4b40",
        )
        self.assertEqual(
            hashlib.sha256(archive.read_bytes()).hexdigest(),
            section["archive_sha256"],
        )
        expected = {
            "baseline": (0, 0, {}),
            "baseline-unaligned": (0, 0, {}),
            "lookup": (
                172,
                174,
                {"0x0006878b": 172, "0x02d6900b": 1, "0x02f6900b": 1},
            ),
            "lookup-unaligned": (
                172,
                174,
                {"0x0006878b": 172, "0x02d6900b": 1, "0x02f6900b": 1},
            ),
        }
        for set_name, (sites, total, encoded) in expected.items():
            pinned = section["sets"][set_name]
            self.assertEqual(pinned["guest_dir"], spec_aot_sets.SETS[set_name]["guest_dir"])
            self.assertEqual(
                pinned["flags"], list(spec_aot_sets.SETS[set_name]["flags"])
            )
            self.assertEqual(pinned["custom0"]["lookup_sites"], sites)
            self.assertEqual(pinned["custom0"]["total"], total)
            self.assertEqual(pinned["custom0"]["encoded_words"], encoded)
        expected_code = {
            "baseline": "cbd00ab06bf3b0f76a87c7e3f785e6de4b5a4077f2483cc901c9949a9d096e0d",
            "baseline-unaligned": "0f5040b3e7d4cf3f0ed8cf65ce794d4610c1d6892d630f1f0e2cda08724e36a7",
            "lookup": "47e26020301489db3f2f88d11550e0c5e3fce6604de54b03d59976cd7979d673",
            "lookup-unaligned": "5cd8874baa2ffdfbb01fbcba1057f580383389aeb92ccafb29ecd0fc9d586262",
        }
        with tempfile.TemporaryDirectory() as td:
            dest = spec_aot_sets.extract_sets(ROOT, Path(td) / "sets")
            for set_name, spec in spec_aot_sets.SETS.items():
                info = spec_aot_sets.inspect_set(
                    dest / set_name, expect_lookup=spec["lookup"]
                )
                pinned = section["sets"][set_name]
                self.assertEqual(info["files"], pinned["files"])
                self.assertEqual(info["image"], pinned["image"])
                self.assertEqual(info["custom0"], pinned["custom0"])
                self.assertEqual(
                    info["files"]["pie-code.bin"]["sha256"],
                    expected_code[set_name],
                )

    def test_spec_scripts_build_only_lookup_variants(self) -> None:
        build = load_script("build_aot_lookup")
        self.assertIn("--hw-aot-lookup", build.BASE_FLAGS)
        self.assertEqual(set(build.TARGETS), {"baseline", "unaligned"})
        self.assertEqual(
            build.TARGETS["baseline"]["output"], "deepsjeng_r.aot.lookup"
        )
        self.assertEqual(
            build.TARGETS["unaligned"]["output"],
            "deepsjeng_r.aot.unaligned.lookup",
        )
        bench_src = (ROOT / "assets/spec2017/scripts/bench.py").read_text(
            encoding="utf-8"
        )
        self.assertNotIn("deepsjeng_r.aot.lookup", bench_src)
        self.assertNotIn("deepsjeng_r.aot.unaligned.lookup", bench_src)
        board_src = (ROOT / "assets/spec2017/scripts/board_run.py").read_text(
            encoding="utf-8"
        )
        self.assertNotIn("deepsjeng_r.aot.lookup", board_src)


if __name__ == "__main__":
    unittest.main()
