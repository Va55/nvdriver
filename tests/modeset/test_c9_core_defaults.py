#!/usr/bin/env python3
"""Host test: Blackwell (NVC97D/NVCA7D) Core and Window paths in nvidia_rs_modeset.c.

GB20x GSP-RM rejects +0x180 (CONTEXT_DMA_CRC on C37D..C77D) as RESERVED_METHOD:
  CMDre 00002180 00080058 3   observed on RTX 5070 Ti (GB203) [T]
so the CRC notifier must stay off there. Scanout must accept a resolved video memory offset of 0
(fbdev's buffer on GB203 and GB206) and refuse unresolved video memory and system memory address 0.
"""
import re
import unittest
from pathlib import Path

SRC = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


class C9CoreDefaults(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.src = SRC.read_text()

    def test_no_crc_notifier_on_c9(self):
        crc_init = self.src.split("\nwin_crc_notifier:", 1)[1]
        guarded_crc = re.search(
            r"(?m)^([ \t]+)if \(!nvdisp_core_is_c9_plus\(dev\)\) \{([\s\S]*?)^\1\}",
            crc_init,
        )
        self.assertIsNotNone(guarded_crc)
        crc_body = guarded_crc.group(2)
        self.assertRegex(crc_body, r"\*crc_buf\s*=\s*&dev->heads\[h\]\.crc_notifier_buf;")
        self.assertRegex(crc_body, r"nv_rs_modeset_dma_alloc\(dev->gpu_id,\s*PAGE_SIZE,\s*crc_buf\)")
        # the CRC query refuses these chips before it pushes anything
        first, last = (self.src.index(f"static {f}(struct nv_rs_kms_device *dev, u32 h")
                       for f in ("bool kms_crc_stop", "int kms_capture_crc32"))
        self.assertLess(first, last)
        query = self.src[last:self.src.index("\n}\n", last)]
        self.assertRegex(query.split("nvdisp_pb_push1(")[0], r"if \(nvdisp_core_is_c9_plus\(dev\)\)\s*return -EOPNOTSUPP;")
        self.assertEqual(self.src.count("kms_capture_crc32("), 2)
        for m in re.finditer(r"hbase \+ NVDISP_HEAD_SET_CONTEXT_DMA_CRC", self.src):
            if first < m.start() < last + len(query):
                continue
            self.assertIn("if (hs->crc_notifier_ready", self.src[max(0, m.start() - 900):m.start()])

    def test_a_modeset_never_arms_crc_capture(self):
        body = self.src[self.src.index("static int kms_hw_commit_head("):]
        body = body[:body.index("\n}\n")]
        self.assertNotIn("NVDISP_HEAD_SET_CRC_CONTROL", body)
        self.assertNotIn("NVDISP_HEAD_SET_CONTEXT_DMA_CRC", body)

    def test_only_system_memory_address_zero_is_skipped(self):
        self.assertRegex(self.src, r"window_channel_class >= 0xc97eU && !is_vid && addr == 0ULL\)\s*"
                                   r"goto out_cursor_imm;")

    def test_unresolved_video_memory_is_refused_before_anything_is_programmed(self):
        body = self.src[self.src.index("static int kms_hw_commit_head("):]
        check = re.search(r"kms_scanout_vram_unresolved\(commit->primary_mem\)\) \{.*?return -EIO;", body, re.S)
        self.assertIsNotNone(check)
        self.assertLess(check.end(), body.index("nvdisp_pb_push1("))
        self.assertLess(check.end(), body.index("nvdisp_pb_make_room("))

    def test_every_recorded_offset_is_marked_resolved(self):
        offsets = re.findall(r"entry->mem\.vram_offset = ", self.src)
        marks = re.findall(r"entry->scanout_vram_valid = 1;", self.src)
        self.assertEqual(len(offsets), len(marks))


if __name__ == "__main__":
    unittest.main()
