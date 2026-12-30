from pathlib import Path
import runpy
import unittest


parse_samples = runpy.run_path(
    str(Path(__file__).resolve().parents[2] / "tools/bench_rmapi_cache.py")
)["parse_samples"]


class CacheSamplesTests(unittest.TestCase):
    def test_requires_complete_consistent_measurements(self):
        rows = [f"{name},{pair},2.5,2,42" for name in ("first", "middle", "last", "miss", "mixed")
                for pair in range(9)]
        groups = parse_samples("\n".join(reversed(rows)))
        self.assertEqual(len(groups), 5)
        self.assertEqual({row["pair"] for row in groups["first"]}, set(range(9)))
        for invalid, reason in (
            ([], "nine pairs"),
            (rows[:-9], "nine pairs"),
            (rows[:-1], "nine pairs"),
            (rows[:-1] + [rows[-2]], "duplicate sample"),
            (rows[:-1] + ["other,8,2.5,2,42"], "unexpected"),
            (rows[:-1] + ["mixed,8,nan,2,42"], "invalid timing"),
            (rows[:-1] + ["mixed,8,2.5,2,43"], "inconsistent checksum"),
        ):
            with self.subTest(reason=reason, count=len(invalid)):
                with self.assertRaisesRegex(ValueError, reason):
                    parse_samples("\n".join(invalid))
