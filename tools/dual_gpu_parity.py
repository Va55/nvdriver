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
  - Health check (tainted + NO_D_STATE) before starting
  - Only the --rust-bdf GPU is ever unbound/bound to nvidia_rs
  - Fail-closed clean-unload gate (a V100 requires 4752001a 00000000 before rebinding stock nvidia,
    a P100 is never rebound: nvidia_rs logs no such confirmation for it)
  - Optional --no-rebind mode keeps that GPU dedicated to nvidia_rs across iterations
    so stock nvidia.ko never re-opens it (avoiding nv_open_q rebind crashes)
"""
from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import NamedTuple

if __package__:
    from .gpu_binding import (HOST_LOCK, STOP_SIGNALS, blocked_nvidia_task, dirty_marks, dirty_sentinel,
                              no_interrupt, normalize_bdf)
else:
    from gpu_binding import (HOST_LOCK, STOP_SIGNALS, blocked_nvidia_task, dirty_marks, dirty_sentinel,
                             no_interrupt, normalize_bdf)

ROOT = Path(__file__).resolve().parents[1]
SUITE_SRC = ROOT / "tools/cuda_parity_suite.c"
SUITE_BIN = ROOT / "target/hardware-hello/cuda-parity-suite"
CUBIN = ROOT / "target/hardware-hello/native_hello.sm70.cubin"
STOCK_BDF = "0000:1a:00.0"
RUST_BDF = "0000:b3:00.0"
REPORT_OUT = ROOT / "reports/dual-gpu-parity.json"
OUT_DIR = ROOT / "target/stage8b"
MODULE = ROOT / "kernel-open/nvidia_rs.ko"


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


def host_lock() -> subprocess.Popen:
    """Start a root process that says "locked" once it has HOST_LOCK, and holds it until its stdin is closed.

    The file is only for root, so that no other user can hold it. Ctrl-C must not end the lock before the teardown.
    Each command of sh_to_end() inherits our end of that stdin: killing this tool does not free the lock meanwhile."""
    holder = subprocess.Popen(
        ["sudo", "sh", "-c", 'trap "" INT TERM HUP; umask 077; exec flock -n "$0" sh -c "echo locked; cat"', str(HOST_LOCK)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    os.set_inheritable(holder.stdin.fileno(), True)
    return holder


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


def check_health() -> tuple[int, bool]:
    taint = int(Path("/proc/sys/kernel/tainted").read_text().strip())
    return taint, blocked_nvidia_task() is None


CUDA_UUID_RE = re.compile(r"[0-9a-f]{32}")
DMESG_TS_RE = re.compile(r"^\[\s*([0-9]+\.[0-9]+)\]")
TAINT_DIE_BIT = 1 << 7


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
    insmod_done: bool,
    run_cmd=sh_to_end,
    path_exists=lambda p: Path(p).exists(),
) -> list[str]:
    """Attempt every nvidia_rs teardown step and return any failure descriptions."""
    errors: list[str] = []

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

    driver_link = f"/sys/bus/pci/drivers/nvidia_rs/{bdf}"
    if path_exists(driver_link):
        if _run_step(f"unbind {bdf}", f"echo {bdf} | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null") and path_exists(driver_link):
            errors.append(f"unbind {bdf} left {driver_link} present")
    override_path = f"/sys/bus/pci/devices/{bdf}/driver_override"
    if path_exists(override_path):
        _run_step(f"clearing {override_path}", f"echo '' | sudo tee {override_path} >/dev/null")
    if insmod_done and path_exists("/sys/module/nvidia_rs"):
        if _run_step("rmmod nvidia_rs", "sudo rmmod nvidia_rs") and path_exists("/sys/module/nvidia_rs"):
            errors.append("rmmod nvidia_rs left /sys/module/nvidia_rs loaded")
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
    for stop in STOP_SIGNALS:
        # SIGTERM and a closed terminal end the run like Ctrl-C does, with the teardown. nohup stays in force.
        if signal.getsignal(stop) == signal.SIG_DFL:
            signal.signal(stop, signal.default_int_handler)
    with host_lock() as lock:
        if lock.stdout.readline() != "locked\n":
            print(f"ABORT: cannot lock {HOST_LOCK}: another dual_gpu_parity.py or dev_reload.sh is running, "
                  "or sudo or flock failed!")
            return 1
        return run_parity(args, profile, stock_bdf, rust_bdf)


def run_parity(args: argparse.Namespace, profile: Profile, stock_bdf: str, rust_bdf: str) -> int:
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
        print("ABORT: D-state nvidia/nv_open_q task detected!")
        return 1
    already_dirty = dirty_marks(rust_bdf)
    if already_dirty and not args.no_rebind:
        print(f"ABORT: {rust_bdf} had an unclean GR unload in this boot ({already_dirty[0]}); reboot before rebinding stock nvidia!")
        return 2
    if not MODULE.exists():
        print(f"ABORT: {MODULE} is missing, build it first!")
        return 1
    if Path("/sys/module/nvidia_rs").exists():
        print("ABORT: nvidia_rs is already loaded, or something is still unloading it!")
        return 1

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
    try:
        if sentinel not in already_dirty:
            sh_to_end(f"sudo touch {sentinel}")
        if Path(f"/sys/bus/pci/devices/{rust_bdf}/driver").exists():
            sh_to_end(f"sudo python3 {ROOT}/tools/gpu_binding.py release {rust_bdf} --lock-held")
    except BaseException:
        if not already_dirty:  # nvidia_rs was not loaded
            sh_to_end(f"sudo rm -f {sentinel}", check=False)
        raise
    strace_out = OUT_DIR / "dual-gpu-parity.strace"
    dmesg_out = OUT_DIR / "dual-gpu-parity.dmesg"
    # Known before insmod, because that can load the module and still fail or be interrupted. The teardown
    # must not remove a module that was there before.
    module_is_ours = not Path("/sys/module/nvidia_rs").exists()
    rust_proc = None
    rust_ms = 0.0
    cleanup_errors: list[str] = []
    try:
        sh_to_end(f"sudo insmod {MODULE} pci_target={rust_bdf} runtime_engines=1")
        if not Path(f"/sys/bus/pci/devices/{rust_bdf}/driver").exists():
            sh_to_end(f"echo nvidia_rs | sudo tee /sys/bus/pci/devices/{rust_bdf}/driver_override >/dev/null")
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
            cleanup_errors = teardown_nvidia_rs(rust_bdf, module_is_ours)
            if cleanup_errors:
                print(f"ERROR: nvidia_rs teardown failed: {'; '.join(cleanup_errors)}")

    cleanup_ok = len(cleanup_errors) == 0
    dmesg_text = filter_dmesg_since(sh("sudo dmesg").stdout, dmesg_ts, rust_bdf)
    dmesg_out.write_text(dmesg_text)

    clean_unload = unload_confirmed(dmesg_text, rust_bdf, profile.unload_note) if profile.unload_note else None
    if clean_unload and cleanup_ok and not already_dirty:
        sh_to_end(f"sudo rm {sentinel}")
    post_base_out = "skipped (--no-rebind)"
    if args.no_rebind:
        if not clean_unload:
            print(f"NOTE: clean GR unload marker not seen (marked {sentinel}); keeping {rust_bdf} unbound from stock nvidia.")
    else:
        if not clean_unload or not cleanup_ok:
            if not clean_unload:
                print(f"UNSAFE TO REBIND STOCK NVIDIA: clean GR unload ({profile.unload_note}) NOT observed!")
            if not cleanup_ok:
                print("UNSAFE TO REBIND STOCK NVIDIA: teardown failed!")
            print(f"Marked {sentinel}; reboot before rebinding stock nvidia. See {dmesg_out}")
            return 2
        sh_to_end(f"sudo python3 {ROOT}/tools/gpu_binding.py restore {rust_bdf} --lock-held")
        post_base_out = sh(f"timeout 20 {ROOT}/target/hardware-hello/native-hello {cubin} {rust_bdf} 317866785").stdout.strip()
    taint_after, healthy_after = check_health()
    no_new_oops = not has_new_oops_taint(taint_before, taint_after)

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
