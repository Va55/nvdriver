"""Replay legacy sensor observations without a driver or GPU."""

import sys
import unittest
from pathlib import Path

if __package__:
    from ._pmu_bringup_harness import ROOT, compile_and_run
else:
    from _pmu_bringup_harness import ROOT, compile_and_run


sys.path.insert(0, str(ROOT / "tests/kernel-module-gate"))
from c_fixture import run_c_harness


class LegacySensorProvenanceTests(unittest.TestCase):
    def test_rm_facts_and_publication(self):
        source = (ROOT / "src/nvidia/kernel/rmapi_node.rs").read_text(encoding="utf-8")
        start = source.index("pub(crate) unsafe fn update_live_telemetry(")
        update = source[start:source.index("\n}", start)]
        fan_start = update.index("        if !f.is_gv100() {")
        fan_end = update.index("        let cur_gpc_khz", fan_start)
        util_start = update.index("        f.live_video_util =")
        util_end = update.index("        let power =", util_start)
        sample_start = update.index("nv_rs_core::gpu::hwmon_telemetry::HwmonSample::from_optional_readings(")
        sample_end = update.index(";", sample_start)
        fixture = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        fixture = fixture.replace("/* LEGACY_FAN */", update[fan_start:fan_end])
        fixture = fixture.replace("/* UTILIZATION */", update[util_start:util_end])
        fixture = fixture.replace("/* SAMPLE */", update[sample_start:sample_end])
        compile_and_run(fixture, "legacy_sensor_provenance")

    def test_hwmon_adapter(self):
        fixture = ROOT / "tests/hwmon-mock"
        run_c_harness("hwmon", (fixture / "fixture.c").read_text(),
                      ("-std=gnu11", "-O2", "-DNV_RS_GPL_HWMON", "-I", str(fixture)))


if __name__ == "__main__":
    unittest.main()
