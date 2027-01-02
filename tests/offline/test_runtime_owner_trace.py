"""Link the runtime kthread worker to its Rust hold/teardown path on the host."""

import importlib.util
import os
import platform
import subprocess
import tempfile
import unittest
from pathlib import Path

try:
    from ._compiler import cc_cmd as _c_compiler
except ImportError:
    from _compiler import cc_cmd as _c_compiler

ROOT = Path(__file__).resolve().parents[2]
C_HARNESS = Path(__file__).with_suffix(".c")
RS_HARNESS = Path(__file__).with_suffix(".rs")
KERNEL = ROOT / "src/nvidia/kernel"
EXPECTED_SCHEDULES = 23


def _load_resolve_rustc():
    spec = importlib.util.spec_from_file_location(
        "_runtime_owner_trace_ensure_host_rlibs",
        ROOT / "tools/ensure_host_rlibs.py",
    )
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load tools/ensure_host_rlibs.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.resolve_rustc


resolve_rustc = _load_resolve_rustc()


def section(source: str, start: str, end: str = "\n}\n") -> str:
    count = source.count(start)
    if count != 1:
        raise AssertionError(f"expected unique anchor {start!r}, found {count}")
    first = source.index(start)
    return source[first : source.index(end, first) + len(end)]


def _extract_worker() -> str:
    owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
    waits = [section(owner, f"#define NV_RS_RUNTIME_{name}_MS", "\n") for name in ("TICK", "FAST_TICK")]
    waits.append(section(owner, "#define NV_RS_RUNTIME_IDLE_POLL_NS", "\n"))
    return "\n".join(waits + [
        section(owner, signature)
        for signature in (
            "bool nv_rs_gpu_owner_aer_recovering(",
            "static bool nv_rs_runtime_hwmon_allowed(",
            "static void nv_rs_runtime_prepare_hwmon_cb(",
            "static int runtime_kthread_fn(",
            "static struct nv_rs_gpu_owner *find_runtime_owner(",
            "static void nv_rs_runtime_publish_ready_cb(",
            "static bool nv_rs_runtime_hshub_claim(",
            "void nv_rs_runtime_gr_reset_complete(",
            "void nv_rs_runtime_hshub_get_args(",
            "void nv_rs_runtime_hshub_complete(",
            "static void nv_rs_runtime_refuse_requests(",
            "int nv_rs_runtime_park_wait(",
            "void nv_rs_runtime_set_short_wait(",
            "void nv_rs_runtime_wait_stop(",
            "int nv_rs_runtime_request_hshub_update(",
            "int nv_rs_runtime_request_gr_reset(",
            "static void nv_rs_gpu_owner_runtime_retired_locked(",
            "static bool nv_rs_gpu_owner_runtime_reclaim_locked(",
            (
                "static int nv_rs_gpu_owner_runtime_stop_locked(struct nv_rs_gpu_owner *owner,\n"
                "                                               unsigned int timeout_ms, bool wait_forever,\n"
                "                                               unsigned long deadline, bool *out_retired)\n{\n"
            ),
            "static bool nv_rs_gpu_owner_runtime_stop_impl(",
            "static bool nv_rs_runtime_stop_pending(",
            "static int nv_rs_open_admission(",
            "static int open_gpu_locked(",
        )
    ])


def _render_rust() -> str:
    bar = (KERNEL / "bar1_bringup.rs").read_text(encoding="utf-8")
    pmu = (KERNEL / "pmu_bringup.rs").read_text(encoding="utf-8")
    adapter = (KERNEL / "adapter_start.rs").read_text(encoding="utf-8")

    run_hold = section(bar, "pub(crate) fn run_runtime_hold(")
    dispatch = section(
        run_hold,
        "let startup = startup.and_then(",
        "\n        });",
    )
    harness = RS_HARNESS.read_text(encoding="utf-8")
    if harness.count("// DISPATCH") != 1:
        raise AssertionError("expected unique // DISPATCH placeholder")
    return "\n".join([
        section(
            bar,
            "#[derive(Clone, Copy)]\npub(crate) enum RuntimeHoldError",
            "pub(crate) engine_retired: bool,\n}",
        ),
        section(bar, "fn compose_runtime_hold_result("),
        section(pmu, "const STEPS_ALL:", ";"),
        section(pmu, "fn level_status("),
        section(adapter, "fn finish_stage_teardown("),
        harness.replace("// DISPATCH", dispatch),
    ])


def _extract_sources() -> tuple[str, str]:
    return _extract_worker(), _render_rust()


class RuntimeOwnerTraceTests(unittest.TestCase):
    def _run(self, args, cwd, timeout, label):
        run = subprocess.run(args, check=False, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        self.assertEqual(run.returncode, 0, f"{label} failed:\n{run.stdout}{run.stderr}")
        return run

    def _build_and_run(self, cc_cmd: list[str]) -> subprocess.CompletedProcess[str]:
        worker, rust = _extract_sources()
        rustc = resolve_rustc(None)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            owner = (ROOT / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
            (out / "worker_state.inc").write_text(
                section(owner, "enum nv_rs_worker_state {", "\n};\n"), encoding="utf-8"
            )
            (out / "worker.inc").write_text(worker, encoding="utf-8")
            (out / "trace.rs").write_text(rust, encoding="utf-8")
            obj = out / "owner.o"
            exe = out / "trace"
            self._run(
                [*cc_cmd, "-fPIC", "-std=c11", "-Wall", "-Wextra", "-Werror",
                 "-I", tmp, "-c", str(C_HARNESS), "-o", str(obj)],
                ROOT, 60, "C compile",
            )
            self._run(
                [str(rustc), "--edition=2024", "-Dwarnings", "-C", f"link-arg={obj}",
                 str(out / "trace.rs"), "-o", str(exe)],
                ROOT, 60, "Rust link",
            )
            run = self._run([str(exe)], out, 10, "trace binary")
            lines = run.stdout.splitlines()
            self.assertEqual(len(lines), EXPECTED_SCHEDULES, run.stdout)
            self.assertEqual(len(set(lines)), EXPECTED_SCHEDULES, run.stdout)
            return run

    def test_worker_schedules(self):
        self._build_and_run(_c_compiler())

    @unittest.skipUnless(platform.system() == "Linux", "Linux compiler regression")
    def test_worker_links_with_non_pie_compiler_default(self):
        # The appended -fPIC must override -fno-pie for the Rust PIE link (#533).
        self._build_and_run([*_c_compiler(), "-fno-pie"])


if __name__ == "__main__":
    unittest.main()
