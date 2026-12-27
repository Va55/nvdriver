#!/usr/bin/env python3
"""Compare the deterministic results of matched Tesla P4 CUDA guest runs."""

import argparse
from decimal import Decimal
import json
from pathlib import Path
import re


SEEDS = (317735713, 3630928240)
STEPS = ("nvidia-smi", *(f"native-hello-{seed}" for seed in SEEDS),
         "cuda-smoke", "cuda-parity", "cuda-llm")
CUDA_CHECKS = ("h2d_d2h_ok", "d2d_16m_ok", "cublas_ok", "cublaslt_ok", "cufft_ok",
               "curand_ok", "nvrtc_ok", "cusparse_ok", "cusolver_ok", "mp_ipc_ok", "ipc_event_ok")
LLM_DIGESTS = ("prefill_logits_digest", "decode_logits_digest", "kv_cache_digest", "mp_allreduce_digest")
LLM_TOKEN_COUNT, LLM_VOCAB_SIZE = 32, 2048


def unique(matches, description):
    values = list(matches)
    if len(values) != 1:
        raise ValueError(f"Expected one {description}, found {len(values)}")
    return values[0]

def reject_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate JSON key: {key}")
        result[key] = value
    return result

def reject_json_constant(value):
    raise ValueError(f"Invalid JSON constant: {value}")

def workload_json(lines, label):
    line = unique((line.lstrip() for line in lines if line.lstrip().startswith("{")), f"{label} JSON result")
    data = json.loads(line, object_pairs_hook=reject_duplicate_keys, parse_constant=reject_json_constant)
    if not isinstance(data, dict) or data.get("passed") is not True:
        raise ValueError(f"{label} did not report success")
    return data

def smoke_result(lines):
    def match(prefix, pattern):
        line = unique((line for line in lines if line.startswith(prefix)), prefix)
        found = re.fullmatch(pattern, line)
        if not found:
            raise ValueError(f"Malformed {prefix} line: {line}")
        return found.groups()
    if unique((line for line in lines if line.startswith(("SMOKE: PASS", "SMOKE: FAIL"))), "smoke status") != "SMOKE: PASS":
        raise ValueError("Smoke workload did not pass")
    (devices,) = match("SMOKE: devices=", r"SMOKE: devices=(\d+)")
    gpu = match("SMOKE: gpu=", r'SMOKE: gpu="([^"]+)" cc=(\d+\.\d+) smem_per_block=(\d+) memclock=(\d+(?:\.\d+)?) MHz buswidth=(\d+)')
    (capacity,) = match("SMOKE: totalGlobalMem=", r"SMOKE: totalGlobalMem=(\d+) MiB")
    versions = match("SMOKE: driver_api=", r"SMOKE: driver_api=(\d+) runtime=(\d+)")
    size, mismatches = match("SMOKE: vadd ", r"SMOKE: vadd n=(\d+) mismatches=(\d+) time=\d+(?:\.\d+)? ms \(\d+(?:\.\d+)? GB/s\)")
    rows, cols, expected, actual = match("SMOKE: sgemm ", r"SMOKE: sgemm (\d+)x(\d+) time=\d+(?:\.\d+)? ms \d+(?:\.\d+)? GFLOPS expect=(-?\d+(?:\.\d+)?) got=(-?\d+(?:\.\d+)?)")
    exp_val, got_val = Decimal(expected), Decimal(actual)
    if devices != "1" or gpu[:2] != ("Tesla P4", "6.1") or mismatches != "0" or min(int(size), int(rows), int(cols)) <= 0 or exp_val != got_val:
        raise ValueError("Smoke workload reported unexpected identity or results")
    normalized = "0" if got_val == 0 else format(got_val, "f").rstrip("0").rstrip(".") if got_val.as_tuple().exponent < 0 else format(got_val, "f")
    return {"gpu": gpu, "versions": versions, "vadd_elements": int(size),
            "sgemm": [int(rows), int(cols), normalized]}, int(capacity)


def parse_arm(path, arm):
    lines = Path(path).read_text(encoding="utf-8", errors="strict").splitlines()
    modes = [line for line in lines if line.startswith("P4_MODE=")]
    mode = re.fullmatch(rf"P4_MODE={arm} KERNEL=(\S+) BDF=([0-9a-f]{{4}}:[0-9a-f]{{2}}:[01][0-9a-f]\.[0-7])", unique(modes, "guest identity"))
    if not mode or mode[1] != "5.15.0-204-generic":
        raise ValueError(f"Unexpected {arm} guest identity or kernel")
    workload_set = unique((line.removeprefix("P4_WORKLOAD_SET=") for line in lines
                           if line.startswith("P4_WORKLOAD_SET=")), "P4_WORKLOAD_SET=")
    if workload_set != "cuda":
        raise ValueError(f"Unexpected workload set: {workload_set}")
    terminal = {}
    for marker in ("P4_CUDA_PASS", "P4_TEARDOWN_EXIT=0", "P4_GUEST_EXIT=0"):
        terminal[marker] = unique((i for i, line in enumerate(lines) if line == marker), marker)
    for field in ("P4_GUEST_EXIT=", "P4_TEARDOWN_EXIT="):
        unique((line for line in lines if line.startswith(field)), field)
    manifest = unique((line.removeprefix("P4_INPUTS_SHA256=") for line in lines
                       if line.startswith("P4_INPUTS_SHA256=")), "input manifest digest")
    if not re.fullmatch(r"[0-9a-f]{64}", manifest):
        raise ValueError("Invalid input manifest digest")

    step_markers = [(i, line) for i, line in enumerate(lines)
                    if line.startswith(("P4_STEP_BEGIN", "P4_STEP_END"))]
    if len(step_markers) != len(STEPS) * 2:
        raise ValueError(f"Expected {len(STEPS) * 2} step markers, found {len(step_markers)}")
    outputs = {}
    position = -1
    for index, label in enumerate(STEPS):
        begin, begin_line = step_markers[index * 2]
        end, end_line = step_markers[index * 2 + 1]
        if begin_line != f"P4_STEP_BEGIN {label}" or end_line != f"P4_STEP_END {label} rc=0" or not position < begin < end:
            raise ValueError(f"Failed, unexpected, or out-of-order step {label}")
        outputs[label] = lines[begin + 1:end]
        position = end
    if not (position < terminal["P4_CUDA_PASS"] < terminal["P4_TEARDOWN_EXIT=0"] < terminal["P4_GUEST_EXIT=0"]):
        raise ValueError("Terminal markers must follow all workload steps in order")

    nvml_line = unique((line for line in outputs["nvidia-smi"] if line.strip()), "NVML CSV row")
    nvml_match = re.fullmatch(r"(Tesla P4), (580\.178\.04), (\d+) MiB", nvml_line)
    if not nvml_match:
        raise ValueError(f"Unexpected NVML CSV row: {nvml_line}")
    nvml = nvml_match.groups()
    hello = []
    for seed in SEEDS:
        name = f"native-hello-{seed}"
        data = workload_json(outputs[name], name)
        if data.get("seed") != seed or data.get("verified_words") != 64 or data.get("context_destroyed") is not True:
            raise ValueError(f"Missing seed, word count or context destroy evidence in {name}")
        hello.append(data)
    smoke, smoke_mib = smoke_result(outputs["cuda-smoke"])
    parity = workload_json(outputs["cuda-parity"], "cuda-parity")
    digests = parity.get("kernel_digests", [])
    if (any(parity.get(key) is not True for key in CUDA_CHECKS)
            or parity.get("ipc_unsupported") is not False or not isinstance(digests, list)
            or len(digests) != 4 or any(not re.fullmatch(r"0x[0-9a-f]{8}", str(d)) for d in digests)):
        raise ValueError("Missing CUDA copy, library, IPC or kernel results")
    total = parity.pop("total_mem", None)
    if type(total) is not int or total <= 0:
        raise ValueError("Invalid CUDA total memory")
    llm = workload_json(outputs["cuda-llm"], "cuda-llm")
    tokens = llm.get("generated_tokens")
    if (llm.get("workload") != "nvcc_llama_4layer_llm_engine_parity"
            or type(llm.get("device_count")) is not int or llm.get("device_count") != 1
            or type(llm.get("tp_gpus")) is not int or llm.get("tp_gpus") != 1
            or llm.get("mp_all_gpus_synced") is not True
            or not isinstance(tokens, list) or len(tokens) != LLM_TOKEN_COUNT
            or any(type(token) is not int or not 0 <= token < LLM_VOCAB_SIZE for token in tokens)
            or any(not re.fullmatch(r"0x[0-9a-f]{16}", str(llm.get(key))) for key in LLM_DIGESTS)):
        raise ValueError("Missing single-GPU LLM output or synchronization")
    return {"guest_bdf": mode[2], "input_manifest_sha256": manifest, "nvml_identity": nvml[:2],
            "native_hello": hello, "smoke": smoke, "cuda_parity": parity, "llm": llm}, {
                "nvml_mib": int(nvml[2]), "cuda_smoke_mib": smoke_mib, "cuda_driver_bytes": total}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock_log")
    parser.add_argument("rust_log")
    args = parser.parse_args()
    try:
        stock, stock_memory = parse_arm(args.stock_log, "stock")
        rust, rust_memory = parse_arm(args.rust_log, "rust")
    except (OSError, ValueError) as error:
        parser.exit(1, f"Invalid comparison input: {error}\n")
    differences = {key: {"stock": stock[key], "rust": rust[key]} for key in stock if stock[key] != rust[key]}
    memory = {key: {"stock": stock_memory[key], "rust": rust_memory[key],
                    "rust_minus_stock": rust_memory[key] - stock_memory[key]} for key in stock_memory}
    capacity_equal = stock_memory == rust_memory
    print(json.dumps({"compute_match": not differences, "capacity_match": capacity_equal,
                      "full_match": not differences and capacity_equal, "differences": differences,
                      "memory": memory, "stock_results": stock}, indent=2, sort_keys=True, allow_nan=False))
    return 1 if differences else 0


if __name__ == "__main__":
    raise SystemExit(main())
