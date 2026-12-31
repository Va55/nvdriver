"""Worker for the explicit nvdriver_status PCIe counter query."""

import ctypes as C
import json
import subprocess
import sys
import time
import warnings
from contextlib import suppress
from pathlib import Path

import nvdriver_status as status

NVML_NOT_SUPPORTED = 3
NVML_NO_PERMISSION = 4
NVML_GPU_IS_LOST = 15
NVML_TIMEOUT = 10
NVML_VOLATILE = 0
NVML_DEVICE_MEMORY = 2
QUERIES = {
    "pcie_tx": ("nvmlDeviceGetPcieThroughput", (0,), C.c_uint, "KiB/s"),
    "pcie_rx": ("nvmlDeviceGetPcieThroughput", (1,), C.c_uint, "KiB/s"),
    "pcie_replay": ("nvmlDeviceGetPcieReplayCounter", (), C.c_uint, "events"),
    "dram_ecc_corrected": ("nvmlDeviceGetMemoryErrorCounter", (0, NVML_VOLATILE, NVML_DEVICE_MEMORY),
                           C.c_ulonglong, "events"),
    "dram_ecc_uncorrected": ("nvmlDeviceGetMemoryErrorCounter", (1, NVML_VOLATILE, NVML_DEVICE_MEMORY),
                             C.c_ulonglong, "events"),
}


def _failure(state, *, code=None):
    return [state, None, code]


def _nvml_failure(code):
    return _failure({NVML_NOT_SUPPORTED: "unsupported", NVML_NO_PERMISSION: "denied",
                     NVML_GPU_IS_LOST: "removed", NVML_TIMEOUT: "timed_out"}.get(code, "unavailable"),
                    code=code)


def _query(nvml, handle, function, selectors, output_type):
    read = getattr(nvml, function, None)
    if read is None:
        return _failure("unsupported")
    read.argtypes = [C.c_void_p, *([C.c_uint] * len(selectors)), C.POINTER(output_type)]
    value = output_type()
    code = read(handle, *selectors, C.byref(value))
    if code:
        return _nvml_failure(code)
    if value.value > status.MAX_JSON_INTEGER:
        return _failure("malformed")
    return ["valid", value.value, None]


def _read_nvml(bdf):
    try:
        nvml = C.CDLL("libnvidia-ml.so.1")
        initialize = nvml.nvmlInit_v2
        shutdown = nvml.nvmlShutdown
        lookup = nvml.nvmlDeviceGetHandleByPciBusId_v2
    except (OSError, AttributeError):
        return dict.fromkeys(QUERIES, _failure("unavailable"))
    initialize.argtypes = shutdown.argtypes = []
    lookup.argtypes = [C.c_char_p, C.POINTER(C.c_void_p)]
    code = initialize()
    if code:
        return dict.fromkeys(QUERIES, _nvml_failure(code))
    try:
        handle = C.c_void_p()
        code = lookup(bdf.encode("ascii"), C.byref(handle))
        if code or not handle.value:
            return dict.fromkeys(QUERIES, _nvml_failure(code) if code else _failure("unavailable"))
        return {name: _query(nvml, handle, function, selectors, output_type)
                for name, (function, selectors, output_type, _) in QUERIES.items()}
    finally:
        shutdown()


def _run_worker(command, *, timeout):
    # Popen.__exit__ waits indefinitely, even after a communicate timeout.
    proc = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, text=True, close_fds=True)
    finished = False
    try:
        stdout, _ = proc.communicate(timeout=timeout)
        finished = True
        return subprocess.CompletedProcess(command, proc.returncode, stdout)
    except (subprocess.TimeoutExpired, OSError, ValueError) as error:
        # Drop the traceback's references to the child before releasing it.
        failure = error.with_traceback(None)
    finally:
        if not finished:
            with suppress(OSError):
                proc.kill()
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                with suppress(OSError):
                    pipe.close()
        if not finished:
            # A driver lock can keep the task in uninterruptible sleep after SIGKILL.
            with suppress(subprocess.TimeoutExpired, OSError):
                proc.wait(timeout=0.2)
            if proc.returncode is None:
                # CPython warns before its nonblocking poll and deferred reap.
                with warnings.catch_warnings():
                    warnings.filterwarnings("ignore", f"subprocess {proc.pid} is still running", ResourceWarning)
                    del proc
    raise failure


def observe_pcie_counters(bdf, sysfs=status.SYSFS, *, runner=_run_worker):
    """Read NVML counters on a bound Quadro GV100 (0x1dba) or Tesla V100 PCIe 16 GiB (0x1db4)."""
    def read():
        try:
            result = runner([sys.executable, "-B", str(Path(__file__).resolve()), bdf], timeout=5)
            if result.returncode == 0:
                rows = json.loads(result.stdout)
                if (isinstance(rows, dict) and rows.keys() == QUERIES.keys()
                        and all(isinstance(row, list) and len(row) == 3 for row in rows.values())):
                    return "valid", rows, None
        except subprocess.TimeoutExpired:
            return "timed_out", None, None
        except (OSError, ValueError, subprocess.CalledProcessError):
            pass
        return "unavailable", None, None

    gap, readings, error_name = status.read_gv100_worker(bdf, sysfs, read)
    observed_at_ns = time.monotonic_ns() - status.OBSERVATION_ORIGIN_NS
    samples = {}
    for name, (function, _, _, unit) in QUERIES.items():
        state, value, code = readings[name] if readings is not None else _failure(gap)
        sample = status.sample_record(bdf, f"nvml/{function}", unit, state, value,
                                       error_name, sysfs, observed_at_ns)
        if code is not None:
            sample["nvml_status"] = code
        samples[name] = sample
    return samples


if __name__ == "__main__":
    if len(sys.argv) != 2 or not status.BDF.fullmatch(sys.argv[1]):
        sys.exit(2)
    print(json.dumps(_read_nvml(sys.argv[1])))
