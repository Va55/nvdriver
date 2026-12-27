"""AUTOLOAD=1 must say that a stale initramfs can still load stock nvidia first (#406)."""

import unittest
from pathlib import Path

INSTALL = Path(__file__).resolve().parents[2] / "install.sh"


class InitramfsNoteTests(unittest.TestCase):
    def test_autoload_notice_points_to_the_initramfs_step(self):
        source = INSTALL.read_text()
        start = source.index("note: stock nvidia is blacklisted and nvidia_rs loads at boot")
        branch = source[start:source.index("\n  else\n", start)]
        self.assertIn("rebuild it before rebooting", branch)
        self.assertIn("Step 5 in docs/INSTALL.md", branch)


if __name__ == "__main__":
    unittest.main()
