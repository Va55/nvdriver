"""Check Secure Boot key selection against private fixture paths."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class SigningKeyTests(unittest.TestCase):
    def test_partial_key_override_cannot_select_an_unrequested_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "dkms").mkdir()
            (work / "tools").mkdir()
            shutil.copyfile(ROOT / "tools/sign_modules.sh", work / "tools/sign_modules.sh")
            for name in ("dkms/mok.key", "dkms/mok.pub", "requested", "module.ko"):
                (work / name).touch()
            signer = work / "sign-file"
            signer.write_text('#!/bin/sh\nprintf "%s\\n" "$2" "$3" > /work/selected\n')
            signer.chmod(0o755)
            (work / "bin").mkdir()
            mokutil = work / "bin/mokutil"
            mokutil.write_text("#!/bin/sh\nexit 0\n")
            mokutil.chmod(0o755)
            for variables, expected in (
                ((), ["/var/lib/dkms/mok.key", "/var/lib/dkms/mok.pub"]),
                (("MOK_KEY", "MOK_CERT"), ["/work/requested", "/work/requested"]),
                (("MOK_KEY",), None),
                (("MOK_CERT",), None),
            ):
                with self.subTest(variables=variables):
                    overrides = [arg for var in variables for arg in ("--setenv", var, "/work/requested")]
                    (work / "selected").unlink(missing_ok=True)
                    proc = subprocess.run(
                        ["bwrap", "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
                         "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                         "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                         "--dev", "/dev", "--bind", tmp, "/work",
                         "--ro-bind", str(work / "dkms"), "/var/lib/dkms",
                         "--clearenv", "--setenv", "PATH", "/work/bin:/usr/bin:/bin", *overrides,
                         "--setenv", "SIGN_FILE", "/work/sign-file",
                         "/bin/sh", "/work/tools/sign_modules.sh", "/work/module.ko"],
                        capture_output=True, text=True, check=False, timeout=5,
                    )
                    if expected is None:
                        self.assertNotEqual(proc.returncode, 0)
                        self.assertFalse((work / "selected").exists())
                        self.assertIn("MOK_KEY and MOK_CERT", proc.stderr)
                    else:
                        self.assertEqual(proc.returncode, 0, proc.stderr)
                        self.assertEqual((work / "selected").read_text().splitlines(), expected)


if __name__ == "__main__":
    unittest.main()
