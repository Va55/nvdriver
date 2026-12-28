"""Verify capture-file decoding without DRM headers or devices."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

CAPTURE_TOOLS = Path(__file__).resolve().parents[2] / "tools/ioctl_capture"


class DecodeCaptureTest(unittest.TestCase):
    def test_reads_utf8_device_name_under_ascii_locale(self):
        record = {"seq": 507, "dev": "/dev/dri/réndérD128", "request": "0xc0186455"}
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "capture.jsonl"
            path.write_text(json.dumps(record, ensure_ascii=False) + "\n", encoding="utf-8")
            result = subprocess.run(
                [sys.executable, "-c",
                 "import json, sys; from pathlib import Path; from decode_nv_drm import read_capture; "
                 "print(json.dumps(read_capture(Path(sys.argv[1]))))", str(path)],
                check=False, cwd=CAPTURE_TOOLS,
                env=dict(os.environ, LC_ALL="C", PYTHONUTF8="0"),
                capture_output=True, text=True, timeout=10,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), [record])
