"""Offline behavioral check for the BAR1 WC word read (`nv_rs_pci_bar1_wc_read64`).

Extracts the function and `nv_rs_pci_wc_at` from `kernel-open/nvidia/pci_adapter.c`, compiles them against instrumented
`readq` and `readl` stubs, and checks the argument and bounds refusals, the value read at both ends of the window, and the reads it takes:
one 8-byte read on a 64-bit kernel (each read through BAR1 is an uncached round trip to the GPU, about 3 us over
Thunderbolt), the two halves, low first, on a 32-bit kernel and in the `NV_RS_PCI_HOST_FIXTURE` build.
"""

from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "kernel-open/nvidia/pci_adapter.c"

HARNESS = r"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;
#define __iomem

struct nv_rs_pci {
    void __iomem *bar1_wc;
    u64 bar1_wc_length;
    u64 bar1_wc_start;
    void __iomem *bar2_wc;
    u64 bar2_wc_length;
    u64 bar2_wc_start;
    bool removed;
};

static bool nv_rs_pci_mmio_unavailable(const struct nv_rs_pci *p)
{
    return p->removed;
}

static unsigned int g_readq_calls;
static unsigned int g_readl_calls;
static size_t g_last_readl;

__attribute__((unused)) static u64 readq(const volatile void __iomem *addr)
{
    u64 v;
    g_readq_calls++;
    memcpy(&v, (const void *)addr, sizeof v);
    return v;
}

__attribute__((unused)) static u32 readl(const volatile void __iomem *addr)
{
    u32 v;
    g_readl_calls++;
    g_last_readl = (size_t)addr;
    memcpy(&v, (const void *)addr, sizeof v);
    return v;
}

/* PRODUCTION_SLICE */

#define WORDS 8u

static int fail(const char *what)
{
    fprintf(stderr, "%s (readq %u, readl %u)\n", what, g_readq_calls, g_readl_calls);
    return 1;
}

static int reads_ok(void)
{
#if defined(NV_RS_PCI_HOST_FIXTURE) || !defined(CONFIG_64BIT)
    return g_readq_calls == 0 && g_readl_calls == 2;
#else
    return g_readq_calls == 1 && g_readl_calls == 0;
#endif
}

int main(void)
{
    static u64 window[WORDS];
    struct nv_rs_pci p = { .bar1_wc = window, .bar1_wc_length = sizeof window };
    u64 v = 0;
    u32 i;

    for (i = 0; i < WORDS; i++)
        window[i] = 0x0123456789abcdefULL ^ (0x1111111111111111ULL * i);

    /* 1. Bad arguments, a gone device and reads past the window are refused before any read. */
    if (nv_rs_pci_bar1_wc_read64(NULL, 0, &v) != -EINVAL) return fail("null pci");
    if (nv_rs_pci_bar1_wc_read64(&p, 0, NULL) != -EINVAL) return fail("null value");
    if (nv_rs_pci_bar1_wc_read64(&p, 4, &v) != -EINVAL) return fail("unaligned offset");
    p.removed = true;
    if (nv_rs_pci_bar1_wc_read64(&p, 0, &v) != -ENODEV) return fail("removed");
    p.removed = false;
    p.bar1_wc = NULL;
    if (nv_rs_pci_bar1_wc_read64(&p, 0, &v) != -ENODEV) return fail("no window");
    p.bar1_wc = window;
    if (nv_rs_pci_bar1_wc_read64(&p, sizeof window, &v) != -ERANGE) return fail("offset past end");
    p.bar1_wc_length = 4;
    if (nv_rs_pci_bar1_wc_read64(&p, 0, &v) != -ERANGE) return fail("window under a word");
    p.bar1_wc_length = sizeof window;
    if (g_readq_calls || g_readl_calls) return fail("refusals read");

    /* 2. The first and the last word of the window, each in the reads the build takes. */
    if (nv_rs_pci_bar1_wc_read64(&p, 0, &v) != 0 || v != window[0]) return fail("first word");
    if (!reads_ok()) return fail("first word reads");
    g_readq_calls = g_readl_calls = 0;
    if (nv_rs_pci_bar1_wc_read64(&p, sizeof window - 8, &v) != 0 || v != window[WORDS - 1]) return fail("last word");
    if (!reads_ok()) return fail("last word reads");
#if defined(NV_RS_PCI_HOST_FIXTURE) || !defined(CONFIG_64BIT)
    /* the high half last */
    if (g_last_readl != (size_t)&window[WORDS - 1] + 4) return fail("halves out of order");
#endif

    /* 3. From bar2_wc_start on the word comes from BAR2, in the same reads. */
    {
        static u64 bar2[1] = { 0x2222000000000001ULL };

        p.bar2_wc = bar2;
        p.bar2_wc_length = sizeof bar2;
        p.bar2_wc_start = 32;
        g_readq_calls = g_readl_calls = 0;
        if (nv_rs_pci_bar1_wc_read64(&p, 32, &v) != 0 || v != bar2[0]) return fail("bar2 word");
        if (!reads_ok()) return fail("bar2 word reads");
        if (nv_rs_pci_bar1_wc_read64(&p, 40, &v) != -ERANGE) return fail("bar2 past end");
    }
    return 0;
}
"""


class PciBar1WcRead64Tests(unittest.TestCase):
    def _extract_production_slice(self) -> str:
        text = SOURCE.read_text(encoding="utf-8")
        functions = []
        for start in (r"static int nv_rs_pci_wc_at", r"int nv_rs_pci_bar1_wc_read64"):
            match = re.search(rf"^{start}\(.*?^\}}", text, re.M | re.S)
            self.assertIsNotNone(match, f"failed to extract {start}")
            functions.append(match.group(0))
        return "\n".join(functions)

    def test_production_bar1_wc_read64_kernel_and_fixture(self):
        cc = shutil.which("cc") or shutil.which("gcc")
        if cc is None:
            self.skipTest("no C compiler")
        harness = HARNESS.replace("/* PRODUCTION_SLICE */", self._extract_production_slice())
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "bar1_wc_read64.c"
            source.write_text(harness, encoding="utf-8")
            modes = (
                ("kernel_64bit", ["-DCONFIG_64BIT"]),
                ("kernel_32bit", []),
                ("host_fixture", ["-DCONFIG_64BIT", "-DNV_RS_PCI_HOST_FIXTURE"]),
            )
            for label, extra_flags in modes:
                with self.subTest(mode=label):
                    binary = Path(directory) / f"bar1_wc_read64_{label}"
                    subprocess.run(
                        [cc, "-std=c11", "-Wall", "-Wextra", "-Werror", *extra_flags, source, "-o", binary],
                        check=True,
                    )
                    result = subprocess.run([binary], check=False, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr or result.stdout)


if __name__ == "__main__":
    unittest.main()
