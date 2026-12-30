"""Check Kbuild-style LLVM tool names used by the Rust module link."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class LlvmToolsTests(unittest.TestCase):
    def test_explicit_llvm_directory_and_version_suffix(self):
        names = ("ld.lld", "llvm-ar", "llvm-nm", "llvm-objcopy")
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            (tree / "tools").mkdir()
            shutil.copyfile(ROOT / "tools/timer-timeout-build-product.py",
                            tree / "tools/timer-timeout-build-product.py")
            makefile = tree / "Makefile"
            makefile.write_text(
                f"ROOT := {tree}\ninclude {ROOT}/utils.mk\n"
                ".PHONY: tools\ntools:\n\t@printf '%s\\n' \"$(LD)\" \"$(AR)\" \"$(NM)\" \"$(OBJCOPY)\"\n"
            )
            for mode in (str(tree) + "/", "-fixture"):
                with self.subTest(mode=mode):
                    tools = [tree / (name if mode.endswith("/") else name + mode) for name in names]
                    for tool in tools:
                        tool.symlink_to(shutil.which("true"))
                    env = dict(os.environ, PATH=f"{tree}:{os.environ['PATH']}")
                    for name in ("LD", "AR", "NM", "OBJCOPY"):
                        env.pop(name, None)
                    result = subprocess.run(["make", "-s", "-f", str(makefile), f"LLVM={mode}", "tools"],
                                            cwd=tree, env=env, capture_output=True, text=True, check=True, timeout=60)
                    resolved = [shutil.which(tool, path=env["PATH"]) for tool in result.stdout.splitlines()]
                    self.assertEqual(resolved, [str(tool) for tool in tools])


if __name__ == "__main__":
    unittest.main()
