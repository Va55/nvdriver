#!/usr/bin/env python3
"""Module builds on x86 keep write-combined RMAPI mappings without GPL-only symbols."""

from __future__ import annotations

import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402


class RmapiWcProtTests(unittest.TestCase):
    def test_x86_module_build_maps_write_combined(self) -> None:
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")
        functions = []
        for name in ("nv_rs_pat_wc_supported", "nv_rs_rmapi_wc_prot", "nv_rs_rmapi_os_pages_wc"):
            found = re.search(rf"^(?:static|bool) [^\n;]*\b{name}\([^;]*?\)\n\{{.*?^\}}$", source, re.M | re.S)
            self.assertIsNotNone(found, name)
            functions.append(found.group(0))
        # pat_enabled() and pgprot_writecombine() are left out: they are GPL-only, so a use must not compile.
        code = """
#include <assert.h>
#include <limits.h>
#include <stdbool.h>
#define CONFIG_X86 1
#define KBUILD_MODNAME "nvidia_rs"
#define NV_RS_HAVE_PAT_WC_POOL 1
typedef unsigned long long u64;
struct page;
typedef struct { unsigned long pgprot; } pgprot_t;
#define pgprot_val(p) ((p).pgprot)
#define __pgprot(v) ((pgprot_t){ (v) })
#define _PAGE_CACHE_MASK 0x98UL
enum page_cache_mode { _PAGE_CACHE_MODE_WC = 1, _PAGE_CACHE_MODE_UC_MINUS = 2 };
static bool pat;
/* arch/x86/mm/init.c: PWT is WC with PAT; without PAT, WC has the UC- encoding (PCD). */
static inline unsigned long cachemode2protval(enum page_cache_mode mode)
{
    return mode == _PAGE_CACHE_MODE_WC && pat ? 0x08UL : 0x10UL;
}
static int set_calls, set_result;
static inline int set_pages_array_wc(struct page **pages, int count)
{
    (void)pages;
    assert(count == 3);
    set_calls++;
    return set_result;
}
""" + "\n\n".join(functions) + """
int main(void)
{
    pat = true;
    assert(nv_rs_pat_wc_supported());
    /* The old cache bits go away, all other bits stay. */
    assert(pgprot_val(nv_rs_rmapi_wc_prot(__pgprot(0x8000000000000027UL | 0x10UL))) == (0x8000000000000027UL | 0x08UL));
    /* The direct map of the pages gets the same type, or the caller is told that it did not. */
    assert(nv_rs_rmapi_os_pages_wc(0, 3) && set_calls == 1);
    set_result = -1;
    assert(!nv_rs_rmapi_os_pages_wc(0, 3) && set_calls == 2);
    assert(!nv_rs_rmapi_os_pages_wc(0, (u64)INT_MAX + 1) && set_calls == 2);
    set_result = 0;
    pat = false;
    assert(!nv_rs_rmapi_os_pages_wc(0, 3) && set_calls == 2);
    assert(!nv_rs_pat_wc_supported());
    assert(pgprot_val(nv_rs_rmapi_wc_prot(__pgprot(0x27UL))) == (0x27UL | 0x10UL));
    return 0;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = str(Path(tmp) / "t")
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", exe], input=code, text=True, check=True)
            run_probe(exe, "rmapi_wc_prot", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
