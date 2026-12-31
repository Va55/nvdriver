from contextlib import redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest import mock


sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_software_controls.py"
main = runpy.run_path(str(SCRIPT))["main"]


class ReportDigestTests(unittest.TestCase):
    def test_digest_identifies_compared_bytes_even_if_input_changes(self):
        record = dict(request="0xc0104629", label="synthetic", input_top="00" * 16,
                      response="00" * 16, linux_errno=0, status=0)
        capture = json.dumps({"records": [record]}).encode()
        compare = main.__globals__["compare_records"]

        with tempfile.TemporaryDirectory() as tmp:
            original, rust, report = (Path(tmp) / name for name in ("original.json", "rust.json", "report.json"))
            original.write_bytes(capture)
            rust.write_bytes(capture)

            def replace_after_comparison(old, new, **kwargs):
                cases = compare(old, new, **kwargs)
                rust.write_bytes(b'{"records":[]}')
                return cases

            with mock.patch.dict(main.__globals__, compare_records=replace_after_comparison):
                with redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as result:
                    main(["--original", str(original), "--rust", str(rust), "--out", str(report)])
            self.assertEqual(result.exception.code, 0)
            parsed = json.loads(report.read_bytes())

        self.assertTrue(parsed["passed"])
        self.assertEqual(parsed["source_sha256"], {
            str(path): hashlib.sha256(capture).hexdigest() for path in (original, rust)
        })


class UnambiguousCaptureTests(unittest.TestCase):
    CAPTURE = json.dumps({"records": [dict(request="0xc0104629", label="synthetic", input_top="00" * 16,
                                           response="00" * 16, linux_errno=0, status=0)]}).encode()

    def assert_capture_rejected(self, bad_capture, message):
        with tempfile.TemporaryDirectory() as tmp:
            original, rust, report = (Path(tmp) / name for name in ("original.json", "rust.json", "report.json"))
            original.write_bytes(bad_capture)
            rust.write_bytes(self.CAPTURE)

            with redirect_stdout(io.StringIO()) as stdout, self.assertRaises(SystemExit) as result:
                main(["--original", str(original), "--rust", str(rust), "--out", str(report)])
            self.assertIn(message, str(result.exception.code))
            self.assertEqual(stdout.getvalue(), "")
            self.assertFalse(report.exists())

    def test_duplicate_root_key_is_rejected(self):
        self.assert_capture_rejected(b'{"records":[],"records":[]}', "duplicate evidence JSON key: records")

    def test_duplicate_record_key_is_rejected(self):
        self.assert_capture_rejected(b'{"records":[{"label":"a","label":"b"}]}',
                                     "duplicate evidence JSON key: label")

    def test_nonfinite_number_is_rejected(self):
        self.assert_capture_rejected(b'{"records":[{"status":NaN}]}', "nonfinite evidence JSON number: NaN")
