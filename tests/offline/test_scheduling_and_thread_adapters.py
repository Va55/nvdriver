#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia/scheduling_adapter.c
and kernel-open/nvidia/thread_adapter.c."""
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
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#endif
"""

MOCK_ERRNO_H = r"""
#ifndef MOCK_LINUX_ERRNO_H
#define MOCK_LINUX_ERRNO_H
#ifndef EINVAL
#define EINVAL 22
#endif
#endif
"""

MOCK_DELAY_H = r"""
#ifndef MOCK_LINUX_DELAY_H
#define MOCK_LINUX_DELAY_H
#include <linux/types.h>
void mdelay(unsigned long ms);
void udelay(unsigned long us);
#endif
"""

MOCK_INTERRUPT_H = r"""
#ifndef MOCK_LINUX_INTERRUPT_H
#define MOCK_LINUX_INTERRUPT_H
int in_hardirq(void);
int in_interrupt(void);
int irqs_disabled(void);
#endif
"""

MOCK_PREEMPT_H = r"""
#ifndef MOCK_LINUX_PREEMPT_H
#define MOCK_LINUX_PREEMPT_H
int in_atomic(void);
#endif
"""

MOCK_SCHED_H = r"""
#ifndef MOCK_LINUX_SCHED_H
#define MOCK_LINUX_SCHED_H
#define TASK_INTERRUPTIBLE 1
struct task_struct {
    int pid;
};
extern struct task_struct *mock_current_task;
#define current (mock_current_task)
void set_current_state(long state);
long schedule_timeout(long timeout);
#endif
"""

MOCK_PRINTK_H = r"""
#ifndef MOCK_LINUX_PRINTK_H
#define MOCK_LINUX_PRINTK_H
void mock_pr_err(const char *fmt, ...);
#define pr_err(...) mock_pr_err(__VA_ARGS__)
#endif
"""

MOCK_SMP_H = r"""
#ifndef MOCK_LINUX_SMP_H
#define MOCK_LINUX_SMP_H
unsigned int get_cpu(void);
void put_cpu(void);
#endif
"""

MOCK_CPUMASK_H = r"""
#ifndef MOCK_LINUX_CPUMASK_H
#define MOCK_LINUX_CPUMASK_H
extern unsigned int nr_cpu_ids;
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <linux/cpumask.h>
#include <linux/delay.h>
#include <linux/errno.h>
#include <linux/interrupt.h>
#include <linux/preempt.h>
#include <linux/printk.h>
#include <linux/sched.h>
#include <linux/smp.h>
#include "scheduling_adapter.h"
#include "thread_adapter.h"

static int mock_hardirq = 0;
static int mock_intr = 0;
static int mock_irqs_off = 0;
static int mock_atomic = 0;

static unsigned long mock_last_mdelay = 0;
static int mock_mdelay_calls = 0;
static unsigned long mock_last_udelay = 0;
static int mock_udelay_calls = 0;

static long mock_state = -1;
static int mock_sched_seq = 0;
static int mock_set_state_seq = 0;
static int mock_sched_timeout_seq = 0;
static long mock_last_timeout = -1;

static int mock_pr_err_calls = 0;
static const char *mock_last_err = NULL;

static struct task_struct mock_task = { .pid = 0 };
struct task_struct *mock_current_task = &mock_task;

static unsigned int mock_cpu_id = 0;
static int mock_get_cpu_depth = 0;
static int mock_get_cpu_calls = 0;
static int mock_put_cpu_calls = 0;
unsigned int nr_cpu_ids = 0;

int in_hardirq(void) { return mock_hardirq; }
int in_interrupt(void) { return mock_intr; }
int irqs_disabled(void) { return mock_irqs_off; }
int in_atomic(void) { return mock_atomic; }

void mdelay(unsigned long ms)
{
    mock_mdelay_calls++;
    mock_last_mdelay = ms;
}

void udelay(unsigned long us)
{
    mock_udelay_calls++;
    mock_last_udelay = us;
}

void set_current_state(long state)
{
    mock_state = state;
    mock_set_state_seq = ++mock_sched_seq;
}

long schedule_timeout(long timeout)
{
    mock_last_timeout = timeout;
    mock_sched_timeout_seq = ++mock_sched_seq;
    return 0;
}

void mock_pr_err(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    va_end(ap);
    mock_pr_err_calls++;
    mock_last_err = fmt;
}

unsigned int get_cpu(void)
{
    mock_get_cpu_calls++;
    mock_get_cpu_depth++;
    return mock_cpu_id;
}

void put_cpu(void)
{
    assert(mock_get_cpu_depth > 0);
    mock_get_cpu_depth--;
    mock_put_cpu_calls++;
}

static void test_scheduling_adapter(void)
{
    /* Exhaustive check of all 16 context bitmask combinations, using non-1
     * truthy values to verify exact bit normalization. */
    for (u32 mask = 0; mask < 16U; mask++) {
        mock_hardirq = (mask & 1U) ? 7 : 0;
        mock_intr = (mask & 2U) ? 0x100 : 0;
        mock_irqs_off = (mask & 4U) ? 99 : 0;
        mock_atomic = (mask & 8U) ? 3 : 0;
        assert(nv_rs_os_context() == mask);
    }

    nv_rs_os_busy_ms(125U);
    assert(mock_mdelay_calls == 1 && mock_last_mdelay == 125UL);

    nv_rs_os_busy_us(750U);
    assert(mock_udelay_calls == 1 && mock_last_udelay == 750UL);

    mock_sched_seq = 0;
    mock_set_state_seq = 0;
    mock_sched_timeout_seq = 0;
    nv_rs_os_schedule_tick();
    assert(mock_state == TASK_INTERRUPTIBLE);
    assert(mock_last_timeout == 1L);
    assert(mock_set_state_seq == 1 && mock_sched_timeout_seq == 2);

    nv_rs_os_illegal_yield();
    assert(mock_pr_err_calls == 1);
    assert(mock_last_err != NULL && strstr(mock_last_err, "yield") != NULL);
}

static void test_thread_adapter(void)
{
    /* NULL out returns -EINVAL without touching preemption (get_cpu/put_cpu). */
    assert(nv_rs_thread_current(NULL) == -EINVAL);
    assert(mock_get_cpu_calls == 0 && mock_put_cpu_calls == 0 && mock_get_cpu_depth == 0);

    /* Process context reports current->pid and cpu with in_interrupt == 0. */
    struct nv_rs_thread_context ctx;
    memset(&ctx, 0xFF, sizeof(ctx));
    mock_cpu_id = 11U;
    mock_intr = 0;
    mock_task.pid = 4242;
    assert(nv_rs_thread_current(&ctx) == 0);
    assert(ctx.cpu == 11U);
    assert(ctx.in_interrupt == 0U);
    assert(ctx.thread_id == 4242ULL);
    assert(mock_get_cpu_calls == 1 && mock_put_cpu_calls == 1 && mock_get_cpu_depth == 0);

    /* Interrupt context normalizes in_interrupt to 1 and zeroes thread_id. */
    memset(&ctx, 0xFF, sizeof(ctx));
    mock_cpu_id = 3U;
    mock_intr = 0x10000;
    mock_task.pid = 9999;
    assert(nv_rs_thread_current(&ctx) == 0);
    assert(ctx.cpu == 3U);
    assert(ctx.in_interrupt == 1U);
    assert(ctx.thread_id == 0ULL);
    assert(mock_get_cpu_calls == 2 && mock_put_cpu_calls == 2 && mock_get_cpu_depth == 0);

    /* CPU ID limit mirrors nr_cpu_ids. */
    nr_cpu_ids = 128U;
    assert(nv_rs_thread_cpu_id_limit() == 128U);
    nr_cpu_ids = 1U;
    assert(nv_rs_thread_cpu_id_limit() == 1U);
}

int main(void)
{
    test_scheduling_adapter();
    test_thread_adapter();
    puts("scheduling and thread adapter host tests: ok");
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class SchedulingAndThreadAdapterHostTests(unittest.TestCase):
    def test_scheduling_and_thread_adapters(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            for name, content in (
                ("types.h", MOCK_TYPES_H),
                ("errno.h", MOCK_ERRNO_H),
                ("delay.h", MOCK_DELAY_H),
                ("interrupt.h", MOCK_INTERRUPT_H),
                ("preempt.h", MOCK_PREEMPT_H),
                ("sched.h", MOCK_SCHED_H),
                ("printk.h", MOCK_PRINTK_H),
                ("smp.h", MOCK_SMP_H),
                ("cpumask.h", MOCK_CPUMASK_H),
            ):
                (inc / name).write_text(content, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / "scheduling_thread_adapters_test"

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
                    str(KERNEL_NVIDIA / "scheduling_adapter.c"),
                    str(KERNEL_NVIDIA / "thread_adapter.c"),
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
            self.assertIn("scheduling and thread adapter host tests: ok", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
