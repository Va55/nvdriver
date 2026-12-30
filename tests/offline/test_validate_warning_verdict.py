from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest


class WarningVerdictTests(unittest.TestCase):
    def test_only_successful_clean_scan_gets_pass(self):
        script = Path(__file__).resolve().parents[2] / "tools/validate_all.sh"
        function = "run_warn_step() {\n" + script.read_text().split(
            "run_warn_step() {\n", 1
        )[1].split("\n}\n", 1)[0] + "\n}\n"
        stub = (
            'LOGS=$1; scan_status=$2; message=$3\n'
            'scan() { printf "%s\\n" "$message"; return "$scan_status"; }\n'
            'run_warn_step silent_errors "; 0 fatal" scan\n'
        )
        with TemporaryDirectory() as logs:
            for status, message, verdict in (
                (0, "silent errors: R1=0; 0 fatal", "PASS"),
                (0, "SKIP: no scan input", "WARN"),
                (1, "silent errors: R1=0; 0 fatal", "WARN"),
            ):
                with self.subTest(status=status, message=message):
                    result = subprocess.run(
                        ["bash", "-c", function + stub, "fixture", logs, str(status), message],
                        check=True, capture_output=True, text=True, timeout=5,
                    )
                    self.assertTrue(result.stdout.startswith(f"{verdict} silent_errors:"), result.stdout)
