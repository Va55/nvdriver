# SPDX-License-Identifier: MIT
"""Process-group-isolated Cargo runner shared by host GPU test scripts."""

import os
import selectors
import signal
import socket
import subprocess
import sys
import threading
import time

CARGO_TEST_TIMEOUT = 300
CARGO_KILL_GRACE = 5


# Keep the group leader alive after Cargo is reaped until the caller releases
# it. This pins the group ID throughout cancellation, even without waitid.
_GROUP_LEADER = r"""
import signal
import socket
import subprocess
import sys

signal.signal(signal.SIGCHLD, signal.SIG_DFL)
with socket.socket(fileno=int(sys.argv[1])) as channel:
    try:
        result = subprocess.run(sys.argv[2:], check=False)
        channel.sendall(str(result.returncode).encode() + b"\n")
    except OSError as exc:
        channel.sendall(f"error:{exc.errno}\n".encode())
    channel.recv(1)
"""


def _group_alive(pgid):
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _group_has_live_members(pgid):
    """Return True if any live member of `pgid` exists, False if none, or None if unknown."""
    if not _group_alive(pgid):
        return False
    if not sys.platform.startswith("linux") or not os.path.isfile("/proc/self/stat"):
        return None
    try:
        entries = os.scandir("/proc")
    except OSError:
        return None
    with entries:
        for entry in entries:
            if not (entry.name.isascii() and entry.name.isdigit()):
                continue
            pid = int(entry.name)
            try:
                if os.getpgid(pid) != pgid:
                    continue
                with open(f"/proc/{pid}/stat", encoding="utf-8", errors="replace") as stat_file:
                    stat = stat_file.read()
            except OSError:
                continue
            rparen = stat.rfind(")")
            if rparen == -1:
                continue
            fields = stat[rparen + 2 :].split()
            if len(fields) < 18:
                continue
            try:
                pgrp = int(fields[2])
                num_threads = int(fields[17])
            except ValueError:
                continue
            if pgrp != pgid:
                continue
            if fields[0] not in ("Z", "X", "x") or num_threads > 1:
                return True
    return False


def _cleanup_process_group(proc, grace):
    reaped = proc.returncode is not None
    if reaped and not _group_alive(proc.pid):
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        if reaped:
            return
    deadline = time.monotonic() + grace
    has_waitid = callable(getattr(os, "waitid", None))
    # Never reap the leader before the last group signal.
    while True:
        leader_exited = reaped
        if not reaped and has_waitid:
            try:
                leader_exited = (
                    os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None
                )
            except ChildProcessError:
                reaped = True
                leader_exited = True

        if reaped and not _group_alive(proc.pid):
            # A reaped leader no longer pins the group ID; never signal a dead group.
            return
        if (leader_exited or not has_waitid) and _group_has_live_members(proc.pid) is False:
            break

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(0.02, remaining))

    if not _group_alive(proc.pid):
        if not reaped:
            try:
                proc.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                pass
        return
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass


def _wait_readable(channel, timeout):
    with selectors.DefaultSelector() as selector:
        selector.register(channel, selectors.EVENT_READ)
        return bool(selector.select(timeout=timeout))


def run_cargo_test(cargo, manifest_path, *, timeout=CARGO_TEST_TIMEOUT, grace=CARGO_KILL_GRACE):
    """Run `cargo test --manifest-path ...` in its own process group with timeout cleanup."""
    cmd = [cargo, "test", "--manifest-path", str(manifest_path)]
    in_main = threading.current_thread() is threading.main_thread()
    if not in_main and signal.getsignal(signal.SIGCHLD) == signal.SIG_IGN:
        raise RuntimeError(
            "run_cargo_test cannot guarantee process-group cleanup from a worker thread while SIGCHLD is SIG_IGN"
        )
    prev_handlers = {}
    defer_signals = False
    pending_signal = None

    def _raise_signal(signum):
        if signum == signal.SIGTERM:
            raise SystemExit(128 + signal.SIGTERM)
        raise KeyboardInterrupt()

    def _on_signal(signum, _frame):
        nonlocal pending_signal
        if defer_signals:
            # Keep the first deferred signal so a later SIGINT cannot replace a SIGTERM.
            if pending_signal is None:
                pending_signal = signum
            return
        _raise_signal(signum)

    channel, child = socket.socketpair()
    proc = None
    try:
        defer_signals = True
        if in_main:
            for sig in (signal.SIGTERM, signal.SIGINT):
                prev = signal.getsignal(sig)
                if prev not in (signal.SIG_IGN, None):
                    prev_handlers[sig] = prev
                    signal.signal(sig, _on_signal)
        if in_main and signal.getsignal(signal.SIGCHLD) == signal.SIG_IGN:
            prev_chld = signal.signal(signal.SIGCHLD, signal.SIG_DFL)
            if prev_chld is not None:
                prev_handlers[signal.SIGCHLD] = prev_chld
        proc = subprocess.Popen(
            [sys.executable, "-c", _GROUP_LEADER, str(child.fileno()), *cmd],
            pass_fds=(child.fileno(),), start_new_session=True,
        )
        child.close()
        defer_signals = False
        if pending_signal is not None:
            signum = pending_signal
            pending_signal = None
            _raise_signal(signum)
        if not _wait_readable(channel, timeout):
            raise subprocess.TimeoutExpired(cmd, timeout)
        with channel.makefile("rb") as stream:
            status = stream.readline()
        if not status:
            raise RuntimeError("Cargo group leader exited without reporting a result")
        if status.startswith(b"error:"):
            error = int(status[6:])
            raise OSError(error, os.strerror(error), cargo)
        returncode = int(status)
    except BaseException:
        defer_signals = True
        if proc is not None:
            _cleanup_process_group(proc, grace)
            proc = None
        raise
    finally:
        defer_signals = True
        try:
            try:
                child.close()
                channel.close()
                if proc is not None:
                    if pending_signal is not None and proc.returncode is None:
                        _cleanup_process_group(proc, grace)
                    else:
                        if proc.returncode is None and callable(getattr(os, "waitid", None)):
                            try:
                                os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT)
                            except ChildProcessError:
                                pass
                        if pending_signal is not None and proc.returncode is None:
                            _cleanup_process_group(proc, grace)
                        else:
                            proc.wait()
                            if pending_signal is not None and _group_alive(proc.pid):
                                _cleanup_process_group(proc, grace)
            except BaseException:
                # Clean up even if the leader was already reaped: its group may still have members.
                if proc is not None:
                    _cleanup_process_group(proc, grace)
                raise
        finally:
            restore_exc = None
            restore_sigs = [s for s in (signal.SIGTERM, signal.SIGINT) if s in prev_handlers]
            old_mask = None
            if in_main and restore_sigs and hasattr(signal, "pthread_sigmask"):
                old_mask = signal.pthread_sigmask(signal.SIG_BLOCK, restore_sigs)
            try:
                for sig in (signal.SIGCHLD, signal.SIGTERM, signal.SIGINT):
                    if sig not in prev_handlers:
                        continue
                    prev = prev_handlers[sig]
                    if prev is None:
                        continue
                    while True:
                        try:
                            signal.signal(sig, prev)
                            break
                        except (KeyboardInterrupt, SystemExit) as exc:
                            if restore_exc is None:
                                restore_exc = exc
                        except Exception as exc:
                            if restore_exc is None:
                                restore_exc = exc
                            break
            finally:
                if old_mask is not None:
                    signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
        if pending_signal is not None:
            _raise_signal(pending_signal)
        if restore_exc is not None:
            raise restore_exc
    if returncode != 0:
        raise subprocess.CalledProcessError(returncode, cmd)
