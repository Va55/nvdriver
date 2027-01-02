"""For tests that wait for processes which are not their own children. A zombie is over, too."""
import contextlib
import errno
import fcntl
import os
import select
import signal
import subprocess
import time
from pathlib import Path

if __package__:
    from . import _process_group
else:
    import _process_group


def wait_pid_file(path: Path, timeout: float = 5.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            text = path.read_text(encoding="utf-8").strip()
            if text:
                return int(text)
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for PID file {path}")


def is_pid_running(pid: int) -> bool:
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


def wait_pid_gone(pid: int, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not is_pid_running(pid):
            return True
        time.sleep(0.02)
    return not is_pid_running(pid)


def wait_until(check, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while not check():
        if time.monotonic() >= deadline:
            raise AssertionError(f"not so within {timeout} s")
        time.sleep(0.01)


def write_stand_in(path: Path, root: Path) -> None:
    """A command that goes on for longer than a test. First its PID is in root/stuck, else it ends at once. With TEST_APART=1
    it gets a session of its own then, with the same PID. Last there is root/stuck.ready."""
    path.write_text(f"""#!/bin/sh
if [ "$1" != apart ]; then
    echo $$ > '{root}/stuck.new' && mv '{root}/stuck.new' '{root}/stuck' || exit 1
    read -r noted < '{root}/stuck' && [ "$noted" = $$ ] || exit 1
    [ "$TEST_APART" != 1 ] || exec setsid "$0" apart
fi
: > '{root}/stuck.ready' && exec /bin/sleep 100
""")
    path.chmod(0o755)


def is_over(process: int, timeout: float = 0) -> bool:
    """Whether the process of this pidfd ends within the time. It is not reaped by that."""
    return bool(select.select([process], [], [], timeout)[0])


def end_by_pid_file(path: Path, root: Path) -> bool:
    """SIGKILL the process that wrote its PID into `path`, and wait for its end. False when it was over already.

    Only one that has the entry TEST_ROOT=`root` in its environment: the PID can be that of another process by now. What
    is looked at and what gets the signal is the same one, by its pidfd. `path` is gone then, so nothing looks again."""
    try:
        pid = int(path.read_text())
    except FileNotFoundError:
        return False
    if pid <= 0:
        raise ValueError(f"{path} has no PID, but {pid}")
    ended = False
    try:
        process = os.pidfd_open(pid)
    except OSError as error:
        if error.errno not in (errno.ESRCH, errno.EINVAL):  # EINVAL: only a session or group has that number still
            raise
    else:
        try:
            environ, give_up = Path(f"/proc/{pid}/environ"), time.monotonic() + 1
            while not (entries := environ.read_bytes()) and time.monotonic() < give_up and not is_over(process, 0.01):
                pass  # it is empty for a moment during an exec
            if os.fsencode(f"TEST_ROOT={root}") in entries.split(b"\0"):
                signal.pidfd_send_signal(process, signal.SIGKILL)
                if not is_over(process, 10):
                    raise AssertionError(f"the process of {path} does not end")
                ended = True
        except (FileNotFoundError, ProcessLookupError):
            pass
        except PermissionError:  # so for a zombie, and for a process of somebody else
            if not is_over(process):
                raise
        finally:
            os.close(process)
    path.unlink()
    return ended


def wait_unreaped(run: subprocess.Popen, timeout: float) -> None:
    """Wait for the end of `run`. Its PID and its process group stay its own until somebody calls run.wait()."""
    process = os.pidfd_open(run.pid)
    try:
        if not is_over(process, timeout):
            raise subprocess.TimeoutExpired(run.args, timeout)
    finally:
        os.close(process)


def start_group(command: list[str], **options) -> subprocess.Popen:
    """Start the command as the leader of a session of its own, for signal_group() and end_group()."""
    _process_group.require_default_sigchld("start_group")
    return subprocess.Popen(command, start_new_session=True, **options)


def signal_group(run: subprocess.Popen, signum: int) -> None:
    """For a `run` of start_group(). Only while it is not reaped, else its number can be that of another group."""
    if not _process_group._owns_group(run, None):
        raise AssertionError(f"{run.args} is not there any more")
    os.killpg(run.pid, signum)


def end_group(run: subprocess.Popen, *, strict: bool = False) -> None:
    """SIGKILL what is left of the process group of `run`, if that is still its own, and reap `run`.

    Best effort by default, so that it does not replace an exception that led here. With `strict`, an error while
    checking the ownership or signalling the group is raised instead."""
    if not strict:
        _process_group._cleanup_group(run, None, None)
        run.wait(10)
        return
    if _process_group._owns_group(run, None):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(run.pid, signal.SIGKILL)
    run.wait(10)


def is_unlocked(path: Path) -> bool:
    """Whether nobody has a lock on the file. It writes nothing, unlike a run that takes HOST_LOCK."""
    with open(path, "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        return True


def lock_is_free(gpu_binding) -> bool:
    """Whether another tool gets gpu_binding.HOST_LOCK now. That tool is a run, so the lock has another token then."""
    with contextlib.suppress(SystemExit):
        os.close(gpu_binding.lock_host())
        return True
    return False
