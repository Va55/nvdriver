#!/usr/bin/env python3
"""Compare two completed R580 probe_engine_caps.py captures offline.

    python3 tools/compare_engine_caps.py reference.json candidate.json

Use paired captures from the same physical board. The input format does
not identify the board or the driver. Exit 0 for equal observations, 1
for differences, 2 for incomplete or inconsistent evidence. Only successful
queries for the measured TU102/AD102 scope are supported. No GPU is opened.

Each pair is [reference, candidate]. Inventory and classes use RM engine
IDs. CE labels and peers use zero-based copy-engine indices. Capability
bytes are in wire order. The shared flag and mask intersection can disagree
in a real capture. Require that the recorded mismatch faithfully represents
the raw reply, and report changes even if both drivers are internally
consistent. Equality here covers these fields only.
"""
import argparse
import json
from pathlib import Path
import re
import sys

import evidence_json


def require(ok, label):
    if not ok:
        raise ValueError(label)


def number(value):
    return type(value) is int and 0 <= value <= 0xffffffff


def mask(value):
    require(isinstance(value, str) and re.fullmatch(r"0x[0-9a-f]{1,8}", value), "invalid hex word")
    return int(value, 16)


def indexed(rows, field, expected):
    require(isinstance(rows, list) and len(rows) == len(expected), f"{field} row count")
    result = {}
    for row in rows:
        key = row[field]
        require(number(key) and key in expected and key not in result, f"unexpected {field} {key}")
        require(number(row["status"]) and row["status"] == 0, f"incomplete {field} {key}")
        result[key] = row
    return result


def read(path):
    with path.open(encoding="utf-8") as src:
        data = evidence_json.loads(src.read())
    require(data["rm_api_version"] == "580.178.04", "expected RM 580.178.04")
    engines = data["engines"]
    require(isinstance(engines, list) and 1 <= len(engines) <= 16
            and all(number(e) and 0 < e < 0xffffffff for e in engines)
            and len(set(engines)) == len(engines) and 1 in engines, "engine inventory")
    require(not any(0x34 <= e <= 0x3d for e in engines), "unsupported COPY10–COPY19")
    classes = {}
    for engine, row in indexed(data["classes"], "engine", engines).items():
        words = row["classes"]
        n = row["count"]
        require(number(n) and 1 <= n <= 64 and isinstance(words, list) and n == len(words)
                and number(row["capacity"]) and row["capacity"] == n + 2
                and row["tail_untouched"] is True and row["pointer_preserved"] is True,
                f"engine {engine} class reply")
        classes[engine] = [mask(word) for word in words]
        require(0xa5a5a5a5 not in classes[engine], f"engine {engine} unwritten class")

    copies = [e for e in engines if 9 <= e < 19]
    require(9 in copies and max(copies) <= 13 and data["pce"]["complete"] is True
            and mask(data["present"]) == sum(1 << (e - 9) for e in copies), "copy inventory")
    routes = indexed(data["pce"]["routes"], "engine", copies)
    masks = {e: mask(row["mask"]) for e, row in routes.items()}
    require(all(masks.values()), "empty physical mask")
    replies = indexed(data["ce"], "engine", copies + [64 + e - 9 for e in copies])
    caps = {}
    for e in copies:
        index = e - 9
        aggregate = replies[e]["aggregate"]
        require(isinstance(aggregate, str) and re.fullmatch("[0-9a-f]{4}", aggregate), "cap bytes")
        for selector in (e, 64 + index):
            r = replies[selector]
            require(number(r["index"]) and r["index"] == index and r["alias"] is (selector != e)
                    and r["aggregate"] == aggregate and r["response"] == aggregate + "a55a",
                    f"CE{index} alias, caps or padding mismatch")
        peers = [other for other in copies if other != e and masks[e] & masks[other]]
        shared = bool(int(aggregate[:2], 16) & 2)
        row = routes[e]
        require(row["shared"] is shared and row["shared_mismatch"] is (shared != bool(peers))
                and row["overlaps"] == peers and all(number(p) for p in row["overlaps"]),
                f"CE{index} inconsistent overlap evidence")
        caps[index] = {"mask": hex(masks[e]), "bytes": aggregate, "peers": [p - 9 for p in peers],
                       "shared_mismatch": row["shared_mismatch"]}
    return engines, classes, caps


def compare(reference, candidate):
    engines, classes, caps = read(reference)
    other, lists, trial = read(candidate)
    diff = {}
    if engines != other:
        diff["inventory"] = [engines, other]
    for engine in sorted(classes.keys() | lists.keys()):
        if classes.get(engine) != lists.get(engine):
            diff[f"classes_{engine}"] = [classes.get(engine), lists.get(engine)]
    for index in sorted(caps.keys() | trial.keys()):
        a, b = caps.get(index), trial.get(index)
        if a != b:
            diff[f"CE{index}"] = [a, b]
    return diff


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("reference", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args(argv)
    try:
        differences = compare(args.reference, args.candidate)
    except (KeyError, TypeError, ValueError, OSError, RecursionError) as exc:
        print(f"incomplete engine capture: {exc}", file=sys.stderr)
        return 2
    print(json.dumps({"differences": differences}, indent=2))
    return int(bool(differences))


if __name__ == "__main__":
    raise SystemExit(main())
