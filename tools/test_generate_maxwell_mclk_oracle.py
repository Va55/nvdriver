"""CLI checks that need neither the stock object nor Unicorn."""
import os
import unittest
from pathlib import Path
from unittest.mock import patch

import generate_maxwell_mclk_oracle as oracle
from _file_digest import selected_object_override


class MaxwellClockCliTest(unittest.TestCase):
    def test_explicit_object_wins_over_both_aliases(self):
        stale = {"NV_KERNEL_O_BINARY": "stale", "NV_RS_RM_OBJECT": "other"}
        expected = Path("explicit").resolve()

        def check_selection():
            _, path = selected_object_override()
            self.assertEqual(path, expected)

        with (
            patch.dict(os.environ, stale),
            patch.object(oracle, "Stock", side_effect=check_selection) as stock,
            patch.object(oracle, "render"),
            patch.object(oracle, "write_or_check_text"),
        ):
            self.assertEqual(oracle.main(["--check", "--rm-object", "explicit"]), 0)
            stock.assert_called_once()
