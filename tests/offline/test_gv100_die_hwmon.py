"""Run the production GV100 die worker with scripted MMIO and cache admission."""

from pathlib import Path
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, compile_and_run, rust_function, worker_channels
else:
    from _pmu_bringup_harness import BRINGUP_RS, compile_and_run, rust_function, worker_channels


class Gv100DieHwmonTests(unittest.TestCase):
    def test_die_worker(self):
        source = BRINGUP_RS.read_text(encoding="utf-8")
        fixture = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        compile_and_run(
            "\n".join((worker_channels(source), rust_function(source, "runtime_hwmon_die_temperature"),
                       rust_function(source, "runtime_gv100_thermal_status"), fixture)),
            "gv100_die_hwmon",
        )


if __name__ == "__main__":
    unittest.main()
