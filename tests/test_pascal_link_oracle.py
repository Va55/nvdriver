#!/usr/bin/env python3
"""CLI tests for tools/generate_pascal_link_oracle.py."""
import os
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import generate_pascal_link_oracle as oracle  # noqa: E402
from _file_digest import selected_object_override  # noqa: E402


class PascalLinkOracleTests(unittest.TestCase):
    def test_cli_object_overrides_stale_environment(self):
        path = Path("nv-kernel.o_binary").resolve()
        for flags in ([], ["--check"]):
            with self.subTest(flags=flags), patch.dict(os.environ, {"NV_KERNEL_O_BINARY": "stale"}):
                # Exercise the resolver at emulator construction without needing the stock binary.
                with patch.object(oracle, "Stock", side_effect=selected_object_override), \
                        patch.object(oracle, "render") as render, patch.object(oracle, "write_or_check_text"):
                    oracle.main(["--rm-object", str(path), *flags])
                    render.assert_called_once_with(("NV_KERNEL_O_BINARY", path))


if __name__ == "__main__":
    unittest.main()
