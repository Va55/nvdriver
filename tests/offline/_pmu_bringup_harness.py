"""Shared rustc compile-and-run helper for offline pmu_bringup.rs tests."""

import fcntl
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
BRINGUP_RS = ROOT / "src/nvidia/kernel/pmu_bringup.rs"
HOST_RLIB_DIR = ROOT / "target/host-rlib"
BUILD_TIMEOUT = 180
RUN_TIMEOUT = 60
TERM_GRACE = 2.0


def worker_channels(source):
    """Compile the same channel mapping and publication logic in both Rust fixtures."""
    start = source.index("#[derive(Clone, Copy)]\n#[repr(u32)]\nenum HwmonChannel")
    end = source.index("\n}", source.index("impl HwmonChannel", start)) + 2
    return "#[allow(dead_code)]\n" + source[start:end].replace(
        '#[cfg(not(nv_rs_edu_guest))]', '#[allow(dead_code)]'
    )


def rust_function(source, name):
    start = source.index(f"fn {name}(")
    return source[start:source.index("\n}", start) + 2]


class _SigtermInterrupt(BaseException):
    def __init__(self, signum: int, frame: object) -> None:
        super().__init__(signum)
        self.signum = signum
        self.frame = frame


def _wait_leader_without_reap(pid: int, grace: float) -> None:
    """Wait up to ``grace`` seconds for ``pid`` to exit without reaping it."""
    deadline = time.monotonic() + grace
    while time.monotonic() < deadline:
        try:
            info = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return
        if info is not None:
            return
        time.sleep(0.05)


def _stop_group(proc: subprocess.Popen) -> None:
    """Terminate an isolated process group without signaling after PID reuse."""
    if proc.returncode is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    _wait_leader_without_reap(proc.pid, TERM_GRACE)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=TERM_GRACE)
    except subprocess.TimeoutExpired:
        pass


def _cleanup_interrupted_build_dirs(cache_root: Path) -> None:
    """Remove leftover ``.build.*`` staging dirs when no active build holds ``.build.lock``."""
    lock_path = cache_root / ".build.lock"
    if not lock_path.exists():
        return
    try:
        fd = os.open(str(lock_path), os.O_RDWR)
    except OSError:
        return
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        try:
            fd_stat = os.fstat(fd)
            path_stat = os.stat(lock_path)
        except OSError:
            return
        if (fd_stat.st_dev, fd_stat.st_ino) != (path_stat.st_dev, path_stat.st_ino):
            return
        for entry in cache_root.iterdir():
            if entry.name.startswith(".build.") and entry.is_dir() and not entry.is_symlink():
                shutil.rmtree(entry, ignore_errors=True)
    finally:
        os.close(fd)


def _run_bounded(
    cmd: list[object],
    *,
    cwd: Path | None = None,
    timeout: float,
    capture_stdout: bool = False,
    on_interrupt: object = None,
) -> subprocess.CompletedProcess:
    prev_handler = None
    installed_sigterm = False
    if (
        threading.current_thread() is threading.main_thread()
        and signal.getsignal(signal.SIGTERM) != signal.SIG_IGN
    ):
        def _handle_sigterm(signum: int, frame: object) -> None:
            raise _SigtermInterrupt(signum, frame)

        prev_handler = signal.signal(signal.SIGTERM, _handle_sigterm)
        installed_sigterm = True

    proc = None
    sigterm_exc: _SigtermInterrupt | None = None
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            stdout=subprocess.PIPE if capture_stdout else None,
            text=capture_stdout,
            start_new_session=True,
        )
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
        except _SigtermInterrupt as exc:
            _stop_group(proc)
            if callable(on_interrupt):
                on_interrupt()
            sigterm_exc = exc
            stdout, stderr = None, None
        except BaseException:
            _stop_group(proc)
            if callable(on_interrupt):
                on_interrupt()
            raise
    except _SigtermInterrupt as exc:
        sigterm_exc = exc
        stdout, stderr = None, None
    finally:
        if proc is not None and proc.stdout is not None:
            proc.stdout.close()
        if installed_sigterm:
            signal.signal(signal.SIGTERM, prev_handler)

    if sigterm_exc is not None:
        if prev_handler == signal.SIG_DFL:
            os.kill(os.getpid(), signal.SIGTERM)
        elif callable(prev_handler):
            prev_handler(sigterm_exc.signum, sigterm_exc.frame)
        raise SystemExit(128 + signal.SIGTERM)

    assert proc is not None
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, cmd, output=stdout, stderr=stderr)
    return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)


def compile_and_run(source: str, stem: str, *, test_args: tuple[str, ...] = ()) -> None:
    libs = _run_bounded(
        [sys.executable, "tools/ensure_host_rlibs.py"],
        cwd=ROOT,
        timeout=BUILD_TIMEOUT,
        capture_stdout=True,
        on_interrupt=lambda: _cleanup_interrupted_build_dirs(HOST_RLIB_DIR),
    ).stdout.strip()
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / f"{stem}.rs"
        path.write_text(source, encoding="utf-8")
        runner = path.with_suffix("")
        _run_bounded(
            [
                os.environ.get("RUSTC", "rustc"), "--edition=2024", "--test", "-Dwarnings",
                "-L", f"dependency={libs}", "--extern", f"nv_rs_abi={libs}/libnv_rs_abi.rlib",
                "--extern", f"nv_rs_core={libs}/libnv_rs_core.rlib", path, "-o", runner,
            ],
            cwd=ROOT,
            timeout=BUILD_TIMEOUT,
        )
        _run_bounded([runner, *test_args], timeout=RUN_TIMEOUT)
