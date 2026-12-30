"""Verify the time conversion report using only synthetic C sources."""
import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import check_system_time_source as systime


class SystemTimeSourceTests(unittest.TestCase):
    def test_missing_original_is_rejected(self):
        with mock.patch.dict(systime.os.environ, {}, clear=True), mock.patch.object(
            Path, "is_file", return_value=False
        ):
            with self.assertRaisesRegex(SystemExit, "Unable to locate nvidia/os-interface.c"):
                systime.resolve_original_os_interface()

    def test_report_hashes_the_source_used_for_comparison(self):
        conversion = """
            struct timespec64 now;
            ktime_get_real_ts64(&now);
            *s = (u32)now.tv_sec;
            *us = (u32)(now.tv_nsec / NSEC_PER_USEC);
        """
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            original = root / "os-interface.c"
            replacement = root / "clock_adapter.c"
            original.write_text(
                "NV_STATUS NV_API_CALL os_get_system_time(u32 *s, u32 *us) {"
                + conversion + "return NV_OK; }"
            )
            replacement.write_text("void nv_rs_clock_system_time(u32 *s, u32 *us) {" + conversion + "}")
            expected_hash = hashlib.sha256(replacement.read_bytes()).hexdigest()
            check_output = systime.subprocess.check_output

            def run_comparison(*args, **kwargs):
                result = check_output(*args, **kwargs)
                replacement.write_text("not the source that was compiled")
                return result

            with (
                mock.patch.object(systime, "R", root),
                mock.patch.object(systime, "REPLACEMENT", replacement),
                mock.patch.object(systime, "resolve_original_os_interface", return_value=original),
                mock.patch.object(systime.subprocess, "check_output", side_effect=run_comparison),
            ):
                systime.main()
            report = json.loads((root / "reports/system-time-source.json").read_text())
            self.assertEqual(report["cases"], 35)
            self.assertEqual(report["source_sha256"][str(replacement)], expected_hash)
