import contextlib
import importlib.util
import io
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location("pr_labels", ROOT / "tools/pr_labels.py")
pl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pl)


def f(name, add=0, dele=0):
    return {"filename": name, "additions": add, "deletions": dele}


class SizeBoundaries(unittest.TestCase):
    def test_boundaries(self):
        cases = [(0, "XS"), (10, "XS"), (11, "S"), (50, "S"), (51, "M"),
                 (200, "M"), (201, "L"), (500, "L"), (501, "XL")]
        for n, want in cases:
            self.assertEqual(pl.size_label(n), "size/" + want, n)

    def test_additions_and_deletions_both_count(self):
        size, _, lines = pl.classify([f("src/a.rs", 6, 5)])
        self.assertEqual((size, lines), ("size/S", 11))


class Filtering(unittest.TestCase):
    def test_ignored_paths_not_counted_and_no_area(self):
        files = [f(p, 1000, 1000) for p in (
            "reports/x.json", "captures/a/b.txt", "analysis/c.md", "licenses/L",
            "HANDOFF.md", "Cargo.lock", "src/nvidia/Cargo.lock", "x/y.bin")]
        size, areas, lines = pl.classify(files)
        self.assertEqual((size, areas, lines), ("size/XS", set(), 0))

    def test_ignored_mixed_with_real(self):
        size, areas, lines = pl.classify([f("reports/x.json", 9999), f("tools/a.py", 3, 2)])
        self.assertEqual((size, areas, lines), ("size/XS", {"area/tools"}, 5))

    def test_similar_prefix_is_not_ignored(self):
        self.assertFalse(pl.is_ignored("reports_tool/a.py"))
        self.assertFalse(pl.is_ignored("tools/Cargo.lock.py"))


class Areas(unittest.TestCase):
    def test_each_area(self):
        cases = {
            "src/nvidia/src/a.rs": {"area/rust-core"},
            "kernel-open/x.c": {"area/kernel-c"},
            "tools/a.py": {"area/tools"},
            "tests/offline/t.py": {"area/tests"},
            "docs/A.md": {"area/docs"},
            "README.md": {"area/docs"},
            "packaging/deb/c": {"area/packaging"},
            "dkms.conf": {"area/packaging"},
            "install.sh": {"area/packaging"},
            ".github/workflows/build.yml": {"area/ci"},
            "Makefile": set(),
        }
        for path, want in cases.items():
            self.assertEqual(pl.area_labels(path), want, path)

    def test_firmware_combines_with_directory_area(self):
        self.assertEqual(pl.area_labels("src/nvidia/src/gpu/ga10x_gsp.rs"),
                         {"area/rust-core", "area/firmware"})
        self.assertEqual(pl.area_labels(".github/workflows/gsp-firmware.yml"),
                         {"area/ci", "area/firmware"})

    def test_several_areas_for_one_pr(self):
        _, areas, _ = pl.classify([f("src/a.rs", 1), f("docs/a.md", 1), f("tests/t.py", 1)])
        self.assertEqual(areas, {"area/rust-core", "area/docs", "area/tests"})


class Plan(unittest.TestCase):
    def test_swap_size_label_keeps_foreign_labels(self):
        add, rem = pl.plan({"size/S", "bug", "area/tools"}, {"size/M", "area/tools"})
        self.assertEqual((add, rem), ({"size/M"}, {"size/S"}))

    def test_nothing_to_do(self):
        self.assertEqual(pl.plan({"size/XS", "x"}, {"size/XS"}), (set(), set()))

    def test_unmanaged_label_never_removed(self):
        add, rem = pl.plan({"duplicate", "needs-split"}, {"size/XS"})
        self.assertEqual((add, rem), ({"size/XS"}, set()))


class Completeness(unittest.TestCase):
    def test_short_list_is_refused(self):
        with self.assertRaises(pl.IncompleteFileList):
            pl.check_complete([f("a")] * 2999, 3001)

    def test_complete_list_passes(self):
        pl.check_complete([f("a")] * 3, 3)
        pl.check_complete([], 0)


class LabelNameEncoding(unittest.TestCase):
    def test_slash_is_one_path_segment(self):
        self.assertEqual(pl.quote("size/XS", safe=""), "size%2FXS")


class ApplyGuards(unittest.TestCase):
    def test_missing_replacement_leaves_existing_label(self):
        stderr = io.StringIO()
        with (
            patch.object(pl, "repo_labels", return_value={"size/S"}),
            patch.object(pl, "fetch_files", return_value=[f("Makefile", 1)]),
            patch.object(pl, "fetch_labels", return_value={"size/S"}),
            patch.object(pl, "_gh", side_effect=AssertionError("unexpected label write")) as gh,
            contextlib.redirect_stderr(stderr),
        ):
            self.assertEqual(pl.main(["--pr", "1", "--apply"]), 1)
        gh.assert_not_called()
        self.assertIn("labels missing in repo: size/XS", stderr.getvalue())


class PrForSha(unittest.TestCase):
    def test_finds_the_pr_with_that_head_and_none_otherwise(self):
        rows = [{"number": 7, "sha": "aaa"}, {"number": 9, "sha": "bbb"}]
        saved = pl._gh_lines
        pl._gh_lines = lambda args: rows
        try:
            self.assertEqual(pl.pr_for_sha("o/r", "bbb"), 9)
            self.assertIsNone(pl.pr_for_sha("o/r", "ccc"))
        finally:
            pl._gh_lines = saved


if __name__ == "__main__":
    unittest.main()
