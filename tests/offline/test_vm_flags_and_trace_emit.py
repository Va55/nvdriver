#!/usr/bin/env python3
"""Host C unit tests for kernel-open/nvidia/nv_rs_vm_flags.h and kernel-open/common/nv_rs_trace_emit.h."""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_INC = ROOT / "kernel-open/nvidia"
COMMON_INC = ROOT / "kernel-open/common"
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

MOCK_LINUX_VERSION_H = r"""
#ifndef _MOCK_LINUX_VERSION_H
#define _MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + ((c) > 255 ? 255 : (c)))
#ifndef LINUX_VERSION_CODE
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 8, 0)
#endif
#endif
"""

MOCK_LINUX_MM_H = r"""
#ifndef _MOCK_LINUX_MM_H
#define _MOCK_LINUX_MM_H
#include <stdint.h>
typedef unsigned long vm_flags_t;
struct vm_area_struct {
    vm_flags_t vm_flags;
    vm_flags_t flags;
};
extern int mock_set_word_calls;
extern int mock_clear_word_calls;
extern int mock_vm_flags_set_calls;
extern int mock_vm_flags_clear_calls;
static inline void vma_flags_set_word(vm_flags_t *word, vm_flags_t f)
{
    mock_set_word_calls++;
    *word |= f;
}
static inline void vma_flags_clear_word(vm_flags_t *word, vm_flags_t f)
{
    mock_clear_word_calls++;
    *word &= ~f;
}
static inline void vm_flags_set(struct vm_area_struct *vma, vm_flags_t f)
{
    mock_vm_flags_set_calls++;
    vma->vm_flags |= f;
}
static inline void vm_flags_clear(struct vm_area_struct *vma, vm_flags_t f)
{
    mock_vm_flags_clear_calls++;
    vma->vm_flags &= ~f;
}
#endif
"""

MOCK_LINUX_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
#endif
"""

MOCK_LINUX_PRINTK_H = r"""
#ifndef _MOCK_LINUX_PRINTK_H
#define _MOCK_LINUX_PRINTK_H
#include <stdarg.h>
#include <stdio.h>
extern char mock_warn_buf[512];
extern int mock_warn_calls;
static inline void mock_pr_warn(const char *fmt, ...)
{
    va_list ap;
    mock_warn_calls++;
    va_start(ap, fmt);
    vsnprintf(mock_warn_buf, sizeof(mock_warn_buf), fmt, ap);
    va_end(ap);
}
#define pr_warn_ratelimited(...) mock_pr_warn(__VA_ARGS__)
#endif
"""

CHECK_MACRO_H = r"""
#ifndef TEST_CHECK_H
#define TEST_CHECK_H
#include <stdio.h>
#define CHECK(cond)                                                          \
    do {                                                                     \
        if (!(cond)) {                                                       \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            return 1;                                                        \
        }                                                                    \
    } while (0)
#endif
"""

VM_FLAGS_HARNESS = r"""
#include "test_check.h"
#include "nv_rs_vm_flags.h"

int mock_set_word_calls;
int mock_clear_word_calls;
int mock_vm_flags_set_calls;
int mock_vm_flags_clear_calls;

int main(void)
{
    struct vm_area_struct vma = { .vm_flags = 0x10UL, .flags = 0x20UL };

    nv_rs_vm_flags_set(&vma, 0x05UL);
#if EXPECT_MODE == 1
    CHECK(vma.flags == (0x20UL | 0x05UL));
    CHECK(vma.vm_flags == 0x10UL);
#else
    CHECK(vma.vm_flags == (0x10UL | 0x05UL));
    CHECK(vma.flags == 0x20UL);
#endif
    nv_rs_vm_flags_clear(&vma, 0x01UL);

#if EXPECT_MODE == 1
    /* vma_flags_set_word / vma_flags_clear_word path */
    CHECK(mock_set_word_calls == 1);
    CHECK(mock_clear_word_calls == 1);
    CHECK(mock_vm_flags_set_calls == 0);
    CHECK(mock_vm_flags_clear_calls == 0);
    CHECK(vma.flags == ((0x20UL | 0x05UL) & ~0x01UL));
    CHECK(vma.vm_flags == 0x10UL);
#elif EXPECT_MODE == 2
    /* vm_flags_set / vm_flags_clear path */
    CHECK(mock_set_word_calls == 0);
    CHECK(mock_clear_word_calls == 0);
    CHECK(mock_vm_flags_set_calls == 1);
    CHECK(mock_vm_flags_clear_calls == 1);
    CHECK(vma.vm_flags == ((0x10UL | 0x05UL) & ~0x01UL));
    CHECK(vma.flags == 0x20UL);
#elif EXPECT_MODE == 3
    /* Legacy direct bit-op path (< 6.3, no compat probe macros) */
    CHECK(mock_set_word_calls == 0);
    CHECK(mock_clear_word_calls == 0);
    CHECK(mock_vm_flags_set_calls == 0);
    CHECK(mock_vm_flags_clear_calls == 0);
    CHECK(vma.vm_flags == ((0x10UL | 0x05UL) & ~0x01UL));
    CHECK(vma.flags == 0x20UL);
#else
#error "unexpected EXPECT_MODE"
#endif
    return 0;
}
"""

TRACE_EMIT_KERNEL_HARNESS = r"""
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include "test_check.h"
#include "nv_rs_trace_emit.h"

char mock_warn_buf[512];
int mock_warn_calls;

static int trace_fail_calls;
static char last_module[64];
static char last_func[64];
static s64 last_value;
static u32 last_budget_ms;

void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms)
{
    trace_fail_calls++;
    snprintf(last_module, sizeof(last_module), "%s", module);
    snprintf(last_func, sizeof(last_func), "%s", func);
    last_value = value;
    last_budget_ms = budget_ms;
}

static int side_effect_count;
static int counted_rc(int v)
{
    side_effect_count++;
    return v;
}

static bool counted_bool(bool b)
{
    side_effect_count++;
    return b;
}

static int exercise_macros(void)
{
    /* NV_RS_FAIL evaluates rc once, preserves value, warns and traces. */
    side_effect_count = 0;
    mock_warn_calls = 0;
    trace_fail_calls = 0;
    int rc = NV_RS_FAIL("nvidia_rs", counted_rc(-19), "bad device %u", 7U);
    CHECK(rc == -19);
    CHECK(side_effect_count == 1);
    CHECK(mock_warn_calls == 1);
    CHECK(trace_fail_calls == 1);
    CHECK(strcmp(last_module, "nvidia_rs") == 0);
    CHECK(strcmp(last_func, "exercise_macros") == 0);
    CHECK(last_value == -19);
    CHECK(last_budget_ms == 0);
    CHECK(strstr(mock_warn_buf, "nvidia_rs: exercise_macros: bad device 7") != NULL);

    /* NV_RS_CHECK with 0 evaluates expr once and emits neither warning nor trace. */
    side_effect_count = 0;
    mock_warn_calls = 0;
    trace_fail_calls = 0;
    long st0 = NV_RS_CHECK("nvidia_rs", counted_rc(0));
    CHECK(st0 == 0);
    CHECK(side_effect_count == 1);
    CHECK(mock_warn_calls == 0);
    CHECK(trace_fail_calls == 0);

    /* NV_RS_CHECK with nonzero evaluates expr once, warns and traces. */
    side_effect_count = 0;
    last_module[0] = '\0';
    last_func[0] = '\0';
    long st1 = NV_RS_CHECK("nvidia_rs", counted_rc(-22));
    CHECK(st1 == -22);
    CHECK(side_effect_count == 1);
    CHECK(mock_warn_calls == 1);
    CHECK(trace_fail_calls == 1);
    CHECK(strcmp(last_module, "nvidia_rs") == 0);
    CHECK(strcmp(last_func, "exercise_macros") == 0);
    CHECK(last_value == -22);
    CHECK(last_budget_ms == 0);
    CHECK(strstr(mock_warn_buf, "counted_rc(-22) = -22") != NULL);

    /* NV_RS_WAIT_TIMEOUT when not expired evaluates once and stays silent. */
    side_effect_count = 0;
    mock_warn_calls = 0;
    trace_fail_calls = 0;
    bool exp0 = NV_RS_WAIT_TIMEOUT("nvidia_rs", counted_bool(false), 5000, "GR reset");
    CHECK(!exp0);
    CHECK(side_effect_count == 1);
    CHECK(mock_warn_calls == 0);
    CHECK(trace_fail_calls == 0);

    /* NV_RS_WAIT_TIMEOUT when expired evaluates once, warns with budget_ms, traces -110. */
    side_effect_count = 0;
    last_module[0] = '\0';
    last_func[0] = '\0';
    bool exp1 = NV_RS_WAIT_TIMEOUT("nvidia_rs", counted_bool(true), 2500, "PMU boot %s", "ack");
    CHECK(exp1);
    CHECK(side_effect_count == 1);
    CHECK(mock_warn_calls == 1);
    CHECK(trace_fail_calls == 1);
    CHECK(strcmp(last_module, "nvidia_rs") == 0);
    CHECK(strcmp(last_func, "exercise_macros") == 0);
    CHECK(last_value == -110);
    CHECK(last_budget_ms == 2500);
    CHECK(strstr(mock_warn_buf, "no PMU boot ack within 2500 ms") != NULL);
    return 0;
}

int main(void)
{
    return exercise_macros();
}
"""

TRACE_EMIT_HOST_HARNESS = r"""
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include "test_check.h"

typedef uint32_t u32;
typedef int64_t s64;

static char host_warn_buf[256];
static int host_warn_calls;
#define pr_warn_ratelimited(...) \
    do { host_warn_calls++; snprintf(host_warn_buf, sizeof(host_warn_buf), __VA_ARGS__); } while (0)

#include "nv_rs_trace_emit.h"

static int host_eval_count;
static int host_eval_ret(int v) { host_eval_count++; return v; }
static bool host_eval_bool(bool b) { host_eval_count++; return b; }

int main(void)
{
    nv_rs_trace_semsurf(NV_RS_SEMSURF_ATTACH, 1, 2, 3, 4, 0);
    nv_rs_trace_kms_flip(NV_RS_FLIP_DONE, 0, 1, 2, 0);
    nv_rs_trace_rm_op(1, 2, 3, 0);

    host_eval_count = 0;
    CHECK(NV_RS_FAIL("host_mod", host_eval_ret(-5), "io err") == -5);
    CHECK(host_eval_count == 1);
    CHECK(host_warn_calls == 1);
    CHECK(strstr(host_warn_buf, "host_mod: main: io err") != NULL);

    host_eval_count = 0;
    CHECK(NV_RS_CHECK("host_mod", host_eval_ret(0)) == 0);
    CHECK(host_eval_count == 1);
    CHECK(host_warn_calls == 1);

    host_eval_count = 0;
    CHECK(NV_RS_CHECK("host_mod", host_eval_ret(-19)) == -19);
    CHECK(host_eval_count == 1);
    CHECK(host_warn_calls == 2);
    CHECK(strstr(host_warn_buf, "= -19") != NULL);

    host_eval_count = 0;
    CHECK(NV_RS_WAIT_TIMEOUT("host_mod", host_eval_bool(false), 123, "reply") == false);
    CHECK(host_eval_count == 1);
    CHECK(host_warn_calls == 2);

    host_eval_count = 0;
    CHECK(NV_RS_WAIT_TIMEOUT("host_mod", host_eval_bool(true), 123, "reply") == true);
    CHECK(host_eval_count == 1);
    CHECK(host_warn_calls == 3);
    CHECK(strstr(host_warn_buf, "within 123 ms") != NULL);
    return 0;
}
"""


class VmFlagsAndTraceEmitHostTests(unittest.TestCase):
    def _write_mock_linux_headers(self, inc_dir: Path) -> None:
        linux_dir = inc_dir / "linux"
        linux_dir.mkdir(parents=True, exist_ok=True)
        (inc_dir / "test_check.h").write_text(CHECK_MACRO_H, encoding="utf-8")
        (linux_dir / "version.h").write_text(MOCK_LINUX_VERSION_H, encoding="utf-8")
        (linux_dir / "mm.h").write_text(MOCK_LINUX_MM_H, encoding="utf-8")
        (linux_dir / "types.h").write_text(MOCK_LINUX_TYPES_H, encoding="utf-8")
        (linux_dir / "printk.h").write_text(MOCK_LINUX_PRINTK_H, encoding="utf-8")

    def _compile(self, source: str, includes: tuple[Path, ...], defines: list[str], output: Path) -> None:
        subprocess.run(
            [
                *cc_cmd(),
                "-std=gnu11",
                "-Wall",
                "-Wextra",
                "-Werror",
                *(f"-I{inc}" for inc in includes),
                *defines,
                "-x",
                "c",
                "-",
                "-o",
                str(output),
            ],
            input=source,
            text=True,
            check=True,
            timeout=60,
        )

    def test_nv_rs_vm_flags_all_kernel_compat_branches(self) -> None:
        cases = (
            (
                "vma_flags_set_word_6_19",
                ["-DLINUX_VERSION_CODE=398080", "-DNV_RS_HAVE_VMA_FLAGS_SET_WORD=1", "-DEXPECT_MODE=1"],
            ),
            (
                "vm_flags_set_backport_6_1",
                ["-DLINUX_VERSION_CODE=393472", "-DNV_RS_HAVE_VM_FLAGS_SET=1", "-DEXPECT_MODE=2"],
            ),
            ("vm_flags_set_6_3", ["-DLINUX_VERSION_CODE=393984", "-DEXPECT_MODE=2"]),
            ("legacy_direct_6_2", ["-DLINUX_VERSION_CODE=393744", "-DEXPECT_MODE=3"]),
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_inc = tmp_path / "mock-inc"
            self._write_mock_linux_headers(mock_inc)
            for label, defines in cases:
                with self.subTest(case=label):
                    exe = tmp_path / label
                    self._compile(VM_FLAGS_HARNESS, (mock_inc, NVIDIA_INC), defines, exe)
                    run_probe(exe, f"nv_rs_vm_flags:{label}", cwd=tmp_path)

    def test_nv_rs_trace_emit_kernel_and_host_macros(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            mock_inc = tmp_path / "mock-inc"
            self._write_mock_linux_headers(mock_inc)

            kernel_exe = tmp_path / "trace_emit_kernel"
            self._compile(TRACE_EMIT_KERNEL_HARNESS, (mock_inc, COMMON_INC), ["-D__KERNEL__"], kernel_exe)
            run_probe(kernel_exe, "nv_rs_trace_emit:kernel", cwd=tmp_path)

            host_exe = tmp_path / "trace_emit_host"
            self._compile(TRACE_EMIT_HOST_HARNESS, (mock_inc, COMMON_INC), [], host_exe)
            run_probe(host_exe, "nv_rs_trace_emit:host", cwd=tmp_path)


if __name__ == "__main__":
    unittest.main()
