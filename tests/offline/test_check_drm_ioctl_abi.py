import runpy
from pathlib import Path
import unittest


class DrmIoctlTableTests(unittest.TestCase):
    def test_only_active_duplicate_registrations_fail(self):
        source = Path(__file__).resolve().parents[2] / "tools/check_drm_ioctl_abi.py"
        suffixes = runpy.run_path(str(source))["rs_drm_table_suffixes"]
        table = """static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {
DRM_IOCTL_DEF_DRV(NVIDIA_EXAMPLE, first, 0),
#if 0
DRM_IOCTL_DEF_DRV(NVIDIA_EXAMPLE, second, 0),
#endif
};
"""
        self.assertEqual(suffixes(table), {"EXAMPLE"})
        with self.assertRaisesRegex(ValueError, "Duplicate nv_rs_drm_ioctls registrations: EXAMPLE"):
            suffixes(table.replace("#if 0", "#if 1"))
