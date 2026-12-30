import contextlib
import io
import json
import runpy
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/decode_original_pt_bounded.py"
main = runpy.run_path(str(SCRIPT))["main"]
ERROR = "instruction trace error code 6: mismatch\n"


class BoundedPtCliTests(unittest.TestCase):
    def test_cli_limits_stop_consuming_mock_output(self):
        cases = (
            (1, 3, "line_limit", ["sample\n", ERROR], 1, 0),
            (5, 2, "error_limit", [ERROR, "sample\n", ERROR, ERROR], 3, 2),
        )
        for max_lines, max_errors, stop, lines, count, errors in cases:
            with self.subTest(stop=stop), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "decode.txt"
                child = mock.Mock(stdout=io.StringIO("".join(lines)))
                child.wait.return_value = -signal.SIGINT
                with mock.patch.object(subprocess, "Popen", return_value=child) as launch:
                    with contextlib.redirect_stdout(io.StringIO()):
                        main([
                            "--input", "synthetic.data", "--kallsyms", "synthetic.syms",
                            "--output", str(output), "--max-lines", str(max_lines),
                            "--max-errors", str(max_errors), "--time", "1.0,2.0",
                        ])
                launch.assert_called_once()
                command = launch.call_args.args[0]
                self.assertEqual(command[command.index("--time") + 1], "1.0,2.0")
                child.send_signal.assert_called_once_with(signal.SIGINT)
                self.assertEqual(output.read_text(), "".join(lines[:count]))
                report = json.loads(output.with_suffix(".json").read_text())
                self.assertEqual((report["stop"], report["output_lines"], report["trace_errors"]),
                                 (stop, count, errors))
