"""Offline lifecycle and saved-pair regression cases for compare_hbm2.py."""

import json
import subprocess
import sys
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import compare_hbm2
from compare_hbm2 import (
    HWMON,
    HWMON_TTL_NS,
    RM,
    archive_hwmon,
    compare_record,
    import_paired_capture,
)

GPU = "0000:03:00.0"
PEER = "0000:04:00.0"


def mock_row(phase, value, *, bdf=GPU, generation=1, tick=1, acquired=0, observed=0, poll=0):
    row = {"bdf": bdf, "board": "test-card", "phase": phase, "evidence_tier": "synthetic",
           "binding_id": generation, "runtime_id": generation, "hwmon_poll_ms": poll}
    reading = {key: row[key] for key in ("bdf", "binding_id", "runtime_id", "evidence_tier")}
    reading.update(observed_at_ns=observed, value=value, state="valid" if value is not None else "unavailable")
    if value is not None:
        reading.update(sample_id=tick, acquired_at_ns=acquired)
    row["reference"] = dict(reading, source=RM, unit="C")
    row["output"] = dict(reading, source=HWMON, unit="mC", value=None if value is None else value * 1000)
    if value is None:
        row["output"]["errno"] = "ENODATA"
    return row


def comparison_record(*rows):
    return {"version": 1, "build": {"fixture": "synthetic"}, "clock": "fixture ticks in ns", "rows": list(rows)}


def run_comparison(*rows):
    return compare_record(comparison_record(*rows))


def paired_capture(*samples):
    return {"config": {"tree": {"head": "fixture", "diff_sha256": "fixture"}, "modparams": "hwmon_poll_ms=0"},
            "rust_module": {"sha256": "fixture"}, "sample": list(samples)}


def archive_sample(**overrides):
    return {"test": "warm-quadro", "phase": "after_attach", "card": "quadro", "bdf": GPU,
            "elapsed_ms": 1, "hwmon": {"temp3_input": 37000}, **overrides}


def matched_archive_sample():
    rm = {"command": "0x2080853b", "status": "0x0", "mask": "0x10000001",
          "channel": {"28": {"valid": 1, "celsius": 37.0}, "0": {"valid": 1, "celsius": 41.0}}}
    return archive_sample(elapsed_ms=5.25, rm=rm, temp3_before_rm=37000, temp3_after_rm=37000,
                          temp3_expected=41000)


def rm_only_sample(rm):
    sample = archive_sample(rm=rm)
    del sample["hwmon"]
    return sample


def after_stop_sample():
    return {"test": "stop-quadro", "phase": "after_stop", "elapsed_ms": 20.5, "bdf": GPU,
            "temp3_input": "ENOENT", "peer_bdf": PEER, "peer_temp3_input": 34000}


def run_compare_cli(record, *options):
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "record.json"
        path.write_text(record if isinstance(record, str) else json.dumps(record))
        return subprocess.run([sys.executable, "-B", compare_hbm2.__file__, *options, str(path)],
                              capture_output=True, text=True, timeout=10, check=False)


class TestHbm2Comparison(unittest.TestCase):
    def test_lifecycle_and_peer(self):
        # No time advances across failure: a cached value cannot live out its ordinary TTL.
        for poll in (0, 500):
            with self.subTest(poll=poll):
                cold = mock_row("cold", None, poll=poll)
                first = mock_row("sample", 41, poll=poll)
                peer = mock_row("peer sample", 0, bdf=PEER, poll=poll)
                lost = mock_row("stack read failed", None, poll=poll)
                stopped = mock_row("worker stopped", None, poll=poll)
                stopped["expected_errno"] = "ENODATA"
                restart_cold = mock_row("restart before first sample", None, generation=2, poll=poll)
                restarted = mock_row("new runtime sample", 41, generation=2, poll=poll)
                report = run_comparison(cold, first, peer, lost, peer, stopped, restart_cold, restarted, peer)
                self.assertEqual([r["verdict"] for r in report["rows"]],
                                 ["unavailable", "matched", "matched", "unavailable", "matched",
                                  "unavailable", "unavailable", "matched", "matched"])
                self.assertEqual(report["counts"],
                                 {"total": 9, "matched": 5, "unavailable": 4, "unpaired": 0, "rejected": 0})
                restarted["output"] = first["output"]  # Same value, BDF, observation time and tick number.
                self.assertIn("retired binding_id", run_comparison(restarted)["rows"][0]["reason"])
                lost["output"] = first["output"]
                self.assertIn("missing source", run_comparison(lost)["rows"][0]["reason"])

    def test_freshness_boundaries_and_recopy(self):
        for poll in (0, 500):
            for age, verdict in ((HWMON_TTL_NS - 1, "matched"), (HWMON_TTL_NS, "rejected"),
                                 (HWMON_TTL_NS + 1, "rejected")):
                with self.subTest(poll=poll, age=age):
                    row = mock_row("age", 41, observed=age, poll=poll)
                    del row["output"]["acquired_at_ns"]
                    result = run_comparison(row)["rows"][0]
                    self.assertEqual(result["verdict"], verdict)
                    if verdict == "rejected":
                        self.assertIn("stale source", result["reason"])

        row = mock_row("recopy at early deadline", 41, observed=100)
        row["reference"]["expires_at_ns"] = 100
        row["output"]["acquired_at_ns"] = 100
        self.assertIn("stale source", run_comparison(row)["rows"][0]["reason"])
        row["output"].update(state="unavailable", value=None, errno="ENODATA")
        self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "unavailable")

    def test_later_reference_does_not_age_an_earlier_read(self):
        row = mock_row("hwmon first", 41, observed=HWMON_TTL_NS - 1)
        del row["output"]["acquired_at_ns"]
        row["reference"]["observed_at_ns"] = HWMON_TTL_NS
        self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "matched")

    def test_shared_sample_observation_bound_cli(self):
        row = mock_row("shared sample", 41, tick=0)
        ref, out = row["reference"], row["output"]
        del ref["acquired_at_ns"], out["acquired_at_ns"]
        for ref_time, out_time, verdict, status in (
            (0, HWMON_TTL_NS - 1, "matched", 0),
            (0, HWMON_TTL_NS, "rejected", 1),
            (HWMON_TTL_NS, 0, "matched", 0),
        ):
            with self.subTest(ref_time=ref_time, out_time=out_time):
                ref["observed_at_ns"], out["observed_at_ns"] = ref_time, out_time
                result = run_compare_cli(comparison_record(row))
                self.assertEqual(result.returncode, status, result.stderr)
                reported = json.loads(result.stdout)["rows"][0]
                self.assertEqual(reported["verdict"], verdict)
                if status == 1:
                    self.assertIn("stale source", reported["reason"])

    def test_shared_sample_expiry_and_gaps(self):
        row = mock_row("expired", 41, observed=HWMON_TTL_NS, poll=500)
        ref, out = row["reference"], row["output"]
        del ref["acquired_at_ns"], out["acquired_at_ns"]
        ref["observed_at_ns"] = 0
        for state in ("stale", "unavailable"):
            with self.subTest(state=state):
                out.update(state=state, value=None, errno="ENODATA")
                self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "unavailable")
        out["errno"] = "EIO"
        self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "rejected")

        out.update(state="valid", value=41000, errno=None)
        del out["sample_id"]
        row["output_bracket_mc"] = [41000, 41000]
        self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "matched")

    def test_shared_sample_explicit_times_still_apply(self):
        for side in ("reference", "output"):
            for field, value in (("acquired_at_ns", 0), ("expires_at_ns", HWMON_TTL_NS)):
                with self.subTest(side=side, field=field):
                    row = mock_row("explicit age", 41, observed=HWMON_TTL_NS)
                    del row["reference"]["acquired_at_ns"], row["output"]["acquired_at_ns"]
                    row[side][field] = value
                    self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "rejected")
                    row["output"].update(state="stale", value=None, errno="ENODATA")
                    self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "unavailable")

    def assert_invalid_input(self, result):
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("invalid comparison input", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_deeply_nested_json_cli(self):
        raw = '{"metadata":' + "[" * 1500 + "0" + "]" * 1500 + "}"
        self.assert_invalid_input(run_compare_cli(raw))

    def assert_invalid_sample(self, reason, **overrides):
        result = run_compare_cli(paired_capture(archive_sample(**overrides)), "--paired-capture")
        self.assert_invalid_input(result)
        self.assertIn(reason, result.stderr)

    def test_malformed_hwmon_cli(self):
        for value in (None, [], 1, 1.5, "invalid", False):
            with self.subTest(hwmon=value):
                self.assert_invalid_sample("hwmon", hwmon=value)

    def test_invalid_elapsed_ms_cli(self):
        for value in ("x" * 128, [], [0], True, -1, -0.0000001, 1e308):
            with self.subTest(elapsed_ms=value):
                self.assert_invalid_sample("invalid archive elapsed_ms", elapsed_ms=value)

    def test_nonfinite_json_cli(self):
        record = json.dumps(comparison_record(mock_row("sample", 41)))
        for reason, tokens in (("non-standard JSON constant", ("NaN", "Infinity", "-Infinity")),
                               ("non-finite JSON number", ("1e400", "-1e400"))):
            for token in tokens:
                with self.subTest(token=token):
                    raw = record[:-1] + ',"metadata":' + token + "}"
                    result = run_compare_cli(raw)
                    self.assert_invalid_input(result)
                    self.assertIn(reason, result.stderr)

    def test_normalized_unsupported_errno_is_preserved(self):
        row = mock_row("unsupported", None)
        row["output"] = archive_hwmon(row["output"], "EOPNOTSUPP")
        self.assertEqual(row["output"]["errno"], "EOPNOTSUPP")
        self.assertIn("output failed (unsupported)", run_comparison(row)["rows"][0]["reason"])

    def test_rejects_identity_units_and_wrong_numbers(self):
        row = mock_row("sample", 41)
        for key, contaminated, reason in (
            ("bdf", PEER, "wrong GPU"), ("unit", "C", "wrong unit"),
            ("source", "hwmon/temp1_input", "wrong source"), ("value", 41, "differs"),
            ("runtime_id", 0, "retired runtime_id"), ("sample_id", 0, "different sample"),
        ):
            with self.subTest(key=key):
                mutant = deepcopy(row)
                mutant["output"][key] = contaminated
                result = run_comparison(mutant)["rows"][0]
                self.assertEqual(result["verdict"], "rejected")
                self.assertIn(reason, result["reason"])

        missing = mock_row("missing", None)
        missing["output"].update(state="valid", value=0, errno=None)
        self.assertIn("missing source", run_comparison(missing)["rows"][0]["reason"])
        missing["output"].update(state="unavailable", value=0, errno="ENODATA")
        self.assertIn("gap must carry null", run_comparison(missing)["rows"][0]["reason"])

    def test_conflicting_reading_ids_are_rejected_without_envelope_ids(self):
        for key in ("binding_id", "runtime_id", "gpu_id"):
            with self.subTest(key=key):
                row = mock_row("same address", 41)
                row.pop(key, None)
                row["reference"][key] = 1
                row["output"][key] = 0
                result = run_comparison(row)["rows"][0]
                self.assertEqual(result["verdict"], "rejected")
                self.assertIn(f"disagree on {key}", result["reason"])
                del row["output"][key]
                self.assertEqual(run_comparison(row)["rows"][0]["verdict"], "matched")

    def test_boolean_ids_cannot_alias_integers(self):
        for key in ("sample_id", "binding_id", "runtime_id", "gpu_id"):
            with self.subTest(key=key):
                row = mock_row("same address", 41)
                row["reference"][key] = 1
                row["output"][key] = True
                result = run_comparison(row)["rows"][0]
                self.assertEqual(result["verdict"], "rejected")
                self.assertIn(f"invalid {key}", result["reason"])

    def test_rm_without_hwmon_cli(self):
        matched = matched_archive_sample()
        for extra in ({}, {"hwmon_by_bdf": {}}, {"phase": "after_restart"}, {"hwmon": {}}):
            with self.subTest(extra=extra):
                missing = dict(rm_only_sample(matched["rm"]), **extra)
                result = run_compare_cli(paired_capture(matched, missing), "--paired-capture")
                self.assertEqual(result.returncode, 1, result.stderr)
                first, rejected = json.loads(result.stdout)["rows"]
                self.assertEqual(first["verdict"], "matched")
                self.assertEqual(rejected["capture_index"], 1)
                self.assertEqual(rejected["reference"]["value"], 37)
                self.assertEqual(rejected["output"]["state"], "malformed")
                self.assertEqual(rejected["verdict"], "rejected")

    def test_malformed_rm_without_hwmon_is_not_skipped(self):
        capture = paired_capture(rm_only_sample(None), rm_only_sample(False), rm_only_sample([]))
        rows = compare_record(import_paired_capture(capture))["rows"]
        self.assertEqual([row["capture_index"] for row in rows], [0, 1, 2])
        for row in rows:
            self.assertEqual(row["verdict"], "rejected")
            self.assertIn("malformed pair", row["reason"])
        self.assertIn("RM reply is null", rows[0]["reason"])

    def test_lifecycle_reference_states(self):
        row = mock_row("cold", None)
        row["expected_errno"] = "ENODATA"
        for state in sorted(compare_hbm2.GAP_STATES):
            with self.subTest(state=state):
                row["reference"]["state"] = state
                expected = "rejected" if state == "malformed" else "unavailable"
                self.assertEqual(run_comparison(row)["rows"][0]["verdict"], expected)
        row["reference"] = mock_row("sample", 41)["reference"]
        self.assertIn("valid source", run_comparison(row)["rows"][0]["reason"])

    def test_archive_rm_error_at_lifecycle_gap(self):
        sample = matched_archive_sample()
        gap = archive_sample(rm=dict(sample["rm"], status="0x1"), hwmon={"temp3_input": "ENODATA"})
        capture = paired_capture(dict(gap, phase="before_attach"), sample,
                                 dict(gap, phase="after_rebind_before_open"))
        result = run_compare_cli(capture, "--paired-capture")
        self.assertEqual(result.returncode, 0, result.stderr)
        before, matched, rebound = json.loads(result.stdout)["rows"]
        self.assertEqual(matched["verdict"], "matched")
        for row in (before, rebound):
            self.assertEqual(row["verdict"], "unavailable")
            self.assertEqual(row["reference"]["rm_status"], "0x1")

        gap["hwmon"]["temp3_input"] = "EIO"
        ordinary = compare_record(import_paired_capture(paired_capture(gap)))["rows"][0]
        self.assertEqual(ordinary["reason"], "reference failed (error)")

    def test_unknown_archive_board_rejects_only_its_row(self):
        for known, unknown, verdict in ((GPU, PEER, "unavailable"), (PEER, GPU, "unpaired")):
            with self.subTest(unknown=unknown):
                identity = {"phase": "identity", "bdf": known, "card": "quadro" if known == GPU else "tesla"}
                result = run_compare_cli(paired_capture(identity, after_stop_sample()), "--paired-capture")
                self.assertEqual(result.returncode, 1, result.stderr)
                rows = {row["bdf"]: row for row in json.loads(result.stdout)["rows"]}
                self.assertEqual(rows[known]["verdict"], verdict)
                self.assertEqual(rows[unknown]["verdict"], "rejected")
                self.assertIsNone(rows[unknown]["board"])
                self.assertIn(unknown, rows[unknown]["capture_error"])

    def test_before_attach_uses_recorded_board(self):
        cold = archive_sample(test="warm-tesla", phase="before_attach", hwmon={"temp3_input": "ENODATA"})
        del cold["card"]
        identity = {"phase": "identity", "bdf": GPU, "card": "tesla"}
        rows = compare_record(import_paired_capture(paired_capture(cold, identity, cold)))["rows"]
        self.assertEqual([row["verdict"] for row in rows], ["rejected", "unavailable"])

    def test_capture_preserves_all_observations_and_uses_raw_channel(self):
        sample = matched_archive_sample()
        cold = dict(sample, phase="before_attach", rm=None, hwmon={"temp3_input": "ENODATA"})
        del cold["temp3_before_rm"], cold["temp3_after_rm"]
        peer = dict(cold, card="tesla", bdf=PEER)
        capture = paired_capture(cold, peer, sample, dict(sample, temp3_after_rm=38000), after_stop_sample(),
                                 dict(cold, phase="after_rebind_before_open"),
                                 dict(sample, phase="after_restart"), {"phase": "copy_check"})
        result = compare_record(import_paired_capture(capture))
        self.assertEqual(result["counts"],
                         {"total": 8, "matched": 2, "unavailable": 4, "unpaired": 2, "rejected": 0})
        matched, crossing = result["rows"][2:4]
        self.assertEqual(matched["output"]["observed_at_ns"], 5_250_000)
        self.assertNotIn("acquired_at_ns", matched["reference"])
        self.assertIn("changed across", crossing["reason"])
        self.assertEqual(result["rows"][5]["output"]["bdf"], PEER)
        self.assertEqual(result["rows"][5]["output"]["value"], 34000)

        capture["sample"].extend([
            dict(sample, rm={"command": "unexpected"}),
            dict(sample, hwmon={"temp3_input": "EIO"}),
            dict(sample, hwmon={"temp3_input": "ENODATA"}),
            dict(sample, hwmon={"temp3_input": "ETIMEDOUT"}),
        ])
        rejected = compare_record(import_paired_capture(capture))["rows"][-4:]
        self.assertEqual([row["verdict"] for row in rejected], ["rejected"] * 4)
        self.assertIn("malformed pair", rejected[0]["reason"])
        self.assertEqual(rejected[1]["output"]["errno"], "EIO")
        self.assertIn("valid source", rejected[2]["reason"])
        self.assertEqual(rejected[3]["output"]["state"], "timed_out")
        self.assertEqual(rejected[3]["output"]["errno"], "ETIMEDOUT")

        capture["sample"] = [dict(sample, rm=dict(sample["rm"], channel=value)) for value in (None, [], "28")]
        capture["sample"].append(sample)
        result = compare_record(import_paired_capture(capture))
        self.assertEqual(result["counts"],
                         {"total": 4, "matched": 1, "unavailable": 0, "unpaired": 0, "rejected": 3})
        for row in result["rows"][:3]:
            self.assertIn("RM channels must be a JSON object", row["reason"])


if __name__ == "__main__":
    unittest.main()
