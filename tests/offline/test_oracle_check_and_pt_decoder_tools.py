"""Offline tests for PT bounded decoder, UVM 620 export check, MMU/compat oracles, and alarm vectors."""
from __future__ import annotations

import importlib.util
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(rel_path: str, module_name: str):
    path = ROOT / rel_path
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load module spec for {rel_path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestOracleCheckAndPtDecoderTools(unittest.TestCase):
    def test_decode_original_pt_bounded_rejects_non_positive_limits(self):
        mod = _load("tools/decode_original_pt_bounded.py", "decode_original_pt_bounded")
        parser = mod.build_parser()
        for bad in ("0", "-5"):
            with self.assertRaises(SystemExit) as ctx:
                parser.parse_args(["--input", "a", "--kallsyms", "b", "--output", "c", "--max-lines", bad])
            self.assertEqual(ctx.exception.code, 2)
            with self.assertRaises(SystemExit) as ctx:
                parser.parse_args(["--input", "a", "--kallsyms", "b", "--output", "c", "--max-errors", bad])
            self.assertEqual(ctx.exception.code, 2)

    def test_check_uvm_620_exports_rejects_empty_needed_set(self):
        mod = _load("tools/check_uvm_620_exports.py", "check_uvm_620_exports")
        with tempfile.TemporaryDirectory() as td:
            stock = Path(td) / "stock.ko"
            bridge = Path(td) / "bridge.ko"
            stock.write_bytes(b"")
            bridge.write_bytes(b"")
            with mock.patch.object(mod.subprocess, "check_output", return_value="00000000 T unrelated\n"):
                with self.assertRaises(SystemExit) as ctx:
                    mod.main([str(stock), str(bridge)])
                self.assertIn("no undefined nvUvmInterface* symbols", str(ctx.exception))

    def test_check_uvm_620_exports_requires_defined_export_entries(self):
        mod = _load("tools/check_uvm_620_exports.py", "check_uvm_620_exports")
        symbol = "nvUvmInterfaceSecond"
        need = f" U nvUvmInterfaceFirst\n U {symbol}\n"
        first = "00000000 r __ksymtab_nvUvmInterfaceFirst\n"
        for exports, missing in (
            ("", ["nvUvmInterfaceFirst", symbol]),
            (first + f"00000000 T {symbol}\n", [symbol]),
            (first + f" U __ksymtab_{symbol}\n", [symbol]),
            (first + f" w __ksymtab_{symbol}\n", [symbol]),
            (first + f"00000000 r __ksymtab_{symbol}\n", []),
        ):
            with self.subTest(exports=exports), mock.patch.object(Path, "is_file", return_value=True):
                with mock.patch.object(mod.subprocess, "check_output", side_effect=[need, exports]):
                    with mock.patch("sys.stdout", new_callable=io.StringIO) as stdout:
                        self.assertEqual(mod.main(["stock.ko", "bridge.ko"]), int(bool(missing)))
                self.assertEqual(stdout.getvalue().splitlines()[1:], [f"  MISSING {name}" for name in missing])

    def test_check_compat_layout_resolves_env_overrides(self):
        mod = _load("tools/check_compat_layout.py", "check_compat_layout")
        with tempfile.TemporaryDirectory() as td:
            ksrc = Path(td) / "kernel"
            ogpu = Path(td) / "open-gpu"
            (ksrc / "common/inc").mkdir(parents=True)
            (ogpu / "src/common/sdk/nvidia/inc").mkdir(parents=True)
            (ksrc / "common/inc/nv-ioctl.h").write_text("")
            (ksrc / "common/inc/nvtypes.h").write_text("")
            (ogpu / "src/common/sdk/nvidia/inc/nvos.h").write_text("")
            with mock.patch.dict(
                os.environ,
                {"NV_RS_KERNEL_SRC": str(ksrc), "OPEN_GPU_ROOT": str(ogpu)},
                clear=False,
            ):
                incs = mod.resolve_include_dirs()
            self.assertEqual(incs, [ksrc / "common/inc", ogpu / "src/common/sdk/nvidia/inc"])

    def test_check_mmu_oracle_rejects_corrupt_provenance_even_under_O(self):
        mod = _load("tools/check_mmu_oracle.py", "check_mmu_oracle")
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            (d / "sample.c").write_text("hello")
            (d / "provenance.json").write_text('[{"copy": "sample.c", "sha256": "00"}]')
            with self.assertRaises(SystemExit) as ctx:
                mod.verify_provenance(d)
            self.assertIn("provenance SHA-256 mismatch", str(ctx.exception))

    def test_timer_alarm_vectors_and_live_init_import_cleanly(self):
        vectors = _load("tools/timer-alarm-vectors.py", "timer_alarm_vectors")
        live_init = _load("tools/check_original_live_init.py", "check_original_live_init")
        self.assertTrue(callable(vectors.main))
        self.assertTrue(callable(live_init.main))

    def test_timer_alarm_vectors_check_detects_drift_under_O(self):
        mod = _load("tools/timer-alarm-vectors.py", "timer_alarm_vectors_drift")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "reports").mkdir()
            (root / "tests/timer-alarm").mkdir(parents=True)
            (root / "reports/timer-alarm-original.json").write_text(json.dumps({"cases": []}))
            (root / "tests/timer-alarm/vectors.rs").write_text("// stale\n")
            with mock.patch.object(mod, "R", root):
                with self.assertRaisesRegex(SystemExit, "Original alarm Rust vectors drift"):
                    mod.main(["--check"])

    def test_check_compat_layout_detects_mismatched_layouts_under_O(self):
        mod = _load("tools/check_compat_layout.py", "check_compat_layout_mismatch")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            inc0 = root / "common/inc"
            inc1 = root / "sdk/inc"
            inc0.mkdir(parents=True)
            inc1.mkdir(parents=True)
            (inc0 / "nv-ioctl.h").write_text("")
            (inc0 / "nvtypes.h").write_text("")
            (inc1 / "nvos.h").write_text("")
            (root / "tests/oracles").mkdir(parents=True)
            (root / "tests/oracles/compat-layout.c").write_text("")

            def fake_run(cmd, check=False, **_kwargs):
                if cmd[0] == "objcopy":
                    out_path = Path(cmd[2].split("=", 1)[1])
                    if "layout32" in cmd[3]:
                        out_path.write_bytes(struct.pack("<II", 4, 16))
                    else:
                        out_path.write_bytes(struct.pack("<II", 8, 24))
                return subprocess.CompletedProcess(cmd, 0)

            with (
                mock.patch.object(mod, "R", root),
                mock.patch.object(mod, "resolve_include_dirs", return_value=[inc0, inc1]),
                mock.patch.object(mod.subprocess, "run", side_effect=fake_run),
            ):
                with self.assertRaisesRegex(SystemExit, "wire layouts differ beyond pointer width"):
                    mod.main()

    def test_decode_original_pt_bounded_fails_on_decoder_shutdown_timeout(self):
        mod = _load("tools/decode_original_pt_bounded.py", "decode_pt_timeout")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            inp = root / "perf.data"
            syms = root / "kallsyms"
            out = root / "out.txt"
            inp.write_bytes(b"")
            syms.write_text("")

            class FakeProc:
                def __init__(self, second_wait_status: int):
                    self.stdout = io.StringIO("sample line\n")
                    self.waits = 0
                    self.killed = False
                    self.signaled = False
                    self.second_wait_status = second_wait_status

                def send_signal(self, _sig):
                    self.signaled = True

                def wait(self, timeout=None):
                    self.waits += 1
                    if self.waits == 1:
                        raise subprocess.TimeoutExpired(["perf"], timeout or 10)
                    return self.second_wait_status

                def kill(self):
                    self.killed = True

            for second_status in (-9, 0):
                for extra_args in ([], ["--max-lines", "1"]):
                    fake = FakeProc(second_status)
                    with mock.patch.object(mod.subprocess, "Popen", return_value=fake):
                        with self.assertRaises(SystemExit) as ctx:
                            mod.main(["--input", str(inp), "--kallsyms", str(syms), "--output", str(out), *extra_args])
                    self.assertEqual(ctx.exception.code, 1)
                    self.assertTrue(fake.killed)
                    report = json.loads(out.with_suffix(".json").read_text())
                    self.assertEqual(report["stop"], "decoder_shutdown_timeout")


if __name__ == "__main__":
    unittest.main()
