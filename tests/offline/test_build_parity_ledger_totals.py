import contextlib
import hashlib
import io
import json
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch


main = runpy.run_path(str(
    Path(__file__).resolve().parents[2] / "tools/build_parity_ledger.py"
))["main"]


class LedgerTotalsTests(unittest.TestCase):
    def test_counts_each_row_in_its_domain_and_refuses_an_absent_domain_in_strict_mode(self):
        digest = hashlib.sha256(b"synthetic").hexdigest()
        first = {"domain": "first", "id": "1", "status": "PARTIAL", "note": "synthetic partial"}
        second = {"domain": "second", "id": "1", "status": "MISSING", "note": "synthetic missing"}
        audits = {name: lambda *args: [] for name in main.__globals__ if name.startswith("audit_")}
        audits["audit_escapes"] = lambda: [first, {**first, "id": "2"}, second]
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "reports").mkdir()
            (root / "docs").mkdir()
            args = SimpleNamespace(semantic_diff=None, stock_dir=root, open_gpu_root=root,
                                   libcuda=None, libnvml=None, strict=True, check=False)
            report_path = root / "reports/parity_ledger_580.json"
            stderr = io.StringIO()
            with (
                patch.dict(main.__globals__, **audits, ROOT=root, parse_args=lambda: args,
                           collect_dispatched_rm_controls=lambda: set(),
                           USERSPACE_SHA256=dict.fromkeys(
                               ("libcuda.so.580.178.04", "libnvidia-ml.so.580.178.04"), digest),
                           SUBSYSTEM_OWNERS=[("absent", "owner", "scope")]),
                patch.object(Path, "exists", return_value=True),
                patch.object(Path, "read_bytes", return_value=b"synthetic"),
                contextlib.redirect_stderr(stderr),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(main(), 3)
                self.assertIn("domain 'absent' is missing or empty", stderr.getvalue())
                self.assertFalse(report_path.is_file())
                args.strict = False
                self.assertEqual(main(), 0)
            report = json.loads(report_path.read_text())
            zeros = dict.fromkeys(("PORTED", "PARTIAL", "MISSING", "INTENTIONALLY_EXCLUDED"), 0)
            self.assertEqual(report["summary"], {
                "first": {**zeros, "PARTIAL": 2},
                "second": {**zeros, "MISSING": 1},
            })
            self.assertEqual(report["totals"], {**zeros, "PARTIAL": 2, "MISSING": 1})
