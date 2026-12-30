#!/usr/bin/env python3
"""Post a single friendly WIP-cap advisory when an author exceeds the soft open-PR cap (#4365).

Counts open non-draft pull requests per author. When an author has more than --cap
(default 20) open non-draft PRs and none of their open non-draft PRs already carries
the bot marker `<!-- wip-cap-nudge -->`, posts one non-blocking comment on their
newest open non-draft PR. Uses a single scoped GitHub Search query per over-cap
author instead of per-PR comment fan-out. Never closes anything and never checks
out or runs PR code.

  DRY=1 python3 tools/wip_cap_nudge.py      # print what would happen
  python3 tools/wip_cap_nudge.py            # do it
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import urllib.parse
from collections import defaultdict

MARKER = "<!-- wip-cap-nudge -->"
BOT_LOGIN = "github-actions[bot]"
COMMENT = (
    "Friendly heads-up (#4365): you currently have **{count}** open non-draft pull "
    "requests (soft WIP cap is **{cap}**). To keep shared GitHub Actions runners and "
    "review quotas responsive for everyone, please pause opening new non-draft PRs "
    "(or keep additional work queued locally / as Draft PRs) until existing PRs merge.\n\n"
    "Nothing is closed or blocked automatically.\n\n" + MARKER
)


def select_targets(prs: list[dict], cap: int) -> list[tuple[str, int, int]]:
    """Return all `(author, count, newest_pr_number)` for authors strictly over `cap`."""
    by_author: dict[str, list[dict]] = defaultdict(list)
    for pr in prs:
        if pr.get("isDraft"):
            continue
        author = pr.get("author")
        if not author:
            continue
        by_author[author].append(pr)

    over: list[tuple[str, int, int]] = []
    for author, items in by_author.items():
        if len(items) <= cap:
            continue
        items_sorted = sorted(items, key=lambda p: (p.get("createdAt", ""), p["number"]))
        newest = items_sorted[-1]["number"]
        over.append((author, len(items), newest))

    over.sort(key=lambda row: (-row[1], row[0]))
    return over


def _gh(args: list[str], stdin: str | None = None) -> str:
    return subprocess.run(
        ["gh", *args], check=True, capture_output=True, text=True, timeout=120, input=stdin
    ).stdout


def _api_list(path: str, jq: str) -> list[dict]:
    out = _gh(["api", "--paginate", path, "--jq", jq])
    return [json.loads(x) for x in out.splitlines() if x.strip()]


def open_prs(repo: str) -> list[dict]:
    return _api_list(
        f"repos/{repo}/pulls?state=open&per_page=100",
        ".[] | {number, author: .user.login, isDraft: .draft, createdAt: .created_at}",
    )


def pr_comments(repo: str, pr: int) -> list[dict]:
    return _api_list(
        f"repos/{repo}/issues/{pr}/comments?per_page=100",
        ".[] | {user: .user.login, body}",
    )


def has_bot_marker(comments: list[dict]) -> bool:
    return any(
        c.get("user") == BOT_LOGIN and MARKER in (c.get("body") or "")
        for c in comments
    )


def author_already_nudged(
    repo: str,
    author: str,
    gh_fn=_gh,
    fetch_comments=pr_comments,
) -> bool:
    """Return True if `author` already has a bot WIP-cap nudge on any open non-draft PR.

    Uses a single GitHub Search query per author and verifies candidate PR comments
    against `BOT_LOGIN` + `MARKER`. Fails closed (returns True) if Search reports
    `incomplete_results` or more matches than one page holds, so we never double-post
    on a truncated scan.
    """
    q = f'repo:{repo} is:pr is:open draft:false author:{author} commenter:{BOT_LOGIN} "wip-cap-nudge" in:comments'
    encoded = urllib.parse.quote(q, safe="")
    payload = json.loads(gh_fn(["api", f"search/issues?q={encoded}&per_page=100"]))
    items = payload.get("items") or []
    if payload.get("incomplete_results") or payload.get("total_count", 0) > len(items):
        return True
    if not items:
        return False
    for item in items:
        num = item.get("number")
        if isinstance(num, int) and has_bot_marker(fetch_comments(repo, num)):
            return True
    return False


def post_comment(repo: str, pr: int, count: int, cap: int) -> None:
    _gh(
        ["api", f"repos/{repo}/issues/{pr}/comments", "-F", "body=@-"],
        stdin=COMMENT.format(count=count, cap=cap),
    )


def run(
    repo: str,
    cap: int,
    limit: int,
    dry: bool,
    fetch=open_prs,
    is_nudged=author_already_nudged,
    do_post=post_comment,
) -> int:
    if limit <= 0:
        return 0
    prs = fetch(repo)
    targets = select_targets(prs, cap=cap)
    posted = 0
    for author, count, newest in targets:
        if posted >= limit:
            break
        if is_nudged(repo, author):
            print(f"skip {author}: already nudged ({count} open non-draft PRs)")
            continue
        if dry:
            print(f"dry: would nudge {author} on #{newest} ({count} open non-draft PRs > {cap})")
        else:
            do_post(repo, newest, count, cap)
            print(f"nudged {author} on #{newest} ({count} open non-draft PRs > {cap})")
        posted += 1
    return posted


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repo", default=os.environ.get("REPO", "nvdriver/nvdriver"))
    parser.add_argument("--cap", type=int, default=int(os.environ.get("WIP_CAP", "20")))
    parser.add_argument("--limit", type=int, default=int(os.environ.get("WIP_LIMIT", "10")))
    parser.add_argument("--dry", action="store_true", default=os.environ.get("DRY") == "1")
    args = parser.parse_args(argv)
    run(args.repo, cap=args.cap, limit=args.limit, dry=args.dry)
    return 0


if __name__ == "__main__":
    sys.exit(main())
