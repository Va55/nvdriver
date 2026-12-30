import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import driver_profile as profile  # noqa: E402


class ReportMetricsTests(unittest.TestCase):
    def test_zero_and_missing_profile_fields_are_reported_as_changes(self):
        data = {
            "keys.json": {"si": [], "sc": [], "engine_map": [], "gmcapi": []},
            "rmapi-tables-open.json": {"methods": [], "ancestor_methods": []},
            "uvm.json": {"ioctls": {}, "layouts": {}, "routes": []},
            "references.json": {},
        }
        fields = {
            "old": {"added": 9, "removed": 0, "unchanged": 0},
            "new": {"added": 9, "introduced": 0, "unchanged": 0},
        }

        def load(version, name):
            if name == "facts.json":
                return {"profile": fields[version], "identity": {}, "facts": {}}
            return data[name]

        with patch.multiple(
            profile, load=load, ORACLES={}, class_db_delta_items=lambda *args: [],
            invariant_items=lambda *args: [], used_keys=lambda: None,
            referenced_controls=lambda: ({}, []), rust_routes=lambda *args: [],
            cited_functions=lambda: {}, rpc_items=lambda *args: [],
        ):
            data["class-db.json"] = {}
            items = profile.report_items("new", "old")
        self.assertEqual([(item["id"], item["text"]) for item in items], [
            ("data:introduced", "`introduced`: None -> 0"),
            ("data:removed", "`removed`: 0 -> None"),
        ])
