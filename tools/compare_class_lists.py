#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Check two R580 probe_class_tail.py reports without opening a GPU.

    python3 tools/compare_class_lists.py stock.json candidate.json

Return 0 for matching ordered lists with all unused slots preserved, 1 for
an observed difference or a failed invariant, 2 for unusable evidence.
The caller must pair captures from the same board. The reports identify
only the model and RM version. A changed tail records byte counts, not the
positions of the changes. Even two identical counts cannot prove equality.
"""
import argparse
from collections import Counter
import json
from pathlib import Path

import evidence_json


def require(ok, field):
    evidence_json.require(ok, f"invalid {field}")


def uint(value, limit, field):
    require(type(value) is int and 0 <= value <= limit, field)
    return value


def check_list(words, count, field):
    require(2 <= uint(count, 199, field), field)
    require(isinstance(words, list) and len(words) == count, field)
    for word in words:
        uint(word, 0xffff, field)


def check(data):
    require(isinstance(data, dict) and data["model"] in ("tu102", "ad102"), "model")
    require(data["version"] == "580.178.04", "version")
    check_list(data["v1"], data["v1_count"], "v1")
    samples = data["v2"]
    require(isinstance(samples, list) and len(samples) == 3, "v2")
    for sample, initial, seed in zip(samples, (0, 1, 0), ("0xa5", "0x5a", "0x3c")):
        require(isinstance(sample, dict) and sample["seed"] == seed, "seed")
        require(uint(sample["input_count"], 1, "input_count") == initial, "input_count")
        check_list(sample["classes"], sample["count"], seed)
        size = (200 - sample["count"]) * 4
        require(uint(sample["tail_bytes"], 800, "tail_bytes") == size, "tail_bytes")
        kept = uint(sample["tail_preserved"], size, "tail_preserved")
        uint(sample["tail_zero"], size - kept, "tail_zero")
        require(sample["tail_unchanged"] is (kept == size), "tail_unchanged")
    require(data["lists_equal"] is all(s["classes"] == data["v1"] for s in samples),
            "lists_equal")


def delta(left, right):
    # Sorting only the differences keeps duplicates and preserves the order check.
    def excess(a, b):
        return [hex(word) for word in sorted((Counter(a) - Counter(b)).elements())]

    first = next((i for i, (x, y) in enumerate(zip(left, right)) if x != y),
                 min(len(left), len(right)) if left != right else None)
    return dict(first_difference=first, missing=excess(left, right), extra=excess(right, left))


def tail(sample):
    return {k: sample[k] for k in ("tail_bytes", "tail_preserved", "tail_zero", "tail_unchanged")}


def compare(stock, candidate):
    check(stock)
    check(candidate)
    require(stock["model"] == candidate["model"], "model pair")
    ok = stock["lists_equal"] and candidate["lists_equal"] and stock["v1"] == candidate["v1"]
    trials = {}
    for a, b in zip(stock["v2"], candidate["v2"]):
        ok = ok and a["tail_unchanged"] and b["tail_unchanged"]
        trials[a["seed"]] = dict(stock=tail(a), candidate=tail(b),
                                 classes=delta(a["classes"], b["classes"]))
    return dict(model=stock["model"], version=stock["version"], passed=ok,
                stock_lists_equal=stock["lists_equal"], candidate_lists_equal=candidate["lists_equal"],
                v1=delta(stock["v1"], candidate["v1"]), v2=trials)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args(argv)
    try:
        result = compare(*(evidence_json.loads(p.read_bytes()) for p in (args.stock, args.candidate)))
    except (KeyError, OSError, ValueError, RecursionError) as exc:
        parser.error(f"cannot compare captures: {exc}")
    print(json.dumps(result, indent=2))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
