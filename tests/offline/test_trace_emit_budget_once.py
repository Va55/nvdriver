#!/usr/bin/env python3
"""Offline regression test verifying NV_RS_WAIT_TIMEOUT evaluates budget_ms once on expiry."""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

COMMON_DIR = ROOT / "kernel-open/common"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = """\
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef int64_t s64;
#endif
"""

MOCK_PRINTK_H = """\
#ifndef _MOCK_LINUX_PRINTK_H
#define _MOCK_LINUX_PRINTK_H
#include <linux/types.h>
extern int mock_warn_calls;
extern u32 mock_last_warn_budget;
#define pr_warn_ratelimited(fmt, func, ...) \\
    do { mock_warn_calls++; mock_last_warn_budget = (u32)(__VA_ARGS__); } while (0)
#endif
"""

HARNESS_C = """\
#include <assert.h>
#include <stdio.h>
#include "nv_rs_trace_emit.h"

int mock_warn_calls = 0;
u32 mock_last_warn_budget = 0;

static int mock_trace_calls = 0;
static u32 mock_last_trace_budget = 0;

void nv_rs_trace_fail(const char *module, const char *func, s64 value, u32 budget_ms)
{
    (void)module;
    (void)func;
    assert(value == -110);
    mock_trace_calls++;
    mock_last_trace_budget = budget_ms;
}

static int expired_evals = 0;
static bool eval_expired(bool v)
{
    expired_evals++;
    return v;
}

static int budget_evals = 0;
static u32 next_budget(void)
{
    budget_evals++;
    return 500u + (u32)budget_evals;
}

int main(void)
{
    /* Non-expired path evaluates expired once and skips budget_ms, warning, and trace. */
    assert(!NV_RS_WAIT_TIMEOUT("nvidia_rs", eval_expired(false), next_budget(), "event"));
    assert(expired_evals == 1 && budget_evals == 0);
    assert(mock_warn_calls == 0 && mock_trace_calls == 0);

    /* Expired path evaluates expired and budget_ms once each, forwarding the same budget to both sinks. */
    assert(NV_RS_WAIT_TIMEOUT("nvidia_rs", eval_expired(true), next_budget(), "event"));
    assert(expired_evals == 2 && budget_evals == 1);
    assert(mock_warn_calls == 1 && mock_trace_calls == 1);
    assert(mock_last_warn_budget == 501u && mock_last_trace_budget == 501u);

    puts("OK");
    return 0;
}
"""


class TraceEmitBudgetOnceTests(unittest.TestCase):
    def test_wait_timeout_evaluates_budget_ms_once_on_expiry(self) -> None:
        compiler = cc_cmd()
        if not shutil.which(compiler[0]):
            self.skipTest(f"requires {compiler[0]}")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            linux_dir = td / "include/linux"
            linux_dir.mkdir(parents=True)
            (linux_dir / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
            (linux_dir / "printk.h").write_text(MOCK_PRINTK_H, encoding="utf-8")
            src = td / "harness.c"
            src.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "trace_emit_budget_test"
            cmd = [
                *compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Wshadow",
                "-Werror",
                "-D__KERNEL__",
                "-I",
                str(td / "include"),
                "-I",
                str(COMMON_DIR),
                str(src),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = run_probe(
                binary,
                "trace_emit_budget_once",
                timeout=SUBPROCESS_TIMEOUT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.stdout.strip(), "OK")


if __name__ == "__main__":
    unittest.main()
