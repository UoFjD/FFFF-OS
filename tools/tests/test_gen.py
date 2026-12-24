"""Contract & invariant unit tests for FFFF-OS single-source config generator."""

from __future__ import annotations

import copy
import tempfile
import unittest
from pathlib import Path

import yaml

from tools.ffff_build.emit import check_artifacts, write_artifacts
from tools.ffff_build.model import PlatformModel, check_invariants, load_model

REPO = Path(__file__).resolve().parents[2]
SPEC = REPO / "config/minisys.yaml"
AOT_SPEC = REPO / "config/minisys_aotlookup.yaml"
SCHEMA = REPO / "config/schema.json"


def _dict_diff(left, right, prefix=""):
    diffs = []
    if isinstance(left, dict) and isinstance(right, dict):
        for key in sorted(set(left) | set(right)):
            path = f"{prefix}.{key}" if prefix else key
            if key not in left or key not in right:
                diffs.append(path)
            else:
                diffs.extend(_dict_diff(left[key], right[key], path))
    elif left != right:
        diffs.append(prefix)
    return diffs


class TestSingleSourceGen(unittest.TestCase):
    def test_baseline_spec_valid_and_drift_free(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        self.assertEqual(check_invariants(model), [])
        self.assertFalse(model.cpu["aot_lookup"])
        self.assertEqual(model.aot_hw_flags, "")
        with tempfile.TemporaryDirectory() as td:
            out = Path(td)
            manifest = write_artifacts(model, out)
            self.assertEqual(check_artifacts(model, out), [])
            self.assertIn("bsp_gen.rs", manifest["artifacts"])
            self.assertIn("minisys_config.scala", manifest["artifacts"])
            self.assertIn("aot_flags.mk", manifest["artifacts"])
            self.assertIn("pub const AOT_LOOKUP_ENABLED: bool = false;", (out / "bsp_gen.rs").read_text())
            self.assertIn("val withAotLookup = false", (out / "minisys_config.scala").read_text())
            self.assertIn("`define FFFF_AOT_LOOKUP 0", (out / "minisys_params.svh").read_text())
            self.assertIn("FFFF_AOT_LOOKUP := 0", (out / "aot_flags.mk").read_text())

            # Modifying any single parameter must immediately fail drift check.
            mutated_raw = copy.deepcopy(model.raw)
            mutated_raw["clocks"]["cpu_hz"] = 80_000_000
            mutated = PlatformModel(
                raw=mutated_raw, spec_rel=model.spec_rel, spec_sha256="deadbeef" * 8
            )
            drift = check_artifacts(mutated, out)
            self.assertTrue(len(drift) >= 4, f"expected drift errors, got {drift}")

    def test_aotlookup_profile_is_derived_variant(self) -> None:
        baseline = load_model(SPEC, SCHEMA, REPO)
        aot = load_model(AOT_SPEC, SCHEMA, REPO)
        self.assertEqual(check_invariants(aot), [])
        self.assertEqual(aot.profile, "minisys_aotlookup")
        self.assertTrue(aot.cpu["aot_lookup"])
        self.assertEqual(aot.aot_hw_flags, "--hw-aot-lookup")
        # Keep the variant in lockstep with the baseline single source.
        self.assertEqual(
            sorted(_dict_diff(aot.raw, baseline.raw)),
            ["cpu.aot_lookup", "profile"],
        )
        with tempfile.TemporaryDirectory() as td:
            out = Path(td)
            write_artifacts(aot, out)
            self.assertEqual(check_artifacts(aot, out), [])
            self.assertIn(
                "pub const AOT_LOOKUP_ENABLED: bool = true;",
                (out / "bsp_gen.rs").read_text(),
            )
            self.assertIn(
                "val withAotLookup = true", (out / "minisys_config.scala").read_text()
            )
            self.assertIn(
                "`define FFFF_AOT_LOOKUP 1",
                (out / "minisys_params.svh").read_text(),
            )
            aot_mk = (out / "aot_flags.mk").read_text()
            self.assertIn("FFFF_AOT_LOOKUP := 1", aot_mk)
            self.assertIn("FFFF_AOT_HW_FLAGS := --hw-aot-lookup", aot_mk)
            vivado = (out / "vivado_vars.tcl").read_text()
            self.assertIn('set FFFF_VARIANT "aotlookup"', vivado)
            self.assertIn('set FFFF_RTL_DIR "build/rtl/aotlookup"', vivado)
            self.assertIn(
                'set FFFF_BITSTREAM_STEM "minisys_board_top_aotlookup"', vivado
            )

            # Flipping the selector must be detected as drift.
            flipped = copy.deepcopy(aot.raw)
            flipped["cpu"]["aot_lookup"] = False
            mutated = PlatformModel(
                raw=flipped, spec_rel=aot.spec_rel, spec_sha256=aot.spec_sha256
            )
            drift = check_artifacts(mutated, out)
            self.assertTrue(any("minisys_config.scala" in d for d in drift), drift)

    def test_cores_consume_generated_aot_config(self) -> None:
        core = (REPO / "rtl/naxriscv/src/main/scala/naxriscv/MinisysCore.scala").read_text()
        soc = (REPO / "rtl/naxriscv/src/main/scala/naxriscv/MinisysSoC.scala").read_text()
        for source in (core, soc):
            self.assertIn("MinisysGeneratedConfig", source)
            self.assertIn("new NaxAotLookupPlugin", source)
            self.assertIn("generated.withAotLookup", source)

    def test_mig_clock_contract(self) -> None:
        import xml.etree.ElementTree as ET

        model = load_model(SPEC, SCHEMA, REPO)
        mig = ET.parse(REPO / "tools/vivado/mig_ddr9091.prj").find("Controller")
        self.assertEqual(mig.findtext("PHYRatio"), "4:1")
        tck = int(mig.findtext("TimePeriod"))
        # clk_wiz VCO is 100 MHz x 8 = 800 MHz; CLKOUT0 divide 4.125 gives
        # 193.939393... MHz to MIG. MIG PLL x15 / 2 -> VCO 1454.545 MHz,
        # /16 -> 90.909090... MHz UI (11.000 ns), /4 -> 363.636 MHz CK.
        clocks_tcl = (REPO / "tools/vivado/clocks_ddr9091.tcl").read_text()
        self.assertIn("CONFIG.CLKOUT1_REQUESTED_OUT_FREQ {193.939}", clocks_tcl)
        self.assertIn("CONFIG.CLKOUT2_REQUESTED_OUT_FREQ {100.000}", clocks_tcl)
        self.assertIn("CONFIG.CLKOUT3_REQUESTED_OUT_FREQ {50.000}", clocks_tcl)
        self.assertIn("CONFIG.CLKOUT4_REQUESTED_PHASE {225.000}", clocks_tcl)
        self.assertIn("CONFIG.CLKOUT5_REQUESTED_OUT_FREQ {200.000}", clocks_tcl)
        sys_in_hz = 100_000_000 * 8 / 4.125
        ui_hz = sys_in_hz * 15 / 2 / 16
        self.assertEqual(tck, 2750)
        self.assertEqual(model.clocks["cpu_hz"], round(ui_hz))
        self.assertEqual(model.clocks["mtime_hz"], model.clocks["cpu_hz"])
        self.assertEqual(model.cpu_period_ns, "11.000")
        self.assertEqual(model.raw["memory"]["ddr_mhz"], round(2e6 / tck))
        self.assertAlmostEqual(
            float(mig.findtext("InputClkFreq")), sys_in_hz / 1e6, delta=0.001
        )
        bad = copy.deepcopy(model.raw)
        bad["clocks"]["mtime_hz"] += 1
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("CLINT" in e for e in errors), errors)

    def test_vipt_invariant_rejects_way_over_4k(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        bad = copy.deepcopy(model.raw)
        bad["cpu"]["l1i_bytes"] = 65536
        bad["cpu"]["l1i_ways"] = 4  # 16 KiB/way > 4 KiB
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("l1i" in e and "4096" in e for e in errors), errors)

    def test_mmio_overlap_rejected(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        bad = copy.deepcopy(model.raw)
        bad["mmio"]["eth"]["base"] = bad["mmio"]["uart"]["base"]
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("overlap" in e for e in errors), errors)

    def test_clint_32bit_rejected(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        bad = copy.deepcopy(model.raw)
        bad["mmio"]["clint"]["data_width"] = 32
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("clint.data_width" in e for e in errors), errors)

    def test_ffsp_avoids_bitstream_and_24_bit_wrap(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        for field, value in (
            ("toc_flash_addr", 0x280000),
            ("flash_bytes_min", 0x2000000),
        ):
            bad = copy.deepcopy(model.raw)
            bad["boot"][field] = value
            errors = check_invariants(
                PlatformModel(bad, model.spec_rel, model.spec_sha256)
            )
            self.assertTrue(any(field in e for e in errors), errors)

    def test_ffsp_partition_outside_ddr_rejected(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        bad = copy.deepcopy(model.raw)
        bad["boot"]["partitions"][0]["load"] = 0xA000_0000
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("outside 512 MiB DDR" in e for e in errors), errors)

    def test_ext_sram_requires_onchip_aot_lookup(self) -> None:
        model = load_model(SPEC, SCHEMA, REPO)
        bad = copy.deepcopy(model.raw)
        bad["cpu"]["aot_lookup"] = False
        bad["cpu"]["ext_sram_aot"] = True
        errors = check_invariants(PlatformModel(bad, model.spec_rel, model.spec_sha256))
        self.assertTrue(any("ext_sram_aot" in e for e in errors), errors)

    def test_schema_rejects_unknown_key(self) -> None:
        raw = yaml.safe_load(SPEC.read_text(encoding="utf-8"))
        raw["unknown_knob"] = 123
        with tempfile.TemporaryDirectory() as td:
            bad_spec = Path(td) / "bad.yaml"
            bad_spec.write_text(yaml.safe_dump(raw), encoding="utf-8")
            with self.assertRaises(ValueError):
                load_model(bad_spec, SCHEMA, REPO)


if __name__ == "__main__":
    unittest.main()
