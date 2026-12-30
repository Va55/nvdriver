import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/check_original_live_timer_init.py"
DEFAULT, CONFIG, LOAD = "_nv059507rm", "_nv059487rm", "_nv059665rm"
SYMBOLS = {DEFAULT: "0x1000", CONFIG: "0x2000", LOAD: "0x3000"}


def samples():
    rows = []
    for owner in range(8):
        gpu = 0x10000 + owner * 0x4000
        rows.extend([
            (DEFAULT, f"DI:{gpu + 0x1e08:#x} SI:{gpu:#x}"),
            (CONFIG, f"DI:{gpu:#x} SI:{4_000_000:#x} DX:0x8"),
            (LOAD, f"DI:{gpu:#x} SI:{0x40000 + owner * 0x100:#x} DX:0x0"),
        ])
    rows.extend([
        (DEFAULT, "DI:0x11e08 SI:0x10000"),
        (CONFIG, f"DI:0x10000 SI:{30_000_000:#x} DX:0x8"),
        (DEFAULT, "DI:0x11e08 SI:0x10000"),
        (CONFIG, f"DI:0x10000 SI:{4_000_000:#x} DX:0x8"),
    ])
    return rows


class TimerInitSequencesTest(unittest.TestCase):
    def test_requires_complete_sequences_for_eight_distinct_owners(self):
        complete = samples()
        repeated = complete.copy()
        repeated[3:6] = complete[:3]
        for rows, expected, failed_check in (
            (complete, 0, None),
            (complete[:-1], 1, "all_28_samples_parsed"),
            (repeated, 1, "eight_distinct_gpu_and_timer_owners"),
        ):
            with self.subTest(failed_check=failed_check), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                perf = b"synthetic"
                (root / "perf.data").write_bytes(perf)
                snapshot = {"sha256": {}, "bindings": {str(i): "nvidia" for i in range(8)}, "symbols": SYMBOLS}
                (root / "before.json").write_text(json.dumps(snapshot))
                (root / "after.json").write_text(json.dumps({
                    **snapshot, "perf_sha256": hashlib.sha256(perf).hexdigest(),
                }))
                (root / "rea-capture.json").write_text(json.dumps({"structuredContent": {
                    "evidence_id": "synthetic", "limitations": [],
                    "normalized_result": {"exit": {"code": 0}, "frames": [{
                        "data": '{"passed":true,"verified_words":64,"context_destroyed":true}',
                    }]},
                }}))
                (root / "perf-dump.txt").write_text("")
                (root / "perf-script.txt").write_text("".join(
                    f"app 1/1 1.{i:09d}: mem:{SYMBOLS[symbol]}:x: {SYMBOLS[symbol][2:]} {symbol} ABI:2 {regs}\n"
                    for i, (symbol, regs) in enumerate(rows)
                ))
                run = subprocess.run([sys.executable, str(SCRIPT), str(root)],
                                     capture_output=True, text=True, timeout=10)
                self.assertEqual(run.returncode, expected, run.stderr or run.stdout)
                checks = json.loads(run.stdout)["checks"]
                if failed_check:
                    self.assertFalse(checks[failed_check])
