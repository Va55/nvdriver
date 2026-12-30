# SPDX-License-Identifier: MIT
import contextlib
import io
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import compare_class_lists as report


def capture(words=(0, 0x41, 0xc5c0)):
    n = len(words)
    size = (200 - n) * 4
    samples = [dict(classes=list(words), count=n, input_count=count, seed=seed,
                    tail_bytes=size, tail_unchanged=True, tail_preserved=size, tail_zero=0)
               for count, seed in ((0, "0xa5"), (1, "0x5a"), (0, "0x3c"))]
    return dict(model="tu102", version="580.178.04", v1=list(words), v1_count=n,
                v2=samples, lists_equal=True)


class ClassLists(unittest.TestCase):
    def test_order_and_multiplicity(self):
        self.assertTrue(report.compare(capture(), capture())["passed"])
        for words, first, missing, extra in (
                ((0, 0xc5c0, 0x41), 1, [], []),
                ((0, 0x41), 2, ["0xc5c0"], []),
                ((0, 0x41, 0xc5c0, 0x41, 0x41), 3, [], ["0x41", "0x41"])):
            with self.subTest(words=words):
                result = report.compare(capture(), capture(words))
                self.assertFalse(result["passed"])
                self.assertEqual(result["v1"], dict(first_difference=first, missing=missing, extra=extra))

    def test_each_sample_on_either_side_is_checked(self):
        for i, seed in enumerate(("0xa5", "0x5a", "0x3c")):
            for side in (0, 1):
                with self.subTest(seed=seed, side=side):
                    pair = [capture(), capture()]
                    pair[side]["v2"][i]["classes"].reverse()
                    pair[side]["lists_equal"] = False
                    result = report.compare(*pair)
                    self.assertFalse(result["passed"])
                    self.assertEqual(result["v2"][seed]["classes"]["first_difference"], 0)

    def test_matching_corruption_is_not_a_pass(self):
        seeds = ("0xa5", "0x5a", "0x3c")
        intact = dict(tail_bytes=788, tail_preserved=788, tail_zero=0, tail_unchanged=True)
        for i, seed in enumerate(seeds):
            damaged = dict(tail_bytes=788, tail_preserved=786 - i, tail_zero=i + 1,
                           tail_unchanged=False)
            sample = capture()
            sample["v2"][i].update(damaged)
            for sides in (("stock",), ("candidate",), ("stock", "candidate")):
                with self.subTest(seed=seed, sides=sides):
                    pair = [sample if side in sides else capture() for side in ("stock", "candidate")]
                    result = report.compare(*pair)
                    self.assertFalse(result["passed"])
                    for fill in seeds:
                        for side in ("stock", "candidate"):
                            expected = damaged if fill == seed and side in sides else intact
                            self.assertEqual(result["v2"][fill][side], expected)

    def test_reject_inconsistent_or_unpaired_inputs(self):
        for field, value in (("model", "ad102"), ("version", "620.0"), ("v1_count", 3.0),
                             ("v1", [0, True, 2]), ("v2", []), ("lists_equal", 1)):
            with self.subTest(field=field), self.assertRaises(ValueError):
                report.compare(capture(), {**capture(), field: value})
        for field, value in (("tail_zero", 1), ("seed", "0x5a"), ("input_count", False),
                             ("tail_unchanged", False), ("tail_preserved", -1), ("tail_bytes", 787),
                             ("classes", [0, 1, 65536]), ("classes", [0, 2, 3]), ("count", 200)):
            sample = capture()
            sample["v2"][0][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                report.compare(sample, capture())

    def test_cli_distinguishes_mismatch_and_invalid_evidence(self):
        with TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()) as stdout:
            a, b = Path(tmp) / "a", Path(tmp) / "b"
            a.write_text(json.dumps(capture()))
            b.write_text(json.dumps(capture((0, 1))))
            self.assertEqual(report.main([str(a), str(b)]), 1)
            self.assertFalse(json.loads(stdout.getvalue())["passed"])
            for text in ("{}", "null", '{"v1":1,"v1":2}', "NaN", "{"):
                b.write_text(text)
                with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exc:
                    report.main([str(a), str(b)])
                self.assertEqual(exc.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
