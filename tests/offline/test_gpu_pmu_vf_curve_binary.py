#!/usr/bin/env python3
"""Check the GV100 PMU V/F curve Unicorn vectors and reject protocol/math drift."""
import ast
import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))

import check_gpu_pmu_vf_curve_binary as oracle  # noqa: E402
from _gpu_pmu_oracle_check import write_or_check_json  # noqa: E402


class GpuPmuVfCurveOracleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.report = json.loads(oracle.REPORT.read_text())

    def test_symbols_requests_gates_and_c2_vectors(self) -> None:
        self.assertEqual([n.lineno if isinstance(n, ast.Assert) else n.value for n in ast.walk(ast.parse(Path(oracle.__file__).read_text()))
                          if isinstance(n, ast.Assert) or (isinstance(n, ast.Constant) and n.value in ("<II24x", "<II8xII8x"))], ["<II8xII8x"])
        for key, spec in (("perf_load_request_hex", (0x13, 0x02, 1, 0)),
                          ("perf_unload_request_hex", (0x13, 0x02, 0, 0)),
                          ("vf_status_request_hex", (0x0D, 0x00, 5, 1))):
            frame = bytes.fromhex(self.report[key])
            oracle.check_rpc(frame, *spec)
            for idx in range(len(frame)):
                mutated = bytearray(frame)
                mutated[idx] ^= 1
                with self.assertRaisesRegex(AssertionError, "unexpected RPC"):
                    oracle.check_rpc(bytes(mutated), *spec)
        grid, slaves, f2v, v2f = oracle.expected_c2_vectors()
        self.assertEqual((oracle.OUT_SENTINELS, f2v.split(",")[-1], v2f.split(",")[0], v2f.split(",")[2]),
                         ((0xDEAD0001, 0xDEAD0002), "1432=0:0/1425:837500", "712500=0:0/718750:1290", "750000=718750:1290/718750:1290"))
        self.assertEqual(self.report, {
            "original_sha256": "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b",
            "chip_hal": "0x23", "rm_hal": 2, "transport": oracle.TRANSPORT,
            "symbols": ",".join(f"{k}={v:#x}" for k, v in oracle.SYMBOLS.items()),
            "perf_transport_words": ":".join(map(str, oracle.PERF_TRANSPORT)),
            "perf_load_request_hex": self.report["perf_load_request_hex"],
            "perf_unload_request_hex": self.report["perf_unload_request_hex"],
            "perf_cases": "blocked_gate=0x40:0:0:-,load_error=0x65:1:0:-,load_ok=0x0:1:1:+2,"
                          "unload_error=0x65:1:0:-2,unload_ok=0x0:1:0:-2",
            "vf_status_meta": oracle.VF_STATUS_META, "vf_status_request_hex": self.report["vf_status_request_hex"],
            "vf_status_cases": "empty_group=0x56:0:-,not_ready=0x6f:0:-,not_set=0x40:0:-,"
                               "transport_error=0x65:1:0xb8c50:0x50110:0,"
                               "success=0x0:1:0xb8c50:0x50110:0+0xb8c50:0x50110:1",
            "nafll_params": f"{':'.join(map(str, oracle.NAFLL_PARAMS))}:zero=0x1f", "nafll_points": grid,
            "slave_ratios": ",".join(f"{k}:{v}" for k, v in oracle.SLAVE_RATIOS), "slave_cases": slaves,
            "vf_curve": f"{','.join(f'{f}:{v}' for f, v in oracle.SAMPLE_CURVE)}:zero=0x1f:0xdead0001:0xdead0002",
            "vf_freq_to_volt": f"_nv012442rm->_nv012733rm:{f2v}", "vf_volt_to_freq": f"_nv012445rm->_nv012746rm:{v2f}",
        })

    def test_check_mode_rejects_drift_without_writing(self) -> None:
        tampered = copy.deepcopy(self.report)
        tampered["vf_status_request_hex"] = "ff" + tampered["vf_status_request_hex"][2:]
        with tempfile.TemporaryDirectory() as tmp:
            write_or_check_json(path := Path(tmp) / "oracle.json", tampered, check=False)
            with (patch.object(oracle, "REPORT", path), patch.object(oracle, "capture", return_value=self.report),
                  self.assertRaisesRegex(SystemExit, "report drift detected")):
                oracle.main(["--check"])
            self.assertEqual(json.loads(path.read_text()), tampered)

    def test_check_maintainer_compares_the_report_with_stock(self) -> None:
        self.assertRegex((Path(oracle.__file__).parents[1] / "Makefile").read_text(), r"(?m)^check-maintainer:\n(?:\t.*\n)*"
                         r'\tcd .*\$\(REA_PYTHON\)"? tools/check_gpu_pmu_vf_curve_binary\.py --check\n')


if __name__ == "__main__":
    unittest.main()
