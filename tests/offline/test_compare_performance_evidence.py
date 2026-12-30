import copy
import hashlib
import importlib.util
import json
import subprocess
import sys
import tempfile
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

spec = importlib.util.spec_from_file_location("compare_performance_evidence", Path(__file__).resolve().parents[2] / "tools/compare_performance_evidence.py")
p = importlib.util.module_from_spec(spec)
spec.loader.exec_module(p)


def fixture():
    env = {k: "fixture-" + k for k in p.MATCH}
    stock = {"driver": "nvidia-proprietary", "driver_version": "stock-1", "environment": env,
             "evidence": "physical", "completed": True, "correctness_verified": True,
             "visual_quality_verified": True, "errors": 0, "features": ["Vulkan", "RT"],
             "artifact_sha256": "a" * 64, "frame_ms": [10.] * 100}
    cand = copy.deepcopy(stock)
    cand.update(driver="nvdriver", driver_version="candidate-1", artifact_sha256="b" * 64, frame_ms=[8.] * 100)
    pairs = [copy.deepcopy({"id": str(i), "order": "stock-first" if i % 2 == 0 else "candidate-first", "stock": stock, "candidate": cand}) for i in range(5)]
    for i, pair in enumerate(pairs):
        pair["stock"]["artifact_sha256"] = f"{i*2:064x}"
        pair["candidate"]["artifact_sha256"] = f"{i*2+1:064x}"
    return {"schema": 1, "required_metrics": ["fps", "fps_1pct_low", "frame_p95_ms", "frame_p99_ms"], "pairs": pairs}


def structured_captures(manifest, root):
    manifest["schema"] = max(2, manifest["schema"])
    for pair in manifest["pairs"]:
        for role in ("stock", "candidate"):
            c = pair[role]
            record = {"schema": 1, "pair_id": pair["id"], "order": pair["order"],
                      "role": role, "capture": {k:v for k,v in c.items()
                          if k not in ("artifact_path", "artifact_sha256")}}
            raw = json.dumps(record).encode()
            # Reuse the existing unique name when adapting matrix fixtures.
            name = c.get("artifact_path", f"{pair['id']}-{role}.json")
            (root / name).write_bytes(raw)
            c.update(artifact_path=name, artifact_sha256=hashlib.sha256(raw).hexdigest())
    return manifest


class EvidenceTest(unittest.TestCase):
    def test_frame_math_and_paired_directions(self):
        f = p.frame_metrics([10.] * 99 + [100.])
        self.assertAlmostEqual(f["fps"], 1000/10.9)
        self.assertEqual(f["fps_1pct_low"], 10.)
        self.assertEqual(f["frame_p99_ms"], 10.)
        out = p.compare(fixture())
        self.assertTrue(out["passes_declared_checks"])
        self.assertTrue(out["observed_median_improvement"])
        self.assertTrue(all(x["median_ratio"] == 1.25 for x in out["metrics"].values()))

    def test_optional_artifact_verification_reads_the_raw_captures(self):
        manifest = fixture()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for pair in manifest["pairs"]:
                for role in ("stock", "candidate"):
                    capture = pair[role]
                    name = f"{pair['id']}-{role}.log"
                    raw = f"{role} capture {pair['id']}\n".encode()
                    (root / name).write_bytes(raw)
                    capture.update(artifact_path=name, artifact_sha256=hashlib.sha256(raw).hexdigest())
            path = root / "manifest.json"
            path.write_text(json.dumps(manifest))
            cmd = [sys.executable, p.__file__, str(path), "--artifact-dir", str(root)]
            good = subprocess.run(cmd, check=False, capture_output=True, text=True)
            self.assertEqual(good.returncode, 0, good.stderr)
            self.assertEqual(json.loads(good.stdout)["verified_artifact_count"], 10)
            (root / "2-stock.log").write_bytes(b"changed")
            bad = subprocess.run(cmd, check=False, capture_output=True, text=True)
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("2-stock.log", bad.stderr)
            self.assertIn("digest", bad.stderr)
            (root / "2-stock.log").unlink()
            missing = subprocess.run(cmd, check=False, capture_output=True, text=True)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("2-stock.log", missing.stderr)

    def test_structured_contents_and_cli_require_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            f = structured_captures(fixture(), root)
            self.assertFalse(p.compare(f)["capture_contents_checked"])
            self.assertEqual(p.verify_artifacts(f, root), 10)
            path = root / "manifest.json"
            path.write_text(json.dumps(f))
            cmd = [sys.executable, p.__file__, str(path)]
            self.assertNotEqual(subprocess.run(cmd, check=False, capture_output=True).returncode, 0)
            result = subprocess.run(cmd + ["--artifact-dir", str(root)], check=True, capture_output=True)
            self.assertTrue(json.loads(result.stdout)["capture_contents_checked"])
            # Valid unchanged digest, but falsified manifest timing.
            f["pairs"][0]["candidate"]["frame_ms"][0] = 1.0
            with self.assertRaisesRegex(ValueError, "contents differ"):
                p.verify_artifacts(f, root)

    def test_structured_identity_and_ambiguous_json_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for key,value in (("role","stock"),("pair_id","wrong"),("order","candidate-first"),("schema",True)):
                f = structured_captures(fixture(), root)
                c = f["pairs"][0]["candidate"]
                path = root / c["artifact_path"]
                doc = json.loads(path.read_bytes())
                doc[key] = value
                raw = json.dumps(doc).encode()
                path.write_bytes(raw)
                c["artifact_sha256"] = hashlib.sha256(raw).hexdigest()
                with self.assertRaisesRegex(ValueError, "contents differ"):
                    p.verify_artifacts(f, root)
            f = structured_captures(fixture(), root)
            c = f["pairs"][0]["candidate"]
            path = root / c["artifact_path"]
            raw = path.read_bytes()[:-1] + b',"schema":1}'
            path.write_bytes(raw)
            c["artifact_sha256"] = hashlib.sha256(raw).hexdigest()
            with self.assertRaisesRegex(ValueError, "duplicate"):
                p.verify_artifacts(f, root)

    def test_stutter_not_hidden_by_average(self):
        f = fixture()
        for pair in f["pairs"]:
            pair["candidate"]["frame_ms"] = [5.] * 98 + [70., 90.]
        out = p.compare(f)
        self.assertFalse(out["passes_declared_checks"])
        self.assertGreater(out["metrics"]["fps"]["median_ratio"], 1)
        self.assertTrue(any("fps_1pct_low" in x for x in out["blockers"]))

    def test_missing_feature_and_failure_not_ignored(self):
        f = fixture()
        f["pairs"][0]["candidate"]["features"] = ["Vulkan"]
        f["pairs"][1]["candidate"].update(completed=False, errors=1)
        del f["pairs"][1]["candidate"]["frame_ms"]
        out = p.compare(f)
        self.assertFalse(out["passes_declared_checks"])
        self.assertEqual(len(out["pairs"]), 5)
        self.assertEqual(len(out["metrics"]["fps"]["pair_ratios"]), 4)

    def test_feature_coverage_is_repeatable_for_each_driver(self):
        for roles in (("stock", "candidate"), ("candidate",)):
            with self.subTest(roles=roles):
                f = fixture()
                for role in roles:
                    f["pairs"][2][role]["features"].append("different workload feature")
                out = p.compare(f)
                self.assertFalse(out["passes_declared_checks"])
                self.assertEqual(len(out["pairs"]), 5)
                self.assertTrue(any("features changed" in reason for reason in out["blockers"]))

    def test_consistent_candidate_superset_and_feature_order_are_allowed(self):
        f = fixture()
        for pair in f["pairs"]:
            pair["candidate"]["features"].append("mesh shaders")
        f["pairs"][1]["stock"]["features"].reverse()
        f["pairs"][2]["candidate"]["features"].reverse()
        self.assertTrue(p.compare(f)["passes_declared_checks"])

    def test_no_physical_claim_for_mock_or_quality_failure(self):
        f = fixture()
        f["pairs"][0]["candidate"].update(evidence="simulation", visual_quality_verified=False)
        self.assertFalse(p.compare(f)["passes_declared_checks"])

    def test_mismatch_and_malformed_rejected(self):
        for key, value in [("gpu_id", "other"), ("settings", "lower quality"), ("firmware", "other")]:
            f = fixture()
            f["pairs"][0]["candidate"]["environment"][key] = value
            with self.assertRaises(ValueError):
                p.compare(f)
        for value in (0, -1, True, float("nan"), float("inf")):
            f = fixture()
            f["pairs"][0]["candidate"]["frame_ms"][0] = value
            with self.assertRaises(ValueError):
                p.compare(f)
        f = fixture()
        f["required_metrics"] = ["fps"]
        with self.assertRaises(ValueError):
            p.compare(f)

    def test_order_and_duplicates(self):
        f = fixture()
        f["pairs"][1]["order"] = "stock-first"
        self.assertFalse(p.compare(f)["passes_declared_checks"])
        f["pairs"][1]["id"] = f["pairs"][0]["id"]
        with self.assertRaises(ValueError):
            p.compare(f)

    def test_reused_capture_and_changed_revision_rejected(self):
        f = fixture()
        f["pairs"][1]["stock"]["artifact_sha256"] = f["pairs"][0]["stock"]["artifact_sha256"]
        with self.assertRaisesRegex(ValueError, "artifact reused"):
            p.compare(f)
        f = fixture()
        f["pairs"][1]["candidate"]["driver_version"] = "different"
        with self.assertRaisesRegex(ValueError, "revision mismatch"):
            p.compare(f)

    def test_even_count_median_remains_serializable(self):
        import json
        f = fixture()
        extra = copy.deepcopy(f["pairs"][-1])
        extra.update(id="5", order="candidate-first")
        extra["stock"]["artifact_sha256"] = f"{10:064x}"
        extra["candidate"]["artifact_sha256"] = f"{11:064x}"
        f["pairs"].append(extra)
        f["required_metrics"] = ["throughput"]
        for pair in f["pairs"]:
            pair["stock"]["metrics"] = {"throughput": 1.0}
            pair["candidate"]["metrics"] = {"throughput": 1e308}
        out = p.compare(f)
        self.assertEqual(out["metrics"]["throughput"]["median_ratio"], 1e308)
        json.dumps(out, allow_nan=False)

    def test_exact_mean_matches_reference(self):
        import math
        import random
        import statistics
        rng = random.Random(1034)
        cases = [[5e-324], [5e-324, 1e308], [1e308] * 100,
                 [1.0, math.nextafter(1.0, 2.0)], [3.0, 3.0]]
        for _ in range(1000):
            cases.append([math.ldexp(rng.random() + 0.5, rng.randint(-1070, 1020))
                          for _ in range(rng.randint(1, 100))])
        for values in cases:
            self.assertEqual(p._exact_float_mean(values), statistics.mean(values))
        for size in (100, 101, 999, 1000, 10001):
            values = [rng.uniform(4.0, 40.0) for _ in range(size)]
            ordered = sorted(values)
            self.assertEqual(p.frame_metrics(values), {
                "fps": 1000 / statistics.mean(ordered),
                "fps_1pct_low": 1000 / statistics.mean(ordered[-math.ceil(size / 100):]),
                "frame_p95_ms": ordered[math.ceil(.95 * size) - 1],
                "frame_p99_ms": ordered[math.ceil(.99 * size) - 1],
            })

    def test_unrepresentable_numbers_rejected_cleanly(self):
        with self.assertRaisesRegex(ValueError, "invalid frame interval"):
            p.frame_metrics([10**400] * 100)
        with self.assertRaisesRegex(ValueError, "invalid fps"):
            p.frame_metrics([5e-324] * 100)
        self.assertEqual(p.frame_metrics([1e308] * 100)["fps"], 1000 / 1e308)

    def latency_fixture(self, comparison="stock-matched"):
        f = fixture()
        f.update(schema=3, comparison=comparison, required_metrics=["latency_ms", "latency_p95_ms", "latency_p99_ms"])
        for pair in f["pairs"]:
            for role, scale in (("stock", 2.), ("candidate", 1.)):
                capture = pair[role]
                del capture["frame_ms"]
                capture["latency_samples_ms"] = [scale * x for x in range(100, 0, -1)]
                capture["unlock_state"] = "unlocked" if (comparison, role) == ("unlocked", "candidate") else "locked"
                capture["conditions"] = {"workload_size": "4 KiB", "cache_state": "warm",
                                         "concurrent_clients": 4, "warmup_iterations": 10}
        return f

    def test_raw_latency_statistics(self):
        out = p.compare(self.latency_fixture())
        self.assertTrue(out["passes_declared_checks"], out["blockers"])
        pair = out["pairs"][0]
        self.assertEqual(pair["candidate"], {"latency_ms": 50.5, "latency_p95_ms": 95., "latency_p99_ms": 99.})
        self.assertEqual(pair["stock"]["latency_p99_ms"], 198.)
        # Sample variance of 1..n is n(n+1)/12.
        self.assertEqual(pair["latency_spread"]["candidate"],
                         {"samples": 100, "min_ms": 1., "max_ms": 100., "variance_ms2": 100 * 101 / 12})
        self.assertEqual(out["metrics"]["latency_p99_ms"]["median_ratio"], 2.)
        self.assertEqual(out["conditions"]["concurrent_clients"], 4)
        json.dumps(out, allow_nan=False)

    def test_latency_is_the_median_even_for_skewed_or_huge_samples(self):
        self.assertEqual(p.latency_metrics([1.] * 99 + [1000.])[0]["latency_ms"], 1.)
        self.assertEqual(p.latency_metrics([1.] * 50 + [3.] * 50)[0]["latency_ms"], 2.)
        self.assertEqual(p.latency_metrics([1.] * 50 + [3.] * 51)[0]["latency_ms"], 3.)
        for count in (100, 101):
            f = self.latency_fixture()
            for pair in f["pairs"]:
                for role in ("stock", "candidate"):
                    pair[role]["latency_samples_ms"] = [1e308] * count
            out = p.compare(f)
            self.assertTrue(out["passes_declared_checks"], out["blockers"])
            self.assertEqual(out["pairs"][0]["stock"]["latency_ms"], 1e308)
            self.assertEqual(out["pairs"][0]["latency_spread"]["stock"]["variance_ms2"], 0)

    def test_median_regression_not_hidden_by_tail(self):
        f = self.latency_fixture()
        for pair in f["pairs"]:
            pair["stock"]["latency_samples_ms"] = [1.] * 90 + [500.] * 10
            pair["candidate"]["latency_samples_ms"] = [2.] * 100
        out = p.compare(f)
        self.assertGreater(out["metrics"]["latency_p99_ms"]["median_ratio"], 1)
        self.assertEqual(out["blockers"], ["latency_ms: material regression"])

    def test_tail_latency_regression_not_hidden_by_median(self):
        f = self.latency_fixture()
        for pair in f["pairs"]:
            pair["candidate"]["latency_samples_ms"] = [1.] * 98 + [500.] * 2
        out = p.compare(f)
        self.assertGreater(out["metrics"]["latency_ms"]["median_ratio"], 1)
        self.assertEqual(out["blockers"], ["latency_p99_ms: material regression"])

    def test_malformed_latency_samples_rejected(self):
        for samples in (None, [1.] * 99, [1.] * 99 + [0], [1.] * 99 + [True], [1.] * 99 + [float("nan")],
                        [1.] * 50 + [1e308] * 50):
            f = self.latency_fixture()
            f["pairs"][0]["candidate"]["latency_samples_ms"] = samples
            with self.subTest(samples=str(samples)[-20:]), self.assertRaises(ValueError):
                p.compare(f)

        f = self.latency_fixture()
        f["pairs"][0]["stock"]["metrics"] = {"latency_ms": 1.}
        with self.assertRaisesRegex(ValueError, "precomputed latency"):
            p.compare(f)
        f = self.latency_fixture()
        f["required_metrics"] = ["latency_ms"]
        with self.assertRaisesRegex(ValueError, "p95 and p99 together"):
            p.compare(f)
        f = self.latency_fixture()
        for role in ("stock", "candidate"):
            del f["pairs"][0][role]["latency_samples_ms"]
            f["pairs"][0][role]["metrics"] = dict.fromkeys(p.LATENCY, 1.)
        with self.assertRaisesRegex(ValueError, "require raw latency"):
            p.compare(f)

    def test_comparison_kind_must_agree_with_unlock_state(self):
        self.assertEqual(p.compare(self.latency_fixture("unlocked"))["unlock_states"], ("locked", "unlocked"))
        for declared, built in (("stock-matched", "unlocked"), ("unlocked", "stock-matched")):
            f = self.latency_fixture(built)
            f["comparison"] = declared
            with self.assertRaisesRegex(ValueError, "contradict"):
                p.compare(f)
        f = self.latency_fixture("unlocked")
        f["pairs"][3]["candidate"]["unlock_state"] = "partial"
        with self.assertRaisesRegex(ValueError, "changed across pairs"):
            p.compare(f)
        for bad in (None, "other", ["unlocked"]):
            f = self.latency_fixture()
            f["comparison"] = bad
            with self.assertRaisesRegex(ValueError, "comparison must be"):
                p.compare(f)
        f = self.latency_fixture()
        del f["comparison"]
        with self.assertRaisesRegex(ValueError, "comparison must be"):
            p.compare(f)
        for schema in (1, 2):
            # Older checkers accept these schemas and would ignore the unlock state.
            f = self.latency_fixture("unlocked")
            f["schema"] = schema
            with self.assertRaisesRegex(ValueError, "requires schema 3"):
                p.compare(f)
            del f["comparison"]
            with self.assertRaisesRegex(ValueError, "require a declared comparison"):
                p.compare(f)
        self.assertIsNone(p.compare(fixture())["comparison"])

    def test_run_conditions_are_complete_and_matched(self):
        for key, value in (("concurrent_clients", True), ("concurrent_clients", 0), ("warmup_iterations", 0),
                           ("warmup_iterations", -1), ("cache_state", "cold"), ("cache_state", None),
                           ("workload_size", " "), ("workload_size", "8 KiB"), ("unknown", 1)):
            f = self.latency_fixture()
            f["pairs"][2]["candidate"]["conditions"][key] = value
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                p.compare(f)
        for key in ("conditions", "unlock_state"):
            f = self.latency_fixture()
            del f["pairs"][0]["stock"][key]
            with self.subTest(missing=key), self.assertRaisesRegex(ValueError, "declared comparison requires"):
                p.compare(f)

    def test_failures_counted_for_each_driver(self):
        f = self.latency_fixture()
        f["pairs"][0]["stock"].update(completed=False, errors=3)
        f["pairs"][1]["candidate"]["correctness_verified"] = False
        del f["pairs"][2]["candidate"]["errors"]
        self.assertEqual(p.compare(f)["failure_counts"], {
            "stock": {"captures": 5, "incomplete": 1, "unverified_output": 0, "with_errors": 1},
            "candidate": {"captures": 5, "incomplete": 0, "unverified_output": 1, "with_errors": 1}})

    def test_structured_contents_cover_samples_and_unlock_state(self):
        for key, value in (("latency_samples_ms", [1.] * 100), ("unlock_state", "other")):
            with self.subTest(key=key), tempfile.TemporaryDirectory() as tmp:
                f = structured_captures(self.latency_fixture(), Path(tmp))
                self.assertEqual(p.verify_artifacts(f, Path(tmp)), 10)
                f["pairs"][0]["candidate"][key] = value
                with self.assertRaisesRegex(ValueError, "contents differ"):
                    p.verify_artifacts(f, Path(tmp))

    def test_cli_requires_and_checks_schema_3_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "manifest.json"
            path.write_text(json.dumps(structured_captures(self.latency_fixture(), root)))
            cmd = [sys.executable, p.__file__, str(path)]
            refused = subprocess.run(cmd, check=False, capture_output=True, text=True)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("require --artifact-dir", refused.stderr)
            result = subprocess.run(cmd + ["--artifact-dir", tmp], check=True, capture_output=True)
            self.assertTrue(json.loads(result.stdout)["capture_contents_checked"])

    def test_general_workload(self):
        f = fixture()
        f["required_metrics"] = ["throughput", "energy_j"]
        for pair in f["pairs"]:
            pair["stock"]["metrics"] = {"throughput": 100, "energy_j": 10}
            pair["candidate"]["metrics"] = {"throughput": 120, "energy_j": 9}
        self.assertTrue(p.compare(f)["passes_declared_checks"])

    def test_cli_rejects_missing_metric_in_a_completed_pair(self):
        manifest = fixture()
        manifest["required_metrics"] = ["throughput", "energy_j"]
        for pair in manifest["pairs"]:
            pair["stock"]["metrics"] = {"throughput": 100, "energy_j": 10}
            pair["candidate"]["metrics"] = {"throughput": 120, "energy_j": 9}
        del manifest["pairs"][-1]["candidate"]["metrics"]["energy_j"]

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "manifest.json"
            path.write_text(json.dumps(manifest), encoding="utf-8")
            result = subprocess.run(
                [sys.executable, p.__file__, str(path)],
                capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("required metric missing", result.stderr)
        self.assertEqual(result.stdout, "")
