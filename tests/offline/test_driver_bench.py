# SPDX-License-Identifier: MIT
import argparse
from contextlib import ExitStack, contextmanager, nullcontext, redirect_stderr, redirect_stdout
import copy
import errno
import hashlib
import io
import os
import json
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, call, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

import benchmark_results_table as results_table
import cuda_driver_bench as cuda
import driver_bench as bench
import driver_bench_llm as llm


def capture(module, measurements, reps=5):
    driver = {"module": module, "nvrm_version": "580.178.04", "module_version": None,
              "kernel": "7.0.0", "device_name": "Test GPU", "cuda_driver_api": 12090}
    args = argparse.Namespace(repetitions=reps, timeout=30)
    results = {name: bench.metric(name, rows, bench.samples_requested(name, reps))
               for name, rows in measurements.items()}
    return bench.make_report(args, driver, results, [], None)


def samples(values, size=None):
    return [{"value": value, "bytes": size} for value in values]


def failed(code, count):
    return {"error": bench.error(code, "test", "cuda"), "count": count}


class HmmCuda(cuda.Cuda):
    """Run the kernel's byte patterns on the CPU at synchronization."""
    ordinal = 0
    pci_bdf = None

    def __init__(self, *, corrupt=None, fail_sync=None):
        self.events = []
        self.corrupt = corrupt
        self.fail_sync = fail_sync
        self.launches = 0

    def get(self, kind, name, *args):
        if name == "cuDeviceGetAttribute":
            return {88: 1, 100: 0}[args[0]]
        if name == "cuModuleGetFunction" and args[1] != b"increment":
            raise AssertionError(args)
        return 1

    def __call__(self, name, *args):
        if name == "cuLaunchKernel":
            self.launches += 1
            self.address = cuda.DEVICE_PTR.from_address(args[9][0]).value
            self.size = args[1] * args[4] * 4
            if self.size != cuda.MIB:
                raise AssertionError(self.size)
            self.events.append(("launch", self.size))
        elif name == "cuCtxSynchronize":
            if self.launches == self.fail_sync:
                raise cuda.CudaError(name, 999)
            data = cuda.C.string_at(self.address, self.size)
            self.events.append(("sync", data[0]))
            cuda.C.memmove(self.address, data.translate(bytes(range(1, 256)) + b"\0"), self.size)
            if self.launches == self.corrupt:
                cuda.C.memset(self.address + self.size - 1, 0, 1)


class DriverBenchTest(unittest.TestCase):
    def hmm_worker(self, cu, reps=1, warmup_clock=(0, 1)):
        output = io.StringIO()
        with (patch.object(cuda, "Cuda", return_value=cu),
              patch.object(cuda.time, "monotonic", side_effect=warmup_clock)):
            bench.worker("hmm_1_mib", 0, None, reps, output)
        return [json.loads(line) for line in output.getvalue().splitlines()]

    def test_hmm_times_three_synchronized_passes_per_fresh_mapping(self):
        cu = HmmCuda()
        ticks = iter([0, 10_000, 20_000, 22_000, 30_000, 36_000] * 4)
        mappings = []
        allocate, check = cuda.anonymous_mapping, cuda.verify_host_bytes

        def mapping(size):
            mappings.append(allocate(size))
            return mappings[-1]

        def clock():
            cu.events.append("clock")
            return next(ticks)

        def verify(host, size, expected):
            cu.events.append(("verify", expected))
            check(host, size, expected)

        with (patch.object(cuda, "anonymous_mapping", mapping), patch.object(cuda.time, "perf_counter_ns", clock),
              patch.object(cuda, "verify_host_bytes", verify)):
            rows = self.hmm_worker(cu, reps=2, warmup_clock=(0, 0.2, 0.5))
        self.assertEqual(len(mappings), 4)
        self.assertTrue(all(buffer.closed for buffer in mappings))
        launch = ("launch", cuda.MIB)
        self.assertEqual(cu.events, [
            "clock", launch, ("sync", 0), "clock",
            "clock", launch, ("sync", 1), "clock", ("verify", 2),
            "clock", launch, ("sync", 0xA5), "clock", ("verify", 0xA6),
        ] * 4)
        self.assertEqual(rows, [{"trial": {
            f"hmm_1_mib_{phase}_us": {"value": value, "bytes": cuda.MIB, "page_bytes": cuda.PAGE}
            for phase, value in (("first_touch", 10), ("retouch", 2), ("after_cpu_write", 6))
        }}] * 2)

    def test_hmm_excludes_unsupported_devices_before_context_creation(self):
        for attrs in ([0], [1, 1]):
            cu = Mock(device=0)
            cu.get.side_effect = attrs
            with self.subTest(attrs=attrs):
                self.assertEqual(self.hmm_worker(cu)[0]["error"]["code"], "unsupported")
                cu.context.assert_not_called()

    def test_hmm_discards_all_timings_when_any_pass_corrupts_the_last_byte(self):
        for launch in (4, 5, 6):
            with self.subTest(launch=launch):
                row, = self.hmm_worker(HmmCuda(corrupt=launch))
                for sample in row["trial"].values():
                    self.assertNotIn("value", sample)
                    self.assertEqual(sample["error"]["code"], "incorrect_data")

    def test_hmm_failed_drain_keeps_mapping_until_worker_exit(self):
        cu = HmmCuda(fail_sync=4)
        with patch.object(cuda, "ABANDONED_MAPPINGS", []) as retained:
            trial, failure = self.hmm_worker(cu, reps=2)
            self.assertEqual(failure["error"]["code"], "cuda_drain_failed")
            self.assertEqual(cu.launches, 4)
            buffer, = retained
            self.addCleanup(buffer.close)
            self.assertFalse(buffer.closed)
            self.assertTrue(all("error" in row for row in trial["trial"].values()))

    def test_hmm_interrupted_drain_retains_mapping(self):
        class InterruptedCuda(HmmCuda):
            def __init__(self, fails_drain):
                super().__init__()
                self.fails_drain = fails_drain
                self.sync_attempts = 0

            def __call__(self, name, *args):
                if name == "cuCtxSynchronize":
                    self.sync_attempts += 1
                    if self.sync_attempts == 1:
                        raise cuda.CudaError(name, 999) if self.fails_drain else KeyboardInterrupt()
                    if self.sync_attempts == 2 and self.fails_drain:
                        raise KeyboardInterrupt()
                return super().__call__(name, *args)

        for fails_drain in (False, True):
            with self.subTest(fails_drain=fails_drain):
                cu = InterruptedCuda(fails_drain)
                allocate = cuda.anonymous_mapping
                mappings = []

                def mapping(size):
                    buffer = allocate(size)
                    mappings.append(buffer)
                    self.addCleanup(buffer.close)
                    return buffer

                with (patch.object(cuda, "ABANDONED_MAPPINGS", []) as retained,
                      patch.object(cuda, "anonymous_mapping", mapping),
                      self.assertRaises(KeyboardInterrupt)):
                    self.hmm_worker(cu)
                self.assertEqual(cu.sync_attempts, 2)
                self.assertEqual(cu.launches, 1)
                buffer, = mappings
                self.assertEqual(buffer.closed, not fails_drain)
                self.assertEqual(retained, [buffer] if fails_drain else [])

    def test_hmm_migration_policy_and_comparison(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(bench, "MODULE_ROOT", Path(tmp)):
            for path, module, enabled, disabled in (
                    ("nvidia_uvm/parameters/uvm_disable_sam_migration", "nvidia", "N", "Y"),
                    ("nvidia_rs/parameters/uvm_hmm_migration", "nvidia_rs", "1", "0")):
                parameter = Path(tmp) / path
                parameter.parent.mkdir(parents=True)
                self.assertEqual(bench.hmm_migration(module), "unknown")
                for value, expected in ((enabled, "enabled"), (disabled, "disabled"), ("?", "unknown")):
                    parameter.write_text(value + "\n")
                    self.assertEqual(bench.hmm_migration(module), expected)
        name = "hmm_16_mib_first_touch_us"
        a, b = [capture(module, {name: samples([v] * 5, 16 * cuda.MIB)})
                for module, v in (("nvidia", 10), ("nvidia_rs", 5))]
        a["driver"]["hmm_migration"] = "enabled"
        b["driver"]["hmm_migration"] = "disabled"
        self.assertIn("HMM migration disabled", bench.compare(a, b))
        self.assertEqual(bench.metric_comparison(a, b, 5)[name], (None, "different workloads"))
        b["driver"]["hmm_migration"] = "enabled"
        self.assertEqual(bench.metric_comparison(a, b, 5)[name], (0.5, "better"))
        self.assertEqual(bench.share.identity(a["driver"], [])["hmm_migration"], "enabled")

    def test_hmm_runs_only_the_requested_size(self):
        args = bench.parse_args(["run", "--only", "hmm_1_mib", "--reps", "1"])
        driver = capture("nvidia", {})["driver"]
        events = [[{"identity": driver}], self.hmm_worker(HmmCuda())]
        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "execute_worker", side_effect=events) as worker,
              patch.object(bench, "hmm_migration", return_value="disabled"),
              patch.object(bench, "persistence_mode", return_value="unknown"), redirect_stdout(io.StringIO())):
            report = bench.run(args)
        bench.validate(report)
        self.assertEqual(worker.call_args_list, [call(args, "identity", 1), call(args, "hmm_1_mib", 1)])
        self.assertEqual(report["driver"]["hmm_migration"], "disabled")
        self.assertEqual(bench.HMM_SIZES.keys() & report["tests"].keys(), {"hmm_1_mib"})
        self.assertEqual(report["tests"]["hmm_1_mib"]["status"], "OK")

    def test_managed_untouched_times_allocation_and_free_separately(self):
        probe, size, metrics = bench.CASES["managed_untouched"]
        self.assertEqual(size, 64 * cuda.MIB)
        cu = Mock()
        cu.context.return_value = nullcontext()
        cu.get.return_value = 123
        samples = Mock()
        trial = Mock(side_effect=lambda **_: nullcontext(samples))

        with patch.object(cuda.time, "perf_counter_ns",
                          side_effect=[0, 20_000, 30_000, 45_000] * 2) as clock:
            cu.attach_mock(clock, "clock")
            probe(cu, 1, trial, size)

        self.assertEqual(trial.call_args_list, [call(warmup=True), call(warmup=False)])
        operations = [
            call.clock(),
            call.get(cuda.DEVICE_PTR, "cuMemAllocManaged", size, cuda.MEM_ATTACH_GLOBAL),
            call.clock(),
            call.clock(),
            call("cuMemFree_v2", 123),
            call.clock(),
        ]
        self.assertEqual(cu.mock_calls, [call.context()] + operations * 2)
        self.assertEqual(samples.call_args_list,
                         [call(metrics[0], 20, size), call(metrics[1], 15, size)] * 2)

    def test_managed_untouched_worker_keeps_allocation_on_free_failure(self):
        _, size, (alloc, free) = bench.CASES["managed_untouched"]
        cu = Mock()
        cu.context.return_value = nullcontext()
        cu.get.return_value = 123
        failure = cuda.ProbeError("free_failed", "cuMemFree_v2")
        cu.side_effect = [None, failure]
        output = io.StringIO()

        with patch.object(cuda, "Cuda", return_value=cu), patch.object(
                cuda.time, "perf_counter_ns", side_effect=[0, 20_000, 30_000, 45_000,
                                                           50_000, 70_000, 80_000]):
            bench.worker("managed_untouched", 0, None, 1, output)

        self.assertEqual(json.loads(output.getvalue())["trial"], {
            alloc: {"value": 20, "bytes": size},
            free: {"error": cuda.error_record(failure)},
        })

    def setUp(self):
        patcher = patch.object(bench, "command_output", return_value=None)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_stats_nearest_rank(self):
        self.assertIsNone(bench.stats([]))
        self.assertEqual(bench.stats([3]), dict(median=3, p95=3, min=3, max=3))
        self.assertEqual(bench.stats(list(range(20, 0, -1))),
                         dict(median=10.5, p95=19, min=1, max=20))
        self.assertEqual(bench.stats([5e-324] * 2)["median"], 5e-324)
        for value in (float("inf"), float("nan"), -1, 0, True, "5"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                bench.stats([value])

    def test_roundtrip_schema_and_failure_counts(self):
        name = "pinned_h2d_gbps"
        report = capture("nvidia_rs", {name: samples([5], 32 * cuda.MIB) + [failed(801, 4)]})
        parsed = json.loads(json.dumps(report, allow_nan=False))
        bench.validate(parsed)
        self.assertEqual(parsed["metrics"][name]["status"], "partial")
        self.assertEqual(parsed["metrics"][name]["trials"][1]["error"]["code"], 801)
        for key, value in (("requested", 1), ("direction", "lower"), ("stats", None)):
            damaged = copy.deepcopy(parsed)
            damaged["metrics"][name][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                bench.validate(damaged)
        parsed["schema"] = True
        with self.assertRaises(ValueError):
            bench.validate(parsed)

    def test_compare_directions_noise_and_unavailable(self):
        left = capture("nvidia", {
            "init_us": samples([10] * 5),
            "d2d_gbps": samples([20] * 5, 32),
            "warm_context_cycle_us": samples([8, 9, 10, 11, 12]),
            "module_load_us": [failed("opt_in_required", 1)],
            "vram_3072_mib_alloc_us": samples([20] * 5, 3072),
            "empty_kernel_submit_us": samples([10] * 5),
        })
        right = capture("nvidia_rs", {
            "init_us": samples([7] * 5),
            "d2d_gbps": samples([18] * 5, 32),
            "warm_context_cycle_us": samples([9, 10, 11, 12, 13]),
            "module_load_us": samples([1]),
            "vram_3072_mib_alloc_us": samples([10] * 5, 1536),
            "empty_kernel_submit_us": samples([7] * 4) + [failed(801, 1)],
        })
        report = bench.compare(left, right)
        self.assertIn("| Metric | A | B | Ratio | Verdict |", report)
        self.assertIn("| init_us | 10 us (p95 10 us) | 7 us (p95 7 us) | 0.700× | better |", report)
        self.assertIn("| 0.900× | worse |", report)
        self.assertIn("| 1.100× | within noise |", report)
        self.assertIn("skipped (cuda opt_in_required)", report)
        self.assertIn("| — | different workloads |", report)
        self.assertIn("| 0.700× | partial |", report)
        right["driver"]["kernel"] = "different kernel"
        self.assertNotIn("| better |", bench.compare(left, right))

    def test_compare_cli_uses_saved_json_with_different_reported_vram(self):
        vram = 3_920_000_000
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / f"{n}.json" for n in range(2)]
            for path, module, duration, reported_vram in zip(
                    paths, ("nvidia", "nvidia_rs"), (10, 5), (vram, vram * 99 // 100), strict=True):
                report = capture(module, {"init_us": samples([duration] * 5)})
                report["driver"].update(pci_device_id="10de:28ba", pci_bdf="0000:01:00.0",
                                        compute_capability=[8, 9], vram_bytes=reported_vram)
                path.write_text(json.dumps(report))
            result = subprocess.run([sys.executable, str(bench.SCRIPT), "compare", *paths],
                                    check=True, text=True, capture_output=True, timeout=5)
        self.assertIn("| 0.500× | better |", result.stdout)
        self.assertIn("1 better / 0 worse / 0 within noise / 0 unavailable", result.stdout)
        self.assertNotIn("different workloads", result.stdout)

    def test_combined_results_compare_equivalent_pci_id_spellings(self):
        stock = capture("nvidia", {"init_us": samples([40] * 5)})
        candidate = capture("nvidia_rs", {"init_us": samples([20] * 5)})
        stock["driver"]["pci_device_id"] = "10de:00ab"
        candidate["driver"]["pci_device_id"] = "10DE:00AB"
        bundles = [(Path("pair.json"), [stock, candidate], 5, None)]
        self.assertIn("0.500× better", results_table.render_combined(bundles))
        candidate["driver"]["pci_device_id"] = "10DE:00AC"
        self.assertIn("different workloads", results_table.render_combined(bundles))

    def test_compare_rejects_different_pci_device_ids(self):
        measurements = {"init_us": samples([10] * 5)}
        left = capture("nvidia", measurements)
        right = capture("nvidia_rs", measurements)
        left["driver"]["pci_device_id"] = "10de:28ba"
        right["driver"]["pci_device_id"] = "10de:28bb"
        self.assertIn("| — | different workloads |", bench.compare(left, right))

    def test_compare_tolerates_device_name_formatting(self):
        measurements = {"init_us": samples([10] * 5)}
        left = capture("nvidia", measurements)
        right = capture("nvidia_rs", measurements)
        right["driver"]["device_name"] = " test   gpu "
        self.assertIn("| 1.000× | within noise |", bench.compare(left, right))
        right["driver"]["device_name"] = "Other GPU"
        self.assertIn("| — | different workloads |", bench.compare(left, right))

    def test_compare_rejects_different_trial_page_sizes(self):
        name = "managed_gpu_first_touch_pages_per_s"
        left, right = (capture(module, {name: [dict(value=10, bytes=65536, page_bytes=page)] * 5})
                       for module, page in (("nvidia", 4096), ("nvidia_rs", 65536)))
        self.assertIn("| — | different workloads |", bench.compare(left, right))

    def test_second_context_failure_is_reported(self):
        class FakeCuda:
            def __init__(self, *args):
                self.created = 0
                self.destroyed = []

            def init(self):
                pass

            def create(self):
                self.created += 1
                if self.created % 2 == 0:
                    raise cuda.CudaError("cuCtxCreate_v2", 2)
                return self.created

            def own(self, stack, release, value):
                stack.callback(self.destroyed.append, value)

        fake = FakeCuda()
        output = io.StringIO()
        with patch.object(cuda, "Cuda", return_value=fake):
            bench.worker("multi_context", 0, "", 2, output)
        trials = [json.loads(line)["trial"] for line in output.getvalue().splitlines()]
        self.assertEqual(fake.destroyed, [1, 3])
        self.assertEqual(len(trials), 2)
        for trial in trials:
            failure = trial["context_2_create_us"]["error"]
            self.assertEqual(failure, {"source": "cuda", "code": 2, "operation": "cuCtxCreate_v2"})
            self.assertEqual(trial["context_3_create_us"]["error"]["code"], "prerequisite_failed")
            self.assertEqual(trial["context_3_create_us"]["error"]["cause"], failure)

    def test_timeout_preserves_samples_and_stops_next_worker(self):
        driver = capture("nvidia", {})["driver"]
        timeout = bench.error("timeout", "cold")
        events = [{"trial": {"init_us": samples([100])[0],
                             "init_first_context_us": samples([300])[0]}},
                  {"error": timeout}]
        args = argparse.Namespace(pci_bdf=None, device=0, expect_module="nvidia",
                                  repetitions=5, timeout=1, module_cycle=False, skip=[])
        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None), redirect_stdout(io.StringIO()),
              patch.object(bench, "execute_worker", return_value=events) as execute):
            result = bench.run(args)
        execute.assert_called_once_with(args, "cold", 1)
        self.assertEqual(result["stop"], timeout)
        self.assertEqual(result["metrics"]["init_us"]["status"], "partial")
        self.assertEqual(result["metrics"]["init_us"]["stats"]["median"], 100)
        self.assertEqual(result["metrics"]["warm_context_cycle_us"]["trials"][0]["error"]["code"],
                         "suite_stopped")
        bench.validate(result)

    def test_allocation_fallback_records_actual_size_and_cuda_error(self):
        class FakeCuda:
            def init(self):
                pass

            @contextmanager
            def context(self):
                yield None

            def own(self, stack, release, value):
                return value

            def alloc(self, size):
                if size > 32 * cuda.MIB:
                    raise cuda.CudaError("cuMemAlloc_v2", 2)
                return size

            def free_vram(self):
                return 32 * cuda.MIB + 7

            def fill(self, ptr, size, value, *owners):
                self.touched = size

            def __call__(self, name, ptr):
                self.freed = ptr

        fake = FakeCuda()
        output = io.StringIO()
        with patch.object(cuda, "Cuda", return_value=fake):
            bench.worker("vram_64_mib", 0, "", 1, output)
        rows = json.loads(output.getvalue())["trial"]
        alloc = rows["vram_64_mib_alloc_us"]
        self.assertEqual(alloc["bytes"], 32 * cuda.MIB)
        self.assertEqual(alloc["fallbacks"][0]["bytes"], 64 * cuda.MIB)
        self.assertEqual(alloc["fallbacks"][0]["error"]["code"], 2)
        self.assertEqual(fake.touched, 32 * cuda.MIB)
        self.assertEqual(fake.freed, 32 * cuda.MIB)

    def test_timeout_returns_for_a_sleeping_process(self):
        with self.assertRaises(subprocess.TimeoutExpired):
            bench.bounded([sys.executable, "-c", "import time; time.sleep(60)"], 0.1)

    def test_module_opt_in_precedes_any_module_command(self):
        args = argparse.Namespace(module_cycle=False)
        with patch.object(bench, "command_sample") as command:
            trials, failure = bench.module_cycle(args, "nvidia_rs")
            command.assert_not_called()
        self.assertEqual(trials, [])
        self.assertEqual(failure["code"], "opt_in_required")


    def test_parse_run_options_and_help(self):
        default = bench.parse_args(["run"])
        self.assertEqual((default.output, default.repetitions, default.timeout),
                         (Path("driver-bench.json"), 10, 120))
        args = bench.parse_args(["run", "--quick", "--only", "llm", "--only", "cold",
                                 "--skip", "cold", "--reps", "2", "--timeout", "150",
                                 "--pci-bdf", "0000:0A:00.0", "--no-download"])
        self.assertEqual((args.repetitions, args.timeout, args.llm_timeout), (2, 150, 150))
        self.assertEqual(args.pci_bdf, "0000:0a:00.0")
        self.assertTrue(args.offline)
        self.assertIsNone(bench.selection_reason(args, "llm_cuda"))
        self.assertIn("--skip", bench.selection_reason(args, "cold"))
        quick = bench.parse_args(["run", "--quick"])
        self.assertEqual(quick.repetitions, 3)
        for argv in (["--list"], ["run", "--list"], ["run", "--help"]):
            with self.subTest(argv=argv), redirect_stdout(io.StringIO()) as output:
                if "--help" in argv:
                    with self.assertRaises(SystemExit) as exc:
                        bench.main(argv)
                    self.assertEqual(exc.exception.code, 0)
                else:
                    self.assertEqual(bench.main(argv), 0)
            self.assertIn("prompt and generation speed", output.getvalue())
            self.assertIn("first context creation", output.getvalue())
            self.assertIn("opt-in with --llm, downloads ~2 GB and takes several minutes", output.getvalue())
        with redirect_stdout(io.StringIO()) as output, self.assertRaises(SystemExit):
            bench.main(["--help"])
        self.assertIn(bench.llm.OPT_IN_COST, output.getvalue())
        self.assertIn("--list --json", output.getvalue())

    def test_llm_and_hmm_are_off_by_default(self):
        reason = "not selected (opt-in: add --llm; downloads ~2 GB and takes several minutes)"
        for profile in ([], ["--quick"]):
            with (self.subTest(profile=profile), patch.object(bench, "driver_identity",
                  return_value=capture("nvidia", {})["driver"]),
                  patch.object(bench, "preflight", return_value=bench.error("missing_device_node", "test")),
                  patch.object(bench, "execute_worker") as worker, redirect_stdout(io.StringIO()) as output):
                args = bench.parse_args(["run", "--llm-backend", "both", *profile])
                report = bench.run(args)
                worker.assert_not_called()
            self.assertEqual(report["llm"], {})
            self.assertFalse(bench.HMM_SIZES.keys() & report["tests"].keys())
            for case in ("llm_cuda", "llm_vulkan"):
                self.assertEqual(report["tests"][case]["status"], "SKIP")
                self.assertEqual(report["tests"][case]["reason"], reason)
            self.assertIn(reason, output.getvalue())

    def test_llm_flag_includes_inference_in_both_profiles(self):
        for profile in ([], ["--quick"]):
            args = bench.parse_args(["run", "--llm", *profile])
            with self.subTest(profile=profile):
                for case in ("llm_cuda", "llm_vulkan", "cold"):
                    self.assertIsNone(bench.selection_reason(args, case))

    def test_skip_llm_overrides_enabling_flags(self):
        args = bench.parse_args(["run", "--llm", "--only", "llm", "--skip", "llm"])
        for case in ("llm_cuda", "llm_vulkan"):
            self.assertEqual(bench.selection_reason(args, case), "disabled by --skip")

    def test_run_without_a_home_directory(self):
        with (patch.dict(os.environ, {}, clear=True),
              patch.object(Path, "home", side_effect=RuntimeError("no home"))):
            for options in ([], ["--only", "smi"], ["--llm", "--skip", "llm"],
                            ["--llm", "--only", "cold"]):
                with self.subTest(options=options):
                    bench.parse_args(["run", *options])
            args = bench.parse_args(["run", "--only", "llm", "--cache-dir", "cache"])
            self.assertEqual(args.cache_dir, Path("cache").absolute())
            xdg = Path("xdg").absolute()
            with patch.dict(os.environ, {"XDG_CACHE_HOME": str(xdg)}):
                args = bench.parse_args(["run", "--llm"])
                self.assertEqual(args.cache_dir, xdg / "nvdriver-bench")
            with redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit) as exc:
                bench.parse_args(["run", "--llm"])
            self.assertEqual(exc.exception.code, 2)
            self.assertIn("use --cache-dir", stderr.getvalue())

    def test_json_test_catalogue(self):
        keys = {"name", "group", "description", "default", "needs_root", "unloads_driver",
                "downloads_bytes", "typical_seconds", "ask_user"}
        for argv in (["--list", "--json"], ["run", "--list", "--json"]):
            with (self.subTest(argv=argv), redirect_stdout(io.StringIO()) as output,
                  patch.object(bench, "run") as run):
                self.assertEqual(bench.main(argv), 0)
                run.assert_not_called()
            data = json.loads(output.getvalue())
            self.assertEqual([entry["name"] for entry in data], list(bench.TEST_HELP))
            for entry in data:
                self.assertTrue(keys <= entry.keys())
                self.assertIn(entry["default"], ("on", "opt-in"))
                if entry["default"] == "opt-in" or entry["unloads_driver"] or entry["needs_root"]:
                    self.assertTrue(entry["ask_user"].strip())
            by_name = {entry["name"]: entry for entry in data}
            for size in (1, 16, 64, 256):
                case = f"hmm_{size}_mib"
                self.assertEqual(by_name[case]["default"], "opt-in")
                self.assertEqual(bench.CASES[case][1], size * cuda.MIB)
            self.assertEqual(by_name["llm"]["default"], "opt-in")
            self.assertGreater(by_name["llm"]["downloads_bytes"], 0)
            self.assertTrue(by_name["module"]["unloads_driver"])
            self.assertIn("--pci-bdf only labels", by_name["module"]["ask_user"])
            self.assertIn("previously unbound", by_name["module"]["ask_user"])

    def test_noninteractive_capture_never_prompts(self):
        result = capture("nvidia", {"init_us": samples([100] * 5)})
        result["interrupted"] = False
        with (tempfile.TemporaryDirectory() as tmp, patch("sys.stdin", io.StringIO()),
              patch("builtins.input", side_effect=AssertionError("unexpected prompt")) as prompt,
              patch.object(bench, "run", return_value=result) as run, redirect_stdout(io.StringIO())):
            self.assertEqual(bench.main(["run", "--out", str(Path(tmp) / "capture.json")]), 0)
            args = run.call_args.args[0]
            self.assertEqual(bench.selection_reason(args, "llm_cuda"), bench.LLM_NOT_SELECTED)
            self.assertIn("--module-cycle", bench.selection_reason(args, "module"))
            prompt.assert_not_called()

    def test_reject_invalid_options_and_unconfirmed_module_cycle(self):
        for argv, uid in ((["--reps", "0"], 1000), (["--timeout", "nan"], 1000),
                          (["--only", "typo"], 1000), (["--module-cycle"], 0),
                          (["--module-cycle", "--yes"], 1000)):
            with (self.subTest(argv=argv), patch.object(bench.os, "geteuid", return_value=uid),
                  redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exc):
                bench.parse_args(["run", *argv])
            self.assertEqual(exc.exception.code, 2)
        with patch.object(bench.os, "geteuid", return_value=0):
            self.assertTrue(bench.parse_args(["run", "--module-cycle", "--yes"]).module_cycle)

    def test_run_prints_progress_summary_and_saves_json(self):
        driver = capture("nvidia", {})["driver"]
        trial = {"trial": {"init_us": samples([10])[0], "init_first_context_us": samples([20])[0]}}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "stock.json"
            with (patch.object(bench, "driver_identity", return_value=driver),
                  patch.object(bench, "preflight", return_value=None),
                  patch.object(bench, "check_health", return_value=None),
                  patch.object(bench, "execute_worker", side_effect=[[trial], [{"identity": driver}]]),
                  patch.object(bench, "persistence_mode", return_value="enabled") as mode,
                  redirect_stdout(io.StringIO()) as output):
                self.assertEqual(bench.main(["run", "--only", "cold", "--reps", "1", "--out", str(path)]), 0)
            mode.assert_called_once_with(None, query=True)
            data = json.loads(path.read_text())
        progress, summary = output.getvalue().split("\nSummary\n")
        self.assertRegex(progress, r"cold +OK +[0-9.]+s\n")
        self.assertRegex(progress, r"llm_cuda +SKIP +[0-9.]+s +not selected by --only")
        self.assertIn("init_us 10 us", summary)
        self.assertIn("JSON saved to", summary)
        self.assertEqual(data["metrics"]["init_us"]["stats"]["median"], 10)
        self.assertEqual(data["driver"]["persistence_mode"], "enabled")

    def test_failed_llm_worker_keeps_rates_but_cannot_pass_a_capture(self):
        driver = capture("nvidia", {})["driver"]
        rates = [{"llm": {"sample": ["pp512_tps", 200]}}, {"llm": {"sample": ["tg128_tps", 20]}}]
        failed = [{"error": bench.error("llm_failed", "completion", "llm")}]
        cleanup = [{"llm": {"output_sha256": "a" * 64}},
                   {"cleanup_error": bench.error(errno.EACCES, "llm_cuda", "cleanup")}]
        for tail, extra, rc, complete, partial in (
            (failed, [], 1, 0, 2),
            (failed, ["--only", "event"], 0, 1, 2),
            (cleanup, [], 0, 2, 0),
        ):
            events = {"identity": [{"identity": driver}], "llm_cuda": rates + tail,
                      "event": [{"trial": {"empty_stream_event_sync_us": samples([10])[0]}}]}
            with (self.subTest(tail=tail, extra=extra), tempfile.TemporaryDirectory() as tmp,
                  patch.object(bench, "driver_identity", return_value=driver.copy()),
                  patch.object(bench, "preflight", return_value=None),
                  patch.object(bench, "check_health", return_value=None),
                  patch.object(bench, "persistence_mode", return_value="unknown"),
                  patch.object(bench, "execute_worker",
                               side_effect=lambda _, case, reps, _events=events: _events[case]),
                  redirect_stdout(io.StringIO())):
                path = Path(tmp) / "capture.json"
                result = bench.main(["run", "--only", "llm", "--reps", "1", "--offline",
                                     "--out", str(path), *extra])
                report = json.loads(path.read_text())
                self.assertEqual(report["metrics"]["llm_cuda_tg128_tps"]["stats"]["median"], 20)
                self.assertEqual(result, rc)
                self.assertIs(report["passed"], rc == 0)
                table = bench.render_tables(report)
                self.assertIn(f"{complete} complete / {partial} partial /", table)
                self.assertEqual(table.count("(worker failed)"), partial)

    def test_interrupt_saves_partial_json(self):
        driver = capture("nvidia", {})["driver"]
        event = {"trial": {"init_us": samples([100])[0], "init_first_context_us": samples([300])[0]}}
        interrupts = [event, {"error": bench.error("interrupted", "cold")}]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "partial.json"
            with (patch.object(bench, "driver_identity", return_value=driver),
                  patch.object(bench, "preflight", return_value=None),
                  patch.object(bench, "execute_worker", return_value=interrupts),
                  redirect_stdout(io.StringIO()) as output):
                self.assertEqual(bench.main(["run", "--out", str(path)]), 130)
            report = json.loads(path.read_text())
        self.assertEqual(report["stop"]["code"], "interrupted")
        self.assertEqual(report["metrics"]["init_us"]["stats"]["median"], 100)
        self.assertNotIn("context", report["tests"])
        self.assertIn("interrupted by Ctrl-C", output.getvalue())

    def test_interrupt_during_progress_saves_completed_trial(self):
        driver = capture("nvidia", {})["driver"]
        trial = {"trial": {"init_us": samples([100])[0], "init_first_context_us": samples([300])[0]}}

        def print_progress(message, *args, **kwargs):
            if kwargs.get("flush") and message.startswith("cold "):
                raise KeyboardInterrupt

        with (tempfile.TemporaryDirectory() as tmp,
              patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "execute_worker", return_value=[trial]) as execute,
              patch.object(bench, "print", side_effect=print_progress, create=True)):
            path = Path(tmp) / "partial.json"
            self.assertEqual(bench.main(["run", "--reps", "1", "--out", str(path)]), 130)
            report = json.loads(path.read_text())
        self.assertEqual(report["metrics"]["init_us"]["stats"]["median"], 100)
        self.assertEqual(report["tests"]["cold"]["status"], "OK")
        self.assertEqual(execute.call_count, 1)

    def test_interrupt_while_reading_worker_results_recovers_complete_lines(self):
        args = bench.parse_args(["run"])
        event = {"trial": {"init_us": samples([100])[0]}}

        def bounded(argv, timeout, **kwargs):
            Path(argv[-2]).write_text(json.dumps(event) + "\n" + '{"incomplete":')
            return 0

        read_events = bench.read_worker_events
        attempts = iter([True, False])

        def interrupted_read(path):
            if next(attempts):
                raise KeyboardInterrupt
            return read_events(path)

        with (patch.object(bench, "bounded", side_effect=bounded),
              patch.object(bench, "read_worker_events", side_effect=interrupted_read)):
            self.assertEqual(bench.execute_worker(args, "cold", 1),
                             [event, {"error": bench.error("interrupted", "cold")}])

    def test_interrupt_during_metric_aggregation_or_pci_lookup_saves_partial_json(self):
        driver = capture("nvidia", {})["driver"]
        cold = {"trial": {"init_us": samples([100])[0], "init_first_context_us": samples([300])[0]}}
        context = {"trial": {"warm_context_create_us": samples([30])[0],
                             "warm_context_destroy_us": samples([30])[0],
                             "warm_context_cycle_us": samples([60])[0]}}
        metric = bench.metric
        for stage in ("metric", "pci_ids"):
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as tmp:
                interrupt = stage == "metric"

                def aggregate(name, trials, reps):
                    nonlocal interrupt
                    if interrupt and name == "warm_context_cycle_us":
                        interrupt = False
                        raise KeyboardInterrupt
                    return metric(name, trials, reps)

                with (patch.object(bench, "driver_identity", return_value=driver.copy()),
                      patch.object(bench, "preflight", return_value=None),
                      patch.object(bench, "check_health", return_value=None),
                      patch.object(bench, "execute_worker",
                                   side_effect=[[cold], [{"identity": driver}], [context]]),
                      patch.object(bench, "metric", side_effect=aggregate),
                      patch.object(bench, "pci_ids", return_value={},
                                   side_effect=KeyboardInterrupt if stage == "pci_ids" else None),
                      redirect_stdout(io.StringIO())):
                    path = Path(tmp) / "partial.json"
                    self.assertEqual(bench.main(["run", "--reps", "1", "--only", "cold",
                                                 "--only", "context", "--out", str(path)]), 130)
                report = json.loads(path.read_text())
                self.assertTrue(report["interrupted"])
                self.assertEqual(report["metrics"]["init_us"]["stats"]["median"], 100)
                self.assertEqual(report["metrics"]["warm_context_cycle_us"]["stats"]["median"], 60)
                self.assertEqual(report["tests"]["cold"]["status"], "OK")
                self.assertEqual(report["tests"]["context"]["status"], "PARTIAL" if stage == "metric" else "OK")

    def test_llm_parent_cleans_staging_on_timeout_and_interrupt(self):
        for failure, code in ((subprocess.TimeoutExpired("worker", 1), "timeout"),
                              (KeyboardInterrupt(), "interrupted")):
            with self.subTest(code=code), tempfile.TemporaryDirectory() as tmp:
                cache = Path(tmp) / "cache"
                args = bench.parse_args(["run", "--cache-dir", str(cache)])

                def bounded(argv, timeout, _cache=cache, _failure=failure, **kwargs):
                    stage = Path(json.loads(argv[-1])["staging_dir"])
                    self.assertEqual(stage.parent, _cache)
                    (stage / "partial-build").mkdir()
                    (_cache / "artifact.part").write_text("download")
                    raise _failure

                with patch.object(bench, "bounded", side_effect=bounded):
                    events = bench.execute_worker(args, "llm_cuda", 1)
                self.assertEqual(events, [{"error": bench.error(code, "llm_cuda")}])
                self.assertEqual([path.name for path in cache.iterdir()], ["artifact.part"])

    def test_worker_cleanup_failure_preserves_capture_and_primary_failure(self):
        driver = capture("nvidia", {})["driver"]
        temporary_directory = tempfile.TemporaryDirectory
        for failure, code in ((None, None), (subprocess.TimeoutExpired("worker", 1), "timeout"),
                              (KeyboardInterrupt(), "interrupted")):
            with self.subTest(code=code), temporary_directory() as tmp:
                args = bench.parse_args(["run", "--reps", "1", "--only", "cold", "--only", "llm",
                                         "--cache-dir", tmp])

                @contextmanager
                def directory(**kwargs):
                    with temporary_directory(**kwargs) as path:
                        yield path
                    if kwargs.get("prefix") == ".worker-":
                        raise PermissionError(errno.EACCES, "staging cleanup denied")

                def bounded(argv, timeout, _failure=failure, **kwargs):
                    case = argv[3]
                    if case == "cold":
                        event = {"trial": {"init_us": samples([100])[0],
                                           "init_first_context_us": samples([300])[0]}}
                    elif case == "identity":
                        event = {"identity": driver}
                    else:
                        event = {"llm": {"sample": ["load_ms", 200]}}
                    Path(argv[-2]).write_text(json.dumps(event) + "\n")
                    if case == "llm_cuda" and _failure:
                        raise _failure
                    return 0

                with (patch.object(bench, "driver_identity", return_value=driver.copy()),
                      patch.object(bench, "preflight", return_value=None),
                      patch.object(bench, "check_health", return_value=None),
                      patch.object(bench.tempfile, "TemporaryDirectory", side_effect=directory),
                      patch.object(bench, "bounded", side_effect=bounded),
                      redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as stderr):
                    report = bench.run(args)
                bench.validate(report)
                self.assertEqual(report["metrics"]["init_us"]["stats"]["median"], 100)
                self.assertEqual(report["metrics"]["llm_cuda_load_ms"]["stats"]["median"], 200)
                self.assertIn("staging cleanup denied", stderr.getvalue())
                self.assertIn({"case": "llm_cuda", **bench.error(errno.EACCES, "llm_cuda", "cleanup")},
                              report["worker_errors"])
                self.assertEqual(report["stop"], bench.error(code, "llm_cuda") if code else None)

    def test_cold_tools_run_before_cuda_identity(self):
        for case, bdf in (("smi", "0000:03:00.0"), ("vulkan", None)):
            with self.subTest(case=case):
                driver = capture("nvidia", {})["driver"]
                argv = ["run", "--only", case, "--gpu-state", "cold", "--reps", "1"]
                if bdf:
                    argv += ["--pci-bdf", bdf]
                args = bench.parse_args(argv)
                calls = Mock()
                calls.identity.return_value = [{"identity": {**driver, "pci_bdf": bdf}}]
                calls.sample.return_value = samples([15])[0]
                with (patch.object(bench, "driver_identity", return_value=driver),
                      patch.object(bench, "preflight", return_value=None),
                      patch.object(bench, "check_health", return_value=None),
                      patch.object(bench, "persistence_mode", return_value="unknown"),
                      patch.object(bench.shutil, "which", return_value=True),
                      patch.object(bench, "command_sample", calls.sample),
                      patch.object(bench, "execute_worker", calls.identity), redirect_stdout(io.StringIO())):
                    result = bench.run(args)
                self.assertEqual([call[0] for call in calls.mock_calls], ["sample", "identity"])
                command = calls.sample.call_args.args[0]
                self.assertEqual(command, [*bench.TOOLS[case], *(("-i", bdf) if bdf else ())])
                self.assertEqual(result["metrics"][f"{case}_wall_us"]["stats"]["median"], 15)

    def test_cold_smi_auto_selects_only_single_bound_gpu(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {}, clear=True):
            root = Path(tmp)
            module = root / "modules" / "nvidia"
            module.mkdir(parents=True)
            args = bench.parse_args(["run", "--only", "smi"])
            with patch.object(bench, "PCI_DEVICES", root):
                for bdf, expected in (("0000:01:00.0", "0000:01:00.0"), ("0000:02:00.0", None)):
                    driver = root / bdf / "driver"
                    driver.mkdir(parents=True)
                    (driver / "module").symlink_to(module)
                    self.assertEqual(bench.cold_smi_bdf(args, "nvidia"), expected)

    def test_module_recovery_has_its_own_budget_and_health_guard(self):
        health_error = bench.error("kernel_health", "kernel taint check")
        for post_unload, remaining in ((None, 30), (None, 0), (health_error, 30)):
            with self.subTest(post_unload=post_unload, remaining=remaining), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "nvidia" / "holders").mkdir(parents=True)
                (root / "nvidia/drivers/pci:nvidia").mkdir(parents=True)
                (root / "nvidia/refcnt").write_text("0\n")
                args = argparse.Namespace(module_cycle=True, yes=True, repetitions=1, deadline=40, timeout=40)

                def command_sample(argv, name, timeout, _remaining=remaining):
                    if argv[0] == "modprobe" and _remaining and timeout < 12:
                        return {"error": bench.error("timeout", name)}
                    return samples([20])[0]

                with (patch.object(bench, "MODULE_ROOT", root), patch.object(bench.os, "geteuid", return_value=0),
                      patch.object(bench.shutil, "which", return_value=True),
                      patch.object(bench, "loaded_module", return_value="nvidia"),
                      patch.object(bench, "running_build", return_value="ABC"),
                      patch.object(bench, "installed_build", return_value="ABC"),
                      patch.object(bench, "running_build_id", return_value=b"id"),
                      patch.object(bench, "live_parameters", return_value=[]),
                      patch.object(bench, "module_loader", return_value=Path("/lib/modules/nvidia.ko")),
                      patch.object(bench, "permissive_module_policy", return_value=True),
                      patch.object(bench, "installed_build_id", return_value=b"id"),
                      patch.object(bench, "health_problem", return_value=None),
                      patch.object(bench, "check_health", side_effect=[None, post_unload]),
                      patch.object(bench.time, "monotonic", side_effect=[0, 40 - remaining]),
                      patch.object(bench, "command_sample", side_effect=command_sample) as command):
                    trials, problem = bench.module_cycle(args, "nvidia")
                self.assertEqual(trials[0]["module_unload_us"], samples([20])[0])
                if post_unload:
                    self.assertEqual(command.call_count, 1)
                    self.assertEqual(problem["cause"], post_unload)
                    self.assertIn("driver was unloaded", bench.describe(problem))
                else:
                    self.assertIsNone(problem)
                    command.assert_called_with(["modprobe", "--first-time", "nvidia"],
                                               "module_load_us", max(remaining, 10))

    def test_full_cold_samples_with_teardown_error_compare_as_partial(self):
        class FakeCuda:
            pci_bdf = None

            def entry(self, name):
                pass

            def __call__(self, name, arg):
                pass

            def select_device(self):
                pass

            @contextmanager
            def context(self):
                yield
                raise cuda.CudaError("cuCtxDestroy_v2", 999)

        output = io.StringIO()
        with patch.object(cuda, "Cuda", return_value=FakeCuda()):
            bench.worker("cold", 0, "", 1, output)
        trial, terminal = (json.loads(line) for line in output.getvalue().splitlines())
        self.assertEqual(terminal["error"]["operation"], "cuCtxDestroy_v2")
        baseline = capture("nvidia", {name: samples([row["value"] * 2])
                                      for name, row in trial["trial"].items()}, reps=1)
        measured = capture("nvidia_rs", {name: [row] for name, row in trial["trial"].items()}, reps=1)
        self.assertEqual(set(bench.metric_comparison(baseline, measured, 5).values()), {(0.5, "better")})
        measured["worker_errors"].append({"case": "cold", **terminal["error"]})
        self.assertEqual(set(bench.metric_comparison(baseline, measured, 5).values()), {(0.5, "partial")})

    def test_device_ordinal_must_fit_cuda_int(self):
        for ordinal in (-1, cuda.MAX_DEVICE_ORDINAL + 1, 4294967296):
            with (self.subTest(ordinal=ordinal), redirect_stderr(io.StringIO()),
                  self.assertRaises(SystemExit)):
                bench.parse_args(["run", "--device", str(ordinal)])
        self.assertEqual(bench.parse_args(["run", "--device", str(cuda.MAX_DEVICE_ORDINAL)]).device,
                         cuda.MAX_DEVICE_ORDINAL)

    def test_cuda_fill_drains_before_releasing_owners(self):
        class FakeCuda(cuda.Cuda):
            def __init__(self, drain_fails):
                self.drain_fails = drain_fails
                self.operations = []

            def __call__(self, name, *args):
                self.operations.append(name)
                if name == "cuCtxSynchronize" and (self.drain_fails or self.operations.count(name) == 1):
                    raise cuda.CudaError(name, 999)

        for drain_fails in (False, True):
            with self.subTest(drain_fails=drain_fails):
                cu = FakeCuda(drain_fails)
                with self.assertRaises(cuda.ProbeError if drain_fails else cuda.CudaError):
                    with ExitStack() as context, ExitStack() as allocation:
                        context.callback(cu, "cuCtxDestroy_v2")
                        allocation.callback(cu, "cuMemFree_v2")
                        cu.fill(1, 4, 0, context, allocation)
                expected = ["cuMemsetD8_v2", "cuCtxSynchronize", "cuCtxSynchronize"]
                if not drain_fails:
                    expected.extend(["cuMemFree_v2", "cuCtxDestroy_v2"])
                self.assertEqual(cu.operations, expected)

    def test_transfer_drains_before_releasing_owners(self):
        class FakeCuda(cuda.Cuda):
            device = 0

            def __init__(self, drain_fails):
                self.drain_fails = drain_fails
                self.operations = []

            def get(self, *args):
                return 1

            def entry(self, name):
                pass

            def fill(self, *args):
                pass

            def __call__(self, name, *args):
                self.operations.append(name)
                if name == "cuCtxSynchronize" and (self.drain_fails or self.operations.count(name) == 1):
                    raise cuda.CudaError(999, name)

        for mode, copy_op in (("d2d", "cuMemcpyDtoD_v2"), ("pageable", "cuMemcpyHtoD_v2")):
            for drain_fails in (False, True):
                with self.subTest(mode=mode, drain_fails=drain_fails):
                    cu = FakeCuda(drain_fails)
                    with (patch.object(cuda, "TRANSFER_BYTES", 4),
                          self.assertRaises(cuda.ProbeError if drain_fails else cuda.CudaError)):
                        cuda.transfer(cu, 1, Mock(return_value=nullcontext(Mock())), mode)
                    expected = [copy_op, "cuCtxSynchronize", "cuCtxSynchronize"]
                    if not drain_fails:
                        expected += ["cuMemFree_v2"] * (2 if mode == "d2d" else 1) + ["cuCtxDestroy_v2"]
                    self.assertEqual(cu.operations, expected)

    def test_failed_stream_drain_stops_before_next_launch(self):
        class FakeCuda(cuda.Cuda):
            pci_bdf = None
            ordinal = 0

            def __init__(self):
                self.operations = []

            def create(self, flags):
                return 1

            def get(self, kind, name, *args):
                return 1

            def __call__(self, name, *args):
                self.operations.append(name)
                if (name == "cuStreamSynchronize" and self.operations.count(name) == 2
                        or name == "cuCtxSynchronize"):
                    raise cuda.CudaError(name, 999)

        cu = FakeCuda()
        output = io.StringIO()
        with patch.object(cuda, "Cuda", return_value=cu):
            bench.worker("launch", 0, "", 3, output)
        self.assertEqual(cu.operations[-1], "cuCtxSynchronize")
        self.assertEqual(cu.operations.count("cuLaunchKernel"), 2)
        trial, failure = (json.loads(line) for line in output.getvalue().splitlines())
        self.assertIn("value", trial["trial"]["empty_kernel_submit_us"])
        self.assertEqual(failure["error"]["code"], "cuda_drain_failed")
        self.assertEqual(failure["error"]["cause"],
                         {"source": "cuda", "operation": "cuStreamSynchronize", "code": 999})

    def test_cuda_setup_failure_is_actionable(self):
        for failure, message in ((bench.error("libcuda_unavailable", "load libcuda.so.1"),
                                  "Install the driver userspace library"),
                                 (bench.error(100, "cuInit", "cuda"), "No usable CUDA GPU found")):
            cases = [{"error": failure}]
            driver = capture("nvidia", {})["driver"]
            args = bench.parse_args(["run", "--only", "cold"])
            with (self.subTest(failure=failure), patch.object(bench, "driver_identity", return_value=driver),
                  patch.object(bench, "preflight", return_value=None),
                  patch.object(bench, "execute_worker", return_value=cases) as execute,
                  redirect_stdout(io.StringIO()) as output):
                report = bench.run(args)
            execute.assert_called_once_with(args, "cold", 1)
            self.assertEqual(report["stop"], failure)
            self.assertIn(message, output.getvalue())

    def test_compare_llm_rates_and_output_digest(self):
        metric = "llm_cuda_pp512_tps"
        left = capture("nvidia", {metric: samples([200] * 5)})
        right = capture("nvidia_rs", {metric: samples([220] * 5)})
        for report, digest in ((left, "a" * 64), (right, "b" * 64)):
            report["llm"] = {"cuda": {"output_sha256": digest, "model": {"sha256": "c" * 64}}}
        compared = bench.compare(left, right)
        self.assertIn(f"| {metric} | 200 tokens/s", compared)
        self.assertIn("| 1.100× | better |", compared)
        self.assertIn("output differs", compared)
        note = " ".join(llm.DISCLAIMER)
        self.assertEqual(compared.count(note), 1)
        self.assertLess(compared.index(f"| {metric} |"), compared.index(note))
        right["llm"]["cuda"]["model"]["sha256"] = "d" * 64
        self.assertIn("different workloads", bench.compare(left, right))

    def test_compare_never_ranks_llm_load_time(self):
        names = ("llm_cuda_load_ms", "llm_vulkan_load_ms")
        left = capture("nvidia", {name: samples([100]) for name in names}, reps=1)
        right = capture("nvidia_rs", {name: samples([250]) for name in names}, reps=1)
        # A finished warmup read cannot prove the page cache state during the timed load.
        for run in (left, right):
            run["llm"] = {backend: {"page_cache_warmup_done": True} for backend in ("cuda", "vulkan")}
        rows = bench.metric_comparison(left, right, bench.DEFAULT_MIN_EFFECT)
        self.assertEqual(rows, dict.fromkeys(names, (None, "not comparable")))
        tables = bench.compare(left, right)
        self.assertIn("100 ms", tables)
        self.assertIn("250 ms", tables)
        self.assertIn("shown but not ranked", tables)

    def test_llm_run_prints_disclaimer_once_for_both_backends(self):
        args = bench.parse_args(["run", "--only", "llm", "--llm-backend", "both"])
        driver = capture("nvidia", {})["driver"]

        def execute(_, case, reps):
            if case == "identity":
                return [{"identity": driver}]
            return [{"llm": {"page_cache_warmup_done": True, "page_cache_warmup_s": 0.25}}]

        with (patch.object(bench, "driver_identity", return_value=driver),
              patch.object(bench, "preflight", return_value=None),
              patch.object(bench, "check_health", return_value=None),
              patch.object(bench, "execute_worker", side_effect=execute),
              redirect_stdout(io.StringIO()) as output):
            report = bench.run(args)
        self.assertEqual(output.getvalue().count("\n".join(llm.DISCLAIMER)), 1)
        self.assertEqual(set(report["llm"]), {"cuda", "vulkan"})
        for backend in report["llm"].values():
            self.assertIs(backend["page_cache_warmup_done"], True)
            self.assertEqual(backend["page_cache_warmup_s"], 0.25)

    def test_llm_reset_samples_discards_cache_warmup_metadata(self):
        metadata = {}
        trials = bench.llm_results("llm_cuda", [
            {"page_cache_warmup_done": True, "page_cache_warmup_s": 0.25},
            {"runtime": "release", "output_sha256": "a" * 64},
            {"sample": ["load_ms", 100]},
            {"reset_samples": True},
            {"runtime": "cuda-source"},
            {"sample": ["pp512_tps", 200]},
        ], metadata)
        self.assertEqual(metadata, {"runtime": "cuda-source"})
        self.assertEqual(trials, {"llm_cuda_pp512_tps": samples([200])})

    def test_human_units_and_incomplete_sample_count(self):
        for value, unit, expected in (
            (107300, "us", "107 ms"), (1.234e6, "us", "1.23 s"),
            (12.345, "GB/s", "12.3 GB/s"), (1800, "pages/s", "1.8 k pages/s"),
            (2.3456e6, "pages/s", "2.35 M pages/s"), (0.01, "ms", "10 us"),
            (850, "us", "850 us"), (999999, "us", "1 s"),
        ):
            with self.subTest(value=value, unit=unit):
                self.assertEqual(bench.human_value(value, unit), expected)
        rows = samples([107000, 107100, 107300, 107500, 107600])
        self.assertEqual(bench.cell(bench.metric("init_us", rows, 5)), "107 ms (p95 108 ms)")
        self.assertEqual(bench.cell(bench.metric("init_us", rows[:-1] + [failed(801, 1)], 5)),
                         "107 ms (p95 108 ms, 4/5)")

    def test_effect_floor_and_p95_spread(self):
        vram = "vram_3072_mib_first_touch_us"
        d2h = "pageable_d2h_gbps"
        d2d = "d2d_gbps"
        a = capture("nvidia", {vram: samples([100000] * 5), d2h: samples([20] * 5),
                               d2d: samples([20] * 4 + [25])})
        b = capture("nvidia_rs", {vram: samples([100300] * 5), d2h: samples([19.7] * 5),
                                  d2d: samples([22] * 5)})
        table = bench.compare(a, b)
        self.assertIn("| 1.003× | within noise |", table)
        self.assertIn("| 0.985× | within noise |", table)
        self.assertIn("| 1.100× | within noise |", table)
        table = bench.compare(a, b, min_effect=0)
        self.assertIn("| 1.003× | worse |", table)
        self.assertIn("| 0.985× | worse |", table)
        self.assertIn("| 1.100× | within noise |", table)
        self.assertEqual(bench.parse_args(["compare", "a", "b", "--min-effect", "0.3"]).min_effect, 0.3)
        for value in ("-1", "nan", "inf"):
            with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                bench.parse_args(["compare", "a", "b", "--min-effect", value])

    def test_compare_large_latency_regression_exceeds_spread_threshold(self):
        name = "warm_context_cycle_us"
        left = capture("nvidia", {name: samples([993] * 4 + [1040])})
        right = capture("nvidia_rs", {name: samples([52900] * 4 + [107000])})
        self.assertEqual(bench.metric_comparison(left, right, 5)[name][1], "worse")

    def test_compare_nearby_medians_can_be_within_spread(self):
        name = "warm_context_cycle_us"
        left = capture("nvidia", {name: samples([100] * 5)})
        for median in (150, 200):
            with self.subTest(median=median):
                right = capture("nvidia_rs", {name: samples([median] * 4 + [400])})
                self.assertEqual(bench.metric_comparison(left, right, 5)[name][1], "within noise")

    def test_compare_large_bandwidth_regression_exceeds_spread_threshold(self):
        name = "d2d_gbps"
        left = capture("nvidia", {name: samples([10] * 5, 32)})
        right = capture("nvidia_rs", {name: samples([0.2] * 4 + [12], 32)})
        self.assertEqual(bench.metric_comparison(left, right, 5)[name][1], "worse")
        self.assertEqual(bench.metric_comparison(left, right, 99)[name][1], "within noise")

    def test_effect_floor_is_inclusive_in_both_directions(self):
        name = "warm_context_cycle_us"
        left = capture("nvidia", {name: samples([98, 99, 100, 101, 102])})
        for limit, median, expected in ((15, 114, "within noise"), (15, 115, "within noise"),
                                        (15, 116, "worse"), (41, 58, "better"),
                                        (41, 59, "within noise"), (41, 60, "within noise")):
            with self.subTest(limit=limit, median=median):
                right = capture("nvidia_rs", {name: samples(range(median - 2, median + 3))})
                self.assertEqual(bench.metric_comparison(left, right, limit)[name][1], expected)

    def test_p95_gap_includes_decimal_ties_at_the_ratio_limit(self):
        name = "warm_context_cycle_us"
        left = capture("nvidia", {name: samples([0.1] * 5)})
        for median, p95, expected in ((0.2, 0.3, "within noise"), (0.2, 0.299, "worse"),
                                      (0.201, 0.31, "worse")):
            with self.subTest(median=median, p95=p95):
                right = capture("nvidia_rs", {name: samples([median] * 4 + [p95])})
                self.assertEqual(bench.metric_comparison(left, right, 0)[name][1], expected)

    def test_compare_orders_mixed_samples_by_decimal_value(self):
        name = "warm_context_cycle_us"
        k = 10**18
        # The float is stored as k+128 but its decimal representation is k+100.
        middle = 1.0000000000000001e18
        for rank, baseline, values in (
            ("median", 110, [k + 110, middle, k + 120]),
            ("p95", 75, [k + 80, k + 85, k + 90, k + 110, middle]),
        ):
            with self.subTest(rank=rank):
                n = len(values)
                left = capture("nvidia", {name: samples([k + baseline] * n)}, reps=n)
                right = capture("nvidia_rs", {name: samples(values)}, reps=n)
                bench.validate(left)
                bench.validate(right)
                self.assertEqual(bench.metric_comparison(left, right, 0)[name][1], "within noise")

    def test_compare_even_samples_keeps_the_exact_midpoint(self):
        name = "warm_context_cycle_us"
        left = capture("nvidia", {name: samples([102.4] * 4)}, reps=4)
        for upper, expected in ((110.64, "within noise"), (110.641, "worse")):
            with self.subTest(upper=upper):
                right = capture("nvidia_rs", {name: samples([102.4, 104.4, upper, upper])}, reps=4)
                self.assertEqual(bench.metric_comparison(left, right, 5)[name][1], expected)

    def test_group_order_and_ranked_summary(self):
        names = [bench.metric_names(cases[0])[0] for cases in bench.GROUPS.values()]
        extra = list(bench.metric_names("vram_3072_mib"))
        names.extend(extra)
        a = capture("nvidia", {name: samples([10] * 5) for name in names})
        b = capture("nvidia_rs", {name: samples([10 * (len(names) - index)] * 5)
                                 for index, name in enumerate(names)})
        table = bench.compare(a, b)
        headings = [line[4:] for line in table.splitlines() if line.startswith("### ")]
        self.assertEqual(headings, list(bench.GROUPS))
        counts = bench.verdict_counts(bench.metric_comparison(a, b, 5))
        self.assertEqual(sum(counts.values()), len(names))
        self.assertIn(bench.counts_text(counts), table)
        rows = {f"test_{index}": (ratio, "worse")
                for index, ratio in enumerate((2, 0.2, 1.1, 1.5, 4, 0.1))}
        self.assertEqual(bench.biggest_changes(rows, "worse", set()),
                         "test_5 (0.100×), test_1 (0.200×), test_4 (4.000×), "
                         "test_0 (2.000×), test_3 (1.500×)")

    def test_persistence_lookup_and_startup_footnote(self):
        bdf = "0000:05:00.0"
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / bdf
            directory.mkdir()
            (directory / "information").write_text("Model: Test GPU\nPersistence Mode: Disabled\n")
            with (patch.object(bench, "GPU_INFORMATION", Path(tmp)),
                  patch.object(bench.shutil, "which", return_value="nvidia-smi"),
                  patch.object(bench, "command_output", return_value="Enabled") as query):
                self.assertEqual(bench.persistence_mode(bdf, query=True), "enabled")
                query.assert_called_once_with(
                    ["nvidia-smi", "--query-gpu=persistence_mode", "--format=csv,noheader", "-i", bdf], 5)
                query.return_value = "N/A"
                self.assertEqual(bench.persistence_mode(bdf, query=True), "disabled")
                query.reset_mock()
                self.assertEqual(bench.persistence_mode(None, query=False), "disabled")
                self.assertEqual(bench.persistence_mode("0000:06:00.0", query=False), "unknown")
                query.assert_not_called()
        with patch.object(bench, "command_output", return_value="nvidia-persiste /usr/bin/nvidia-persistenced"):
            self.assertIs(bench.persistenced_running(), True)
        measurements = {name: samples([10] * 5) for name in bench.COLD_METRICS | {"d2d_gbps"}}
        a, b = (capture(module, measurements) for module in ("nvidia", "nvidia_rs"))
        a["driver"].update(persistence_mode="disabled", gpu_state="cold", nvidia_persistenced=False)
        b["driver"].update(persistence_mode="enabled", nvidia_persistenced=True)
        table = bench.compare(a, b)
        for name in bench.COLD_METRICS:
            self.assertIn(f"| {name} [1] |", table)
        self.assertNotIn("| d2d_gbps [1]", table)
        self.assertIn("initial GPU state initialized", table)
        b["driver"].update(persistence_mode="disabled", nvidia_persistenced=False, gpu_state="cold")
        table = bench.compare(a, b)
        self.assertNotIn("[1]", table)
        self.assertNotIn("Bracketed numbers", table)
        b["driver"]["gpu_state"] = "initialized"
        self.assertIn("[1]", bench.compare(a, b))

    def test_bar1_invalid_attribute_is_a_readable_skip(self):
        for status in (cuda.INVALID_VALUE, cuda.NOT_SUPPORTED, None):
            cu = Mock()
            cu.get.return_value = 0
            if status:
                cu.get.side_effect = cuda.CudaError("cuDeviceGetAttribute", status)
            with patch.object(cuda, "Cuda", return_value=cu):
                output = io.StringIO()
                bench.worker("bar1", 0, None, 1, output)
            cu.get.assert_called_once_with(cuda.INT, "cuDeviceGetAttribute", 152, cu.device)
            cu.context.assert_not_called()
            problem = json.loads(output.getvalue())["error"]
            self.assertEqual(problem["code"], "bar1_unsupported")
            self.assertIn("not supported by this CUDA/driver", bench.describe(problem))

    def test_sharing_scrubs_raw_metadata_and_renders_field_report(self):
        secret = ("GPU-b97868b4-39cb-4d5c-b2bd-0ab5af60d25e", "SN-884432", "host-private",
                  "private-alice", "/home/private-alice/models", "10.0.0.201",
                  "fe80::1234", "a2:be:ff:11:23:45", "0000:03:00.0", "private-model.gguf")
        stock = capture("nvidia", {"init_us": samples([100000] * 5)})
        run = capture("nvidia_rs", {"init_us": samples([107300] * 5),
                                    "bar1_cpu_read_gbps": [failed("bar1_unsupported", 5)]})
        for item in (stock, run):
            item["driver"].update(
                device_name="RTX 500 Ada Laptop GPU " + secret[2], gpu_uuid=secret[0], serial=secret[1],
                hostname=secret[2], username=secret[3], pci_bdf=secret[8], pci_device_id="10de:28ba",
                compute_capability=[8, 9], vram_bytes=4 * 1024**3, persistence_mode="enabled",
                nvidia_persistenced=True, distro="Ubuntu", distro_version="24.04")
            item["tool"] = {"version": "3", "git_commit": "abcdef123456", "date": "20261215", "host": secret[2]}
            item["settings"].update(only=["cold"], llm_model=secret[4], mac=secret[7], ip=secret[6])
            item["llm"] = {"cuda": {"output_sha256": "a" * 64,
                                   "model": {"sha256": "b" * 64, "name": secret[9]},
                                   "runtime": {"tag": "b13304", "origin": "local",
                                               "version": f"version: 13304 (abcdef1)\n{secret[4]}"}}}
            item["worker_errors"].append({"case": "llm_cuda", **bench.error(
                "llm_failed", " ".join(secret), "llm")})
        stock["tool"]["git_commit"] = None
        stock["driver"].update(persistence_mode="disabled", nvidia_persistenced=False, gpu_state="cold")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a, b = root / "a.json", root / "b.json"
            a.write_text(json.dumps(stock))
            b.write_text(json.dumps(run))
            single, paired = root / "single", root / "paired"
            suggested = []
            for args, directory in (([b], single), ([a, b], paired)):
                with redirect_stdout(io.StringIO()) as notice:
                    self.assertEqual(bench.main(["report", *map(str, args), "--out-dir", str(directory),
                                                 "--field-report"]), 0)
                self.assertIn("Review the files before sharing", notice.getvalue())
                report = (directory / "report.md").read_text()
                data = (directory / "result.json").read_text()
                field = (directory / "field-report-benchmark.md").read_text()
                for text in (report, data, field):
                    for value in secret:
                        self.assertNotIn(value, text)
                self.assertTrue(field.startswith("## Benchmark\n"))
                for line in field.splitlines():
                    if line != line.rstrip():
                        self.assertRegex(line, r"^(?:\*\*(?:Run|A|B|Largest regressions)\*\* · |"
                                               r"Benchmark tool |Module version |persistence |A = ).*\S {2}$")
                self.assertNotIn("git `unknown`", field)
                self.assertIn("--reps 5 --only cold", field)
                self.assertIn("persistence enabled", field)
                link = re.search(r"\[Benchmark result.json\]\(\.\./(benchmarks/results/ada/"
                                 r"rtx-500-ada-laptop-gpu-20261215-[0-9a-f]{8}\.json)\)\n$", field)
                self.assertTrue(link)
                self.assertIn(f"Suggested repository path: {link[1]}.", notice.getvalue())
                suggested.append(link[1])
                self.assertIn("10de:28ba", data)
                self.assertIn("107300", data)
                self.assertEqual(len(json.loads(data)["runs"]), len(args))
            self.assertEqual(len(set(suggested)), 2)
            self.assertIn("| Metric | Result |", (single / "report.md").read_text())
            single_field = (single / "field-report-benchmark.md").read_text()
            known_tool = "Benchmark tool 3 · git `abcdef123456`  \n"
            self.assertIn(known_tool, single_field)
            self.assertIn("no stock baseline", single_field)
            self.assertIn("1 complete / 0 partial / 1 unavailable", single_field)
            self.assertNotIn("Bracketed numbers", single_field)
            paired_field = (paired / "field-report-benchmark.md").read_text()
            self.assertIn("\nBenchmark tool 3  \n", paired_field)
            self.assertIn(known_tool, paired_field)
            self.assertIn("0 better / 1 worse / 0 within noise / 1 unavailable", paired_field)
            self.assertIn("output matches", paired_field)
            legend = "Bracketed numbers point to notes below the tables."
            self.assertIn(f"Values are median (p95). Ratio is B/A. Minimum effect is 5%.\n\n{legend}\n",
                          paired_field)
            self.assertEqual(paired_field.count(legend), 1)
            self.assertIn("| init_us [1] |", paired_field)
            self.assertIn("\n[1] Persistence or initialization may differ", paired_field)

            destination = root / "index" / "ada"
            destination.mkdir(parents=True)
            (destination / "single.json").write_text((single / "result.json").read_text())
            (destination / "paired.json").write_text((paired / "result.json").read_text())
            self.assertEqual(results_table.main(["--results-dir", str(destination.parent)]), 0)
            summary = (destination.parent / "SUMMARY.md").read_text()
            self.assertEqual(summary.count("| RTX 500 Ada Laptop GPU | ada |"), 3)
            self.assertIn("| 0 | 1 | 0 | [B](ada/paired.json) |", summary)
            self.assertIn("| [single](ada/single.json) |", summary)
            self.assertFalse((destination.parent / "COMBINED.md").exists())

    def test_report_checks_all_output_paths_before_replacing_existing_report(self):
        run = capture("nvidia_rs", {"init_us": samples([40] * 5)})
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "capture.json"
            source.write_text(json.dumps(run))
            report = root / "report.md"
            report.write_text("previous report\n")
            blocked = root / "result.json"
            blocked.mkdir()
            with redirect_stdout(io.StringIO()) as stdout, redirect_stderr(io.StringIO()) as stderr:
                status = bench.main(["report", str(source), "--out-dir", directory])
            self.assertEqual(status, 1)
            self.assertEqual(stdout.getvalue(), "")
            self.assertIn("report output is a directory", stderr.getvalue())
            self.assertEqual(report.read_text(), "previous report\n")
            self.assertTrue(blocked.is_dir())

    def test_sharing_report_replaces_links_without_truncating_their_targets(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            root = Path(tmp)
            source = root / "input.json"
            original = json.dumps(capture("nvidia", {"init_us": samples([100] * 5)}))
            source.write_text(original)
            other = root / "other"
            other.write_text("unchanged")
            (root / "report.md").symlink_to(other)
            os.link(source, root / "field-report-benchmark.md")
            self.assertEqual(bench.main(["report", str(source), "--field-report", "--out-dir", tmp]), 0)
            self.assertEqual(source.read_text(), original)
            self.assertEqual(other.read_text(), "unchanged")
            self.assertFalse((root / "report.md").is_symlink())

    def test_field_report_without_llm(self):
        measurements = {"init_us": samples([100] * 5)}
        run = capture("nvidia_rs", {**measurements, "llm_cuda_tg128_tps": [
            {"error": bench.error("user_skipped", bench.LLM_NOT_SELECTED), "count": 5}]})
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a, b = root / "stock.json", root / "nvdriver.json"
            a.write_text(json.dumps(capture("nvidia", measurements)))
            b.write_text(json.dumps(run))
            for sources in ([a], [b], [a, b]):
                with self.subTest(sources=sources), redirect_stdout(io.StringIO()):
                    self.assertEqual(bench.main(["report", *map(str, sources), "--field-report",
                                                 "--out-dir", tmp]), 0)
                    field = (root / "field-report-benchmark.md").read_text()
                    self.assertIn("LLM test: not run (opted out)", field)
                    self.assertNotIn("### LLM", field)
                    self.assertNotIn("llm_cuda_tg128_tps", field)
                    self.assertNotIn(llm.DISCLAIMER[0], field)
                    self.assertIn("| init_us |", field)
                    self.assertNotIn("--llm --llm-backend", field)
            result = (root / "result.json").read_text()
            self.assertIn(bench.LLM_NOT_SELECTED, result)
            stock = capture("nvidia", {**measurements, "llm_cuda_tg128_tps": samples([30] * 5)})
            a.write_text(json.dumps(stock))
            with redirect_stdout(io.StringIO()):
                self.assertEqual(bench.main(["report", str(a), str(b), "--field-report",
                                             "--out-dir", tmp]), 0)
            field = (root / "field-report-benchmark.md").read_text()
            self.assertIn("B · LLM test: not run (opted out)", field)
            self.assertIn("| llm_cuda_tg128_tps |", field)
            self.assertEqual(field.count("--llm --llm-backend cuda"), 1)
            result = json.loads((root / "result.json").read_text())
            self.assertFalse(result["runs"][0]["settings"]["llm"])

    def test_sharing_report_renders_legacy_llm_capture_and_preserves_new_metadata(self):
        metric = "llm_cuda_tg128_tps"
        load = "llm_cuda_load_ms"
        baseline = capture("nvidia", {metric: samples([30] * 5), load: samples([100])})
        candidate = capture("nvidia_rs", {metric: samples([33] * 5), load: samples([250])})
        cache = {"page_cache_warmup_done": True, "page_cache_warmup_s": 0.5}
        for run in (baseline, candidate):
            run["llm"] = {"cuda": {"output_sha256": "a" * 64}}
        candidate["llm"]["cuda"].update(cache)
        compared = bench.compare(baseline, candidate)
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            root = Path(tmp)
            a, b = root / "stock.json", root / "nvdriver.json"
            a.write_text(json.dumps(baseline))
            b.write_text(json.dumps(candidate))
            self.assertEqual(bench.main(["report", str(a), str(b), "--field-report", "--out-dir", tmp]), 0)
            for report in (compared, (root / "report.md").read_text(),
                           (root / "field-report-benchmark.md").read_text()):
                note = " ".join(llm.DISCLAIMER)
                self.assertEqual(report.count(note), 1)
                self.assertLess(report.index(f"| {metric} |"), report.index(note))
                self.assertIn("| 1.100× | better |", report)
                self.assertIn("output matches", report)
                self.assertIn(f"| {load} | 100 ms (p95 100 ms) | 250 ms (p95 250 ms) | — | not comparable [1] |",
                              report)
                self.assertIn("[1] " + bench.LLM_LOAD_CACHE_NOTE, report)
                self.assertIn("1 better / 0 worse / 0 within noise / 1 unavailable", report)
                self.assertIn("**Largest regressions** · none", report)
            old, new = json.loads((root / "result.json").read_text())["runs"]
            for key, value in cache.items():
                self.assertNotIn(key, old["llm"]["cuda"])
                self.assertEqual(new["llm"]["cuda"][key], value)
            bundles = [(Path("result.json"), *results_table.read_bundle(root / "result.json"))]
            summary = results_table.render(root, bundles)
            self.assertIn("| 1 | 0 | 0 | [B](result.json) |", summary)
            self.assertIn(bench.LLM_LOAD_CACHE_NOTE, summary)
            combined = results_table.render_combined(bundles)
            self.assertIn(f"<th>{load}</th><td>100 ms</td><td>250 ms</td>"
                          "<td>not comparable <sup>[1]</sup></td>", combined)
            self.assertIn("1. " + bench.LLM_LOAD_CACHE_NOTE, combined)

    def test_field_report_result_link_override(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "capture.json"
            source.write_text(json.dumps(capture("nvidia_rs", {"init_us": samples([100] * 5)})))
            out = root / "share"
            link = "./test-gpu.json"
            with redirect_stdout(io.StringIO()):
                self.assertEqual(bench.main(["report", str(source), "--out-dir", str(out),
                                             "--field-report", "--result-link", link]), 0)
            field = (out / "field-report-benchmark.md").read_text()
            self.assertTrue(field.endswith(f"[Benchmark result.json]({link})\n"))

    def test_summary_labels_incomplete_headlines_per_run(self):
        name = "pinned_h2d_gbps"
        full = samples([5] * 5, 32 * cuda.MIB)
        partial = samples([5], 32 * cuda.MIB) + [failed(801, 4)]
        worker = {"case": "pinned", **bench.error(999, "transfer", "cuda")}

        def summary(*runs):
            for run in runs:
                bench.validate(run)
            bundle = (Path("capture.json"), runs, bench.DEFAULT_MIN_EFFECT, None)
            text = results_table.render(Path("."), [bundle])
            return [line for line in text.splitlines() if "](capture.json)" in line]

        single = capture("nvidia_rs", {name: partial})
        self.assertIn("| 5 GB/s (partial 1/5) |", summary(single)[0])
        single["worker_errors"].append(worker)
        self.assertIn("| 5 GB/s (partial 1/5) (worker failed) |", summary(single)[0])

        stock = capture("nvidia", {name: full})
        candidate = capture("nvidia_rs", {name: full, "pageable_d2h_gbps": [failed(801, 5)]})
        stock["worker_errors"].append(dict(worker, source="cleanup"))
        candidate["worker_errors"].append(worker)
        first, second = summary(stock, candidate)
        self.assertIn("| 5 GB/s |", first)
        self.assertIn("| 5 GB/s (worker failed) | — |", second)
        self.assertEqual(second.count("worker failed"), 1)
        self.assertIn("| 0 | 0 | 0 |", second)
        self.assertIn("[B](capture.json)", second)

    def test_shared_results_keep_visible_and_pre_redaction_mismatches(self):
        rate = "llm_cuda_tg128_tps"
        stock = capture("nvidia", {"init_us": samples([100] * 5), rate: samples([30] * 5)})
        candidate = capture("nvidia_rs", {"init_us": samples([50] * 5), rate: samples([60] * 5)})
        for run in (stock, candidate):
            run["driver"]["pci_device_id"] = "10de:2207"
            run["llm"] = {"cuda": {"model": {"sha256": "a" * 64}}}
        saved = bench.comparison_context(stock, candidate)
        bundle = {"schema": 1, "runs": [stock, candidate], "comparison": saved}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "pair.json"

            def check(better):
                path.write_text(json.dumps(bundle))
                bundles = list(results_table.read_bundles(root))
                self.assertIn(f"| {better} | 0 | 0 | [B](pair.json) |", results_table.render(root, bundles))
                combined = results_table.render_combined(bundles)
                self.assertEqual(combined.count("× better"), better)
                if better < 2:
                    self.assertIn("different workloads", combined)

            check(2)
            with self.subTest(mismatch="model"):
                candidate["llm"]["cuda"]["model"]["sha256"] = "b" * 64
                check(1)  # Only the CUDA startup timing still matches.
            with self.subTest(mismatch="device"):
                candidate["driver"]["pci_device_id"] = "10de:2206"
                check(0)
            with self.subTest(mismatch="redacted PCI address"):
                candidate["driver"]["pci_device_id"] = "10de:2207"
                saved["hardware_mismatch"] = True
                check(0)

    def test_combined_results_include_paired_gpus_and_unavailable_reasons(self):
        good_stock = capture("nvidia", {
            "init_us": samples([10_000] * 10),
            "vram_64_mib_alloc_us": samples([100] * 10, 64 * cuda.MIB),
            "small_alloc_idle_us": samples([10] * 10),
            "pinned_h2d_gbps": samples([20] * 10, 32 * cuda.MIB),
            "bar1_cpu_read_gbps": [{"error": bench.error("bar1_unsupported", "BAR1 DMA-BUF mmap"), "count": 10}],
            "managed_gpu_first_touch_pages_per_s": samples([2_000_000] * 10),
            "hmm_16_mib_first_touch_us": samples([20_000] * 10, 16 * cuda.MIB),
            "empty_kernel_submit_us": samples([10] * 10),
            "smi_wall_us": samples([40_000] * 10),
            "llm_cuda_tg128_tps": samples([40] * 10),
        }, reps=10)
        good_candidate = capture("nvidia_rs", {
            "init_us": samples([1_590] * 10),
            "pinned_h2d_gbps": samples([10] * 10, 32 * cuda.MIB),
            "bar1_cpu_read_gbps": good_stock["metrics"]["bar1_cpu_read_gbps"]["trials"],
            "managed_gpu_first_touch_pages_per_s": samples([2_001_000] * 10),
            "hmm_16_mib_first_touch_us": samples([30_000] * 10, 16 * cuda.MIB),
            "empty_kernel_submit_us": samples([8] * 5) + [failed(999, 5)],
            "llm_cuda_tg128_tps": samples([55] * 10),
        }, reps=10)
        failing_stock = capture("nvidia", {
            "init_us": samples([1_000] * 5),
            "warm_context_create_us": samples([100] * 5),
        })
        context_error = {"error": bench.error(999, "cuCtxCreate_v2", "cuda"), "count": 5}
        failing_candidate = capture("nvidia_rs", {
            "init_us": [context_error],
            "warm_context_create_us": [context_error],
        })
        single = capture("nvidia_rs", {"vulkan_wall_us": samples([100] * 5)})
        single["driver"]["device_name"] = "Single-run GPU"
        for run in (good_stock, good_candidate):
            run["driver"].update(device_name="Ada Test GPU", compute_capability=[8, 9])
        for run in (failing_stock, failing_candidate):
            run["driver"].update(device_name="Pascal Test GPU", compute_capability=[6, 1])

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bundles = {
                "a-pascal.json": [failing_stock, failing_candidate],
                "z-ada.json": [good_candidate, good_stock],
                "single.json": [single],
            }
            for path, runs in bundles.items():
                bundle = {"schema": 1, "runs": runs}
                if path == "z-ada.json":
                    bundle["comparison"] = {"hardware_mismatch": False, "llm_mismatches": ["cuda"]}
                (root / path).write_text(json.dumps(bundle))

            args = ["--results-dir", str(root), "--combined"]
            self.assertEqual(results_table.main(args), 0)
            combined = (root / "COMBINED.md").read_text()
            self.assertIn("Single-run GPU", (root / "SUMMARY.md").read_text())
            self.assertNotIn("Single-run GPU", combined)
            self.assertNotIn("vulkan_wall_us", combined)
            self.assertEqual(combined.count("<table>"), 1)
            self.assertLess(combined.index("Ada Test GPU (ada)"), combined.index("Pascal Test GPU (pascal)"))
            self.assertEqual(combined.count("<th>stock</th><th>nvidia_rs</th><th>delta</th>"), 2)
            groups = [combined.index(f'<th colspan="7">{title}</th>') for title in bench.GROUPS]
            self.assertEqual(groups, sorted(groups))
            self.assertNotIn("p95", combined)
            self.assertIn("<td>10 ms</td><td>1.59 ms</td><td>0.159× better</td>", combined)
            self.assertIn("<td>0.500× worse</td>", combined)
            self.assertIn("<td>2 M pages/s</td><td>2 M pages/s</td><td>1.000× noise</td>", combined)
            self.assertIn("<td>1 ms</td><td>n/a <sup>[1]</sup></td><td>n/a <sup>[1]</sup></td>", combined)
            self.assertIn("1. CUDA context creation failed (cuda error 999)", combined)
            self.assertEqual(combined.count("CUDA context creation failed"), 1)
            self.assertIn("skipped: BAR1 DMA-BUF mmap not supported", combined)
            self.assertIn("partial 5/10 samples", combined)
            self.assertIn("different workloads", combined)
            self.assertIn("missing measurement", combined)
            llm_row = next(line for line in combined.splitlines() if "<th>llm_cuda_tg128_tps</th>" in line)
            self.assertEqual(llm_row.count("n/a <sup>"), 6)
            self.assertLess(combined.index(llm_row), combined.index(" ".join(llm.DISCLAIMER)))
            self.assertEqual(results_table.main(args), 0)
            self.assertEqual((root / "COMBINED.md").read_text(), combined)


class LlamaBenchTest(unittest.TestCase):
    BENCH_ROWS = [
        {"n_prompt": 512, "n_gen": 0, "avg_ts": 205, "samples_ts": [200, 210]},
        {"n_prompt": 0, "n_gen": 128, "avg_ts": 21, "samples_ts": [20, 22]},
    ]

    def test_llama_bench_json_samples(self):
        self.assertEqual(llm.parse_llama_bench(json.dumps(self.BENCH_ROWS), 2),
                         {"pp512_tps": [200, 210], "tg128_tps": [20, 22]})
        for rows in (self.BENCH_ROWS[:1], self.BENCH_ROWS * 2,
                     [{**self.BENCH_ROWS[0], "samples_ts": [0, 2]}, self.BENCH_ROWS[1]]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                llm.parse_llama_bench(json.dumps(rows), 2)

    def test_measure_extracts_only_greedy_output(self):
        # b13304 cli-context.cpp writes both turns. completion.cpp prints two
        # final newlines in addition to the optional end-of-generation marker.
        log = ("load_tensors: offloaded 29/29 layers to GPU\n"
               "load_tensors:        CUDA0 model buffer size =  1062.00 MiB\n"
               "llama_perf_context_print:        load time =     250.50 ms")
        frame = f"User:\n{llm.PROMPT}\n\nAssistant:\n"
        file_help = "--single-turn\n--output-file FNAME"
        cases = (
            ("llama-cli", file_help, frame + "Assistant: answer\n\n", "Assistant: answer", None),
            ("llama-cli", file_help, "Assistant:\nanswer\n\n", "answer", None),
            ("llama-cli", file_help, "Assistant:\nanswer [end of text]\n\n\n", "answer [end of text]", None),
            ("llama-cli", file_help, frame + "[end of text]\n\n", None, "no greedy output"),
            ("llama-cli", file_help, frame + "\n\n", None, "no greedy output"),
            ("llama-cli", file_help, f"User:\n{llm.PROMPT}\n\n", None, "no assistant turn"),
            ("llama-cli", file_help, None, None, "did not write its output file"),
            ("llama-cli", "--no-conversation", "answer\n", "answer", None),
            ("llama-cli", "--single-turn", "answer\n", "answer", None),
            ("llama-cli", "--no-conversation", "answer [end of text]\n\n\n", "answer", None),
            ("llama-cli", "--no-conversation", " [end of text]\n\n\n", None, "no greedy output"),
            ("llama-completion", "", "answer [end of text]\n\n\n", "answer", None),
            ("llama-completion", "", "answer [end of text]\n\n", "answer [end of text]", None),
            ("llama-completion", "", "[end of text]\n\n", None, "no greedy output"),
            ("llama-completion", "", "[end of text] [end of text]\n\n\n", None, "no greedy output"),
            ("llama-completion", "", " [end of text]\n\n\n", None, "no greedy output"),
            ("llama-completion", "", "\n\n", None, "no greedy output"),
        )
        with tempfile.TemporaryDirectory() as tmp:
            model = Path(tmp) / "test.gguf"
            model.touch()
            for binary, help_text, raw, expected, failure in cases:
                with self.subTest(binary=binary, help_text=help_text, failure=failure):
                    runtime = llm.Runtime(Path("llama-bench"), Path(binary), (), llm.TAG, "release")
                    events = []

                    def command(argv, *, env, gpu, _runtime=runtime, _help_text=help_text, _raw=raw):
                        if "--version" in argv:
                            return "version: b13304", ""
                        if argv[0] == _runtime.bench:
                            return json.dumps(self.BENCH_ROWS), log
                        if "--help" in argv:
                            return _help_text, ""
                        if "--output-file" in argv:
                            if _raw is not None:
                                Path(argv[argv.index("--output-file") + 1]).write_text(_raw)
                            return "terminal UI", log
                        return _raw, log

                    if failure:
                        with self.assertRaisesRegex(RuntimeError, failure):
                            llm.measure(runtime, "cuda", {"ordinal": 0, "free_bytes": 1 << 40},
                                        model, 0, {"repetitions": 2}, command, events.append)
                        self.assertFalse(any("output_sha256" in event for event in events))
                        self.assertEqual(sum("sample" in event for event in events), 4)
                    else:
                        llm.measure(runtime, "cuda", {"ordinal": 0, "free_bytes": 1 << 40},
                                    model, 0, {"repetitions": 2}, command, events.append)
                        self.assertIn({"output_sha256": hashlib.sha256(expected.encode()).hexdigest()}, events)

    def test_offline_missing_artifact_names_its_url(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(llm, "urlopen") as request:
            with self.assertRaises(llm.Skip) as exc:
                llm.fetch("model", Path(tmp), True, Mock())
            self.assertIn(llm.MANIFEST["model"].url, str(exc.exception))
            request.assert_not_called()

    def test_inference_uses_the_verified_model_even_if_the_cache_changes(self):
        content = b"original"
        pin = llm.Artifact("model.gguf", "https://example.invalid", len(content),
                           hashlib.sha256(content).hexdigest())
        with (tempfile.TemporaryDirectory() as tmp, patch.dict(llm.MANIFEST, {"model": pin}),
              patch.dict(os.environ, LLAMA_MODEL=""), patch.object(llm, "local_runtime", return_value=None),
              patch.object(llm, "release_runtime"),
              patch.object(llm, "measure") as measure):
            for key in ("cuda", "cudart"):
                (Path(tmp) / llm.MANIFEST[key].name).touch()
            cache = Path(tmp) / pin.name
            cache.write_bytes(content)
            cache.chmod(0o664)
            options = {"cache_dir": tmp, "offline": True, "llama_bin": None, "llm_model": None}
            gpu = {"free_bytes": 4 * 1024 * llm.MIB, "compute_capability": [8, 6]}

            def emit(event):
                if "model" in event:
                    self.assertTrue(event["model"]["verified"])
                    cache.write_bytes(b"modified")

            def check(runtime, backend, device, model, *args):
                self.assertEqual(model.read_bytes(), content)

            measure.side_effect = check
            for source in (None, str(cache)):
                with self.subTest(source=source):
                    cache.write_bytes(content)
                    measure.reset_mock()
                    llm.run_llm("cuda", gpu, dict(options, llm_model=source), Mock(), emit)
                    measure.assert_called_once()
                    self.assertFalse(measure.call_args.args[3].exists())

    def test_download_resume_and_hash_failure(self):
        content = b"abcdef"
        pin = llm.Artifact("fake.gguf", "https://example.invalid/fake.gguf", len(content),
                           hashlib.sha256(content).hexdigest())

        class Response(io.BytesIO):
            status = 206
            headers = {"Content-Range": "bytes 3-5/6"}

        with (tempfile.TemporaryDirectory() as tmp, patch.dict(llm.MANIFEST, {"model": pin}),
              patch.object(llm, "urlopen", return_value=Response(b"def")) as request,
              redirect_stderr(io.StringIO())):
            cache = Path(tmp)
            part = cache / "fake.gguf.part"
            part.write_bytes(content[:3])
            path, record = llm.fetch("model", cache, False, Mock())
            self.assertEqual(request.call_args.args[0].get_header("Range"), "bytes=3-")
            self.assertEqual(path.read_bytes(), content)
            self.assertFalse(part.exists())
            self.assertTrue(record["verified"])
            path.unlink()
            part.write_bytes(b"123456")
            with self.assertRaisesRegex(RuntimeError, "SHA-256 mismatch"):
                llm.fetch("model", cache, False, Mock())
            self.assertFalse(part.exists())
            self.assertFalse(path.exists())

    def test_short_download_remains_resumable_for_pinned_artifacts(self):
        class Response(io.BytesIO):
            def __init__(self, body, status, headers):
                super().__init__(body)
                self.status = status
                self.headers = headers

        for size in (6, None):
            for resumed in (False, True):
                with self.subTest(size=size, resumed=resumed), tempfile.TemporaryDirectory() as tmp:
                    cache = Path(tmp)
                    digest = hashlib.sha256(b"abcdef").hexdigest()
                    pin = llm.Artifact("source.tar.gz", "https://example.invalid/source", size, digest)
                    part = cache / (pin.name + ".part")
                    if resumed:
                        part.write_bytes(b"ab")
                        response = Response(b"cd", 206, {"Content-Range": "bytes 2-5/6"})
                    else:
                        response = Response(b"abcd", 200, {"Content-Length": "6"})
                    finish = Response(b"ef", 206, {"Content-Range": "bytes 4-5/6"})
                    with (patch.dict(llm.MANIFEST, {"source": pin}),
                          patch.object(llm, "urlopen", side_effect=[response, finish]) as request,
                          redirect_stderr(io.StringIO())):
                        report = Mock()
                        with self.assertRaisesRegex(llm.Skip, "short download"):
                            llm.fetch("source", cache, False, report)
                        self.assertEqual(part.read_bytes(), b"abcd")
                        self.assertFalse((cache / pin.name).exists())
                        report.assert_not_called()
                        final, _ = llm.fetch("source", cache, False, report)
                    self.assertEqual(final.read_bytes(), b"abcdef")
                    self.assertEqual(request.call_args.args[0].get_header("Range"), "bytes=4-")

    def test_vulkan_override_requires_physical_match_before_accepting_samples(self):
        gpu = {"device_name": "NVIDIA Test GPU", "pci_bdf": "0000:03:00.0"}
        runtime = llm.Runtime(Path("llama-bench"), Path("llama-completion"), (), llm.TAG, "local")
        listing = "  Vulkan1: NVIDIA Test GPU (4096 MiB, 3800 MiB free)"

        def model_log(bdf):
            return (f"llama_prepare_model_devices: using device Vulkan1 (NVIDIA Test GPU) ({bdf}) - 3800 MiB free\n"
                    "llama_model_load: offloaded 29/29 layers to GPU\n"
                    "Vulkan1 model buffer size = 1024.00 MiB")
        for bdf in ("0000:02:00.0", "unknown id", "0000:03:00.0"):
            with self.subTest(bdf=bdf), patch.dict(os.environ, {"LLAMA_VULKAN_DEVICE": "Vulkan1"}):
                command = Mock(side_effect=[(listing, ""), ("version: 13304", ""),
                                            (json.dumps(self.BENCH_ROWS), model_log(bdf)),
                                            ("generated text", model_log(bdf))])
                events = []
                args = (runtime, "vulkan", gpu, Path("test.gguf"), 0, {"repetitions": 2}, command, events.append)
                if bdf == gpu["pci_bdf"]:
                    llm.measure(*args)
                    self.assertTrue(any("sample" in event for event in events))
                    self.assertTrue(any("output_sha256" in event for event in events))
                else:
                    with self.assertRaisesRegex(llm.Skip, "PCI address"):
                        llm.measure(*args)
                    self.assertFalse(any("sample" in event for event in events))

    def test_model_cache_warmup_reads_all_chunks_before_load_and_tolerates_read_errors(self):
        runtime = llm.Runtime(Path("llama-bench"), Path("llama-completion"), (), llm.TAG, "local")
        log = "llama_model_load: offloaded 29/29 layers to GPU\nCUDA0 model buffer size = 1062.00 MiB"
        with tempfile.TemporaryDirectory() as tmp:
            model = Path(tmp) / "test.gguf"
            for readable in (True, False):
                with self.subTest(readable=readable):
                    reader = Mock(wraps=io.BytesIO(b"x" * (llm.MIB + 1)))
                    if not readable:
                        reader.read.side_effect = [b"x" * llm.MIB, PermissionError()]
                    events = []

                    def command(argv, *, env, gpu, _reader=reader, _readable=readable, _events=events):
                        if "--version" in argv:
                            self.assertFalse(_reader.read.called)
                            return "version: b13304", ""
                        self.assertEqual(_reader.read.call_count, 3 if _readable else 2)
                        self.assertIs(_events[1]["page_cache_warmup_done"], _readable)
                        return (json.dumps(self.BENCH_ROWS) if argv[0] == runtime.bench else "answer", log)

                    stream = Mock()
                    stream.__enter__ = Mock(return_value=reader)
                    stream.__exit__ = Mock(return_value=False)
                    with (patch.object(Path, "open", return_value=stream) as open_model,
                          redirect_stderr(io.StringIO()) as stderr):
                        llm.measure(runtime, "cuda", {"ordinal": 0, "free_bytes": 2 * 1024 * llm.MIB},
                                    model, 0, {"repetitions": 2}, command, events.append)
                    open_model.assert_called_once_with("rb")
                    self.assertEqual([call.args for call in reader.read.call_args_list],
                                     [(llm.MIB,)] * (3 if readable else 2))
                    self.assertIs(events[1]["page_cache_warmup_done"], readable)
                    self.assertGreaterEqual(events[1]["page_cache_warmup_s"], 0)
                    self.assertEqual(stderr.getvalue(), "")

    def test_unpinned_artifact_is_removed_without_download(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            pin = llm.Artifact("source.tar.gz", "https://example.invalid/source", None, None)
            final, part = cache / pin.name, cache / (pin.name + ".part")
            final.write_bytes(b"unverified source")
            part.write_bytes(b"partial")
            recorder = Mock()
            with (patch.dict(llm.MANIFEST, {"source": pin}),
                  patch.object(llm, "urlopen") as request):
                with self.assertRaisesRegex(RuntimeError, "no pinned SHA-256"):
                    llm.fetch("source", cache, False, recorder)
            self.assertFalse(final.exists())
            self.assertFalse(part.exists())
            recorder.assert_not_called()
            request.assert_not_called()

    def test_cuda_source_build_verifies_archive_and_uses_digest_cache(self):
        source = llm.MANIFEST["source"]
        self.assertEqual(source.size, 41118327)
        self.assertEqual(source.sha256, "cc53715c61b890da95071f42ce35d8dcb923e7bcc64f9116d91ddf6531644b52")

        def executables(directory):
            directory.mkdir(parents=True)
            for name in ("llama-bench", "llama-completion"):
                (directory / name).touch(mode=0o755)

        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp)
            staging = cache / "staging"
            staging.mkdir()
            old = cache / f"llama-{llm.TAG}-sm70"
            executables(old / "bin")
            (old / "source.json").write_text("{}")
            source_tree = cache / f"llama.cpp-{llm.TAG}"
            source_tree.mkdir()
            (source_tree / "CMakeLists.txt").touch()
            archive = cache / source.name
            with tarfile.open(archive, "w:gz") as tar:
                tar.add(source_tree, arcname=source_tree.name)
            data = archive.read_bytes()
            pin = llm.Artifact(source.name, source.url, len(data), hashlib.sha256(data).hexdigest())
            archive.write_bytes(b"x" * len(data))
            opts = {"cache_dir": cache, "staging_dir": staging, "offline": True}
            device = {"compute_capability": (7, 0)}

            def command(argv):
                if argv == ["nvcc", "--version"]:
                    return "release 12.8", ""
                if argv[:2] == ["cmake", "--build"]:
                    executables(Path(argv[2]) / "bin")

            command = Mock(side_effect=command)
            unpinned = llm.Artifact(source.name, source.url, len(data), None)
            with patch.dict(llm.MANIFEST, {"source": unpinned}):
                with self.assertRaisesRegex(RuntimeError, "without a pinned source SHA-256"):
                    llm.build_cuda(device, opts, command, Mock())
                command.assert_not_called()
            with (patch.dict(llm.MANIFEST, {"source": pin}),
                  patch.object(llm.shutil, "which", side_effect=lambda tool: tool),
                  redirect_stderr(io.StringIO())):
                with self.assertRaisesRegex(RuntimeError, "size or SHA-256 mismatch"):
                    llm.build_cuda(device, opts, command, Mock())
                command.assert_called_once_with(["nvcc", "--version"])
                self.assertFalse(archive.exists())

                archive.write_bytes(data)
                command.reset_mock()
                runtime = llm.build_cuda(device, opts, command, Mock())
                self.assertEqual(runtime.bench.parent.parent.name, f"{old.name}-{pin.sha256[:12]}")
                self.assertEqual([call.args[0][0] for call in command.call_args_list], ["nvcc", "cmake", "cmake"])
                command.reset_mock()
                self.assertEqual(llm.build_cuda(device, opts, command, Mock()), runtime)
                command.assert_not_called()

    def test_vulkan_device_and_memory_selection(self):
        gpu = {"device_name": "NVIDIA GeForce GTX 1060"}
        listing = "Available devices:\n  Vulkan0: AMD Example (2048 MiB, 1700 MiB free)\n"
        listing += "  Vulkan1: NVIDIA GeForce GTX 1060 (3072 MiB, 2700 MiB free)\n"
        with patch.dict("os.environ", {}, clear=True):
            self.assertEqual(llm.choose_device("vulkan", gpu, listing, 1100 * llm.MIB), "Vulkan1")
            with self.assertRaisesRegex(llm.Skip, "GPU memory free"):
                llm.choose_device("vulkan", gpu, listing, 2500 * llm.MIB)
            with self.assertRaisesRegex(llm.Skip, "Vulkan ICD"):
                llm.choose_device("vulkan", gpu, "", 1100 * llm.MIB)

    def test_vulkan_device_prefers_unique_full_name(self):
        gpu = {"device_name": "NVIDIA GeForce RTX 3060"}
        base = "Vulkan0: GeForce RTX 3060 (8192 MiB, 7200 MiB free)\n"
        variant = "Vulkan1: NVIDIA GeForce RTX 3060 Ti (8192 MiB, 7200 MiB free)\n"
        duplicate = "Vulkan2: NVIDIA GEFORCE RTX 3060 (8192 MiB, 7200 MiB free)\n"

        def choose(listing):
            return llm.choose_device("vulkan", gpu, listing, 1100 * llm.MIB)

        with patch.dict(os.environ, {}, clear=True):
            self.assertEqual(choose(variant + base), "Vulkan0")
            self.assertEqual(choose(duplicate + variant), "Vulkan2")
            self.assertEqual(choose(variant), "Vulkan1")
            with self.assertRaisesRegex(llm.Skip, "no unique Vulkan"):
                choose(duplicate + base + variant)
            with self.assertRaisesRegex(llm.Skip, "no unique Vulkan"):
                choose(variant + variant.replace("Vulkan1", "Vulkan2").replace(" Ti ", " Laptop GPU "))
            with self.assertRaisesRegex(llm.Skip, "GPU memory free"):
                choose(variant + base.replace("7200", "300"))
            os.environ["LLAMA_VULKAN_DEVICE"] = "Vulkan1"
            self.assertEqual(choose(variant + base), "Vulkan1")

    def test_tar_rejects_escaping_paths_and_links(self):
        with tempfile.TemporaryDirectory() as tmp:
            for index, (name, link) in enumerate((("/absolute", None), ("../outside", None),
                                                 ("escape", "../../outside"), ("escape", "/outside"))):
                archive_path = Path(tmp) / f"archive{index}.tar.gz"
                with tarfile.open(archive_path, "w:gz") as archive:
                    info = tarfile.TarInfo(name)
                    if link:
                        info.type = tarfile.SYMTYPE
                        info.linkname = link
                    archive.addfile(info)
                with self.subTest(name=name, link=link), self.assertRaises(ValueError):
                    llm.extract(archive_path, Path(tmp) / "staging")

    def test_local_runtime_assets_and_low_vram_skip(self):
        with tempfile.TemporaryDirectory() as tmp:
            model = Path(tmp) / "local.gguf"
            model.write_bytes(b"fake gguf")
            options = {"cache_dir": tmp, "offline": True, "llm_model": str(model),
                       "llama_bin": tmp, "repetitions": 2}
            gpu = {"free_bytes": 256 * llm.MIB, "compute_capability": [6, 1], "ordinal": 0}
            command = Mock()
            with self.assertRaisesRegex(llm.Skip, "GPU memory free"):
                llm.run_llm("cuda", gpu, options, command, Mock())
            gpu["free_bytes"] = 3 * 1024 * llm.MIB
            with self.assertRaisesRegex(llm.Skip, "executable llama-bench"):
                llm.run_llm("cuda", gpu, options, command, Mock())
            command.assert_not_called()
            for name in ("llama-bench", "llama-completion"):
                path = Path(tmp) / name
                path.touch()
                path.chmod(0o755)
            log = "llama_model_load: offloaded 29/29 layers to GPU\nCUDA0 model buffer size = 1062.00 MiB"
            command.side_effect = [("version: b13304", ""), (json.dumps(self.BENCH_ROWS), log),
                                   (" sample completion ", log + "\nload time = 250.5 ms")]
            events = []
            with patch.object(llm, "urlopen") as request:
                llm.run_llm("cuda", gpu, options, command, events.append)
                request.assert_not_called()
            data = {}
            rows = bench.llm_results("llm_cuda", events, data)
        self.assertEqual(rows["llm_cuda_tg128_tps"], samples([20, 22]))
        self.assertEqual(rows["llm_cuda_load_ms"], samples([250.5]))
        self.assertEqual(rows["llm_cuda_cuda_model_mib"], samples([1062.0]))
        self.assertFalse(data["model"]["verified"])
        self.assertEqual(data["compute_capability"], [6, 1])
        self.assertEqual(data["runtime"]["tag"], "b13304")
        self.assertIs(data["page_cache_warmup_done"], True)
        self.assertGreaterEqual(data["page_cache_warmup_s"], 0)
        self.assertEqual(data["output_sha256"], hashlib.sha256(b"sample completion").hexdigest())
        bench_args = command.call_args_list[1].args[0]
        completion_args = command.call_args_list[2].args[0]
        self.assertIn("-ngl", bench_args)
        self.assertEqual(bench_args[-8:], ["512", "-n", "128", "-r", "2", "-o", "json", "--verbose"])
        self.assertEqual(completion_args[completion_args.index("--temp") + 1], "0")
        self.assertEqual(completion_args[completion_args.index("--seed") + 1], "42")


if __name__ == "__main__":
    unittest.main()
