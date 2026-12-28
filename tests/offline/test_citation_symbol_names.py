"""Exercise symbol membership using the same nm reader as the citation audit."""
import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[2] / "tools/verify_580_citations.py"
spec = importlib.util.spec_from_file_location("verify_580_citations", TOOL)
audit = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audit)


class CitationSymbolNames(unittest.TestCase):
    @unittest.skipUnless(shutil.which("cc") and shutil.which("nm"), "requires cc and nm")
    def test_clone_and_undefined_symbols_do_not_verify_a_citation(self):
        with tempfile.TemporaryDirectory() as tmp:
            obj = Path(tmp) / "symbols.o"
            source = """
                void _nv111111rm(void) {}
                void clone(void) __asm__("_nv222222rm.cold");
                void clone(void) {}
                extern void _nv333333rm(void);
                void (*reference)(void) = _nv333333rm;
            """
            subprocess.run(["cc", "-x", "c", "-c", "-o", str(obj), "-"],
                           input=source, text=True, check=True, timeout=60)
            self.assertEqual(audit.load_defined_symbols(obj), {"_nv111111rm"})
