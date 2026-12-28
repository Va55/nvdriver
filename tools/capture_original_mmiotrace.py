#!/usr/bin/env python3
"""Record every BAR access the original driver makes to one GPU.

Original-driver observation only. The kernel's mmiotrace tracer records MMIO
on mappings created while it is active, so this script enables the tracer,
rebinds one idle GPU to the original `nvidia` driver so that its registers are
mapped again, runs the native CUDA workload on that GPU, and stops the tracer.
The replacement driver is never loaded.

System-wide effect: while mmiotrace is active the kernel takes every CPU but
one offline, and brings them back when the tracer is turned off. The traced
accesses are slow. Nothing else should be running on the machine.

Requires sudo and --confirm repeating the PCI function.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
TRACING = Path("/sys/kernel/tracing")
ORIGINAL = Path("/sys/bus/pci/drivers/nvidia")
BDF_RE = re.compile(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]")
LABEL_RE = re.compile(r"[A-Za-z0-9_-]+")


def write(path, text):
    with open(path, "w") as handle:
        handle.write(text)


def driver(device):
    link = device / "driver"
    return link.resolve().name if link.exists() else None


def online_cpus():
    try:
        return Path("/sys/devices/system/cpu/online").read_text(encoding="utf-8").strip()
    except OSError:
        return None


def _normalize_smi_bdf(bus_id):
    cleaned = bus_id.strip().lower()
    if len(cleaned) == 16 and cleaned.startswith("0000") and cleaned[8] == ":":
        cleaned = cleaned[4:]
    return cleaned


def _parse_smi_index(stdout, bdf):
    target = bdf.lower()
    for row in stdout.splitlines():
        parts = [field.strip() for field in row.split(",")]
        if len(parts) < 3:
            continue
        index_s, bus, used_s = parts[0], parts[1], parts[2]
        if _normalize_smi_bdf(bus) != target:
            continue
        try:
            index = int(index_s)
        except ValueError as error:
            raise SystemExit(f"unexpected nvidia-smi index for {bdf}: {index_s!r}") from error
        try:
            used = int(used_s)
        except ValueError as error:
            raise SystemExit(f"unexpected nvidia-smi memory.used for {bdf}: {used_s!r}") from error
        return index, used
    raise SystemExit(f"nvidia-smi does not list {bdf}")


def _run_smi(args):
    try:
        result = subprocess.run(
            ["nvidia-smi", *args],
            check=False,
            capture_output=True,
            text=True,
            timeout=120,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"nvidia-smi failed: {error}") from error
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise SystemExit(f"nvidia-smi exited {result.returncode}: {detail}")
    return result.stdout


def smi_index(bdf):
    stdout = _run_smi([
        "--query-gpu=index,pci.bus_id,memory.used",
        "--format=csv,noheader,nounits",
    ])
    return _parse_smi_index(stdout, bdf)


def mark(text):
    write(TRACING / "trace_marker", text + "\n")


def _parse_workload_verified_words(stdout):
    try:
        payload = json.loads(stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(payload, dict):
        return None
    return payload.get("verified_words")


def build_parser():
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawTextHelpFormatter,
    )
    parser.add_argument("--pci", required=True)
    parser.add_argument("--confirm", required=True)
    parser.add_argument("--label", required=True)
    parser.add_argument("--buffer-mib", type=int, default=1024)
    return parser


def main(argv=None):
    parser = build_parser()
    arguments = parser.parse_args(argv)
    if not BDF_RE.fullmatch(arguments.pci):
        parser.error("a lowercase domain:bus:device.function is required")
    if arguments.confirm != arguments.pci:
        parser.error("--confirm must repeat --pci")
    if not LABEL_RE.fullmatch(arguments.label):
        parser.error("label must contain only letters, digits, underscores or hyphens")
    if arguments.buffer_mib <= 0:
        parser.error("--buffer-mib must be positive")
    if os.geteuid() != 0:
        raise SystemExit("run with sudo")
    if Path("/sys/module/nvidia_rs").exists():
        raise SystemExit("nvidia_rs is loaded; this capture is for the original driver only")

    bdf = arguments.pci
    device = Path("/sys/bus/pci/devices") / bdf
    if not device.exists():
        raise SystemExit(f"PCI device {bdf} does not exist under /sys/bus/pci/devices")
    bound = driver(device)
    if bound != "nvidia":
        raise SystemExit(f"{bdf} is bound to {bound}, not the original driver")

    workload = ROOT / "target/hardware-hello"
    hello_bin = workload / "native-hello"
    hello_cubin = workload / "native_hello.sm70.cubin"
    for artifact in (hello_bin, hello_cubin):
        if not artifact.is_file():
            raise SystemExit(f"missing workload artifact: {artifact}")

    index, used = smi_index(bdf)
    busy = _run_smi(["--query-compute-apps=pid", "--format=csv,noheader"]).strip()
    if used != 0 or busy:
        raise SystemExit("a GPU is in use; refusing to offline CPUs under running work")
    uuid = _run_smi(["-i", str(index), "--query-gpu=uuid", "--format=csv,noheader"]).strip()
    try:
        original_version = Path("/proc/driver/nvidia/version").read_text(encoding="utf-8")
    except OSError as error:
        raise SystemExit(f"failed to read /proc/driver/nvidia/version: {error}") from error

    out = ROOT / "reports" / f"original-mmiotrace-{arguments.label}"
    out.mkdir(parents=True, exist_ok=True)
    trace_path = out / "mmiotrace.txt"

    report = {
        "label": arguments.label,
        "pci": bdf,
        "gpu_uuid": uuid,
        "kernel": os.uname().release,
        "evidence_category": "original-driver observation",
        "original_version": original_version,
        "cpus_online_before": online_cpus(),
        "steps": [],
    }
    stop = threading.Event()
    copied = [0]
    drain_error = [None]

    def drain():
        try:
            with open(TRACING / "trace_pipe", "rb", buffering=0) as pipe, open(trace_path, "wb") as sink:
                os.set_blocking(pipe.fileno(), False)
                while True:
                    try:
                        chunk = pipe.read(1 << 20)
                    except BlockingIOError:
                        chunk = None
                    if chunk:
                        sink.write(chunk)
                        copied[0] += len(chunk)
                    elif stop.is_set():
                        break
                    else:
                        time.sleep(0.05)
        except OSError as error:
            drain_error[0] = str(error)

    failure = None
    reader = None
    tracing = False
    try:
        write(TRACING / "buffer_size_kb", str(arguments.buffer_mib * 1024))
        write(TRACING / "current_tracer", "mmiotrace")
        tracing = True
        report["cpus_online_during"] = online_cpus()
        reader = threading.Thread(target=drain, daemon=True)
        reader.start()
        mark(f"nv_rs unbind {bdf}")
        write(ORIGINAL / "unbind", bdf)
        mark(f"nv_rs bind {bdf}")
        write(ORIGINAL / "bind", bdf)
        if driver(device) != "nvidia":
            raise RuntimeError("the GPU did not rebind to the original driver")
        mark("nv_rs workload start")
        started = time.monotonic()
        result = subprocess.run(
            [str(hello_bin), str(hello_cubin), bdf, str(0x12F04321)],
            check=False,
            capture_output=True,
            text=True,
            timeout=3600,
        )
        mark("nv_rs workload end")
        report["workload"] = {
            "exit_code": result.returncode,
            "seconds": round(time.monotonic() - started, 1),
            "stdout": result.stdout[-4000:],
            "stderr": result.stderr[-4000:],
        }
        if result.returncode != 0 or _parse_workload_verified_words(result.stdout) != 64:
            raise RuntimeError("the native workload failed under tracing")
        # Let the driver finish its last-close teardown before the tracer stops.
        time.sleep(5)
        mark("nv_rs capture end")
    except Exception as error:  # the tracer must still be turned off
        failure = str(error)
    finally:
        if tracing:
            time.sleep(1)
            stop.set()
            if reader:
                reader.join(timeout=120)
            try:
                write(TRACING / "current_tracer", "nop")
            except OSError as error:
                teardown_msg = f"failed to reset current_tracer to nop: {error}"
                failure = f"{failure}; {teardown_msg}" if failure else teardown_msg
    if drain_error[0]:
        drain_msg = f"trace_pipe drain failed: {drain_error[0]}"
        failure = f"{failure}; {drain_msg}" if failure else drain_msg

    report["cpus_online_after"] = online_cpus()
    report["driver_final"] = driver(device)
    report["trace_bytes"] = copied[0]
    if trace_path.exists():
        digest = hashlib.sha256()
        lines = maps = 0
        with trace_path.open("rb") as handle:
            for line in handle:
                digest.update(line)
                lines += 1
                maps += line.startswith(b"MAP ")
        report.update(trace_sha256=digest.hexdigest(), trace_lines=lines, map_records=maps)
    report["error"] = failure
    report["passed"] = (
        failure is None
        and report["driver_final"] == "nvidia"
        and report["cpus_online_after"] == report["cpus_online_before"]
        and report.get("map_records", 0) > 0
    )
    (out / "capture.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({
        key: report.get(key) for key in (
            "passed", "error", "trace_lines", "map_records", "trace_bytes",
            "cpus_online_during", "cpus_online_after", "driver_final",
        )
    }, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
