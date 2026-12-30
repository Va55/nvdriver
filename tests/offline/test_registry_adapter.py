"""Host C unit tests compiling unmodified kernel-open/nvidia/registry_adapter.c."""

from __future__ import annotations

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = ROOT / "kernel-open" / "nvidia"

MOCK_TYPES_H = r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <errno.h>
typedef uint32_t u32;
#endif
"""

MOCK_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <stddef.h>
typedef unsigned int gfp_t;
#define GFP_KERNEL 0u
void *kzalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
char *kstrdup(const char *s, gfp_t flags);
#endif
"""

MOCK_STRING_H = r"""
#ifndef MOCK_LINUX_STRING_H
#define MOCK_LINUX_STRING_H
#include <string.h>
#include <strings.h>
#endif
"""

MOCK_CTYPE_H = r"""
#ifndef MOCK_LINUX_CTYPE_H
#define MOCK_LINUX_CTYPE_H
#include <ctype.h>
#endif
"""

MOCK_MODULE_H = r"""
#ifndef MOCK_LINUX_MODULE_H
#define MOCK_LINUX_MODULE_H
#define MODULE_PARM_DESC(var, desc)
#endif
"""

MOCK_MODULEPARAM_H = r"""
#ifndef MOCK_LINUX_MODULEPARAM_H
#define MOCK_LINUX_MODULEPARAM_H
#define module_param_named(name, value, type, perm)
#endif
"""

MOCK_KERNEL_H = r"""
#ifndef MOCK_LINUX_KERNEL_H
#define MOCK_LINUX_KERNEL_H
#endif
"""

HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static bool mock_process_ctx = true;
static int mock_alloc_fail_at = 0;
static int mock_alloc_calls = 0;
static int mock_live_allocs = 0;

bool nv_rs_clock_store_process_context(void);
bool nv_rs_clock_store_process_context(void)
{
    return mock_process_ctx;
}

static bool mock_alloc_should_fail(void)
{
    mock_alloc_calls++;
    return mock_alloc_fail_at > 0 && mock_alloc_calls == mock_alloc_fail_at;
}

void *kzalloc(size_t size, unsigned int flags);
void *kzalloc(size_t size, unsigned int flags)
{
    void *p;
    (void)flags;
    if (mock_alloc_should_fail())
        return NULL;
    p = calloc(1, size ? size : 1);
    if (p)
        mock_live_allocs++;
    return p;
}

char *kstrdup(const char *s, unsigned int flags);
char *kstrdup(const char *s, unsigned int flags)
{
    size_t len;
    char *copy;
    (void)flags;
    if (!s)
        return NULL;
    if (mock_alloc_should_fail())
        return NULL;
    len = strlen(s) + 1;
    copy = malloc(len);
    if (!copy)
        return NULL;
    memcpy(copy, s, len);
    mock_live_allocs++;
    return copy;
}

void kfree(const void *ptr);
void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

#include "registry_adapter.c"

static void reset_mocks(void)
{
    mock_process_ctx = true;
    mock_alloc_fail_at = 0;
    mock_alloc_calls = 0;
    registry_dwords = NULL;
    registry_dwords_per_device = NULL;
    enable_msi = 1;
}

static void test_msi_options(void)
{
    const char *g = (const char *)0x1;
    const char *pd = (const char *)0x2;

    reset_mocks();
    assert(nv_rs_registry_msi_options(&g, &pd) == 1);
    assert(g == NULL && pd == NULL);

    registry_dwords = "Foo=1";
    registry_dwords_per_device = "pci=0000:01:00.0;Bar=2";
    enable_msi = 0;
    assert(nv_rs_registry_msi_options(&g, &pd) == 0);
    assert(strcmp(g, "Foo=1") == 0);
    assert(strcmp(pd, "pci=0000:01:00.0;Bar=2") == 0);
    assert(nv_rs_registry_msi_options(NULL, NULL) == 0);
}

static void test_open_and_option_parsing(void)
{
    struct nv_rs_registry *reg = NULL;
    u32 st = 0xdeadbeef, val = 0x12345678;

    reset_mocks();
    assert(nv_rs_registry_open(NULL) == -EINVAL);
    assert(nv_rs_registry_close(NULL) == 0);

    mock_process_ctx = false;
    assert(nv_rs_registry_open(&reg) == -EWOULDBLOCK);
    assert(reg == NULL);
    mock_process_ctx = true;

    /* OOM on context allocation */
    mock_alloc_fail_at = 1;
    assert(nv_rs_registry_open(&reg) == -ENOMEM);
    assert(reg == NULL && mock_live_allocs == 0);
    mock_alloc_fail_at = 0;
    mock_alloc_calls = 0;

    /* Complex option string: spaces, decimal, octal, hex, 32-bit wrap, prefix, bad tokens */
    registry_dwords =
        " DecKey = 42 ; OctKey = 077 ; HexKey = 0x1aF ; UpperHex = 0XdeadBEEF ; "
        "WrapKey = 0x100000005 ; PrefixKey = 99xyz ; ZeroKey = 0 ; "
        "NoEquals ; =EmptyKey ; EmptyVal= ; Double=1=2 ; BadHex=0xzz ; ";
    assert(nv_rs_registry_open(&reg) == 0);
    assert(reg != NULL);

    assert(nv_rs_registry_read(reg, "deckey", &st, &val) == 0 && st == 0 && val == 42);
    assert(nv_rs_registry_read(reg, "OCTKEY", &st, &val) == 0 && st == 0 && val == 077);
    assert(nv_rs_registry_read(reg, "hexkey", &st, &val) == 0 && st == 0 && val == 0x1af);
    assert(nv_rs_registry_read(reg, "upperhex", &st, &val) == 0 && st == 0 && val == 0xdeadbeefu);
    assert(nv_rs_registry_read(reg, "wrapkey", &st, &val) == 0 && st == 0 && val == 5);
    assert(nv_rs_registry_read(reg, "prefixkey", &st, &val) == 0 && st == 0 && val == 99);
    assert(nv_rs_registry_read(reg, "zerokey", &st, &val) == 0 && st == 0 && val == 0);
    assert(nv_rs_registry_read(reg, "badhex", &st, &val) == 0 && st == 0 && val == 0);

    val = 0x77777777;
    assert(nv_rs_registry_read(reg, "NoEquals", &st, &val) == 0 && st == 0xffff && val == 0x77777777);
    assert(nv_rs_registry_read(reg, "EmptyVal", &st, &val) == 0 && st == 0xffff && val == 0x77777777);
    assert(nv_rs_registry_read(reg, "Double", &st, &val) == 0 && st == 0xffff && val == 0x77777777);

    /* Non-process context blocks close without leaking */
    mock_process_ctx = false;
    assert(nv_rs_registry_close(reg) == -EWOULDBLOCK);
    mock_process_ctx = true;
    assert(nv_rs_registry_close(reg) == 0);
    assert(mock_live_allocs == 0);

    /* OOM during load_options (kstrdup and later entry allocs) must free context cleanly */
    for (int fail = 2; fail <= 8; fail++) {
        reset_mocks();
        registry_dwords = "A=1;B=2";
        mock_alloc_fail_at = fail;
        reg = (struct nv_rs_registry *)0x1;
        assert(nv_rs_registry_open(&reg) == -ENOMEM);
        assert(reg == NULL);
        assert(mock_live_allocs == 0);
    }
}

static void test_write_and_read_dword_binary(void)
{
    struct nv_rs_registry *reg = NULL;
    u32 st = 0, val = 0x55555555;
    u32 d1 = 0x11223344, d2 = 0xaabbccdd;
    unsigned char bin6[6] = {0x78, 0x56, 0x34, 0x12, 0xee, 0xff};
    unsigned char bin2[2] = {0xaa, 0xbb};

    reset_mocks();
    assert(nv_rs_registry_open(&reg) == 0);

    /* Argument validation */
    assert(nv_rs_registry_write(NULL, false, "k", 1, &d1, 4) == -EINVAL);
    assert(nv_rs_registry_write(reg, false, NULL, 1, &d1, 4) == -EINVAL);
    assert(nv_rs_registry_write(reg, false, "k", 1, NULL, 4) == -EINVAL);
    assert(nv_rs_registry_write(reg, false, "k", 0, &d1, 4) == -EINVAL);
    assert(nv_rs_registry_write(reg, false, "k", 4, &d1, 4) == -EINVAL);
    assert(nv_rs_registry_write(reg, false, "k", 1, &d1, 2) == -EINVAL);

    mock_process_ctx = false;
    assert(nv_rs_registry_write(reg, false, "k", 1, &d1, 4) == -EWOULDBLOCK);
    assert(nv_rs_registry_read(reg, "k", &st, &val) == -EWOULDBLOCK);
    mock_process_ctx = true;

    assert(nv_rs_registry_read(NULL, "k", &st, &val) == -EINVAL);
    assert(nv_rs_registry_read(reg, "k", NULL, &val) == -EINVAL);
    assert(nv_rs_registry_read(reg, NULL, &st, &val) == 0 && st == 0x1f && val == 0x55555555);
    assert(nv_rs_registry_read(reg, "k", &st, NULL) == 0 && st == 0x1f);

    /* Global vs local override and overwrite */
    assert(nv_rs_registry_write(reg, false, "MyKey", 1, &d1, 4) == 0);
    assert(nv_rs_registry_read(reg, "mykey", &st, &val) == 0 && st == 0 && val == d1);

    assert(nv_rs_registry_write(reg, true, "MYKEY", 1, &d2, 4) == 0);
    assert(nv_rs_registry_read(reg, "MyKey", &st, &val) == 0 && st == 0 && val == d2);

    d2 = 0x01020304;
    assert(nv_rs_registry_write(reg, true, "mykey", 1, &d2, 4) == 0);
    assert(nv_rs_registry_read(reg, "MYKEY", &st, &val) == 0 && st == 0 && val == d2);

    /* A subsequent global write must not override an existing local entry */
    uint32_t d3 = 0x99887766u;
    assert(nv_rs_registry_write(reg, false, "MyKey", 1, &d3, 4) == 0);
    assert(nv_rs_registry_read(reg, "MYKEY", &st, &val) == 0 && st == 0 && val == d2);

    /* Type-2 binary fallback (local before global, >= 4 bytes succeeds, < 4 fails with 0xffff) */
    assert(nv_rs_registry_write(reg, false, "BinKey", 2, bin6, sizeof(bin6)) == 0);
    assert(nv_rs_registry_read(reg, "binkey", &st, &val) == 0 && st == 0 && val == 0x12345678u);

    /* Short local binary shadows global binary and returns 0xffff without modifying val */
    val = 0xfeedfaceu;
    assert(nv_rs_registry_write(reg, true, "BinKey", 2, bin2, sizeof(bin2)) == 0);
    assert(nv_rs_registry_read(reg, "BinKey", &st, &val) == 0 && st == 0xffff && val == 0xfeedfaceu);

    /* Zero-byte binary write allowed with NULL data */
    assert(nv_rs_registry_write(reg, false, "EmptyBin", 2, NULL, 0) == 0);
    assert(nv_rs_registry_read(reg, "EmptyBin", &st, &val) == 0 && st == 0xffff && val == 0xfeedfaceu);

    /* OOM paths in write (copy, entry, key) leave zero leaks */
    for (int step = 1; step <= 3; step++) {
        int before = mock_live_allocs;
        mock_alloc_calls = 0;
        mock_alloc_fail_at = step;
        assert(nv_rs_registry_write(reg, false, "OomKey", 1, &d1, 4) == -ENOMEM);
        assert(mock_live_allocs == before);
    }
    mock_alloc_fail_at = 0;

    assert(nv_rs_registry_close(reg) == 0);
    assert(mock_live_allocs == 0);
}

static void test_read_string(void)
{
    struct nv_rs_registry *reg = NULL;
    u32 st = 0, len = 0;
    unsigned char buf[16];
    const unsigned char payload_global[6] = {'a', 'b', '\0', 'c', 'd', '\0'};
    const unsigned char payload_local[4] = {'x', 'y', 'z', '\0'};

    reset_mocks();
    assert(nv_rs_registry_open(&reg) == 0);

    assert(nv_rs_registry_read_string(NULL, "s", &st, buf, &len) == -EINVAL);
    assert(nv_rs_registry_read_string(reg, "s", NULL, buf, &len) == -EINVAL);

    mock_process_ctx = false;
    assert(nv_rs_registry_read_string(reg, "s", &st, buf, &len) == -EWOULDBLOCK);
    mock_process_ctx = true;

    assert(nv_rs_registry_read_string(reg, NULL, &st, buf, &len) == 0 && st == 0x1f);
    assert(nv_rs_registry_read_string(reg, "s", &st, NULL, &len) == 0 && st == 0x1f);
    assert(nv_rs_registry_read_string(reg, "s", &st, buf, NULL) == 0 && st == 0x1f);

    /* Missing key clears *bytes and buf[0] when available > 0 */
    memset(buf, 0xaa, sizeof(buf));
    len = sizeof(buf);
    assert(nv_rs_registry_read_string(reg, "Missing", &st, buf, &len) == 0);
    assert(st == 0xffff && len == 0 && buf[0] == 0 && buf[1] == 0xaa);

    /* Available == 0 does not touch buf[0] */
    memset(buf, 0xbb, sizeof(buf));
    len = 0;
    assert(nv_rs_registry_read_string(reg, "Missing", &st, buf, &len) == 0);
    assert(st == 0xffff && len == 0 && buf[0] == 0xbb);

    /* Global string with embedded NUL */
    assert(nv_rs_registry_write(reg, false, "StrKey", 3, payload_global, sizeof(payload_global)) == 0);

    /* Short buffer returns 0x3a and clears len and buf[0] */
    memset(buf, 0xcc, sizeof(buf));
    len = 4;
    assert(nv_rs_registry_read_string(reg, "strkey", &st, buf, &len) == 0);
    assert(st == 0x3a && len == 0 && buf[0] == 0);

    /* Exact buffer succeeds and preserves embedded NUL */
    memset(buf, 0xdd, sizeof(buf));
    len = 6;
    assert(nv_rs_registry_read_string(reg, "STRKEY", &st, buf, &len) == 0);
    assert(st == 0 && len == 6 && memcmp(buf, payload_global, 6) == 0);

    /* Local string overrides global */
    assert(nv_rs_registry_write(reg, true, "StrKey", 3, payload_local, sizeof(payload_local)) == 0);
    len = sizeof(buf);
    assert(nv_rs_registry_read_string(reg, "strkey", &st, buf, &len) == 0);
    assert(st == 0 && len == 4 && memcmp(buf, payload_local, 4) == 0);

    /* Zero-byte string read succeeds with available == 0 */
    assert(nv_rs_registry_write(reg, false, "EmptyStr", 3, NULL, 0) == 0);
    len = 0;
    assert(nv_rs_registry_read_string(reg, "emptystr", &st, buf, &len) == 0);
    assert(st == 0 && len == 0);

    assert(nv_rs_registry_close(reg) == 0);
    assert(mock_live_allocs == 0);
}

int main(void)
{
    test_msi_options();
    test_open_and_option_parsing();
    test_write_and_read_dword_binary();
    test_read_string();
    printf("PASS registry_adapter host unit tests\n");
    return 0;
}
"""


class RegistryAdapterHostTests(unittest.TestCase):
    def test_unmodified_registry_adapter_kernel_mode(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nv-rs-registry-adapter-") as tmp:
            tmp_path = Path(tmp)
            inc = tmp_path / "include" / "linux"
            inc.mkdir(parents=True)
            (inc / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
            (inc / "slab.h").write_text(MOCK_SLAB_H, encoding="utf-8")
            (inc / "string.h").write_text(MOCK_STRING_H, encoding="utf-8")
            (inc / "ctype.h").write_text(MOCK_CTYPE_H, encoding="utf-8")
            (inc / "module.h").write_text(MOCK_MODULE_H, encoding="utf-8")
            (inc / "moduleparam.h").write_text(MOCK_MODULEPARAM_H, encoding="utf-8")
            (inc / "kernel.h").write_text(MOCK_KERNEL_H, encoding="utf-8")

            harness = tmp_path / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = tmp_path / "registry_adapter_test"

            compile_res = subprocess.run(
                [
                    "cc",
                    "-std=gnu11",
                    "-O2",
                    "-UNDEBUG",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wmissing-prototypes",
                    "-Wstrict-prototypes",
                    f"-I{tmp_path / 'include'}",
                    f"-I{KERNEL_NVIDIA}",
                    str(harness),
                    "-o",
                    str(binary),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=60,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\nstdout:\n{compile_res.stdout}\nstderr:\n{compile_res.stderr}",
            )

            run_res = subprocess.run(
                [str(binary)],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(
                run_res.returncode,
                0,
                f"binary failed:\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
            )
            self.assertIn("PASS registry_adapter host unit tests", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
