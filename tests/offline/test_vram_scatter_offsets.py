# SPDX-License-Identifier: MIT
"""Verify scatter sample placement without loading CUDA."""

from pathlib import Path
import runpy
import unittest


class ScatterProbeOffsetsTests(unittest.TestCase):
    def test_uneven_allocation_samples_the_split_and_final_byte(self):
        source = Path(__file__).resolve().parents[2] / "tools/vm/vram_scatter_probe.py"
        offsets = runpy.run_path(str(source))["scatter_probe_offsets"]
        chunk, size, width = 64, 109, 16

        self.assertEqual(
            [(start, start + width) for start in offsets(chunk, size, width)],
            [(0, 16), (48, 64), (56, 72), (64, 80), (93, 109)],
        )
