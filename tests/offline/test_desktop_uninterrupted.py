"""tools/desktop_release.sh: nv_rs_publish replaces a file in one rename, and after nv_rs_finish_uninterrupted the
script runs to its end through Ctrl+C, SIGTERM, a closed terminal, a reader that went away or stalled, and a log that
stops taking writes, with its output in a bounded log of its own that is shown when it ends (and said to be incomplete
when it is); a log that cannot be created stops the script before it changes anything."""
import os
from pathlib import Path
import shlex
import signal
import socket
import stat
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
DESKTOP_RELEASE = ROOT / "tools/desktop_release.sh"


def bash(body, check=False, **kwargs):
    script = f"set -euo pipefail\nsource {shlex.quote(str(DESKTOP_RELEASE))}\n{body}\n"
    return subprocess.run(["bash", "-c", script], text=True, check=check, timeout=30, **kwargs)


def stalled_reader():
    """(reader, writer): a stream nobody reads that holds far less than the tests write. A socket pair, not a pipe:
    uutils tail (Ubuntu's default since 25.10) enlarges a pipe to 1 MiB, so the whole log fits and nothing waits."""
    reader, writer = socket.socketpair()
    writer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16384)
    return reader, writer


class PublishTests(unittest.TestCase):
    def test_new_content_and_mode_without_a_leftover_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "42_nvidia_rs"
            target.write_text("old\n")
            old_inode = target.stat().st_ino
            q = shlex.quote(str(target))
            result = bash(f'printf "new\\n" > "$(nv_rs_staged {q})"\nnv_rs_publish {q} 0755', capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(target.read_text(), "new\n")
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
            # A rename, not a rewrite in place: a reader holding the old file keeps reading the old content.
            self.assertNotEqual(target.stat().st_ino, old_inode)
            self.assertEqual(sorted(os.listdir(tmp)), ["42_nvidia_rs"])

    def test_the_staged_copy_is_hidden_beside_the_file(self):
        result = bash("nv_rs_staged /etc/grub.d/42_nvidia_rs; nv_rs_staged /etc/runit/core-services/nvidia-rs-boot.sh",
                      capture_output=True)
        self.assertEqual(result.stdout.splitlines(),
                         ["/etc/grub.d/.42_nvidia_rs.new", "/etc/runit/core-services/.nvidia-rs-boot.sh.new"])

    def test_a_failed_write_stops_the_script_with_the_file_unchanged(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "nvidia-rs-boot.sh"
            target.write_text("old\n")
            q = shlex.quote(str(target))
            # The renderer fails half way, after part of the new content is written.
            result = bash(f'{{\n    echo part\n    false\n    echo rest\n}} > "$(nv_rs_staged {q})"\n'
                          f"nv_rs_publish {q} 0755\necho published", capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("published", result.stdout)
            self.assertEqual(target.read_text(), "old\n")

    def test_a_directory_in_place_of_the_file_fails_the_rename(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "42_nvidia_rs"
            target.mkdir()
            q = shlex.quote(str(target))
            result = bash(f'printf "new\\n" > "$(nv_rs_staged {q})"\nnv_rs_publish {q} 0755 || echo status=$?',
                          capture_output=True)
            self.assertRegex(result.stdout, r"status=[1-9]")
            self.assertEqual(os.listdir(target), [])

    def test_a_failed_rename_is_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "42_nvidia_rs"
            # No staged copy: nothing to publish.
            result = bash(f"nv_rs_publish {shlex.quote(str(target))} 0755 || echo status=$?", capture_output=True)
            self.assertIn("status=1", result.stdout)
            self.assertFalse(target.exists())


def finish_script(tmp, body, before="echo before", prefix=None):
    # The way install_desktop_boot.sh and reload_stage1.sh use the helpers: a lock on fd 9, the EXIT trap, the call.
    prefix = prefix or Path(tmp) / "run.log"
    return (f"set -euo pipefail\nsource {shlex.quote(str(DESKTOP_RELEASE))}\n"
            f"exec 9> {shlex.quote(str(Path(tmp) / 'lock'))}\nflock -n 9\n"
            "trap 'nv_rs_show_log' EXIT\n"
            f"{before}\n"
            f"nv_rs_finish_uninterrupted {shlex.quote(str(prefix))} || exit 1\n{body}\n")


def run_logs(tmp):
    return sorted(Path(tmp).glob("run.log.*"))


class FinishUninterruptedTests(unittest.TestCase):
    def test_signals_are_ignored_by_the_script_and_its_commands(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                ["bash", "-c", finish_script(
                    tmp,
                    "kill -INT $$; kill -TERM $$; kill -HUP $$\n"
                    # a command the script starts inherits the ignored signals
                    "bash -c 'kill -INT $$; kill -TERM $$; kill -HUP $$; echo child-finished'\n"
                    "echo script-finished\n"
                    "echo to-stderr >&2\n"
                    "exit 7")],
                capture_output=True, text=True, timeout=30, check=False,
            )
            # The exit status survives the EXIT trap that shows the log.
            self.assertEqual(result.returncode, 7, result.stderr)
            # Output before the call goes where it went; after it, to the run's own log, which is shown on standard
            # error once, in order, after the note.
            self.assertEqual(result.stdout, "before\n")
            logs = run_logs(tmp)
            self.assertEqual(len(logs), 1)
            lines = result.stderr.splitlines()
            self.assertEqual(len(lines), 4, result.stderr)
            self.assertIn("ignores Ctrl+C", lines[0])
            self.assertIn(f"tail -f {logs[0]}", lines[0])
            self.assertEqual(lines[1:], ["child-finished", "script-finished", "to-stderr"])
            self.assertEqual(logs[0].read_text().splitlines(), lines)

    def test_a_run_gets_a_new_log_and_removes_the_earlier_ones(self):
        with tempfile.TemporaryDirectory() as tmp:
            first = subprocess.run(["bash", "-c", finish_script(tmp, "echo run-0")],
                                   capture_output=True, text=True, timeout=30, check=False)
            self.assertEqual(first.returncode, 0, first.stderr)
            [old] = run_logs(tmp)
            # the earlier run's log is still open for its copy: it stays readable through that descriptor
            with old.open() as held:
                second = subprocess.run(["bash", "-c", finish_script(tmp, "echo run-1")],
                                        capture_output=True, text=True, timeout=30, check=False)
                self.assertEqual(second.returncode, 0, second.stderr)
                self.assertIn("run-0", held.read())
            [new] = run_logs(tmp)
            self.assertNotEqual(new, old)
            self.assertIn("run-1", new.read_text())
            self.assertNotIn("run-0", new.read_text())
            self.assertNotIn("incomplete", first.stderr + second.stderr)

    def test_the_log_is_opened_before_the_lock_is_released(self):
        with tempfile.TemporaryDirectory() as tmp:
            # The next run waits on the lock while this one holds it, takes it as soon as it is released, and removes
            # this run's log as a run does: the copy still has the whole log, through the descriptor opened under
            # the lock. (The next run's output goes elsewhere, so it is not part of this run's.)
            lock = shlex.quote(str(Path(tmp) / "lock"))
            prune = shlex.quote(str(Path(tmp) / "run.log")) + ".??????"
            taken = Path(tmp) / "taken"
            result = subprocess.run(
                ["bash", "-c", finish_script(
                    tmp,
                    f"( exec 9> {lock} >/dev/null 2>&1 7>&-; flock 9; rm -f -- {prune}; "
                    f"touch {shlex.quote(str(taken))} ) &\n"
                    # the copy starts only once the next run has had the lock: the gap made wide
                    "tail() { sleep 0.5; command tail \"$@\"; }\n"
                    "echo the-report")],
                capture_output=True, text=True, timeout=30, check=False,
            )
            for _ in range(200):
                if taken.exists():
                    break
                time.sleep(0.05)
            self.assertTrue(taken.exists())
            self.assertEqual(run_logs(tmp), [])
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("the-report", result.stderr)
            self.assertNotIn("incomplete", result.stderr)

    def test_a_timeout_during_the_copy_keeps_the_runs_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            # A caller's timeout sends SIGTERM to the script alone while the copy waits for a stalled reader: the copy
            # ends, and the script exits with the run's own status.
            done = Path(tmp) / "done"
            reader, writer = stalled_reader()
            process = subprocess.Popen(
                ["bash", "-c", finish_script(tmp, "for i in $(seq 1 4000); do echo line-$i-padding-padding; done\n"
                                                  f"touch {shlex.quote(str(done))}\nexit 3")],
                stdout=subprocess.DEVNULL, stderr=writer,
            )
            writer.close()
            try:
                # the run has done its work (before that, the lock may be free only because it is not taken yet)
                for _ in range(200):
                    if done.exists():
                        break
                    time.sleep(0.05)
                self.assertTrue(done.exists())
                for _ in range(200):
                    lock = subprocess.run(["flock", "-n", str(Path(tmp) / "lock"), "true"], timeout=10, check=False)
                    if lock.returncode == 0:
                        break
                    time.sleep(0.05)
                self.assertEqual(lock.returncode, 0)
                self.assertIsNone(process.poll())
                process.terminate()
                self.assertEqual(process.wait(timeout=10), 3)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                reader.close()

    def test_a_signal_before_the_write_is_named_still_ends_it(self):
        # The signal came after the report started its write but before `copy` named it: the handler found nothing to
        # end and only recorded `cut`. Waiting for that write (here one that would take 30 s, as a stalled terminal
        # would) ends it at once.
        start = time.monotonic()
        result = bash("cut=1\ncopy=\"\"\nsleep 30 &\nnv_rs_wait_report $!\necho waited", capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("waited", result.stdout)
        self.assertLess(time.monotonic() - start, 10)

    def test_a_removed_log_with_a_reader_gone_keeps_the_runs_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            # the log is gone before the EXIT trap and the original standard error has no reader: no diagnostic of the
            # trap reaches that pipe, and the run's status stays
            process = subprocess.Popen(
                ["bash", "-c", finish_script(tmp, "sleep 0.5\n" + f"rm -f -- {shlex.quote(str(Path(tmp) / 'run.log'))}.??????\n"
                                                  "exit 4", before="sleep 0.5")],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            process.stdout.close()
            process.stderr.close()
            self.assertEqual(process.wait(timeout=30), 4)

    def test_a_log_that_cannot_be_created_stops_before_any_change(self):
        with tempfile.TemporaryDirectory() as tmp:
            changed = Path(tmp) / "changed"
            result = subprocess.run(
                ["bash", "-c", finish_script(tmp, f"touch {shlex.quote(str(changed))}",
                                             prefix=Path(tmp) / "missing" / "run.log")],
                capture_output=True, text=True, timeout=30, check=False,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("stopping before any change", result.stderr)
            self.assertNotIn("ignores Ctrl+C", result.stderr)
            self.assertFalse(changed.exists())

    def test_a_log_that_stops_taking_writes_does_not_stop_the_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            done = Path(tmp) / "done"
            # The log stops taking writes after a few KiB (a file size limit here, a full /run on a desktop): the cat
            # that writes it drains the rest, and the script runs to its end.
            result = subprocess.run(
                ["bash", "-c", finish_script(
                    tmp,
                    "for i in $(seq 1 2000); do echo line-$i; echo err-$i >&2; done\n"
                    f"touch {shlex.quote(str(done))}",
                    before="trap '' XFSZ; ulimit -f 4")],
                capture_output=True, text=True, timeout=30, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(done.exists())
            [log] = run_logs(tmp)
            text = log.read_text()
            self.assertIn("line-1\n", text)
            self.assertNotIn("line-2000", text)
            self.assertIn(f"note: {log} is incomplete", result.stderr.splitlines()[-1])

    def test_the_log_is_bounded(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                ["bash", "-c", finish_script(tmp, "for i in $(seq 1 2000); do echo line-$i; done")],
                capture_output=True, text=True, timeout=30, check=False,
                env={**os.environ, "NV_RS_RUN_LOG_MAX": "4096"},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            [log] = run_logs(tmp)
            # the note the script writes itself, then at most the limit
            note = log.read_text().splitlines(keepends=True)[0]
            self.assertLessEqual(log.stat().st_size, len(note) + 4096)
            self.assertIn(f"note: {log} is incomplete", result.stderr.splitlines()[-1])

    def test_a_closed_standard_error_is_no_reason_to_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            done = Path(tmp) / "done"
            result = subprocess.run(
                ["bash", "-c", finish_script(tmp, f"echo out; echo err >&2; touch {shlex.quote(str(done))}",
                                             before="exec 2>&-")],
                capture_output=True, text=True, timeout=30, check=False,
            )
            self.assertEqual(result.returncode, 0)
            self.assertTrue(done.exists())
            self.assertIn("err", run_logs(tmp)[0].read_text())

    def test_a_reader_that_went_away_does_not_stop_the_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            done = Path(tmp) / "done"
            # The terminal or SSH session closes: writes to the script's original output fail (here already the note,
            # which then ends only the subshell that prints it). Under set -e an echo that failed would stop the script;
            # the script writes to the log's cat instead.
            process = subprocess.Popen(
                ["bash", "-c", finish_script(
                    tmp,
                    "sleep 0.5\n"
                    "for i in $(seq 1 2000); do echo line-$i; echo err-$i >&2; done\n"
                    f"touch {shlex.quote(str(done))}",
                    before="sleep 0.5")],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            process.stdout.close()
            process.stderr.close()
            self.assertEqual(process.wait(timeout=30), 0)
            self.assertTrue(done.exists())
            # the EXIT trap waited for the cat: the log is complete when the script has ended
            text = run_logs(tmp)[0].read_text()
            self.assertIn("line-2000", text)
            self.assertIn("err-2000", text)

    def test_a_stalled_reader_neither_blocks_the_script_nor_holds_the_lock(self):
        with tempfile.TemporaryDirectory() as tmp:
            done = Path(tmp) / "done"
            # A reader that stays open and reads nothing (a terminal stopped with Ctrl+S, a stalled SSH session): the
            # script writes far more than the stream holds (within the log's limit) and still reaches its end; only the final copy
            # of the log waits
            # for the reader, after the lock is released, and it can be interrupted again.
            reader, writer = stalled_reader()
            process = subprocess.Popen(
                ["bash", "-c", finish_script(
                    tmp,
                    "for i in $(seq 1 4000); do echo line-$i-padding-padding-padding; done\n"
                    f"touch {shlex.quote(str(done))}")],
                stdout=subprocess.DEVNULL, stderr=writer, start_new_session=True,
            )
            writer.close()
            try:
                for _ in range(200):
                    if done.exists():
                        break
                    time.sleep(0.05)
                self.assertTrue(done.exists())
                # The lock is free while the copy of the log waits for the reader.
                for _ in range(200):
                    lock = subprocess.run(["flock", "-n", str(Path(tmp) / "lock"), "true"], timeout=10, check=False)
                    if lock.returncode == 0:
                        break
                    time.sleep(0.05)
                self.assertEqual(lock.returncode, 0)
                self.assertIsNone(process.poll())
                # Ctrl+C reaches the terminal's whole process group: it ends the copy, and the run's status stays
                os.killpg(process.pid, signal.SIGINT)
                self.assertEqual(process.wait(timeout=10), 0)
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
                reader.close()


if __name__ == "__main__":
    unittest.main()
