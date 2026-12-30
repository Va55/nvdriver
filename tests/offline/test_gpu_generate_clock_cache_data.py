import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class ClockCacheInputTests(unittest.TestCase):
    def test_incomplete_and_duplicate_input_is_rejected_before_formatting(self):
        source = Path(__file__).resolve().parents[2] / "tools/gpu_generate_clock_cache_data.py"
        main = runpy.run_path(str(source))["main"]
        rows = [f"param_5[{i * 4}] = 0x1;" for i in (*range(66), *range(67, 75))]
        flags = [f"*(undefined1 *)((long)param_5 + {i * 16:#x}) = 0;" for i in range(66)]
        tail = "    lVar11 = *(long *)(param_1 + 0x1ec0);"
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, NV_RS_ANALYSIS_ROOT=tmp), \
                patch("subprocess.run") as formatter:
            functions = Path(tmp) / "decompiled/kernel-rm-all/functions"
            path = functions / "a/a__nv020153rm.c"
            path.parent.mkdir(parents=True)
            for stores in (rows[:-1], rows + rows[-1:]):
                path.write_text("\n".join(stores + flags + [tail]))
                with self.assertRaisesRegex(SystemExit, "incomplete or unexpected clock cache rows"):
                    main([])
            duplicate = functions / "b/b__nv020153rm.c"
            duplicate.parent.mkdir()
            duplicate.touch()
            with self.assertRaisesRegex(SystemExit, "multiple __nv020153rm.c inputs"):
                main([])
            formatter.assert_not_called()
