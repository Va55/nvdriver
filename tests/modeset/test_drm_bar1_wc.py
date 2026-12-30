#!/usr/bin/env python3
"""Source-order test: the write-combined registration of a framebuffer's BAR1 range.

On x86 vmf_insert_pfn() takes the memory type registered for the physical range; with none registered a
framebuffer mmap is uncached (30 ms instead of 6 ms to fill 1080p on an RTX 4070 Mobile). nv_rs_gem_mmap()
registers it with ioremap_wc(). The mapping must end with the memory, on every path that releases or revokes
it, not with the GEM object: a client can hold the object after the GPU was removed.
"""
import re
import unittest
from pathlib import Path

SRC = (Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c").read_text()


def body(name):
    m = re.search(rf"\nstatic [^;{{}}()]*\b{name}\([^;{{}}]*\)\n\{{(.*?)\n\}}", SRC, re.S)
    if m is None:
        raise AssertionError(f"{name}() not found")
    return re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S)


class DrmBar1WriteCombined(unittest.TestCase):
    def assert_order(self, text, *parts):
        at = -1
        for part in parts:
            nxt = text.find(part, at + 1)
            self.assertNotEqual(nxt, -1, f"{part!r} missing or out of order")
            at = nxt

    def test_mmap_registers_once_and_not_after_revocation(self):
        self.assert_order(body("nv_rs_gem_mmap"), "mutex_lock(&mem->bar1_lock)",
                          "!nv_gem->bar1_wc && !mem->bar1_revoked", "nv_gem->bar1_wc = ioremap_wc(mem->bar1_phys, mem->size)", "pr_warn_ratelimited(",
                          "mutex_unlock(&mem->bar1_lock)", "&nv_rs_gem_bar1_vm_ops")

    def test_unmapped_before_the_memory_is_freed(self):
        # one tab: for every kind of object, not inside the fence context's if
        self.assertIn("\n\tnv_rs_gem_unmap_bar1_wc(nv_gem);\n\tnv_kms.free_memory(", body("nv_rs_gem_release_kms"))

    def test_unmap_takes_the_mapping_once(self):
        self.assertRegex(body("nv_rs_gem_unmap_bar1_wc"),
                         r"\(void\)nv_rs_gem_unmap_bar1_wc_until\(nv_gem, false, 0\);")
        self.assertRegex(body("nv_rs_gem_unmap_bar1_wc_until"),
                         r"if \(!mem\)\s*return 0;\s*if \(!nv_rs_drm_mutex_lock_until\(&mem->bar1_lock, has_deadline, deadline\)\)\s*"
                         r"return -EBUSY;\s*io = nv_gem->bar1_wc;\s*nv_gem->bar1_wc = NULL;\s*"
                         r"mutex_unlock\(&mem->bar1_lock\);\s*if \(io\)\s*iounmap\(io\);\s*return 0;")

    def test_revocation_zaps_user_mappings_first(self):
        self.assert_order(body("nv_rs_gem_revoke_bar1"), "nv_rs_gem_zap_mappings_bounded(", "nv_rs_gem_unmap_bar1_wc_until(nv_gem, true, deadline)")
        self.assert_order(body("nv_rs_gem_commit_bar1"), "nv_rs_gem_unmap_bar1_wc_until(nv_gem, has_deadline, deadline)")

    def test_removal_releases_through_the_shared_function(self):
        self.assert_order(body("nv_rs_drm_detach_kms"), "nv_rs_gem_zap_mappings(", "nv_rs_gem_release_kms(")


if __name__ == "__main__":
    unittest.main()
