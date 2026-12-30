#!/usr/bin/env python3
"""Nudge draft PRs that have had no update for a while. Never closes anything.

A draft with no update for --days days (default 21), without the label
keep-open or draft-stale and without an earlier nudge comment, gets one friendly
comment (marker <!-- draft-nudge -->) and the label draft-stale. At most --limit
(default 20) drafts per run. A PR that is no longer a draft, or whose author
answered after the nudge, loses draft-stale again.

Only the GitHub API is used; PR code is never checked out or run.

  DRY=1 python3 tools/draft_nudge.py        # print what would happen
  python3 tools/draft_nudge.py              # do it
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from datetime import datetime, timedelta, timezone

MARKER = "<!-- draft-nudge -->"
PENDING = "<!-- draft-nudge-pending -->"
LABEL = "draft-stale"
EXEMPT = "keep-open"
COMMENT = (
    "This draft has had no update for {days} days. Are you still working on it? "
    "Mark it ready for review when it is, or reply here and we will keep it open. "
    "Drafts are not closed automatically. A draft is not reviewed until it is "
    "marked ready.\n\n" + MARKER
)


def parse_time(s: str) -> datetime:
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def wants_nudge(pr: dict, now: datetime, days: int) -> bool:
    """pr: number, isDraft, updatedAt, labels (names), hasMarker."""
    if not pr["isDraft"] or pr.get("hasMarker"):
        return False
    if EXEMPT in pr["labels"] or LABEL in pr["labels"]:
        return False
    return now - parse_time(pr["updatedAt"]) >= timedelta(days=days)


def select(prs: list[dict], now: datetime, days: int, limit: int) -> list[dict]:
    """Oldest-updated first, at most `limit`."""
    if limit < 0:
        raise ValueError(f"limit must be >= 0, got {limit}")
    due = [p for p in prs if wants_nudge(p, now, days)]
    due.sort(key=lambda p: p["updatedAt"])
    return due[:limit]


def answered(comments: list[dict], author: str) -> bool:
    """True when the PR author commented after the nudge."""
    nudges = [c for c in comments if MARKER in c["body"]]
    if not nudges:
        return False
    last = max(nudges, key=lambda c: c["created_at"])
    return any(
        c["created_at"] > last["created_at"]
        and c["user"] == author
        and MARKER not in c["body"]
        for c in comments
    )


def _gh(args: list[str], stdin: str | None = None) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True, timeout=120, input=stdin
    ).stdout


def _api_list(path: str, jq: str) -> list[dict]:
    out = _gh(["api", "--paginate", path, "--jq", jq])
    return [json.loads(x) for x in out.splitlines() if x.strip()]


def open_prs(repo: str) -> list[dict]:
    rows = _api_list(
        f"repos/{repo}/pulls?state=open&per_page=100",
        ".[] | {number, author: .user.login, isDraft: .draft, updatedAt: .updated_at, labels: [.labels[].name]}",
    )
    return rows


def comments(repo: str, pr: int) -> list[dict]:
    return _api_list(
        f"repos/{repo}/issues/{pr}/comments?per_page=100",
        ".[] | {id, user: .user.login, created_at, body}",
    )


def post(repo: str, pr: int, days: int) -> None:
    result = _gh(["api", f"repos/{repo}/issues/{pr}/comments", "-F", "body=@-"],
                 stdin=COMMENT.format(days=days) + "\n" + PENDING)
    comment_id = json.loads(result)["id"]
    _gh(["api", f"repos/{repo}/issues/{pr}/labels", "-f", f"labels[]={LABEL}"])
    finish(repo, comment_id, COMMENT.format(days=days))


def finish(repo: str, comment_id: int, body: str) -> None:
    _gh(["api", "-X", "PATCH", f"repos/{repo}/issues/comments/{comment_id}", "-F", "body=@-"],
        stdin=body.replace("\n" + PENDING, ""))


def unlabel(repo: str, pr: int) -> None:
    _gh(["api", "-X", "DELETE", f"repos/{repo}/issues/{pr}/labels/{LABEL}"])


def label(repo: str, pr: int) -> None:
    _gh(["api", f"repos/{repo}/issues/{pr}/labels", "-f", f"labels[]={LABEL}"])


def run(repo: str, days: int, limit: int, dry: bool, now: datetime | None = None,
        fetch=open_prs, fetch_comments=comments, do_post=post, do_unlabel=unlabel,
        do_label=label, do_finish=finish) -> int:
    if limit < 0:
        raise ValueError(f"limit must be >= 0, got {limit}")
    now = now or datetime.now(timezone.utc)
    prs = fetch(repo)
    remaining = limit
    for p in prs:
        if not p["isDraft"] or EXEMPT in p["labels"]:
            continue
        cs = fetch_comments(repo, p["number"])
        pending = [c for c in cs if c["user"] == "github-actions[bot]" and MARKER in c["body"] and PENDING in c["body"]]
        if not pending or answered(cs, p["author"]):
            continue
        c = pending[-1]
        if LABEL not in p["labels"]:
            if remaining == 0:
                continue
            print(f"#{p['number']}: complete pending nudge")
            if not dry:
                do_label(repo, p["number"])
            remaining -= 1
        if not dry:
            do_finish(repo, c["id"], c["body"])
        p["labels"] = [*p["labels"], LABEL]
    # clean up labels first: no longer a draft, or answered after the nudge
    for p in prs:
        if LABEL in p["labels"] and (not p["isDraft"] or answered(fetch_comments(repo, p["number"]), p["author"])):
            print(f"#{p['number']}: remove {LABEL}")
            if not dry:
                do_unlabel(repo, p["number"])
    # the marker is only looked up for old drafts without a label (few API calls)
    old = [p for p in prs if p["isDraft"] and LABEL not in p["labels"] and EXEMPT not in p["labels"]
           and now - parse_time(p["updatedAt"]) >= timedelta(days=days)]
    for p in old:
        p["hasMarker"] = any(MARKER in c["body"] for c in fetch_comments(repo, p["number"]))
    todo = select(old, now, days, remaining)
    for p in todo:
        print(f"#{p['number']}: nudge (updated {p['updatedAt']})")
        if not dry:
            do_post(repo, p["number"], days)
    print(f"{len(todo)} nudged{' (dry run)' if dry else ''}, {len(old)} drafts older than {days} days")
    return 0


def _non_negative_int(value: str) -> int:
    try:
        parsed = int(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid int value: {value!r}") from exc
    if parsed < 0:
        raise argparse.ArgumentTypeError(f"must be >= 0, got {parsed}")
    return parsed


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", default=os.environ.get("REPO", "nvdriver/nvdriver"))
    ap.add_argument("--days", type=int, default=21)
    ap.add_argument("--limit", type=_non_negative_int, default=20)
    a = ap.parse_args(argv)
    try:
        return run(a.repo, a.days, a.limit, dry=os.environ.get("DRY") == "1")
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as e:
        print(f"failed: {getattr(e, 'stderr', e)}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
