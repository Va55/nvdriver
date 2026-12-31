#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Paired microbenchmark of the RMAPI global control-method fallback.

Run: python3 tools/bench_control_lookup.py BASE_REF
No GPU access or special host configuration is needed. Linux CPU affinity is
optional. Results measure only the fallback lookup, not complete RM dispatch.
"""
import argparse
import csv
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import re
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
TABLE = "src/nvidia/src/rmapi/control_table.rs"
LOOKUP = "src/nvidia/src/rmapi/control_lookup.rs"
SERVER = "src/nvidia/src/rmapi/server.rs"

HARNESS = r'''
#![allow(dead_code)]
mod rmapi {
    #[path = "../control_lookup.rs"]
    mod control_lookup;
    #[path = "../control_table.rs"]
    pub mod control_table;
    use control_table::{ControlMethod, METHODS};
    #[inline(never)]
    pub fn old(cmd: u32) -> Option<&'static ControlMethod> {
        METHODS.iter().find(|method| method.id == cmd)
    }
    #[inline(never)]
    pub fn new(cmd: u32) -> Option<&'static ControlMethod> {
        control_lookup::first_by_id(cmd)
    }
}
use rmapi::control_table::{ControlMethod, METHODS};
use std::{hint::black_box, time::Instant};
const N: usize = 250_000;
fn run(f: fn(u32) -> Option<&'static ControlMethod>, commands: &[u32]) -> (f64, u64) {
    let f = black_box(f);
    let mut digest = 0u64;
    let start = Instant::now();
    for i in 0..N {
        let result = f(black_box(commands[i % commands.len()]));
        digest = digest.wrapping_add(result.map_or(0, |m| {
            u64::from(m.id) ^ (u64::from(m.class) << 32) ^ u64::from(m.handler)
        }));
    }
    (
        start.elapsed().as_secs_f64() * 1e9 / N as f64,
        black_box(digest),
    )
}
fn main() {
    let n = METHODS.len();
    let mut mixed: Vec<u32> = METHODS.iter().map(|m| m.id).collect();
    mixed.extend([0, 1, u32::MAX]);
    let mut seed = 0x31415926u32;
    for i in (1..mixed.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        mixed.swap(i, seed as usize % (i + 1));
    }
    for &cmd in &mixed {
        assert_eq!(rmapi::old(cmd), rmapi::new(cmd));
    }
    let cases = [
        ("first", vec![METHODS[0].id]),
        ("early_7", vec![METHODS[7].id]),
        ("early_15", vec![METHODS[15].id]),
        ("early_31", vec![METHODS[31].id]),
        ("middle", vec![METHODS[n / 2].id]),
        ("last", vec![METHODS[n - 1].id]),
        ("miss", vec![u32::MAX]),
        ("mixed", mixed),
    ];
    for (name, commands) in cases {
        let _ = run(rmapi::old, &commands);
        let _ = run(rmapi::new, &commands);
        for rep in 0..9 {
            let (a, b) = if rep % 2 == 0 {
                let a = run(rmapi::old, &commands);
                let b = run(rmapi::new, &commands);
                (a, b)
            } else {
                let b = run(rmapi::new, &commands);
                let a = run(rmapi::old, &commands);
                (a, b)
            };
            assert_eq!(a.1, b.1);
            println!("{name},{rep},{:.4},{:.4},{}", a.0, b.0, a.1);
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


def linear_baseline(source):
    # Deliberately recognize only the known source layouts, not an arbitrary
    # Rust implementation. A GMC linear arm does not establish an R580 baseline.
    modern = re.findall(rb"^pub fn control_info_in\([^\n]*\{\n(.*?)^\}", source, re.M | re.S)
    legacy = re.findall(rb"^pub fn control_info\([^\n]*\{\n(.*?)^\}", source, re.M | re.S)
    functions = modern if b"pub fn control_info_in(" in source else legacy
    if len(functions) != 1:
        return False
    body = functions[0]
    if b"first_by_id" in body or b"match abi" in body:
        return False
    table = rb"t\.methods" if modern else rb"METHODS"
    pattern = rb"^    if let Some\(method\) = " + table + rb"\.iter\(\)\.find\(\|method\| method\.id == cmd\) \{\n        return Some\(method\);\n    \}"
    return len(re.findall(pattern, body, re.M)) == 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base_ref", help="Commit with the original linear fallback")
    parser.add_argument("--cpu", type=int)
    parser.add_argument("--no-affinity", action="store_true")
    args = parser.parse_args()
    if args.no_affinity:
        args.cpu = None
    else:
        allowed = os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
        if args.cpu is None:
            args.cpu = min(allowed) if allowed else None
        elif allowed is None or args.cpu not in allowed:
            parser.error("--cpu must be within the current process affinity mask")
    base = subprocess.check_output(
        ["git", "rev-parse", args.base_ref], cwd=ROOT, text=True, timeout=GIT_TIMEOUT
    ).strip()
    base_server = subprocess.check_output(
        ["git", "show", f"{base}:{SERVER}"], cwd=ROOT, timeout=GIT_TIMEOUT
    )
    if not linear_baseline(base_server):
        parser.error("baseline does not use the linear fallback under test")
    table = (ROOT / TABLE).read_bytes()
    if table != subprocess.check_output(
        ["git", "show", f"{base}:{TABLE}"], cwd=ROOT, timeout=GIT_TIMEOUT
    ):
        parser.error("control method tables differ; choose a matching baseline")
    lookup = (ROOT / LOOKUP).read_bytes()
    with tempfile.TemporaryDirectory(prefix="nvdriver-control-bench-") as tmp:
        work = Path(tmp)
        (work / "control_table.rs").write_bytes(table)
        (work / "control_lookup.rs").write_bytes(lookup)
        (work / "rmapi").mkdir()
        (work / "bench.rs").write_text(HARNESS)
        run_in_process_group([
            "rustc", "--edition", "2024", "-C", "opt-level=2",
            "-C", "overflow-checks=yes", "-C", "codegen-units=1",
            str(work / "bench.rs"), "-o", str(work / "bench"),
        ], cwd=ROOT, timeout=COMPILE_TIMEOUT)
        def pin():
            os.sched_setaffinity(0, {args.cpu})
        raw = subprocess.check_output(
            [str(work / "bench")], text=True,
            preexec_fn=pin if args.cpu is not None else None,
            timeout=BENCH_TIMEOUT,
        )
    groups = {}
    for name, rep, old, new, digest in csv.reader(io.StringIO(raw)):
        groups.setdefault(name, []).append({
            "pair": int(rep), "baseline_ns": float(old),
            "candidate_ns": float(new), "checksum": int(digest),
        })
    results = {}
    for name, pairs in groups.items():
        old = statistics.median(p["baseline_ns"] for p in pairs)
        new = statistics.median(p["candidate_ns"] for p in pairs)
        results[name] = {
            "baseline_median_ns": old, "candidate_median_ns": new,
            "candidate_latency_change_pct": (new / old - 1) * 100,
            "pairs": pairs,
        }
    print(json.dumps({
        "baseline": base, "table_sha256": hashlib.sha256(table).hexdigest(),
        "candidate_sha256": hashlib.sha256(lookup).hexdigest(),
        "architecture": platform.machine(), "cpu_model": cpu_model(), "cpu_affinity": args.cpu,
        "kernel_release": platform.release(),
        "rustc": subprocess.check_output(
            ["rustc", "--version"], cwd=ROOT, text=True, timeout=TOOL_TIMEOUT
        ).strip(),
        "operations_per_sample": 250000, "results": results,
    }, indent=2))


if __name__ == "__main__":
    main()
