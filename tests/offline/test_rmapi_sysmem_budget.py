"""The RM API's system-memory ceilings in kernel-open/nvidia/rmapi_node.c (stock divergence SD-162).

Stock 580.178.04 has no budget for NV01_MEMORY_SYSTEM: nv_alloc_system_pages asks the page allocator until it fails.
nvdriver keeps one ceiling for everything it holds (7/8 of RAM), and with runtime engines its own allocations may take
all of it. dEQP-VK.ssbo.unsized_array_length.float_offset_explicit_size_64b_length64_2 allocates one host-visible
buffer of 18 GiB, which a 32 GiB host must admit.
"""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"


def ceilings_source():
    text = SOURCE.read_text()
    begin = text.index("static u64 nv_rs_rmapi_total_max_pages(void)")
    end = text.index("\n}\n", text.index("static u64 nv_rs_rmapi_memory_max_pages(void)")) + 3
    return text[begin:end]


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdio.h>
typedef unsigned long long u64;
#define PAGE_SHIFT 12
#define NV_RS_RMAPI_MAX_GPUS 32
static struct { bool live; } nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static u64 ram_pages;
static bool runtime_engines;
static unsigned long totalram_pages(void) { return (unsigned long)ram_pages; }
static bool nv_rs_runtime_engines(void) { return runtime_engines; }

CEILINGS

#define GIB_PAGES(g) ((u64)(g) << (30 - PAGE_SHIFT))
/* nv_rs_rmapi_dma_map_pages: a record's DMA map, its encoded addresses (one page per 512) and scatterlist (one
 * page per 128), each rounded up. */
#define MAP_PAGES(n) ((n) / 512 + (n) / 128 + 2)

int main(void)
{
    /* A 32 GiB laptop: the kernel reports 32082172 KiB. */
    ram_pages = 32082172ull / 4;
    runtime_engines = true;
    nv_rs_rmapi_gpu_nodes[0].live = true;
    assert(nv_rs_rmapi_total_max_pages() == ram_pages - ram_pages / 8);
    assert(nv_rs_rmapi_memory_max_pages() == nv_rs_rmapi_total_max_pages());
    /* The 18 GiB buffer and its DMA map fit both ceilings with 1 GiB of other driver pages beside them. */
    u64 need = GIB_PAGES(18) + MAP_PAGES(GIB_PAGES(18)) + GIB_PAGES(1);
    assert(need <= nv_rs_rmapi_memory_max_pages());
    assert(need <= nv_rs_rmapi_total_max_pages());
    /* 28 GiB does not: the combined ceiling stays. */
    assert(GIB_PAGES(28) > nv_rs_rmapi_memory_max_pages());

    /* Without runtime engines: 256 MiB per live GPU, at least one. */
    runtime_engines = false;
    assert(nv_rs_rmapi_memory_max_pages() == GIB_PAGES(1) / 4);
    nv_rs_rmapi_gpu_nodes[1].live = true;
    assert(nv_rs_rmapi_memory_max_pages() == GIB_PAGES(1) / 2);
    nv_rs_rmapi_gpu_nodes[0].live = nv_rs_rmapi_gpu_nodes[1].live = false;
    assert(nv_rs_rmapi_memory_max_pages() == GIB_PAGES(1) / 4);

    /* A host so small that 256 MiB per GPU is more than 7/8 of its RAM keeps the per-GPU floor. */
    runtime_engines = true;
    ram_pages = GIB_PAGES(2);
    for (int i = 0; i < 8; i++)
        nv_rs_rmapi_gpu_nodes[i].live = true;
    assert(nv_rs_rmapi_memory_max_pages() == GIB_PAGES(2));
    assert(nv_rs_rmapi_total_max_pages() == GIB_PAGES(2) - GIB_PAGES(2) / 8);
    puts("ok");
    return 0;
}
"""


class SysmemBudget(unittest.TestCase):
    def test_driver_pages_may_take_the_combined_ceiling(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "budget"
            subprocess.run(
                [*cc_cmd(), "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                check=True, text=True, input=FIXTURE.replace("CEILINGS", ceilings_source()),
                timeout=120,
            )
            run = subprocess.run([exe], capture_output=True, text=True, check=False, timeout=60)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(run.stdout.strip(), "ok")


if __name__ == "__main__":
    unittest.main()
