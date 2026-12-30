"""Exercise only the inline depth and stencil program with mock EGL and GLES calls."""

import contextlib
import ctypes
import io
import os
from pathlib import Path
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[2] / "tools/verify_desktop_acceptance.sh"
SECTION = SCRIPT.read_text().split('check_one_card --gpu "gl_depth_stencil_clear"', 1)[1]
PROGRAM = SECTION.split("python3 -c '\n", 1)[1].split("\n'\n", 1)[0]


class DepthStencilTests(unittest.TestCase):
    def run_probe(self, fault=None, partial=None):
        egl, gl = mock.Mock(), mock.Mock()

        def choose_config(display, attrs, config, size, count):
            ctypes.cast(count, ctypes.POINTER(ctypes.c_int))[0] = 1
            return 1

        def compiled(handle, key, status):
            ctypes.cast(status, ctypes.POINTER(ctypes.c_int))[0] = 1

        # Clear, depth rejection and stencil rejection preserve the clear
        # color. The last draw passes both tests and writes green.
        samples = [(64, 128, 191, 255), (64, 124, 191, 255), (64, 132, 191, 255), (0, 255, 0, 255)]

        def read_pixels(x, y, width, height, fmt, kind, pixels):
            stage = gl.glReadPixels.call_count - 1
            frame = bytearray(bytes(samples[stage]) * (width * height))
            if partial == "row" and stage == 1 and y <= 45 < y + height:
                start = (45 - y) * width * 4
                frame[start:start + width * 4] = bytes(pixels[start:start + width * 4])
            if partial == "channels" and stage == 3 and x <= 23 < x + width and y <= 7 < y + height:
                offset = ((7 - y) * width + 23 - x) * 4
                # Only green and alpha were written. Red and blue should still be marked unread.
                frame[offset] = pixels[offset]
                frame[offset + 2] = pixels[offset + 2]
            pixels[:] = frame
            if stage == 0 and x <= 32 < x + width and y <= 32 < y + height:
                pixels[((32 - y) * width + 32 - x) * 4 + 1] = 127
            if fault and fault[0] == stage:
                _, col, row = fault
                if x <= col < x + width and y <= row < y + height:
                    offset = ((row - y) * width + col - x) * 4
                    pixels[offset:offset + 4] = bytes([255, 0, 0, 255])

        egl.eglChooseConfig.side_effect = choose_config
        gl.glGetShaderiv.side_effect = gl.glGetProgramiv.side_effect = compiled
        gl.glGetAttribLocation.return_value = gl.glGetUniformLocation.return_value = 0
        gl.glGetString.return_value = b"NVIDIA mock"
        gl.glReadPixels.side_effect = read_pixels
        gl.glGetError.return_value = 0
        libraries = {"libEGL.so.1": egl, "libGLESv2.so.2": gl}
        output = io.StringIO()
        with (mock.patch.object(ctypes, "CDLL", side_effect=libraries.__getitem__),
              mock.patch.dict(os.environ, EXPECTED_GPU_PATTERN="^NVIDIA"),
              contextlib.redirect_stdout(output)):
            exec(compile(PROGRAM, str(SCRIPT), "exec", optimize=0), {})
        self.assertEqual(gl.glReadPixels.call_count, 4)
        return output.getvalue()

    def test_correct_readbacks_preserve_the_center_pixel_report(self):
        output = self.run_probe()
        self.assertIn("depth_stencil_pixel=64,127,191,255", output)
        self.assertIn("depth_stencil_draw_pixel=0,255,0,255", output)

    def test_incomplete_readback_is_rejected(self):
        for partial, point in (("row", "(0,45)"), ("channels", "(23,7)")):
            with self.subTest(partial=partial):
                with self.assertRaises(AssertionError) as caught:
                    self.run_probe(partial=partial)
                self.assertIn(point, str(caught.exception))

    def test_each_stage_detects_off_center_corruption(self):
        stages = ("clear", "depth rejection", "stencil rejection", "depth and stencil pass")
        for fault in ((0, 0, 0), (1, 63, 0), (2, 0, 63), (3, 63, 63), (3, 23, 7)):
            with self.subTest(fault=fault):
                with self.assertRaises(AssertionError) as caught:
                    self.run_probe(fault)
                self.assertIn(stages[fault[0]], str(caught.exception))
                self.assertIn(f"({fault[1]},{fault[2]})", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
