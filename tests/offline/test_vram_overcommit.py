"""Check VRAM runner failures without probing a GPU or building the helper."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import vram_overcommit as runner  # noqa: E402


class VramOvercommit(unittest.TestCase):
    gpu = "GPU-12345678-9abc-4def-8123-456789abcdef"

    def test_requires_successful_data_check_even_with_zero_helper_exit(self):
        cases = (
            ({"event": "checked", "bad_chunks": 0}, False),
            ({"event": "filled", "bad_chunks": 0}, True),
            ({"event": "checked"}, True),
            ({"event": "checked", "bad_chunks": False}, True),
            ({"event": "checked", "bad_chunks": 1}, True),
        )
        for checked, failed in cases:
            with (
                self.subTest(checked=checked),
                patch.object(sys, "argv", ["runner", "--only", "cuda"]),
                patch.object(runner, "environment", return_value={"memory.total": "8000", "uuid": self.gpu}),
                patch.object(runner, "run_process_group"),
                patch.object(subprocess, "Popen") as start,
                patch.object(runner.Program, "line", side_effect=[{"event": "filled", "held_mib": 64}, checked]),
                redirect_stdout(StringIO()),
            ):
                start.return_value.wait.return_value = 0
                start.return_value.poll.return_value = None
                self.assertEqual(runner.main(), failed)

    def test_environment_pins_one_gpu(self):
        listing = f"GPU 0: Example (UUID: {self.gpu})\n"
        for invalid in ("", listing * 2, listing + "  MIG 1g.5gb\n", listing.replace(self.gpu, "GPU-bad")):
            with self.subTest(invalid=invalid), patch.object(runner, "output", return_value=invalid):
                with self.assertRaises(SystemExit):
                    runner.environment()
        replies = [listing, "Example, 580, 8000, 0, 0, 8000, 4, 16", "BAR1 Memory Usage\nTotal : 256 MiB"]
        with patch.object(runner, "output", side_effect=replies) as smi, patch.object(Path, "read_text", return_value="580"):
            self.assertEqual(runner.environment()["uuid"], self.gpu)
            for call in smi.call_args_list[1:]:
                self.assertEqual(call.args[1:3], ("-i", self.gpu))

    def test_invalid_check_preserves_all_known_helper_exits(self):
        for invalid, statuses in ((0, (0, 7)), (1, (7, 0)), (1, (None, 7))):
            codes = dict(zip(("cuda", "vk"), statuses))
            filled = [{"event": "filled", "api": api, "held_mib": 64} for api in codes]
            checks = [{"event": "checked", "bad_chunks": 0} for _ in range(invalid)]
            helpers = [Mock() for _ in codes]
            for helper, status in zip(helpers, statuses):
                helper.poll.return_value = status
            with (
                self.subTest(invalid=invalid, statuses=statuses),
                patch.object(subprocess, "Popen", side_effect=helpers),
                patch.object(runner.Program, "line", side_effect=[*filled, *checks, {"event": "checked"}]),
            ):
                result = runner.together("helper", list(codes), gpu=self.gpu)
                self.assertEqual(result["error"], "helper did not report a valid data check")
                self.assertEqual(
                    [(p["api"], p.get("exit")) for p in result["programs"]],
                    list(codes.items()),
                )

    def test_helpers_get_the_same_uuid(self):
        with patch.object(subprocess, "Popen") as start, patch.object(runner.Program, "line", return_value={}):
            for api in ("cuda", "vk", "gl"):
                runner.Program("helper", api, 1, None, self.gpu)
                cmd = start.call_args.args[0]
                self.assertEqual(cmd[cmd.index("-u") + 1], "123456789abc4def8123456789abcdef")

    def test_bad_hold_fails_before_probing(self):
        for size in ("-1", "0", "1", "1073741825"):
            argv = ["runner", "--beside", "true", "--only", "beside", "--hold", size]
            with self.subTest(size=size), patch.object(sys, "argv", argv), patch.object(runner, "environment") as env:
                with redirect_stderr(StringIO()), self.assertRaises(SystemExit) as error:
                    runner.main()
                self.assertEqual(error.exception.code, 2)
                env.assert_not_called()

    def test_scratch_only_skips_companion_and_keeps_refusal(self):
        with patch.object(runner, "Program") as program, patch.object(runner, "run_process_group") as run:
            helper = program.return_value
            helper.result = {"held_mib": 0, "refused": 2}
            helper.finish.return_value = {**helper.result, "exit": 0}
            result = runner.together("helper", ["cuda"], 2, "exit 7", gpu=self.gpu)
            run.assert_not_called()
            self.assertIn("no test chunks", result["error"])
            self.assertEqual(result["programs"][0]["refused"], 2)

    def test_failed_check_keeps_both_results(self):
        with patch.object(runner, "Program") as program, patch.object(runner, "run_process_group") as run:
            helper = program.return_value
            helper.result = {"held_mib": 2}
            helper.check.side_effect = RuntimeError("helper exited")
            helper.process.poll.return_value = None
            run.return_value.returncode = 7
            result = runner.together("helper", ["cuda"], 2, "exit 7", gpu=self.gpu)
            self.assertEqual(result["beside"], {"command": "exit 7", "exit": 7})
            self.assertEqual(result["programs"], [{"held_mib": 2}])
            self.assertEqual(result["error"], "helper exited")
            helper.stop.assert_called_once_with()

    def test_second_launch_failure_reports_first_helper(self):
        helper = Mock(result={"held_mib": 2, "refused": 1})
        helper.process.poll.return_value = None
        stdout = StringIO()
        env = {"memory.total": "8000", "uuid": self.gpu}
        argv = ["runner", "--only", "cuda+vk", "--out", "report.json"]
        with patch.object(sys, "argv", argv), \
                patch.object(runner, "environment", return_value=env), \
                patch.object(runner, "run_process_group"), \
                patch.object(runner, "Program", side_effect=[helper, OSError("launch failed")]), \
                patch.object(Path, "write_text") as write, redirect_stdout(stdout):
            self.assertTrue(runner.main())
        expected = {"error": "launch failed", "programs": [{"held_mib": 2, "refused": 1}]}
        self.assertEqual(json.loads(stdout.getvalue().split("cuda+vk ", 1)[1]), expected)
        self.assertEqual(json.loads(write.call_args.args[0])["cuda+vk"], expected)
        helper.stop.assert_called_once_with()

    def test_beside_timeout_kills_sigterm_ignoring_descendant(self):
        with tempfile.TemporaryDirectory() as tmp:
            pid_file = Path(tmp) / "child.pid"
            tmp_pid = Path(tmp) / "child.pid.tmp"
            child_py = (
                "import os, signal, time; "
                "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                f"f = open({str(tmp_pid)!r}, 'w'); f.write(str(os.getpid())); f.close(); "
                f"os.replace({str(tmp_pid)!r}, {str(pid_file)!r}); "
                "time.sleep(30)"
            )
            cmd = f"{shlex.quote(str(sys.executable))} -c {shlex.quote(child_py)} & wait"
            real_popen = subprocess.Popen
            spawned_pgids: list[int] = []

            def popen_and_wait_ready(*args, **kwargs):
                proc = real_popen(*args, **kwargs)
                spawned_pgids.append(proc.pid)
                ready_deadline = time.monotonic() + 5.0
                while time.monotonic() < ready_deadline:
                    if pid_file.exists():
                        break
                    time.sleep(0.02)
                else:
                    raise AssertionError("descendant did not write child.pid before timeout started")
                return proc

            child_pid: int | None = None
            try:
                with patch.object(subprocess, "Popen", side_effect=popen_and_wait_ready):
                    with self.assertRaises(subprocess.TimeoutExpired):
                        runner._run_beside(cmd, timeout=0.6)
                child_pid = int(pid_file.read_text(encoding="utf-8").strip())

                def _is_running(pid: int) -> bool:
                    try:
                        os.kill(pid, 0)
                    except ProcessLookupError:
                        return False
                    try:
                        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
                    except (FileNotFoundError, ProcessLookupError):
                        return False
                    rparen = stat.rfind(")")
                    if rparen != -1:
                        fields = stat[rparen + 2 :].split()
                        if fields and fields[0] in ("Z", "X", "x"):
                            return False
                    return True

                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    if not _is_running(child_pid):
                        break
                    time.sleep(0.05)
                else:
                    self.fail(f"descendant pid {child_pid} survived --beside timeout")
            finally:
                if child_pid is None and pid_file.exists():
                    text = pid_file.read_text(encoding="utf-8").strip()
                    if text.isdigit():
                        child_pid = int(text)
                if child_pid is not None:
                    try:
                        os.kill(child_pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                for pgid in spawned_pgids:
                    try:
                        os.killpg(pgid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass

    def test_beside_interrupt_stops_helpers_and_reraises(self):
        err = KeyboardInterrupt()
        with patch.object(runner, "Program") as program, \
                patch.object(runner, "run_process_group", side_effect=err):
            helper = program.return_value
            helper.result = {"held_mib": 2}
            helper.process.poll.return_value = None
            with self.assertRaises(KeyboardInterrupt) as raised:
                runner.together("helper", ["cuda"], 2, "sleep 30", gpu=self.gpu)
            self.assertIs(raised.exception, err)
            helper.stop.assert_called_once_with()

    def test_compile_uses_process_group_timeout(self):
        env = {"memory.total": "8000", "uuid": self.gpu}
        timeout = subprocess.TimeoutExpired(["cc"], runner.COMPILE_TIMEOUT)
        with patch.object(sys, "argv", ["runner", "--only", "cuda"]), \
                patch.object(runner, "environment", return_value=env), \
                patch.object(runner, "run_process_group", side_effect=timeout) as run, \
                patch.object(subprocess, "run", side_effect=AssertionError("cc bypassed process-group cleanup")), \
                self.assertRaises(subprocess.TimeoutExpired) as raised:
            runner.main()
        self.assertIs(raised.exception, timeout)
        self.assertEqual(run.call_args.args[0][0], "cc")
        self.assertIs(run.call_args.kwargs["check"], True)
        self.assertEqual(run.call_args.kwargs["timeout"], runner.COMPILE_TIMEOUT)


if __name__ == "__main__":
    unittest.main()
