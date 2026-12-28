#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/modeset_bridge/modeset_bridge.c
under both NV_RS_MODESET_INTERFACE=580 and NV_RS_MODESET_INTERFACE=615."""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
MODESET_BRIDGE_DIR = REPO_ROOT / "kernel-open/modeset_bridge"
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
#endif
"""

MOCK_MODULE_H = r"""
#ifndef MOCK_LINUX_MODULE_H
#define MOCK_LINUX_MODULE_H
#include <linux/types.h>

#define __init
#define __exit

void mock_pr_info(const char *fmt, ...);
void mock_pr_err(const char *fmt, ...);
#define pr_info(...) mock_pr_info(__VA_ARGS__)
#define pr_err(...) mock_pr_err(__VA_ARGS__)

int mock_invoke_module_init(void);
void mock_invoke_module_exit(void);
void mock_set_debug_trace(bool value);

#define module_param(name, type, perm) \
    void mock_set_##name(type value) { (name) = value; }
#define MODULE_PARM_DESC(name, desc)
#define EXPORT_SYMBOL(sym)
#define module_init(fn) \
    int mock_invoke_module_init(void) { return (fn)(); }
#define module_exit(fn) \
    void mock_invoke_module_exit(void) { (fn)(); }
#define MODULE_LICENSE(x)
#define MODULE_VERSION(x)
#define MODULE_DESCRIPTION(x)
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <linux/module.h>
#include "nv_modeset_abi.h"

/* External symbols expected by modeset_bridge.c */
u32 nv_rs_modeset_get_rm_ops_form(void *rm_ops, u32 form);
int nv_rs_modeset_alloc_stack(void **sp);
void nv_rs_modeset_free_stack(void *sp);
u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
int nv_rs_modeset_open_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
void nv_rs_modeset_close_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
void nv_rs_modeset_op(void *sp, void *ops_cmd);
int nv_rs_modeset_set_callbacks(const void *cb);
u32 nv_rs_modeset_interface(void);

static int mock_pr_info_calls = 0;
static int mock_pr_err_calls = 0;

static u32 mock_iface = NV_RS_MODESET_INTERFACE;
static u32 mock_get_ops_status = 0;
static void *mock_last_get_ops_ptr = NULL;
static u32 mock_last_get_ops_form = 0;

static void **mock_last_alloc_sp = NULL;
static int mock_alloc_rc = 0;
static void *mock_last_free_sp = NULL;

static void *mock_last_enum_ptr = NULL;
static u32 mock_enum_count = 3;

static u32 mock_last_open_gpu = 0;
static void *mock_last_open_sp = NULL;
static u8 mock_last_open_reset_aware = 0xff;
static int mock_open_rc = 0;

static u32 mock_last_close_gpu = 0;
static void *mock_last_close_sp = NULL;
static u8 mock_last_close_reset_aware = 0xff;

static int mock_op_calls = 0;
static void *mock_last_op_sp = NULL;
static void *mock_last_op_cmd = NULL;

static const void *mock_last_cb = NULL;
static int mock_cb_rc = 0;

void mock_pr_info(const char *fmt, ...)
{
    va_list ap;
    assert(fmt != NULL);
    va_start(ap, fmt);
    va_end(ap);
    mock_pr_info_calls++;
}

void mock_pr_err(const char *fmt, ...)
{
    va_list ap;
    assert(fmt != NULL);
    va_start(ap, fmt);
    va_end(ap);
    mock_pr_err_calls++;
}

u32 nv_rs_modeset_interface(void)
{
    return mock_iface;
}

u32 nv_rs_modeset_get_rm_ops_form(void *rm_ops, u32 form)
{
    mock_last_get_ops_ptr = rm_ops;
    mock_last_get_ops_form = form;
    return mock_get_ops_status;
}

int nv_rs_modeset_alloc_stack(void **sp)
{
    mock_last_alloc_sp = sp;
    if (sp && mock_alloc_rc == 0)
        *sp = (void *)(uintptr_t)0xCAFE0000UL;
    return mock_alloc_rc;
}

void nv_rs_modeset_free_stack(void *sp)
{
    mock_last_free_sp = sp;
}

u32 nv_rs_modeset_enumerate_gpus(void *gpu_info)
{
    mock_last_enum_ptr = gpu_info;
    return mock_enum_count;
}

int nv_rs_modeset_open_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware)
{
    mock_last_open_gpu = gpu_id;
    mock_last_open_sp = sp;
    mock_last_open_reset_aware = reset_aware;
    return mock_open_rc;
}

void nv_rs_modeset_close_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware)
{
    mock_last_close_gpu = gpu_id;
    mock_last_close_sp = sp;
    mock_last_close_reset_aware = reset_aware;
}

void nv_rs_modeset_op(void *sp, void *ops_cmd)
{
    mock_op_calls++;
    mock_last_op_sp = sp;
    mock_last_op_cmd = ops_cmd;
}

int nv_rs_modeset_set_callbacks(const void *cb)
{
    mock_last_cb = cb;
    return mock_cb_rc;
}

static void test_module_init_and_exit(void)
{
    mock_pr_info_calls = 0;
    mock_pr_err_calls = 0;

    /* Mismatched interface is rejected with -EINVAL and logs pr_err. */
    mock_iface = (NV_RS_MODESET_INTERFACE == 580) ? 615U : 580U;
    assert(mock_invoke_module_init() == -EINVAL);
    assert(mock_pr_err_calls == 1);
    assert(mock_pr_info_calls == 0);

    /* Matching interface loads cleanly and logs pr_info. */
    mock_iface = NV_RS_MODESET_INTERFACE;
    assert(mock_invoke_module_init() == 0);
    assert(mock_pr_info_calls == 1);

    mock_invoke_module_exit();
    assert(mock_pr_info_calls == 2);
}

static void test_get_rm_ops_and_forwarding(void)
{
    nvidia_modeset_rm_ops_t ops;
    unsigned char original_ops[sizeof(ops)];
    memset(&ops, 0xa5, sizeof(ops));
    memcpy(original_ops, &ops, sizeof(ops));
    mock_set_debug_trace(false);
    mock_pr_info_calls = 0;

    /* Non-zero status leaves rm_ops untouched. */
    mock_get_ops_status = 0x56U;
    assert(nvidia_get_rm_ops(&ops) == 0x56U);
    assert(mock_last_get_ops_ptr == &ops);
    assert(mock_last_get_ops_form == NV_RS_MODESET_INTERFACE);
    assert(memcmp(&ops, original_ops, sizeof(ops)) == 0);

    /* NULL rm_ops with status == 0 does not crash. */
    mock_get_ops_status = 0;
    assert(nvidia_get_rm_ops(NULL) == 0);
    assert(mock_last_get_ops_ptr == NULL);
    assert(mock_last_get_ops_form == NV_RS_MODESET_INTERFACE);

    /* Success populates all 7 bridge function pointers. */
    assert(nvidia_get_rm_ops(&ops) == 0);
    assert(ops.alloc_stack != NULL);
    assert(ops.free_stack != NULL);
    assert(ops.enumerate_gpus != NULL);
    assert(ops.open_gpu != NULL);
    assert(ops.close_gpu != NULL);
    assert(ops.op != NULL);
    assert(ops.set_callbacks != NULL);
    assert(mock_pr_info_calls == 0);

    /* alloc_stack / free_stack */
    nvidia_modeset_stack_ptr sp = NULL;
    mock_alloc_rc = 0;
    assert(ops.alloc_stack(&sp) == 0);
    assert(mock_last_alloc_sp == (void **)&sp);
    assert(sp == (nvidia_modeset_stack_ptr)(uintptr_t)0xCAFE0000UL);
    ops.free_stack(sp);
    assert(mock_last_free_sp == (void *)sp);

    /* enumerate_gpus */
    nv_gpu_info_t info;
    memset(&info, 0, sizeof(info));
#if NV_RS_MODESET_INTERFACE == 615
    info.is_soc_disp = 1;
#endif
    mock_enum_count = 4;
    assert(ops.enumerate_gpus(&info) == 4U);
    assert(mock_last_enum_ptr == &info);

    /* open_gpu / close_gpu ABI parity */
    mock_open_rc = -19;
#if NV_RS_MODESET_INTERFACE == 615
    assert(ops.open_gpu(0x1234U, sp, 1) == -19);
    assert(mock_last_open_gpu == 0x1234U && mock_last_open_sp == (void *)sp && mock_last_open_reset_aware == 1);
    assert(ops.open_gpu(0x5678U, sp, 0) == -19);
    assert(mock_last_open_gpu == 0x5678U && mock_last_open_reset_aware == 0);
    ops.close_gpu(0x1234U, sp, 1);
    assert(mock_last_close_gpu == 0x1234U && mock_last_close_sp == (void *)sp && mock_last_close_reset_aware == 1);
    ops.close_gpu(0x5678U, sp, 0);
    assert(mock_last_close_gpu == 0x5678U && mock_last_close_reset_aware == 0);
#else
    assert(ops.open_gpu(0x1234U, sp) == -19);
    assert(mock_last_open_gpu == 0x1234U && mock_last_open_sp == (void *)sp && mock_last_open_reset_aware == NV_FALSE);
    ops.close_gpu(0x1234U, sp);
    assert(mock_last_close_gpu == 0x1234U && mock_last_close_sp == (void *)sp && mock_last_close_reset_aware == NV_FALSE);
#endif

    /* set_callbacks */
    nvidia_modeset_callbacks_t cb;
    memset(&cb, 0, sizeof(cb));
    mock_cb_rc = 7;
    assert(ops.set_callbacks(&cb) == 7);
    assert(mock_last_cb == &cb);
    assert(mock_pr_info_calls == 0);

    /* Normal mode forwards commands and NULL without logging. */
    u32 untraced_cmd[16] = { NV_RM_KERNEL_OP_ALLOC };
    mock_op_calls = 0;
    ops.op(sp, untraced_cmd);
    assert(mock_op_calls == 1 && mock_last_op_sp == (void *)sp);
    assert(mock_last_op_cmd == untraced_cmd);
    ops.op(sp, NULL);
    assert(mock_op_calls == 2 && mock_last_op_sp == (void *)sp);
    assert(mock_last_op_cmd == NULL);
    assert(mock_pr_info_calls == 0);

    /* debug_trace=true logs every traced wrapper and every op arm safely. */
    mock_set_debug_trace(true);
    assert(nvidia_get_rm_ops(&ops) == 0);
    assert(ops.enumerate_gpus(&info) == 4U);
#if NV_RS_MODESET_INTERFACE == 615
    assert(ops.open_gpu(0x1U, sp, 1) == -19);
    ops.close_gpu(0x1U, sp, 1);
#else
    assert(ops.open_gpu(0x1U, sp) == -19);
    ops.close_gpu(0x1U, sp);
#endif
    assert(ops.set_callbacks(&cb) == 7);
    int before_ops_info = mock_pr_info_calls;
    assert(before_ops_info == 5);

    /* NULL ops_cmd forwards to nv_rs_modeset_op without logging. */
    mock_op_calls = 0;
    ops.op(sp, NULL);
    assert(mock_op_calls == 1 && mock_last_op_cmd == NULL);
    assert(mock_pr_info_calls == before_ops_info);

    static const u32 opcodes[] = {
        NV_RM_KERNEL_OP_ALLOC,
        NV_RM_KERNEL_OP_CONTROL,
        NV_RM_KERNEL_OP_FREE,
        NV_RM_KERNEL_OP_ALLOC_MEMORY,
        NV_RM_KERNEL_OP_VID_HEAP_CONTROL,
        NV_RM_KERNEL_OP_MAP_MEMORY,
        NV_RM_KERNEL_OP_UNMAP_MEMORY,
        NV_RM_KERNEL_OP_MAP_MEMORY_DMA,
        NV_RM_KERNEL_OP_UNMAP_MEMORY_DMA,
        NV_RM_KERNEL_OP_DUP_OBJECT,
        0xDEADU,
    };
    u32 cmd_buf[16];
    for (size_t i = 0; i < sizeof(opcodes) / sizeof(opcodes[0]); i++) {
        memset(cmd_buf, 0, sizeof(cmd_buf));
        cmd_buf[0] = opcodes[i];
        cmd_buf[2 + 3] = NV_RM_DISP_CLASS_COMMON; /* hClass for ALLOC */
        cmd_buf[2 + 2] = NV0073_CTRL_DP_SET_STREAM_CONFIG; /* cmd for CONTROL */
        ops.op(sp, cmd_buf);
        assert(mock_last_op_sp == (void *)sp);
        assert(mock_last_op_cmd == cmd_buf);
    }
    assert(mock_op_calls == 1 + (int)(sizeof(opcodes) / sizeof(opcodes[0])));
    assert(mock_pr_info_calls == before_ops_info + (int)(sizeof(opcodes) / sizeof(opcodes[0])));
}

int main(void)
{
    test_module_init_and_exit();
    test_get_rm_ops_and_forwarding();
    printf("modeset_bridge host tests (%u): ok\n", (unsigned int)NV_RS_MODESET_INTERFACE);
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class ModesetBridgeHostTests(unittest.TestCase):
    def _run_for_interface(self, iface: int, release: str) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            (inc / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
            (inc / "module.h").write_text(MOCK_MODULE_H, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / f"modeset_bridge_test_{iface}"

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
                    f"-DNV_RS_MODESET_INTERFACE={iface}",
                    f'-DNV_RS_MODESET_RELEASE="{release}"',
                    "-I",
                    str(root / "include"),
                    "-I",
                    str(MODESET_BRIDGE_DIR),
                    str(MODESET_BRIDGE_DIR / "modeset_bridge.c"),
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
                f"compile failed for interface {iface}:\n{compile_res.stderr}",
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
                f"test binary failed for interface {iface}:\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
            )
            self.assertIn(f"modeset_bridge host tests ({iface}): ok", run_res.stdout)

    def test_modeset_bridge_580_interface(self) -> None:
        self._run_for_interface(580, "580.178.04")

    def test_modeset_bridge_615_interface(self) -> None:
        self._run_for_interface(615, "615.71.09")


if __name__ == "__main__":
    unittest.main()
