import importlib.util
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]

SCRIPTS = [
    "tools/generate_gpfifo_oracle.py",
    "tools/generate_host_time_oracle.py",
    "tools/generate_native_gpfifo_oracle.py",
    "tools/generate_native_runlist_oracle.py",
    "tools/generate_timeout_oracle.py",
    "tools/generate_thread_timeout_oracle.py",
]


def _load_module(relpath: str, name: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / relpath)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def _run_bounded(cmd: list[str], *, timeout: float = 120) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as tmpdir:
        env = dict(os.environ, TMPDIR=tmpdir)
        with subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            start_new_session=True,
        ) as proc:
            try:
                stdout, stderr = proc.communicate(timeout=timeout)
            except BaseException:
                try:
                    os.killpg(proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    proc.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
                raise
            return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)


class TestGpfifoHostTimeRunlistAndTimeoutOracles(unittest.TestCase):
    def test_modules_import_cleanly(self):
        for i, rel in enumerate(SCRIPTS):
            mod = _load_module(rel, f"oracle_mod_{i}")
            self.assertTrue(callable(mod.main), f"{rel} missing main()")

    def test_runlist_safe_expr_evaluator_rejects_unsafe_input_under_O(self):
        mod = _load_module("tools/generate_native_runlist_oracle.py", "runlist_gen")
        self.assertEqual(mod._eval_int_expr("31"), 31)
        self.assertEqual(mod._eval_int_expr("32 * 2 + 7 - 1"), 70)
        self.assertEqual(mod._eval_int_expr("(1 + 2) * 4"), 12)
        for bad in ("__import__('os')", "1/2", "foo + 1", "1 << 2", ""):
            with self.assertRaises(SystemExit):
                mod._eval_int_expr(bad)

    def test_runlist_check_passes_live_under_python_O_without_clobbering_report(self):
        report_path = ROOT / "reports/native-fifo-runlist-header-oracle.json"
        before = report_path.read_bytes()
        proc = _run_bounded(
            [sys.executable, "-O", str(ROOT / "tools/generate_native_runlist_oracle.py"), "--check"],
            timeout=120,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(report_path.read_bytes(), before)

    def test_kernel_source_oracles_check_live_when_580_installed(self):
        stock = Path("/usr/src/nvidia-580.178.04")
        if not (stock / "common/inc/nvtypes.h").is_file():
            self.skipTest("stock 580.178.04 kernel sources not installed")
        reports = [
            ROOT / "reports/host-time-oracle.json",
            ROOT / "reports/native-gpfifo-privilege-proof.json",
        ]
        before = {p: p.read_bytes() for p in reports}
        for rel in (
            "tools/generate_gpfifo_oracle.py",
            "tools/generate_host_time_oracle.py",
            "tools/generate_native_gpfifo_oracle.py",
        ):
            proc = _run_bounded([sys.executable, "-O", str(ROOT / rel), "--check"], timeout=120)
            self.assertEqual(
                proc.returncode,
                0,
                f"{rel} --check failed:\nstdout={proc.stdout}\nstderr={proc.stderr}",
            )
            self.assertNotIn("SKIP:", proc.stdout)
        for p, data in before.items():
            self.assertEqual(p.read_bytes(), data, f"--check modified {p}")

    def test_timeout_sources_do_not_require_a_home_directory(self):
        for script, method in (
            ("generate_timeout_oracle", "_discover_timeout_source"),
            ("generate_thread_timeout_oracle", "_discover_thread_state_source"),
        ):
            before = [p for p in sys.path if p != str(ROOT / "tools")]
            with mock.patch.object(sys, "path", before.copy()):
                mod = _load_module(f"tools/{script}.py", script)
                self.assertEqual(sys.path, before)
            discover = getattr(mod, method)
            with self.subTest(script=script), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                analysis = root / "reference/open-gpu-kernel-modules-580.178.04"
                first = root / "first"
                second = root / "second"
                with mock.patch.dict(os.environ, {}, clear=True):
                    with mock.patch.object(Path, "home", side_effect=RuntimeError):
                        with self.assertRaisesRegex(SystemExit, "--source"):
                            discover()
                        os.environ["NV_RS_OPEN_GPU_SRC"] = str(first)
                        self.assertEqual(discover(), (first / mod.REL_SOURCE).resolve())
                    os.environ.update(OPEN_GPU_ROOT=str(second), NV_RS_ANALYSIS_ROOT=td)
                    for candidate in (analysis, second, first):
                        path = candidate / mod.REL_SOURCE
                        path.parent.mkdir(parents=True)
                        path.touch()
                        with mock.patch.object(Path, "home", side_effect=AssertionError):
                            self.assertEqual(discover(), path.resolve())
                    self.assertEqual(discover(second), (second / mod.REL_SOURCE).resolve())
                    self.assertEqual(discover(path), path.resolve())

    def test_timeout_source_missing_override_still_tries_home(self):
        mod = _load_module("tools/generate_timeout_oracle.py", "timeout_gen")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fallback = (root / "nvidia-driver/analysis-580.178.04/reference"
                        / "open-gpu-kernel-modules-580.178.04" / mod.REL_SOURCE)
            fallback.parent.mkdir(parents=True)
            fallback.touch()
            with mock.patch.object(Path, "home", return_value=root):
                with mock.patch.dict(os.environ, {"OPEN_GPU_ROOT": td}, clear=True):
                    self.assertEqual(mod._discover_timeout_source(), fallback.resolve())
                    fallback.unlink()
                    self.assertEqual(mod._discover_timeout_source(), (root / mod.REL_SOURCE).resolve())
                with mock.patch.dict(os.environ, {}, clear=True):
                    self.assertEqual(mod._discover_timeout_source(), fallback.resolve())

    def test_timeout_oracle_discovery_and_missing_source_exit(self):
        t_mod = _load_module("tools/generate_timeout_oracle.py", "timeout_gen")
        th_mod = _load_module("tools/generate_thread_timeout_oracle.py", "thread_timeout_gen")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            t_file = root / "src/nvidia/src/kernel/gpu/gpu_timeout.c"
            th_file = root / "src/nvidia/src/kernel/core/thread_state.c"
            t_file.parent.mkdir(parents=True)
            th_file.parent.mkdir(parents=True)
            t_file.write_text("// stub\n")
            th_file.write_text("// stub\n")
            with mock.patch.dict(os.environ, {"NV_RS_OPEN_GPU_SRC": str(root)}, clear=True):
                self.assertEqual(t_mod._discover_timeout_source(), t_file.resolve())
                self.assertEqual(th_mod._discover_thread_state_source(), th_file.resolve())

            missing = root / "does-not-exist"
            with self.assertRaises(SystemExit) as cm1:
                t_mod.main(["--source", str(missing), "--check"])
            self.assertIn("Missing open-gpu-kernel-modules source file", str(cm1.exception))
            with self.assertRaises(SystemExit) as cm2:
                th_mod.main(["--source", str(missing), "--check"])
            self.assertIn("Missing open-gpu-kernel-modules source file", str(cm2.exception))


if __name__ == "__main__":
    unittest.main()
