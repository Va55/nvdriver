import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))  # pr_dupes imports its sibling pr_labels
_spec = importlib.util.spec_from_file_location("pr_dupes", ROOT / "tools/pr_dupes.py")
pd = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pd)


def pr(n, files, title="t"):
    return {"number": n, "title": title, "files": files}


class Pairs(unittest.TestCase):
    def test_identical_sets_are_found(self):
        pairs = pd.find_pairs([pr(1, ["a", "b"]), pr(2, ["b", "a"])])
        self.assertEqual([(p["a"], p["b"], p["ratio"]) for p in pairs], [(1, 2, 1.0)])

    def test_threshold_is_strictly_above(self):
        # 3 shared of 5 total = 0.6 exactly: not a candidate; 4 of 5 = 0.8 is.
        self.assertEqual(pd.find_pairs([pr(1, ["a", "b", "c", "d"]), pr(2, ["a", "b", "c", "e"])]), [])
        got = pd.find_pairs([pr(1, ["a", "b", "c", "d", "x"]), pr(2, ["a", "b", "c", "d", "y"])])
        self.assertEqual(len(got), 1)

    def test_filtered_paths_do_not_count(self):
        pairs = pd.find_pairs([pr(1, ["HANDOFF.md", "reports/a.json", "x"]),
                               pr(2, ["HANDOFF.md", "reports/a.json", "y"])])
        self.assertEqual(pairs, [])

    def test_unequal_file_sets_score_the_same_in_either_order(self):
        larger = pr(1, ["a", "b", "c", "d", "e"], "larger")
        for files, expected in ((["a", "b", "c"], []), (["a", "b", "c", "d"], [{
            "a": 1, "b": 2, "ratio": 0.8, "shared": 4,
            "title_a": "larger", "title_b": "smaller",
        }])):
            smaller = pr(2, files, "smaller")
            for prs in ([larger, smaller], [smaller, larger]):
                with self.subTest(files=files, order=[p["number"] for p in prs]):
                    self.assertEqual(pd.find_pairs(prs), expected)

    def test_only_filtered_files_never_match(self):
        self.assertEqual(pd.find_pairs([pr(1, ["HANDOFF.md"]), pr(2, ["HANDOFF.md"])]), [])

    def test_sorted_best_first_and_stable(self):
        pairs = pd.find_pairs([pr(1, ["a", "b", "c", "d", "x"]), pr(2, ["a", "b", "c", "d", "y"]),
                               pr(3, ["a", "b", "c", "d", "x"])])
        self.assertEqual([(p["a"], p["b"]) for p in pairs], [(1, 3), (1, 2), (2, 3)])


class Render(unittest.TestCase):
    def test_table_escapes_title(self):
        pairs = pd.find_pairs([pr(1, ["a"], "x | y\n@bob"), pr(2, ["a"], "z")])
        md = pd.render(pairs, 20)
        self.assertIn("x \\| y @\u200bbob", md)
        self.assertEqual(md.count("\n| 100%"), 1)

    def test_top_limits_rows(self):
        pairs = pd.find_pairs([pr(i, ["a"]) for i in range(1, 6)])
        self.assertEqual(len(pairs), 10)
        self.assertEqual(pd.render(pairs, 3).count("\n| 100%"), 3)


if __name__ == "__main__":
    unittest.main()
