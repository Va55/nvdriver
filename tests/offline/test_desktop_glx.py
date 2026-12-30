"""Desktop GLX acceptance without a running display or a GPU."""
import ctypes
import importlib.util
import io
import os
import runpy
import subprocess
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = (ROOT / "tools/verify_desktop_acceptance.sh").read_text()


class GlxAcceptanceTests(unittest.TestCase):
    def run_section(self, enabled="1", renderer="NVIDIA RTX", status=0, aborted=0, cards=1):
        block = SCRIPT[SCRIPT.index('echo "=== 4. OpenGL'):SCRIPT.index('echo "=== 4b. OpenGL')]
        check = SCRIPT[SCRIPT.index("check() {"):SCRIPT.index("check_log_absent() {")]
        check_one = SCRIPT.split("check_one_card() {", 1)[1].split("\n}", 1)[0]
        script = check + "\ncheck_one_card() {" + check_one + "\n}\n" + r"""
set -euo pipefail
PASS=0 FAIL=0 GPU_PROBE_ABORTED="$1"
REPO_ROOT=/nonexistent
EXPECTED_GPU_PATTERN='NVIDIA (RTX|GTX)'
nvidia_card_count() { echo "$CARDS"; }
timeout() {
    echo "called $*" >&2
    printf '%s\n' "$RENDERER"
    return "$STATUS"
}
""" + block + '\necho "counts=$PASS,$FAIL,$GPU_PROBE_ABORTED"'
        return subprocess.run(
            ["bash", "-c", script, "bash", str(aborted)], check=True, timeout=5,
            capture_output=True, text=True,
            env=dict(os.environ, CHECK_GLX=enabled, RENDERER=renderer, STATUS=str(status), CARDS=str(cards)),
        )

    def test_opt_in_and_timeout(self):
        self.assertNotIn("called", self.run_section(enabled="").stderr)
        ok = self.run_section()
        self.assertIn("counts=1,0,0", ok.stdout)
        self.assertIn("called -k 2 15 python3 /nonexistent/tools/probe_desktop_glx.py", ok.stderr)
        for kwargs in ({"renderer": "NVIDIA Other"}, {"status": 1}, {"status": 124}, {"status": 137}):
            with self.subTest(kwargs=kwargs):
                self.assertIn("counts=0,1,1", self.run_section(**kwargs).stdout)

    def test_no_gpu_probe_after_an_error_or_for_ambiguous_cards(self):
        for kwargs in ({"aborted": 1}, {"cards": 2}):
            result = self.run_section(**kwargs)
            self.assertNotIn("called", result.stderr)
            self.assertIn("FAIL: glx", result.stdout)


class GlxProbeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("probe", ROOT / "tools/probe_desktop_glx.py")
        cls.probe = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.probe)

    def setUp(self):
        self.x, self.gl = Mock(), Mock()
        self.x.XOpenDisplay.return_value = 1
        self.x.XDefaultScreen.return_value = 0

        def configs(display, screen, attributes, count):
            count[0] = 1
            return (ctypes.c_void_p * 1)(2)

        self.gl.glXChooseFBConfig.side_effect = configs
        self.gl.glXCreatePbuffer.return_value = 3
        self.gl.glXCreateNewContext.return_value = 4
        self.gl.glXMakeContextCurrent.return_value = 1
        self.gl.glXIsDirect.return_value = 1
        self.gl.glGetString.side_effect = [b"NVIDIA Corporation", b"NVIDIA Test"]
        self.gl.glGetError.return_value = 0

        def read(x, y, width, height, fmt, typ, buffer):
            buffer[:] = bytes(int(v * 255) for v in self.gl.glClearColor.call_args.args)

        self.gl.glReadPixels.side_effect = read

    def test_direct_glx_reads_each_primary(self):
        self.assertEqual(self.probe.probe(self.x, self.gl), "NVIDIA Test")
        self.assertEqual(self.gl.glReadPixels.call_count, 3)
        self.assertCountEqual([call.args for call in self.gl.glClearColor.call_args_list],
                              [(0, 1, 0, 1), (1, 0, 0, 1), (0, 0, 1, 1)])
        self.gl.glXMakeContextCurrent.assert_called_with(1, 0, 0, None)
        self.gl.glXDestroyContext.assert_called_once_with(1, 4)
        self.gl.glXDestroyPbuffer.assert_called_once_with(1, 3)
        self.x.XFree.assert_called_once()
        self.x.XCloseDisplay.assert_called_once_with(1)

    def test_swapped_red_and_blue_fails_readback(self):
        def swapped(x, y, width, height, fmt, typ, buffer):
            red, green, blue, alpha = self.gl.glClearColor.call_args.args
            buffer[:] = bytes(int(v * 255) for v in (blue, green, red, alpha))

        self.gl.glReadPixels.side_effect = swapped
        with self.assertRaisesRegex(RuntimeError, "GLX pixel mismatch"):
            self.probe.probe(self.x, self.gl)

    def test_stale_pixel_fails_and_releases_resources(self):
        def stale(*args):
            args[-1][:] = b"\0\xff\0\xff"

        self.gl.glReadPixels.side_effect = stale
        with self.assertRaisesRegex(RuntimeError, "pixel"):
            self.probe.probe(self.x, self.gl)
        self.assertEqual(self.gl.glReadPixels.call_count, 2)
        self.gl.glXDestroyContext.assert_called_once()
        self.gl.glXDestroyPbuffer.assert_called_once()
        self.x.XCloseDisplay.assert_called_once()

    def test_indirect_context_or_another_vendor_does_not_pass(self):
        self.gl.glXIsDirect.return_value = 0
        with self.assertRaisesRegex(RuntimeError, "indirect"):
            self.probe.probe(self.x, self.gl)
        self.gl.glXIsDirect.return_value = 1
        self.gl.glGetString.side_effect = [b"Mesa", b"NVIDIA Test"]
        with self.assertRaisesRegex(RuntimeError, "Mesa"):
            self.probe.probe(self.x, self.gl)

    def test_cli_rejects_missing_or_incomplete_glx_strings(self):
        for vendor, renderer in ((None, None), (None, b"NVIDIA Test"),
                                 (b"NVIDIA Corporation", None), (b"NVIDIA Corporation", b"")):
            with self.subTest(vendor=vendor, renderer=renderer):
                self.gl.glGetString.side_effect = [vendor, renderer]
                stdout = io.StringIO()
                with (patch.dict(os.environ, {"DISPLAY": ":mock"}),
                      patch.object(ctypes, "CDLL", side_effect=[self.x, self.gl]),
                      redirect_stdout(stdout), self.assertRaises(SystemExit) as failure):
                    runpy.run_path(str(ROOT / "tools/probe_desktop_glx.py"), run_name="__main__")
                # A string passed to sys.exit is printed to stderr with exit status 1.
                self.assertEqual(failure.exception.code,
                                 f"expected NVIDIA GLX, got vendor={vendor!r} renderer={renderer!r}")
                self.assertEqual(stdout.getvalue(), "")

    def test_failed_x_or_gl_calls_cannot_pass(self):
        for call in ("XOpenDisplay", "glXChooseFBConfig", "glXCreatePbuffer", "glXMakeContextCurrent", "glGetError"):
            with self.subTest(call=call):
                lib = self.x if call == "XOpenDisplay" else self.gl
                value = 0x502 if call == "glGetError" else 0
                with patch.object(lib, call, return_value=value), self.assertRaises(RuntimeError):
                    self.probe.probe(self.x, self.gl)

    def test_failed_context_still_releases_buffer(self):
        self.gl.glXCreateNewContext.return_value = None
        with self.assertRaises(RuntimeError):
            self.probe.probe(self.x, self.gl)
        self.gl.glXDestroyPbuffer.assert_called_once()
        self.gl.glXDestroyContext.assert_not_called()
        self.x.XCloseDisplay.assert_called_once()


if __name__ == "__main__":
    unittest.main()
