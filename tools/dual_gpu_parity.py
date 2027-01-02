#!/usr/bin/env python3
"""Side-by-side Dual-GPU Parity Harness:
Runs the exact same CUDA Driver API parity suite on:
  - Stock NVIDIA 580.178.04 driver (0000:1a:00.0, untouched)
  - Rust clean-room nvidia_rs.ko    (0000:b3:00.0, private mount namespace)
and compares attributes, memory transfers, kernel digests and statuses. GPU UUIDs are
checked for distinct device identity and retained in the report.

These two addresses are the defaults for a pair of V100. --stock-bdf and --rust-bdf name other GPUs,
--gpu selects the model (see PROFILES). A pair of Tesla P100 needs all three and --no-rebind.

Enforces all AGENTS.md safety rules:
  - Health check before starting, before the GPU is opened again after its restore, and at the end
    (no kernel oops in this boot, no blocked NVIDIA task)
  - Only the --rust-bdf GPU is ever unbound/bound to nvidia_rs
  - Fail-closed clean-unload gate (a V100 requires 4752001a 00000000 before rebinding stock nvidia,
    a P100 is never rebound: nvidia_rs logs no such confirmation for it)
  - A suite that timed out on nvidia_rs ends the run: the GPU stays marked and does not go back to stock nvidia
  - Optional --no-rebind mode keeps that GPU dedicated to nvidia_rs across iterations
    so stock nvidia.ko never re-opens it (avoiding nv_open_q rebind crashes)
"""
from __future__ import annotations

import argparse
import contextlib
import json
import os
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from typing import IO, Callable, Iterator, NamedTuple

if __package__:
    from . import dma_retention
    from .gpu_binding import (HOST_LOCK, KILL_TIMEOUT, LOCK_MARKER, TAINT_DIE_BIT, TIMED_OUT, TIMEOUTS, dirty_marks,
                              dirty_sentinel, kernel_health, lock_run, no_interrupt, normalize_bdf, refuse_override, stops_like_ctrl_c, waiting_stops)
else:
    import dma_retention
    from gpu_binding import (HOST_LOCK, KILL_TIMEOUT, LOCK_MARKER, TAINT_DIE_BIT, TIMED_OUT, TIMEOUTS, dirty_marks,
                             dirty_sentinel, kernel_health, lock_run, no_interrupt, normalize_bdf, refuse_override, stops_like_ctrl_c, waiting_stops)

ROOT = Path(__file__).resolve().parents[1]
SUITE_SRC = ROOT / "tools/cuda_parity_suite.c"
SUITE_BIN = ROOT / "target/hardware-hello/cuda-parity-suite"
CUBIN = ROOT / "target/hardware-hello/native_hello.sm70.cubin"
STOCK_BDF = "0000:1a:00.0"
RUST_BDF = "0000:b3:00.0"
REPORT_OUT = ROOT / "reports/dual-gpu-parity.json"
OUT_DIR = ROOT / "target/stage8b"
MODULE = ROOT / "kernel-open/nvidia_rs.ko"
HELPER = dma_retention.beside(MODULE)


class Profile(NamedTuple):
    # Default addresses. Empty: every host differs, so both have to be given.
    stock_bdf: str
    rust_bdf: str
    cubin: Path
    # The kernel log line that confirms stopped graphics engines. None: nvidia_rs writes no such
    # line for this GPU, so stock nvidia must not get it back in the same boot.
    unload_note: str | None


PROFILES = {
    "v100": Profile(STOCK_BDF, RUST_BDF, CUBIN, "4752001a 00000000"),
    # The cubin is tests/hardware/native_hello.cu built with -arch=sm_60.
    "p100": Profile("", "", CUBIN.with_name("native_hello.sm60.cubin"), None),
}


LOCK_BUSY = (f"ABORT: cannot lock {HOST_LOCK}: another tool that loads nvidia_rs or gives a GPU back is running, "
             "or sudo or python3 failed!")


SUDO_TIMEOUT = 600  # seconds for take_host_lock.py: sudo can ask for a password first
FD_SIZE = struct.calcsize("i")  # of an open file in a message
NO_FILE = -1


def files_in(records: list[tuple[int, int, bytes]]) -> Iterator[int]:
    """Each open file that came with a message."""
    for level, kind, content in records:
        if (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS):
            for start in range(0, len(content) - FD_SIZE + 1, FD_SIZE):
                yield int.from_bytes(content[start:start + FD_SIZE], sys.byteorder)


def receive_lock(sock: socket.socket, files: list[int]) -> bool:
    """Put all open files that came with the message of take_host_lock.py into `files`. Is it what it has to be?

    files[0] is there already, because there is room for one only. Whoever has the list closes what is in it."""
    data, records, flags, _ = sock.recvmsg(len(LOCK_MARKER) + 1, socket.CMSG_LEN(FD_SIZE), socket.MSG_CMSG_CLOEXEC)
    try:
        for place, file in enumerate(files_in(records)):
            files[place:place + 1] = [file]
    except BaseException:
        for file in files_in(records):
            if file not in files:
                quietly(os.close, file)
        raise
    cut = flags & (socket.MSG_CTRUNC | socket.MSG_TRUNC)
    return (data == LOCK_MARKER and not cut and len(records) == 1 and records[0][:2] == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
            and len(records[0][2]) == FD_SIZE)


def quietly(step: Callable, *arguments, **options) -> None:
    """One step of a cleanup: its failure neither stops the next step nor replaces the exception that led here."""
    with contextlib.suppress(Exception):
        step(*arguments, **options)


def show(said: IO[bytes]) -> None:
    said.seek(0)
    print(said.read().decode(errors="replace").strip(), file=sys.stderr)


def fetch_lock(files: list[int], mask: set[signal.Signals], said: IO[bytes]) -> bool:
    """Let take_host_lock.py put the open lock file into `files`. True when it did that and nothing else.

    For a no_interrupt() block. A stop signal ends the wait for sudo and is left waiting. `mask` is for sudo, and what it
    says goes into `said`."""
    helper, ends = None, ()
    try:
        ends = ours, theirs = socket.socketpair()
        helper = subprocess.Popen(["sudo", "python3", str(ROOT / "tools/take_host_lock.py"), str(HOST_LOCK)], stdin=theirs, stdout=said,
                                  stderr=said, preexec_fn=lambda: signal.pthread_sigmask(signal.SIG_SETMASK, mask))
        theirs.close()
        give_up = time.monotonic() + SUDO_TIMEOUT
        while not select.select([ours], [], [], 0.1)[0]:
            if waiting_stops():
                return False
            if time.monotonic() >= give_up:
                raise TimeoutError(f"no answer after {SUDO_TIMEOUT} s")
        right = receive_lock(ours, files)
        ours.settimeout(KILL_TIMEOUT)
        return helper.wait(timeout=KILL_TIMEOUT) == 0 and right and not ours.recv(1)  # and that was all
    except TIMEOUTS as error:
        quietly(print, error, file=sys.stderr)
        return False
    finally:
        for end in ends:  # take_host_lock.py cannot pass the lock on any more, and ends
            quietly(end.close)
        if helper is not None:  # nothing happens to one that is over
            quietly(helper.kill)  # not allowed for a real sudo, which can end by itself now
            quietly(helper.wait, timeout=KILL_TIMEOUT)


def give_up_lock(files: list[int], said: IO[bytes]) -> None:
    """Close all files that came, and show what sudo said."""
    for file in files:
        if file != NO_FILE:
            quietly(os.close, file)
    quietly(show, said)


def host_lock() -> int | None:
    """Take HOST_LOCK and return its open file, or None after the reason was printed.

    The file is only for root, so that no other user can hold it. take_host_lock.py opens and locks it and passes it on.
    This process has the lock then, and so has each command of sh_to_end(): killing this tool does not free it meanwhile.
    A stop signal has its effect after the cleanup here, whatever the caller does with it."""
    if signal.getsignal(signal.SIGCHLD) == signal.SIG_IGN:
        quietly(print, "SIGCHLD is ignored here, so a command that fails would look like one that worked", file=sys.stderr)
        return None
    lock, files = None, [NO_FILE]
    # Not our output: a sudo that hangs can go on after us, and whoever reads our output would wait for its end.
    said = tempfile.TemporaryFile()
    try:
        with no_interrupt() as mask:
            try:
                if fetch_lock(files, mask, said):
                    os.set_inheritable(files[0], True)
                    if not waiting_stops():  # the last look: one that comes later ends this process, or the except below
                        lock = files[0]
            finally:
                if lock is None:
                    give_up_lock(files, said)
        return lock
    except BaseException:
        if lock is not None:
            give_up_lock(files, said)
        raise
    finally:
        quietly(said.close)


def pci_device_id(bdf: str) -> str | None:
    try:
        return Path(f"/sys/bus/pci/devices/{bdf}/device").read_text().strip()
    except OSError:
        return None


def sh(cmd: str, check: bool = True, timeout: int = 45) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, shell=True, text=True, capture_output=True, check=check, timeout=timeout)


def sh_to_end(cmd: str, check: bool = True, note_after: float = 60) -> subprocess.CompletedProcess:
    """sh() for a command that changes or uses the GPU of nvidia_rs: it returns only when the command is over.

    There is no timeout, and Ctrl-C waits too. A probe or an unbind that the kernel is working on would go on
    after a kill, while this tool cleans up and gives the lock back."""
    with no_interrupt():
        # "exit" makes the shell stay until the command is over, because sudo does not pass the lock on.
        with subprocess.Popen(f"{cmd}; exit $?", shell=True, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, close_fds=False) as proc:
            try:
                out, err = proc.communicate(timeout=note_after)
            except subprocess.TimeoutExpired:
                print(f"NOTE: still working after {note_after:g} s. This run waits until it is over: {cmd}", flush=True)
                out, err = proc.communicate()
    result = subprocess.CompletedProcess(cmd, proc.returncode, out, err)
    if check:
        result.check_returncode()
    return result


def check_health() -> tuple[int | None, bool]:
    """The taint value, None when it cannot be read, and whether the host is healthy by that same value."""
    taint, problem = kernel_health()
    if problem:
        print(f"UNHEALTHY: {problem}. Stop all GPU work")
    return taint, problem is None


CUDA_UUID_RE = re.compile(r"[0-9a-f]{32}")
DMESG_TS_RE = re.compile(r"^\[\s*([0-9]+\.[0-9]+)\]")


def last_dmesg_timestamp(dmesg_text: str) -> float:
    for line in reversed(dmesg_text.splitlines()):
        m = DMESG_TS_RE.match(line)
        if m:
            return float(m.group(1))
    return 0.0


def filter_dmesg_since(dmesg_text: str, since_ts: float, bdf: str) -> str:
    kept = []
    for line in dmesg_text.splitlines():
        m = DMESG_TS_RE.match(line)
        if m and float(m.group(1)) > since_ts and ("nvidia_rs" in line or bdf in line):
            kept.append(line)
    return ("\n".join(kept) + "\n") if kept else ""


def unload_confirmed(dmesg_text: str, bdf: str, note: str) -> bool:
    """True when a line of this GPU has the note. The line of another GPU proves nothing about this one."""
    return re.search(rf"(?<![0-9a-f]){re.escape(bdf)}\b.*\b{re.escape(note)}\b", dmesg_text) is not None


def has_new_oops_taint(taint_before: int, taint_after: int) -> bool:
    return bool((taint_after & ~taint_before) & TAINT_DIE_BIT)


def parse_last_json(stdout: str) -> dict:
    for line in reversed(stdout.strip().splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                parsed = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(parsed, dict) and isinstance(parsed.get("passed"), bool):
                return parsed
    raise ValueError(f"No CUDA parity result in stdout:\n{stdout}")


def diff_dicts(a: dict, b: dict, prefix: str = "") -> list[dict]:
    diffs = []
    keys = sorted(set(a.keys()) | set(b.keys()))
    for k in keys:
        path = f"{prefix}.{k}" if prefix else k
        if k not in a:
            diffs.append({"field": path, "stock": None, "rust": b[k]})
        elif k not in b:
            diffs.append({"field": path, "stock": a[k], "rust": None})
        elif isinstance(a[k], dict) and isinstance(b[k], dict):
            diffs.extend(diff_dicts(a[k], b[k], path))
        elif a[k] != b[k]:
            diffs.append({"field": path, "stock": a[k], "rust": b[k]})
    return diffs


def valid_suite_uuid(value) -> bool:
    return (isinstance(value, str) and CUDA_UUID_RE.fullmatch(value) is not None
            and value != "0" * 32)


def compare_suite_results(stock: dict, rust: dict) -> list[dict]:
    diffs = diff_dicts(
        {key: value for key, value in stock.items() if key != "uuid"},
        {key: value for key, value in rust.items() if key != "uuid"},
    )
    stock_uuid, rust_uuid = stock.get("uuid"), rust.get("uuid")
    if not valid_suite_uuid(stock_uuid) or not valid_suite_uuid(rust_uuid) or stock_uuid == rust_uuid:
        diffs.append({"field": "uuid", "stock": stock_uuid, "rust": rust_uuid,
                      "reason": "expected valid, distinct GPU UUIDs"})
    return diffs


def teardown_nvidia_rs(
    bdf: str,
    modules: list[str],
    override_set: bool,
    run_cmd=sh_to_end,
    path_exists=lambda p: Path(p).exists(),
    helper_problem=lambda: dma_retention.problem(),
) -> list[str]:
    """Attempt every nvidia_rs teardown step and return any failure descriptions.

    `modules` are the modules this run loaded, in that order, `override_set` says that it wrote the driver_override.
    An nvidia_rs that this run did not load belongs to somebody else, and so does its GPU: then nothing is changed."""
    # Own copy of the teardown order, on purpose: its steps run through this tool's sudo commands and record errors
    # per step. The shared rules stay in dma_retention.unload() (last loaded first) and dma_retention.problem() (claim).
    errors: list[str] = []
    driver_link = f"/sys/bus/pci/drivers/nvidia_rs/{bdf}"
    core_is_ours = "nvidia_rs" in modules
    if not core_is_ours and (path_exists("/sys/module/nvidia_rs") or path_exists(driver_link)):
        return ["nvidia_rs is loaded, but not known to be from this run; nothing was changed"]

    def _run_step(label: str, cmd: str) -> bool:
        try:
            proc = run_cmd(cmd, check=False)
        except (subprocess.SubprocessError, OSError) as exc:
            errors.append(f"{label} raised {type(exc).__name__}: {exc}")
            return False
        if proc.returncode != 0:
            errors.append(f"{label} failed (rc={proc.returncode})")
            return False
        return True

    if core_is_ours and path_exists(driver_link):
        if _run_step(f"unbind {bdf}", f"echo {bdf} | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null") and path_exists(driver_link):
            errors.append(f"unbind {bdf} left {driver_link} present")
    override_path = f"/sys/bus/pci/devices/{bdf}/driver_override"
    if override_set:
        _run_step(f"clearing {override_path}", f"echo '' | sudo tee {override_path} >/dev/null")

    def _rmmod(module: str) -> bool:
        if not path_exists(f"/sys/module/{module}"):
            return True
        if not _run_step(f"rmmod {module}", f"sudo rmmod {module}"):
            return False
        if path_exists(f"/sys/module/{module}"):
            errors.append(f"rmmod {module} left /sys/module/{module} loaded")
            return False
        return True

    if dma_retention.unload(modules, _rmmod) and (problem := helper_problem()):  # a refusal is noted already
        errors.append(problem)
    return errors


def main() -> int:
    ap = argparse.ArgumentParser(description="Dual-GPU parity harness (one GPU on stock nvidia, one on nvidia_rs)")
    ap.add_argument("--gpu", choices=sorted(PROFILES), default="v100", help="model of the two GPUs (default: %(default)s)")
    ap.add_argument("--stock-bdf", help=f"GPU that stays on stock nvidia (v100: {STOCK_BDF})")
    ap.add_argument("--rust-bdf", help=f"GPU that nvidia_rs takes over (v100: {RUST_BDF})")
    ap.add_argument(
        "--no-rebind",
        action="store_true",
        help="Keep the nvidia_rs GPU unbound from stock nvidia after unloading nvidia_rs (zero-reboot dev mode).",
    )
    args = ap.parse_args()
    profile = PROFILES[args.gpu]
    given = args.stock_bdf is not None or args.rust_bdf is not None
    stock_bdf = normalize_bdf(profile.stock_bdf if args.stock_bdf is None else args.stock_bdf)
    rust_bdf = normalize_bdf(profile.rust_bdf if args.rust_bdf is None else args.rust_bdf)
    if stock_bdf is None or rust_bdf is None or stock_bdf == rust_bdf:
        ap.error("--stock-bdf and --rust-bdf must name two GPUs as domain:bus:device.function")
    if rust_bdf.index(":") > 4:
        ap.error("gpu_binding.py and rmapi_namespace_launcher.py take only a PCI domain of four digits: "
                 f"--rust-bdf {rust_bdf} is not possible")
    if profile.unload_note is None and not args.no_rebind:
        ap.error(f"nvidia_rs does not confirm a clean unload of a {args.gpu}: --no-rebind is required")
    if given:
        # A mistyped address must not take an unrelated GPU away from its driver.
        stock_id, rust_id = pci_device_id(stock_bdf), pci_device_id(rust_bdf)
        for bdf, device_id in ((stock_bdf, stock_id), (rust_bdf, rust_id)):
            if device_id is None:
                print(f"ABORT: there is no PCI device {bdf} on this host!")
                return 1
        if stock_id != rust_id:
            print(f"ABORT: {stock_bdf} ({stock_id}) and {rust_bdf} ({rust_id}) are not two GPUs of the same model!")
            return 1
    with stops_like_ctrl_c():
        lock = host_lock()
        if lock is None:
            print(LOCK_BUSY)
            return 1
        try:
            return run_parity(args, profile, stock_bdf, rust_bdf, lock_run(lock))
        finally:
            os.close(lock)


def run_parity(args: argparse.Namespace, profile: Profile, stock_bdf: str, rust_bdf: str, run: str) -> int:
    """`run`: the token of the lock of this host, for each gpu_binding.py that runs under it."""
    cubin = profile.cubin
    sentinel = dirty_sentinel(rust_bdf)
    # The report of the default pair is tracked in Git, another pair must not replace it.
    default_pair = args.gpu == "v100" and (stock_bdf, rust_bdf) == (STOCK_BDF, RUST_BDF)
    report_out = REPORT_OUT if default_pair else OUT_DIR / f"dual-gpu-parity-{args.gpu}.json"

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    # Keep accepting an up-to-date prebuilt suite when the header is absent.
    ptx_header = SUITE_SRC.with_name("cuda_ptx_target.h")
    inputs = (SUITE_SRC, ptx_header) if ptx_header.exists() else (SUITE_SRC,)
    if not SUITE_BIN.exists() or max(path.stat().st_mtime_ns for path in inputs) > SUITE_BIN.stat().st_mtime_ns:
        print("Compiling cuda-parity-suite...")
        SUITE_BIN.parent.mkdir(parents=True, exist_ok=True)
        sh(f"cc -O2 -Wall -Wextra -Werror {SUITE_SRC} -ldl -o {SUITE_BIN}")

    taint_before, healthy = check_health()
    if not healthy:
        print("ABORT: this host is not healthy!")
        return 1
    already_dirty = dirty_marks(rust_bdf)
    if already_dirty and not args.no_rebind:
        print(f"ABORT: {rust_bdf} had an unclean GR unload in this boot ({already_dirty[0]}); reboot before rebinding stock nvidia!")
        return 2
    for ko in (MODULE, HELPER):
        if not ko.is_file():
            print(f"ABORT: {ko} is missing, build it first!")
            return 1
    if Path("/sys/module/nvidia_rs").exists():
        print("ABORT: nvidia_rs is already loaded, or something is still unloading it!")
        return 1
    if problem := dma_retention.problem():
        print(f"ABORT: {problem}: an earlier run may have left a retained PCI claim; reboot first!")
        return 1
    if not args.no_rebind:
        refuse_override(rust_bdf)  # the restore would, after the release

    # 1. Run on stock NVIDIA driver
    print(f"=== Running parity suite on STOCK nvidia ({stock_bdf}) ===")
    t0 = time.monotonic()
    stock_proc = sh(f"timeout 45 {SUITE_BIN} {cubin} {stock_bdf}", check=False, timeout=60)
    stock_ms = round((time.monotonic() - t0) * 1000.0, 1)
    print(f"stock rc={stock_proc.returncode} ({stock_ms} ms): {stock_proc.stdout.strip()}")
    if stock_proc.returncode != 0:
        print("STDERR:", stock_proc.stderr)
        return 1
    try:
        stock_json = parse_last_json(stock_proc.stdout)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    if stock_json["passed"] is not True or not valid_suite_uuid(stock_json.get("uuid")):
        print("ERROR: stock CUDA parity suite did not report a pass with a valid GPU UUID.", file=sys.stderr)
        return 1

    # 2. Bind the other GPU to nvidia_rs and run the EXACT same binary in private mount namespace
    print(f"=== Running parity suite on RUST nvidia_rs ({rust_bdf}); Ctrl-C waits for the teardown ===", flush=True)
    dmesg_ts = last_dmesg_timestamp(sh("sudo dmesg").stdout)
    # The GPU counts as dirty from here until the kernel log confirms a clean unload. So a run that raises or
    # is killed on the way leaves the mark, also when insmod fails: that can happen after the probe.
    token = uuid.uuid4()  # unmark and the restore refuse the mark of any other run
    mark, unmark = (f"sudo python3 {ROOT}/tools/gpu_binding.py {action} {rust_bdf} --lock-held {run} --token {token}"
                    for action in ("mark", "unmark"))
    try:
        if sentinel not in already_dirty:
            sh_to_end(mark)  # fails when there is a mark
        if Path(f"/sys/bus/pci/devices/{rust_bdf}/driver").exists():
            sh_to_end(f"sudo python3 {ROOT}/tools/gpu_binding.py release {rust_bdf} --lock-held {run}")
    except BaseException:
        if not already_dirty:  # nvidia_rs was not loaded
            sh_to_end(unmark, check=False)
        raise
    strace_out = OUT_DIR / "dual-gpu-parity.strace"
    dmesg_out = OUT_DIR / "dual-gpu-parity.dmesg"
    # Only what an insmod of this run put in: the teardown must not remove a module that somebody else loaded.
    ours: list[str] = []
    override_set = False
    rust_proc = None
    rust_ms = 0.0
    cleanup_errors: list[str] = []
    try:
        with no_interrupt():  # Ctrl-C waits until `ours` says what is loaded
            dma_retention.load(MODULE, lambda ko: sh_to_end(
                f"sudo insmod {ko}" + (f" pci_target={rust_bdf} runtime_engines=1" if ko == MODULE else "")), ours)
        if not Path(f"/sys/bus/pci/devices/{rust_bdf}/driver").exists():
            with no_interrupt():
                sh_to_end(f"echo nvidia_rs | sudo tee /sys/bus/pci/devices/{rust_bdf}/driver_override >/dev/null")
                override_set = True
            sh_to_end(f"echo {rust_bdf} | sudo tee /sys/bus/pci/drivers/nvidia_rs/bind >/dev/null")

        t1 = time.monotonic()
        # To its end as well: "timeout" ends it. After Ctrl-C it could go on and use the GPU during the teardown.
        rust_proc = sh_to_end(
            f"sudo timeout -k 5 45 python3 {ROOT}/tools/rmapi_namespace_launcher.py "
            f"--gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0={rust_bdf} "
            f"--strace-out {strace_out} -- {SUITE_BIN} {cubin} {rust_bdf}",
            check=False,
        )
        rust_ms = round((time.monotonic() - t1) * 1000.0, 1)
    finally:
        # Always attempt every cleanup step even if bind or the workload raised, and record any failures.
        with no_interrupt():
            cleanup_errors = teardown_nvidia_rs(rust_bdf, ours, override_set)
            if cleanup_errors:
                print(f"ERROR: nvidia_rs teardown failed: {'; '.join(cleanup_errors)}")

    cleanup_ok = len(cleanup_errors) == 0
    dmesg_text = filter_dmesg_since(sh("sudo dmesg").stdout, dmesg_ts, rust_bdf)
    dmesg_out.write_text(dmesg_text)

    clean_unload = unload_confirmed(dmesg_text, rust_bdf, profile.unload_note) if profile.unload_note else None
    # A command that timed out is a stop signal (AGENTS.md), whatever the driver logged.
    timed_out = rust_proc.returncode in TIMED_OUT
    # Without --no-rebind the restore takes the mark away.
    if args.no_rebind and clean_unload and cleanup_ok and not timed_out and not already_dirty:
        sh_to_end(unmark)
    post_base_out = "skipped (--no-rebind)"
    healthy_before_baseline = True
    if args.no_rebind:
        if not clean_unload:
            print(f"NOTE: clean GR unload marker not seen (marked {sentinel}); keeping {rust_bdf} unbound from stock nvidia.")
    else:
        if not clean_unload or not cleanup_ok or timed_out:
            if not clean_unload:
                print(f"UNSAFE TO REBIND STOCK NVIDIA: clean GR unload ({profile.unload_note}) NOT observed!")
            if not cleanup_ok:
                print("UNSAFE TO REBIND STOCK NVIDIA: teardown failed!")
            if timed_out:
                print(f"UNSAFE TO REBIND STOCK NVIDIA: the suite timed out on nvidia_rs (rc={rust_proc.returncode}). Stop all GPU work!")
            print(f"Marked {sentinel}; reboot before rebinding stock nvidia. See {dmesg_out}")
            return 2
        sh_to_end(f"sudo python3 {ROOT}/tools/gpu_binding.py restore {rust_bdf} --lock-held {run} --after-teardown {token}")
        healthy_before_baseline = check_health()[1]
        post_base_out = "skipped (this host is not healthy)"
        if healthy_before_baseline:
            post_base_out = sh(f"timeout 20 {ROOT}/target/hardware-hello/native-hello {cubin} {rust_bdf} 317866785").stdout.strip()
    taint_after, healthy_after = check_health()
    healthy_after = healthy_after and healthy_before_baseline
    no_new_oops = taint_after is not None and not has_new_oops_taint(taint_before, taint_after)

    print(f"rust  rc={rust_proc.returncode} ({rust_ms} ms)")
    if rust_proc.stderr.strip():
        print("RUST STDERR:", rust_proc.stderr.strip())
    try:
        rust_json = parse_last_json(rust_proc.stdout)
    except ValueError:
        rust_json = {"passed": False, "raw": rust_proc.stdout[-500:]}
    diffs = compare_suite_results(stock_json, rust_json)

    report = {
        "passed": (
            stock_proc.returncode == 0
            and rust_proc.returncode == 0
            and rust_json.get("passed") is True
            and len(diffs) == 0
            and clean_unload is not False
            and cleanup_ok
            and healthy_after
            and no_new_oops
        ),
        "stock_bdf": stock_bdf,
        "rust_bdf": rust_bdf,
        "no_rebind": args.no_rebind,
        "stock_ms": stock_ms,
        "rust_ms": rust_ms,
        "clean_unload": clean_unload,
        "cleanup_ok": cleanup_ok,
        "cleanup_errors": cleanup_errors,
        "taint_before": taint_before,
        "taint_after": taint_after,
        "no_new_oops": no_new_oops,
        "healthy_after": healthy_after,
        "post_run_baseline": post_base_out,
        "stock_result": stock_json,
        "rust_result": rust_json,
        "diffs": diffs,
    }
    report_out.parent.mkdir(parents=True, exist_ok=True)
    report_out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"passed": report["passed"], "stock_ms": stock_ms, "rust_ms": rust_ms, "diff_count": len(diffs), "diffs": diffs}, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
