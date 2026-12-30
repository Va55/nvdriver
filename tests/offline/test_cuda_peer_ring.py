"""Check the ring workloads against CPU implementations of their CUDA calls."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

try:
    from ._compiler import cc_cmd
    from ._process_group import run_process_group
except ImportError:
    from _compiler import cc_cmd
    from _process_group import run_process_group

ROOT = Path(__file__).resolve().parents[2]


def _pid_is_live(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return False
    rparen = stat.rfind(")")
    if rparen != -1:
        fields = stat[rparen + 2:].split()
        if fields and fields[0] in ("Z", "X", "x"):
            return False
    return True


def build_probe(directory, name):
    probe = Path(directory) / name
    source = ROOT / "tools" / (name + ".c")
    stub = Path(__file__).with_name("cuda_peer_ring_stub.c")
    run_process_group(
        [*cc_cmd(), "-O2", "-rdynamic", "-Wl,--wrap=dlopen", str(source), str(stub),
         "-ldl", "-o", str(probe)],
        check=True,
        timeout=60,
        forward_termination=True,
    )
    return probe


class CompilerTests(unittest.TestCase):
    @staticmethod
    def _write_fake_compiler(directory, body):
        compiler = Path(directory) / "fake compiler"
        compiler.write_text("#!/bin/sh\n" + body, encoding="utf-8")
        compiler.chmod(0o700)
        return compiler

    @staticmethod
    def _run_build_unittest(directory, compiler):
        script = """
import signal
import unittest
from pathlib import Path
from test_cuda_peer_ring import build_probe

# Background jobs can inherit SIG_IGN. Exercise SIGINT during teardown.
signal.signal(signal.SIGINT, signal.default_int_handler)

class Build(unittest.TestCase):
    def test_build(self):
        build_probe(".", "probe")

    def test_later(self):
        Path("continued").touch()

unittest.main()
"""
        return run_process_group(
            [sys.executable, "-c", script],
            cwd=directory,
            env=dict(os.environ, CC=str(compiler), PYTHONPATH=str(Path(__file__).resolve().parent)),
            capture_output=True,
            timeout=10,
        )

    def test_sigterm_during_build_stops_unittest(self):
        with tempfile.TemporaryDirectory() as directory:
            compiler = self._write_fake_compiler(
                directory,
                "trap 'touch received; exit 0' TERM\n"
                "kill -TERM \"$PPID\"\n"
                "sleep 3 &\n"
                "wait\n",
            )
            result = self._run_build_unittest(directory, compiler)
            self.assertEqual(result.returncode, -signal.SIGTERM, result.stderr)
            self.assertTrue((Path(directory) / "received").exists())
            self.assertFalse((Path(directory) / "continued").exists())

    def test_sigint_during_sigterm_cleanup_reaps_compiler_group(self):
        with tempfile.TemporaryDirectory() as directory:
            compiler = self._write_fake_compiler(
                directory,
                "trap 'touch received; kill -INT \"$PPID\"; sleep 30' TERM\n"
                "sleep 30 </dev/null >/dev/null 2>&1 &\n"
                "child=$!\n"
                "printf '%s %s\\n' \"$$\" \"$child\" > pids\n"
                "exec >/dev/null 2>&1\n"
                "kill -TERM \"$PPID\"\n"
                "wait\n",
            )
            try:
                result = self._run_build_unittest(directory, compiler)
                self.assertEqual(result.returncode, -signal.SIGTERM, result.stderr)
                self.assertTrue((Path(directory) / "received").exists())
                self.assertFalse((Path(directory) / "continued").exists())
                pids = [int(p) for p in (Path(directory) / "pids").read_text(encoding="utf-8").split()]
                self.assertEqual(len(pids), 2)
                deadline = time.monotonic() + 2.0
                for pid in pids:
                    while _pid_is_live(pid):
                        if time.monotonic() >= deadline:
                            self.fail(f"compiler group pid {pid} survived")
                        time.sleep(0.02)
            finally:
                pids_file = Path(directory) / "pids"
                if pids_file.exists():
                    for pid in (int(p) for p in pids_file.read_text(encoding="utf-8").split()):
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass

    def test_sigint_during_grace_cleanup_is_deferred_and_resent(self):
        with tempfile.TemporaryDirectory() as directory:
            compiler = self._write_fake_compiler(
                directory,
                "trap 'touch received; kill -INT \"$PPID\"; sleep 30' TERM\n"
                "sleep 30 &\n"
                "wait\n",
            )
            script = """
import os, select, signal, sys
from pathlib import Path
from _process_group import run_process_group

# Require Ctrl-C delivery in this child even if the outer runner ignores it.
signal.signal(signal.SIGINT, signal.default_int_handler)
read_fd, write_fd = os.pipe()
try:
    try:
        run_process_group(
            [sys.argv[1]],
            timeout=0.4,
            termination_grace=0.5,
            pass_fds=(write_fd,),
        )
    except KeyboardInterrupt:
        os.close(write_fd)
        write_fd = None
        if not Path("received").exists():
            raise AssertionError("child did not receive SIGTERM")
        readable, _, _ = select.select([read_fd], [], [], 0.5)
        if readable != [read_fd] or os.read(read_fd, 1) != b"":
            raise AssertionError("child group survived deferred SIGINT")
        Path("resent_after_reap").touch()
    else:
        raise AssertionError("expected deferred KeyboardInterrupt after cleanup")
finally:
    if write_fd is not None:
        os.close(write_fd)
    os.close(read_fd)
"""
            result = run_process_group(
                [sys.executable, "-c", script, str(compiler)],
                cwd=directory,
                env=dict(os.environ, PYTHONPATH=str(Path(__file__).resolve().parent)),
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue((Path(directory) / "received").exists())
            self.assertTrue((Path(directory) / "resent_after_reap").exists())


class PeerRingTests(unittest.TestCase):
    def test_capability_is_distinct_from_driver_errors(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = build_probe(directory, "cuda_p2p_cyclic_read_stress")
            for flag, code in ((None, 0), ("MISSING_RETURN_LINK", 217), ("MISSING_FORWARD_LINK", 217),
                               ("QUERY_ERROR", 101), ("ENABLE_ERROR", 704)):
                with self.subTest(flag=flag):
                    env = {}
                    if flag:
                        env[flag] = "1"
                    result = subprocess.run([str(probe)], capture_output=True, text=True, env=env, timeout=10, check=False)
                    report = json.loads(result.stdout)
                    self.assertEqual(report["rc"], code)
                    self.assertEqual(report["passed"], code == 0)
                    self.assertEqual(result.returncode, int(code != 0))
                    self.assertEqual(result.stderr.count("ring kernel launched"), 16 if code == 0 else 0)
                    if flag in ("QUERY_ERROR", "ENABLE_ERROR"):
                        call = "cuDeviceCanAccessPeer" if flag == "QUERY_ERROR" else "cuCtxEnablePeerAccess"
                        self.assertEqual(result.stderr.splitlines(), [f"GPU 0: {call} failed with {code}"])
                    if code == 217:
                        source = 1 if flag == "MISSING_RETURN_LINK" else 0
                        peer = 1 - source
                        self.assertEqual(report.get("unsupported_peer_access"), {"source_gpu": source, "peer_gpu": peer})
                        self.assertIn(f"GPU {source} to GPU {peer}", result.stderr)
                    else:
                        self.assertNotIn("unsupported_peer_access", report)

    def test_advertised_access_separates_context_selection_from_enable(self):
        with tempfile.TemporaryDirectory() as directory:
            probe = build_probe(directory, "cuda_multigpu_parity")
            for env in ({"FAIL_PEER_CONTEXT": "1"}, {"FAIL_PEER_CONTEXT": "2"}, {"PEER_UNSUPPORTED": "1"}):
                with self.subTest(env=env):
                    result = subprocess.run([str(probe)], capture_output=True, text=True, env=env, timeout=10, check=False)
                    self.assertNotIn("enable after failed context selection", result.stderr)
                    self.assertEqual(result.returncode, 1)
                    report = json.loads(result.stdout)
                    self.assertFalse(report["passed"])
                    self.assertFalse(report["p2p"]["all_peer_enabled"])
                    self.assertTrue(report["p2p"]["all_ring_memcpy_ok"])
                    for link in report["p2p"]["ring_links"]:
                        for direction, src in (("fwd", link["src"]), ("bwd", link["dst"])):
                            failed = env.get("FAIL_PEER_CONTEXT") == str(src + 1)
                            self.assertEqual(link[f"can_{direction}"], 1)
                            self.assertEqual(link[f"rc_en_ctx_{direction}"], 201 if failed else 0)
                            expected = 217 if "PEER_UNSUPPORTED" in env else (-1 if failed else 0)
                            self.assertEqual(link[f"rc_en_{direction}"], expected)

    def test_multigpu_ring_reports_the_failing_call_in_each_direction(self):
        errors = {"ctx": 201, "alloc": 2, "memcpy": 217, "sync": 719, "dtoh": 1, "free": 1}
        with tempfile.TemporaryDirectory() as directory:
            probe = build_probe(directory, "cuda_multigpu_parity")

            def run(fault="", at=0):
                result = subprocess.run([str(probe)], capture_output=True, text=True, timeout=10, check=False,
                                        env={"FAULT": fault, "AT": str(at)})
                report = json.loads(result.stdout)
                self.assertEqual(result.returncode, int(bool(fault)), result.stderr)
                self.assertEqual(report["passed"], not fault)
                self.assertTrue(report["p2p"]["all_peer_enabled"])
                self.assertEqual(report["p2p"]["all_ring_memcpy_ok"], not fault)
                return report["p2p"]["ring_links"]

            baseline = run()
            self.assertEqual(len(baseline), 2)
            for fault in (*errors, "data"):
                for at in range(1, 5):
                    with self.subTest(fault=fault, at=at):
                        links = run(fault, at)
                        index, back = divmod(at - 1, 2)
                        direction = "bwd" if back else "fwd"
                        self.assertEqual(links[1 - index], baseline[1 - index])
                        link = links[index]
                        self.assertFalse(link[f"ok_{direction}"])
                        self.assertTrue(link["ok_fwd" if back else "ok_bwd"])
                        # Cleanup must still run after a successful allocation.
                        skipped = False
                        for step, code in errors.items():
                            if step == "free":
                                skipped = fault in ("ctx", "alloc")
                            expected = -1 if skipped else code if step == fault else 0
                            self.assertEqual(link.get(f"rc_{step}_{direction}"), expected)
                            skipped = skipped or step == fault

            for link in baseline:
                for direction in ("fwd", "bwd"):
                    self.assertTrue(link[f"ok_{direction}"])
                    self.assertNotEqual(link[f"digest_{direction}"], "0x0000000000000000")
                    for step in errors:
                        self.assertEqual(link.get(f"rc_{step}_{direction}"), 0)
