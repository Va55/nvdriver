#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia/rom_buffer.c
and kernel-open/nvidia/memory_copy.c."""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = REPO_ROOT / "kernel-open/nvidia"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#endif
"""

MOCK_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <linux/types.h>
#define GFP_KERNEL 0x01U
void *kvzalloc(size_t size, unsigned int flags);
void kvfree(const void *addr);
#endif
"""

MOCK_MM_H = r"""
#ifndef MOCK_LINUX_MM_H
#define MOCK_LINUX_MM_H
#include <linux/slab.h>
#endif
"""

MOCK_STRING_H = r"""
#ifndef MOCK_LINUX_STRING_H
#define MOCK_LINUX_STRING_H
#include <string.h>
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <linux/slab.h>
#include "memory_copy.h"
#include "rom_buffer.h"

static int mock_kvzalloc_calls = 0;
static size_t mock_last_size = 0;
static unsigned int mock_last_flags = 0;
static int mock_fail_next = 0;
static int mock_live_allocs = 0;
static int mock_kvfree_calls = 0;
static const void *mock_last_freed = NULL;

void *kvzalloc(size_t size, unsigned int flags)
{
    mock_kvzalloc_calls++;
    mock_last_size = size;
    mock_last_flags = flags;
    if (mock_fail_next) {
        mock_fail_next = 0;
        return NULL;
    }
    void *p = calloc(1, size);
    assert(p != NULL);
    mock_live_allocs++;
    return p;
}

void kvfree(const void *addr)
{
    mock_kvfree_calls++;
    mock_last_freed = addr;
    if (!addr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)addr);
}

static void test_rom_buffer(void)
{
    /* Zero bytes rejected before kvzalloc. */
    assert(nv_rs_rom_buffer_alloc(0) == NULL);
    assert(mock_kvzalloc_calls == 0);

    /* Values above u32::MAX rejected before kvzalloc on 64-bit hosts. */
    if (sizeof(size_t) > 4) {
        assert(nv_rs_rom_buffer_alloc((size_t)0x100000000ULL) == NULL);
        assert(mock_kvzalloc_calls == 0);
        assert(nv_rs_rom_buffer_alloc((size_t)0x200000000ULL) == NULL);
        assert(mock_kvzalloc_calls == 0);
    }

    /* Exact u32::MAX passes bounds check and reaches kvzalloc with GFP_KERNEL. */
    mock_fail_next = 1;
    assert(nv_rs_rom_buffer_alloc((size_t)0xffffffffULL) == NULL);
    assert(mock_kvzalloc_calls == 1);
    assert(mock_last_size == (size_t)0xffffffffULL);
    assert(mock_last_flags == GFP_KERNEL);
    assert(mock_live_allocs == 0);

    /* Valid allocation returns zero-filled storage and frees cleanly. */
    unsigned char *buf = (unsigned char *)nv_rs_rom_buffer_alloc(256);
    assert(buf != NULL);
    assert(mock_kvzalloc_calls == 2);
    assert(mock_last_size == 256);
    assert(mock_last_flags == GFP_KERNEL);
    for (size_t i = 0; i < 256; i++)
        assert(buf[i] == 0);

    nv_rs_rom_buffer_free(buf);
    assert(mock_kvfree_calls == 1 && mock_last_freed == buf && mock_live_allocs == 0);

    /* Freeing NULL forwards cleanly without crashing. */
    nv_rs_rom_buffer_free(NULL);
    assert(mock_kvfree_calls == 2 && mock_last_freed == NULL && mock_live_allocs == 0);
}

static void test_memory_copy(void)
{
    unsigned char src[16];
    unsigned char dst[20];
    for (size_t i = 0; i < sizeof(src); i++)
        src[i] = (unsigned char)(0x10U + i);
    memset(dst, 0xAA, sizeof(dst));

    /* Zero-length copy leaves destination untouched. */
    nv_rs_copy_owned(dst + 2, src, 0);
    for (size_t i = 0; i < sizeof(dst); i++)
        assert(dst[i] == 0xAA);

    /* Exact copy preserves surrounding guard bytes. */
    nv_rs_copy_owned(dst + 2, src, sizeof(src));
    assert(dst[0] == 0xAA && dst[1] == 0xAA);
    assert(memcmp(dst + 2, src, sizeof(src)) == 0);
    assert(dst[18] == 0xAA && dst[19] == 0xAA);
}

int main(void)
{
    test_rom_buffer();
    test_memory_copy();
    puts("rom_buffer and memory_copy host tests: ok");
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class RomBufferAndMemoryCopyHostTests(unittest.TestCase):
    def test_rom_buffer_and_memory_copy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            for name, content in (
                ("types.h", MOCK_TYPES_H),
                ("slab.h", MOCK_SLAB_H),
                ("mm.h", MOCK_MM_H),
                ("string.h", MOCK_STRING_H),
            ):
                (inc / name).write_text(content, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / "rom_buffer_memory_copy_test"

            compile_res = subprocess.run(
                [
                    "cc",
                    "-std=c11",
                    "-O2",
                    "-UNDEBUG",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wmissing-prototypes",
                    "-Wstrict-prototypes",
                    "-I",
                    str(root / "include"),
                    "-I",
                    str(KERNEL_NVIDIA),
                    str(KERNEL_NVIDIA / "rom_buffer.c"),
                    str(KERNEL_NVIDIA / "memory_copy.c"),
                    str(main_c),
                    "-o",
                    str(exe),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\n{compile_res.stderr}",
            )

            run_res = subprocess.run(
                [str(exe)],
                capture_output=True,
                text=True,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(
                run_res.returncode,
                0,
                f"test binary failed:\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
            )
            self.assertIn("rom_buffer and memory_copy host tests: ok", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
