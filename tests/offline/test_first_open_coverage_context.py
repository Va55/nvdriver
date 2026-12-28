import sys
import unittest
import os
import subprocess
import tempfile
import io
import json
import hashlib
from contextlib import redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import first_open_coverage  # noqa: E402
from _gpu_bar1_engine_oracle_check import write_or_check_text  # noqa: E402
from unittest.mock import patch


class FirstOpenCoverageContextTests(unittest.TestCase):
    def test_nm_timeout_skips_check_and_removes_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            walk = root / "walk.json"
            walk.touch()
            snapshot = root / "private.o"
            snapshot.touch()
            output = io.StringIO()
            with patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                    patch.object(first_open_coverage, "LIVE", walk), \
                    patch.object(first_open_coverage, "stock_object_snapshot", return_value=(None, b"x", "digest")), \
                    patch.object(first_open_coverage, "read_input", return_value=b'{"children": []}'), \
                    patch.object(first_open_coverage, "walk", return_value=([], [])), \
                    patch.object(first_open_coverage, "connected", return_value={}), \
                    patch.object(first_open_coverage, "private_object_copy", return_value=snapshot), \
                    patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired(["nm"], 60)) as run, \
                    redirect_stdout(output):
                self.assertEqual(first_open_coverage.main(), 2)
            self.assertFalse(snapshot.exists())
        self.assertEqual(run.call_args.kwargs["timeout"], 60)
        self.assertIn("SKIP (coverage report not checked)", output.getvalue())
        self.assertIn("timed out", output.getvalue())

    def test_automatic_wrong_candidate_hashing_is_chunk_bounded(self) -> None:
        import tracemalloc
        from _file_digest import pinned_object_snapshot
        with tempfile.TemporaryDirectory() as directory:
            oversized = Path(directory) / "oversized.o"
            with oversized.open("wb") as stream:
                stream.truncate(64 * 1024 * 1024)
            tracemalloc.start()
            try:
                with self.assertRaises(FileNotFoundError):
                    pinned_object_snapshot([oversized], "0" * 64, {})
                _current, peak = tracemalloc.get_traced_memory()
            finally:
                tracemalloc.stop()
            self.assertLess(peak, 8 * 1024 * 1024,
                            "unverified candidate was retained in memory")

    def test_explicit_fifo_is_rejected_without_blocking_and_reports_selection(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            fifo = Path(directory) / "selected.pipe"
            os.mkfifo(fifo)
            code = (
                "from pathlib import Path; from _file_digest import pinned_object_snapshot; "
                f"fifo=Path({str(fifo)!r}); "
                "pinned_object_snapshot([], '0' * 64, {'NV_RS_RM_OBJECT': str(fifo)})")
            result = subprocess.run(
                [sys.executable, "-c", code],
                env=dict(os.environ, PYTHONPATH=str(ROOT / "tools") + os.pathsep +
                         os.environ.get("PYTHONPATH", "")),
                capture_output=True, text=True, check=False, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("explicit NV_RS_RM_OBJECT object is unreadable", result.stderr)
            self.assertIn("not a regular file", result.stderr)

    def test_oracle_coverage_disassembles_private_verified_snapshot(self) -> None:
        import oracle_coverage
        import rmapi_binary_emulator as rbe
        original = rbe.ORIGINAL
        raw = rbe.ORIGINAL_BYTES
        with tempfile.TemporaryDirectory() as directory:
            rbe.ORIGINAL = Path(directory) / "replaced.o"
            rbe.ORIGINAL_BYTES = b"verified"
            observed = {}

            def capture(path, _symbols):
                observed["path"] = Path(path)
                observed["bytes"] = Path(path).read_bytes()
                return {}

            class FakeEmulator:
                functions = []
                def __init__(self): pass
                def enable_coverage(self): pass
                def call(self): pass
                def reset(self): pass
                def executed_addresses(self): return set()

            old_runpy = oracle_coverage.runpy.run_path
            old_disassemble = oracle_coverage.disassemble_binary
            old_emulator = rbe.Emulator
            try:
                def run_oracle(*_args, **_kwargs):
                    instance = rbe.Emulator()
                    instance.call()
                oracle_coverage.runpy.run_path = run_oracle
                oracle_coverage.disassemble_binary = capture
                rbe.Emulator = FakeEmulator
                report = oracle_coverage.profile_oracle_script(Path("unused.py"))
                self.assertEqual(report.get("functions_profiled"), 0)
                self.assertEqual(observed["bytes"], b"verified")
                self.assertNotEqual(observed["path"], rbe.ORIGINAL)
            finally:
                oracle_coverage.runpy.run_path = old_runpy
                oracle_coverage.disassemble_binary = old_disassemble
                rbe.Emulator = old_emulator
                rbe.ORIGINAL, rbe.ORIGINAL_BYTES = original, raw

    def test_oracle_coverage_staging_failure_is_structured(self) -> None:
        import _file_digest
        import oracle_coverage
        import rmapi_binary_emulator as rbe
        raw = rbe.ORIGINAL_BYTES
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "coverage.json"
            previous = '{"functions": ["last good coverage"]}\n'
            output.write_text(previous)
            absent = Path(directory) / "new" / "coverage.json"
            observed = {}

            class FakeEmulator:
                functions = []

                def __init__(self): pass
                def enable_coverage(self): pass
                def call(self): pass
                def reset(self): pass
                def executed_addresses(self): return set()

            def refuse(_data):
                raise OSError(28, "No space left on device")

            def must_not_disassemble(*_args, **_kwargs):
                observed["disassembled"] = True
                return {}

            old_runpy = oracle_coverage.runpy.run_path
            old_disassemble = oracle_coverage.disassemble_binary
            old_emulator = rbe.Emulator
            old_copy = _file_digest.private_object_copy
            try:
                def run_oracle(*_args, **_kwargs):
                    instance = rbe.Emulator()
                    instance.call()

                oracle_coverage.runpy.run_path = run_oracle
                oracle_coverage.disassemble_binary = must_not_disassemble
                rbe.Emulator = FakeEmulator
                rbe.ORIGINAL_BYTES = b"verified"
                _file_digest.private_object_copy = refuse
                stdout = io.StringIO()
                with redirect_stdout(stdout):
                    rc = oracle_coverage.main(["unused.py", "-o", str(output)])
                report = json.loads(stdout.getvalue())
                with redirect_stdout(io.StringIO()):
                    absent_rc = oracle_coverage.main(["unused.py", "-o", str(absent)])
            finally:
                oracle_coverage.runpy.run_path = old_runpy
                oracle_coverage.disassemble_binary = old_disassemble
                rbe.Emulator = old_emulator
                rbe.ORIGINAL_BYTES = raw
                _file_digest.private_object_copy = old_copy
            self.assertEqual(rc, 1)
            self.assertTrue(report["error"].startswith("objdump input unavailable: "))
            self.assertNotIn("disassembled", observed)
            # The diagnostic goes to standard output only: an earlier report stays as it was.
            self.assertEqual(output.read_text(), previous)
            self.assertEqual(absent_rc, 1)
            self.assertFalse(absent.exists())

    def test_automatic_candidates_report_digest_rejections_and_fall_through(self) -> None:
        from _file_digest import pinned_object_snapshot
        with tempfile.TemporaryDirectory() as directory:
            wrong = Path(directory) / "wrong.o"
            good = Path(directory) / "good.o"
            wrong.write_bytes(b"wrong")
            good.write_bytes(b"pinned")
            path, snapshot, digest = pinned_object_snapshot(
                [wrong, good], hashlib.sha256(b"pinned").hexdigest(), {})
            self.assertEqual((path, snapshot, digest),
                             (good, b"pinned", hashlib.sha256(b"pinned").hexdigest()))
            with self.assertRaisesRegex(FileNotFoundError, "wrong.o: SHA-256 mismatch"):
                pinned_object_snapshot([wrong], "0" * 64, {})

    def test_private_object_copy_removes_file_when_materialization_fails(self) -> None:
        import _file_digest
        with tempfile.TemporaryDirectory() as directory:
            private_path = Path(directory) / "nv-rs-object-injected.o_binary"
            private_path.write_bytes(b"partial")

            class FailingStream:
                name = str(private_path)

                def write(self, _data):
                    raise OSError("injected write failure")

                def close(self):
                    pass

            with patch.object(_file_digest.tempfile, "NamedTemporaryFile",
                              return_value=FailingStream()):
                with self.assertRaisesRegex(OSError, "injected write failure"):
                    _file_digest.private_object_copy(b"snapshot")
            self.assertFalse(private_path.exists(),
                             "failed materialization must remove its private copy")

    def test_malformed_json_input_is_a_named_coverage_skip(self) -> None:
        old_argv = sys.argv
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            live = root / "walk.txt"
            live.write_text("callback walk\n")
            spine = root / "spine.json"
            spine.write_text("{bad")
            try:
                with patch.object(first_open_coverage, "ROOT", root), \
                     patch.object(first_open_coverage, "LIVE", live), \
                     patch.object(first_open_coverage, "SPINE_PATH", spine), \
                     patch.object(first_open_coverage, "stock_object_snapshot",
                                  return_value=(Path("stock"), b"stock", "digest")), \
                     patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                     redirect_stdout(io.StringIO()) as output:
                    result = first_open_coverage.main()
                self.assertEqual(result, 2)
                self.assertIn("SKIP (coverage report not checked)", output.getvalue())
                self.assertIn("first-open spine malformed JSON", output.getvalue())
            finally:
                sys.argv = old_argv

    def test_schema_invalid_json_input_is_a_named_coverage_skip(self) -> None:
        defaults = {
            "spine.json": '{"children": []}',
            "reports/gv100-engine-callback-survey.json": '{"callbacks": []}',
            "reports/gv100-engine-call-trees.json": '{"classes": {}}',
            "reports/original-trace-b3-segment-map.json": '{"segments": []}',
        }
        cases = (
            ("spine.json", "{}", "first-open spine schema"),
            ("reports/gv100-engine-callback-survey.json", '{"callbacks": {}}',
             "callback survey schema"),
            ("reports/gv100-engine-call-trees.json", '{"classes": []}', "call trees schema"),
            ("reports/original-trace-b3-segment-map.json", '{"segments": [{}]}',
             "segment map schema"),
        )
        for name, content, message in cases:
            with self.subTest(name=name):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    live = root / "walk.txt"
                    live.write_text("")
                    for relative, default in defaults.items():
                        path = root / relative
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_text(default)
                    (root / name).write_text(content)
                    old_argv = sys.argv
                    try:
                        with patch.object(first_open_coverage, "ROOT", root), \
                             patch.object(first_open_coverage, "LIVE", live), \
                             patch.object(first_open_coverage, "SPINE_PATH",
                                          root / "spine.json"), \
                             patch.object(first_open_coverage, "stock_object_snapshot",
                                          return_value=(Path("stock"), b"stock", "digest")), \
                             patch.object(first_open_coverage, "connected", return_value={}), \
                             patch.object(first_open_coverage, "sizes", return_value={}), \
                             patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                             redirect_stdout(io.StringIO()) as output:
                            result = first_open_coverage.main()
                    finally:
                        sys.argv = old_argv
                    self.assertEqual(result, 2)
                    self.assertIn("SKIP (coverage report not checked)", output.getvalue())
                    self.assertIn(message, output.getvalue())

    def test_schema_field_types_and_stage_members_are_named_coverage_skips(self) -> None:
        named = [{"class_id": 1, "name": "KernelGraphics"},
                 {"class_id": 2, "name": "KernelNvlink"}]
        defaults = {
            "spine.json": json.dumps({"children": named}),
            "reports/gv100-engine-callback-survey.json": '{"callbacks": []}',
            "reports/gv100-engine-call-trees.json": '{"classes": {}}',
            "reports/original-trace-b3-segment-map.json": '{"segments": []}',
        }
        cases = (
            ("spine.json", json.dumps({"children": [
                {"class_id": "1", "name": "KernelGraphics"}] + named[1:]})),
            ("spine.json", json.dumps({"children": [
                {"class_id": True, "name": "KernelGraphics"}] + named[1:]})),
            ("spine.json", json.dumps({"children": [
                {"class_id": 1, "name": []}] + named[1:]})),
            ("reports/gv100-engine-callback-survey.json",
             '{"callbacks": [{"class": [], "slot": "Load"}]}'),
            ("reports/gv100-engine-callback-survey.json",
             '{"callbacks": [{"class": "X", "slot": true}]}'),
            ("reports/gv100-engine-call-trees.json",
             '{"classes": {"X": {"stages": []}}}'),
            ("reports/gv100-engine-call-trees.json",
             '{"classes": {"X": {"stages": {"Load": "tree"}}}}'),
            ("reports/original-trace-b3-segment-map.json", '{"segments": [{"id": "1"}]}'),
        )
        for name, content in cases:
            with self.subTest(name=name, content=content):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    live = root / "walk.txt"
                    live.write_text("")
                    for relative, default in defaults.items():
                        path = root / relative
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_text(default)
                    (root / name).write_text(content)
                    old_argv = sys.argv
                    try:
                        with patch.object(first_open_coverage, "ROOT", root), \
                             patch.object(first_open_coverage, "LIVE", live), \
                             patch.object(first_open_coverage, "SPINE_PATH",
                                          root / "spine.json"), \
                             patch.object(first_open_coverage, "COMPUTE_PATH",
                                          ("KernelGraphics",)), \
                             patch.object(first_open_coverage, "stock_object_snapshot",
                                          return_value=(Path("stock"), b"stock", "digest")), \
                             patch.object(first_open_coverage, "connected", return_value={}), \
                             patch.object(first_open_coverage, "sizes", return_value={}), \
                             patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                             redirect_stdout(io.StringIO()) as output:
                            result = first_open_coverage.main()
                    finally:
                        sys.argv = old_argv
                    self.assertEqual(result, 2)
                    self.assertIn("SKIP (coverage report not checked)", output.getvalue())
                    self.assertIn("schema", output.getvalue())

    def test_transcript_confidence_without_a_string_is_a_named_coverage_skip(self) -> None:
        cases = (('{"segments": [{"id": 7}]}',
                  "segment map segment 7 has no string confidence"),
                 ('{"segments": []}', "segment map has no segment 7"))
        for segment_map, message in cases:
            with self.subTest(segment_map=segment_map):
                old_argv = sys.argv
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    live = root / "target/gpu-stage/original-engine-live.txt"
                    live.parent.mkdir(parents=True)
                    live.write_text("fixture walk\n")
                    reports = root / "reports"
                    reports.mkdir()
                    (reports / "gv100-engine-callback-survey.json").write_text(
                        '{"callbacks": []}')
                    (reports / "gv100-engine-call-trees.json").write_text('{"classes": {}}')
                    (reports / "original-trace-b3-segment-map.json").write_text(segment_map)
                    spine = root / "spine.json"
                    spine.write_text(json.dumps({"children": [
                        {"name": "KernelGraphics", "class_id": 1},
                        {"name": "KernelNvlink", "class_id": 2}]}))
                    try:
                        with patch.object(first_open_coverage, "ROOT", root), \
                             patch.object(first_open_coverage, "LIVE", live), \
                             patch.object(first_open_coverage, "SPINE_PATH", spine), \
                             patch.object(first_open_coverage, "TRANSCRIPT",
                                          {("KernelGraphics", "ConstructEngine"):
                                           (1, 2, (7,))}), \
                             patch.object(first_open_coverage, "COMPUTE_PATH",
                                          ("KernelGraphics",)), \
                             patch.object(first_open_coverage, "stock_object_snapshot",
                                          return_value=(Path("stock"), b"stock", "digest")), \
                             patch.object(first_open_coverage, "walk",
                                          return_value=([], {1: {"ConstructEngine": 42}})), \
                             patch.object(first_open_coverage, "connected", return_value={}), \
                             patch.object(first_open_coverage, "sizes", return_value={}), \
                             patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                             redirect_stdout(io.StringIO()) as output:
                            result = first_open_coverage.main()
                    finally:
                        sys.argv = old_argv
                    self.assertEqual(result, 2)
                    self.assertIn("SKIP (coverage report not checked)", output.getvalue())
                    self.assertIn(message, output.getvalue())

    def test_malformed_callback_walk_is_a_named_coverage_skip(self) -> None:
        cases = (
            (b"callback 1 Name\n", "callback walk line 1 malformed"),
            (b"class zz 1\n", "callback walk line 1 malformed"),
            (b"class 1 1 Slot=2\n", "callback walk line 1 malformed"),
            (b"\xff\xfe\n", "callback walk is not UTF-8 text"),
        )
        for content, message in cases:
            with self.subTest(content=content):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    live = root / "walk.txt"
                    live.write_bytes(content)
                    spine = root / "spine.json"
                    spine.write_text('{"children": []}')
                    old_argv = sys.argv
                    try:
                        with patch.object(first_open_coverage, "ROOT", root), \
                             patch.object(first_open_coverage, "LIVE", live), \
                             patch.object(first_open_coverage, "SPINE_PATH", spine), \
                             patch.object(first_open_coverage, "stock_object_snapshot",
                                          return_value=(Path("stock"), b"stock", "digest")), \
                             patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                             redirect_stdout(io.StringIO()) as output:
                            result = first_open_coverage.main()
                    finally:
                        sys.argv = old_argv
                    self.assertEqual(result, 2)
                    self.assertIn("SKIP (coverage report not checked)", output.getvalue())
                    self.assertIn(message, output.getvalue())

    def test_incomplete_jobs_uses_the_shared_incomplete_rule(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            live = root / "target/gpu-stage/original-engine-live.txt"
            live.parent.mkdir(parents=True)
            live.write_text("fixture walk\n")
            reports = root / "reports"
            reports.mkdir()
            (reports / "gv100-engine-callback-survey.json").write_text(json.dumps({
                "callbacks": [
                    {"class": "KernelGraphics", "slot": "ConstructEngine",
                     "completed": True, "incomplete": False,
                     "worker_result_state": "returned",
                     "earlier_callbacks_context": None,
                     "context_state": "not_returned"},
                    {"class": "KernelGraphics", "slot": "Load",
                     "completed": True, "incomplete": False,
                     "worker_result_state": "returned",
                     "earlier_callbacks_context": []}]}))
            (reports / "gv100-engine-call-trees.json").write_text('{"classes": {}}')
            (reports / "original-trace-b3-segment-map.json").write_text('{"segments": []}')
            spine = root / "spine.json"
            spine.write_text(json.dumps({"children": [
                {"name": "KernelGraphics", "class_id": 1},
                {"name": "KernelNvlink", "class_id": 2}]}))
            with patch.object(first_open_coverage, "ROOT", root), \
                 patch.object(first_open_coverage, "LIVE", live), \
                 patch.object(first_open_coverage, "SPINE_PATH", spine), \
                 patch.object(first_open_coverage, "stock_object_snapshot",
                              return_value=(Path("stock"), b"stock", "digest")), \
                 patch.object(first_open_coverage, "COMPUTE_PATH", ("KernelGraphics",)), \
                 patch.object(first_open_coverage, "connected", return_value={}), \
                 patch.object(first_open_coverage, "sizes", return_value={}):
                report = first_open_coverage.build()
            self.assertEqual(report["survey_worker_results"]["incomplete_jobs"],
                             [{"class": "KernelGraphics", "slot": "ConstructEngine",
                               "worker_result_state": "returned", "stopped": None,
                               "context_state": "not_returned",
                               "transcript_identity_verified": None}])

    def test_private_object_staging_failure_is_a_named_coverage_skip(self) -> None:
        old_argv = sys.argv
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            live = root / "walk.txt"
            live.write_text("")
            spine = root / "spine.json"
            spine.write_text('{"children": []}')
            try:
                with patch.object(first_open_coverage, "ROOT", root), \
                     patch.object(first_open_coverage, "LIVE", live), \
                     patch.object(first_open_coverage, "SPINE_PATH", spine), \
                     patch.object(first_open_coverage, "stock_object_snapshot",
                                  return_value=(Path("stock"), b"stock", "digest")), \
                     patch.object(first_open_coverage, "connected", return_value={}), \
                     patch.object(first_open_coverage, "private_object_copy",
                                  side_effect=OSError("injected staging failure")), \
                     patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                     redirect_stdout(io.StringIO()) as output:
                    result = first_open_coverage.main()
            finally:
                sys.argv = old_argv
            self.assertEqual(result, 2)
            self.assertIn("SKIP (coverage report not checked)", output.getvalue())
            self.assertIn("nm input unavailable: injected staging failure", output.getvalue())

    def test_coverage_invariant_is_non_elidable_under_optimized_python(self) -> None:
        environment = dict(os.environ)
        environment["PYTHONPATH"] = str(ROOT / "tools")
        result = subprocess.run(
            [sys.executable, "-O", "-c",
             "from _gpu_bar1_engine_oracle_check import require; "
             "require(False, 'required coverage invariant')"],
            cwd=ROOT, env=environment, capture_output=True, text=True, check=False, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required coverage invariant", result.stderr)

    def test_check_rejects_wrong_stock_object_identity(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            wrong_object = Path(directory) / "nv-kernel.o_binary"
            wrong_object.write_bytes(b"not the pinned stock object")
            environment = dict(os.environ)
            environment["NV_KERNEL_O_BINARY"] = str(wrong_object)
            environment.pop("NV_RS_RM_OBJECT", None)
            result = subprocess.run(
                [sys.executable, str(ROOT / "tools/first_open_coverage.py"), "--check"],
                cwd=ROOT, env=environment, capture_output=True, text=True, check=False, timeout=30)
        self.assertEqual(result.returncode, 1)
        self.assertIn("SHA-256 mismatch", result.stderr)

    def test_primary_object_override_cannot_be_masked_by_secondary_override(self) -> None:
        from _file_digest import PINNED_RM_OBJECT_SHA256, file_sha256, stock_object_candidates
        candidates = list(stock_object_candidates())
        candidates.extend(Path(os.environ[key]).expanduser() for key in
                          ("NV_KERNEL_O_BINARY", "NV_RS_RM_OBJECT") if os.environ.get(key))
        valid_object = next((path for path in candidates
                             if path.is_file() and
                             file_sha256(path) == PINNED_RM_OBJECT_SHA256), None)
        if valid_object is None:
            self.skipTest("pinned stock object unavailable")
        with tempfile.TemporaryDirectory() as directory:
            wrong_object = Path(directory) / "wrong.o_binary"
            wrong_object.write_bytes(b"not the pinned stock object")
            environment = dict(os.environ)
            environment["NV_KERNEL_O_BINARY"] = str(wrong_object)
            environment["NV_RS_RM_OBJECT"] = str(valid_object)
            result = subprocess.run(
                [sys.executable, str(ROOT / "tools/first_open_coverage.py"), "--check"],
                cwd=ROOT, env=environment, capture_output=True, text=True, check=False, timeout=30)
        self.assertEqual(result.returncode, 1)
        self.assertIn(PINNED_RM_OBJECT_SHA256, result.stderr)
        self.assertIn("SHA-256 mismatch for explicit NV_KERNEL_O_BINARY", result.stderr)

    def test_check_skip_says_report_was_not_checked_when_stock_object_missing(self) -> None:
        old_argv = sys.argv
        try:
            with patch.object(first_open_coverage, "stock_object_snapshot",
                              side_effect=first_open_coverage.MissingCoverageInput(
                                  "isolated missing candidates")), \
                    patch.object(sys, "argv", ["first_open_coverage.py", "--check"]):
                with redirect_stdout(io.StringIO()) as output:
                    result = first_open_coverage.main()
            self.assertEqual(result, 2)
            self.assertIn("SKIP (coverage report not checked)", output.getvalue())
            self.assertIn("isolated missing candidates", output.getvalue())
        finally:
            sys.argv = old_argv

    def test_missing_git_ignored_walk_has_generation_instructions(self) -> None:
        original = first_open_coverage.LIVE
        old_argv = sys.argv
        try:
            with tempfile.TemporaryDirectory() as directory:
                first_open_coverage.LIVE = Path(directory) / "target/missing-walk.txt"
                with patch.object(first_open_coverage, "stock_object_snapshot",
                                  return_value=(Path("stock"), b"", "digest")), \
                     patch.object(sys, "argv", ["first_open_coverage.py", "--check"]):
                    with redirect_stdout(io.StringIO()) as output:
                        result = first_open_coverage.main()
            self.assertEqual(result, 2)
            self.assertIn("SKIP (coverage report not checked)", output.getvalue())
            self.assertIn("generate it with", output.getvalue())
        finally:
            first_open_coverage.LIVE = original
            sys.argv = old_argv

    def test_coverage_entry_reports_read_failure_without_traceback(self) -> None:
        old_argv = sys.argv
        with tempfile.TemporaryDirectory() as directory:
            live = Path(directory) / "walk.txt"
            live.write_text("present before guarded read")
            real_read = Path.read_bytes
            def fail_walk_read(path):
                if path == live:
                    raise OSError("injected read failure")
                return real_read(path)
            try:
                with patch.object(first_open_coverage, "LIVE", live), \
                     patch.object(first_open_coverage, "stock_object_snapshot",
                                  return_value=(Path("stock"), b"", "digest")), \
                     patch.object(Path, "read_bytes", fail_walk_read), \
                     patch.object(sys, "argv", ["first_open_coverage.py", "--check"]), \
                     redirect_stdout(io.StringIO()) as output:
                    result = first_open_coverage.main()
                self.assertEqual(result, 2)
                self.assertIn("callback walk unreadable: injected read failure", output.getvalue())
            finally:
                sys.argv = old_argv

    def test_stopped_row_discloses_earlier_callback_context(self) -> None:
        report = {
            "counts_by_pass": {name: {"rows": 0, "instances": 0, "connected": 0,
                                       "verified-blocked": 0, "part": 0, "none": 0}
                                for name in ("PreInit", "Init", "PreLoad", "Load", "PostLoad")},
            "total": {"rows": 0, "instances": 0, "connected": 0,
                      "verified-blocked": 0, "part": 0, "none": 0},
            "verified_blocked": [],
            "ranking": [{"rank": 1, "class": "KernelGraphics", "slot": "PostLoad",
                         "part": None, "body": "_nv000000rm", "body_bytes": 1,
                         "call_tree": None, "verified_after_in_walk": 0,
                         "blocks_count": 0, "survey": {"completed": False,
                             "earlier_callbacks_context": [{"slot": "InitLocked"}],
                             "stopped": "target callback was not dispatched"},
                         "transcript": None}],
        }
        rendered = first_open_coverage.markdown(report)
        self.assertIn("stops after earlier same-class callbacks as context", rendered)

    def test_missing_worker_state_with_missing_context_is_incomplete(self) -> None:
        self.assertTrue(first_open_coverage.survey_row_incomplete({"completed": False}))
        self.assertFalse(first_open_coverage.survey_row_incomplete(
            {"completed": False, "earlier_callbacks_context": [],
             "worker_result_state": "returned"}))

    def test_explicit_false_with_missing_context_is_consistently_incomplete(self) -> None:
        for completed in (False, True):
            with self.subTest(completed=completed):
                observed = {"completed": completed, "incomplete": False,
                            "worker_result_state": "returned",
                            "earlier_callbacks_context": None,
                            "stopped": "worker context was omitted"}
                projected = first_open_coverage.survey_incomplete_projection(observed)
                self.assertTrue(projected["incomplete"])
                rendered = first_open_coverage.markdown(self.report_for(observed))
                self.assertEqual(projected["incomplete"],
                                 "incomplete (context unknown" in rendered)
                self.assertIn(
                    "incomplete (context unknown; earlier-callback context not returned)",
                    rendered)
                self.assertNotIn("stops without earlier same-class callbacks", rendered)

    def test_timeout_with_missing_context_is_rendered_incomplete(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "timeout",
                                  "context_state": "not_returned",
                                  "earlier_callbacks_context": None,
                                  "stopped": "no end within 240 s; worker record not returned"})
        rendered = first_open_coverage.markdown(report)
        self.assertIn("incomplete (timeout; earlier-callback context not returned)", rendered)
        self.assertNotIn("without earlier same-class callbacks", rendered)

    def test_completed_row_discloses_nonempty_context(self) -> None:
        report = self.report_for({"completed": True, "statuses": ["0"],
                                  "earlier_callbacks_context": [{"slot": "InitLocked"}]})
        self.assertIn("completes with earlier same-class callbacks as context, status 0",
                      first_open_coverage.markdown(report))

    def test_timeout_summary_lists_all_jobs_outside_the_ranking_too(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "timeout",
                                  "context_state": "not_returned",
                                  "earlier_callbacks_context": None})
        report["survey_worker_results"] = {
            "totals": {"requested": 146, "returned_identity_verified": 143,
                       "timed_out": 3, "harness_error": 0,
                       "missing_identity": 0, "incomplete": 3,
                       "timeout_seconds_per_job": 240},
            "completion_totals": {"completed": 105},
            "timeouts": [{"class": name, "slot": slot,
                          "worker_result_state": "timeout",
                          "context_state": "not_returned",
                          "transcript_identity_verified": False,
                          "stopped": "timeout"}
                         for name, slot in (("MemorySystem", "Load"),
                                            ("MemorySystem", "PostLoad"),
                                            ("OBJACR", "Load"))],
        }
        report["survey_worker_results"]["incomplete_jobs"] = (
            report["survey_worker_results"]["timeouts"] + [
                {"class": "KernelCE", "slot": "Load",
                 "worker_result_state": "missing_identity",
                 "context_state": "unknown", "transcript_identity_verified": False},
                {"class": "OBJBUS", "slot": "Load",
                 "worker_result_state": "harness_error",
                 "context_state": "not_returned", "transcript_identity_verified": False},
                {"class": "OBJMC", "slot": "Load",
                 "worker_result_state": "returned", "stopped": "one of two instances",
                 "context_state": "returned", "transcript_identity_verified": True},
            ])
        report["survey_worker_results"]["totals"]["timeout_cause"] = (
            "unknown; no partial worker diagnostics are returned")
        rendered = first_open_coverage.markdown(report)
        for label in ("MemorySystem | Load", "MemorySystem | PostLoad", "OBJACR | Load"):
            self.assertIn(label, rendered)
        self.assertIn("KernelCE | Load | missing_identity", rendered)
        self.assertIn("OBJBUS | Load | harness_error", rendered)
        self.assertIn("OBJMC | Load | one of two instances", rendered)
        self.assertIn("Incomplete survey jobs (all, including jobs outside the ranking):",
                      rendered)
        self.assertIn("3 timed out at 240 s per job", rendered)
        self.assertIn("0 missing identities; 3 incomplete worker rows", rendered)
        self.assertIn("Timeout cause: unknown; no partial worker diagnostics are returned",
                      rendered)

    def test_empty_context_is_distinct_from_missing_context(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "returned",
                                  "earlier_callbacks_context": [], "stopped": "target not dispatched"})
        self.assertIn("stops without earlier same-class callbacks", first_open_coverage.markdown(report))

    def test_stop_inside_earlier_callback_names_its_slot(self) -> None:
        report = self.report_for({"completed": False, "incomplete": False,
                                  "worker_result_state": "returned",
                                  "earlier_callbacks_context": [{"slot": "InitLocked"}],
                                  "stopped_in": {"slot": "InitLocked", "body": 42},
                                  "stopped": "bad read"})
        self.assertIn("stops in earlier same-class callback InitLocked: bad read",
                      first_open_coverage.markdown(report))

    def test_build_projects_stopped_in_from_survey_record(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            live_path = root / "target/gpu-stage/original-engine-live.txt"
            live_path.parent.mkdir(parents=True)
            live_path.write_text("fixture walk\n")
            reports = root / "reports"
            reports.mkdir()
            survey_path = reports / "gv100-engine-callback-survey.json"
            spine_path = root / "spine.json"
            spine_path.write_text(json.dumps({"children": [
                {"name": "KernelGraphics", "class_id": 1},
                {"name": "KernelNvlink", "class_id": 2}]}))
            survey_path.write_text(json.dumps({
                "callbacks": [{"class": "KernelGraphics", "slot": "ConstructEngine",
                               "completed": False, "incomplete": False,
                               "worker_result_state": "returned",
                               "earlier_callbacks_context": [{"slot": "InitLocked"}],
                               "stopped_in": {"slot": "InitLocked", "body": 42},
                               "stopped": "bad read"}]}))
            (reports / "gv100-engine-call-trees.json").write_text('{"classes": {}}')
            (reports / "original-trace-b3-segment-map.json").write_text(
                '{"segments": [], "inputs": {}}')
            (reports / "first-open-coverage.json").write_text('{}')
            stock_path = root / "stock.o"
            stock_path.write_bytes(b"verified object source")
            captured = {}
            read_input = first_open_coverage.read_input
            def replace_after_capture(path, label):
                data = read_input(path, label)
                if path == survey_path:
                    captured["survey_digest"] = hashlib.sha256(data).hexdigest()
                    survey_path.write_text("replacement after captured snapshot")
                return data
            def nm_from_private_copy(path):
                nm_path = Path(path)
                captured["nm_path"] = nm_path
                captured["nm_bytes"] = nm_path.read_bytes()
                stock_path.write_bytes(b"changed original after snapshot")
                return {}
            try:
                with patch.object(first_open_coverage, "ROOT", root), \
                     patch.object(first_open_coverage, "LIVE", live_path), \
                     patch.object(first_open_coverage, "SPINE_PATH", spine_path), \
                     patch.object(first_open_coverage, "stock_object_snapshot",
                                  return_value=(stock_path, b"verified object source",
                                                hashlib.sha256(b"verified object source").hexdigest())), \
                     patch.object(first_open_coverage, "read_input",
                                  side_effect=replace_after_capture), \
                     patch.object(first_open_coverage, "walk", return_value=([], {
                         1: {"ConstructEngine": 42}})), \
                     patch.object(first_open_coverage, "connected", return_value={}), \
                     patch.object(first_open_coverage, "sizes", side_effect=nm_from_private_copy), \
                     patch.object(first_open_coverage, "COMPUTE_PATH",
                                  ("KernelGraphics",)):
                    report = first_open_coverage.build()
                observed = next(row for row in report["ranking"]
                                if row["class"] == "KernelGraphics")
                self.assertEqual(observed["survey"]["stopped_in"],
                                 {"slot": "InitLocked", "body": 42})
                self.assertEqual(report["input_identity"]["survey_sha256"],
                                 captured["survey_digest"])
                self.assertEqual(captured["nm_bytes"], b"verified object source")
                self.assertNotEqual(captured["nm_path"], stock_path)
                self.assertFalse(captured["nm_path"].exists())
                self.assertEqual(report["input_identity"]["stock_object_sha256"],
                                 hashlib.sha256(b"verified object source").hexdigest())
            finally:
                pass

    def test_oracle_text_write_preserves_previous_file_when_replace_fails(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "report.txt"
            path.write_text("old\n")
            with patch("_gpu_bar1_engine_oracle_check.os.replace",
                       side_effect=OSError("forced replace failure")):
                with self.assertRaisesRegex(OSError, "forced replace failure"):
                    write_or_check_text(path, "new\n", check=False)
            self.assertEqual(path.read_text(), "old\n")
            self.assertEqual(list(path.parent.iterdir()), [path])

    def test_orphaned_atomic_write_temporary_is_cleaned_on_next_write(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "report.txt"
            orphan = Path(directory) / ".report.txt.nv-rs-oracle-deadbeef.tmp"
            unrelated = Path(directory) / ".report.txt.swp"
            orphan.write_text("orphaned after interrupted writer")
            unrelated.write_text("unrelated editor swap")
            os.utime(orphan, (1, 1))
            os.utime(unrelated, (1, 1))
            write_or_check_text(path, "new\n", check=False)
            self.assertFalse(orphan.exists())
            self.assertTrue(unrelated.exists())
            self.assertEqual(path.read_text(), "new\n")

    def test_coverage_main_uses_atomic_write_at_its_output_callsite(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "coverage.json"
            path.write_text("old report\n")
            old_report, old_argv = first_open_coverage.REPORT, sys.argv
            report = {"fixture": "new", "total": {}, "ranking": []}
            text = json.dumps(report, indent=1) + "\n"
            try:
                first_open_coverage.REPORT = path
                with patch.object(first_open_coverage, "build", return_value=report), \
                     patch.object(first_open_coverage, "atomic_write_text") as atomic, \
                     patch.object(sys, "argv", ["first_open_coverage.py"]), \
                     redirect_stdout(io.StringIO()):
                    self.assertEqual(first_open_coverage.main(), 0)
                atomic.assert_called_once_with(path, text)
                self.assertEqual(path.read_text(), "old report\n")
            finally:
                first_open_coverage.REPORT = old_report
                sys.argv = old_argv

    @staticmethod
    def report_for(survey):
        return {
            "counts_by_pass": {name: {"rows": 0, "instances": 0, "connected": 0,
                                       "verified-blocked": 0, "part": 0, "none": 0}
                                for name in ("PreInit", "Init", "PreLoad", "Load", "PostLoad")},
            "total": {"rows": 0, "instances": 0, "connected": 0,
                      "verified-blocked": 0, "part": 0, "none": 0},
            "verified_blocked": [],
            "ranking": [{"rank": 1, "class": "KernelGraphics", "slot": "PostLoad",
                         "part": None, "body": "_nv000000rm", "body_bytes": 1,
                         "call_tree": None, "verified_after_in_walk": 0,
                         "blocks_count": 0, "survey": survey, "transcript": None}],
        }


if __name__ == "__main__":
    unittest.main()
