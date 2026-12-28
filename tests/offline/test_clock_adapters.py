"""Host C unit tests compiling clock_adapter.c and clock_store_adapter.c verbatim."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_VM_TESTS = str(Path(__file__).resolve().parents[2] / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]

LINUX_TYPES_H = r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
#endif
"""

LINUX_ERRNO_H = r"""
#ifndef MOCK_LINUX_ERRNO_H
#define MOCK_LINUX_ERRNO_H
#include <errno.h>
#ifndef EAGAIN
#define EAGAIN 11
#endif
#ifndef EWOULDBLOCK
#define EWOULDBLOCK EAGAIN
#endif
#endif
"""

LINUX_INTERRUPT_H = r"""
#ifndef MOCK_LINUX_INTERRUPT_H
#define MOCK_LINUX_INTERRUPT_H
#include <stdbool.h>
bool in_interrupt(void);
bool irqs_disabled(void);
bool in_atomic(void);
#endif
"""

LINUX_MM_H = r"""
#ifndef MOCK_LINUX_MM_H
#define MOCK_LINUX_MM_H
#include <stddef.h>
typedef unsigned int gfp_t;
#define GFP_KERNEL 0x0cc0U
void *kvzalloc(size_t size, gfp_t gfp);
void kvfree(const void *ptr);
#endif
"""

LINUX_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <linux/mm.h>
#endif
"""

LINUX_VMALLOC_H = r"""
#ifndef MOCK_LINUX_VMALLOC_H
#define MOCK_LINUX_VMALLOC_H
#include <linux/mm.h>
#endif
"""

LINUX_JIFFIES_H = r"""
#ifndef MOCK_LINUX_JIFFIES_H
#define MOCK_LINUX_JIFFIES_H
unsigned int jiffies_to_usecs(const unsigned long j);
#endif
"""

LINUX_TIME64_H = r"""
#ifndef MOCK_LINUX_TIME64_H
#define MOCK_LINUX_TIME64_H
#include <stdint.h>
#define NSEC_PER_USEC 1000L
struct timespec64 {
    int64_t tv_sec;
    long tv_nsec;
};
#endif
"""

LINUX_KTIME_H = r"""
#ifndef MOCK_LINUX_KTIME_H
#define MOCK_LINUX_KTIME_H
#include <linux/time64.h>
#include <linux/types.h>
u64 ktime_get_ns(void);
void ktime_get_real_ts64(struct timespec64 *ts);
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

#include <linux/errno.h>
#include <linux/interrupt.h>
#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/mm.h>
#include <linux/time64.h>
#include <linux/types.h>
#include "clock_adapter.h"
#include "clock_store_adapter.h"

static bool mock_in_interrupt;
static bool mock_irqs_disabled;
static bool mock_in_atomic;

static bool mock_fail_alloc;
static int mock_alloc_calls;
static int mock_free_calls;
static int mock_live_allocs;
static size_t mock_last_size;
static gfp_t mock_last_gfp;

static u64 mock_mono_ns;
static unsigned int mock_usec_per_jiffy;
static struct timespec64 mock_real_ts;

bool in_interrupt(void) { return mock_in_interrupt; }
bool irqs_disabled(void) { return mock_irqs_disabled; }
bool in_atomic(void) { return mock_in_atomic; }

u64 ktime_get_ns(void) { return mock_mono_ns; }

unsigned int jiffies_to_usecs(const unsigned long j)
{
    assert(j == 1UL);
    return mock_usec_per_jiffy;
}

void ktime_get_real_ts64(struct timespec64 *ts)
{
    assert(ts != NULL);
    *ts = mock_real_ts;
}

void *kvzalloc(size_t size, gfp_t gfp)
{
    ++mock_alloc_calls;
    mock_last_size = size;
    mock_last_gfp = gfp;
    if (mock_fail_alloc)
        return NULL;
    void *p = calloc(1, size);
    assert(p != NULL);
    ++mock_live_allocs;
    return p;
}

void kvfree(const void *ptr)
{
    ++mock_free_calls;
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    --mock_live_allocs;
    free((void *)ptr);
}

static void reset_store_mocks(void)
{
    mock_in_interrupt = false;
    mock_irqs_disabled = false;
    mock_in_atomic = false;
    mock_fail_alloc = false;
    mock_alloc_calls = 0;
    mock_free_calls = 0;
    mock_last_size = 0;
    mock_last_gfp = 0;
}

static void test_clock_adapter(void)
{
    mock_mono_ns = 0x123456789abcdef0ULL;
    assert(nv_rs_clock_monotonic_ns() == 0x123456789abcdef0ULL);

    /* Verify jiffies_to_usecs(1) * NSEC_PER_USEC across HZ=100, 250, 1000. */
    const unsigned int usecs[] = { 10000U, 4000U, 1000U };
    for (size_t i = 0; i < sizeof(usecs) / sizeof(usecs[0]); ++i) {
        mock_usec_per_jiffy = usecs[i];
        assert(nv_rs_clock_tick_resolution_ns() == (u64)usecs[i] * 1000ULL);
    }

    /* System time: full output, partial NULL pointers, truncation of tv_sec & tv_nsec. */
    mock_real_ts.tv_sec = 0x100000042LL;
    mock_real_ts.tv_nsec = 987654321L;
    u32 sec = 0;
    u32 usec = 0;
    nv_rs_clock_system_time(&sec, &usec);
    assert(sec == 0x42U);
    assert(usec == 987654U);

    sec = 0;
    nv_rs_clock_system_time(&sec, NULL);
    assert(sec == 0x42U);

    usec = 0;
    nv_rs_clock_system_time(NULL, &usec);
    assert(usec == 987654U);

    nv_rs_clock_system_time(NULL, NULL);
}

static void test_clock_store_adapter(void)
{
    /* Exhaustive 8-state truth table for process context. */
    for (int mask = 0; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_clock_store_process_context() == (mask == 0));
    }

    reset_store_mocks();

    /* Zero-byte allocation rejected without calling kvzalloc. */
    assert(nv_rs_clock_store_alloc(0) == NULL);
    assert(mock_alloc_calls == 0 && mock_live_allocs == 0);

    /* Non-process contexts reject alloc without calling kvzalloc. */
    for (int mask = 1; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_clock_store_alloc(64) == NULL);
    }
    assert(mock_alloc_calls == 0 && mock_live_allocs == 0);

    /* OOM propagates NULL cleanly. */
    reset_store_mocks();
    mock_fail_alloc = true;
    assert(nv_rs_clock_store_alloc(64) == NULL);
    assert(mock_alloc_calls == 1 && mock_last_size == 64 && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 0);

    /* Normal allocation returns zero-filled memory with GFP_KERNEL. */
    reset_store_mocks();
    unsigned char *buf = nv_rs_clock_store_alloc(256);
    assert(buf != NULL);
    assert(mock_alloc_calls == 1 && mock_last_size == 256 && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 1);
    for (size_t i = 0; i < 256; ++i)
        assert(buf[i] == 0);

    /* Non-process contexts reject free with -EWOULDBLOCK and do not call kvfree. */
    for (int mask = 1; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_clock_store_free(buf) == -EWOULDBLOCK);
    }
    assert(mock_free_calls == 0 && mock_live_allocs == 1);

    /* Process-context free accepts NULL and releases live allocation. */
    reset_store_mocks();
    assert(nv_rs_clock_store_free(NULL) == 0);
    assert(mock_free_calls == 1 && mock_live_allocs == 1);
    assert(nv_rs_clock_store_free(buf) == 0);
    assert(mock_free_calls == 2 && mock_live_allocs == 0);
}

int main(void)
{
    test_clock_adapter();
    test_clock_store_adapter();
    assert(mock_live_allocs == 0);
    return 0;
}
"""


class ClockAdapterTests(unittest.TestCase):
    def test_clock_and_clock_store_adapters_host_unit(self) -> None:
        header_dir = ROOT / "kernel-open/nvidia"
        clock_c = header_dir / "clock_adapter.c"
        store_c = header_dir / "clock_store_adapter.c"
        cc = cc_cmd()
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            inc = p / "include" / "linux"
            inc.mkdir(parents=True)
            headers = {
                "types.h": LINUX_TYPES_H,
                "errno.h": LINUX_ERRNO_H,
                "interrupt.h": LINUX_INTERRUPT_H,
                "mm.h": LINUX_MM_H,
                "slab.h": LINUX_SLAB_H,
                "vmalloc.h": LINUX_VMALLOC_H,
                "jiffies.h": LINUX_JIFFIES_H,
                "time64.h": LINUX_TIME64_H,
                "ktime.h": LINUX_KTIME_H,
            }
            for name, text in headers.items():
                (inc / name).write_text(text, encoding="utf-8")
            main_c = p / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = p / "test_clock_adapters"
            subprocess.run(
                [
                    *cc,
"-UNDEBUG",
                    "-std=c11",
                    "-O2",
                    "-UNDEBUG",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wmissing-prototypes",
                    "-Wstrict-prototypes",
                    "-I",
                    str(p / "include"),
                    "-I",
                    str(header_dir),
                    str(clock_c),
                    str(store_c),
                    str(main_c),
                    "-o",
                    str(exe),
                ],
                check=True,
                timeout=60,
            )
            subprocess.run([str(exe)], check=True, timeout=60)


if __name__ == "__main__":
    unittest.main()
