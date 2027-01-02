"""How tools/validate_all.sh schedules its steps, with inert doubles for every command it runs."""
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools/validate_all.sh"
# Each double appends "start|end <time> <command line>" to EVENTS. The variables hold extended regular expressions.
DOUBLE = r"""#!/bin/bash
line="${0##*/} $*"
note() { printf '%s %s %s\n' "$1" "$EPOCHREALTIME" "$line" >>"$EVENTS"; }
note start
[[ -z $DEAF || ! $line =~ $DEAF ]] || trap '' INT
[[ -z $HANG || ! $line =~ $HANG ]] || { echo $$ >>"$EVENTS.pids"; exec /bin/sleep 300; }
[[ -z $KILL || ! $line =~ $KILL ]] || kill -KILL $PPID
[[ -z $SLOW || ! $line =~ $SLOW ]] || /bin/sleep 0.7
note end
[[ -z $FAIL || ! $line =~ $FAIL ]] || exit 1
"""
COMMANDS = ("cargo", "python3", "sh", "bash", "env", "make", "sudo", "sha256sum", "modinfo")


class ParallelTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        (self.root / "tools").mkdir()
        shutil.copyfile(SCRIPT, self.root / "tools/validate_all.sh")
        bins = self.root / "bin"
        bins.mkdir()
        (bins / "double").write_text(DOUBLE)
        (bins / "double").chmod(0o755)
        for command in COMMANDS:
            (bins / command).symlink_to("double")
        self.events = self.root / "events"

    def command(self, *args, **patterns):
        self.events.unlink(missing_ok=True)
        env = {k: v for k, v in os.environ.items() if k not in ("BASH_ENV", "ENV", "NV_RS_VALIDATE_JOBS", "NV_RS_STOCK_KMODS_DIR")}
        env.update(dict.fromkeys(("HANG", "DEAF", "KILL", "SLOW", "FAIL"), ""), EVENTS=str(self.events), REA_PYTHON="python3",
                   NV_RS_VALIDATE_GIB="64",
                   HOME=str(self.root), PATH=f"{self.root / 'bin'}:/usr/bin:/bin", **patterns)
        return ["/bin/bash", str(self.root / "tools/validate_all.sh"), "--offline", *args], env

    def run_all(self, *args, **patterns):
        argv, env = self.command(*args, **patterns)
        return subprocess.run(argv, env=env, capture_output=True, text=True, check=False, timeout=120)

    def spans(self):
        """{command line: (start, end)}"""
        found = {}
        for event in self.events.read_text().splitlines():
            kind, when, line = event.split(" ", 2)
            found.setdefault(line, {})[kind] = float(when.replace(",", "."))
        return {line: (at["start"], at.get("end", float("inf"))) for line, at in found.items()}

    def span(self, pattern):
        matches = [at for line, at in self.spans().items() if re.search(pattern, line)]
        self.assertEqual(len(matches), 1, pattern)
        return matches[0]

    @staticmethod
    def wait_for_pids(run, pids, count):
        deadline = time.monotonic() + 30
        try:
            while not (pids.exists() and len(pids.read_text().split()) == count) and time.monotonic() < deadline:
                time.sleep(0.05)
        except KeyboardInterrupt:  # end the script before its directory is deleted
            run.terminate()
            run.wait(timeout=60)
            raise

    @staticmethod
    def steps(output):
        return re.findall(r"^(?:PASS|FAIL|SKIP|WARN) (\w+)", output, re.M)

    def test_same_lines_in_the_same_order_with_any_number_of_jobs(self):
        one = self.run_all("--jobs", "1")
        many = self.run_all("--jobs=8", SLOW="fmt|clippy|build_guest_test")
        self.assertEqual((one.returncode, many.returncode), (0, 0), one.stderr + many.stderr)
        self.assertEqual(one.stdout, many.stdout)
        self.assertGreater(len(self.steps(one.stdout)), 80)

    def test_a_lost_wakeup_keeps_the_step_status(self):
        script = self.root / "tools/validate_all.sh"
        # Consume the first notification but report a timeout, as in the Bash FIFO race.
        lose_wakeup = """\
read() {
    if [ "$*" = '-r -t 1' ] || [ "$*" = '-r -t 1 i status' ]; then
        if [ ! -e "$EVENTS.lost" ]; then
            builtin read "$@" || return
            : >"$EVENTS.lost"
            return 142
        fi
    fi
    builtin read "$@"
}
"""
        script.write_text(script.read_text().replace("run_steps() {", lose_wakeup + "run_steps() {", 1))
        result = self.run_all("--jobs", "1")
        self.assertTrue(self.events.with_suffix(".lost").exists())
        self.assertIn("PASS fmt", result.stdout)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_one_job_never_overlaps(self):
        # ac_unplug is listed with cpus=0: with one job it must still run alone
        self.assertEqual(self.run_all("--jobs", "1", SLOW="ac_unplug|fmt").returncode, 0)
        spans = sorted(self.spans().values())
        for before, after in zip(spans, spans[1:], strict=False):
            self.assertLessEqual(before[1], after[0])

    def test_independent_steps_overlap_and_dependent_ones_do_not(self):
        everything = "cargo|make|build_|run_guest.py|check_native|ensure_host|test_dma_bridge|test_board_reference"
        self.assertEqual(self.run_all("--jobs", "16", SLOW=everything + "|generation").returncode, 0)
        kernel, modules, audit = self.span("rlibs$"), self.span("make.* modules"), self.span("audit-codegen")
        self.assertLess(max(modules[0], audit[0]), min(modules[1], audit[1]), "modules and audit did not overlap")
        self.assertLessEqual(kernel[1], min(modules[0], audit[0]))
        for first, then in (("audit-codegen", "check_native_codegen"), ("ensure_host_rlibs", "test_dma_bridge"),
                            ("build_guest_test", "build_initramfs"), ("build_initramfs", "run_guest.py$"),
                            ("build_initramfs", "run_guest.py --iommu"), ("run_guest.py$", "test_result_gate"),
                            ("run_guest.py --iommu", "test_run_guest_report"), ("rlibs$", "test_capture_hello")):
            self.assertLessEqual(self.span(first)[1], self.span(then)[0], f"{then} did not wait for {first}")
        for shared in (("cargo test", "gp106/check.sh"), ("NV_RS_VERIFY_GENERATION", "verify_generation_readiness")):
            before, after = sorted(self.span(p) for p in shared)
            self.assertLessEqual(before[1], after[0], f"{shared} used one cargo target directory at once")

    def test_every_failing_step_is_reported(self):
        for jobs in ("1", "8"):
            with self.subTest(jobs=jobs):
                names = self.steps(self.run_all("--jobs", jobs).stdout)
                result = self.run_all("--jobs", jobs, FAIL=".")
                self.assertEqual(result.returncode, 1)
                failed = re.findall(r"^FAIL (\w+)", result.stdout, re.M)
                reported = [n for n in self.steps(result.stdout) if n not in ("kernel_rlibs", "host_rlibs")]
                self.assertEqual(reported, names)
                # skipped: no oracle Python, built on a failed guest build, no live run; a scan that only warns
                other = {"parity_ledger_strict", "gpu_clock_gating_gv100", "gpu_clock_gating_gm200", "gpu_gp106_acr_binary",
                         "initramfs", "guest", "guest_iommu", "live", "silent_errors"}
                self.assertEqual(set(names) - set(failed), other)

    def test_a_killed_step_is_a_failure(self):
        result = self.run_all("--jobs", "8", KILL="test_board_reference")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL board_reference (ended with status 137", result.stdout)

    def test_a_killed_wrapper_or_scheduler_leaves_no_process_behind(self):
        # the hanging command's parent is the step's own shell, and the parent of that is the scheduler
        for levels, status in ((1, 1), (2, 2)):
            with self.subTest(levels=levels):
                pids = self.root / "events.pids"
                pids.unlink(missing_ok=True)
                argv, env = self.command("--jobs", "8", HANG="test_board_reference")
                run = subprocess.Popen(argv, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                self.wait_for_pids(run, pids, 1)
                hanging = target = int(pids.read_text())
                for _ in range(levels):
                    target = int(Path(f"/proc/{target}/stat").read_text().rsplit(")", 1)[1].split()[1])
                self.assertNotEqual(target, run.pid)
                try:
                    os.kill(target, signal.SIGKILL)
                    self.assertEqual(run.wait(timeout=60), status)
                    with self.assertRaises(ProcessLookupError):
                        os.kill(hanging, 0)
                finally:
                    for pid in (run.pid, hanging):
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    run.wait()

    def test_a_reused_group_number_is_not_signalled(self):
        script = SCRIPT.read_text()
        functions = "".join(re.search(rf"^{name}\(\) {{\n.*?^}}\n", script, re.M | re.S).group()
                            for name in ("start_time", "same_group", "stop_steps"))
        # stopped: a group of ours, also when only a later process of it is left; alive: another start time was recorded
        check = functions + """
sleep() { /bin/sleep 0.01; } # the waits in stop_steps, ten times shorter
set -m; declare -A PID_START
trap 'for pid in $first $group; do kill -KILL -- -$pid; done 2>/dev/null' EXIT # also when the test is interrupted
trap 'exit 1' INT TERM
/bin/sleep 60 & first=$!
start_time $first; PID_START[$first]=$RECORDED$STARTED
if [ "$LATER" ]; then
    (/bin/sleep 60 & echo $! >"$PIDFILE"; wait) & group=$!
    until [ -s "$PIDFILE" ]; do /bin/sleep 0.05; done
    start_time $group; PID_START[$group]=$STARTED; { kill -KILL $group; wait $group; } 2>/dev/null
    stop_steps $group; kill -0 "$(cat "$PIDFILE")" 2>/dev/null && echo alive || echo stopped
else
    stop_steps $first; kill -0 $first 2>/dev/null && echo alive || echo stopped
fi
"""
        for recorded, later, expected in (("", "", "stopped"), ("9", "", "alive"), ("", "1", "stopped")):
            with self.subTest(recorded=recorded, later=later):
                run = subprocess.run(["/bin/bash", "-c", check], capture_output=True, text=True, check=False, timeout=60,
                                     env=dict(os.environ, RECORDED=recorded, LATER=later, PIDFILE=str(self.root / "pid")))
                self.assertEqual(run.stdout.split(), [expected], run.stderr)

    def test_stopping_leaves_no_process_behind(self):
        for sig, status, deaf in ((signal.SIGINT, 130, ""), (signal.SIGTERM, 143, "fmt")):  # deaf: ignores SIGINT
            with self.subTest(sig=sig.name):
                pids = self.root / "events.pids"
                pids.unlink(missing_ok=True)
                argv, env = self.command("--jobs", "8", HANG="fmt|clippy|test_board_reference", DEAF=deaf)
                run = subprocess.Popen(argv, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                       preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
                self.wait_for_pids(run, pids, 3)
                run.send_signal(sig)
                self.assertEqual(run.wait(timeout=60), status)
                started = pids.read_text().split()
                self.assertEqual(len(started), 3)
                for pid in started:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(pid), 0)
                self.assertEqual(list((self.root / "target/validate-logs").glob(".run.*")), [])

    def test_invalid_job_counts_stop_before_any_step(self):
        for bad in ("0", "-1", "two", "", "10000"):
            with self.subTest(jobs=bad):
                result = self.run_all("--jobs", bad)
                self.assertEqual(result.returncode, 2)
                self.assertIn("invalid number of jobs", result.stderr)
                self.assertFalse(self.events.exists())

    def test_job_control_variables_of_the_caller_are_ignored(self):
        argv, env = self.command("--jobs", "8")
        env.update(needs="nothing", gate="nothing", lock="x", cpus="99", gib="99", secs="x")
        self.assertEqual(
            subprocess.run(argv, env=env, capture_output=True, check=False, timeout=120).returncode, 0
        )


if __name__ == "__main__":
    unittest.main()
