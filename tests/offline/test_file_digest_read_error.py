"""Verify that a read failure cannot yield a digest of a partial file."""

import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

from tools._file_digest import file_sha256


class FileDigestReadErrorTests(unittest.TestCase):
    def test_read_error_after_partial_data_is_propagated(self):
        error = OSError("synthetic read failure")
        opened = MagicMock()
        stream = opened.__enter__.return_value
        stream.read.side_effect = [b"partial data", error]

        with patch.object(Path, "open", return_value=opened) as open_file:
            with self.assertRaises(OSError) as raised:
                file_sha256(Path("mock.bin"))

        self.assertIs(raised.exception, error)
        open_file.assert_called_once_with("rb")
        self.assertEqual(stream.read.call_count, 2)
        opened.__exit__.assert_called_once()
