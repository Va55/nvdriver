"""Synthetic report coverage for the register sampler."""

import io
import json
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

from tools import sample_gpu_registers as sampler


class RegisterSampleReportTests(unittest.TestCase):
    def test_no_sample_is_distinct_from_a_sample_of_zero(self):
        for times, sample_count, expected in (
            ([0, 1], 0, {}),
            ([0, 0, 1], 1, {"000010": ["00000000"]}),
        ):
            with self.subTest(sample_count=sample_count):
                bar = bytes(0x14)
                stdout = io.StringIO()
                with (patch.object(sampler, "os") as system,
                      patch.object(sampler.Path, "exists", return_value=False),
                      patch.object(sampler, "mmap") as mapping,
                      patch.object(sampler, "time") as clock,
                      patch.object(sampler, "REGISTERS", ((0x10, 1),)),
                      redirect_stdout(stdout)):
                    system.open.return_value = 7
                    system.uname.return_value.release = "mock-kernel"
                    mapping.mmap.return_value.__enter__.return_value = bar
                    clock.monotonic.side_effect = times
                    self.assertEqual(sampler.main(["--pci", "0000:01:00.0", "--seconds", "1"]), 0)
                report = json.loads(stdout.getvalue())
                self.assertEqual(report["samples"], sample_count)
                self.assertEqual(report["values"], expected)
