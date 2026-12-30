"""Verify capture-file decoding without DRM headers or devices."""

import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

from tools.ioctl_capture import decode_nv_drm

CAPTURE_TOOLS = Path(__file__).resolve().parents[2] / "tools/ioctl_capture"


class DecodeCaptureTest(unittest.TestCase):
    def test_summary_separates_unknown_drm_commands(self):
        layout = {
            "core": {"1": {"name": "KNOWN_CORE", "fields": {}}},
            "nv": {"1": {"name": "NVIDIA_KNOWN", "fields": {}}},
        }
        records = [
            {"seq": seq, "tid": 1, "request": request, "rc": rc, "errno": errno}
            for seq, (request, rc, errno) in enumerate([
                ("0x6401", 0, 0),   # known core command 1
                ("0x6441", 0, 0),   # known NVIDIA index 1
                ("0x6402", 0, 0),   # unknown core command 2
                ("0x6442", -1, 25),  # unknown NVIDIA index 2
                ("0x6442", -1, 25),
            ])
        ]
        stdout = io.StringIO()
        with (
            mock.patch.object(decode_nv_drm, "load_layout", return_value=layout),
            mock.patch.object(decode_nv_drm, "read_capture", return_value=records),
            contextlib.redirect_stdout(stdout),
        ):
            self.assertEqual(decode_nv_drm.main(["synthetic.jsonl", "--summary", "--json"]), 0)
        self.assertEqual(json.loads(stdout.getvalue()), {
            "counts": {"KNOWN_CORE": 1, "NVIDIA_KNOWN": 1, "DRM_0x02": 1, "NVIDIA_0x02": 2},
            "errors": [{"name": "NVIDIA_0x02", "errno": 25, "count": 2}],
        })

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
