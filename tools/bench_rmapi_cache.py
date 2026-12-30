#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Paired CPU microbenchmark of the actual RMAPI ControlCache::get implementations.

Run from any directory: python3 tools/bench_rmapi_cache.py BASE_REF
Requires git, Python 3 and the pinned Rust toolchain. No GPU access.
Linux CPU affinity is used when available; no CPU or GPU model is required.
Results are nanoseconds per cache call, not end-to-end driver measurements.
"""
import argparse
import csv
import io
import hashlib
import json
import math
import os
import platform
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile

_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
    sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import (  # noqa: E402
    BENCH_TIMEOUT,
    COMPILE_TIMEOUT,
    GIT_TIMEOUT,
    TOOL_TIMEOUT,
    run_in_process_group,
)

ROOT = Path(__file__).resolve().parents[1]
CACHE = "src/nvidia/src/rmapi/cache.rs"
RUSTC_FLAGS = ["--edition", "2024", "-C", "opt-level=2",
               "-C", "overflow-checks=yes", "-C", "codegen-units=1"]

HARNESS = r'''
#![allow(dead_code)]
mod rmapi { #[path="../control_table.rs"] pub mod control_table; }
#[path="baseline.rs"] mod baseline;
#[path="candidate.rs"] mod candidate;
use rmapi::control_table::ControlMethod;
use std::{hint::black_box, time::Instant};
const N: usize = 2_000_000;
fn method(i: u32) -> ControlMethod {
    ControlMethod { class: 0, id: 0x2000 + i, flags: 0x408, access_right: 0, param_size: 16, handler: 0 }
}
macro_rules! run {
 ($module:ident, $f:ident) => {
    #[inline(never)]
    fn $f(kind: usize, methods: &[ControlMethod]) -> (f64, u64) {
        let mut cache = $module::ControlCache::new();
        for (i, m) in methods.iter().take(48).enumerate() {
            assert!(cache.set(0, m, &[i as u8; 16]));
        }
        let mut out = [0u8;16];
        let mut sum = 0u64;
        let start = Instant::now();
        for i in 0..N {
            let j = match kind { 0 => 0, 1 => 23, 2 => 47, 3 => 48, _ => (i.wrapping_mul(17)) % 49 };
            let hit = black_box(&cache).get(0, black_box(&methods[j]), false, black_box(&mut out));
            sum = sum.wrapping_add(u64::from(hit) * (u64::from(out[0])+1));
        }
        (start.elapsed().as_secs_f64() * 1e9 / N as f64, black_box(sum))
    }
 }
}
run!(baseline, old);
run!(candidate, new);
fn main() {
    let methods: Vec<_> = (0..49).map(method).collect();
    let names = ["first", "middle", "last", "miss", "mixed"];
    for (k, name) in names.iter().enumerate() {
        let _ = old(k,&methods); let _ = new(k,&methods);
        for rep in 0..9 {
            let (a,b) = if rep%2==0 { let a=old(k,&methods); let b=new(k,&methods); (a,b) } else { let b=new(k,&methods); let a=old(k,&methods); (a,b) };
            assert_eq!(a.1,b.1);
            println!("{name},{rep},{:.4},{:.4},{}",a.0,b.0,a.1);
        }
    }
}
'''

def cpu_model():
    """Best-effort CPU identity without hostnames or hardware serial numbers."""
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            key, sep, value = line.partition(":")
            if sep and key.strip().lower() in {"model name", "hardware", "cpu model"}:
                if value.strip():
                    return value.strip()
    except OSError:
        pass
    return platform.processor() or "unavailable"


def parse_samples(raw):
    seen = {name: set() for name in ("first", "middle", "last", "miss", "mixed")}
    groups = {}
    for name, rep, old, new, checksum in csv.reader(io.StringIO(raw)):
        pair, baseline, candidate, checksum = int(rep), float(old), float(new), int(checksum)
        if name not in seen or pair not in range(9) or pair in seen[name]:
            raise ValueError(f"unexpected or duplicate sample: {name} pair {pair}")
        if not all(math.isfinite(value) and value > 0 for value in (baseline, candidate)):
            raise ValueError(f"invalid timing: {name} pair {pair}")
        pairs = groups.setdefault(name, [])
        if pairs and pairs[0]["checksum"] != checksum:
            raise ValueError(f"inconsistent checksum: {name} pair {pair}")
        pairs.append({"pair": pair, "baseline_ns": baseline,
                      "candidate_ns": candidate, "checksum": checksum})
        seen[name].add(pair)
    if any(len(indices) != 9 for indices in seen.values()):
        raise ValueError("expected nine pairs for each RMAPI cache case")
    return groups


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base_ref", help="Commit containing the baseline cache implementation")
    allowed = os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
    parser.add_argument("--cpu", type=int, default=min(allowed) if allowed else None)
    parser.add_argument("--no-affinity", action="store_true", help="Do not pin the benchmark")
    args = parser.parse_args()
    if args.no_affinity:
        args.cpu = None
    if args.cpu is not None and (allowed is None or args.cpu not in allowed):
        parser.error("--cpu must be in the current process affinity mask")
    base = subprocess.check_output(
        ["git", "rev-parse", args.base_ref], cwd=ROOT, text=True, timeout=GIT_TIMEOUT
    ).strip()
    with tempfile.TemporaryDirectory(prefix="nvdriver-cache-bench-") as tmp:
        work = Path(tmp)
        (work / "baseline.rs").write_bytes(subprocess.check_output(
            ["git", "show", f"{base}:{CACHE}"], cwd=ROOT, timeout=GIT_TIMEOUT
        ))
        candidate = (ROOT / CACHE).read_bytes()
        (work / "candidate.rs").write_bytes(candidate)
        table = "src/nvidia/src/rmapi/control_table.rs"
        candidate_table = (ROOT / table).read_bytes()
        baseline_table = subprocess.check_output(
            ["git", "show", f"{base}:{table}"], cwd=ROOT, timeout=GIT_TIMEOUT
        )
        if baseline_table != candidate_table:
            parser.error("control table changed; choose a baseline with the same table")
        (work / "control_table.rs").write_bytes(candidate_table)
        (work / "rmapi").mkdir()
        (work / "bench.rs").write_text(HARNESS)
        # Invoke rustc from the repository so rustup uses its pinned toolchain.
        run_in_process_group([
            "rustc", *RUSTC_FLAGS,
            str(work / "bench.rs"), "-o", str(work / "bench")
        ], cwd=ROOT, timeout=COMPILE_TIMEOUT)
        def pin():
            os.sched_setaffinity(0, {args.cpu})
        raw = subprocess.check_output(
            [str(work / "bench")], text=True,
            preexec_fn=pin if args.cpu is not None else None,
            timeout=BENCH_TIMEOUT,
        )
    try:
        groups = parse_samples(raw)
    except ValueError as error:
        parser.error(str(error))
    results = {}
    for name, pairs in groups.items():
        old = statistics.median(p["baseline_ns"] for p in pairs)
        new = statistics.median(p["candidate_ns"] for p in pairs)
        results[name] = {
            "baseline_median_ns": old, "candidate_median_ns": new,
            "candidate_latency_change_pct": (new / old - 1) * 100,
            "pairs": pairs
        }
    print(json.dumps({
        "baseline": base,
        "candidate_cache_sha256": hashlib.sha256(candidate).hexdigest(),
        "control_table_sha256": hashlib.sha256(candidate_table).hexdigest(),
        "harness_sha256": hashlib.sha256(HARNESS.encode("utf-8")).hexdigest(),
        "benchmark_script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "invocation": ["python3", "tools/bench_rmapi_cache.py", *sys.argv[1:]],
        "rustc_flags": RUSTC_FLAGS,
        "architecture": platform.machine(),
        "cpu_model": cpu_model(),
        "cpu_affinity": args.cpu,
        "kernel_release": platform.release(),
        "rustc": subprocess.check_output(
            ["rustc", "--version"], cwd=ROOT, text=True, timeout=TOOL_TIMEOUT
        ).strip(),
        "operations_per_sample": 2000000, "results": results
    }, indent=2))


if __name__ == "__main__":
    main()
