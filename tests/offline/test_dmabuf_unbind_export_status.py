import errno
from pathlib import Path
import runpy
from types import SimpleNamespace
import unittest
from unittest.mock import patch


class ExportStatusTest(unittest.TestCase):
    def test_driver_status_survives_later_enotty(self):
        tool = Path(__file__).resolve().parents[2] / "tools/dmabuf_unbind_race_test.py"
        with patch.dict("sys.modules", {
            "fastsafetensors.io_uring_dmabuf": SimpleNamespace(IoUring=None),
        }), patch.dict("os.environ", {"NV_RS_FASTSAFETENSORS": ""}):
            export = runpy.run_path(str(tool))["_nv_rs_export_dmabuf"]
        params = export.__globals__["EXPORT_PARAMS"]

        def ioctl(fd, request, buf, mutate):
            if fd == 4:
                raise OSError(errno.ENOTTY, "inappropriate ioctl")
            va, size, flags, _, _, rm_fd = params.unpack(buf)
            params.pack_into(buf, 0, va, size, flags, -1, 0x56, rm_fd)
            return 0

        with patch.dict(export.__globals__, {
            "_char_fds": lambda names: [3, 4] if names[0] == "nvidia-uvm" else [5],
            "fcntl": SimpleNamespace(ioctl=ioctl),
        }):
            with self.assertRaisesRegex(RuntimeError, r"NV_STATUS 0x56"):
                export(0x10000, 4096)
