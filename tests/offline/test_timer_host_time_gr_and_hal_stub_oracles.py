import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = [
    ("check_host_time_bindings", "tools/check_host_time_bindings.py"),
    ("inspect_native_gr_selection", "tools/inspect_native_gr_selection.py"),
    ("timer_alarm_oracle", "tools/timer-alarm-oracle.py"),
    ("timer_state_load_oracle", "tools/timer-state-load-oracle.py"),
    ("gpu_hal_stub_bodies", "tools/gpu_hal_stub_bodies.py"),
]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class TestTimerHostTimeGrAndHalStubOracles(unittest.TestCase):
    def test_all_five_import_cleanly_and_have_no_asserts(self):
        for name, rel in SCRIPTS:
            mod = _load(name, rel)
            self.assertTrue(callable(mod.main), f"{rel} missing main()")
            src = (ROOT / rel).read_text()
            for line in src.splitlines():
                self.assertFalse(
                    line.lstrip().startswith("assert "),
                    f"{rel} still contains -O-elidable assert: {line}",
                )

    def test_missing_rm_object_fails_cleanly_with_system_exit(self):
        with tempfile.TemporaryDirectory() as td:
            missing = str(Path(td) / "missing.o_binary")
            for name, rel in SCRIPTS:
                mod = _load(name + "_miss", rel)
                with self.assertRaises(SystemExit) as cm:
                    mod.main(["--rm-object", missing, "--check"])
                self.assertIn("Missing 580.178.04 nv-kernel.o_binary", str(cm.exception))

    def test_help_flag_works_without_unicorn_or_pyelftools(self):
        for _name, rel in SCRIPTS:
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

    def test_stdlib_elf64_loaders_work_live_against_580_rm_object(self):
        host_mod = _load("host_live", "tools/check_host_time_bindings.py")
        rm_obj = host_mod._discover_rm_object()
        if not rm_obj.is_file():
            self.skipTest("nv-kernel.o_binary not installed")

        # 1. Host-time thunk relocation bindings match checked-in report
        digest, functions, hooks, links, relocated_code = host_mod.extract_thunk_bindings(rm_obj)
        self.assertEqual(digest, host_mod.DIGEST)
        checked_in = json.loads((ROOT / "reports/host-time-bindings.json").read_text())
        self.assertEqual(links, checked_in["relocation_bindings"])
        self.assertEqual(len(relocated_code), 2)

        # 2. GR HAL selection relocator
        gr_mod = _load("gr_live", "tools/inspect_native_gr_selection.py")
        start, spans, text, ro, names = gr_mod.load_relocated_gr_hal(rm_obj)
        self.assertEqual(len(spans), 6)
        self.assertGreater(start, 0)
        self.assertGreater(len(names), 1000)

        # 3. Timer alarm relocator
        ta_mod = _load("ta_live", "tools/timer-alarm-oracle.py")
        t_digest, defined, t_funcs, t_hooks, t_text = ta_mod.load_relocated_timer_alarm(rm_obj)
        self.assertEqual(t_digest, ta_mod.DIGEST)
        self.assertEqual(len(t_funcs), 6)
        self.assertGreater(len(t_hooks), 4)

        # 4. Timer StateLoad relocator
        ts_mod = _load("ts_live", "tools/timer-state-load-oracle.py")
        syms, external, ts_text, ts_ro = ts_mod.load_relocated_timer_state_load(rm_obj)
        self.assertIn("_nv059665rm", syms)
        self.assertIn("nv_start_nano_timer", external)

        # 5. HAL stub bodies loader
        hs_mod = _load("hs_live", "tools/gpu_hal_stub_bodies.py")
        hs_syms, hs_text, hs_reloc = hs_mod.load_text_and_relocations(rm_obj)
        self.assertGreater(len(hs_syms), 10000)
        self.assertGreater(len(hs_reloc), 10000)


if __name__ == "__main__":
    unittest.main()
