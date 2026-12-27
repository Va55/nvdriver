import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]


class HardwareTableCheckTests(unittest.TestCase):
    def test_optimized_python_checks_fixtures_and_output(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tool = root / "tools/generate_hardware.py"
            tool.parent.mkdir()
            shutil.copyfile(ROOT / "tools/generate_hardware.py", tool)
            fixtures = root / "abi/hardware"
            shutil.copytree(ROOT / "abi/hardware", fixtures)
            table = root / "src/nvidia/src/hardware/generated.rs"
            table.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / table.relative_to(root), table)

            command = [sys.executable, "-O", str(tool), "--check"]
            subprocess.run(command, check=True, capture_output=True, timeout=30)
            for file in (table, fixtures / "chip-tuples.json"):
                with self.subTest(file=file.name):
                    original = file.read_bytes()
                    file.write_bytes(original + b"\n")
                    result = subprocess.run(command, capture_output=True, text=True, check=False, timeout=30)
                    file.write_bytes(original)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(file.name, result.stderr)


if __name__ == "__main__":
    unittest.main()
