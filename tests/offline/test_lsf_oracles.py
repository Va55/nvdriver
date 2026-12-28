import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = [
    ("gpu_lsf_boot_descriptor_oracle", "tools/gpu_lsf_boot_descriptor_oracle.py"),
    ("gpu_lsf_entry_oracle", "tools/gpu_lsf_entry_oracle.py"),
    ("gpu_lsf_placement_oracle", "tools/gpu_lsf_placement_oracle.py"),
    ("gpu_lsf_whole_image_oracle", "tools/gpu_lsf_whole_image_oracle.py"),
]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load module spec for {rel}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestLsfOracles(unittest.TestCase):
    def test_all_four_import_cleanly_no_asserts_and_support_help(self):
        for name, rel in SCRIPTS:
            mod = _load(name, rel)
            self.assertTrue(callable(mod.main))
            src = (ROOT / rel).read_text()
            for line in src.splitlines():
                self.assertFalse(
                    line.lstrip().startswith("assert "),
                    f"{rel} still contains assert: {line}",
                )
            proc = subprocess.run(
                [sys.executable, "-O", str(ROOT / rel), "--help"],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("--rm-object", proc.stdout)
            self.assertIn("--check", proc.stdout)

    def test_retain_json_normalizes_checkout_paths_and_detects_real_drift_under_O(self):
        helper = _load("_lsf_oracle_elf_test", "tools/_lsf_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "lsf.json"
            existing = {
                "records": [
                    {
                        "engine": "FECS",
                        "image_file": "/srv/analysis/nvdriver/analysis/lsf-580/fecs-original-image.bin",
                        "layout_file": "/srv/analysis/nvdriver/analysis/lsf-580/fecs-original-layout.bin",
                        "image_sha256": "abc",
                    }
                ]
            }
            orig_text = json.dumps(existing) + "\n"
            p.write_text(orig_text)
            relocated = {
                "records": [
                    {
                        "engine": "FECS",
                        "image_file": "/other/checkout/analysis/lsf-580/fecs-original-image.bin",
                        "layout_file": "/other/checkout/analysis/lsf-580/fecs-original-layout.bin",
                        "image_sha256": "abc",
                    }
                ]
            }
            helper.retain_json(p, relocated, check=True)
            self.assertEqual(p.read_text(), orig_text)
            drifted = {
                "records": [
                    {
                        "engine": "FECS",
                        "image_file": "/other/checkout/analysis/lsf-580/fecs-original-image.bin",
                        "layout_file": "/other/checkout/analysis/lsf-580/fecs-original-layout.bin",
                        "image_sha256": "def",
                    }
                ]
            }
            with self.assertRaises(SystemExit):
                helper.retain_json(p, drifted, check=True)
            self.assertEqual(p.read_text(), orig_text)
            missing_json = Path(td) / "missing.json"
            with self.assertRaises(SystemExit):
                helper.retain_json(missing_json, relocated, check=True)
            self.assertFalse(missing_json.exists())

            # retain_bytes: matching, drifted, missing, and write modes.
            bpath = Path(td) / "fecs.bin"
            with self.assertRaises(SystemExit):
                helper.retain_bytes(bpath, b"\x01\x02", check=True)
            self.assertFalse(bpath.exists())
            helper.retain_bytes(bpath, b"\x01\x02", check=False)
            self.assertEqual(bpath.read_bytes(), b"\x01\x02")
            helper.retain_bytes(bpath, b"\x01\x02", check=True)
            with self.assertRaises(SystemExit):
                helper.retain_bytes(bpath, b"\x03\x04", check=True)
            self.assertEqual(bpath.read_bytes(), b"\x01\x02")
            # Changing the repository-relative directory must be rejected even with matching basename.
            moved_dir = {
                "records": [
                    {
                        "engine": "FECS",
                        "image_file": "/other/checkout/analysis/other-dir/fecs-original-image.bin",
                        "layout_file": "/other/checkout/analysis/lsf-580/fecs-original-layout.bin",
                        "image_sha256": "abc",
                    }
                ]
            }
            with self.assertRaises(SystemExit):
                helper.retain_json(p, moved_dir, check=True)
            # JSON type changes (e.g. false vs 0) must be treated as drift.
            p2 = Path(td) / "types.json"
            p2.write_text('{"physical_gpu_access": false}\n')
            helper.retain_json(p2, {"physical_gpu_access": False}, check=True)
            with self.assertRaises(SystemExit):
                helper.retain_json(p2, {"physical_gpu_access": 0}, check=True)

    def test_whole_image_main_forwards_check_flag_to_binary_and_report_checks(self):
        mod = _load("gpu_lsf_whole_image_check", "tools/gpu_lsf_whole_image_oracle.py")
        helper = _load("_lsf_oracle_elf_check", "tools/_lsf_oracle_elf.py")
        with tempfile.TemporaryDirectory() as td:
            fake_root = Path(td)
            (fake_root / "analysis/gr-580").mkdir(parents=True)
            (fake_root / "analysis/gr-580/gv100-netlist.bin").write_bytes(b"netlist")
            (fake_root / "analysis/lsf-580").mkdir(parents=True)
            (fake_root / "reports").mkdir(parents=True)
            seen_checks: list[bool] = []

            class FakeHarness:
                def __init__(self, _loaded):
                    pass

                def run_engine_image(self, engine, _s, _i, _b, _c, _d, _n, out_dir, check):
                    seen_checks.append(check)
                    img = out_dir / f"{engine.lower()}-original-image.bin"
                    helper.retain_bytes(img, b"img", check)
                    return {"engine": engine, "image_file": str(img)}

            with (
                mock.patch.object(mod, "ROOT", fake_root),
                mock.patch.object(mod, "discover_rm_object", return_value=fake_root / "rm.o"),
                mock.patch.object(mod, "load_relocated_rm_object", return_value={"digest": "deadbeef"}),
                mock.patch.object(mod, "LsfUnicornHarness", FakeHarness),
            ):
                # Missing binary under --check must fail without creating files.
                with self.assertRaises(SystemExit):
                    mod.main(["--check"])
                self.assertEqual(seen_checks, [True])
                self.assertEqual(list((fake_root / "analysis/lsf-580").iterdir()), [])
                # Generate once, then verify --check passes and does not overwrite.
                seen_checks.clear()
                self.assertEqual(mod.main([]), 0)
                self.assertTrue(all(c is False for c in seen_checks))
                report_path = fake_root / "reports/gpu-lsf-whole-image-oracle.json"
                orig_report = report_path.read_text()
                seen_checks.clear()
                self.assertEqual(mod.main(["--check"]), 0)
                self.assertTrue(all(c is True for c in seen_checks))
                self.assertEqual(report_path.read_text(), orig_report)

    def test_stdlib_relocator_works_live_against_580_rm_object(self):
        helper = _load("_lsf_oracle_elf_live", "tools/_lsf_oracle_elf.py")
        rm_obj = helper.discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")
        loaded = helper.load_relocated_rm_object(rm_obj)
        self.assertEqual(loaded["digest"], helper.DIGEST)
        for sym in (
            "_nv005835rm",
            "_nv005875rm",
            "_nv005777rm",
            "_nv027605rm",
            "_nv005879rm",
            "_nv005781rm",
            "_nv029864rm",
            "_nv028829rm",
            "_nv028812rm",
            "_nv043182rm",
            "_nv043236rm",
            "_nv006000rm",
        ):
            self.assertIn(sym, loaded["defined"], f"Missing required symbol {sym}")


if __name__ == "__main__":
    unittest.main()
