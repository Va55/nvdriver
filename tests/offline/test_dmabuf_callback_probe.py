import subprocess
import tempfile
import unittest
from pathlib import Path


INVALIDATE_MAPPINGS = "-DNV_RS_HAVE_DMABUF_INVALIDATE_MAPPINGS"
OPS_INVALIDATE_MAPPINGS = "-DNV_RS_HAVE_DMABUF_OPS_INVALIDATE_MAPPINGS"


class TestDmaBufCallbackProbe(unittest.TestCase):
    def run_probe(self, header):
        project_root = Path(__file__).resolve().parents[2]

        with tempfile.TemporaryDirectory() as tmpdir:
            srctree = Path(tmpdir)
            header_path = srctree / "include/linux/dma-buf.h"
            header_path.parent.mkdir(parents=True)
            header_path.write_text("struct dma_buf_attachment;\n" + header)

            probes = project_root / "kernel-open/compat_probes.mk"
            (srctree / probes.name).write_bytes(probes.read_bytes())

            makefile = (
                "srctree := .\n"
                "LINUXINCLUDE := -I$(srctree)/include\n"
                "include compat_probes.mk\n"
                "all:\n"
                "\t@echo $(ccflags-y)\n"
            )

            result = subprocess.run(
                ["make", "-s", "-f", "-", "all"],
                cwd=srctree,
                input=makefile,
                text=True,
                capture_output=True,
                check=True,
            )

            source = (project_root / "kernel-open/nvidia/dmabuf_p2p.c").read_text()
            start = source.index("static bool nv_rs_dmabuf_attach_allowed(")
            end = source.index("\n}", start) + 2
            fixture = """
#include <stdbool.h>
struct dma_buf_attachment;
#include <linux/dma-buf.h>
struct dma_buf_attachment {
    const struct dma_buf_attach_ops *importer_ops;
};
extern bool dmabuf_p2p_dynamic;
bool nv_rs_dmabuf_importer_drains_on_notify(struct dma_buf_attachment *);
"""
            subprocess.run(
                ["cc", "-fsyntax-only", "-x", "c", "-I", str(srctree / "include"),
                 *result.stdout.split(), "-"],
                input=fixture + source[start:end],
                text=True,
                check=True,
            )

            return result.stdout

    def test_old_kernel(self):
        output = self.run_probe("""
struct dma_buf_attach_ops {
    void (*move_notify)(struct dma_buf_attachment *attach);
};

void dma_buf_move_notify(struct dma_buf_attachment *attach);
""")

        self.assertNotIn(INVALIDATE_MAPPINGS, output)
        self.assertNotIn(OPS_INVALIDATE_MAPPINGS, output)

    def test_google_7_0_kernel(self):
        output = self.run_probe("""
/* Newer kernels use (*invalidate_mappings). */
struct dma_buf_attach_ops {
    void (*move_notify)(struct dma_buf_attachment *attach);
};

void dma_buf_invalidate_mappings(struct dma_buf_attachment *attach);
""")

        self.assertIn(INVALIDATE_MAPPINGS, output)
        self.assertNotIn(OPS_INVALIDATE_MAPPINGS, output)

    def test_kernel_7_1_or_newer(self):
        for callback in ("(*invalidate_mappings)", "(* invalidate_mappings)",
                         "( *\tinvalidate_mappings )", "(*\ninvalidate_mappings)"):
            with self.subTest(callback=callback):
                output = self.run_probe(f"""
struct dma_buf_attach_ops {{
    void {callback}(struct dma_buf_attachment *attach);
}};

void dma_buf_invalidate_mappings(struct dma_buf_attachment *attach);
""")

                self.assertIn(INVALIDATE_MAPPINGS, output)
                self.assertIn(OPS_INVALIDATE_MAPPINGS, output)


if __name__ == "__main__":
    unittest.main()
