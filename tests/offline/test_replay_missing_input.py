from contextlib import contextmanager, redirect_stderr
from io import StringIO
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/ioctl_capture/replay_diff.py"


class ReplayMissingInputTests(unittest.TestCase):
    def test_read_error_after_valid_record_preserves_report(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        open_capture = main.__globals__["open_capture"]
        with TemporaryDirectory() as tmp:
            golden, candidate, report = (Path(tmp) / name for name in ("golden", "candidate", "report"))
            golden.write_text('{"workloads":{"sample":[]}}', encoding="utf-8")
            candidate.write_bytes(b"{}\n")
            report.write_bytes(b"previous")

            def failing_lines(stream):
                yield next(stream)
                raise OSError("synthetic read failure")

            @contextmanager
            def open_with_read_failure(path, mode="r"):
                with open_capture(path, mode) as stream:
                    yield failing_lines(stream) if Path(path) == candidate else stream

            for args in (["diff", str(golden), "sample", str(candidate)],
                         ["score", str(golden), f"sample:{candidate}"]):
                with (self.subTest(mode=args[0]),
                      patch.dict(main.__globals__, open_capture=open_with_read_failure,
                                 load_field_masks=lambda _: {}),
                      patch.dict(main.__globals__, step_of=lambda *_a, **_kw: {}),
                      patch.object(Path, "write_text") as write,
                      redirect_stderr(StringIO()) as errors):
                    self.assertEqual(main([*args, "--json-report", str(report)]), 2)
                    self.assertEqual(errors.getvalue(), f"error: cannot read capture {candidate}: synthetic read failure\n")
                    write.assert_not_called()
                    self.assertEqual(report.read_bytes(), b"previous")

    def test_invalid_utf8_reports_actual_line_and_preserves_report(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        with TemporaryDirectory() as tmp:
            golden, candidate, report = (Path(tmp) / name for name in ("golden", "candidate", "report"))
            golden.write_text('{"workloads":{"sample":[]}}', encoding="utf-8")
            candidate.write_bytes('{"note":"é"}\r\n{}\r\n\r\n'.encode("utf-8") + b'{"note":"\xff"}')
            report.write_bytes(b"previous")
            for args in (["diff", str(golden), "sample", str(candidate)],
                         ["score", str(golden), f"sample:{candidate}"]):
                with (self.subTest(mode=args[0]),
                      patch.dict(main.__globals__, load_field_masks=lambda _: {}, step_of=lambda *_a, **_kw: {}),
                      patch.object(Path, "write_text") as write,
                      redirect_stderr(StringIO()) as errors):
                    self.assertEqual(main([*args, "--json-report", str(report)]), 2)
                    self.assertEqual(errors.getvalue(), f"error: {candidate}:4: invalid UTF-8: invalid start byte\n")
                    write.assert_not_called()
                    self.assertEqual(report.read_bytes(), b"previous")

    def test_truncated_record_reports_capture_path_and_physical_line(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        with TemporaryDirectory() as tmp:
            golden, candidate, report = (Path(tmp) / name for name in ("golden", "candidate", "report"))
            golden.write_text('{"workloads":{"sample":[]}}', encoding="utf-8")
            candidate.write_text('{}\n\n{"response":', encoding="utf-8")
            for args in (["diff", str(golden), "sample", str(candidate)],
                         ["score", str(golden), f"sample:{candidate}"]):
                with (self.subTest(mode=args[0]),
                      patch.dict(main.__globals__, load_field_masks=lambda _: {}, step_of=lambda *_a, **_kw: {}),
                      redirect_stderr(StringIO()) as errors):
                    self.assertEqual(main([*args, "--json-report", str(report)]), 2)
                    self.assertEqual(errors.getvalue(), f"error: {candidate}:3: invalid JSON: Expecting value\n")
                    self.assertFalse(report.exists())

    def test_missing_capture_does_not_create_report(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        with TemporaryDirectory() as tmp:
            golden, candidate, report = (Path(tmp) / name for name in ("golden", "candidate", "new/report"))
            for missing in (golden, candidate):
                golden.write_text('{"workloads":{"sample":[]}}', encoding="utf-8")
                candidate.write_bytes(b"")
                missing.unlink()
                for args in (["diff", str(golden), "sample", str(candidate)],
                             ["score", str(golden), f"sample:{candidate}"]):
                    with (self.subTest(mode=args[0], missing=missing.name),
                          patch.dict(main.__globals__, load_field_masks=lambda _: {}),
                          redirect_stderr(StringIO()) as errors):
                        self.assertEqual(main([*args, "--json-report", str(report)]), 2)
                        self.assertIn(f"cannot open capture {missing}:", errors.getvalue())
                        self.assertFalse(report.parent.exists())

    def test_internal_oserror_is_not_handled_as_capture_open_failure(self):
        main = runpy.run_path(str(SCRIPT))["main"]
        with TemporaryDirectory() as tmp:
            golden, candidate = (Path(tmp) / name for name in ("golden", "candidate"))
            golden.write_text('{"workloads":{"sample":[]}}', encoding="utf-8")
            candidate.write_text("{}\n", encoding="utf-8")
            failure = OSError("synthetic decoder failure")

            def decode(*args, **kwargs):
                raise failure

            with (patch.dict(main.__globals__, load_field_masks=lambda _: {}, step_of=decode),
                  self.assertRaises(OSError) as raised):
                main(["diff", str(golden), "sample", str(candidate)])
            self.assertIs(raised.exception, failure)
