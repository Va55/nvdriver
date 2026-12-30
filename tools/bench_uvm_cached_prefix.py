#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Mock contiguity benchmark. No kernel/GPU timing or mapping claims."""
import argparse
import json
import math
import os
import pathlib
import subprocess
import sys
import tempfile

_TOOLS_DIR = str(pathlib.Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
    sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import BENCH_TIMEOUT, COMPILE_TIMEOUT, GIT_TIMEOUT, TOOL_TIMEOUT, run_in_process_group  # noqa: E402


def collect_case(mode, pair_count, sample):
    pairs = []
    locks = {}
    for index in range(pair_count):
        pair = {}
        sides = ('baseline', 'candidate') if index % 2 == 0 else ('candidate', 'baseline')
        for side in sides:
            result = sample(mode, side)
            label = f'{mode} pair {index + 1} {side}'
            timings = result.get('ns')
            # The Rust harness emits exactly three measured batches per process.
            if not isinstance(timings, list) or len(timings) != 3 or not all(
                type(value) in (int, float) and math.isfinite(value) and value > 0
                for value in timings
            ):
                raise ValueError(f'{label}: expected three finite positive timings')
            count = result.get('locks')
            if type(count) is not int or count < 0:
                raise ValueError(f'{label}: expected a nonnegative lock count')
            if locks.setdefault(side, count) != count:
                raise ValueError(f'{label}: lock count changed from {locks[side]} to {count}')
            pair[side] = timings
        pairs.append(pair)
    return {'mode': mode, 'locks': locks, 'pairs': pairs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pairs', type=int, default=16)
    args = parser.parse_args()
    if args.pairs < 16 or args.pairs % 2:
        parser.error('at least 16 balanced pairs')
    root = pathlib.Path(__file__).resolve().parents[1]
    # Inherit one allowed CPU; never change clocks or host-wide affinity.
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with tempfile.TemporaryDirectory() as directory:
        exe = pathlib.Path(directory) / 'bench'
        run_in_process_group(
            ['rustc', '--edition', '2024', '-O', '-C', 'overflow-checks=yes',
             str(root / 'tools/bench_uvm_cached_prefix.rs'), '-o', str(exe)],
            timeout=COMPILE_TIMEOUT,
        )

        def sample(mode, side):
            return json.loads(subprocess.check_output(
                [str(exe), mode, side], text=True, timeout=BENCH_TIMEOUT,
            ))

        modes = ('warm', 'cold_first', 'cold_late', 'all_cold', 'cold_pair',
                 'cold_sparse', 'bad_first', 'bad_late', 'null_first')
        cases = [collect_case(mode, args.pairs, sample) for mode in modes]
        print(json.dumps({
            'base': subprocess.check_output(
                ['git', 'merge-base', 'HEAD', 'origin/master'], cwd=root, text=True, timeout=GIT_TIMEOUT,
            ).strip(),
            'candidate_head': subprocess.check_output(
                ['git', 'rev-parse', 'HEAD'], cwd=root, text=True, timeout=GIT_TIMEOUT,
            ).strip(),
            'cpu': cpu,
            'rustc': subprocess.check_output(['rustc', '--version'], text=True, timeout=TOOL_TIMEOUT).strip(),
            'cases': cases,
            'scope': 'Same executable legacy loop vs actual new core helper; std::Mutex, cold DMA mapping '
                     'simulated, 20ms calibrated batches; no GPU or kernel mutex speed claim.',
        }, indent=2))


if __name__ == '__main__':
    main()
