#!/usr/bin/env python3
"""Offline unit and C-build tests for tools/ioctl_capture/{nv_ioctl_capture.c,replay_diff.py}."""

from __future__ import annotations

import io
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "ioctl_capture"))

import replay_diff  # noqa: E402

SUBPROCESS_TIMEOUT = 120


def _run(
    cmd: list[str], *, check: bool = False, timeout: float = SUBPROCESS_TIMEOUT, **kwargs: object
) -> subprocess.CompletedProcess[object]:
    return subprocess.run(cmd, check=check, timeout=timeout, **kwargs)


def _group_capture_controls(json_path: Path) -> Counter[tuple[int, int, int]]:
    data = json.loads(json_path.read_text(encoding="utf-8"))
    counts: Counter[tuple[int, int, int]] = Counter()
    for steps in data["workloads"].values():
        for step in steps:
            if step.get("kind") == "control":
                counts[(int(step["cmd"]), int(step["size"]), int(step["status"]))] += 1
    return counts


def _diff_controls_tsv(json_path: Path, tsv_path: Path) -> list[str]:
    expected = _group_capture_controls(json_path)
    actual: dict[tuple[int, int, int], int] = {}
    mismatches: list[str] = []

    for lineno, raw in enumerate(tsv_path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 4:
            mismatches.append(f"line {lineno}: expected 4 tab-separated columns, got {len(cols)}: {raw!r}")
            continue
        cmd = int(cols[0], 0)
        size = int(cols[1], 0)
        status = int(cols[2], 0)
        count = int(cols[3], 0)
        key = (cmd, size, status)
        if key in actual:
            mismatches.append(
                f"duplicate row at line {lineno}: cmd=0x{cmd:x} size={size} status=0x{status:x}"
            )
            continue
        actual[key] = count

    for key in sorted(set(expected) | set(actual)):
        exp_count = expected.get(key, 0)
        act_count = actual.get(key, 0)
        if exp_count != act_count:
            cmd, size, status = key
            mismatches.append(
                f"cmd=0x{cmd:x} size={size} status=0x{status:x}: expected count={exp_count}, actual count={act_count}"
            )
    return mismatches


def _make_rm_control_record(dev: str, cmd: int, size: int, status: int) -> dict:
    # NVOS54_PARAMETERS: hClient(0), hObject(4), cmd(8), flags(12), params(16..24), paramsSize(24), status(28)
    buf = struct.pack("<IIIIQII", 1, 2, cmd, 0, 0, size, status)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2A
    return {
        "seq": 0,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2a",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


def _make_rm_alloc_48_record(dev: str, cls: int, size: int, status: int) -> dict:
    # NVOS64_PARAMETERS (48 bytes): hRoot, hParent, hNew, hClass, pAllocParms, pRights, paramsSize, flags, status, pad
    buf = struct.pack("<IIIIQQIIII", 1, 2, 3, cls, 0, 0, size, 0, status, 0)
    req = (3 << 30) | (len(buf) << 16) | (0x46 << 8) | 0x2B
    return {
        "seq": 1,
        "tid": 1,
        "dev": dev,
        "request": hex(req),
        "nr": "0x2b",
        "rc": 0,
        "errno": 0,
        "in": buf.hex(),
        "out": buf.hex(),
    }


class IoctlCaptureTests(unittest.TestCase):
    def test_event_payload_masks_only_opaque_data(self) -> None:
        masks = replay_diff.load_field_masks()
        for cls in (0x05, 0x79):
            stock = dict(kind="alloc", status=0, pout="00" * 24, **{"class": cls})
            ours = dict(stock, pout="00" * 16 + "ff" * 8)
            self.assertEqual(replay_diff.compare_step_payload(stock, ours, masks), (16, 16, [], []))
            ours["pout"] = "00" * 15 + "ff" * 9
            compared, matched, diffs, volatile = replay_diff.compare_step_payload(stock, ours, masks)
            self.assertEqual((compared, matched, volatile), (16, 15, []))
            self.assertEqual([diff["offset"] for diff in diffs], [15])

    def test_capture_implicit_event_params(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            source = root / "events.c"
            source.write_text("""
#include "nv_ioctl_capture.c"

ssize_t readlink(const char *path, char *buf, size_t n) {
    (void)path;
    return snprintf(buf, n, "/dev/nvidiactl");
}
static int reply(int fd, unsigned long req, ...) {
    (void)fd;
    (void)req;
    va_list ap;
    va_start(ap, req);
    unsigned char *top = va_arg(ap, void *);
    va_end(ap);
    uint64_t ptr;
    memcpy(&ptr, top + 16, 8);
    if (ptr) *(unsigned char *)(uintptr_t)ptr = 0xa5;
    return 0;
}
static void alloc(unsigned size, uint32_t cls, uint32_t len, uint64_t ptr) {
    unsigned char top[48] = {0};
    if (ptr) *(unsigned char *)(uintptr_t)ptr = 0x5a;
    memcpy(top + 12, &cls, 4);
    memcpy(top + 16, &ptr, 8);
    memcpy(top + (size == 48 ? 32 : 24), &len, 4);
    ioctl(7, (size << 16) | ('F' << 8) | 0x2b, (void *)top);
}
int main(void) {
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = reply;
    unsigned char params[64];
    memset(params, 0x5a, sizeof params);
    uint64_t ptr = (uintptr_t)params;
    alloc(32, 0x05, 0, ptr);
    alloc(48, 0x79, 0, ptr);
    alloc(48, 0x79, 4, ptr);
    alloc(48, 0x80, 0, ptr);
    alloc(48, 0x05, 0, 0);
}
""")
            probe = root / "events"
            _run(["gcc", "-Wall", "-Wextra", "-Werror", "-I", str(ROOT / "tools/ioctl_capture"),
                            "-o", str(probe), str(source), "-ldl", "-pthread"], check=True)
            trace = root / "events.jsonl"
            _run([str(probe)], env=dict(os.environ, NV_CAPTURE_OUT=str(trace)), check=True)
            rows = [json.loads(line) for line in trace.read_text().splitlines()]
            for field, first in (("pin", "5a"), ("pout", "a5")):
                block = first + "5a" * 23
                self.assertEqual([row.get(field) for row in rows], [block, block, block[:8], first + "5a" * 55, None])

    def test_nested_parameter_snapshot_requires_full_reads(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            source = root / "nested.c"
            source.write_text("""
#include "nv_ioctl_capture.c"
#include <sys/mman.h>

ssize_t readlink(const char *path, char *buf, size_t n) {
    (void)path;
    return snprintf(buf, n, "/dev/nvidiactl");
}
static unsigned char nested[16];
static unsigned char *asym_page;
static size_t asym_len;
static int asym_mode;
static int touch_nested;
static int reply(int fd, unsigned long req, ...) {
    (void)fd;
    (void)req;
    if (touch_nested) nested[0] = 0x22;
    if (asym_mode == 1 && mprotect(asym_page, asym_len, PROT_NONE) != 0) return -1;
    if (asym_mode == 2 && mprotect(asym_page, asym_len, PROT_READ | PROT_WRITE) != 0) return -1;
    return 0;
}
static void run_list(uint32_t cmd, uint32_t count, uint64_t nested_ptr, uint32_t len) {
    unsigned char top[32] = {0};
    unsigned char params[24] = {0};
    uint64_t ptr = (uintptr_t)params;
    memcpy(top + 8, &cmd, 4);
    memcpy(top + 16, &ptr, 8);
    memcpy(top + 24, &len, 4);
    memcpy(params + 0, &count, 4);
    memcpy(params + 8, &nested_ptr, 8);
    if (ioctl(7, (32U << 16) | ('F' << 8) | 0x2a, top) != 0) {
        fputs("nested control ioctl failed", stderr);
        exit(5);
    }
}
static void run_control(uint64_t nested_ptr) {
    run_list(0x801104, 2, nested_ptr, 16);
}
int main(void) {
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = reply;
    memset(nested, 0x11, sizeof nested);
    touch_nested = 1;
    run_control((uintptr_t)nested);
    touch_nested = 0;
    run_control(0);
    long ps = sysconf(_SC_PAGESIZE);
    if (ps <= 0) return 1;
    size_t page = (size_t)ps;
    unsigned char *pages = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pages == MAP_FAILED) return 1;
    if (mprotect(pages + page, page, PROT_NONE) != 0) return 2;
    memset(pages + page - 4, 0x33, 4);
    run_control((uintptr_t)(pages + page - 4));
    /* Readable before the ioctl, unreadable after (reply() seals the page). */
    asym_len = page;
    asym_page = mmap(NULL, page, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (asym_page == MAP_FAILED) return 3;
    memset(asym_page, 0x11, 16);
    asym_mode = 1;
    run_control((uintptr_t)asym_page);
    /* Unreadable before the ioctl, readable after (reply() unseals the page). */
    if (mprotect(asym_page, page, PROT_NONE) != 0) return 4;
    asym_mode = 2;
    run_control((uintptr_t)asym_page);
    asym_mode = 0;
    unsigned char list[0x4a * 8] = {0};
    run_list(0x801104, 1, (uintptr_t)list, 24);
    run_list(0x801104, 0x3f, (uintptr_t)list, 16);
    run_list(0x801104, 0x40, (uintptr_t)list, 16);
    run_list(0x20800101, 0x49, (uintptr_t)list, 16);
    run_list(0x20800101, 0x4a, (uintptr_t)list, 16);
    return 0;
}
""")
            probe = root / "nested"
            _run(["gcc", "-Wall", "-Wextra", "-Werror", "-I",
                            str(ROOT / "tools/ioctl_capture"), "-o", str(probe),
                            str(source), "-ldl", "-pthread"], check=True)
            for abi in ("", "580", "620"):
                trace = root / f"nested-{abi}.jsonl"
                env = dict(os.environ, NV_CAPTURE_OUT=str(trace), NV_CAPTURE_UVM_ABI=abi)
                _run([str(probe)], env=env, check=True)
                rows = [json.loads(line) for line in trace.read_text().splitlines()]
                self.assertEqual(len(rows), 10)
                full, null, partial, after, before, wrong_size, gr, gr_over, gpu, gpu_over = rows
                self.assertEqual(full["pin2"], "11" * 16)
                self.assertEqual(full["pout2"], "22" + "11" * 15)
                for key in ("pin2", "pout2"):
                    for row in (null, partial, after, before, wrong_size, gr_over, gpu_over):
                        self.assertNotIn(key, row)
                    for row, count in ((gr, 0x3f), (gpu, 0x49)):
                        if abi == "620":
                            self.assertEqual(row[key], "00" * (8 * count))
                        else:
                            self.assertNotIn(key, row)

    def test_multi_gpu_node_kind_and_step_decoding(self) -> None:
        self.assertEqual(replay_diff.node_kind("/dev/nvidiactl"), "ctl")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia0"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia7"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-rmapi-gpu3"), "gpu")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-uvm"), "uvm")
        self.assertEqual(replay_diff.node_kind("/dev/nvidia-rs-uvm"), "uvm")

        ctrl = replay_diff.step_of(_make_rm_control_record("/dev/nvidia3", 0x20800101, 16, 0))
        self.assertEqual(ctrl, {"kind": "control", "cmd": 0x20800101, "size": 16, "status": 0})

        alloc = replay_diff.step_of(_make_rm_alloc_48_record("/dev/nvidia-rs-rmapi-gpu5", 0x40, 128, 0))
        self.assertEqual(alloc, {"kind": "alloc", "class": 0x40, "size": 128, "status": 0})

    def test_cli_golden_diff_and_error_guards(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            raw = root / "sample.jsonl"
            recs = [
                _make_rm_control_record("/dev/nvidia1", 0x20800101, 16, 0),
                _make_rm_alloc_48_record("/dev/nvidia1", 0x40, 128, 0),
            ]
            raw.write_text("\n".join(json.dumps(r) for r in recs) + "\n")
            golden = root / "golden.json"
            baseline = root / "baseline.json"

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["golden", str(raw), "-o", str(golden)])
            self.assertEqual(rc, 0)

            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw)])
            self.assertEqual(rc, 0)

            # --update-baseline without --baseline fails cleanly with exit 2.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "sample", str(raw), "--update-baseline"])
            self.assertEqual(rc, 2)
            self.assertIn("--baseline", err.getvalue())

            # Unknown workload fails cleanly with exit 1 instead of KeyError.
            err = io.StringIO()
            with redirect_stderr(err):
                rc = replay_diff.main(["diff", str(golden), "missing", str(raw)])
            self.assertEqual(rc, 1)
            self.assertIn("not found", err.getvalue())

            # Baseline write/read round-trip.
            with redirect_stdout(io.StringIO()):
                rc = replay_diff.main(
                    ["diff", str(golden), "sample", str(raw), "--baseline", str(baseline), "--update-baseline"]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(baseline.read_text()), [])

    def test_baseline_counts_new_and_fixed_occurrences(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            raw = root / "candidate.jsonl"
            golden = root / "golden.json"
            baseline = root / "baseline.json"
            good = _make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, 0)
            bad = _make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, 0x56)
            steps = [replay_diff.step_of(good)] * 3
            golden.write_text(json.dumps({"workloads": {"sample": steps}}))
            args = ["diff", str(golden), "sample", str(raw), "--baseline", str(baseline)]

            raw.write_text("\n".join(map(json.dumps, [bad, bad, good])))
            with redirect_stdout(io.StringIO()):
                self.assertEqual(replay_diff.main([*args, "--update-baseline"]), 0)
            accepted = json.loads(baseline.read_text())
            self.assertEqual(len(accepted), 2)
            self.assertEqual(accepted[0], accepted[1])

            for count, report, code in [(3, "new 1, fixed 0", 1), (1, "new 0, fixed 1", 0)]:
                with self.subTest(count=count):
                    raw.write_text("\n".join(map(json.dumps, [bad] * count + [good] * (3 - count))))
                    output = io.StringIO()
                    with redirect_stdout(output):
                        self.assertEqual(replay_diff.main(args), code)
                    self.assertIn(report, output.getvalue())
                    self.assertEqual(json.loads(baseline.read_text()), accepted)

    def test_capture_uvm_status_uses_selected_abi(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe = root / "probe"
            source = root / "probe.c"
            source.write_text("""
#include "nv_ioctl_capture.c"

ssize_t readlink(const char *path, char *buf, size_t n) {
    (void)path;
    return snprintf(buf, n, "/dev/nvidia-uvm");
}
static int reply(int fd, unsigned long req, ...) {
    (void)fd;
    va_list ap;
    va_start(ap, req);
    unsigned char *block = va_arg(ap, void *);
    va_end(ap);
    if (req == 0x17) block[8] = 7;
    if (req == 0x21) block[9260] = 6;
    return req == 0x25 || req == 0x44 ? -1 : 0;
}
int main(void) {
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = reply;
    unsigned long requests[] = {0x17, 0x18, 0x1c, 0x22, 0x21, 0x25, 0x26, 0x44, 0xffff};
    for (size_t i = 0; i < sizeof requests / sizeof *requests; i++) {
        unsigned char block[9264] = {[8] = 3, [16] = 4, [24] = 5};
        ioctl(7, requests[i], (void *)block);
    }
}
""")
            _run(["gcc", "-Wall", "-Wextra", "-Werror", "-I", str(ROOT / "tools/ioctl_capture"),
                            "-o", str(probe), str(source), "-ldl", "-pthread"], check=True)
            for abi, expected in (
                ("580", [(16, 7), (16, 3), (512, None), (512, None)]),
                ("620", [(512, None)] * 4),
                ("unknown", [(512, None)] * 4),
            ):
                trace = root / abi
                env = dict(os.environ, NV_CAPTURE_UVM_ABI=abi, NV_CAPTURE_OUT=str(trace))
                _run([str(probe)], env=env, check=True)
                rows = [json.loads(line) for line in trace.read_text().splitlines()]
                self.assertLessEqual(max(len(r["in"]) for r in rows), 512 * 2)
                if abi == "580":
                    self.assertEqual(bytes.fromhex(rows[0]["in"])[8], 3)
                    self.assertEqual(bytes.fromhex(rows[0]["out"])[8], 7)
                rest = [(512, None)] * 5 if abi == "unknown" else [
                    (512, 6), (40, None), (20, 4), (512, None), (512, None),
                ]
                self.assertEqual([(len(r["out"]) // 2, r.get("rm_status")) for r in rows],
                                 expected + rest)

    def test_cli_rates_require_comparable_steps_and_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            gold, raw, report = (Path(td) / name for name in ("gold.json", "ours.jsonl", "report.json"))
            stock = _make_rm_control_record("/dev/nvidiactl", 0x20800102, 2, 0)
            step = replay_diff.step_of(dict(stock, pout="0102"), keep_payload=True)
            gold.write_text(json.dumps({"workloads": {"sample": [step]}}))
            cli = [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py")]
            for candidate, expected, summary in (
                (_make_rm_alloc_48_record("/dev/nvidia1", 0x40, 16, 0), None, "status n/a"),
                (stock, 100.0, "status 100.0%, payload 0/1 (n/a bytes)"),
                (_make_rm_control_record("/dev/nvidiactl", 0x20800102, 2, 1), 0.0, "status 0.0%"),
            ):
                with self.subTest(summary=summary):
                    raw.write_text(json.dumps(candidate) + "\n")
                    diff = _run(
                        [*cli, "diff", str(gold), "sample", str(raw), "--diff-payload",
                         "--json-report", str(report)], capture_output=True, text=True)
                    self.assertEqual(diff.returncode, 1, diff.stderr)
                    self.assertIn(summary, diff.stdout)
                    metrics = json.loads(report.read_text())["metrics"]
                    self.assertEqual(metrics["status_match_rate_pct"], expected)
                    self.assertIsNone(metrics["payload_byte_match_rate_pct"])
                    score = _run(
                        [*cli, "score", str(gold), f"sample:{raw}"], capture_output=True, text=True)
                    self.assertEqual(score.returncode, 0, score.stderr)
                    self.assertEqual(json.loads(score.stdout)["workloads"][0]["metrics"], metrics)

    def test_alignment_distinguishes_rm_parameter_sizes(self) -> None:
        for kind, field, identifier in (("control", "cmd", 0x20800101),
                                        ("alloc", "class", 0x40)):
            with self.subTest(kind=kind):
                first = {"kind": kind, field: identifier, "size": 16, "status": 0}
                last = dict(first, size=32, status=0x57)
                extra = dict(first, size=48)
                issues, metrics = replay_diff.analyze_workload(
                    "sample", [first, last], [first, extra, last])
                self.assertEqual(metrics["matched_steps"], 2)
                self.assertEqual(metrics["status_matches"], 2)
                self.assertEqual(issues, [
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=48",
                ])

                issues, metrics = replay_diff.analyze_workload(
                    "sample", [first], [dict(first, size=32)])
                self.assertEqual(metrics["matched_steps"], 0)
                self.assertEqual(issues, [
                    f"sample: missing in ours: {kind} {field}={identifier:#x} status=0 size=16",
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=32",
                ])

                # A single-size divergence also carries its stable size.
                issues, _ = replay_diff.analyze_workload(
                    "sample", [first], [first, first])
                self.assertEqual(issues, [
                    f"sample: extra in ours: {kind} {field}={identifier:#x} status=0 size=16",
                ])

    def test_baseline_keeps_size_identity_after_other_size_disappears(self) -> None:
        for kind, make, identifier in (
            ("control", _make_rm_control_record, 0x20800101),
            ("alloc", _make_rm_alloc_48_record, 0x40),
        ):
            for direction in ("extra", "missing"):
                with self.subTest(kind=kind, direction=direction), tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    golden, candidate, baseline, report = (
                        root / name for name in ("gold.json", "cand.jsonl", "base.json", "report.json")
                    )
                    records = [make("/dev/nvidia1", identifier, size, 0) for size in (16, 32, 48)]
                    def compare(gold, cand, update=False):
                        golden.write_text(json.dumps({"workloads": {"sample": [
                            replay_diff.step_of(r) for r in gold
                        ]}}))
                        candidate.write_text("".join(json.dumps(r) + "\n" for r in cand))
                        args = ["diff", str(golden), "sample", str(candidate),
                                "--baseline", str(baseline), "--json-report", str(report)]
                        with redirect_stdout(io.StringIO()):
                            rc = replay_diff.main(args + (["--update-baseline"] if update else []))
                        return rc, json.loads(report.read_text())

                    gold, cand = ([], records[:2]) if direction == "extra" else (records[:2], [])
                    self.assertEqual(compare(gold, cand, update=True)[0], 0)
                    accepted = json.loads(baseline.read_text())
                    self.assertEqual(len(accepted), 2)
                    # Keep the same golden transcript for both comparisons.
                    reduced = (gold, records[:1]) if direction == "extra" else (gold, records[1:2])
                    rc, result = compare(*reduced)
                    self.assertEqual(rc, 0)
                    self.assertEqual(result["new"], [])
                    self.assertEqual(len(result["fixed"]), 1)
                    self.assertTrue(result["fixed"][0].endswith("size=32"))
                    self.assertEqual(len(result["divergences"]), 1)
                    self.assertTrue(result["divergences"][0].endswith("size=16"))
                    # A different size is never accepted by a prior entry.
                    if direction == "extra":
                        rc, result = compare(gold, records[2:])
                    else:
                        rc, result = compare([*gold, records[2]], records[:2])
                    self.assertEqual(rc, 1)
                    self.assertEqual(len(result["new"]), 1)
                    self.assertTrue(result["new"][0].endswith("size=48"))
                    # A size-free legacy entry cannot identify the accepted size.
                    baseline.write_text(json.dumps([s.rsplit(" size=", 1)[0] for s in accepted]))
                    self.assertEqual(compare(*reduced)[0], 1)

    def test_inforom_object_input_selector(self) -> None:
        for pin, expected in (
            ("4543430000", "454343"),
            ("454343ffff", "454343"),
            ("454343", None),
            ("bad hex", None),
            (None, None),
        ):
            with self.subTest(pin=pin):
                record = _make_rm_control_record("/dev/nvidiactl", 0x2080014b, 5, 0)
                record["pin"] = pin
                self.assertEqual(replay_diff.step_of(record).get("inforom_object"), expected)

    def test_inforom_alignment_distinguishes_objects_and_preserves_legacy_labels(self) -> None:
        def query(tag, status):
            record = _make_rm_control_record("/dev/nvidiactl", 0x2080014b, 5, status)
            record["pin"] = (tag + bytes(2)).hex()
            return replay_diff.step_of(record)

        obd, pwr, ecc = query(b"OBD", 0), query(b"PWR", 0x57), query(b"ECC", 0)
        gold = [obd, pwr]
        issues, metrics = replay_diff.analyze_workload("smi", gold, [obd, ecc, pwr])
        self.assertEqual(issues, [
            "smi: extra in ours: control cmd=0x2080014b inforom_object=454343 status=0 size=5",
        ])
        self.assertEqual(metrics["status_matches"], 2)
        oversized = _make_rm_control_record("/dev/nvidiactl", replay_diff.INFOROM_OBJECT_VERSION, 6, 0x57)
        oversized["pin"] = "505752000000"
        step = replay_diff.step_of(oversized)
        self.assertNotIn("inforom_object", step)
        issues, _ = replay_diff.analyze_workload("smi", [pwr], [step])
        self.assertEqual(len(issues), 2)
        changed = dict(pwr, status=0)
        issues, _ = replay_diff.analyze_workload("smi", gold, [obd, changed])
        self.assertEqual(issues, [
            "smi: control cmd=0x2080014b inforom_object=505752: stock status=87 size=5 ours status=0 size=5",
        ])
        legacy = [{k: v for k, v in step.items() if k != "inforom_object"} for step in gold]
        for left, right in ((legacy, gold), (gold, legacy)):
            with self.subTest(left=left, right=right):
                self.assertEqual(replay_diff.analyze_workload("smi", left, right)[0], [])
        # A partial trace must retain the legacy label rather than split a query
        # whose selector was not recorded.
        issues, _ = replay_diff.analyze_workload("smi", gold, [legacy[0], changed])
        self.assertEqual(issues, [
            "smi: control cmd=0x2080014b: stock status=87 size=5 ours status=0 size=5",
        ])

    def test_shim_compiles_cleanly_and_preserves_errno_on_non_nvidia_fd(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            so_path = root / "nv_ioctl_capture.so"
            next_so = root / "next_ioctl.so"
            next_c = root / "next_ioctl.c"
            probe_c = root / "probe.c"
            probe_bin = root / "probe"

            _run(
                [
                    "gcc",
                    "-shared",
                    "-fPIC",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-o",
                    str(so_path),
                    str(ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"),
                    "-ldl",
                    "-pthread",
                ],
                check=True,
            )

            # Second LD_PRELOAD shim standing in for libc ioctl(): verifies incoming errno
            # was restored after readlink("/proc/self/fd/-1") failed with ENOENT, and returns
            # 0 without modifying errno so a missing restore after real_ioctl() would fail too.
            next_c.write_text(
                """
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

ssize_t readlink(const char *path, char *buf, size_t size) {
    const char *name = "/dev/nvidiactl";
    if (!strcmp(path, "/proc/self/fd/124"))
        name = "/dev/nvidia-uvm";
    else if (strcmp(path, "/proc/self/fd/123"))
        return -1;
    if (size < strlen(name))
        return -1;
    memcpy(buf, name, strlen(name));
    return strlen(name);
}

int ioctl(int fd, unsigned long req, ...) {
    if (fd == 124)
        return 0;
    if (req == 0x1234UL) {
        if (errno != EACCES) {
            fprintf(stderr, "incoming errno clobbered before real_ioctl: got %d expected %d\\n", errno, EACCES);
            errno = EIO;
            return -1;
        }
        return 0;
    }
    errno = ENOTTY;
    return -1;
}
"""
            )
            _run(
                ["gcc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", "-o", str(next_so), str(next_c)],
                check=True,
            )

            probe_c.write_text(
                """
#include <errno.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <stdint.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc > 1) {
        unsigned char params[128] = { [127] = 0xab };
        uint32_t alloc[12] = { [3] = 0x40 };
        uint64_t address = (uintptr_t)params;
        memcpy(alloc + 4, &address, sizeof address);
        ioctl(123, 0xc030462bUL, alloc);
        alloc[8] = 4;
        ioctl(123, 0xc030462bUL, alloc);
        alloc[8] = 0;
        alloc[3] = 0x41;
        ioctl(123, 0xc030462bUL, alloc);
        alloc[3] = 0xffffffffu;
        ioctl(123, 0xc030462bUL, alloc);
        uint32_t mapping[0x2430 / 4] = { [0x242c / 4] = 0x56 };
        ioctl(124, 0x49UL, mapping);
        ioctl(124, 0x21UL, mapping);
        ioctl(124, 0x21UL, (void *)0);
        return 0;
    }
    errno = EACCES;
    int rc = ioctl(-1, 0x1234UL, (void *)0);
    if (rc != 0 || errno != EACCES) {
        fprintf(stderr, "sentinel errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 1;
    }
    errno = 0;
    rc = ioctl(-1, 0x5678UL, (void *)0);
    if (rc != -1 || errno != ENOTTY) {
        fprintf(stderr, "real_ioctl errno not preserved: rc=%d errno=%d\\n", rc, errno);
        return 2;
    }
    return 0;
}
"""
            )
            _run(["gcc", "-O2", "-o", str(probe_bin), str(probe_c)], check=True)
            env = dict(
                os.environ,
                LD_PRELOAD=f"{so_path}:{next_so}",
                NV_CAPTURE_OUT=str(root / "out.jsonl"),
            )
            _run([str(probe_bin)], env=env, check=True)
            self.assertFalse((root / "out.jsonl").exists())
            _run([str(probe_bin), "alloc"], env=dict(env, NV_CAPTURE_UVM_ABI="580"), check=True)
            implicit, explicit, small, other, create, mapping, unreadable = map(
                json.loads, (root / "out.jsonl").read_text().splitlines())
            self.assertEqual(implicit["pin"], "00" * 127 + "ab")
            self.assertEqual(implicit["pout"], implicit["pin"])
            self.assertEqual(explicit["pin"], "00" * 4)
            self.assertEqual(small["pin"], "00" * 4)
            self.assertNotIn("pin", other)
            self.assertEqual(replay_diff.step_of(create)["rm_status"], 0)
            self.assertEqual(replay_diff.step_of(mapping)["rm_status"], 0x56)
            self.assertNotIn("rm_status", unreadable)

    def test_golden_rejects_duplicate_workload_names_before_writing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            output = root / "golden.json"
            output.write_text("previous golden")
            args = ["golden"]
            for index in range(2):
                raw = root / str(index) / "sample.jsonl"
                raw.parent.mkdir()
                raw.write_text(json.dumps(_make_rm_control_record("/dev/nvidiactl", 0x20800101, 16, index)))
                args.append(str(raw))
            error = io.StringIO()
            with redirect_stderr(error):
                self.assertEqual(replay_diff.main([*args, "-o", str(output)]), 2)
            self.assertIn("duplicate workload 'sample'", error.getvalue())
            self.assertEqual(output.read_text(), "previous golden")

    def test_shim_captures_params_over_64k_and_flags_truncation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            so_path = root / "nv_ioctl_capture.so"
            fake_so = root / "fake_ioctl.so"
            fake_c = root / "fake_ioctl.c"
            probe_c = root / "probe.c"
            probe_bin = root / "probe"
            out_path = root / "out.jsonl"

            _run(
                [
                    "gcc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
                    "-o", str(so_path),
                    str(ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"),
                    "-ldl", "-pthread",
                ],
                check=True,
            )

            fake_c.write_text(
                """
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static void *(*real_malloc)(size_t);

void *malloc(size_t n) {
    if (!real_malloc) real_malloc = dlsym(RTLD_NEXT, "malloc");
    if (n == 70000U && getenv("NV_CAPTURE_TEST_FAIL_ALLOC")) {
        errno = ENOMEM;
        return NULL;
    }
    return real_malloc(n);
}

ssize_t readlink(const char *path, char *dst, size_t capacity) {
    const char *dev = NULL;
    if (strcmp(path, "/proc/self/fd/555") == 0)
        dev = "/dev/nvidia0";
    else if (strcmp(path, "/proc/self/fd/556") == 0)
        dev = "/dev/nvidia-modeset";
    else if (strcmp(path, "/proc/self/fd/557") == 0)
        dev = "/dev/dri/card0";
    if (!dev)
        return syscall(SYS_readlinkat, AT_FDCWD, path, dst, capacity);
    size_t n = strlen(dev);
    if (n > capacity) n = capacity;
    memcpy(dst, dev, n);
    return (ssize_t)n;
}

int ioctl(int fd, unsigned long req, ...) {
    if (fd != 555 && fd != 556 && fd != 557) {
        errno = EBADF;
        return -1;
    }
    unsigned type = (req >> 8) & 0xff;
    unsigned nr = req & 0xff;
    __builtin_va_list ap;
    __builtin_va_start(ap, req);
    unsigned char *arg = __builtin_va_arg(ap, unsigned char *);
    __builtin_va_end(ap);
    uint32_t cmd = 0;
    uint64_t pptr = 0;
    uint64_t plen64 = 0;
    if (type == 'F' && nr == 0x2a) {
        uint32_t plen = 0;
        memcpy(&cmd, arg + 8, 4);
        memcpy(&pptr, arg + 16, 8);
        memcpy(&plen, arg + 24, 4);
        plen64 = plen;
    } else if (type == 'F' && nr == 0x2b) {
        uint32_t plen = 0;
        memcpy(&pptr, arg + 16, 8);
        memcpy(&plen, arg + 32, 4);
        plen64 = plen;
    } else if (type == 'm' && nr == 0) {
        uint32_t plen = 0;
        memcpy(&plen, arg + 4, 4);
        memcpy(&pptr, arg + 8, 8);
        plen64 = plen;
    } else if (type == 'd' && nr == 0x41) {
        memcpy(&pptr, arg + 8, 8);
        memcpy(&plen64, arg + 16, 8);
    }
    unsigned char *buf = (unsigned char *)(uintptr_t)pptr;
    if (type == 'm' && nr == 0 && buf && plen64 == 67396ULL) {
        buf[0] = 0xf0;
        buf[65535] = 0xf1;
        buf[65536] = 0xf2;
        buf[plen64 - 1] = 0xf3;
    } else if (type == 'd' && nr == 0x41 && buf && plen64 == 67396ULL) {
        buf[0] = 0x90;
        buf[65535] = 0x91;
        buf[65536] = 0x92;
        buf[plen64 - 1] = 0x93;
    } else if (type == 'd' && nr == 0x41 && buf && plen64 == ((1ULL << 32) + 64ULL)) {
        buf[0] = 0xa0;
        buf[65536] = 0xa1;
        buf[(16U << 20) - 1] = 0xa2;
    } else if (buf && plen64 == 64ULL) {
        memset(buf, 0xb1, (size_t)plen64);
    } else if (buf && plen64 == 67396ULL) {
        buf[0] = 0xc0;
        buf[65535] = 0xc1;
        buf[65536] = 0xc2;
        buf[plen64 - 1] = 0xc3;
    } else if (buf && plen64 == ((16ULL << 20) + 64ULL)) {
        buf[0] = 0xd0;
        buf[65536] = 0xd1;
        buf[(16U << 20) - 1] = 0xd2;
        buf[16U << 20] = 0xd3;
    } else if (type == 'F' && nr == 0x2a && cmd == 0x2080beefU && buf) {
        long ps = sysconf(_SC_PAGESIZE);
        size_t page = ps > 0 ? (size_t)ps : 4096U;
        if (plen64 == (uint64_t)(2 * page)) {
            buf[0] = 0xe1;
            buf[page - 1] = 0xe2;
        }
    }
    return 0;
}
"""
            )
            _run(
                ["gcc", "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
                 "-o", str(fake_so), str(fake_c), "-ldl"],
                check=True,
            )

            probe_c.write_text(
                """
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

struct rm_ctrl {
    uint32_t hClient, hObject, cmd, flags;
    uint64_t params;
    uint32_t paramsSize, status;
};

struct rm_alloc48 {
    uint32_t hRoot, hParent, hNew, hClass;
    uint64_t pAllocParms, pRights;
    uint32_t paramsSize, flags, status, pad;
};

struct nvkms_req {
    uint32_t cmd, size;
    uint64_t address;
};

struct drm_req {
    uint64_t handle, address, size;
};

static int send_ctrl(uint32_t cmd, void *buf, uint32_t len) {
    struct rm_ctrl p = {1, 2, cmd, 0, (uint64_t)(uintptr_t)buf, len, 0};
    unsigned long req = (3UL << 30) | ((unsigned long)sizeof(p) << 16) | ('F' << 8) | 0x2aUL;
    return ioctl(555, req, &p);
}

static int send_alloc48(uint32_t cls, void *buf, uint32_t len) {
    struct rm_alloc48 p = {1, 2, 3, cls, (uint64_t)(uintptr_t)buf, 0, len, 0, 0, 0};
    unsigned long req = (3UL << 30) | ((unsigned long)sizeof(p) << 16) | ('F' << 8) | 0x2bUL;
    return ioctl(555, req, &p);
}

static int send_nvkms(void *buf, uint32_t len) {
    struct nvkms_req p = {1, len, (uint64_t)(uintptr_t)buf};
    unsigned long req = (3UL << 30) | ((unsigned long)sizeof(p) << 16) | ('m' << 8) | 0x00UL;
    return ioctl(556, req, &p);
}

static int send_drm(void *buf, uint64_t len64) {
    struct drm_req p = {1, (uint64_t)(uintptr_t)buf, len64};
    unsigned long req = (3UL << 30) | ((unsigned long)sizeof(p) << 16) | ('d' << 8) | 0x41UL;
    return ioctl(557, req, &p);
}

int main(void) {
    /* 1. Small 64 B control */
    unsigned char small[64];
    memset(small, 0x11, sizeof(small));
    if (send_ctrl(0x20800101U, small, sizeof(small)) != 0) return 1;

    /* 2. 67,396 B control (matches 0x2080a0a4 size on GM107/GP106) */
    uint32_t n67 = 67396U;
    unsigned char *b67 = calloc(1, n67);
    if (!b67) return 2;
    b67[0] = 0x20;
    b67[65535] = 0x21;
    b67[65536] = 0x22;
    b67[n67 - 1] = 0x23;
    if (send_ctrl(0x2080a0a4U, b67, n67) != 0) return 3;

    /* 3. 67,396 B RM_ALLOC (NVOS64 48-byte struct) */
    memset(b67, 0x33, n67);
    if (send_alloc48(0x40U, b67, n67) != 0) return 4;

    /* 4. Over MAX_PARAM_BYTES (16 MiB + 64 B) */
    uint32_t nbig = (16U << 20) + 64U;
    unsigned char *big = malloc(nbig);
    if (!big) return 5;
    memset(big, 0x5a, nbig);
    if (send_ctrl(0x2080cafeU, big, nbig) != 0) return 6;

    /* 5. Short read (one mapped page followed by a PROT_NONE guard page) */
    long ps = sysconf(_SC_PAGESIZE);
    if (ps <= 0) return 7;
    size_t page = (size_t)ps;
    unsigned char *guard = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (guard == MAP_FAILED) return 7;
    if (mprotect(guard + page, page, PROT_NONE) != 0) return 8;
    memset(guard, 0x77, page);
    if (send_ctrl(0x2080beefU, guard, (uint32_t)(2 * page)) != 0) return 9;
    munmap(guard, 2 * page);

    /* 6. Allocation failure sentinel (70,000 B) */
    /* Keep the caller's buffer out of the malloc fault injection, including on musl. */
    static unsigned char oom_buf[70000];
    errno = EAGAIN;
    if (send_ctrl(0x2080deadU, oom_buf, 70000U) != 0 || errno != EAGAIN) return 11;

    /* 7. 67,396 B NVKMS ioctl */
    memset(b67, 0x44, n67);
    b67[0] = 0x40;
    b67[65535] = 0x41;
    b67[65536] = 0x42;
    b67[n67 - 1] = 0x43;
    if (send_nvkms(b67, n67) != 0) return 12;

    /* 8. 67,396 B DRM ioctl */
    memset(b67, 0x66, n67);
    b67[0] = 0x60;
    b67[65535] = 0x61;
    b67[65536] = 0x62;
    b67[n67 - 1] = 0x63;
    if (send_drm(b67, n67) != 0) return 13;
    free(b67);

    /* 9. 64-bit DRM length (2^32 + 64 B) must not narrow to uint32_t (64 B) */
    memset(big, 0x88, nbig);
    if (send_drm(big, (1ULL << 32) + 64ULL) != 0) return 14;
    free(big);
    return 0;
}
"""
            )
            _run(["gcc", "-O2", "-o", str(probe_bin), str(probe_c)], check=True)
            env = dict(
                os.environ,
                LD_PRELOAD=f"{so_path}:{fake_so}",
                NV_CAPTURE_OUT=str(out_path),
                NV_CAPTURE_DRM="1",
                NV_CAPTURE_TEST_FAIL_ALLOC="1",
            )
            _run([str(probe_bin)], env=env, check=True)

            recs = [json.loads(line) for line in out_path.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(recs), 9)
            # Every record has its start time, in call order on this single thread.
            starts = [r["t_ns"] for r in recs]
            self.assertTrue(all(t > 0 for t in starts))
            self.assertEqual(starts, sorted(starts))

            # 1. Small 64 B control: whole, no truncation fields.
            r0 = recs[0]
            self.assertNotIn("param_truncated", r0)
            self.assertEqual(bytes.fromhex(r0["pin"]), bytes([0x11]) * 64)
            self.assertEqual(bytes.fromhex(r0["pout"]), bytes([0xb1]) * 64)
            self.assertEqual(replay_diff.step_of(r0)["size"], 64)

            # 2. 67,396 B control: kept whole past 64 KiB.
            r1 = recs[1]
            self.assertNotIn("param_truncated", r1)
            pin1, pout1 = bytes.fromhex(r1["pin"]), bytes.fromhex(r1["pout"])
            self.assertEqual(len(pin1), 67396)
            self.assertEqual(len(pout1), 67396)
            self.assertEqual((pin1[0], pin1[65535], pin1[65536], pin1[-1]), (0x20, 0x21, 0x22, 0x23))
            self.assertEqual((pout1[0], pout1[65535], pout1[65536], pout1[-1]), (0xc0, 0xc1, 0xc2, 0xc3))
            step1 = replay_diff.step_of(r1); step1.pop("dur_ns", None)
            self.assertEqual(step1, {"kind": "control", "cmd": 0x2080a0a4, "size": 67396, "status": 0})

            # 3. 67,396 B RM_ALLOC: kept whole past 64 KiB.
            r2 = recs[2]
            self.assertNotIn("param_truncated", r2)
            pin2, pout2 = bytes.fromhex(r2["pin"]), bytes.fromhex(r2["pout"])
            self.assertEqual(len(pin2), 67396)
            self.assertEqual(len(pout2), 67396)
            self.assertEqual((pout2[0], pout2[65535], pout2[65536], pout2[-1]), (0xc0, 0xc1, 0xc2, 0xc3))
            step2 = replay_diff.step_of(r2); step2.pop("dur_ns", None)
            self.assertEqual(step2, {"kind": "alloc", "class": 0x40, "size": 67396, "status": 0})

            # 4. Over 16 MiB bound: capped at 16 MiB and explicitly marked truncated.
            cap = 16 << 20
            r3 = recs[3]
            self.assertTrue(r3["param_truncated"])
            self.assertEqual(r3["param_size"], cap + 64)
            self.assertEqual(r3["param_kept_in"], cap)
            self.assertEqual(r3["param_kept_out"], cap)
            self.assertEqual(len(r3["pin"]), cap * 2)
            self.assertEqual(len(r3["pout"]), cap * 2)
            self.assertEqual(r3["pin"][:2], "5a")
            self.assertEqual(r3["pout"][:2], "d0")
            self.assertEqual(r3["pout"][65536 * 2 : 65536 * 2 + 2], "d1")
            self.assertEqual(r3["pout"][(cap - 1) * 2 : cap * 2], "d2")

            # 5. Short read at PROT_NONE boundary: marked truncated with exact kept counts.
            page = os.sysconf("SC_PAGE_SIZE")
            r4 = recs[4]
            self.assertTrue(r4["param_truncated"])
            self.assertEqual(r4["param_size"], 2 * page)
            self.assertEqual(r4["param_kept_in"], page)
            self.assertEqual(r4["param_kept_out"], page)
            pin4, pout4 = bytes.fromhex(r4["pin"]), bytes.fromhex(r4["pout"])
            self.assertEqual(len(pin4), page)
            self.assertEqual(len(pout4), page)
            self.assertEqual((pout4[0], pout4[page - 1]), (0xe1, 0xe2))

            # 6. Allocation failure: marked truncated with 0 bytes kept and errno preserved.
            r5 = recs[5]
            self.assertTrue(r5["param_truncated"])
            self.assertEqual(r5["param_size"], 70000)
            self.assertEqual(r5["param_kept_in"], 0)
            self.assertEqual(r5["param_kept_out"], 0)
            self.assertEqual(r5["pin"], "")
            self.assertEqual(r5["pout"], "")

            # 7. NVKMS 67,396 B ioctl: kept whole past 64 KiB.
            r6 = recs[6]
            self.assertEqual(r6["dev"], "/dev/nvidia-modeset")
            self.assertNotIn("param_truncated", r6)
            pin6, pout6 = bytes.fromhex(r6["pin"]), bytes.fromhex(r6["pout"])
            self.assertEqual(len(pin6), 67396)
            self.assertEqual(len(pout6), 67396)
            self.assertEqual((pin6[0], pin6[65535], pin6[65536], pin6[-1]), (0x40, 0x41, 0x42, 0x43))
            self.assertEqual((pout6[0], pout6[65535], pout6[65536], pout6[-1]), (0xf0, 0xf1, 0xf2, 0xf3))

            # 8. DRM 67,396 B ioctl: kept whole past 64 KiB.
            r7 = recs[7]
            self.assertEqual(r7["dev"], "/dev/dri/card0")
            self.assertNotIn("param_truncated", r7)
            pin7, pout7 = bytes.fromhex(r7["pin"]), bytes.fromhex(r7["pout"])
            self.assertEqual(len(pin7), 67396)
            self.assertEqual(len(pout7), 67396)
            self.assertEqual((pin7[0], pin7[65535], pin7[65536], pin7[-1]), (0x60, 0x61, 0x62, 0x63))
            self.assertEqual((pout7[0], pout7[65535], pout7[65536], pout7[-1]), (0x90, 0x91, 0x92, 0x93))

            # 9. DRM 64-bit length (2^32 + 64 B): full length retained, flagged truncated at 16 MiB.
            drm_big_len = (1 << 32) + 64
            r8 = recs[8]
            self.assertEqual(r8["dev"], "/dev/dri/card0")
            self.assertTrue(r8["param_truncated"])
            self.assertEqual(r8["param_size"], drm_big_len)
            self.assertEqual(r8["param_kept_in"], cap)
            self.assertEqual(r8["param_kept_out"], cap)
            self.assertEqual(len(r8["pin"]), cap * 2)
            self.assertEqual(len(r8["pout"]), cap * 2)
            self.assertEqual(r8["pin"][:2], "88")
            self.assertEqual(r8["pout"][:2], "a0")
            self.assertEqual(r8["pout"][65536 * 2 : 65536 * 2 + 2], "a1")
            self.assertEqual(r8["pout"][(cap - 1) * 2 : cap * 2], "a2")

            # 10. Documented replay coverage verifier accepts whole 67,396 B and implicit 24 B event allocs, and rejects truncated records.
            doc = (ROOT / "docs" / "REPLAY_TESTING.md").read_text(encoding="utf-8")
            m = re.search(
                r"""python3 - "\$capture" "\$alloc_class_policy" <<'PY'[^\n]*\n(.*?)\nPY""",
                doc,
                re.S,
            )
            self.assertIsNotNone(m, "coverage verifier snippet missing from docs/REPLAY_TESTING.md")
            snippet = m.group(1)
            sizes_path = root / "alloc-class-sizes.json"
            sizes_path.write_text('{"0x5": 24}\n', encoding="utf-8")
            cov_env = dict(os.environ, NV_CAPTURE_ALLOC_CLASS_SIZES=str(sizes_path))
            policy = str(ROOT / "src" / "nvidia" / "src" / "resources.rs")

            def run_cov(record: dict) -> subprocess.CompletedProcess[str]:
                cap_path = root / "cov.jsonl"
                cap_path.write_text(json.dumps(record) + "\n", encoding="utf-8")
                return _run(
                    [sys.executable, "-", str(cap_path), policy],
                    input=snippet,
                    text=True,
                    capture_output=True,
                    env=cov_env,
                )

            ok = run_cov(r1)
            self.assertEqual(ok.returncode, 0, ok.stderr)

            ev_buf = struct.pack("<IIIIQQIIII", 1, 2, 3, 0x05, 0x1000, 0, 0, 0, 0, 0)
            ev_req = (3 << 30) | (len(ev_buf) << 16) | (0x46 << 8) | 0x2B
            ev_rec = {
                "seq": 9, "tid": 1, "dev": "/dev/nvidia0", "request": hex(ev_req),
                "nr": "0x2b", "rc": 0, "errno": 0, "in": ev_buf.hex(), "out": ev_buf.hex(),
                "pout": "00" * 24,
            }
            ok_ev = run_cov(ev_rec)
            self.assertEqual(ok_ev.returncode, 0, ok_ev.stderr)

            flagged_full = dict(r1, param_truncated=True, param_size=67396, param_kept_in=67396, param_kept_out=67396)
            unflagged_short = dict(r1, pout=r1["pout"][:-2])
            flagged_build_ver = dict(_make_rm_control_record("/dev/nvidia0", 0x101, 40, 0), pout="aa" * 40, param_truncated=True, param_size=40, param_kept_in=40, param_kept_out=40)
            for label, bad_rec, needle in (
                ("over-16mib", r3, "param_truncated"),
                ("short-read", r4, "param_truncated"),
                ("alloc-failed", r5, "param_truncated"),
                ("flagged-full", flagged_full, "param_truncated"),
                ("unflagged-short", unflagged_short, "captured 67395 payload bytes, expected 67396"),
                ("flagged-build-ver", flagged_build_ver, "param_truncated=True"),
            ):
                with self.subTest(coverage=label):
                    res = run_cov(bad_rec)
                    self.assertEqual(res.returncode, 1, f"{label}: expected rc=1, stderr={res.stderr}")
                    self.assertIn(needle, res.stderr)

            # 8. replay_diff keeps whole records unchanged and marks truncated records incomplete.
            s1 = replay_diff.step_of(r1, keep_payload=True)
            self.assertNotIn("param_truncated", s1)
            issues_ok, metrics_ok = replay_diff.analyze_workload("whole", [s1], [s1], diff_payload=True)
            self.assertEqual(issues_ok, [])
            self.assertEqual(metrics_ok["payload_exact_matches"], 1)
            self.assertEqual(metrics_ok["payload_byte_match_rate_pct"], 100.0)

            s4 = replay_diff.step_of(r4, keep_payload=True)
            s5 = replay_diff.step_of(r5, keep_payload=True)
            self.assertTrue(s4["param_truncated"])
            self.assertTrue(s5["param_truncated"])
            s_oom_whole = replay_diff.step_of(
                _make_rm_control_record("/dev/nvidia0", 0x2080dead, 70000, 0) | {"pout": "aa" * 70000},
                keep_payload=True,
            )
            self.assertNotIn("param_truncated", s_oom_whole)

            # Direct compare_step_payload refuses truncated records as incomplete.
            cmp_b, mat_b, s_diffs, v_diffs = replay_diff.compare_step_payload(s4, s4, {"controls": {}, "allocs": {}})
            self.assertEqual((cmp_b, mat_b, v_diffs), (0, 0, []))
            self.assertTrue(s_diffs and s_diffs[0]["incomplete"])

            # analyze_workload never skips or matches truncated records.
            for label, gs, cs, expected_issue in (
                ("short-both", s4, s4, "incomplete payload (stock and candidate truncated)"),
                ("oom-gold", s5, s_oom_whole, "incomplete payload (stock truncated)"),
                ("oom-cand", s_oom_whole, s5, "incomplete payload (candidate truncated)"),
                ("oom-both", s5, s5, "incomplete payload (stock and candidate truncated)"),
            ):
                with self.subTest(diff=label):
                    issues, metrics = replay_diff.analyze_workload("trunc", [gs], [cs], diff_payload=True)
                    self.assertEqual(issues, [f"trunc: control cmd={gs['cmd']:#x}: {expected_issue}"])
                    self.assertEqual(metrics["payload_checked_steps"], 1)
                    self.assertEqual(metrics["payload_exact_matches"], 0)
                    self.assertIsNone(metrics["payload_byte_match_rate_pct"])
                    self.assertTrue(metrics["payload_mismatches"][0]["first_diff"]["incomplete"])

            # CLI diff & score on short-read truncated capture agree with #2100's n/a / null rates.
            cli = [sys.executable, str(ROOT / "tools" / "ioctl_capture" / "replay_diff.py")]
            short_jsonl = root / "short.jsonl"
            short_jsonl.write_text(json.dumps(r4) + "\n", encoding="utf-8")
            report_path = root / "trunc-report.json"
            diff_res = _run(
                [*cli, "diff", str(short_jsonl), "trunc", str(short_jsonl),
                 "--gold-raw", "--diff-payload", "--json-report", str(report_path)],
                capture_output=True, text=True,
            )
            self.assertEqual(diff_res.returncode, 1, diff_res.stderr)
            self.assertIn("payload 0/1 (n/a bytes)", diff_res.stdout)
            report_metrics = json.loads(report_path.read_text(encoding="utf-8"))["metrics"]
            self.assertIsNone(report_metrics["payload_byte_match_rate_pct"])

            gold_json = root / "trunc-gold.json"
            gold_json.write_text(json.dumps({"workloads": {"trunc": [s5]}}), encoding="utf-8")
            oom_jsonl = root / "oom.jsonl"
            oom_jsonl.write_text(json.dumps(r5) + "\n", encoding="utf-8")
            score_res = _run(
                [*cli, "score", str(gold_json), f"trunc:{oom_jsonl}"],
                capture_output=True, text=True,
            )
            self.assertEqual(score_res.returncode, 0, score_res.stderr)
            score_metrics = json.loads(score_res.stdout)["workloads"][0]["metrics"]
            self.assertEqual(score_metrics["payload_checked_steps"], 1)
            self.assertEqual(score_metrics["payload_exact_matches"], 0)
            self.assertIsNone(score_metrics["payload_byte_match_rate_pct"])

    def test_output_path_expansion_refuses_truncation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe_c, probe_bin = root / "expand.c", root / "expand"
            # The shim's helpers are static: compile them into the probe.
            probe_c.write_text(
                f'#include "{ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"}"\n'
                "int main(void) { configure_capture(); return open_record() >= 0 ? 0 : 3; }\n"
            )
            _run(["gcc", "-O1", "-Wall", "-Werror", "-o", str(probe_bin), str(probe_c), "-ldl", "-pthread"], check=True)

            def run(path: str) -> subprocess.CompletedProcess:
                return _run([str(probe_bin)], env=dict(os.environ, NV_CAPTURE_OUT=path), capture_output=True, text=True)

            fits = run(str(root / "cap-%p.jsonl"))
            self.assertEqual(fits.returncode, 0, fits.stderr)
            self.assertEqual(len(list(root.glob("cap-*.jsonl"))), 1)
            # 4092 bytes + "%c" ("expand") is 4098 > 4095: refused, not opened as a prefix.
            base = str(root) + "/"
            over = run(base + "d" * (4092 - len(base) - 1) + "/%c")
            self.assertEqual(over.returncode, 3)
            self.assertIn("expands past 4095 bytes", over.stderr)

    def test_rm_alloc_zero_params_size_uses_class_size(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe_c, probe_bin = root / "alloc_size.c", root / "alloc_size"
            probe_c.write_text(
                f'#include "{ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"}"\n'
                "#include <stdio.h>\n"
                "int main(void) {\n"
                "    if (rm_alloc_class_param_size(0x80) != 56) return 1;\n"
                "    if (rm_alloc_class_param_size(0x40) != 128) return 2;\n"
                "    if (rm_alloc_class_param_size(0xc36f) != 368) return 3;\n"
                "    if (rm_alloc_class_param_size(0x503b) != 72) return 8;\n"
                "    if (rm_alloc_class_param_size(0xffffffffu) != 0) return 4;\n"
                "    if (rm_alloc_class_param_size(0x900e) != 0) return 5;\n"
                "    uvm_abi = 580;\n"
                "    if (rm_alloc_class_param_size(0xc36f) != 368) return 6;\n"
                "    if (rm_alloc_class_param_size(0x80) != 56) return 7;\n"
                "    uvm_abi = 620;\n"
                "    if (rm_alloc_class_param_size(0xc36f) != 376) return 9;\n"
                "    if (rm_alloc_class_param_size(0x503b) != 88) return 10;\n"
                "    return 0;\n"
                "}\n"
            )
            _run(["gcc", "-O1", "-Wall", "-Werror", "-o", str(probe_bin), str(probe_c), "-ldl", "-pthread"], check=True)
            result = _run([str(probe_bin)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_child_opens_its_own_file_on_first_ioctl(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe_c, probe_bin = root / "fork_fd.c", root / "fork_fd"
            probe_c.write_text(
                f'#include "{ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"}"\n'
                "#include <fcntl.h>\n"
                "#include <sys/file.h>\n"
                "#include <sys/wait.h>\n"
                "static int fake_ioctl(int fd, unsigned long req, ...) { (void)fd; (void)req; return 0; }\n"
                'ssize_t readlink(const char *p, char *b, size_t n) { (void)p; (void)n; memcpy(b, "/dev/nvidiactl", 14); return 14; }\n'
                "int main(void) {\n"
                "    unsigned char arg[32] = {0};\n"
                "    pthread_once(&ioctl_once, resolve_real_ioctl);\n"
                "    real_ioctl = fake_ioctl;\n"
                "    if (ioctl(0, 0xc020462aUL, arg)) return 3;\n"
                "    pid_t pid = fork();\n"
                "    if (pid < 0) return 5;\n"
                "    if (pid == 0) {\n"
                "        _exit(ioctl(0, 0xc020462aUL, arg) ? 12 : 0);\n"
                "    }\n"
                "    int status = 0;\n"
                "    if (waitpid(pid, &status, 0) != pid) return 8;\n"
                "    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) return 9;\n"
                "    char name[4096];\n"
                "    struct stat st;\n"
                "    snprintf(name, sizeof name, \"%s/out-%d.jsonl\", getenv(\"PROBE_DIR\"), (int)pid);\n"
                "    if (stat(name, &st) != 0 || st.st_size == 0) return 13;\n"
                "    snprintf(name, sizeof name, \"%s/out-%d.jsonl\", getenv(\"PROBE_DIR\"), (int)getpid());\n"
                "    int other = open(name, O_RDWR);\n"
                "    if (other < 0) return 10;\n"
                "    if (flock(other, LOCK_EX | LOCK_NB) != 0) return 11;\n"
                "    close(other);\n"
                "    return 0;\n"
                "}\n"
            )
            _run(["gcc", "-O1", "-Wall", "-Werror", "-o", str(probe_bin), str(probe_c), "-ldl", "-pthread"], check=True)
            result = _run(
                [str(probe_bin)],
                env=dict(os.environ, NV_CAPTURE_OUT=str(root / "out-%p.jsonl"), PROBE_DIR=str(root)),
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def _run_probe(self, body: str, out: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as td:
            probe_c, probe_bin = Path(td) / "probe.c", Path(td) / "probe"
            probe_c.write_text(f'#include "{ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"}"\n' + body)
            _run(["gcc", "-O1", "-Wall", "-Werror", "-o", str(probe_bin), str(probe_c), "-ldl", "-pthread"], check=True)
            return _run([str(probe_bin)], cwd=td, env=dict(os.environ, NV_CAPTURE_OUT=f"{td}/{out}"),
                                  capture_output=True, text=True, timeout=30)

    def test_stderr_redirect_does_not_redirect_capture(self) -> None:
        result = self._run_probe(r"""
int main(void) {
    unsetenv("NV_CAPTURE_OUT");
    if (!freopen("first", "w", stderr)) return 1;
    configure_capture();
    int fd = open_record();
    if (fd < 0 || close(fd)) return 2;
    if (!freopen("second", "w", stderr)) return 3;
    return open_record() >= 0;
}
""", "unused")
        self.assertEqual(result.returncode, 0)

    def test_stderr_pipe_accepts_a_record_larger_than_its_capacity(self) -> None:
        result = self._run_probe(r"""
static int fake_ioctl(int fd, unsigned long req, ...) { return 0; }
ssize_t readlink(const char *p, char *b, size_t n) { memcpy(b, "/dev/nvidiactl", 14); return 14; }
int main(void) {
    static unsigned char payload[67396];
    unsigned char arg[32] = {0};
    uint64_t ptr = (uintptr_t)payload;
    uint32_t len = sizeof payload;
    memcpy(arg + 16, &ptr, sizeof ptr);
    memcpy(arg + 24, &len, sizeof len);
    unsetenv("NV_CAPTURE_OUT");
    if (fcntl(2, F_SETPIPE_SZ, 4096) < 0) return 1;
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = fake_ioctl;
    for (int i = 0; i < 2; i++)
        if (ioctl(0, 0xc020462aUL, arg) || record_incomplete) return 2;
    return 0;
}
""", "unused")
        self.assertEqual(result.returncode, 0, result.stderr[-160:])
        self.assertEqual([len(json.loads(line)["pout"]) for line in result.stderr.splitlines()], [2 * 67396] * 2)

    def test_a_partial_append_is_removed_before_the_next_record(self) -> None:
        body = r"""
#include <signal.h>
#include <sys/resource.h>
#include <sys/wait.h>
static int refuse_rollback;
int ftruncate(int fd, off_t length) {
    if (refuse_rollback) {
        pid_t pid = fork();
        if (!pid) {
            pthread_once(&out_once, configure_capture);
            _exit(capture_path[0] != 0);
        }
        int status;
        if (pid < 0 || waitpid(pid, &status, 0) != pid || status) _exit(15);
        errno = EIO;
        return -1;
    }
    return syscall(SYS_ftruncate, fd, length);
}
static int fail_ioctl(int fd, unsigned long req, ...) { errno = EPERM; return -1; }
ssize_t readlink(const char *p, char *b, size_t n) { memcpy(b, "/dev/nvidiactl", 14); return 14; }
int main(void) {
    unsigned char arg[32] = {0};
    struct rlimit old;
    struct stat st;
    signal(SIGXFSZ, SIG_IGN);
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = fail_ioctl;
    if (getrlimit(RLIMIT_FSIZE, &old)) return 1;
    if (ioctl(0, 0xc020462aUL, arg) != -1 || errno != EPERM || stat(capture_path, &st)) return 2;
    off_t size = st.st_size;
    refuse_rollback = strstr(capture_path, "fail-truncate.jsonl") != NULL;
    if (!size || setrlimit(RLIMIT_FSIZE, &(struct rlimit){size + 32, old.rlim_max})) return 3;
    for (int i = 0; i < 2; i++) {
        if (ioctl(0, 0xc020462aUL, arg) != -1 || errno != EPERM) return 4;
        if (stat(capture_path, &st) || st.st_size != size + 32 * refuse_rollback) return 5;
    }
    if (setrlimit(RLIMIT_FSIZE, &old)) return 6;
    if (ioctl(0, 0xc020462aUL, arg) != -1 || errno != EPERM) return 7;
    if (refuse_rollback) {
        for (int own = 0; own <= 2; own++) {
            pid_t pid = fork();
            if (!pid) {
                if (own == 2) {
                    char alias[64];
                    snprintf(alias, sizeof alias, "child-%ld.jsonl", (long)getpid());
                    if (link(getenv("NV_CAPTURE_OUT"), alias)) _exit(9);
                }
                if (own && setenv("NV_CAPTURE_OUT", "child-%p.jsonl", 1)) _exit(10);
                if (ioctl(0, 0xc020462aUL, arg) != -1 || errno != EPERM) _exit(11);
                _exit(stat(own ? capture_path : getenv("NV_CAPTURE_OUT"), &st) ||
                      (own == 1 ? !st.st_size : st.st_size != size + 32));
            }
            int status;
            if (pid < 0 || waitpid(pid, &status, 0) != pid || status) return 12 + own;
            if (own == 1) {
                printf("%ld\n", (long)pid);
                snprintf(capture_path, sizeof capture_path, "child-%ld.jsonl", (long)pid);
            }
        }
    }
    FILE *f = fopen(capture_path, "r");
    if (!f) return 8;
    char line[2048];
    while (fgets(line, sizeof line, f)) fputs(line, stdout);
    return fclose(f);
}
"""
        result = self._run_probe(body, "fail-truncate.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr.count("capture write failed"), 1)
        pid, line = result.stdout.splitlines()
        child = json.loads(line)
        self.assertEqual((child["tid"], child["seq"], child["rc"]), (int(pid), 0, -1))
        result = self._run_probe(body, "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr.count("capture write failed"), 1)
        self.assertEqual([json.loads(line)["rc"] for line in result.stdout.splitlines()], [-1, -1])

    def test_fork_during_a_stalled_record_drops_only_the_capture_fd(self) -> None:
        result = self._run_probe(r"""
#include <sys/wait.h>
static int ready[2], resume[2];
int flock(int fd, int op) {
    if (syscall(SYS_flock, fd, op)) return -1;
    if (write(ready[1], &fd, sizeof fd) != sizeof fd || read(resume[0], &op, 1) != 1) _exit(9);
    return 0;
}
static int fake_ioctl(int fd, unsigned long req, ...) { return 0; }
ssize_t readlink(const char *p, char *b, size_t n) { memcpy(b, "/dev/nvidiactl", 14); return 14; }
static void *captured(void *arg) { ioctl(0, 0xc020462aUL, arg); pthread_testcancel(); return NULL; }
int main(void) {
    unsigned char arg[32] = {0};
    int fd, status;
    pthread_t writer;
    pthread_once(&ioctl_once, resolve_real_ioctl);
    real_ioctl = fake_ioctl;
    alarm(5);
    if (pipe(ready) || pipe(resume) || pthread_create(&writer, NULL, captured, arg)) return 1;
    if (read(ready[0], &fd, sizeof fd) != sizeof fd) return 2;
    pid_t pid = fork();
    if (!pid) _exit(fcntl(fd, F_GETFD) != -1 || errno != EBADF || fcntl(ready[0], F_GETFD) < 0);
    if (pid < 0 || waitpid(pid, &status, 0) != pid || status) return 3;
    void *result;
    if (pthread_cancel(writer) || write(resume[1], "x", 1) != 1 || pthread_join(writer, &result)) return 4;
    if (result != PTHREAD_CANCELED || active_fd != -1 || fcntl(fd, F_GETFD) != -1 || errno != EBADF) return 5;
    struct stat st;
    return stat(capture_path, &st) || !st.st_size;
}
""", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_record_reopen_refuses_a_replacement_or_symlink(self) -> None:
        result = self._run_probe(r"""
int main(void) {
    configure_capture();
    int fd = open_record();
    if (fd < 0 || close(fd)) return 1;
    if (rename(capture_path, "original")) return 2;
    if (symlink("original", capture_path) || open_record() >= 0) return 3;
    if (unlink(capture_path)) return 4;
    fd = open(capture_path, O_CREAT | O_EXCL | O_RDWR, 0600);
    if (fd < 0 || close(fd)) return 5;
    return open_record() >= 0;
}
""", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_metadata_failure_closes_the_record_descriptor(self) -> None:
        result = self._run_probe(r"""
static int observed = -1;
int fstat(int fd, struct stat *st) { (void)st; observed = fd; errno = EACCES; return -1; }
int main(void) {
    configure_capture();
    if (open_record() >= 0 || observed < 0) return 1;
    return fcntl(observed, F_GETFD) != -1 || errno != EBADF;
}
""", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_process_name_cannot_expand_to_a_parent_directory(self) -> None:
        result = self._run_probe(r"""
#include <sys/prctl.h>
int main(void) {
    if (prctl(PR_SET_NAME, "..", 0, 0, 0)) return 1;
    configure_capture();
    return !strstr(capture_path, "/unknown/out.jsonl");
}
""", "%c/out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_no_capture_descriptor_survives_a_record_or_fork(self) -> None:
        result = self._run_probe(
            "#include <fcntl.h>\n"
            "#include <sys/wait.h>\n"
            "static int fake_ioctl(int fd, unsigned long req, ...) { (void)fd; (void)req; return 0; }\n"
            'ssize_t readlink(const char *p, char *b, size_t n) { (void)p; (void)n; memcpy(b, "/dev/nvidiactl", 14); return 14; }\n'
            "int main(void) {\n"
            "    unsigned char arg[32] = {0};\n"
            '    const char *path = getenv("NV_CAPTURE_OUT");\n'
            "    pthread_once(&ioctl_once, resolve_real_ioctl);\n"
            "    real_ioctl = fake_ioctl;\n"
            "    int fd = open(path, O_CREAT | O_RDWR, 0600), status = 0;\n"
            "    if (fd < 0) return 3;\n"
            "    close(fd);\n"
            "    if (ioctl(0, 0xc020462aUL, arg)) return 4;\n"
            "    /* The application can reuse the number even for the same inode. */\n"
            "    int left_open = fcntl(fd, F_GETFD) != -1;\n"
            "    if (left_open) close(fd);\n"
            "    if (open(path, O_RDWR) != fd || lseek(fd, 0, SEEK_END) <= 0) return 7;\n"
            "    pid_t pid = fork();\n"
            "    if (pid == 0) _exit(fcntl(fd, F_GETFD) == -1 ? 5 : 0);\n"
            "    if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) return 6;\n"
            "    return WEXITSTATUS(status) ? WEXITSTATUS(status) : left_open;\n"
            "}\n", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_shared_file_gets_no_record_without_the_lock(self) -> None:
        body = (
            "#include <fcntl.h>\n"
            "#include <sys/stat.h>\n"
            "int flock(int fd, int op) { (void)fd; (void)op; errno = ENOLCK; return -1; }\n"
            "static int fake_ioctl(int fd, unsigned long req, ...) { (void)fd; (void)req; errno = EPERM; return -1; }\n"
            'ssize_t readlink(const char *p, char *b, size_t n) { (void)p; (void)n; memcpy(b, "/dev/nvidiactl", 14); return 14; }\n'
            "int main(void) {\n"
            "    unsigned char arg[32] = {0};\n"
            "    struct stat st;\n"
            "    pthread_once(&ioctl_once, resolve_real_ioctl);\n"
            "    real_ioctl = fake_ioctl;\n"
            "    if (ioctl(0, 0xc020462aUL, arg) != -1 || errno != EPERM) return 99;\n"
            "    if (stat(capture_path, &st)) return 98;\n"
            "    return st.st_size > 0;\n"
            "}\n")
        shared = self._run_probe(body, "out.jsonl")
        self.assertEqual(shared.returncode, 0, shared.stderr)
        self.assertIn("not capturing", shared.stderr)
        self.assertEqual(self._run_probe(body, "out-%p.jsonl").returncode, 1)

    def test_a_fork_does_not_wait_for_another_process_that_holds_the_file_lock(self) -> None:
        result = self._run_probe(
            "#include <fcntl.h>\n"
            "#include <sys/wait.h>\n"
            "static int fake_ioctl(int fd, unsigned long req, ...) { (void)fd; (void)req; return 0; }\n"
            'ssize_t readlink(const char *p, char *b, size_t n) { (void)p; (void)n; memcpy(b, "/dev/nvidiactl", 14); return 14; }\n'
            "static void *captured(void *arg) { ioctl(0, 0xc020462aUL, arg); return NULL; }\n"
            "int main(void) {\n"
            "    unsigned char arg[32] = {0};\n"
            "    struct stat st;\n"
            "    pthread_t thread;\n"
            "    int status;\n"
            "    pthread_once(&ioctl_once, resolve_real_ioctl);\n"
            "    real_ioctl = fake_ioctl;\n"
            '    int other = open(getenv("NV_CAPTURE_OUT"), O_CREAT | O_RDWR, 0600);\n'
            "    if (other < 0 || flock(other, LOCK_EX)) return 98;\n"
            "    if (pthread_create(&thread, NULL, captured, arg)) return 97;\n"
            "    usleep(200000); /* the thread waits for the file now */\n"
            "    alarm(5);\n"
            "    pid_t pid = fork();\n"
            "    if (pid == 0) _exit(0);\n"
            "    if (waitpid(pid, &status, 0) != pid || status) return 96;\n"
            "    if (fstat(other, &st) || st.st_size) return 95; /* and it has written nothing */\n"
            "    flock(other, LOCK_UN);\n"
            "    pthread_join(thread, NULL);\n"
            "    return fstat(other, &st) || !st.st_size;\n"
            "}\n", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_file_lock_that_stays_held_costs_records_not_the_program(self) -> None:
        result = self._run_probe(
            "#include <fcntl.h>\n"
            "static int fake_ioctl(int fd, unsigned long req, ...) { (void)fd; (void)req; return 0; }\n"
            'ssize_t readlink(const char *p, char *b, size_t n) { (void)p; (void)n; memcpy(b, "/dev/nvidiactl", 14); return 14; }\n'
            "int main(void) {\n"
            "    unsigned char arg[32] = {0};\n"
            "    struct stat st;\n"
            "    pthread_once(&ioctl_once, resolve_real_ioctl);\n"
            "    real_ioctl = fake_ioctl;\n"
            '    int other = open(getenv("NV_CAPTURE_OUT"), O_CREAT | O_RDWR, 0600);\n'
            "    if (other < 0 || flock(other, LOCK_EX)) return 98;\n"
            "    alarm(20);\n"
            "    if (ioctl(0, 0xc020462aUL, arg)) return 97;\n"
            "    alarm(1); /* only the first call waits */\n"
            "    for (int i = 0; i < 100; i++)\n"
            "        if (ioctl(0, 0xc020462aUL, arg)) return 96;\n"
            "    if (fstat(other, &st) || st.st_size) return 95;\n"
            "    flock(other, LOCK_UN);\n"
            "    if (ioctl(0, 0xc020462aUL, arg)) return 94;\n"
            "    return fstat(other, &st) || !st.st_size;\n"
            "}\n", "out.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr.count("not capturing"), 1)

    def test_settings_of_the_parent_do_not_outlive_a_changed_environment(self) -> None:
        result = self._run_probe(
            "#include <sys/wait.h>\n"
            "int main(void) {\n"
            '    int status = 0;\n'
            '    setenv("NV_CAPTURE_UVM_ABI", "620", 1);\n'
            "    pthread_once(&out_once, configure_capture);\n"
            "    if (!capture_path[0] || !per_process || uvm_abi != 620) return 3;\n"
            "    pid_t pid = fork();\n"
            "    if (pid == 0) {\n"
            '        setenv("NV_CAPTURE_OUT", "/dev/null", 1);\n'
            '        unsetenv("NV_CAPTURE_UVM_ABI");\n'
            "        pthread_once(&out_once, configure_capture);\n"
            '        _exit(strcmp(capture_path, "/dev/null") || per_process || uvm_abi);\n'
            "    }\n"
            "    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) return 6;\n"
            "    return WEXITSTATUS(status);\n"
            "}\n", "out-%p.jsonl")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_capture_stream_is_close_on_exec(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            probe_c, probe_bin = root / "cloexec.c", root / "cloexec"
            probe_c.write_text(
                f'#include "{ROOT / "tools" / "ioctl_capture" / "nv_ioctl_capture.c"}"\n'
                "#include <fcntl.h>\n"
                "int main(void) {\n"
                "    configure_capture();\n"
                "    int fd = open_record();\n"
                "    if (fd < 0) return 3;\n"
                "    int flags = fcntl(fd, F_GETFD);\n"
                "    return (flags >= 0 && (flags & FD_CLOEXEC)) ? 0 : 4;\n"
                "}\n"
            )
            _run(["gcc", "-O1", "-Wall", "-Werror", "-o", str(probe_bin), str(probe_c), "-ldl", "-pthread"], check=True)
            result = _run(
                [str(probe_bin)],
                env=dict(os.environ, NV_CAPTURE_OUT=str(root / "out.jsonl")),
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_controls_cli_reproduces_stock_table(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        expected = (ROOT / "captures" / "golden" / "controls.tsv").read_text()
        result = _run(
            [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py"),
             "controls", str(capture)], capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], "# cmd\tparams_size\tstatus\tcount")
        self.assertEqual(
            result.stdout.splitlines()[1:],
            [line for line in expected.splitlines() if line and not line.startswith("#")],
        )

    def test_controls_cli_rejects_malformed_input_without_partial_output(self) -> None:
        good = {"kind": "control", "cmd": 1, "size": 4, "status": 0}
        for bad in [dict(good, size=None), dict(good, cmd=True), dict(good, status=-1),
                    {"kind": "control", "cmd": 1, "size": 4}]:
            with self.subTest(bad=bad), tempfile.TemporaryDirectory() as td:
                path = Path(td) / "golden.json"
                path.write_text(json.dumps({"workloads": {"sample": [good, bad]}}))
                result = _run(
                    [sys.executable, str(ROOT / "tools/ioctl_capture/replay_diff.py"),
                     "controls", str(path)], capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertIn("sample: incomplete RM control record", result.stderr)

    def test_golden_controls_tsv_matches_stock_capture(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        tsv = ROOT / "captures" / "golden" / "controls.tsv"
        expected = _group_capture_controls(capture)
        self.assertGreater(len(expected), 0)
        mismatches = _diff_controls_tsv(capture, tsv)
        self.assertEqual(mismatches, [], "\n".join(mismatches))

    def test_controls_tsv_detects_missing_or_altered_counts(self) -> None:
        capture = ROOT / "captures" / "golden" / "stock-620.73.04.json"
        tsv = ROOT / "captures" / "golden" / "controls.tsv"
        lines = tsv.read_text(encoding="utf-8").splitlines()
        first_data_idx = next(i for i, line in enumerate(lines) if line.strip() and not line.lstrip().startswith("#"))
        first_cols = lines[first_data_idx].split("\t")
        first_cmd = first_cols[0]

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)

            # Dropping a row from controls.tsv must fail and identify the missing command.
            dropped = root / "dropped.tsv"
            dropped.write_text(
                "\n".join(lines[:first_data_idx] + lines[first_data_idx + 1 :]) + "\n",
                encoding="utf-8",
            )
            mismatches = _diff_controls_tsv(capture, dropped)
            self.assertEqual(len(mismatches), 1)
            self.assertIn(f"cmd={first_cmd}", mismatches[0])
            self.assertIn("actual count=0", mismatches[0])

            # Changing a count by one must fail and report both expected and actual counts.
            altered = root / "altered.tsv"
            orig_count = int(first_cols[3], 0)
            altered_cols = [*first_cols[:3], str(orig_count + 1)]
            altered_lines = list(lines)
            altered_lines[first_data_idx] = "\t".join(altered_cols)
            altered.write_text("\n".join(altered_lines) + "\n", encoding="utf-8")
            mismatches = _diff_controls_tsv(capture, altered)
            self.assertEqual(len(mismatches), 1)
            self.assertIn(f"cmd={first_cmd}", mismatches[0])
            self.assertIn(f"expected count={orig_count}", mismatches[0])
            self.assertIn(f"actual count={orig_count + 1}", mismatches[0])


class RmAllocParamSizeTests(unittest.TestCase):
    def test_the_table_is_the_620_class_sizes_with_580_for_the_rest(self):
        row = re.compile(r"class: 0x([0-9a-f]+),\s*internal_class: 0x[0-9a-f]+,\s*parameter_size: (\d+),")

        def sizes(path):
            found = {int(c, 16): int(n) for c, n in row.findall((ROOT / path).read_text())}
            self.assertGreater(len(found), 200, path)
            return found

        r580 = sizes("src/nvidia/src/resources.rs")
        want = r580 | sizes("src/nvidia/src/profile/v620_85_02/tables.rs")
        text = (ROOT / "tools/ioctl_capture/rm_alloc_param_sizes.h").read_text()
        rows = [(int(c, 16), int(n), int(o)) for c, n, o in re.findall(r"\{ 0x([0-9a-f]+)u, (\d+)u, (\d+)u \}", text)]
        # sorted, for the binary search
        self.assertEqual(rows, sorted((c, n, r580[c] if r580.get(c, n) != n else 0) for c, n in want.items() if n))


if __name__ == "__main__":
    unittest.main()
