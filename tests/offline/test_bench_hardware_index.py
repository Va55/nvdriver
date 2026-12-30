import importlib.util
from pathlib import Path
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/bench_hardware_index.py"
SPEC = importlib.util.spec_from_file_location("bench_hardware_index", SCRIPT)
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)


class HardwareIndexSamplesTest(unittest.TestCase):
    def test_complete_batches_are_parsed(self):
        output = "\n".join(f"{i}.5" for i in range(11))
        self.assertEqual(bench.parse_samples(output, "baseline"), [i + 0.5 for i in range(11)])

    def test_incomplete_or_extra_batches_are_rejected_on_either_side(self):
        for side in ("baseline", "candidate"):
            for count in (0, 10, 12):
                with self.subTest(side=side, count=count):
                    with self.assertRaisesRegex(ValueError, f"{side}: expected 11 timing samples, got {count}"):
                        bench.parse_samples("1.0\n" * count, side)
