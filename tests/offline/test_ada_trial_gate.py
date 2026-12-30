#!/usr/bin/env python3
"""Exercise the Ada trial's offline gate without building or accessing a GPU."""
import contextlib
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import tempfile
import unittest

from git_isolation import isolate_git_env

SCRIPT = Path(__file__).resolve().parents[2] / "tools/ada_single_gpu_trial.sh"
SUBPROCESS_TIMEOUT = 60
REPORTS = (
    "gpu-arch-production-codegen.json",
    "kernel-module-codegen-validation.json",
    "native-path-codegen-validation.json",
    "vm-adapter-serial.log",
    "vm-adapter-validation.json",
    "vm-adapter-iommu-serial.log",
    "vm-adapter-iommu-validation.json",
    "vm-rust-object-validation.json",
)


class TestAdaTrialGate(unittest.TestCase):
    def setUp(self):
        isolate_git_env(self)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / "repo"
        self.prep = Path(tmp.name) / "prep"
        self.prep.mkdir()
        self.repo.mkdir()
        self.git("init", "-q")
        (self.repo / "reports").mkdir()
        (self.repo / "tools").mkdir()
        for name in REPORTS:
            (self.repo / "reports" / name).write_text("old\n")
        (self.repo / "source.txt").write_text("source\n")
        gate = self.repo / "tools/validate_all.sh"
        gate.write_text(
            'echo run >> "$PREP/calls"\n'
            'if [ "$REFRESH_REPORTS" = 1 ]; then\n'
            '  for f in reports/*; do echo refreshed >> "$f"; done\n'
            'fi\n'
        )
        self.git("add", "--", "reports", "source.txt", "tools/validate_all.sh")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgsign=false", "commit", "-qm", "fixture")
        source = SCRIPT.read_text()
        self.functions = "\n".join(
            re.search(rf"(?ms)^{name}\(\) \{{\n.*?^\}}", source).group()
            for name in ("gate_key", "offline_gate")
        )

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-C", str(self.repo), *args],
            text=True,
            timeout=SUBPROCESS_TIMEOUT,
        )

    def shell(self, command, refresh="1", check=True):
        env = dict(os.environ, REPO=str(self.repo), PREP=str(self.prep),
                   REFRESH_REPORTS=refresh, SKIP_OFFLINE_GATE="0")
        return subprocess.run(
            ["bash", "-c", 'set -u\nlog() { :; }\ndie() { echo "$*" >&2; exit 1; }\n'
             + self.functions + "\n" + command],
            env=env, capture_output=True, text=True, check=check,
            timeout=SUBPROCESS_TIMEOUT,
        )

    def key(self):
        return self.shell("gate_key").stdout.strip()

    def test_generated_reports_do_not_invalidate_prepared_key(self):
        initial = self.key()
        self.shell("offline_gate")
        self.assertIn("reports/", self.git("status", "--porcelain"))
        self.assertEqual(self.key(), initial)
        self.assertEqual((self.prep / "validate.ok").read_text().strip(),
                         "passed " + initial)
        # Report changes alone must not newly enable reuse of a dirty tree.
        self.shell("offline_gate")
        self.assertEqual((self.prep / "calls").read_text().splitlines(), ["run", "run"])

    def test_clean_tree_reuses_successful_gate(self):
        self.shell("offline_gate", refresh="0")
        self.shell("offline_gate", refresh="0")
        self.assertEqual((self.prep / "calls").read_text().splitlines(), ["run"])

    def test_dirty_tag_cannot_match_clean_successor(self):
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "tag.gpgSign=false", "tag", "-am", "first", "fixture-v1")
        source = self.repo / "source.txt"
        source.write_text("dirty predecessor\n")
        self.shell("offline_gate", refresh="0")
        previous = self.key()
        source.write_text("clean successor\n")
        self.git("add", "--", "source.txt")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "commit.gpgsign=false", "commit", "-qm", "successor")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "-c", "tag.gpgSign=false", "tag", "-am", "second", "fixture-v1-dirty")
        self.assertNotEqual(self.key(), previous)
        self.shell("offline_gate", refresh="0")
        self.assertEqual((self.prep / "calls").read_text().splitlines(), ["run", "run"])

    def test_legacy_cache_is_not_reused(self):
        old = self.git("describe", "--always", "--abbrev=12").strip()
        kernel = subprocess.check_output(
            ["uname", "-r"], text=True, timeout=SUBPROCESS_TIMEOUT
        ).strip()
        (self.prep / "validate.ok").write_text(f"passed {old} {kernel}\n")
        self.shell("offline_gate", refresh="0")
        self.assertTrue((self.prep / "calls").exists())
        self.assertEqual((self.prep / "calls").read_text().splitlines(), ["run"])

    def test_source_and_other_report_changes_stay_dirty(self):
        clean = self.key()
        source = self.repo / "source.txt"
        source.write_text("edited\n")
        self.assertNotEqual(self.key(), clean)
        source.write_text("source\n")
        other = self.repo / "reports/other.json"
        other.write_text("{}")
        self.assertNotEqual(self.key(), clean)
        other.unlink()
        self.assertEqual(self.key(), clean)

    def test_staged_or_missing_generated_report_stays_dirty(self):
        clean = self.key()
        report = self.repo / "reports" / REPORTS[0]
        report.write_text("edited\n")
        self.git("add", "--", str(report.relative_to(self.repo)))
        self.assertNotEqual(self.key(), clean)
        self.git("restore", "--staged", "--", str(report.relative_to(self.repo)))
        report.unlink()
        self.assertNotEqual(self.key(), clean)

    def test_git_status_failure_refuses_gate(self):
        result = self.shell(
            'git() { if [ "$3" = status ]; then return 1; fi; command git "$@"; }\n'
            "offline_gate", check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.prep / "validate.ok").exists())


class TestAdaTrialEarlyStop(unittest.TestCase):
    """A stop before the kernel log process exists must signal nothing else, and must leave its summary."""

    def stop(self, body):
        with tempfile.TemporaryDirectory() as td:
            # The shell leads a session of its own, so a signal to its process group reaches only it and `sleep`.
            script = (f'set -u\nRUN={shlex.quote(td)}\ndie() {{ echo "$*" >&2; exit 1; }}\nunset KMSG_PID\n'
                      f'sleep 60 > /dev/null 2>&1 &\necho $!\n{body}\n')
            # A background job inherits SIGINT ignored, and bash cannot trap a signal that was ignored at its start.
            proc = subprocess.Popen(["bash", "-c", script], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, start_new_session=True,
                                    preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
            try:
                try:
                    proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    self.fail("the shell did not exit")
                sibling = int(proc.stdout.readline())
                # A killed sibling stays in /proc as a zombie until init reaps it.
                try:
                    state = Path(f"/proc/{sibling}/stat").read_text().rsplit(")", 1)[1].split()[0]
                except FileNotFoundError:
                    state = "gone"
                self.assertNotIn(state, ("Z", "X", "gone"), "another process of the group was signalled")
                self.assertTrue((Path(td) / "disarm").exists())
                return proc.returncode, (Path(td) / "summary.txt").read_text()
            finally:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                proc.communicate(timeout=SUBPROCESS_TIMEOUT)

    def test_interrupt_before_the_kernel_log_starts(self):
        trap = re.search(r"(?m)^ *(trap '.*interrupted before start.*' INT TERM)$", SCRIPT.read_text()).group(1)
        for name in ("INT", "TERM"):
            with self.subTest(signal=name):
                self.assertEqual(self.stop(f"{trap}\nkill -{name} $$\nexit 7"), (130, "interrupted before start\n"))

    def test_die_disarmed_before_the_kernel_log_starts(self):
        function = re.search(r"(?ms)^die_disarmed\(\) \{\n.*?^\}", SCRIPT.read_text()).group()
        self.assertEqual(self.stop(f"{function}\ndie_disarmed reason"), (1, "stopped: reason\n"))


if __name__ == "__main__":
    unittest.main()
