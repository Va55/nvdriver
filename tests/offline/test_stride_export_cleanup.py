import contextlib
import csv
import io
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[2] / "tools/compare_stride_sweeps.py"
main = runpy.run_path(str(SCRIPT))["main"]


class StrideExportTests(unittest.TestCase):
    def test_reverse_input_order_preserves_values_for_each_span(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = self.inputs(tmp)
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(main([str(a), str(b), "--csv", str(out)]), 0)
            with out.open(newline="") as stream:
                results = [
                    (int(row["span_bytes"]), int(row["stride_bytes"]),
                     float(row["a_mreads_per_s"]), float(row["b_mreads_per_s"]),
                     float(row["b_over_a"]))
                    for row in csv.DictReader(stream)
                ]
            self.assertEqual(results, [(1024, 64, 10, 30, 3), (2048, 64, 20, 10, 0.5)])

    def test_interrupted_publication_keeps_report_and_removes_temporary_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = self.inputs(tmp)
            out.write_bytes(b"previous report\n")
            with mock.patch("os.replace", side_effect=KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaises(KeyboardInterrupt):
                    main([str(a), str(b), "--csv", str(out)])
            self.assertEqual(out.read_bytes(), b"previous report\n")
            self.assertEqual(set(Path(tmp).iterdir()), {a, b, out})

    def test_replace_and_cleanup_failures_preserve_target_and_diagnosis(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b, out = self.inputs(tmp)
            out.write_bytes(b"previous report\n")
            staged = []

            def refuse_replace(source, destination):
                with Path(source).open(newline="") as stream:
                    staged.extend(csv.DictReader(stream))
                raise PermissionError("publish denied")

            with (mock.patch("os.replace", side_effect=refuse_replace),
                  mock.patch("os.unlink", side_effect=PermissionError("cleanup denied")),
                  contextlib.redirect_stdout(io.StringIO()),
                  contextlib.redirect_stderr(io.StringIO()) as stderr):
                result = main([str(a), str(b), "--csv", str(out)])
            self.assertEqual(result, 2)
            self.assertEqual(len(staged), 2)
            self.assertEqual(out.read_bytes(), b"previous report\n")
            self.assertIn("publish denied", stderr.getvalue())
            self.assertIn("cleanup denied", stderr.getvalue())

    @staticmethod
    def inputs(tmp):
        a, b, out = (Path(tmp) / name for name in ("a.csv", "b.csv", "out.csv"))
        header = "section,span_bytes,stride_bytes,mreads_per_s\n"
        a.write_text(header + "sweep,1024,64,10\nsweep,2048,64,20\n")
        b.write_text(header + "sweep,2048,64,10\nsweep,1024,64,30\n")
        return a, b, out
