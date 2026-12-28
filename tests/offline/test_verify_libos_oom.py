import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import verify_libos_oom as subject  # noqa: E402


class LibosBuildTests(unittest.TestCase):
    def test_cargo_and_rustc_use_group_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ):
            lib = Path(tmp) / "libcore.rlib"
            lib.touch()
            build = subprocess.CompletedProcess([], 0, json.dumps({
                "reason": "compiler-artifact", "target": {"name": "nv_rs_core"}, "filenames": [str(lib)],
            }), "")
            custom = str(Path(tmp) / "custom toolchain" / "rustc")
            for after_cargo, compiler in ((False, None), (True, None), (True, custom)):
                if compiler is None:
                    os.environ.pop("RUSTC", None)
                else:
                    os.environ["RUSTC"] = compiler
                cmd = [compiler or "rustc"] if after_cargo else ["cargo"]
                timeout = subprocess.TimeoutExpired(cmd, 120 if after_cargo else 300)
                with self.subTest(cmd=cmd), \
                        patch.object(subject, "run_process_group", create=True,
                                     side_effect=[build, timeout] if after_cargo else [timeout]) as run, \
                        patch.object(subprocess, "run", side_effect=AssertionError("build bypassed group cleanup")), \
                        patch.object(sys, "argv", ["verify_libos_oom.py", "--output", str(Path(tmp) / "report")]), \
                        self.assertRaises(subprocess.TimeoutExpired) as raised:
                    subject.main()
                self.assertIs(raised.exception, timeout)
                self.assertEqual(run.call_args.args[0][0], cmd[0])
                self.assertEqual(run.call_args.kwargs["timeout"], timeout.timeout)
