import contextlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class ExtraFieldsTests(unittest.TestCase):
    def test_unparseable_rate_names_file_and_pair(self):
        load = main.__globals__["load"]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sweep.csv"
            path.write_text(
                "section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64,not-a-rate\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError) as raised:
                load(path)
            self.assertEqual(
                str(raised.exception),
                f"{path}: sweep row has invalid mreads_per_s 'not-a-rate' for pair (1024, 64)",
            )

    def test_explicitly_empty_rate_names_file_and_pair(self):
        load = main.__globals__["load"]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "sweep.csv"
            for field in ("", '""'):
                with self.subTest(field=field):
                    path.write_text(
                        f"section,span_bytes,stride_bytes,mreads_per_s\nsweep,1024,64,{field}\n",
                        encoding="utf-8",
                    )
                    with self.assertRaises(ValueError) as raised:
                        load(path)
                    self.assertEqual(
                        str(raised.exception),
                        f"{path}: sweep row has empty mreads_per_s for pair (1024, 64)",
                    )

    def test_missing_last_rate_after_multiline_record_names_file_and_pair(self):
        prefix = (
            "section,span_bytes,stride_bytes,note,mreads_per_s\n"
            'sweep,1024,64,"first\nsecond",12.5\n'
        )
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = (Path(tmp) / name for name in ("a.csv", "b.csv", "result.csv"))
            a.write_text(prefix + "sweep,2048,64,plain,13.5\n", encoding="utf-8")
            b.write_text(prefix + "sweep,2048,64,plain\n", encoding="utf-8")
            out.write_bytes(b"previous")
            with contextlib.redirect_stderr(io.StringIO()) as stderr:
                self.assertEqual(main([str(a), str(b), "--csv", str(out)]), 2)
            self.assertEqual(
                stderr.getvalue(),
                f"error: {b}: sweep row is missing mreads_per_s for pair (2048, 64)\n",
            )
            self.assertEqual(out.read_bytes(), b"previous")

    def test_extra_values_cannot_pass_as_a_matched_measurement(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = (Path(tmp) / name for name in ("a.csv", "b.csv", "result.csv"))
            header = "section,span_bytes,stride_bytes,mreads_per_s\n"
            a.write_text(header + "sweep,1024,64,1\n")
            b.write_text(header + "sweep,1024,64,1,25\n")
            with contextlib.redirect_stderr(io.StringIO()) as stderr:
                self.assertEqual(main([str(a), str(b), "--csv", str(out), "--expect-min-ratio", "1"]), 2)
            self.assertIn(f"{b}: sweep row has extra CSV fields for pair (1024, 64)", stderr.getvalue())
            self.assertFalse(out.exists())
