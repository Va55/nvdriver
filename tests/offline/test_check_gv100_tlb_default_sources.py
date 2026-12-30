from pathlib import Path
import unittest
from unittest import mock

from tools import check_gv100_tlb_oracle as oracle


class UvmDefaultSourceResolutionTests(unittest.TestCase):
    def test_default_sources_are_tried_in_order_without_overrides(self):
        defaults = (
            Path("/home/geodd/nvidia-driver/analysis-580.178.04/extracted/kernel/nvidia-uvm"),
            Path("/usr/src/nvidia-580.178.04/nvidia-uvm"),
            Path("/usr/src/nvidia-srv-580.178.04/nvidia-uvm"),
        )
        for index, expected in enumerate(defaults):
            available = {directory / "uvm_pascal_host.c" for directory in defaults[index:]}
            with self.subTest(expected=expected), mock.patch.dict(oracle.os.environ, {}, clear=True):
                with mock.patch.object(Path, "is_file", autospec=True, side_effect=available.__contains__):
                    self.assertEqual(oracle.resolve_uvm_source_dir(), expected)
