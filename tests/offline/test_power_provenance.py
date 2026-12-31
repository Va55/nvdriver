"""Offline reference checks for PCIe board-power observations and rail sums."""

from collections import Counter, defaultdict
import csv
from itertools import pairwise
import json
from pathlib import Path
import unittest


FIXTURES = Path(__file__).parent / "fixtures"
RAIL_GROUP = {0, 3, 4, 5, 6}


def rail_channels(mask):
    return {channel for channel in range(32) if mask & (1 << channel)}


def rail_residuals(rows, mask):
    """Return both signed residuals per unit, or a gap for an incomplete sample."""
    identity = {(row["capture"], row["gpu_id"], row["sample_id"]) for row in rows}
    readings = {row["channel"]: row for row in rows}
    if len(identity) != 1 or len(readings) != len(rows):
        return None
    if not (readings.keys() & rail_channels(mask)) >= RAIL_GROUP:
        return None

    def residuals(unit):
        ch0, ch3, ch4, ch5, ch6 = (readings[ch][unit] for ch in (0, 3, 4, 5, 6))
        return ch3 + ch6 - ch0, ch4 + ch5 - ch6

    return {unit: residuals(unit) for unit in ("mW", "mA")}


def observations(fixture, replay):
    """Project the typed, independently timed fields used by these vectors."""
    now = replay["observed_at_ns"]
    readings = {
        fixture["readings"][name]["field"]: fixture["readings"][name]
        for name in replay["inputs"]
    }
    result = {}
    for field, source in fixture["sources"].items():
        reading = readings.get(field, {})
        acquisition = reading.get("at_ns")
        expiry = reading.get("expires_at_ns")
        window = reading.get("window_ns")
        state = "unavailable"
        value = None

        if acquisition is not None and acquisition <= now:
            if expiry is not None and now >= expiry:
                state = "stale"
            elif ((field == "effective_limit" and reading["policy_id"] != fixture["tgp_policy_id"])
                  or (field == "average" and not (window and 0 <= window[0] < window[1] == acquisition))):
                pass
            else:
                state = "valid"
                value = reading["reason"] if field == "throttle" else 1000 * reading["raw_mw"]

        result[field] = {
            "bdf": fixture["bdf"],
            "runtime_id": fixture["runtime_id"],
            "source": reading.get("source", source["source"]),
            "unit": source["unit"],
            "state": state,
            "value": value,
            "evidence_tier": fixture["evidence_tier"],
            "observed_at_ns": now,
            "acquired_at_ns": acquisition,
            "window_ns": window,
        }
        if "errno" in reading:
            result[field]["errno"] = reading["errno"]
    return result


class PowerProvenanceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fixture = json.loads((FIXTURES / "power_provenance.json").read_text())
        cls.groups = defaultdict(list)
        with (FIXTURES / "gv100_power_rails.csv").open(newline="") as archive:
            for raw in csv.DictReader(archive):
                row = {key: value if key == "capture" else int(value) if value else None
                       for key, value in raw.items()}
                identity = (row["capture"], row["gpu_id"], row["sample_id"])
                cls.groups[identity].append(row)

    def test_all_archived_same_sample_groups_close_in_both_units(self):
        self.assertEqual(self.fixture["schema_version"], 1)
        counts = Counter()
        for (capture, gpu, sample), rows in self.groups.items():
            with self.subTest(capture=capture, gpu=gpu, sample=sample):
                metadata = self.fixture["captures"][capture]
                layout = self.fixture["rail_layouts"][metadata["layout"]]
                mask = int(layout["monitor_mask"], 16)
                selected = rail_channels(mask)
                diagnostic = set(layout["uncounted_diagnostic_channels"])
                self.assertEqual({row["channel"] for row in rows}, selected | diagnostic)
                self.assertFalse(selected & diagnostic)
                self.assertEqual(selected | diagnostic, rail_channels(int(layout["device_mask"], 16)))
                for row in rows:
                    self.assertGreater(row["observed_at_ns"], 0)
                    if row["voltage_observed_at_ns"] is not None:
                        self.assertGreaterEqual(row["voltage_observed_at_ns"], row["observed_at_ns"])
                    if row["channel"] in diagnostic:
                        self.assertEqual((row["mW"], row["mA"]), (0, 0))
                self.assertEqual(rail_residuals(rows, mask), {"mW": (0, 0), "mA": (0, 0)})
                counts[capture] += 1
        self.assertEqual(counts, {
            name: capture["groups"] for name, capture in self.fixture["captures"].items()
        })
        self.assertEqual(sum(counts.values()), 15)

    def test_rail_identity_is_layout_specific(self):
        common = self.fixture["common_rails"]
        self.assertEqual({int(channel): identity for channel, identity in common.items()
                          if int(channel) in RAIL_GROUP}, {
            0: ["0x02", "0xf5"], 3: ["0x01", "0xff"], 4: ["0x01", "0xfc"],
            5: ["0x01", "0xfa"], 6: ["0x02", "0xfb"],
        })
        quadro, tesla = (self.fixture["rail_layouts"][board] for board in ("quadro", "tesla"))
        self.assertEqual(quadro["extra_rails"], {"10": ["0x01", "0xfb"]})
        self.assertEqual(tesla["extra_rails"], {})
        for layout in (quadro, tesla):
            self.assertEqual(layout["ina3221_input_shunt_ufxp8_8_mohm"], [5 * 256] * 3)

    def test_rail_group_rejects_cross_sample_cross_gpu_and_missing_rows(self):
        rows = self.groups["tesla-default", 256, 12]
        mask = 0xff
        for field, value in (("sample_id", 13), ("gpu_id", 512), ("capture", "tesla-pmu1")):
            with self.subTest(field=field):
                self.assertIsNone(rail_residuals([dict(rows[0], **{field: value}), *rows[1:]], mask))
        self.assertIsNone(rail_residuals(rows[1:], mask))
        self.assertIsNone(rail_residuals([*rows, rows[0]], mask))
        self.assertIsNone(rail_residuals(rows, mask & ~(1 << 6)))

    def test_rail_equations_are_independent_and_do_not_sum_subtotal_twice(self):
        rows = self.groups["tesla-default", 256, 12]
        self.assertEqual((rows[0]["mW"], rows[0]["mA"]), (41629, 3424))
        # A slot change breaks only the total, and an auxiliary shunt change breaks only the subtotal.
        mutated = [dict(row, mW=row["mW"] + (row["channel"] == 3),
                        mA=row["mA"] + (row["channel"] == 4)) for row in rows]
        self.assertEqual(rail_residuals(mutated, 0xff), {"mW": (1, 0), "mA": (0, 1)})

    def test_fixture_preserves_the_origin_time_and_state_of_each_field(self):
        fixture = self.fixture["synthetic"]
        for replay in fixture["replays"]:
            with self.subTest(replay=replay["name"]):
                fields = observations(fixture, replay)
                expected = replay["expected"]
                self.assertEqual({field: [row["state"], row["value"]]
                                  for field, row in fields.items()}, expected)

        fresh = observations(fixture, fixture["replays"][0])
        self.assertEqual(fresh["instantaneous"]["acquired_at_ns"], 1_400_000_000)
        self.assertEqual(fresh["average"]["acquired_at_ns"], 1_300_000_000)
        start, end = fresh["average"]["window_ns"]
        self.assertEqual(end - start, 1_000_000_000)
        segments = fixture["average_segments"]
        self.assertEqual((segments[0][0], segments[-1][1]), (start, end))
        self.assertTrue(all(left[1] == right[0] for left, right in pairwise(segments)))
        weighted_uw_ns = sum((end_ns - start_ns) * mw * 1000
                             for start_ns, end_ns, mw in segments)
        self.assertEqual(fresh["average"]["value"], weighted_uw_ns // (end - start))
        self.assertEqual(fresh["requested_cap"]["acquired_at_ns"], 400_000_000)
        self.assertEqual(fresh["effective_limit"]["acquired_at_ns"], 500_000_000)
        self.assertEqual(len({row["source"] for row in fresh.values()}), 5)
        self.assertEqual({row["unit"] for row in fresh.values()}, {"uW", "reason"})
        self.assertEqual({row["evidence_tier"] for row in fresh.values()}, {"synthetic"})

        missing = observations(fixture, fixture["replays"][1])["average"]
        self.assertEqual(missing["errno"], "ENODATA")
        self.assertIsNone(missing["acquired_at_ns"])
        stale = observations(fixture, fixture["replays"][5])["effective_limit"]
        self.assertEqual(stale["acquired_at_ns"], 500_000_000)
        self.assertEqual(stale["observed_at_ns"], 2_590_000_000)

    def test_archived_throttle_has_independent_power_cap_and_reason(self):
        archive = self.fixture["archived_governor"]
        idle, load, recovery = archive["samples"]
        self.assertEqual([row["phase"] for row in archive["samples"]], ["idle", "load", "recovery"])
        self.assertLess(idle["observed_at_ns"], load["observed_at_ns"])
        self.assertLess(load["observed_at_ns"], recovery["observed_at_ns"])
        self.assertEqual([row["reason_bits"] for row in archive["samples"]], [0, 0x4, 0])
        self.assertLess(load["clock_mhz"], recovery["clock_mhz"])
        for row in archive["samples"]:
            self.assertLess(row["board_power_mw"] * 1000, row["reported_configured_cap_uw"])
            self.assertEqual(row["reported_configured_cap_uw"], archive["requested_cap_mw"] * 1000)
            self.assertNotIn("acquired_at_ns", row)
            self.assertNotIn("effective_limit", row)

    def test_archived_legacy_file_exposes_power_without_an_average_window(self):
        archive = self.fixture["archived_legacy_hwmon"]
        cold, idle, load, recovery = archive["samples"]
        self.assertEqual(archive["unit"], "uW")
        self.assertEqual(cold["power1_average"], "ENODATA")
        self.assertEqual(cold["power1_cap"], "ENODATA")
        self.assertEqual([row["power1_average"] for row in (idle, load, recovery)],
                         [41_629_000, 88_535_000, 41_537_000])
        for row in archive["samples"]:
            self.assertEqual(row["power1_input"], "ENOENT")
            self.assertNotIn("window_ns", row)


if __name__ == "__main__":
    unittest.main()
