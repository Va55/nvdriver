# SPDX-License-Identifier: MIT
"""Bounded subprocess helpers shared by host benchmark scripts."""

import os
import selectors
import signal
import subprocess
import sys
import time

GIT_TIMEOUT = 60
COMPILE_TIMEOUT = 120
CARGO_BUILD_TIMEOUT = 300
BENCH_TIMEOUT = 120
TOOL_TIMEOUT = 30
TERM_GRACE = 5.0


def _wait_leader_unreaped(pid, timeout):
    deadline = time.monotonic() + timeout
    while True:
        try:
            res = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            return True
        if res is not None:
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(0.02, remaining))


def _close_streams(proc):
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            stream.close()


def _terminate_process_group(proc):
    if proc.returncode is not None:
        return
    try:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        _wait_leader_unreaped(proc.pid, TERM_GRACE)
    finally:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        _close_streams(proc)
        try:
            proc.wait(timeout=TERM_GRACE)
        except subprocess.TimeoutExpired:
            print(
                f"warning: process group {proc.pid} did not exit within {TERM_GRACE:.0f}s after SIGKILL",
                file=sys.stderr,
            )


def _wait_and_drain_unreaped(proc, cmd, timeout):
    deadline = None if timeout is None else time.monotonic() + timeout
    with selectors.DefaultSelector() as sel:
        if proc.stdout is not None:
            os.set_blocking(proc.stdout.fileno(), False)
            sel.register(proc.stdout, selectors.EVENT_READ, "stdout")
        if proc.stderr is not None:
            os.set_blocking(proc.stderr.fileno(), False)
            sel.register(proc.stderr, selectors.EVENT_READ, "stderr")
        while sel.get_map():
            remaining = None if deadline is None else deadline - time.monotonic()
            if remaining is not None and remaining <= 0:
                raise subprocess.TimeoutExpired(cmd, timeout)
            events = sel.select(timeout=remaining)
            if not events:
                raise subprocess.TimeoutExpired(cmd, timeout)
            for key, _ in events:
                try:
                    data = os.read(key.fd, 65536)
                except BlockingIOError:
                    continue
                except OSError:
                    data = b""
                if not data:
                    sel.unregister(key.fileobj)
                    key.fileobj.close()
    if deadline is None:
        while not _wait_leader_unreaped(proc.pid, 0.2):
            pass
    else:
        remaining = max(0.0, deadline - time.monotonic())
        if not _wait_leader_unreaped(proc.pid, remaining):
            raise subprocess.TimeoutExpired(cmd, timeout)


def run_in_process_group(cmd, *, timeout=COMPILE_TIMEOUT, cwd=None, stdout=None, stderr=None):
    """Run a subprocess in its own process group and kill the group on timeout or interrupt."""
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=stdout,
        stderr=stderr,
        start_new_session=True,
    )
    try:
        _wait_and_drain_unreaped(proc, cmd, timeout)
    except BaseException:
        _terminate_process_group(proc)
        raise
    _close_streams(proc)
    proc.wait()
    if proc.returncode != 0:
        raise subprocess.CalledProcessError(proc.returncode, cmd)
