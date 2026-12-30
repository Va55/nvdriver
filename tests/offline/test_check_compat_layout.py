import os
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


resolve_include_dirs = runpy.run_path(
    str(Path(__file__).resolve().parents[2] / "tools/check_compat_layout.py")
)["resolve_include_dirs"]


class IncludeResolutionTests(unittest.TestCase):
    def test_partial_override_falls_back_and_complete_override_wins(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            common = root / "override/common/inc"
            fallback = root / "extracted/kernel/common/inc"
            sdk = root / "sdk/src/common/sdk/nvidia/inc"
            for directory, headers in (
                (common, ("nv-ioctl.h",)),
                (fallback, ("nv-ioctl.h", "nvtypes.h")),
                (sdk, ("nvos.h",)),
            ):
                directory.mkdir(parents=True)
                for header in headers:
                    (directory / header).touch()
            with patch.dict(os.environ, {"NV_RS_ANALYSIS_ROOT": tmp,
                                         "NV_RS_KERNEL_SRC": str(root / "override"),
                                         "OPEN_GPU_ROOT": str(root / "sdk")}):
                self.assertEqual(resolve_include_dirs(), [fallback, sdk])
                (common / "nvtypes.h").touch()
                self.assertEqual(resolve_include_dirs(), [common, sdk])
