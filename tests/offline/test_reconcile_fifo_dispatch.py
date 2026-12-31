from pathlib import Path
import runpy
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/reconcile_native_fifo_live_bootstrap.py"
reconcile_dispatch = runpy.run_path(str(SCRIPT))["reconcile_dispatch"]


class DispatchTests(unittest.TestCase):
    def test_requires_distinct_owners_and_complete_dispatch_pairs(self):
        groups = [{"gpu_owner": owner} for owner in range(8)]
        events = [
            {"gpu_owner": owner, "stage": "Load", "engine_ordinal": ordinal,
             "callback": {"name": name}}
            for owner in range(8)
            for ordinal, name in ((69, "_nv004197rm"), (70, "_nv004147rm"))
        ]
        self.assertEqual(reconcile_dispatch({"gpu_groups": groups, "events": events}), events)
        for bad_groups, bad_events, error in (
            (groups[:-1], events, "expected 8"),
            (groups[:-1] + groups[:1], events[:-2], "duplicate live GPU owner"),
            (groups, events[:-1], "unexpected Load dispatch"),
            (groups, events + events[-1:], "unexpected Load dispatch"),
        ):
            with self.subTest(error=error, event_count=len(bad_events)):
                with self.assertRaisesRegex(SystemExit, error):
                    reconcile_dispatch({"gpu_groups": bad_groups, "events": bad_events})
