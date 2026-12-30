"""Exercise symbol membership using the same nm reader as the citation audit."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

TOOL = Path(__file__).resolve().parents[2] / "tools/verify_580_citations.py"
spec = importlib.util.spec_from_file_location("verify_580_citations", TOOL)
audit = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audit)


class CitationSymbolNames(unittest.TestCase):
    def test_audit_requires_at_least_one_citation_and_reports_missing_symbols(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source.rs"
            for text, expected_code, missing in (
                ("// no citations\n", 1, {}),
                ("// _nv111111rm and _nv222222rm\n", 1, {"_nv222222rm": [f"{source}:1"]}),
                ("// _nv111111rm\n", 0, {}),
            ):
                with self.subTest(text=text):
                    source.write_text(text)
                    stdout = io.StringIO()
                    with (
                        mock.patch.object(audit, "find_binary", return_value=root / "fake.o"),
                        mock.patch.object(audit, "sha256_file", return_value=audit.CANONICAL_580_SHA256),
                        mock.patch.object(audit, "load_defined_symbols", return_value={"_nv111111rm"}),
                        contextlib.redirect_stdout(stdout),
                    ):
                        code = audit.main(["--paths", str(source), "--json"])
                    report = json.loads(stdout.getvalue())
                    self.assertEqual(code, expected_code)
                    self.assertEqual(report["passed"], expected_code == 0)
                    self.assertEqual(report["missing"], missing)

    @unittest.skipUnless(shutil.which("cc") and shutil.which("nm"), "requires cc and nm")
    def test_clone_and_undefined_symbols_do_not_verify_a_citation(self):
        with tempfile.TemporaryDirectory() as tmp:
            obj = Path(tmp) / "symbols.o"
            source = """
                void defined(void) __asm__("_nv111111rm");
                void defined(void) {}
                void clone(void) __asm__("_nv222222rm.cold");
                void clone(void) {}
                extern void undefined(void) __asm__("_nv333333rm");
                void (*reference)(void) = undefined;
            """
            subprocess.run(["cc", "-x", "c", "-c", "-o", str(obj), "-"],
                           input=source, text=True, check=True, timeout=60)
            self.assertEqual(audit.load_defined_symbols(obj), {"_nv111111rm"})
