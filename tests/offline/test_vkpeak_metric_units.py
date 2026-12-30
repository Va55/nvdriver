"""Synthetic vkpeak output; no workloads or guest execution."""

import importlib.util
from pathlib import Path
import unittest


TOOL = Path(__file__).resolve().parents[2] / "tools/vm/run_vgpu_vkpeak.py"
SPEC = importlib.util.spec_from_file_location("run_vgpu_vkpeak", TOOL)
VKPEAK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(VKPEAK)


class VkpeakMetricUnitsTests(unittest.TestCase):
    def test_compound_unit_does_not_count_as_measurement(self):
        result = VKPEAK.parse_vkpeak_metrics("copy-buffer = 250 GB/s/W")
        self.assertFalse(result["measured"])
        self.assertEqual(result["bandwidth_gbps"], {})

    def test_complete_bandwidth_unit_counts_as_measurement(self):
        result = VKPEAK.parse_vkpeak_metrics("copy-buffer = 250 GB/s")
        self.assertTrue(result["measured"])
        self.assertEqual(result["bandwidth_gbps"], {"copy-buffer": 250.0})
