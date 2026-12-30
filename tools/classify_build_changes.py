#!/usr/bin/env python3
"""Classify PR changes for the Build gate docs-only fast-path (#4365).

Fails closed (`docs_only=false`) on non-PR events, non-merge checkouts (missing
`HEAD^2`), git errors, empty diffs, or any path outside allowed Markdown docs.
"""
from __future__ import annotations

import os
import subprocess
import sys

EXCLUDED_DOCS = frozenset({
    "docs/REPLAY_TESTING.md",
    "docs/PARITY_LEDGER.md",
    "docs/OPERATION_INVENTORY_TRIAGE.md",
})
STOCK_DIVERGENCES = "docs/STOCK_DIVERGENCES.md"


def is_fast_path_doc(path: str) -> bool:
    """Return True when `path` is a Markdown doc eligible for the CI fast-path."""
    if not path.endswith(".md"):
        return False
    if "/" in path and not path.startswith("docs/"):
        return False
    return path not in EXCLUDED_DOCS


def classify_paths(paths: list[str]) -> tuple[bool, bool]:
    """Return `(docs_only, check_stock_divergences)`. Fails closed on empty list."""
    if not paths:
        return (False, False)
    docs_only = all(is_fast_path_doc(p) for p in paths)
    return (docs_only, docs_only and STOCK_DIVERGENCES in paths)


def changed_paths_for_pr_head(run_fn=subprocess.run) -> list[str] | None:
    """Return changed paths between `HEAD^1` and `HEAD` for a 2-parent PR merge commit.

    Returns `None` (fail closed) if `HEAD^2` does not exist or `git diff` fails.
    """
    parent_check = run_fn(
        ["git", "rev-parse", "--verify", "-q", "HEAD^2"],
        capture_output=True,
        check=False,
    )
    if parent_check.returncode != 0:
        print("HEAD is not a 2-parent PR merge commit: failing closed to full gate", file=sys.stderr)
        return None

    proc = run_fn(
        ["git", "diff", "--name-only", "-z", "--no-renames", "HEAD^1", "HEAD"],
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        print("git diff failed: failing closed to full gate", file=sys.stderr)
        return None

    paths = [p.decode("utf-8", "surrogateescape") for p in proc.stdout.split(b"\0") if p]
    return paths if paths else None


def write_github_output(docs_only: bool, output_path: str | None = None) -> None:
    path = output_path or os.environ["GITHUB_OUTPUT"]
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(f"docs_only={'true' if docs_only else 'false'}\n")


def main(event_name: str | None = None, output_path: str | None = None, run_fn=subprocess.run) -> int:
    ev = os.environ.get("EVENT_NAME", "") if event_name is None else event_name
    if ev != "pull_request":
        print("non-PR event: running full gate")
        write_github_output(False, output_path)
        return 0

    paths = changed_paths_for_pr_head(run_fn=run_fn)
    if paths is None:
        write_github_output(False, output_path)
        return 0

    docs_only, check_sd = classify_paths(paths)
    print(f"changed={len(paths)} docs_only={docs_only}")
    for path in paths[:20]:
        print(f"  {path}")

    if check_sd:
        print(f"running test_stock_divergence_ids.py for {STOCK_DIVERGENCES}")
        run_fn(
            [sys.executable, "-m", "unittest", "tests/offline/test_stock_divergence_ids.py"],
            check=True,
        )

    write_github_output(docs_only, output_path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
