"""install.sh and uninstall.sh say that sudo is missing, before they build or change anything (#1981)."""
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class NeedsSudo(unittest.TestCase):
    def run_script(self, name, with_sudo):
        """Runs a copy of the script with a PATH that has only the tools of its first lines. `make`, `lsmod`
        and `sudo` only record that they were called and fail, so nothing is built, installed or removed."""
        with tempfile.TemporaryDirectory() as td:
            top = Path(td)
            shutil.copy(ROOT / name, top / name)
            if name == "install.sh":
                (top / "tools").mkdir()
                shutil.copy(ROOT / "tools/install_host_helpers.sh", top / "tools/install_host_helpers.sh")
            tools, log = top / "bin", top / "calls"
            tools.mkdir()
            for tool in ("bash", "cat", "dirname", "readlink", "uname", "tr"):
                (tools / tool).symlink_to(shutil.which(tool))
            for tool in ("make", "lsmod", "sudo")[: 3 if with_sudo else 2]:
                (tools / tool).write_text(f"#!{shutil.which('bash')}\necho {tool} >> '{log}'\nexit 1\n")
                (tools / tool).chmod(0o755)
            # "not a mount point": uninstall.sh asks this first on a host that has /dev/nvidia* nodes
            (tools / "mountpoint").write_text(f"#!{shutil.which('bash')}\nexit 32\n")
            (tools / "mountpoint").chmod(0o755)
            r = subprocess.run([str(tools / "bash"), str(top / name)], check=False, env={"PATH": str(tools), "HOME": td},
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60)
            return r, log.read_text().split() if log.exists() else []

    def test_missing_sudo_is_named_before_anything_runs(self):
        for name in ("install.sh", "uninstall.sh"):
            with self.subTest(script=name):
                r, calls = self.run_script(name, with_sudo=False)
                self.assertEqual(r.returncode, 2, r.stderr)
                self.assertIn(f"ERROR: {name} needs sudo", r.stderr)
                self.assertEqual(calls, [])

    def test_with_sudo_the_scripts_go_on(self):
        for name in ("install.sh", "uninstall.sh"):
            with self.subTest(script=name):
                r, calls = self.run_script(name, with_sudo=True)
                self.assertNotIn("needs sudo", r.stderr)
                self.assertTrue(calls, r.stderr)


if __name__ == "__main__":
    unittest.main()
