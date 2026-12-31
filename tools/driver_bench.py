#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Compare driver-facing CUDA latencies on one GPU with identical userspace.

Run once per driver on the same quiet Linux machine or GPU guest, then
compare the two JSON files. The driver must already be installed and running.
"""

import argparse
from collections import Counter
from contextlib import ExitStack, contextmanager
from datetime import datetime, timezone
from decimal import Decimal
from fractions import Fraction
import json
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time

from compare_performance_evidence import number
import cuda_driver_bench as cuda
import driver_bench_llm as llm
import driver_bench_share as share
from evidence_json import loads
from install_preflight import secure_boot

MODULES = ("nvidia", "nvidia_rs")
MODULE_ROOT = Path("/sys/module")
MODULE_TOOLS = ("rmmod", "modprobe", "modinfo", "objcopy")
DECOMPRESSORS = {".zst": "zstd", ".xz": "xz", ".gz": "gzip"}
SCRIPT = Path(__file__).resolve()
SCHEMA = 1
TOOL_VERSION = "3"
DEFAULT_MIN_EFFECT = 5
MODULE_RELOAD_TIMEOUT = 10
LLM_LOAD_CACHE_NOTE = (
    "LLM load times are shown but not ranked. The tool reads the model once before the timed "
    "load, but the page cache state during that load is unknown."
)
PCI_DEVICES = Path("/sys/bus/pci/devices")
STOP_CODES = {"timeout", "interrupted", "kernel_health", "blocked_driver_task",
              "health_check_failed", "cuda_drain_failed"}
GPU_INFORMATION = Path("/proc/driver/nvidia/gpus")
COLD_METRICS = {"init_us", "init_first_context_us", "smi_wall_us", "vulkan_wall_us"}
HMM_SIZES = {f"hmm_{size}_mib": size for size in (1, 16, 64, 256)}

# Each CUDA case has a worker, an argument and a list of result names. An
# allocation tier prefixes the worker's results to retain its requested size.
CASES = {
    "cold": (cuda.cold_context, None, ("init_us", "init_first_context_us")),
    "context": (cuda.context_cycles, None, (
        "warm_context_create_us", "warm_context_destroy_us", "warm_context_cycle_us")),
    "multi_context": (cuda.concurrent_contexts, None, ("context_2_create_us", "context_3_create_us")),
    **{
        f"vram_{size}_mib": (cuda.allocation, size * cuda.MIB,
                             ("alloc_us", "first_touch_us", "alloc_and_touch_us", "free_us"))
        for size in (64, 1024, 3072)
    },
    "after_free": (cuda.context_after_free, None, ("context_after_free_us",)),
    "idle_alloc": (cuda.contention, False, ("small_alloc_idle_us",)),
    "contended_alloc": (cuda.contention, True, ("small_alloc_contended_us",)),
    "pinned": (cuda.transfer, "pinned", ("pinned_h2d_gbps", "pinned_d2h_gbps")),
    "pageable": (cuda.transfer, "pageable", ("pageable_h2d_gbps", "pageable_d2h_gbps")),
    "d2d": (cuda.transfer, "d2d", ("d2d_gbps",)),
    "register": (cuda.host_register, None, ("host_register_us",)),
    "mapped_host": (cuda.mapped_host, None, (
        "mapped_host_get_pointer_us", "mapped_host_gpu_read_gbps", "mapped_host_gpu_write_gbps")),
    "bar1": (cuda.bar1, None, ("bar1_cpu_read_gbps", "bar1_cpu_write_gbps")),
    "managed": (cuda.managed, None, ("managed_gpu_first_touch_pages_per_s", "managed_cpu_readback_us")),
    "managed_untouched": (cuda.managed_untouched, 64 * cuda.MIB,
                          ("managed_untouched_alloc_us", "managed_untouched_free_us")),
    **{case: (cuda.hmm, size * cuda.MIB, ("first_touch_us", "retouch_us", "after_cpu_write_us"))
       for case, size in HMM_SIZES.items()},
    "event": (cuda.event_sync, None, ("empty_stream_event_sync_us",)),
    "launch": (cuda.empty_launch, None, ("empty_kernel_submit_us", "empty_kernel_launch_and_sync_us")),
}
TOOLS = {"smi": ("nvidia-smi", "-q"), "vulkan": ("vulkaninfo", "--summary")}
MODULE_METRICS = ("module_unload_us", "module_load_us")
GROUPS = {
    "Startup": ("cold", "module"),
    "Contexts": ("context", "multi_context", "after_free"),
    "VRAM alloc": tuple(case for case in CASES if case.startswith("vram_")),
    "Contention": ("idle_alloc", "contended_alloc"),
    "Transfers": ("pinned", "pageable", "d2d", "register"),
    "Mapped/BAR1": ("mapped_host", "bar1"),
    "Managed memory": ("managed", "managed_untouched"),
    "Pageable memory (HMM)": tuple(HMM_SIZES),
    "Sync/launch": ("event", "launch"),
    "Tools": tuple(TOOLS),
    "LLM": ("llm_cuda", "llm_vulkan"),
}


TEST_HELP = {
    "cold": "CUDA initialization and first context creation in a fresh process",
    "context": "create and destroy a CUDA context after initialization",
    "multi_context": "create a second and third context while earlier ones are open",
    "vram_64_mib": "allocate, first-write and free up to 64 MiB of GPU memory",
    "vram_1024_mib": "allocate, first-write and free up to 1 GiB of GPU memory",
    "vram_3072_mib": "allocate, first-write and free up to 3 GiB of GPU memory",
    "after_free": "create a new CUDA context after releasing a large allocation",
    "idle_alloc": "allocate a small GPU buffer with no background allocation load",
    "contended_alloc": "allocate a small GPU buffer while another process allocates and frees memory",
    "pinned": "copy bandwidth to and from page-locked host memory",
    "pageable": "copy bandwidth to and from ordinary host memory",
    "d2d": "copy bandwidth between buffers on one GPU",
    "register": "register an existing CPU buffer as page-locked CUDA memory",
    "mapped_host": "map host memory and measure how fast the GPU reads and writes it",
    "bar1": "CPU read and write bandwidth through a GPU memory mapping (BAR1)",
    "managed": "first GPU touch of managed memory pages and CPU readback latency",
    "managed_untouched": "allocate and free 64 MiB of managed memory without touching it",
    **{case: f"GPU first touch, repeat and access after CPU writes to {size} MiB of pageable memory "
             f"(opt-in with --only {case})" for case, size in HMM_SIZES.items()},
    "event": "record and wait for an event on an empty stream",
    "launch": "submit an empty GPU kernel and measure completion latency",
    "smi": "run nvidia-smi -q and measure how long it takes, if installed",
    "vulkan": "run vulkaninfo --summary and measure how long it takes, if installed",
    "llm": ("llama.cpp prompt and generation speed, model loading and greedy-output digest "
            f"(opt-in with --llm, {llm.OPT_IN_COST})"),
    "module": "unload and reload the active module (requires explicit root opt-in)",
}

LLM_NOT_SELECTED = f"not selected (opt-in: add --llm; {llm.OPT_IN_COST})"
MODULE_SCOPE = ("Reload can bind every matching GPU, including previously unbound devices. "
                "--pci-bdf only labels this test. Exclude GPUs that must stay unbound before proceeding.")
LLM_WITH_MODULE_CYCLE = ("not run with --module-cycle, which needs root. "
                         "Run the LLM test separately as a normal user")
MODULE_CYCLE_ONLY = ("not run with --module-cycle, which runs the module test alone "
                     "with the GPU unbound. Run the other tests in a separate invocation")
AGENT_HELP = ("Running this as an AI agent? Read `driver_bench.py --list --json` and ask the user\n"
              "about every opt-in or driver-unloading test before enabling it. Never pass --yes\n"
              "without their consent.")


def test_list():
    return "\n".join(f"  {name:<18} {description}" for name, description in TEST_HELP.items())


def llm_case(case):
    return case in ("llm_cuda", "llm_vulkan")


def test_catalogue():
    groups = {"llm" if llm_case(case) else case: title
              for title, cases in GROUPS.items() for case in cases}
    questions = {
        **{case: f"Time GPU access to {size} MiB of fresh pageable memory? This can be slow on HMM."
           for case, size in HMM_SIZES.items()},
        "llm": "The LLM test downloads about 2 GB once and adds several minutes. Include it?",
        "module": (f"This unloads and reloads the GPU driver once, with all its GPUs unbound first. {MODULE_SCOPE} "
                   "Have you excluded those GPUs, saved the PCI bindings, module name, srcversion, build ID "
                   "and parameters privately and approved the cycle?"),
    }
    extra_opt_ins = {
        "llm": [
            {"flag": "--allow-source-build",
             "ask_user": "If the downloaded CUDA binary does not support this GPU, compile the pinned "
                         "llama.cpp source here (needs nvcc and CMake, adds several minutes). Allow it?"},
            {"flag": "--llama-bin DIR",
             "ask_user": "Run llama-bench and llama-completion from a local build you name instead of the "
                         "pinned download? Only do this for a build you trust."},
        ],
    }
    return [
        {
            "name": name, "group": groups[name], "description": description,
            "default": "opt-in" if name in questions else "on",
            "needs_root": name == "module", "unloads_driver": name == "module",
            "downloads_bytes": llm.DEFAULT_DOWNLOAD_BYTES if name == "llm" else 0,
            "typical_seconds": 300 if name == "llm" else 10 if name == "module" else 5,
            "ask_user": questions.get(name, ""),
            "extra_opt_ins": extra_opt_ins.get(name, []),
        }
        for name, description in TEST_HELP.items()
    ]


def selection_reason(args, case):
    group = "llm" if llm_case(case) else case
    if group in args.skip:
        return "disabled by --skip"
    only = getattr(args, "only", ())
    if only and group not in only:
        return "not selected by --only"
    if group == "llm" and group not in only and not getattr(args, "llm", False):
        return LLM_NOT_SELECTED
    if group == "llm" and getattr(args, "module_cycle", False):
        return LLM_WITH_MODULE_CYCLE
    if case == "module" and not args.module_cycle:
        return "requires --module-cycle --yes as root"
    if case != "module" and getattr(args, "module_cycle", False):
        return MODULE_CYCLE_ONLY
    return None


def metric_names(case):
    if case in TOOLS:
        return (f"{case}_wall_us",)
    if case == "module":
        return MODULE_METRICS
    if llm_case(case):
        return tuple(f"{case}_{name}" for name in llm.METRICS
                     if case == "llm_cuda" or name != "cuda_model_mib")
    names = CASES[case][2]
    if case.startswith("vram_") or case in HMM_SIZES:
        return tuple(f"{case}_{name}" for name in names)
    return names


def metric_units(name):
    if name.endswith("_tps"):
        return "tokens/s", "higher"
    if name.endswith("_load_ms"):
        return "ms", "lower"
    if name.endswith("_model_mib"):
        return "MiB", "lower"
    if name.endswith("_gbps"):
        return "GB/s", "higher"
    if name.endswith("_pages_per_s"):
        return "pages/s", "higher"
    return "us", "lower"


def order_statistics(ordered):
    """Return both middle samples (identical for odd counts) and the nearest-rank p95."""
    n = len(ordered)
    rank = (95 * n + 99) // 100
    return ordered[(n - 1) // 2], ordered[n // 2], ordered[rank - 1]


def stats(values):
    if not values:
        return None
    ordered = sorted(number(value, "sample") for value in values)
    low, high, p95 = order_statistics(ordered)
    # Halving before adding also keeps the midpoint representable.
    center = low + (high - low) / 2
    return {"median": center, "p95": p95, "min": ordered[0], "max": ordered[-1]}


def error(code, operation, source="probe"):
    return {"source": source, "code": code, "operation": operation}


def read_optional(path):
    try:
        return path.read_text().strip()
    except OSError:
        return None


def loaded_module():
    modules = read_optional(Path("/proc/modules")) or ""
    loaded = {line.split()[0] for line in modules.splitlines() if line}
    supported = loaded.intersection(MODULES)
    return supported.pop() if len(supported) == 1 else None


def driver_identity():
    module = loaded_module()
    version_text = read_optional(Path("/proc/driver/nvidia/version")) or ""
    # Export just the version, without build-host or compiler lines.
    match = re.search(r"Kernel Module(?: for [\w-]+)?\s+(\d+\.\d+(?:\.\d+){0,2})\b",
                      version_text, re.IGNORECASE)
    return {"module": module, "nvrm_version": match[1] if match else None,
            "module_version": read_optional(MODULE_ROOT / module / "version") if module else None,
            "kernel": os.uname().release, "device_name": None, "cuda_driver_api": None}


def hmm_migration(module):
    # Record the configured policy, not a claim about where pages actually reside.
    if module == "nvidia_rs":
        parameter = "nvidia_rs/parameters/uvm_hmm_migration"
    elif module == "nvidia":
        parameter = "nvidia_uvm/parameters/uvm_disable_sam_migration"
    else:
        return "unknown"
    value = read_optional(MODULE_ROOT / parameter)
    if value not in ("Y", "N", "1", "0"):
        return "unknown"
    enabled = (value in ("Y", "1")) == (module == "nvidia_rs")
    return "enabled" if enabled else "disabled"


def bounded(command, timeout, *, stdout=None, stderr=None, env=None):
    """Kill the entire worker group at its deadline, with no unbounded reap."""
    proc = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=stdout or subprocess.DEVNULL,
                            stderr=stderr or subprocess.DEVNULL, env=env, start_new_session=True)
    exited = False
    try:
        status = proc.wait(timeout=timeout)
        exited = True
        return status
    finally:
        if not exited or status != 0:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            # A kernel task in uninterruptible sleep may survive SIGKILL.
            try:
                proc.wait(timeout=0.2)
            except subprocess.TimeoutExpired:
                pass


def command_output(command, timeout):
    with tempfile.TemporaryFile() as output:
        try:
            if bounded(command, timeout, stdout=output) == 0:
                output.seek(0)
                return output.read().decode("utf-8", "replace").strip()
        except (OSError, subprocess.TimeoutExpired):
            pass
    return None


def persistenced_running():
    processes = command_output(["ps", "-eo", "comm=,args="], 5)
    if processes is None:
        return None
    for line in processes.splitlines():
        fields = line.split(maxsplit=2)
        if len(fields) >= 2 and fields[0] == "nvidia-persiste":
            if Path(fields[1]).name == "nvidia-persistenced":
                return True
    return False


def persistence_mode(pci_bdf, *, query):
    if pci_bdf and not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", pci_bdf):
        return "unknown"
    if query and shutil.which("nvidia-smi"):
        command = ["nvidia-smi", "--query-gpu=persistence_mode", "--format=csv,noheader"]
        if pci_bdf:
            command += ["-i", pci_bdf]
        mode = (command_output(command, 5) or "").lower()
        if mode in ("enabled", "disabled"):
            return mode
    paths = ([GPU_INFORMATION / pci_bdf / "information"] if pci_bdf
             else list(GPU_INFORMATION.glob("*/information")))
    if len(paths) == 1:
        info = read_optional(paths[0]) or ""
        match = re.search(r"^Persistence Mode\s*:[ \t]*(enabled|disabled)\s*$", info,
                          re.IGNORECASE | re.MULTILINE)
        if match:
            return match[1].lower()
    return "unknown"


def software_metadata():
    release = (read_optional(Path("/etc/os-release")) or
               read_optional(Path("/usr/lib/os-release")) or "")
    distro = {}
    for line in release.splitlines():
        key, _, value = line.partition("=")
        if key in ("NAME", "VERSION_ID"):
            try:
                parts = shlex.split(value)
            except ValueError:
                continue
            if len(parts) == 1:
                distro["distro" if key == "NAME" else "distro_version"] = parts[0]
    commit = command_output(["git", "-C", str(SCRIPT.parent), "rev-parse", "HEAD"], 5)
    return {"version": TOOL_VERSION, "git_commit": commit,
            "date": datetime.now(timezone.utc).strftime("%Y%m%d")}, distro


def pci_ids(bdf):
    if not bdf:
        return {}
    path = PCI_DEVICES / bdf
    ids = [read_optional(path / key) or "" for key in ("vendor", "device")]
    if all(re.fullmatch(r"0x[0-9a-fA-F]{4}", value) for value in ids):
        return {"pci_device_id": ":".join(value[2:].lower() for value in ids)}
    return {}


def health_problem():
    taint = read_optional(Path("/proc/sys/kernel/tainted"))
    if not taint or not taint.isdecimal() or int(taint) & 128:
        return error("kernel_health", "kernel taint check")
    with tempfile.TemporaryFile() as output:
        rc = bounded(["ps", "-eLo", "stat=,wchan:40=,comm="], 5, stdout=output)
        if rc:
            return error(rc, "ps kernel task check", "exit")
        output.seek(0)
        for line in output:
            fields = line.split()
            if len(fields) != 3:
                continue
            state, wait_channel, command = fields
            # On old trees idle nvidia_rs_rtN threads can park in D state.
            if (state.startswith(b"D") and not (re.fullmatch(rb"nvidia_rs_rt\d+", command)
                             and wait_channel == b"nv_rs_runtime_park_wait")
                    and re.search(rb"nv_open_q|nvidia|nv_queue|rmmod|insmod", command)):
                return error("blocked_driver_task", "kernel task check")
    return None


def check_health():
    try:
        return health_problem()
    except (OSError, subprocess.TimeoutExpired):
        return error("health_check_failed", "kernel task check")


def cuda_setup_failed(problem):
    return problem["source"] == "cuda" and problem["operation"] in (
        "cuInit", "cuDeviceGet", "cuDeviceGetByPCIBusId")



class StopWorker(Exception):
    pass


def worker(case, ordinal, pci_bdf, repetitions, output, options=None):
    def write(payload):
        print(json.dumps(payload, allow_nan=False), file=output, flush=True)

    try:
        options = options or {}
        cu = cuda.Cuda(ordinal, pci_bdf, options.get("libcuda"))
        if case != "cold":
            cu.init()
        if case == "identity":
            write({"identity": cuda.benchmark_identity(cu)})
            return
        if llm_case(case):
            backend = case.removeprefix("llm_")
            llm_worker(backend, cuda.llm_device(cu, backend == "cuda"), options, write)
            return
        probe, arg, names = CASES[case]

        @contextmanager
        def trial(warmup=False):
            results = {}
            failure = None

            def sample(name, value=None, size=None, *, problem=None, **details):
                if problem:
                    results[name] = {"error": problem}
                else:
                    results[name] = {"value": value, "bytes": size, **details}

            try:
                yield sample
            except cuda.PROBE_ERRORS as exc:
                if warmup:
                    raise
                failure = cuda.error_record(exc)
            if not warmup:
                items = {}
                for name, key in zip(names, metric_names(case), strict=True):
                    items[key] = results.get(name) or {
                        "error": failure or error("no_result", name)}
                write({"trial": items})
                if failure and (failure["code"] in STOP_CODES or cuda_setup_failed(failure)
                                or all("error" not in row for row in items.values())):
                    write({"error": failure})
                if failure and failure["code"] == "cuda_drain_failed":
                    # The pending work owns the abandoned resources until process exit.
                    raise StopWorker

        probe(cu, repetitions, trial, arg)
    except StopWorker:
        pass
    except cuda.PROBE_ERRORS as exc:
        write({"error": cuda.error_record(exc)})


def llm_worker(backend, device, options, write):
    def command(argv, *, env=None, gpu=False):
        if gpu and (problem := check_health()):
            raise cuda.ProbeError(problem["code"], problem["operation"])
        # The parent puts this worker and its children in one process group.
        # Temporary files avoid pipe-close waits if a GPU process is stuck.
        with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as diagnostics:
            rc = subprocess.call(argv, env=env, stdin=subprocess.DEVNULL,
                                 stdout=output, stderr=diagnostics)
            output.seek(0)
            diagnostics.seek(0)
            log = diagnostics.read().decode("utf-8", "replace")
            if gpu and backend == "cuda" and llm.CUDA_NO_KERNEL.search(log):
                raise llm.NoCudaKernel()
            if gpu and llm.OUT_OF_MEMORY.search(log) and rc:
                raise llm.Skip("llama.cpp ran out of GPU memory for the model or working buffers")
            if rc:
                detail = " ".join(log.strip().splitlines()[-4:])[-450:]
                raise RuntimeError(f"{Path(argv[0]).name} exited with status {rc}. {detail}")
            return output.read().decode("utf-8", "replace"), log

    try:
        llm.run_llm(backend, device, options, command, lambda event: write({"llm": event}))
    except llm.Skip as exc:
        write({"error": error("llm_skipped", str(exc), "llm")})
    except cuda.ProbeError:
        raise
    except (OSError, ValueError, RuntimeError, tarfile.TarError) as exc:
        write({"error": error("llm_failed", str(exc), "llm")})


def remaining(args):
    budget = getattr(args, "deadline", None)
    if budget is None:
        return args.timeout
    seconds = budget - time.monotonic()
    if seconds <= 0:
        raise subprocess.TimeoutExpired("benchmark", args.timeout)
    return seconds


def read_worker_events(path):
    # A killed worker can leave a truncated last line.
    if not path.exists():
        return []
    with path.open() as stream:
        return [json.loads(line) for line in stream if line.endswith("\n")]


def execute_worker(args, case, reps):
    resources = ExitStack()
    events = []
    try:
        directory = resources.enter_context(tempfile.TemporaryDirectory())
        path = Path(directory) / "results.jsonl"
        options = {"libcuda": getattr(args, "libcuda", None)}
        if llm_case(case):
            for key in ("llama_bin", "llm_model", "cache_dir", "offline", "repetitions",
                        "allow_source_build"):
                value = getattr(args, key, False if key == "allow_source_build" else None)
                options[key] = str(value) if isinstance(value, Path) else value
        failure = None
        try:
            if llm_case(case):
                cache = Path(options["cache_dir"])
                try:
                    llm.private_dir(cache)
                except llm.Skip as exc:
                    # Return the shared list: an interrupt during cleanup below
                    # appends its marker to it.
                    events.append({"error": error("llm_skipped", str(exc), "llm")})
                    return events
                options["staging_dir"] = resources.enter_context(
                    tempfile.TemporaryDirectory(prefix=".worker-", dir=cache))
            command = [sys.executable, str(SCRIPT), "_worker", case, str(args.device),
                       args.pci_bdf or "", str(reps), str(path), json.dumps(options)]
            rc = bounded(command, remaining(args), stderr=sys.stderr if llm_case(case) else None)
            if rc:
                failure = error(rc, case, "exit")
        except subprocess.TimeoutExpired:
            failure = error("timeout", case)
        except KeyboardInterrupt:
            failure = error("interrupted", case)
        except OSError as exc:
            failure = error(exc.errno or "unavailable", case, "os")
        try:
            events = read_worker_events(path)
        except KeyboardInterrupt:
            failure = error("interrupted", case)
            events = read_worker_events(path)
        if failure:
            events.append({"error": failure})
    finally:
        try:
            resources.close()
        except OSError as exc:
            cleanup_error = error(exc.errno or "unavailable", case, "cleanup")
            print(f"WARNING: {case} worker cleanup failed: {exc}", file=sys.stderr, flush=True)
            events.append({"cleanup_error": cleanup_error})
        except KeyboardInterrupt:
            # The worker's samples are already read. Return them with an
            # interruption marker so the caller still saves this case.
            events.append({"error": error("interrupted", case)})
    return events


def command_sample(command, name, timeout):
    start = time.perf_counter_ns()
    try:
        rc = bounded(command, timeout)
    except subprocess.TimeoutExpired:
        return {"error": error("timeout", name)}
    except OSError as exc:
        return {"error": error(exc.errno or "unavailable", name, "os")}
    if rc:
        return {"error": error(rc, name, "exit")}
    return {"value": cuda.elapsed_us(start), "bytes": None}


def metric(name, trials, repetitions):
    values = [row["value"] for row in trials if "value" in row]
    unit, direction = metric_units(name)
    status = "ok" if len(values) == repetitions else "partial" if values else "skipped"
    return {"unit": unit, "direction": direction, "status": status,
            "requested": repetitions, "stats": stats(values), "trials": trials}


def failed_worker_metrics(issues):
    # A worker can report all timings before a later step (such as the
    # greedy completion) fails. Staging cleanup warnings are independent.
    failed_cases = {issue["case"] for issue in issues
                    if issue["source"] != "cleanup" and isinstance(issue.get("case"), str)}
    return {name for cases in GROUPS.values() for case in cases if case in failed_cases
            for name in metric_names(case)}


def make_report(args, identity, results, issues, stop, tests=None, inference=None):
    failed = failed_worker_metrics(issues)
    return {
        "schema": SCHEMA,
        "driver": identity,
        "settings": {"repetitions": args.repetitions, "timeout_s": args.timeout,
                     "quick": getattr(args, "quick", False),
                     "llm_timeout_s": getattr(args, "llm_timeout", None),
                     "only": getattr(args, "only", []), "skip": getattr(args, "skip", []),
                     "llm": getattr(args, "llm", False),
                     "llm_backend": getattr(args, "llm_backend", "cuda"),
                     "offline": getattr(args, "offline", False),
                     "allow_source_build": getattr(args, "allow_source_build", False),
                     "module_cycle": getattr(args, "module_cycle", False)},
        "passed": stop is None and any(
            row["stats"] and name not in failed and not name.endswith(("_load_ms", "_model_mib"))
            for name, row in results.items()
        ),
        "stop": stop,
        "worker_errors": issues,
        "tests": tests or {},
        "llm": inference or {},
        "metrics": results,
    }


def describe(problem):
    text = describe_reason(problem)
    if problem.get("driver_state") and problem["code"] == "timeout":
        text += (". Wait for the module operation to finish. Verify the loaded build, parameters "
                 "and PCI bindings before recovery or GPU use")
    elif problem.get("driver_state") == "unconfirmed" and problem.get("module") in MODULES:
        text += f". The driver may not be loaded: {recovery_advice(problem['module'], problem.get('parameters'))}"
    return text


def recovery_advice(module, parameters):
    """How to load a module the cycle left unloaded without widening its scope.

    A bare modprobe or a reboot applies only the modprobe.d configuration, so
    options that were set only for the running load, such as a pci_target
    restriction, would be lost and the driver could claim other GPUs.
    """
    check = f"then check /sys/module/{module}/parameters before using the GPU"
    if not isinstance(parameters, list) or not all(isinstance(item, str) for item in parameters):
        return (f"load it as root with its intended parameters (the ones it had before the cycle, "
                f"or your modprobe.d configuration if it holds them), {check}")
    if not parameters:
        return f"load it as root with `modprobe {module}` (it had no parameters set before the cycle), {check}"
    return (f"load it as root with the parameters it had before the cycle: "
            f"`{shlex.join(['modprobe', module, *parameters])}`, {check}. A bare `modprobe {module}` "
            "or a reboot applies only the modprobe.d configuration, which may not restore them")


def describe_reason(problem):
    code = problem["code"]
    if code == "libcuda_unavailable":
        return f"Cannot {problem['operation']}. Install the driver userspace library or use --libcuda PATH"
    if problem["source"] == "cuda" and code in (100, 101):
        return f"No usable CUDA GPU found ({problem['operation']}, CUDA error {code}). Check the driver and GPU selection"
    if problem["source"] == "cuda" and problem["operation"] == "cuCtxCreate_v2":
        return f"CUDA context creation failed (cuda error {code})"
    if code == "module_unloaded":
        return f"driver was unloaded and reload was blocked: {describe(problem['cause'])}"
    if problem["source"] == "llm":
        return " ".join(problem["operation"].split())
    labels = {
        "module_unidentified": "no single active NVIDIA driver found. Install and start one driver with a GPU and libcuda.so.1",
        "module_mismatch": "the active module differs from --expect-module",
        "kernel_health": "kernel taint check found an oops or could not read the taint status",
        "blocked_driver_task": "a driver task is stuck in uninterruptible sleep",
        "health_check_failed": "could not check driver health",
        "timeout": "timed out",
        "interrupted": "interrupted by Ctrl-C",
        "suite_stopped": "the run stopped before this test",
        "no_result": "no sample was produced",
        "opt_in_required": "requires --module-cycle --yes as root",
        "tool_missing": f"{problem['operation']} is not installed",
        "module_has_holders": "other kernel modules depend on the active module",
        "module_in_use": "the driver still has a bound device or an active reference. In an idle test guest, stop users and unbind the GPU first",
        "root_required": "checking the module reload plan requires root",
        "confirmation_required": "--module-cycle requires --yes",
        "cold_tool_target": "cannot resolve the GPU before timing. Pass --pci-bdf for this cold capture",
        "cuda_drain_failed": "CUDA context could not drain queued work",
        "module_ambiguous": "the originally selected module is no longer the only active driver",
        "module_identity_unverified": "cannot confirm that the installed module is the running build",
        "module_signature_policy": "cannot rule out enforced module signatures, lockdown or Secure Boot. Skip the module cycle",
        "module_not_loaded": "modprobe exited successfully but the module is not loaded",
        "module_build_changed": "the reloaded module is a different build than the one unloaded",
        "module_params_unverified": "cannot verify the running parameters or modprobe supplies additional options. Skip the module cycle",
        "module_params_changed": "the reloaded module has different parameters than the one unloaded",
        "module_load_blocked": "`modprobe --show-depends` shows that modprobe would run an install command that loads nothing (for example a bring-up `install nvidia_rs /bin/false` block) instead of the module, so neither the reload nor the recovery command could restore the driver. The test needs a configuration in which modprobe inserts the module; otherwise unload and load it by hand",
        "module_loader_unverified": "cannot verify the reload plan. Check `modprobe --show-depends` for a missing target, a dependency that is not already live, or an install command. The tool does not time a custom install command; unload and load the module by hand to measure it",
        "missing_device_node": "no /dev/nvidiactl. Check the loaded driver and GPU device nodes",
        "bar1_unsupported": "BAR1 DMA-BUF mmap not supported by this CUDA/driver",
    }
    return labels.get(code, f"{problem['operation']} ({problem['source']} error {code})")


def llm_results(case, events, metadata):
    trials = {}
    for event in events:
        if "artifact" in event:
            key, record = event["artifact"]
            metadata.setdefault("artifacts", {})[key] = record
        elif "reset_samples" in event:
            trials.clear()
            for key in ("runtime", "output_sha256", "page_cache_warmup_done", "page_cache_warmup_s"):
                metadata.pop(key, None)
        elif "sample" in event:
            name, value = event["sample"]
            name = f"{case}_{name}"
            trials.setdefault(name, []).append({"value": number(value, name), "bytes": None})
        else:
            metadata.update(event)
    return trials


def preflight(args, identity):
    if not identity["module"]:
        return error("module_unidentified", "identify loaded driver")
    if args.expect_module and identity["module"] != args.expect_module:
        return error("module_mismatch", "check expected module")
    if not Path("/dev/nvidiactl").exists():
        return error("missing_device_node", "check for /dev/nvidiactl")
    return check_health()


def module_preflight(args, identity):
    """Admit the module test on module-level conditions only.

    The GPU is unbound for this test, so there is no CUDA device to identify
    and no device node is required. module_cycle checks the use count, holders,
    build and parameters itself.
    """
    if not identity["module"]:
        return error("module_unidentified", "identify loaded driver")
    if args.expect_module and identity["module"] != args.expect_module:
        return error("module_mismatch", "check expected module")
    return check_health()


def samples_requested(name, reps):
    # The module test runs one cycle: a reload binds the GPU again, so a
    # second unload in the same run would be refused as module_in_use.
    return 1 if name.endswith(("_load_ms", "_model_mib")) or name in MODULE_METRICS else reps


def append_trials(attempts, trials):
    for trial in trials:
        for name, row in trial.items():
            attempts.setdefault(name, []).append(row)


def run(args):
    identity = driver_identity()
    tool, distro = software_metadata()
    identity.update(distro, nvidia_persistenced=persistenced_running(),
                    gpu_state=getattr(args, "gpu_state", "unknown"))
    if args.pci_bdf:
        # Runs without CUDA identification (the module test) still record
        # which GPU they belong to. identify() replaces it with CUDA's answer.
        identity["pci_bdf"] = args.pci_bdf
    results, issues, tests, inference = {}, [], {}, {}
    stop = None
    probed = False
    backends = ("cuda", "vulkan") if getattr(args, "llm_backend", "cuda") == "both" else (
        getattr(args, "llm_backend", "cuda"),)
    # HMM is opt-in. Keep unrequested sizes out of regular captures and tables.
    selected = getattr(args, "only", ())
    cuda_cases = [case for case in CASES if case not in HMM_SIZES or case in selected]
    cases = [*cuda_cases, *TOOLS, *(f"llm_{backend}" for backend in backends), "module"]

    def execute(case, reps):
        nonlocal stop
        events = execute_worker(args, case, reps)
        issues.extend({"case": case, **event["cleanup_error"]}
                      for event in events if "cleanup_error" in event)
        failure = next((event["error"] for event in reversed(events) if "error" in event), None)
        if failure:
            issues.append({"case": case, **failure})
            if (failure["code"] in STOP_CODES or failure["code"] == "libcuda_unavailable"
                    or case == "identity" or cuda_setup_failed(failure)):
                stop = failure
        return events, failure

    def record(case, attempts, failure, reason, started):
        names = metric_names(case)
        metrics = {}
        successes = 0
        expected = 0
        for name in names:
            count = samples_requested(name, args.repetitions)
            rows = attempts.get(name, [])
            successes += sum("value" in row for row in rows)
            expected += count
            if len(rows) < count:
                rows = [*rows, {"error": failure or error("no_result", case), "count": count - len(rows)}]
            metrics[name] = metric(name, rows, count)
        if not successes and not reason:
            problem = failure or (metrics[names[0]]["trials"][0]["error"] if names else None)
            reason = describe(problem) if problem else "no sample was produced"
        status = "SKIP" if not successes else "PARTIAL" if failure or successes != expected else "OK"
        duration = time.monotonic() - started
        if 0 < successes < expected:
            sample = f"{successes}/{expected} samples"
            reason = f"{sample}; {reason}" if reason else sample
        results.update(metrics)
        tests[case] = {"status": status, "reason": reason, "seconds": round(duration, 3)}
        detail = f"  {reason}" if reason else ""
        return f"{case:<18} {status:<7} {duration:7.2f}s{detail}"

    def identify():
        nonlocal stop, probed
        events, failure = execute("identity", 1)
        identity.update(next((event["identity"] for event in events if "identity" in event), {}))
        if not identity["device_name"]:
            stop = failure or error("no_result", "identify CUDA GPU")
        probed = True

    def cuda_attempts(case, attempts):
        nonlocal stop
        failure = None
        cold = case == "cold"
        for repeat in range(args.repetitions if cold else 1):
            if repeat and (stop := check_health()):
                return stop
            events, worker_failure = execute(case, 1 if cold else args.repetitions)
            failure = stop or failure or worker_failure
            trials = [event["trial"] for event in events if "trial" in event]
            if cold and not trials:
                trials.append({name: {"error": worker_failure or error("no_result", case)}
                               for name in metric_names(case)})
            append_trials(attempts, trials)
            if stop:
                break
        return failure

    def finish():
        report = make_report(args, identity, results, issues, stop, tests, inference)
        report["tool"] = tool
        report["interrupted"] = was_interrupted(stop)
        return report

    identity["persistence_mode"] = "unknown"
    pending = False
    operation = "benchmark"
    try:
        for case in cases:
            operation = case
            started = time.monotonic()
            timeout = getattr(args, "llm_timeout", args.timeout) if llm_case(case) else args.timeout
            args.deadline = started + timeout
            reason, failure, attempts = selection_reason(args, case), None, {}
            replay = None
            pending = True
            try:
                if reason:
                    failure = error("user_skipped", reason)
                elif stop:
                    failure = error("suite_stopped", case)
                    reason = describe(failure)
                else:
                    if case == "module":
                        stop = module_preflight(args, identity)
                    else:
                        stop = check_health() if probed else preflight(args, identity)
                    cold_tool = identity["gpu_state"] == "cold" and case in TOOLS
                    if not stop and not probed and case not in ("cold", "module") and not cold_tool:
                        identify()
                        if not stop:
                            stop = check_health()
                    if stop:
                        failure = stop
                    elif case in CASES:
                        if case in HMM_SIZES and "hmm_migration" not in identity:
                            identity["hmm_migration"] = hmm_migration(identity["module"])
                        failure = cuda_attempts(case, attempts)
                    elif case in TOOLS:
                        attempts, failure = tool_case(args, case, identity, before_identity=not probed)
                    elif case == "module":
                        trials, failure = module_cycle(args, identity["module"])
                        append_trials(attempts, trials)
                        if failure:
                            issues.append({"case": case, **failure})
                    else:
                        if not inference:
                            print(*llm.DISCLAIMER, sep="\n", flush=True)
                        metadata = inference.setdefault(case.removeprefix("llm_"), {})
                        events, failure = execute(case, args.repetitions)
                        # Keep the completed events so an interrupt can still replay them.
                        replay = (case, [event["llm"] for event in events if "llm" in event], failure)
                        attempts = llm_results(case, replay[1], metadata)
                        if failure:
                            metadata["error"] = failure
                    if failure and (failure["code"] in STOP_CODES or was_interrupted(failure)
                                    or failure["operation"] == "module_load_us"):
                        stop = failure
            except subprocess.TimeoutExpired:
                stop = failure = error("timeout", case)
            if failure and reason is None:
                reason = describe(failure)
            progress = record(case, attempts, failure, reason, started)
            pending = False
            print(progress, flush=True)
            if was_interrupted(stop):
                break

        operation = "identity"
        if not (stop or probed) and any(tests.get(case, {}).get("status") in ("OK", "PARTIAL")
                                        for case in ("cold", *TOOLS)):
            args.deadline = time.monotonic() + args.timeout
            stop = check_health()
            if not stop:
                identify()
        bdf = identity.get("pci_bdf") or args.pci_bdf
        identity.update(pci_ids(bdf))
        # Query only after all timing, and skip GPU metadata after a failed run.
        operation = "persistence mode"
        if probed and not stop:
            stop = check_health()
        if not stop and probed:
            identity["persistence_mode"] = persistence_mode(bdf, query=True)
        operation = "assemble report"
        return finish()
    except KeyboardInterrupt:
        stop = error("interrupted", operation)
        if pending and case not in tests:
            if replay:
                # Rebuild from fresh state, applying the same resets as normal aggregation.
                metadata = inference[replay[0].removeprefix("llm_")] = {}
                attempts = llm_results(replay[0], replay[1], metadata)
                if replay[2]:
                    metadata["error"] = replay[2]
            record(case, attempts, stop, describe(stop), started)
        return finish()


def cold_smi_bdf(args, module):
    if args.pci_bdf:
        return args.pci_bdf
    if args.device or "CUDA_VISIBLE_DEVICES" in os.environ:
        return None
    devices = [path.name for path in PCI_DEVICES.glob("*")
               if (path / "driver/module").resolve().name == module]
    return devices[0] if len(devices) == 1 else None


def tool_case(args, case, identity, *, before_identity=False):
    tool = TOOLS[case][0]
    if not shutil.which(tool):
        return {}, error("tool_missing", tool)
    command = list(TOOLS[case])
    bdf = identity.get("pci_bdf") or args.pci_bdf
    if case == "smi":
        if before_identity and not (bdf := cold_smi_bdf(args, identity["module"])):
            return {}, error("cold_tool_target", case)
        if bdf:
            command.extend(("-i", bdf))
    name, = metric_names(case)
    rows = []
    for _ in range(args.repetitions):
        try:
            if failure := check_health():
                return {name: rows}, failure
            row = command_sample(command, tool, remaining(args))
        except subprocess.TimeoutExpired:
            return {name: rows}, error("timeout", case)
        except KeyboardInterrupt:
            return {name: rows}, error("interrupted", case)
        rows.append(row)
        if row.get("error", {}).get("code") == "timeout":
            return {name: rows}, row["error"]
    return {name: rows}, None


def running_build(module):
    return read_optional(MODULE_ROOT / module / "srcversion")


def running_build_id(module):
    # The kernel exposes the loaded image's GNU build-id note. Unlike
    # srcversion it differs when the same sources are rebuilt differently.
    try:
        return (MODULE_ROOT / module / "notes" / ".note.gnu.build-id").read_bytes() or None
    except OSError:
        return None


# Parameters that only report state: their setter refuses every value, also at
# load time (nvidia_rs sriov_reveal_armed, kernel-open/nvidia/sriov_reveal.c).
STATUS_ONLY_PARAMETERS = frozenset({"sriov_reveal_armed"})


def live_parameters(module):
    """The module's current parameters as modprobe arguments, or None if unknown.

    modprobe loads by name, so a bare reload would drop options such as
    pci_target and could bind devices beyond this trial's scope. An explicit
    empty value can override a nonempty module default.
    Anything that cannot be read or passed back safely refuses the cycle.
    """
    directory = MODULE_ROOT / module / "parameters"
    arguments = []
    try:
        for entry in sorted(directory.iterdir()):
            if entry.name in STATUS_ONLY_PARAMETERS:
                continue
            value = entry.read_text().removesuffix("\n")
            if value == "(null)":
                continue
            # "*" is nvidia_rs's default pci_target (all GPUs). modprobe gets
            # each argument as is, without a shell.
            if not re.fullmatch(r"[\w.,:@/+=*-]*", value):
                return None
            arguments.append(f"{entry.name}={value}")
    except (OSError, UnicodeDecodeError):
        return None
    return arguments


def installed_build(module):
    return command_output(["modinfo", "-F", "srcversion", module], 5)


def permissive_module_policy():
    # A module can lose its signature without changing the ELF build ID.
    sys_root = MODULE_ROOT.parent
    try:
        if read_optional(MODULE_ROOT / "module/parameters/sig_enforce") != "N":
            return False
        if "[none]" not in (read_optional(sys_root / "kernel/security/lockdown") or "").split():
            return False
        try:
            (sys_root / "firmware/efi").stat()
        except FileNotFoundError:
            return True
        return secure_boot(sys_root)["state"] == "disabled"
    except (OSError, UnicodeError):
        return False


def installed_build_id(image):
    """Read the same raw ELF note that the running kernel exposes in sysfs."""
    try:
        with tempfile.TemporaryDirectory() as directory:
            if image.suffix != ".ko":
                tool = DECOMPRESSORS.get(image.suffix)
                if not tool:
                    return None
                raw = Path(directory) / "module.ko"
                with raw.open("xb") as output:
                    if bounded([tool, "-dc", "--", image], 10, stdout=output):
                        return None
                image = raw
            note = Path(directory) / "note"
            if bounded(["objcopy", "-O", "binary", "--only-section=.note.gnu.build-id", image, note], 10):
                return None
            return note.read_bytes() or None
    except (OSError, subprocess.TimeoutExpired):
        return None


# Install commands that only exit, such as a bring-up block
# `install nvidia_rs /bin/false`: modprobe then loads nothing.
BLOCKING_INSTALL_COMMANDS = frozenset({"false", "true", "exit", ":"})


def module_loader(module):
    """Return the image path, "options", "blocked", "custom" or None if unknown.

    `modprobe --show-depends` resolves the configuration the way the reload
    would (install patterns such as `install nvidia* ...`, soft dependencies,
    which kmod lets take precedence over an install command), without loading
    anything and also for a loaded module. It prints `insmod PATH` for each
    module it would insert and `install COMMAND` where a configured command
    would run instead. A blacklist entry only affects loads by alias, not
    modprobe by name, so it does not change the result.
    """
    output = command_output(["modprobe", "--show-depends", module], 10)
    if not output:
        return None
    name = module.replace("-", "_")
    commands = []
    images = []
    for line in output.splitlines():
        action, _, rest = line.strip().partition(" ")
        if action == "insmod" and (fields := rest.split()):
            image = Path(fields[0])
            match = re.fullmatch(r"([\w-]+)\.ko(?:\.(?:xz|gz|zst))?", image.name)
            if not image.is_absolute() or not match:
                return None
            planned = match[1].replace("-", "_")
            if planned == name:
                # Even an unset sysfs value can acquire an override from modprobe.d.
                if len(fields) != 1:
                    return "options"
                images.append(image)
            elif read_optional(MODULE_ROOT / planned / "initstate") != "live":
                # A new soft dependency can probe devices outside the target's PCI selector.
                return None
        elif action == "install":
            commands.append(rest)
        elif action != "builtin":
            return None
    # An install command anywhere in the plan, for example on a soft
    # dependency, also runs during the reload, so it refuses the cycle too.
    if not commands:
        return images[0] if len(images) == 1 else None
    for command in commands:
        try:
            words = shlex.split(command)
        except ValueError:
            continue
        if words and Path(words[0]).name in BLOCKING_INSTALL_COMMANDS:
            return "blocked"
    return "custom"


def reload_failure(problem, module, parameters):
    # Record what is actually loaded so the user knows whether to recover by
    # hand, and with which parameters.
    state = "loaded" if loaded_module() == module else "unconfirmed"
    failure = {**problem, "driver_state": state, "module": module, "parameters": parameters}
    if state != "loaded" or problem["code"] == "timeout":
        print(f"WARNING: {module}: {describe(failure)}.", file=sys.stderr, flush=True)
    return failure


def was_interrupted(problem):
    # A failed module reload keeps its own error and marks a Ctrl-C beside it.
    return bool(problem and (problem["code"] == "interrupted" or problem.get("interrupted") is True))


def module_reload_plan(module):
    """Check the loader while devices can still be bound. Never unload here."""
    if os.geteuid() != 0:
        return None, error("root_required", "module check")
    for tool in MODULE_TOOLS:
        if not shutil.which(tool):
            return None, error("tool_missing", tool)
    if loaded_module() != module:
        return None, error("module_ambiguous", "module cycle")
    try:
        blocked = health_problem()
        if blocked:
            return None, blocked
        if any((MODULE_ROOT / module / "holders").iterdir()):
            return None, error("module_has_holders", "module cycle")
    except (OSError, subprocess.TimeoutExpired):
        return None, error("health_check_failed", "module cycle")
    # modprobe loads by name. Unload only if that name resolves to the running build.
    build = running_build(module)
    build_id = running_build_id(module)
    if not build or not build_id or installed_build(module) != build:
        return None, error("module_identity_unverified", "module cycle")
    parameters = live_parameters(module)
    if parameters is None:
        return None, error("module_params_unverified", "module cycle")
    # Unload only if modprobe would insert the module again, not run a command
    # in its place. A custom install command is not timed.
    loader = module_loader(module)
    if loader == "options":
        return None, error("module_params_unverified", "module cycle")
    if loader == "blocked":
        return None, error("module_load_blocked", "module cycle")
    if not isinstance(loader, Path):
        return None, error("module_loader_unverified", "module cycle")
    tool = DECOMPRESSORS.get(loader.suffix)
    if tool and not shutil.which(tool):
        return None, error("tool_missing", tool)
    if installed_build_id(loader) != build_id:
        return None, error("module_identity_unverified", "module cycle")
    if not permissive_module_policy():
        return None, error("module_signature_policy", "module cycle")
    return (build, build_id, parameters), None


def module_cycle(args, module):
    if not args.module_cycle:
        return [], error("opt_in_required", "--module-cycle")
    if not getattr(args, "yes", False):
        return [], error("confirmation_required", "--module-cycle")
    plan, problem = module_reload_plan(module)
    if problem:
        return [], problem
    build, build_id, parameters = plan
    print(f"WARNING: {MODULE_SCOPE}", file=sys.stderr, flush=True)
    trials = []
    interrupted = False

    def defer_interrupt(_signum, _frame):
        nonlocal interrupted
        interrupted = True

    def failed(problem):
        failure = reload_failure(problem, module, parameters)
        failure.update(original_srcversion=build, original_build_id_note=build_id.hex())
        return trials, failure

    # An interrupt during rmmod must leave time to reload a removed module.
    # A timed-out command or failed health check still ends the cycle.
    def measure():
        # A reload can bind the GPU again.
        for _ in range(samples_requested(MODULE_METRICS[0], args.repetitions)):
            if interrupted:
                break
            if problem := check_health():
                return trials, problem
            # A newly bound device can still have a zero module use count.
            driver = MODULE_ROOT / module / "drivers" / f"pci:{module}"
            try:
                if any(":" in entry.name for entry in driver.iterdir()):
                    return [], error("module_in_use", "module cycle")
                refcnt = (MODULE_ROOT / module / "refcnt").read_text().strip()
            except (OSError, UnicodeError):
                return [], error("health_check_failed", "module cycle")
            if not refcnt.isdecimal():
                return [], error("health_check_failed", "module cycle")
            if refcnt != "0":
                return [], {**error("module_in_use", "module cycle"), "refcnt": refcnt}
            try:
                budget = remaining(args)
            except subprocess.TimeoutExpired:
                return trials, error("timeout", "module_unload_us")
            if interrupted:
                break
            unload = command_sample(["rmmod", module], MODULE_METRICS[0], budget / 2)
            row = {MODULE_METRICS[0]: unload}
            trials.append(row)
            if "error" in unload:
                # A timed-out rmmod may still have removed the module.
                return failed(unload["error"])
            # Once removed, allow a minimum recovery window for the reload.
            if problem := check_health():
                return failed({**error("module_unloaded", MODULE_METRICS[1]), "cause": problem})
            try:
                budget = remaining(args)
            except subprocess.TimeoutExpired:
                budget = 0
            reload = command_sample(["modprobe", "--first-time", module, *parameters], MODULE_METRICS[1],
                                    max(budget, MODULE_RELOAD_TIMEOUT))
            # A failed reload is not retried: a bare modprobe applies only the
            # modprobe.d options and could bind GPUs outside the recorded
            # pci_target, and a timed-out load may still be in progress.
            # reload_failure prints the recovery command with the parameters.
            # A zero exit status does not prove insertion, for example with a
            # configured install command. Check the module and its build.
            if "error" not in reload:
                if loaded_module() != module:
                    reload = {"error": error("module_not_loaded", MODULE_METRICS[1])}
                elif running_build(module) != build or running_build_id(module) != build_id:
                    reload = {"error": error("module_build_changed", MODULE_METRICS[1])}
                elif live_parameters(module) != parameters:
                    reload = {"error": error("module_params_changed", MODULE_METRICS[1])}
            row[MODULE_METRICS[1]] = reload
            if "error" in reload:
                return failed(reload["error"])
        return trials, None

    handler = signal.signal(signal.SIGINT, defer_interrupt)
    try:
        rows, problem = measure()
    finally:
        signal.signal(signal.SIGINT, handler)
    if interrupted:
        problem = {**problem, "interrupted": True} if problem else error("interrupted", "module")
    return rows, problem


def check_error(problem):
    if (not isinstance(problem, dict)
            or type(problem.get("code")) not in (int, str)
            or not isinstance(problem.get("operation"), str)
            or not isinstance(problem.get("source"), str)):
        raise ValueError("invalid error record")


def check_llm(data):
    # Comparison and rendering read these records, so reject malformed shapes up front.
    if not isinstance(data, dict):
        raise ValueError("invalid llm metadata")
    for backend, entry in data.items():
        if backend not in ("cuda", "vulkan") or not isinstance(entry, dict):
            raise ValueError("invalid llm backend record")
        for key in ("model", "runtime", "artifacts"):
            if key in entry and not isinstance(entry[key], dict):
                raise ValueError(f"invalid llm {key} record")
        for record in entry.get("artifacts", {}).values():
            if not isinstance(record, dict) or not isinstance(record.get("sha256", 0), (str, type(None))):
                raise ValueError("invalid llm artifact record")
        if not isinstance(entry.get("model", {}).get("sha256", ""), (str, type(None))):
            raise ValueError("invalid llm model record")
        if not isinstance(entry.get("output_sha256", ""), (str, type(None))):
            raise ValueError("invalid llm output digest")
        if "error" in entry:
            check_error(entry["error"])


def validate(report):
    if (not isinstance(report, dict) or type(report.get("schema")) is not int
            or report["schema"] != SCHEMA):
        raise ValueError("unsupported driver benchmark schema")
    driver, settings, metrics = (report.get(key) for key in ("driver", "settings", "metrics"))
    if not all(isinstance(obj, dict) for obj in (driver, settings, metrics)):
        raise ValueError("invalid driver, settings or metrics object")
    reps = settings.get("repetitions")
    if type(reps) is not int or reps <= 0:
        raise ValueError("invalid repetitions")
    number(settings.get("timeout_s"), "timeout")
    if driver.get("module") not in (*MODULES, None) or not isinstance(driver.get("kernel"), str):
        raise ValueError("invalid driver identity")
    for key in ("device_name", "nvrm_version", "module_version", "cuda_driver_api"):
        expected = int if key == "cuda_driver_api" else str
        if key not in driver or (driver[key] is not None and type(driver[key]) is not expected):
            raise ValueError(f"invalid driver identity field {key}")
    if type(report.get("passed")) is not bool or not isinstance(report.get("worker_errors"), list):
        raise ValueError("invalid run outcome")
    if "llm" in report:
        check_llm(report["llm"])
    if report.get("stop") is not None:
        check_error(report["stop"])
    for issue in report["worker_errors"]:
        check_error(issue)
    for name, entry in metrics.items():
        if not isinstance(entry, dict) or type(entry.get("requested")) is not int:
            raise ValueError(f"invalid metric {name}")
        trials = entry.get("trials")
        if not isinstance(trials, list):
            raise ValueError(f"invalid trials for {name}")
        count = 0
        for row in trials:
            if not isinstance(row, dict) or ("value" in row) == ("error" in row):
                raise ValueError(f"invalid trial for {name}")
            if "value" in row:
                size = row.get("bytes")
                if size is not None and (type(size) is not int or size <= 0):
                    raise ValueError(f"invalid byte count for {name}")
                page = row.get("page_bytes")
                if page is not None and (type(page) is not int or page <= 0):
                    raise ValueError(f"invalid page size for {name}")
                number(row["value"], name)
                count += 1
            else:
                check_error(row["error"])
                failed = row.get("count", 1)
                if type(failed) is not int or failed < 1:
                    raise ValueError(f"invalid failure count for {name}")
                count += failed
        summary = entry.get("stats")
        if isinstance(summary, dict):
            for value in summary.values():
                number(value, f"{name} statistic")
        expected = samples_requested(name, reps)
        if name in MODULE_METRICS and count == reps:
            # Captures from before the single-cycle module test requested one
            # module sample per repetition.
            expected = reps
        if count != expected or entry != metric(name, trials, expected):
            raise ValueError(f"inconsistent statistics or trial count for {name}")


def escape_md(text):
    return str(text).replace("|", "\\|").replace("\n", " ").replace("\r", " ")


def human_value(value, unit):
    scales = {"us": ((1e6, "s"), (1e3, "ms")), "ms": ((1e3, "s"),),
              "pages/s": ((1e6, "M pages/s"), (1e3, "k pages/s"))}
    rounded = float(f"{value:.3g}")
    for factor, label in scales.get(unit, ()):
        if rounded >= factor:
            value, unit = value / factor, label
            break
    else:
        if unit == "ms" and rounded < 1:
            value, unit = value * 1000, "us"
    return f"{Decimal(f'{value:.3g}'):f} {unit}"


def cell(entry):
    if not entry:
        return "missing"
    summary = entry["stats"]
    if not summary:
        codes = sorted({describe(trial["error"]) if trial["error"]["code"] == "bar1_unsupported"
                        else f"{trial['error']['source']} {trial['error']['code']}"
                        for trial in entry["trials"]})
        return escape_md("skipped (" + ", ".join(codes) + ")")
    successes = sum("value" in trial for trial in entry["trials"])
    count = f", {successes}/{entry['requested']}" if successes != entry["requested"] else ""
    unit = entry["unit"]
    return f"{human_value(summary['median'], unit)} (p95 {human_value(summary['p95'], unit)}{count})"


def llm_workload(data):
    runtime = data.get("runtime", {})
    artifacts = data.get("artifacts", {})
    # Different source and release builds can target different GPU
    # instructions even when they share a llama.cpp commit.
    return (data.get("model", {}).get("sha256"), data.get("compute_capability"),
            runtime.get("tag"), runtime.get("origin"), runtime.get("version"),
            {key: value["sha256"] for key, value in artifacts.items() if key != "model"})


def group_metrics(names):
    remaining = set(names)
    for title, cases in GROUPS.items():
        members = [name for case in cases for name in metric_names(case) if name in remaining]
        remaining.difference_update(members)
        if members:
            yield title, members
    if remaining:
        yield "Other", sorted(remaining)


def run_label(driver):
    label = " ".join(str(driver.get(key)) for key in
                     ("module", "nvrm_version", "device_name") if driver.get(key))
    if "hmm_migration" in driver:
        label += f" · HMM migration {driver['hmm_migration']}"
    return escape_md(label or "Unknown driver")


def startup_state(driver):
    state = driver.get("gpu_state") or "unknown"
    if state == "unknown" and driver.get("persistence_mode") == "enabled":
        return "initialized"
    return state


def persistence_label(driver):
    running = {True: "running", False: "not running"}.get(driver.get("nvidia_persistenced"), "unknown")
    return (f"persistence {driver.get('persistence_mode') or 'unknown'}, "
            f"nvidia-persistenced {running}, initial GPU state {startup_state(driver)}")


def startup_caveat(left, right):
    if any(left.get(key) != right.get(key) for key in ("persistence_mode", "nvidia_persistenced")):
        return True
    if startup_state(left) != startup_state(right):
        return True
    # A disabled setting cannot distinguish stock first-open from an
    # already-initialized device when neither run supplied its startup state.
    return ({left["module"], right["module"]} == set(MODULES)
            and left.get("persistence_mode") == "disabled" and startup_state(left) == "unknown")


def startup_note(left, right, labels=("A", "B")):
    return (f"Persistence or initialization may differ ({labels[0]}: {persistence_label(left)}. "
            f"{labels[1]}: {persistence_label(right)}). These timings may include GPU initialization.")


def pci_addresses_differ(a, b):
    left, right = (report["driver"].get("pci_bdf") for report in (a, b))
    return bool(left and right and left != right)


def hardware_differs(a, b):
    first, second = a["driver"], b["driver"]
    if pci_addresses_differ(a, b) or any(first[key] != second[key]
                                        for key in ("kernel", "cuda_driver_api")):
        return True
    # CUDA device labels can differ in case or spacing across drivers.
    left_name, right_name = (" ".join(name.casefold().split()) if name is not None else None
                             for name in (first["device_name"], second["device_name"]))
    if left_name != right_name:
        return True
    # Reported VRAM can vary with driver reservations on the same card.
    for key in ("pci_device_id", "compute_capability"):
        left, right = first.get(key), second.get(key)
        if key == "pci_device_id" and all(share.match(value, r"[0-9a-fA-F]{4}:[0-9a-fA-F]{4}")
                                          for value in (left, right)):
            left, right = left.lower(), right.lower()
        if left and right and left != right:
            return True
    return False


def llm_workload_differences(a, b):
    first, second = (run.get("llm", {}) for run in (a, b))
    return {backend for backend in first.keys() | second.keys()
            if llm_workload(first.get(backend, {})) != llm_workload(second.get(backend, {}))}


def comparison_context(a, b):
    return {"hardware_mismatch": hardware_differs(a, b),
            "llm_mismatches": sorted(llm_workload_differences(a, b) & {"cuda", "vulkan"})}


def comparison_stats(entry):
    # Compare decimal samples exactly at inclusive cutoffs. The saved float
    # midpoint of an even sample can already be on the wrong side of a tie.
    ordered = sorted(Fraction(str(row["value"])) for row in entry["trials"] if "value" in row)
    low, high, p95 = order_statistics(ordered)
    return (low + high) / 2, p95


def metric_comparison(a, b, min_effect, context=None):
    context = comparison_context(a, b) if context is None else context
    differing_llm = tuple(f"llm_{backend}_" for backend in context["llm_mismatches"])
    failed_metrics = failed_worker_metrics(a["worker_errors"] + b["worker_errors"])
    rows = {}
    for name in a["metrics"].keys() | b["metrics"].keys():
        left, right = a["metrics"].get(name), b["metrics"].get(name)
        have_left, have_right = (bool(entry and entry["stats"]) for entry in (left, right))
        # The cache state during the timed load cannot be confirmed, so keep
        # the raw timings visible and unranked.
        if (have_left or have_right) and name.startswith("llm_") and name.endswith("_load_ms"):
            rows[name] = (None, "not comparable")
            continue
        if not (have_left and have_right):
            rows[name] = (None, "failed on one side" if have_left != have_right else "unavailable")
            continue
        footprints = [{(row.get("bytes"), row.get("page_bytes"))
                       for row in entry["trials"] if "value" in row}
                      for entry in (left, right)]
        if (context["hardware_mismatch"] or name.startswith(differing_llm)
                or (name.startswith("hmm_") and
                    a["driver"].get("hmm_migration") != b["driver"].get("hmm_migration"))
                or footprints[0] != footprints[1] or len(footprints[0]) != 1):
            rows[name] = (None, "different workloads")
            continue
        aa, bb = left["stats"], right["stats"]
        median_a, p95_a = comparison_stats(left)
        median_b, p95_b = comparison_stats(right)
        delta = median_b - median_a
        spread = max(p95_a - median_a, p95_b - median_b)
        ratio = bb["median"] / aa["median"]
        if name in failed_metrics or left["status"] != "ok" or right["status"] != "ok":
            verdict = "partial"
        elif (100 * abs(delta) <= median_a * Fraction(str(min_effect)) or
              (median_a / 2 <= median_b <= 2 * median_a and abs(delta) <= spread)):
            verdict = "within noise"
        elif name.endswith("_model_mib"):
            verdict = "buffer size differs"
        else:
            better = (delta > 0) == (left["direction"] == "higher")
            verdict = "better" if better else "worse"
        rows[name] = (ratio, verdict)
    return rows


def verdict_counts(rows):
    counts = Counter(verdict for _, verdict in rows.values())
    normal = ("better", "worse", "within noise")
    return {**{label: counts[label] for label in normal},
            "unavailable": sum(counts.values()) - sum(counts[label] for label in normal)}


def counts_text(counts):
    return " / ".join(f"{value} {label}" for label, value in counts.items())


def ratio_text(ratio):
    return f"{ratio:.3f}×" if 0.001 <= ratio < 1000 else f"{ratio:.3g}×"


def biggest_changes(rows, verdict, flagged):
    changes = [(name, ratio) for name, (ratio, status) in rows.items() if status == verdict]
    changes.sort(key=lambda item: (-abs(math.log(item[1])) if item[1] else -math.inf, item[0]))
    return ", ".join(f"{escape_md(name)}{' [1]' if name in flagged else ''} ({ratio_text(ratio)})"
                     for name, ratio in changes[:5]) or "none"


def digest_rows(a, b=None, context=None):
    right = b.get("llm", {}) if b else {}
    left = a.get("llm", {})
    mismatches = (context or comparison_context(a, b))["llm_mismatches"] if b else ()
    for backend in sorted(left.keys() | right.keys()):
        aa, bb = left.get(backend, {}), right.get(backend, {})
        first, second = (data.get("output_sha256") for data in (aa, bb))
        if not (first or second):
            continue
        verdict = "no stock baseline"
        if b:
            if not (first and second):
                verdict = "failed on one side"
            else:
                verdict = "output matches" if first == second else "output differs"
                if backend in mismatches:
                    verdict += " (different workloads)"
        yield escape_md(backend), escape_md(first or "missing"), escape_md(second or "missing"), verdict


def render_tables(a, b=None, min_effect=DEFAULT_MIN_EFFECT, context=None):
    names = set(a["metrics"])
    flagged = set()
    cache_note = None
    if b:
        context = comparison_context(a, b) if context is None else context
        names.update(b["metrics"])
        rows = metric_comparison(a, b, min_effect, context)
        left, right = a["driver"], b["driver"]
        if startup_caveat(left, right):
            flagged = names & COLD_METRICS
        if any(verdict == "not comparable" for _, verdict in rows.values()):
            cache_note = 2 if flagged else 1
        lines = [f"A = {run_label(left)}  ", f"B = {run_label(right)}", "",
                 f"**Verdicts** · {counts_text(verdict_counts(rows))}", "",
                 f"**Largest regressions** · {biggest_changes(rows, 'worse', flagged)}  ",
                 f"**Largest improvements** · {biggest_changes(rows, 'better', flagged)}", "",
                 f"Values are median (p95). Ratio is B/A. Minimum effect is {min_effect:g}%."]
        if flagged or cache_note:
            lines.extend(("", "Bracketed numbers point to notes below the tables.", ""))
        lines.append("Unavailable includes missing, skipped, partial and non-comparable metrics.")
    else:
        failed = failed_worker_metrics(a["worker_errors"])
        lines = [f"{run_label(a['driver'])} · **no stock baseline**", "",
                 f"**Measurements** · {counts_text(single_counts(a, failed))}", "",
                 "Values are median (p95)."]
    for title, members in group_metrics(names):
        lines.extend(("", f"### {title}", ""))
        if b:
            lines.extend(("| Metric | A | B | Ratio | Verdict |", "| --- | ---: | ---: | ---: | --- |"))
        else:
            lines.extend(("| Metric | Result |", "| --- | ---: |"))
        for name in members:
            label = escape_md(name) + (" [1]" if name in flagged else "")
            first = cell(a["metrics"].get(name))
            if b:
                ratio, verdict = rows[name]
                if verdict == "not comparable":
                    verdict = f"{verdict} [{cache_note}]"
                second = cell(b["metrics"].get(name))
                lines.append(f"| {label} | {first} | {second} | "
                             f"{ratio_text(ratio) if ratio is not None else '—'} | {verdict} |")
            else:
                if name in failed and a["metrics"][name]["stats"]:
                    first += " (worker failed)"
                lines.append(f"| {label} | {first} |")
        if title == "LLM":
            lines.extend(("", f"*{' '.join(llm.DISCLAIMER)}*"))
    if digests := list(digest_rows(a, b, context)):
        lines.extend(("", "### LLM greedy output", ""))
        for backend, first, second, verdict in digests:
            text = (f"- {backend} SHA-256 · {verdict}. A `{first}`, B `{second}`" if b
                    else f"- {backend} SHA-256 · `{first}` ({verdict})")
            lines.append(text)
    if flagged:
        lines.extend(("", f"[1] {startup_note(left, right)}"))
    if cache_note:
        lines.extend(("", f"[{cache_note}] {escape_md(LLM_LOAD_CACHE_NOTE)}"))
    return "\n".join(lines) + "\n"


def single_counts(run, failed=None):
    if failed is None:
        failed = failed_worker_metrics(run["worker_errors"])
    statuses = Counter("partial" if name in failed and row["status"] == "ok" else row["status"]
                       for name, row in run["metrics"].items())
    return {"complete": statuses["ok"], "partial": statuses["partial"],
            "unavailable": statuses["skipped"]}


def compare(a, b, min_effect=DEFAULT_MIN_EFFECT):
    validate(a)
    validate(b)
    return render_tables(a, b, min_effect)


def sharing_header(runs):
    lines = []
    for index, run in enumerate(runs):
        driver, tool, settings = (run[key] for key in ("driver", "tool", "settings"))
        label = ("A", "B")[index] if len(runs) == 2 else "Run"
        cc = driver["compute_capability"]
        gpu = [driver["architecture"], f"compute {cc[0]}.{cc[1]}" if cc else None,
               human_value(driver["vram_bytes"] / cuda.MIB, "MiB") if driver["vram_bytes"] else None,
               driver["pci_device_id"]]
        tool_line = f"Benchmark tool {tool['version'] or 'unknown'}"
        if commit := tool["git_commit"]:
            tool_line += f" · git `{commit}`"
        lines.extend((
            f"**{label}** · {run_label(driver)} ({', '.join(item for item in gpu if item)})  ",
            f"{tool_line}  ",
            f"Module version {driver['module_version'] or 'unknown'} · "
            f"{driver['distro'] or 'unknown distro'} {driver['distro_version'] or ''} · "
            f"kernel {driver['kernel']} · CUDA driver API {driver['cuda_driver_api'] or 'unknown'}  ",
            f"{persistence_label(driver)}  ",
        ))
        options = ["python3 tools/driver_bench.py run"]
        if settings.get("quick"):
            options.append("--quick")
        options.append(f"--reps {settings['repetitions']}")
        if settings.get("llm_timeout_s") == settings["timeout_s"]:
            options.append(f"--timeout {settings['timeout_s']:g}")
        for key in ("only", "skip"):
            options.extend(f"--{key} {case}" for case in settings.get(key, []))
        if (settings.get("llm") or any(
                run["metrics"].get(name, {}).get("stats")
                for case in GROUPS["LLM"] for name in metric_names(case)
        )):
            options.append("--llm")
        if settings.get("llm_backend"):
            options.append(f"--llm-backend {settings['llm_backend']}")
        if settings.get("offline"):
            options.append("--offline")
        if settings.get("allow_source_build"):
            options.append("--allow-source-build")
        if settings.get("module_cycle"):
            options.append("--module-cycle --yes")
        if driver["gpu_state"] != "unknown":
            options.append(f"--gpu-state {driver['gpu_state']}")
        llm_timeout = settings.get("llm_timeout_s", "unknown")
        lines.extend((f"Run settings · `{' '.join(options)}` · timeouts {settings['timeout_s']:g} s "
                      f"per test, {llm_timeout} s per LLM backend.", ""))
    return "\n".join(lines) + "\n"


def field_report_tables(original, runs, min_effect, context, comparison):
    llm_names = {name for case in GROUPS["LLM"] for name in metric_names(case)}
    opted_out = [
        not run.get("llm") and all(
            trial.get("error", {}).get("code") == "user_skipped"
            for name in llm_names & run["metrics"].keys() for trial in run["metrics"][name]["trials"]
        )
        for run in original
    ]
    if all(opted_out):
        without_llm = [{**run, "metrics": {name: row for name, row in run["metrics"].items()
                                           if name not in llm_names}} for run in runs]
        return (render_tables(*without_llm, min_effect=min_effect, context=context),
                "LLM test: not run (opted out)\n\n")
    note = "" if list(digest_rows(*runs, context=context)) else "LLM greedy output digest unavailable.\n\n"
    if any(opted_out):
        label = "A" if opted_out[0] else "B"
        note = f"{label} · LLM test: not run (opted out)\n\n{note}"
    return comparison, note


def write_sharing_report(args):
    sources = [path for path in (args.a, args.b) if path is not None]
    original = [loads(path.read_text()) for path in sources]
    for run in original:
        validate(run)
    cases = {*TEST_HELP, "identity", "llm_cuda", "llm_vulkan"}
    names = {name for group in GROUPS.values() for case in group for name in metric_names(case)}
    operations = (cases | names | cuda.SIGNATURES.keys() | {*MODULE_TOOLS, *DECOMPRESSORS.values()} |
                  {"nvidia-smi", "vulkaninfo", "BAR1 DMA-BUF mmap", "module cycle", "system call",
                   "HMM requires pageable memory access", "GPU uses host page tables", "HMM CPU readback",
                   "kernel taint check", "ps kernel task check", "kernel task check", "worker",
                   LLM_NOT_SELECTED})
    secrets = sorted({secret for run in original for secret in share.identifiers(run)}, key=len, reverse=True)
    runs = [share.scrub(run, cases, names, operations, secrets) for run in original]
    for run in runs:
        validate(run)
    preferred = next((run for run in runs if run["driver"]["module"] == "nvidia_rs"), runs[-1])
    context = comparison_context(*original) if len(runs) == 2 else None
    bundle = {"schema": 1, "runs": runs, "min_effect_pct": args.min_effect, "comparison": context}
    destination = share.result_path(preferred, bundle)
    comparison = render_tables(*runs, min_effect=args.min_effect, context=context)
    header = sharing_header(runs)
    output = args.out_dir
    outputs = [output / "report.md", output / "result.json"]
    if args.field_report:
        outputs.append(output / "field-report-benchmark.md")
    if {path.resolve() for path in sources} & {path.resolve() for path in outputs}:
        raise ValueError("--out-dir would overwrite an input capture")
    for path in outputs:
        if not path.is_symlink() and path.is_dir():
            raise ValueError(f"report output is a directory: {path}")
    output.mkdir(parents=True, exist_ok=True)
    save_text(outputs[0], f"# Driver benchmark report\n\n{header}{comparison}")
    save_report(outputs[1], bundle)
    if args.field_report:
        tables, llm_note = field_report_tables(original, runs, args.min_effect, context, comparison)
        result_link = args.result_link if args.result_link is not None else f"../{destination.as_posix()}"
        field_report = (f"## Benchmark\n\n{header}{tables}\n{llm_note}"
                        f"[Benchmark result.json]({result_link})\n")
        save_text(outputs[2], field_report)
    print(f"Saved {', '.join(str(path) for path in outputs)}. Suggested repository path: {destination}.")
    print("Removed UUIDs, serials, PCI addresses, host and user identifiers, local paths, "
          "MAC/IP addresses and raw diagnostics. Unrecognized kernel release suffixes are shown "
          "as 'redacted'. Review the files before sharing.")


def print_summary(report, path):
    print("\nSummary")
    print(f"{'Test':<18} {'Result':<7} {'Time':>8}  Measurements (median)")
    for case, outcome in report["tests"].items():
        amounts = []
        for name in metric_names(case):
            row = report["metrics"][name]
            if row["stats"]:
                label = name.removeprefix(f"{case}_")
                amounts.append(f"{label} {human_value(row['stats']['median'], row['unit'])}")
        detail = ", ".join(amounts) or outcome["reason"]
        if amounts and outcome["status"] == "PARTIAL":
            detail += f" ({outcome['reason']})"
        print(f"{case:<18} {outcome['status']:<7} {outcome['seconds']:7.2f}s  {detail}")
    if report["stop"]:
        print(f"Run stopped: {describe(report['stop'])}")
    print(f"JSON saved to {path}")


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__,
                                     epilog=f"LLM inference is opt-in with run --llm ({llm.OPT_IN_COST}).\n\n"
                                            + AGENT_HELP,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--list", action="store_true", help="list tests and exit without opening a GPU")
    parser.add_argument("--json", action="store_true", help="print the --list catalogue as JSON")
    modes = parser.add_subparsers(dest="mode")
    check = modes.add_parser("check-module", help="check the reload plan before unbinding, without unloading")
    check.add_argument("module", choices=MODULES)
    capture = modes.add_parser("run", help="run tests and save a JSON capture",
                               epilog="Tests:\n" + test_list() + "\n\n" + AGENT_HELP,
                               formatter_class=argparse.RawDescriptionHelpFormatter)
    capture.add_argument("--out", "--output", dest="output", type=Path, default=Path("driver-bench.json"),
                         metavar="FILE", help="save the capture here (default: driver-bench.json)")
    capture.add_argument("--list", action="store_true", default=argparse.SUPPRESS, help="list tests and exit without opening a GPU")
    capture.add_argument("--json", action="store_true", default=argparse.SUPPRESS,
                         help="print the --list catalogue as JSON")
    capture.add_argument("--quick", action="store_true",
                         help="run 3 samples per test with a shorter deadline")
    capture.add_argument("--only", action="append", default=[], choices=TEST_HELP, metavar="NAME",
                         help="run only the named test (repeat to select several)")
    capture.add_argument("--skip", action="append", default=[], choices=TEST_HELP, metavar="NAME",
                         help="omit the named test (repeat to omit several, overrides --only and --llm)")
    capture.add_argument("--reps", "--repetitions", dest="repetitions", type=int, metavar="N",
                         help="samples per test and llama-bench stage (default: 10 full, 3 quick)")
    capture.add_argument("--timeout", type=float, metavar="S",
                         help="seconds per test, including repetitions (default: 120 full, 20 quick, "
                              "3600 per llama.cpp backend including downloads and builds)")
    selection = capture.add_mutually_exclusive_group()
    selection.add_argument("--device", type=int, default=0, metavar="N",
                           help="CUDA device index among visible GPUs (default: 0)")
    selection.add_argument("--pci-bdf", metavar="ID", help="select a PCI GPU by address, e.g. 0000:01:00.0 "
                           "(label only for --module-cycle)")
    capture.add_argument("--gpu-state", choices=("cold", "initialized", "unknown"), default="unknown",
                         help="record the known GPU state before the run (default: unknown)")
    capture.add_argument("--libcuda", type=Path, metavar="PATH",
                         help="load this CUDA driver library instead of looking up libcuda.so.1")
    capture.add_argument("--expect-module", choices=MODULES, help="stop if a different driver is loaded")
    capture.add_argument("--module-cycle", action="store_true",
                         help="measure one unload and reload of the driver in a disposable guest, alone and "
                         f"with all its GPUs unbound first (root and --yes). {MODULE_SCOPE}")
    capture.add_argument("--yes", action="store_true",
                         help="confirm you saved the PCI bindings, module name, srcversion, build ID and "
                         "parameters privately, excluded GPUs that must stay unbound and approve the cycle")
    capture.add_argument("--llm", action="store_true", help=f"opt in to llama.cpp inference ({llm.OPT_IN_COST})")
    capture.add_argument("--llama-bin", type=Path, metavar="DIR",
                         help="run an unverified local llama-bench and llama-completion or llama-cli from this directory")
    capture.add_argument("--allow-source-build", action="store_true",
                         help="with --llm, compile the pinned llama.cpp source (nvcc, CMake, several minutes) "
                              "if the downloaded CUDA binary does not support this GPU")
    capture.add_argument("--llm-model", type=Path, metavar="FILE",
                         help="use this GGUF instead of the pinned Qwen2.5-1.5B-Instruct Q4_K_M")
    capture.add_argument("--llm-backend", choices=("cuda", "vulkan", "both"), default="cuda",
                         help="run llama.cpp with CUDA (default), Vulkan, or both")
    capture.add_argument("--cache-dir", type=Path, metavar="DIR",
                         help="store downloads and builds here (default: $XDG_CACHE_HOME/nvdriver-bench "
                              "or ~/.cache/nvdriver-bench)")
    capture.add_argument("--offline", "--no-download", action="store_true",
                         help="use local llama.cpp files only and print the download URL for missing pinned files")
    diff = modes.add_parser("compare", help="print a Markdown comparison of two captures")
    diff.add_argument("a", type=Path, metavar="BASELINE", help="baseline JSON, usually the stock driver")
    diff.add_argument("b", type=Path, metavar="CANDIDATE", help="candidate JSON, usually nvdriver")
    sharing = modes.add_parser("report", help="write scrubbed Markdown and JSON for optional sharing")
    sharing.add_argument("a", type=Path, metavar="RUN", help="single run or comparison baseline JSON")
    sharing.add_argument("b", type=Path, metavar="CANDIDATE", nargs="?", help="optional candidate JSON")
    sharing.add_argument("--out-dir", type=Path, default=Path("."), help="destination directory (default: .)")
    sharing.add_argument("--field-report", action="store_true", help="also write a field report Benchmark section")
    sharing.add_argument("--result-link", metavar="TEXT", help="override the result.json link in --field-report")
    for mode in (diff, sharing):
        mode.add_argument("--min-effect", type=float, metavar="PCT", default=DEFAULT_MIN_EFFECT,
                          help="minimum median difference as a percentage of A (default: %(default)s)")
    args = parser.parse_args(argv)
    if args.list:
        return args
    if args.json:
        parser.error("--json requires --list")
    if args.mode is None:
        parser.error("choose run, check-module, compare or report, or use --list")
    if args.mode in ("compare", "report") and (not math.isfinite(args.min_effect) or args.min_effect < 0):
        parser.error("--min-effect must be a finite, nonnegative percentage")
    if args.mode == "run":
        if args.repetitions is None:
            args.repetitions = 3 if args.quick else 10
        args.llm_timeout = args.timeout if args.timeout is not None else 3600
        if args.timeout is None:
            args.timeout = 20 if args.quick else 120
        if args.repetitions <= 0 or not math.isfinite(args.timeout) or args.timeout <= 0:
            capture.error("--reps and --timeout must be positive")
        if not 0 <= args.device <= cuda.MAX_DEVICE_ORDINAL:
            capture.error(f"--device must be between 0 and {cuda.MAX_DEVICE_ORDINAL}")
        if args.pci_bdf:
            if not re.fullmatch(r"[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]", args.pci_bdf):
                capture.error("--pci-bdf requires dddd:bb:dd.f")
            args.pci_bdf = args.pci_bdf.lower()
        if args.module_cycle and (os.geteuid() != 0 or not args.yes):
            capture.error("--module-cycle requires root and explicit confirmation with --yes")
        if args.module_cycle and (args.llm or "llm" in args.only):
            capture.error("--module-cycle runs as root, so it cannot be combined with the LLM test. "
                          "Run them in separate invocations")
        if args.cache_dir is None and selection_reason(args, "llm") is None:
            try:
                cache = os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache"
            except RuntimeError:
                capture.error("cannot determine home directory for the LLM cache. "
                              "Set XDG_CACHE_HOME or use --cache-dir DIR")
            args.cache_dir = Path(cache) / "nvdriver-bench"
        for name in ("libcuda", "llama_bin", "llm_model", "cache_dir"):
            if (path := getattr(args, name)) is not None:
                setattr(args, name, path.expanduser().absolute())
        args.libcuda = str(args.libcuda) if args.libcuda else None
    return args


def save_report(path, report):
    save_text(path, json.dumps(report, indent=2, allow_nan=False) + "\n")


def save_text(path, text):
    # Replace the directory entry so an existing link cannot truncate another file.
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False, encoding="utf-8") as stream:
        pending = Path(stream.name)
        try:
            stream.write(text)
            stream.close()
            pending.replace(path)
        finally:
            pending.unlink(missing_ok=True)


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["_worker"]:
        case, device, bdf, reps, path, options = argv[1:]
        with Path(path).open("w") as output:
            worker(case, int(device), bdf, int(reps), output, json.loads(options))
        return 0

    args = parse_args(argv)
    if args.list:
        print(json.dumps(test_catalogue(), indent=2) if args.json else test_list())
        return 0
    try:
        if args.mode == "check-module":
            _, problem = module_reload_plan(args.module)
            if problem:
                print(f"driver_bench: {problem['code']}: {describe(problem)}", file=sys.stderr)
                return 1
            print("Reload plan checked. PCI bindings and active references are checked separately at unload.")
            return 0
        if args.mode == "compare":
            print(compare(loads(args.a.read_text()), loads(args.b.read_text()), args.min_effect), end="")
            return 0
        if args.mode == "report":
            write_sharing_report(args)
            return 0
        report = run(args)
        validate(report)
        save_report(args.output, report)
        print_summary(report, args.output)
    except (OSError, ValueError, TypeError, KeyError) as exc:
        print(f"driver_bench: {exc}", file=sys.stderr)
        return 1
    if report["interrupted"]:
        return 130
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
