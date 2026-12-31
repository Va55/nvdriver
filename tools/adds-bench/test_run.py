# SPDX-License-Identifier: MIT
import contextlib
import io
import json
import os
import signal
import subprocess
import sys
import time
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
import run
from run import analyse, percentile, FIELDS
HEADER = ",".join(FIELDS)+"\n"
RAW = HEADER+"0,0,100,50,2,5,1\n0,1,100,50,2,15,1\n1,0,300,90,3,20,1\n1,1,300,90,3,30,1\n"


class Tests(unittest.TestCase):
    def test_supervised_child_termination(self):
        with tempfile.TemporaryDirectory() as tmp:
            ready = Path(tmp) / "pid"
            code = ("import run,sys; run.run_child([sys.executable, '-c', "
                    "'import os,time,sys; open(sys.argv[1], \"w\").write(str(os.getpid())); "
                    "time.sleep(60)', sys.argv[1]], timeout=65, check=True)")
            with subprocess.Popen([sys.executable, "-B", "-c", code, str(ready)],
                                  cwd=Path(__file__).parent,
                                  stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL) as parent:
                child_pid = None
                try:
                    deadline = time.monotonic() + 5
                    while not ready.exists() or not ready.read_text():
                        if time.monotonic() >= deadline:
                            self.fail("child did not start")
                        time.sleep(.02)
                    child_pid = int(ready.read_text())
                    parent.send_signal(signal.SIGTERM)
                    self.assertNotEqual(parent.wait(timeout=5), 0)
                    with self.assertRaises(ProcessLookupError):
                        os.kill(child_pid, 0)
                finally:
                    if parent.poll() is None:
                        parent.send_signal(signal.SIGTERM)
                        parent.wait(timeout=5)
                    if child_pid is not None:
                        # Only check the known child PID; do not kill by name.
                        self.assertFalse(Path(f"/proc/{child_pid}").exists())

    def test_cancel_during_popen_retains_and_reaps_child(self):
        real_popen = subprocess.Popen
        for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            with self.subTest(signum=signum):
                children = []
                def launch(*args, _children=children, _signum=signum, **kwargs):
                    child = real_popen(*args, **kwargs)
                    _children.append(child)
                    os.kill(os.getpid(), _signum)
                    return child
                previous = signal.getsignal(signum)
                try:
                    with patch("run.subprocess.Popen", side_effect=launch):
                        with self.assertRaises(InterruptedError):
                            run.run_child([sys.executable, "-c", "import time; time.sleep(60)"],
                                          timeout=5, check=True)
                    self.assertEqual(len(children), 1)
                    self.assertIsNotNone(children[0].returncode)
                    self.assertEqual(signal.getsignal(signum), previous)
                finally:
                    for child in children:
                        if child.poll() is None:
                            child.kill()
                        child.wait()

    def test_supervised_child_timeout_and_exit(self):
        with self.assertRaises(subprocess.TimeoutExpired):
            run.run_child([sys.executable, "-c", "import time; time.sleep(60)"], timeout=.05)
        result = run.run_child([sys.executable, "-c", "raise SystemExit(7)"], timeout=5)
        self.assertEqual(result.returncode, 7)
        with self.assertRaises(subprocess.CalledProcessError):
            run.run_child([sys.executable, "-c", "raise SystemExit(7)"], timeout=5, check=True)

    def test_complete(self):
        s=analyse(RAW,2,2)
        self.assertEqual(s["completion_interval_ns"],{"p50":15,"p95":30,"p99":30})
        self.assertEqual(s["median_process_cpu_ns"],70)
        self.assertEqual(s["voluntary_context_switches_total"],5)
        self.assertIsNone(s["true_wakeups"])

    def test_missing(self):
        with self.assertRaises(ValueError): analyse(RAW,3,2)

    def test_duplicate(self):
        with self.assertRaises(ValueError): analyse(RAW+"0,0,100,50,2,5,1\n",2,2)

    def test_wrong_output(self):
        with self.assertRaises(ValueError): analyse(RAW.replace("5,1\n","5,0\n"),2,2)

    def test_nan(self):
        with self.assertRaises(ValueError): analyse(RAW.replace(",5,1\n",",nan,1\n"),2,2)

    def test_inconsistent_cpu(self):
        with self.assertRaises(ValueError): analyse(RAW.replace("0,1,100,50","0,1,100,60"),2,2)

    def test_percentile(self):
        self.assertEqual(percentile([100,1,2],.95),100)

    def test_bad_header(self):
        with self.assertRaises(ValueError): analyse("oops\n",1,1)

    def test_invalid_matched_config_rejected_before_device_access(self):
        valid = dict.fromkeys(("clock_policy", "toolkit", "userspace", "workload",
                               "instrumentation", "stock_version"), "matched")
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / "config.json"
            output = Path(tmp) / "evidence"
            args = ["run.py", "--mode", "stream", "--waiters", "1",
                    "--pattern", "idle", "--label", "test", "--pci-bdf", "0000:01:00.0",
                    "--expect-pci-driver", "nvidia_rs", "--pair-id", "0",
                    "--arm", "nvdriver", "--matched-config", str(config),
                    "--output", str(output)]
            for raw in ("null", "[]", "{}", "false", "{",
                        json.dumps(dict(valid, clock_policy=" ")),
                        json.dumps(dict(valid, toolkit=3))):
                with self.subTest(raw=raw):
                    config.write_text(raw)
                    with patch("sys.argv", args), patch("run.binding") as binding, \
                         patch("run.subprocess.run") as launch, contextlib.redirect_stderr(io.StringIO()):
                        with self.assertRaises(SystemExit) as error:
                            run.main()
                        self.assertEqual(error.exception.code, 2)
                        binding.assert_not_called()
                        launch.assert_not_called()
                        self.assertFalse(output.exists())
            config.write_text(json.dumps(valid))
            with patch("sys.argv", args), patch("run.binding", side_effect=RuntimeError("device reached")):
                with self.assertRaisesRegex(RuntimeError, "device reached"):
                    run.main()

    def test_physical_target_passed_to_cuda_only(self):
        bdf = "0000:c5:00.0"
        rows = ("00000000:41:00.0, GPU-a, Quadro RTX 6000, 620.73.04, 98, 1, 2, 40\n"
                "00000000:C5:00.0, GPU-b, GeForce RTX 4090, 620.73.04, 0, 1, 2, 40\n")
        query = subprocess.CompletedProcess([], 0, stdout=rows)
        for mode, actual in (("stream", bdf), ("event", bdf), ("timeline", bdf),
                             ("stream", "0000:41:00.0")):
            with self.subTest(mode=mode, actual=actual), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                output = base / "run"
                for filename in ("run.py", "cuda_wait", "cuda_wait.cu",
                                 "vulkan_wait", "vulkan_wait.cpp", "dependency.spv"):
                    (base / filename).touch()
                args = ["run.py", "--mode", mode, "--waiters", "1", "--rounds", "1",
                        "--pattern", "idle", "--label", "test", "--pci-bdf", "00000000:C5:00.0",
                        "--expect-pci-driver", "nvidia", "--output", str(output)]

                def simulate(cmd, *, stdout, stderr, **kwargs):
                    self.assertEqual(cmd[1:], [mode, "1", "idle", "1"] +
                                     ([] if mode == "timeline" else [bdf]))
                    self.assertEqual(kwargs.get("env", os.environ)["CUDA_VISIBLE_DEVICES"], "GPU-a,GPU-b")
                    stdout.write(HEADER + "0,0,100,50,2,5,1\n")
                    stderr.write(f"pci_bdf={actual.upper()}\n")
                    return subprocess.CompletedProcess(cmd, 0)

                with patch("sys.argv", args), patch("run.__file__", str(base / "run.py")), \
                     patch.dict(os.environ, CUDA_VISIBLE_DEVICES="GPU-a,GPU-b"), \
                     patch("run.binding", return_value={"pci_driver": "nvidia"}), \
                     patch.object(Path, "is_file", return_value=False), \
                     patch("run.subprocess.run", return_value=query), \
                     patch("run.run_child", side_effect=simulate) as launch:
                    if actual != bdf:
                        with self.assertRaisesRegex(RuntimeError, "physical device or PCI binding mismatch"):
                            run.main()
                        self.assertFalse((output / "summary.json").exists())
                    else:
                        run.main()
                    launch.assert_called_once()
                metadata = json.loads((output / "metadata.json").read_text())
                self.assertEqual(metadata["status"], "validated" if actual == bdf else "failed")

    def test_mid_run_failure_preserves_partial_output_without_summary(self):
        bdf = "0000:c5:00.0"
        query = subprocess.CompletedProcess(
            [], 0, stdout=f"{bdf}, GPU-test, Fixture, 0, 0, 1, 2, 40\n",
        )
        for failure in (KeyboardInterrupt(), InterruptedError(), subprocess.TimeoutExpired("test", 1)):
            with self.subTest(failure=type(failure).__name__), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                output = base / "run"
                for filename in ("run.py", "cuda_wait", "cuda_wait.cu"):
                    (base / filename).touch()
                args = ["run.py", "--mode", "stream", "--waiters", "1", "--rounds", "2",
                        "--pattern", "idle", "--label", "test", "--pci-bdf", bdf,
                        "--expect-pci-driver", "nvidia_rs", "--output", str(output)]
                partial = HEADER + "0,0,100,50,2,5,1\n"

                def simulate(cmd, *, stdout, stderr, failure=failure, **kwargs):
                    stdout.write(partial)
                    stderr.write("interrupted\n")
                    raise failure

                with patch("sys.argv", args), patch("run.__file__", str(base / "run.py")), \
                     patch("run.binding", return_value={"pci_driver": "nvidia_rs"}), \
                     patch.object(Path, "is_file", return_value=False), \
                     patch("run.subprocess.run", return_value=query), \
                     patch("run.run_child", side_effect=simulate), \
                     patch("run.analyse") as analyse_partial:
                    with self.assertRaises(type(failure)):
                        run.main()
                analyse_partial.assert_not_called()
                metadata = json.loads((output / "metadata.json").read_text())
                self.assertEqual(metadata["status"], "failed")
                self.assertEqual(metadata["failure_type"], type(failure).__name__)
                self.assertEqual((output / "raw.csv").read_text(), partial)
                self.assertEqual((output / "stderr.log").read_text(), "interrupted\n")
                self.assertFalse((output / "summary.json").exists())

    def test_cuda_verifies_target_before_activation(self):
        source = Path(__file__).with_name("cuda_wait.cu").read_text()
        steps = ("cudaDeviceGetByPCIBusId(&device, argv[5])", "cudaDeviceGetPCIBusId(",
                 "if (strcasecmp(pci, argv[5]) != 0)", "throw std::runtime_error",
                 "cudaSetDevice(device)", "cudaMalloc(")
        start = 0
        for step in steps:
            start = source.index(step, start) + len(step)

    def test_native_round_order(self):
        # Structural regression check; does not claim physical GPU idle.
        for name, setup, producer, following in (
            ("cuda_wait.cu", "CUDA(cudaDeviceSynchronize());", "produce<<<", "CUDA(cudaEventDestroy"),
            ("vulkan_wait.cpp", "VK(vkResetFences(dev, 1, &fence));", "VK(vkQueueSubmit(queue, 1, &submit", "VK(vkResetFences(dev, 1, &fence));"),
        ):
            with self.subTest(source=name):
                source = Path(__file__).with_name(name).read_text()
                loop = source[source.index("for (int r = -1;"): ]
                for delay in ("milliseconds(20)", "milliseconds(1)"):
                    self.assertLess(loop.index(setup), loop.index(delay))
                    self.assertLess(loop.index(delay), loop.index("auto start = Clock::now();"))
                self.assertLess(loop.index("auto start = Clock::now();"), loop.index(producer))
                row = loop.index('printf("%d,%d,')
                flush = loop.index("fflush(stdout)", row)
                self.assertLess(loop.index("auto end = Clock::now();"), row)
                self.assertLess(flush, loop.index(following, row))
