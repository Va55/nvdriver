import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class RaminReleaseTests(unittest.TestCase):
    def test_conflicting_release_metadata_does_not_select_source(self):
        script = Path(__file__).resolve().parents[2] / "tools/check_ramin_oracle.py"
        oracle = runpy.run_path(str(script))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src"
            for rel in oracle["REQUIRED_REL"]:
                path = src / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            version = oracle["EXPECTED_RELEASE"]
            header = src / "common/sdk/nvidia/inc/nvUnixVersion.h"
            header.parent.mkdir(parents=True, exist_ok=True)
            with patch.dict(os.environ, NV_RS_OPEN_GPU_SRC=tmp, OPEN_GPU_ROOT="",
                            NV_RS_ANALYSIS_ROOT=str(root / "absent")):
                self.assertIsNone(oracle["_detect_release"](src))
                (root / "version.mk").write_text(f"NVIDIA_VERSION = {version}\n")
                header.write_text(f'#define NV_VERSION_STRING "{version}"\n')
                self.assertEqual(oracle["find_open_gpu_src"](), src.resolve())
                header.write_text('#define NV_VERSION_STRING "0.0.0"\n')
                self.assertIsNone(oracle["_detect_release"](src))
                with self.assertRaisesRegex(SystemExit, "matching release metadata required"):
                    oracle["find_open_gpu_src"]()
