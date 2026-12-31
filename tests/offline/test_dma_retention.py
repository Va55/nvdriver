"""tools/dma_retention.py: load and unload order, ownership, and what is known about a retained PCI claim."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

TOOL = Path(__file__).resolve().parents[2] / "tools/dma_retention.py"
with mock.patch.object(sys, "path", [str(TOOL.parent), *sys.path]):
    import dma_retention

CORE = Path("/build/nvidia_rs.ko")
HELPER = dma_retention.NAME


class DmaRetentionTests(unittest.TestCase):
    @staticmethod
    def helper(folder, refcnt, holders=()):
        module = Path(folder) / HELPER
        (module / "holders").mkdir(parents=True)
        for name in holders:
            (module / "holders" / name).touch()
        if refcnt is not None:
            (module / "refcnt").write_text(f"{refcnt}\n")
        return module

    def check(self, module, users, state):
        self.assertEqual(dma_retention.state(module, users), state)
        shown = subprocess.run([sys.executable, "-I", str(TOOL), str(module), *users], check=True, capture_output=True, text=True)
        self.assertEqual(shown.stdout, f"{state}\n")

    def test_claim_is_a_reference_beyond_the_expected_users(self):
        core = ("nvidia_rs",)
        for refcnt, holders, users, state in (
                ("0", (), (), "free"), ("1", (), (), "retained"), ("1", core, core, "free"), ("2", core, core, "retained"),
                # A user that is not expected: before a restore no nvidia_rs may be there.
                ("1", core, (), "unknown"), ("2", core, (), "unknown"), ("2", ("nvidia_rs", "other"), core, "unknown"),
                # What the kernel does not say, or not in a usable way.
                (None, (), (), "unknown"), ("", (), (), "unknown"), ("many", (), (), "unknown"), ("0", core, core, "unknown")):
            with self.subTest(refcnt=refcnt, holders=holders, users=users), tempfile.TemporaryDirectory() as td:
                self.check(self.helper(td, refcnt, holders), users, state)
        with tempfile.TemporaryDirectory() as td:
            self.check(Path(td) / HELPER, (), "free")  # not loaded
            module = self.helper(td, "0")
            (module / "holders").rmdir()
            self.check(module, (), "unknown")

    def test_user_that_arrives_between_the_reads_does_not_hide_a_claim(self):
        read = Path.read_text
        for users in ((), ("nvidia_rs",)):
            with self.subTest(users=users), tempfile.TemporaryDirectory() as td:
                module = self.helper(td, "1")

                def arrive(path, *args, _module=module, **kwargs):
                    text = read(path, *args, **kwargs)
                    if not (_module / "holders/nvidia_rs").exists():
                        (_module / "holders/nvidia_rs").touch()
                        (_module / "refcnt").write_text("2\n")
                    return text

                with mock.patch.object(Path, "read_text", arrive):
                    self.assertEqual(dma_retention.state(module, users), "unknown")

    def test_only_what_this_run_put_in_is_owned_and_unloaded(self):
        with tempfile.TemporaryDirectory() as td:
            sysfs = Path(td)
            for there, fails, loads, owned in (
                    (False, None, [HELPER, "nvidia_rs"], [HELPER, "nvidia_rs"]),
                    (False, HELPER, [HELPER], []),
                    (False, "nvidia_rs", [HELPER, "nvidia_rs"], [HELPER]),
                    (True, None, ["nvidia_rs"], ["nvidia_rs"])):
                if there:
                    (sysfs / "module" / HELPER).mkdir(parents=True)
                with self.subTest(there=there, fails=fails):
                    calls, mine = [], []

                    def insmod(ko, *, _calls=calls, _fails=fails):
                        self.assertEqual(ko.parent, CORE.parent)
                        _calls.append(ko.stem)
                        if ko.stem == _fails:
                            raise OSError("File exists")

                    if fails:
                        self.assertRaises(OSError, dma_retention.load, CORE, insmod, mine, sysfs)
                    else:
                        dma_retention.load(CORE, insmod, mine, sysfs)
                    self.assertEqual((calls, mine), (loads, owned))
                    for stays in ("", *owned):
                        left, tried = list(owned), []
                        done = dma_retention.unload(left, lambda name, _t=tried, _s=stays: _t.append(name) or name != _s)
                        self.assertEqual(done, not stays)
                        self.assertEqual(left, owned[:owned.index(stays) + 1] if stays else [])
                        self.assertEqual(tried, owned[::-1][:len(owned) - len(left) + bool(stays)])


if __name__ == "__main__":
    unittest.main()
