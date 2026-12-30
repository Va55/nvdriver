# SPDX-License-Identifier: MIT
import unittest
from unittest.mock import patch
from pathlib import Path
from paired_analysis import median_ci, compare, compare_plan

class Tests(unittest.TestCase):
    def test_ci(self):
        r=median_ci(list(range(1,9)))
        self.assertEqual(r["median_ratio"],4.5)
        self.assertEqual(r["interval_95"],[1,8])
        self.assertGreaterEqual(r["nominal_coverage"],.95)
    def test_invalid(self):
        for values in ([1]*7,[1]*7+[0],[1]*7+[float("nan")]):
            with self.assertRaises(ValueError): median_ci(values)


class PairedRunTests(unittest.TestCase):
    def setUp(self):
        self.stock_gpu = ["00000000:01:00.0", "GPU-01234567-abcd-0000-cdef-0123456789ab",
                          "GPU", "580.178.04", "0", "100", "100", "42"]
        self.observed = {}
        self.entries=[{"case":"stream-1-idle","pair":i,"mode":"stream","waiters":1,"pattern":"idle","rounds":10,
                  "order":["stock","nvdriver"] if i%2==0 else ["nvdriver","stock"]} for i in range(8)]
        def fixture(p):
            i=int(p.parent.name);arm=p.name
            b={"pci_bdf":"0000:01:00.0","pci_driver":"nvidia" if arm=="stock" else "nvidia_rs"}
            m={"status":"validated","returncode":0,"binding_before":b,"binding_after":b,"pair_id":i,"arm":arm,
               "mode":"stream","waiters":1,"pattern":"idle","rounds":self.entries[i]["rounds"],"matched_config":{"clocks":"fixed","stock_version":"580.178.04"},
               "kernel":"k","binary_sha256":"b","source_sha256":"s","runner_sha256":"r","shader_sha256":None,
               "gpu_bdf_uuid_name_driver_util_clocks_temp":self.observed.get(
                   (i, arm), self.stock_gpu if arm == "stock" else None
               ),
               "label":arm,"utc_epoch":i*10+self.entries[i]["order"].index(arm)}
            v=20 if arm=="stock" else 10
            s={"completion_interval_ns":dict.fromkeys(("p50","p95","p99"),v),
               "median_host_batch_ns":v,"median_process_cpu_ns":v}
            return m,s
        reader = patch("paired_analysis.read_run", side_effect=fixture)
        reader.start()
        self.addCleanup(reader.stop)

    def compare_runs(self, entries=None):
        return compare(self.entries if entries is None else entries, Path("/unused"), "stream-1-idle")

    def test_analysis_requires_the_declared_schedule_for_this_case(self):
        plan = {"entries": self.entries, "pairs_per_case": 8, "rounds_per_run": 10}
        root = Path("/unused")
        case = "stream-1-idle"
        self.assertEqual(compare_plan(plan, root, case), self.compare_runs())
        self.assertEqual(compare_plan({"entries": self.entries}, root, case), self.compare_runs())

        # Eight balanced pairs pass the minimum but cannot complete a ten-pair plan.
        other = dict(self.entries[-1], case="event-1-idle")
        for changed in (dict(pairs_per_case=10, entries=self.entries + [other, other]),
                        dict(entries=self.entries[:-1] + [dict(self.entries[-1], pair=8)]),
                        dict(pairs_per_case=8.0)):
            with self.subTest(changed=changed), self.assertRaisesRegex(ValueError, "pairs_per_case"):
                compare_plan({**plan, **changed}, root, case)
        for rounds in (11, 10.0, None):
            with self.subTest(rounds=rounds), self.assertRaisesRegex(ValueError, "rounds_per_run"):
                compare_plan(dict(plan, rounds_per_run=rounds), root, case)

    def test_pairs(self):
        # A dedicated nvdriver run can lack NVML telemetry entirely.
        result = self.compare_runs()
        self.assertEqual(result["metrics"]["completion_p50"]["median_ratio"], 2)
        with self.assertRaises(ValueError):
            self.compare_runs(self.entries[:-1])
        with self.assertRaises(ValueError):
            self.compare_runs(self.entries + self.entries[:1])

    def test_observed_gpu_matches_across_arms_and_pairs(self):
        candidate = self.stock_gpu.copy()
        candidate[0] = "0000:01:00.0"
        candidate[1] = candidate[1].upper()
        candidate[3] = "candidate"
        self.observed[1, "nvdriver"] = candidate
        self.assertEqual(self.compare_runs()["pairs"], 8)
        for arm in ("nvdriver", "stock"):
            for field, value in (
                (0, "00000000:02:00.0"),
                (1, "GPU-01234567-abcd-0000-cdef-0123456789ac"),
                (1, "GPU-00000000-0000-0000-0000-000000000000"),
                (1, "N/A"),
                (1, None),
            ):
                with self.subTest(arm=arm, field=field, value=value):
                    row = self.stock_gpu.copy()
                    row[field] = value
                    self.observed = {(7, arm): row}
                    with self.assertRaises(ValueError):
                        self.compare_runs()

    def test_first_candidate_cannot_disagree_with_first_stock_gpu(self):
        self.entries[0]["order"] = ["nvdriver", "stock"]
        self.entries[1]["order"] = ["stock", "nvdriver"]
        first = self.stock_gpu.copy()
        first[1] = "GPU-ffffffff-abcd-0000-cdef-0123456789ab"
        self.observed[0, "nvdriver"] = first
        with self.assertRaises(ValueError):
            self.compare_runs()

    def test_rejects_mixed_round_counts_across_pairs(self):
        self.assertEqual(self.compare_runs()["pairs"], 8)
        self.entries[-1]["rounds"] = 20
        with self.assertRaisesRegex(ValueError, "unmatched configuration"):
            self.compare_runs()
