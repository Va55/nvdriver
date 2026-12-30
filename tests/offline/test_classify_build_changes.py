"""Offline unit tests for tools/classify_build_changes.py (#4365)."""
import subprocess
import tempfile
import unittest
from pathlib import Path

from tools.classify_build_changes import (
    changed_paths_for_pr_head,
    classify_paths,
    is_fast_path_doc,
    main,
)


class ClassifyBuildChangesTests(unittest.TestCase):
    def test_root_and_docs_markdown_are_fast_path(self):
        for path in ("README.md", "CONTRIBUTING.md", "docs/INSTALL.md", "docs/sub/guide.md"):
            self.assertTrue(is_fast_path_doc(path), path)
        self.assertEqual(classify_paths(["README.md", "docs/INSTALL.md"]), (True, False))

    def test_excluded_docs_and_non_docs_require_full_gate(self):
        for path in (
            "docs/REPLAY_TESTING.md",
            "docs/PARITY_LEDGER.md",
            "docs/OPERATION_INVENTORY_TRIAGE.md",
            "packaging/arch/README.md",
            "src/nvidia/src/lib.rs",
            "docs/script.sh",
        ):
            self.assertFalse(is_fast_path_doc(path), path)
            self.assertEqual(classify_paths(["README.md", path]), (False, False))

    def test_stock_divergences_triggers_sd_id_check(self):
        self.assertEqual(classify_paths(["docs/STOCK_DIVERGENCES.md"]), (True, True))
        self.assertEqual(
            classify_paths(["docs/STOCK_DIVERGENCES.md", "src/nvidia/src/lib.rs"]),
            (False, False),
        )

    def test_empty_diff_fails_closed(self):
        self.assertEqual(classify_paths([]), (False, False))

    def test_changed_paths_requires_two_parent_merge_and_no_renames(self):
        calls = []

        def fake_run(argv, **_kwargs):
            calls.append(argv)
            if argv[:2] == ["git", "rev-parse"]:
                return subprocess.CompletedProcess(argv, 0, b"deadbeef\n", b"")
            return subprocess.CompletedProcess(
                argv, 0, b"docs/PARITY_LEDGER.md\0docs/NEW_NAME.md\0", b""
            )

        paths = changed_paths_for_pr_head(run_fn=fake_run)
        self.assertEqual(paths, ["docs/PARITY_LEDGER.md", "docs/NEW_NAME.md"])
        self.assertIn("--no-renames", calls[1])
        self.assertEqual(classify_paths(paths), (False, False))

    def test_non_merge_head_or_git_error_fails_closed(self):
        def missing_parent(argv, **_kwargs):
            return subprocess.CompletedProcess(argv, 1, b"", b"")

        self.assertIsNone(changed_paths_for_pr_head(run_fn=missing_parent))

        def diff_fails(argv, **_kwargs):
            rc = 0 if argv[:2] == ["git", "rev-parse"] else 128
            return subprocess.CompletedProcess(argv, rc, b"", b"fatal")

        self.assertIsNone(changed_paths_for_pr_head(run_fn=diff_fails))

    def test_main_non_pr_always_runs_full_gate(self):
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "out"
            rc = main(event_name="push", output_path=str(out))
            self.assertEqual(rc, 0)
            self.assertEqual(out.read_text(encoding="utf-8"), "docs_only=false\n")

    def test_main_runs_stock_divergence_unittest_when_touched(self):
        calls = []

        def fake_run(argv, **_kwargs):
            calls.append(argv)
            if argv[:2] == ["git", "rev-parse"]:
                return subprocess.CompletedProcess(argv, 0, b"abc\n", b"")
            if argv[:2] == ["git", "diff"]:
                return subprocess.CompletedProcess(argv, 0, b"docs/STOCK_DIVERGENCES.md\0", b"")
            return subprocess.CompletedProcess(argv, 0, b"", b"")

        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "out"
            rc = main(event_name="pull_request", output_path=str(out), run_fn=fake_run)
            self.assertEqual(rc, 0)
            self.assertEqual(out.read_text(encoding="utf-8"), "docs_only=true\n")
            self.assertTrue(any("test_stock_divergence_ids.py" in " ".join(c) for c in calls))


if __name__ == "__main__":
    unittest.main()
