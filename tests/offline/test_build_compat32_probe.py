import contextlib
import io
from pathlib import Path
import runpy
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


main = runpy.run_path(
    str(Path(__file__).resolve().parents[2] / "tools/build_compat32_probe.py")
)["main"]


class Compat32BuildTests(unittest.TestCase):
    def test_failed_compiler_does_not_report_existing_output_as_success(self):
        with TemporaryDirectory() as tmp:
            output = Path(tmp) / "probe"
            for existing in (False, True):
                with self.subTest(existing=existing):
                    if existing:
                        output.write_bytes(b"old probe")
                    stdout = io.StringIO()
                    failure = subprocess.CalledProcessError(7, ["cc"])
                    with (
                        patch.object(subprocess, "run", side_effect=failure) as compiler,
                        contextlib.redirect_stdout(stdout),
                        self.assertRaises(subprocess.CalledProcessError) as raised,
                    ):
                        main(["--node", "/dev/nvidia-rsctl", "--out", str(output)])
                    self.assertIs(raised.exception, failure)
                    compiler.assert_called_once()
                    self.assertTrue(compiler.call_args.kwargs["check"])
                    self.assertEqual(stdout.getvalue(), "")
