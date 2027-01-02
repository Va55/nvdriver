"""Bounded subprocess runs for offline tests that may start descendants."""

from contextlib import contextmanager, suppress
import os
import signal
import subprocess
from threading import current_thread, main_thread
import time


def _restore_handlers(handlers):
    items = [
        (signum, handler)
        for signum, handler in handlers.items()
        if handler is not None
    ]
    if not items:
        return
    # Restore SIGINT last so SIGINT remains deferred while earlier handlers
    # are restored even on platforms without pthread_sigmask.
    items = [i for i in items if i[0] != signal.SIGINT] + [
        i for i in items if i[0] == signal.SIGINT
    ]
    prev_mask = None
    if hasattr(signal, "pthread_sigmask"):
        prev_mask = signal.pthread_sigmask(
            signal.SIG_BLOCK, {signum for signum, _ in items}
        )
    first_exc = None
    idx = 0
    try:
        while idx < len(items):
            try:
                signum, handler = items[idx]
                signal.signal(signum, handler)
                idx += 1
            except (KeyboardInterrupt, SystemExit) as exc:
                if first_exc is None:
                    first_exc = exc
            except Exception as exc:
                if first_exc is None:
                    first_exc = exc
                idx += 1
    finally:
        if prev_mask is not None:
            signal.pthread_sigmask(signal.SIG_SETMASK, prev_mask)
    if first_exc is not None:
        raise first_exc


@contextmanager
def termination_as_exit():
    """Unwind on termination signals so the private child group can be killed."""
    if current_thread() is not main_thread():
        yield
        return
    installed = {}
    exiting = False

    def terminate(signum, _frame):
        nonlocal exiting
        if not exiting:
            exiting = True
            raise SystemExit(128 + signum)

    try:
        for signum in (signal.SIGTERM, signal.SIGHUP):
            if signal.getsignal(signum) == signal.SIG_DFL:
                installed[signum] = signal.SIG_DFL
                signal.signal(signum, terminate)
        yield
    finally:
        _restore_handlers(installed)


@contextmanager
def _defer_cancellation(signals=(signal.SIGINT, signal.SIGTERM, signal.SIGHUP)):
    """Record the first arrival of each signal without changing signal masks."""
    pending = []
    seen = set()
    handlers = {}

    def record(signum, frame):
        if signum not in seen:
            seen.add(signum)
            pending.append((handlers[signum], signum, frame))

    try:
        if current_thread() is main_thread():
            for signum in signals:
                handler = signal.getsignal(signum)
                if callable(handler):
                    handlers[signum] = handler
                    signal.signal(signum, record)
        yield pending
    finally:
        _restore_handlers(handlers)


def require_default_sigchld(who):
    """For the start of a private group. With any other disposition its leader
    can be reaped by somebody else, and then nothing pins the group ID."""
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise RuntimeError(f"{who} requires the default SIGCHLD disposition")


def _owns_group(proc, error):
    if proc.returncode is not None:
        return False
    if not hasattr(os, "waitid"):
        # communicate's own timeout leaves the leader unreaped. For other
        # errors poll can prove ownership of a live child, but may reap an
        # exited child. In that case the PGID can no longer be trusted.
        return isinstance(error, subprocess.TimeoutExpired) or proc.poll() is None
    try:
        os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return False
    return True


def _communicate(proc, input, timeout):
    wait = proc._wait

    def wait_before_interrupt(timeout):
        # CPython's wait and communicate both clear this before their SIGINT
        # grace wait. Even _wait(0) can reap the leader and release the PGID.
        if proc._sigint_wait_secs == 0:
            raise subprocess.TimeoutExpired(proc.args, timeout)
        return wait(timeout=timeout)

    proc._wait = wait_before_interrupt
    try:
        return proc.communicate(input=input, timeout=timeout)
    finally:
        del proc._wait


class _Termination(BaseException):
    pass


@contextmanager
def _termination(enabled):
    installed = []
    pending = None
    ready = False
    terminate_hook = None

    def terminate(signum, _frame):
        nonlocal pending
        if pending is None:
            pending = signum
            if ready:
                if terminate_hook is not None:
                    terminate_hook()
                raise _Termination(signum)

    def arm(on_terminate=None):
        nonlocal ready, terminate_hook
        terminate_hook = on_terminate
        ready = True
        if pending is not None:
            if terminate_hook is not None:
                terminate_hook()
            raise _Termination(pending)

    def disarm():
        nonlocal ready
        ready = False
        return pending

    try:
        if enabled and current_thread() is main_thread():
            for signum in (signal.SIGTERM, signal.SIGHUP):
                if signal.getsignal(signum) == signal.SIG_DFL:
                    signal.signal(signum, terminate)
                    installed.append(signum)
        yield arm, disarm
    finally:
        ready = False
        for signum in installed:
            signal.signal(signum, signal.SIG_DFL)
        if pending is not None:
            # unittest catches SystemExit. Restore the original signal exit.
            os.kill(os.getpid(), pending)


@contextmanager
def _sigint_deferral():
    """Defer SIGINT during process-group cleanup so SIGKILL and reap always run."""
    if current_thread() is not main_thread():
        yield (lambda: None, lambda _flag=True: None)
        return
    prev = signal.getsignal(signal.SIGINT)
    if prev == signal.SIG_IGN:
        yield (lambda: None, lambda _flag=True: None)
        return

    deferring = False
    interrupted = False
    suppress_resend = False

    def handle_sigint(signum, frame):
        nonlocal deferring, interrupted
        if deferring:
            interrupted = True
            return
        # Switch to deferral immediately so a follow-up SIGINT cannot abort
        # cleanup before SIGKILL escalation and reaping complete.
        deferring = True
        if callable(prev):
            prev(signum, frame)
            # Custom handler returned without raising; resume active delivery.
            deferring = False
        elif prev == signal.SIG_DFL:
            interrupted = True
            raise _Termination(signum)

    def defer():
        nonlocal deferring
        deferring = True

    def set_suppress_resend(flag=True):
        nonlocal suppress_resend
        suppress_resend = flag

    signal.signal(signal.SIGINT, handle_sigint)
    try:
        yield defer, set_suppress_resend
    finally:
        signal.signal(signal.SIGINT, prev)
        if interrupted and not suppress_resend:
            os.kill(os.getpid(), signal.SIGINT)


def _cleanup_group(proc, error, signum, *, termination_grace=0):
    grace_signal = signum if signum is not None else (signal.SIGTERM if termination_grace else None)
    grace_seconds = termination_grace if termination_grace > 0 else (0.25 if signum is not None else 0)
    with suppress(OSError):
        if _owns_group(proc, error):
            try:
                if grace_signal is not None:
                    with suppress(ProcessLookupError):
                        os.killpg(proc.pid, grace_signal)
                        # Do not reap the leader before the final group signal;
                        # an interrupt during the grace wait proceeds straight to
                        # SIGKILL without replacing the original failure.
                        with suppress(BaseException):
                            time.sleep(grace_seconds)
            finally:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                with suppress(subprocess.TimeoutExpired):
                    proc.wait(timeout=1)


def run_process_group(argv, *, timeout, check=False, capture_output=False, input=None,
                      forward_termination=False, termination_grace=0, **kwargs):
    """Run in a private session and clean up its owned group on failure.
    A reaped leader no longer pins the group ID, so later failures such as
    text decoding or a nonzero exit cannot safely trigger a group signal.

    The calling test must keep the default SIGCHLD disposition and must not
    reap this runner's children from elsewhere.
    """
    require_default_sigchld("run_process_group")
    if input is not None:
        if kwargs.get("stdin") is not None:
            raise ValueError("stdin and input arguments may not both be used.")
        kwargs["stdin"] = subprocess.PIPE
    if capture_output:
        if kwargs.get("stdout") is not None or kwargs.get("stderr") is not None:
            raise ValueError("stdout and stderr cannot be passed with capture_output")
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    with _termination(forward_termination) as (arm, disarm):
        with _sigint_deferral() as (defer_sigint, suppress_sigint_resend):
            proc = None
            succeeded = False
            failed_error = None
            signum = None
            try:
                try:
                    pending = []
                    try:
                        with _defer_cancellation() as pending:
                            proc = subprocess.Popen(argv, start_new_session=True, **kwargs)
                    finally:
                        ordered = [p for p in pending if p[1] != signal.SIGINT] + [
                            p for p in pending if p[1] == signal.SIGINT
                        ]
                        for handler, pending_signum, frame in ordered:
                            handler(pending_signum, frame)
                            if disarm() is not None:
                                break
                    arm(on_terminate=defer_sigint)
                    stdout, stderr = _communicate(proc, input, timeout)
                    succeeded = True
                except BaseException as error:
                    defer_sigint()
                    failed_error = error
                    signum = disarm()
                    raise
            finally:
                defer_sigint()
                if signum is None:
                    signum = disarm()
                if signum is not None:
                    suppress_sigint_resend(True)
                cleanup_pending = []
                if proc is not None:
                    if not succeeded:
                        # An unreaped leader pins the PGID, even if a descendant
                        # alone holds a pipe open. Cleanup errors must not replace
                        # the communication failure.
                        with _defer_cancellation(
                            signals=(signal.SIGTERM, signal.SIGHUP)
                        ) as cleanup_pending:
                            _cleanup_group(
                                proc,
                                failed_error,
                                signum,
                                termination_grace=termination_grace,
                            )
                    for stream in (proc.stdin, proc.stdout, proc.stderr):
                        if stream is not None:
                            # communicate already closed its pipes on success. A failed
                            # flush during cleanup must not mask a communication error.
                            with suppress(OSError):
                                stream.close()
                if signum is None and cleanup_pending:
                    for handler, pending_signum, frame in cleanup_pending:
                        try:
                            handler(pending_signum, frame)
                        except BaseException:
                            suppress_sigint_resend(True)
                            raise
                        if disarm() is not None:
                            suppress_sigint_resend(True)
                            break

    result = subprocess.CompletedProcess(argv, proc.returncode, stdout, stderr)
    if check:
        result.check_returncode()
    return result
