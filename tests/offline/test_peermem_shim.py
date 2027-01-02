#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia-peermem/nvidia_rs_peermem.c."""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
PEERMEM_DIR = REPO_ROOT / "kernel-open/nvidia-peermem"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <errno.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint64_t phys_addr_t;
struct list_head {
    struct list_head *next;
    struct list_head *prev;
};
#endif
"""

MOCK_PCI_H = r"""
#ifndef MOCK_LINUX_PCI_H
#define MOCK_LINUX_PCI_H
struct pci_dev {
    int dummy;
};
#endif
"""

MOCK_MODULE_H = r"""
#ifndef MOCK_LINUX_MODULE_H
#define MOCK_LINUX_MODULE_H
#include <linux/types.h>

#define __init
#define __exit

void mock_pr_info(const char *fmt, ...);
#define pr_info(...) mock_pr_info(__VA_ARGS__)

int mock_invoke_module_init(void);
void mock_invoke_module_exit(void);
void mock_set_peer_mem_enable(bool value);

#define module_param(name, type, perm) \
    void mock_set_##name(type value) { (name) = value; }
#define MODULE_PARM_DESC(name, desc)
#define EXPORT_SYMBOL(sym)
#define module_init(fn) \
    int mock_invoke_module_init(void) { return (fn)(); }
#define module_exit(fn) \
    void mock_invoke_module_exit(void) { (fn)(); }
#define MODULE_LICENSE(x)
#define MODULE_DESCRIPTION(x)
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <linux/module.h>
#include <linux/pci.h>
#include "dmabuf_p2p.h"

int nv_rs_peermem_acquire_bar1(struct pci_dev *pdev,
                               u64 bar1_offset,
                               u64 length,
                               struct nv_rs_p2p_page_table **out_pt);
int nv_rs_peermem_release_bar1(struct nv_rs_p2p_page_table *pt);

static int mock_pr_info_calls = 0;
static int mock_get_calls = 0;
static struct pci_dev *mock_last_pdev = NULL;
static u64 mock_last_offset = 0;
static u64 mock_last_length = 0;
static struct nv_rs_p2p_page_table **mock_last_out_pt = NULL;
static int mock_get_rc = 0;
static struct nv_rs_p2p_page_table mock_pt_instance;

static int mock_put_calls = 0;
static struct nv_rs_p2p_page_table *mock_last_put_pt = NULL;
static int mock_put_rc = 0;

void mock_pr_info(const char *fmt, ...)
{
    va_list ap;
    assert(fmt != NULL);
    va_start(ap, fmt);
    va_end(ap);
    mock_pr_info_calls++;
}

int nv_rs_p2p_get_pages(struct pci_dev *pdev,
                        u64 bar1_offset,
                        u64 length,
                        struct nv_rs_p2p_page_table **out_pt)
{
    mock_get_calls++;
    mock_last_pdev = pdev;
    mock_last_offset = bar1_offset;
    mock_last_length = length;
    mock_last_out_pt = out_pt;
    if (out_pt && mock_get_rc == 0)
        *out_pt = &mock_pt_instance;
    return mock_get_rc;
}

int nv_rs_p2p_put_pages(struct nv_rs_p2p_page_table *pt)
{
    mock_put_calls++;
    mock_last_put_pt = pt;
    return mock_put_rc;
}

int main(void)
{
    struct pci_dev dev = { .dummy = 42 };
    struct nv_rs_p2p_page_table *pt = NULL;

    /* Default peer_mem_enable=true: init/exit succeed and log pr_info. */
    assert(mock_invoke_module_init() == 0);
    assert(mock_pr_info_calls == 1);

    /* Acquire forwards exact arguments and return code when enabled. */
    mock_get_rc = 0;
    assert(nv_rs_peermem_acquire_bar1(&dev, 0x20000ULL, 0x40000ULL, &pt) == 0);
    assert(mock_get_calls == 1);
    assert(mock_last_pdev == &dev);
    assert(mock_last_offset == 0x20000ULL);
    assert(mock_last_length == 0x40000ULL);
    assert(mock_last_out_pt == &pt);
    assert(pt == &mock_pt_instance);

    /* Propagates underlying errors from nv_rs_p2p_get_pages. */
    mock_get_rc = -EINVAL;
    assert(nv_rs_peermem_acquire_bar1(&dev, 0x1000ULL, 0ULL, &pt) == -EINVAL);
    assert(mock_get_calls == 2);

    /* Release forwards pt and return code. */
    mock_put_rc = 0;
    assert(nv_rs_peermem_release_bar1(pt) == 0);
    assert(mock_put_calls == 1);
    assert(mock_last_put_pt == &mock_pt_instance);

    /* Disabling peer_mem_enable rejects acquire with -EPERM without calling get_pages,
     * while release still forwards to put_pages so existing mappings can clean up. */
    mock_set_peer_mem_enable(false);
    assert(mock_invoke_module_init() == 0);
    assert(mock_pr_info_calls == 2);

    assert(nv_rs_peermem_acquire_bar1(&dev, 0x20000ULL, 0x40000ULL, &pt) == -EPERM);
    assert(mock_get_calls == 2);

    mock_put_rc = -ENOENT;
    assert(nv_rs_peermem_release_bar1(&mock_pt_instance) == -ENOENT);
    assert(mock_put_calls == 2);
    assert(mock_last_put_pt == &mock_pt_instance);

    mock_invoke_module_exit();
    assert(mock_pr_info_calls == 3);

    puts("nvidia_rs_peermem host tests: ok");
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class PeermemShimHostTests(unittest.TestCase):
    def test_peermem_shim_behavior(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            (inc / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
            (inc / "mm_types.h").write_text(
                "#ifndef MOCK_LINUX_MM_TYPES_H\n#define MOCK_LINUX_MM_TYPES_H\n"
                "typedef long long loff_t;\n"
                "typedef unsigned int vm_fault_t;\n"
                "struct mm_struct;\n#endif\n",
                encoding="utf-8",
            )
            (inc / "list.h").write_text(
                "#ifndef MOCK_LINUX_LIST_H\n#define MOCK_LINUX_LIST_H\n"
                "#include <linux/types.h>\n#endif\n",
                encoding="utf-8",
            )
            (inc / "pci.h").write_text(MOCK_PCI_H, encoding="utf-8")
            (inc / "module.h").write_text(MOCK_MODULE_H, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / "peermem_shim_test"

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
                    str(REPO_ROOT / "kernel-open/nvidia"),
                    str(PEERMEM_DIR / "nvidia_rs_peermem.c"),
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
            self.assertIn("nvidia_rs_peermem host tests: ok", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
