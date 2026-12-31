# SPDX-License-Identifier: MIT
import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import compare_engine_caps as compare


def report(masks=(2, 8, 4, 8, 2), words=("e303", "e303", "e403", "ea03", "f203")):
    ids = [1] + list(range(9, 9 + len(masks)))
    classes = [dict(engine=e, status=0, count=2, capacity=4, classes=["0x40", "0x41"],
                    pointer_preserved=True, tail_untouched=True) for e in ids]
    routes, ce = [], []
    for i, (bits, word) in enumerate(zip(masks, words)):
        peers = [9 + j for j, other in enumerate(masks) if j != i and bits & other]
        shared = bool(int(word[:2], 16) & 2)
        routes.append(dict(engine=9 + i, status=0, mask=hex(bits), overlaps=peers,
                           shared=shared, shared_mismatch=shared != bool(peers)))
        for selector in (9 + i, 64 + i):
            ce.append(dict(index=i, engine=selector, alias=selector >= 64, status=0,
                           aggregate=word, response=word + "a55a"))
    return dict(rm_api_version="580.178.04", engines=ids, classes=classes,
                present=hex((1 << len(masks)) - 1), ce=ce, pce=dict(complete=True, routes=routes))


class CompareCaps(unittest.TestCase):
    def run_pair(self, left, right, expected):
        with tempfile.TemporaryDirectory() as root:
            paths = [Path(root) / name for name in ("stock", "trial")]
            for path, data in zip(paths, (left, right)):
                path.write_text(data if isinstance(data, str) else json.dumps(data))
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = compare.main(list(map(str, paths)))
            self.assertEqual(code, expected, err.getvalue())
            if code == 2:
                self.assertTrue(err.getvalue())
                self.assertFalse(out.getvalue())
                return
            self.assertFalse(err.getvalue())
            return json.loads(out.getvalue())["differences"]

    def test_matching_ad102_and_different_tu102_routes(self):
        ada = report((32, 16, 16, 32), ("e303", "e303", "e203", "e203"))
        self.assertEqual(self.run_pair(ada, ada, 0), {})
        trial = report((1, 1, 4, 8, 2), ("e303", "e303", "e403", "e803", "e003"))
        diff = self.run_pair(report(), trial, 1)
        self.assertEqual(set(diff), {"CE0", "CE1", "CE3", "CE4"})
        self.assertEqual([r["peers"] for r in diff["CE0"]], [[4], [1]])
        self.assertEqual([r["bytes"] for r in diff["CE4"]], ["f203", "e003"])
        self.assertTrue(all(not row["shared_mismatch"] for rows in diff.values() for row in rows))

    def test_unsupported_copy_engines_with_class_rows(self):
        for engine in range(0x34, 0x3e):
            with self.subTest(engine=engine):
                doc = report()
                doc["engines"].append(engine)
                doc["classes"].append(dict(doc["classes"][0], engine=engine))
                self.run_pair(doc, doc, 2)

    def test_peer_only_change_and_valid_sharing_mismatch(self):
        trial = report((2, 8, 4, 2, 2))
        self.assertTrue(trial["pce"]["routes"][1]["shared_mismatch"])
        self.assertEqual(self.run_pair(trial, trial, 0), {})
        diff = self.run_pair(report(), trial, 1)
        self.assertEqual([r["peers"] for r in diff["CE0"]], [[4], [3, 4]])
        self.assertTrue(diff["CE1"][1]["shared_mismatch"])

    def test_class_order_is_observable_but_record_order_is_irrelevant(self):
        trial = report()
        trial["classes"].reverse()
        trial["ce"].reverse()
        self.assertEqual(self.run_pair(report(), trial, 0), {})
        trial["classes"][-1]["classes"].reverse()
        self.assertEqual(self.run_pair(report(), trial, 1), {"classes_1": [[64, 65], [65, 64]]})

    def test_absent_engine_reported_without_indexing_past_shorter_input(self):
        trial = report((2, 8, 4, 8), ("e103", "e303", "e403", "ea03"))
        diff = self.run_pair(report(), trial, 1)
        self.assertIn("inventory", diff)
        self.assertIsNone(diff["CE4"][1])
        self.assertIsNone(diff["classes_13"][1])

    def test_malformed_or_incomplete_pair_cannot_pass_even_against_itself(self):
        for path, value in [
            (("rm_api_version",), "580"), (("engines", 0), True), (("engines", 1), 1),
            (("present",), "0x7"), (("classes", 0, "status"), 86),
            (("classes", 0, "classes", 0), "0xa5a5a5a5"), (("classes", 0, "count"), 1),
            (("classes", 0, "tail_untouched"), False), (("classes", 0, "pointer_preserved"), 1),
            (("ce", 0, "status"), False), (("ce", 1, "engine"), 9),
            (("ce", 1, "response"), "e3030000"), (("ce", 0, "aggregate"), "e003"),
            (("ce", 1, "index"), 4), (("ce", 1, "alias"), False),
            (("pce", "complete"), False), (("pce", "routes", 0, "mask"), "0x0"),
            (("pce", "routes", 0, "shared"), False), (("pce", "routes", 0, "overlaps"), [10]),
            (("pce", "routes", 0, "shared_mismatch"), True),
        ]:
            with self.subTest(path=path):
                doc = report()
                part = doc
                for field in path[:-1]:
                    part = part[field]
                part[path[-1]] = value
                self.run_pair(doc, doc, 2)
        self.run_pair(report(), "{", 2)
        valid = report()
        fields = json.dumps(valid)[1:]
        self.run_pair('{"unused":0,"unused":0,' + fields, valid, 2)
        for token in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(token=token):
                self.run_pair('{"unused":' + token + ',' + fields, valid, 2)
        short = report()
        short["ce"].pop()
        self.run_pair(short, report(), 2)


if __name__ == "__main__":
    unittest.main()
