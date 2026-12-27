"""Host C unit tests compiling unmodified kernel-open/nvidia/software_manager_adapter.c."""

from __future__ import annotations

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = ROOT / "kernel-open" / "nvidia"

MOCK_HEADERS = {
    "linux/compiler.h": r"""
#ifndef MOCK_LINUX_COMPILER_H
#define MOCK_LINUX_COMPILER_H
#define READ_ONCE(x) (*(const volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)
#endif
""",
    "linux/interrupt.h": r"""
#ifndef MOCK_LINUX_INTERRUPT_H
#define MOCK_LINUX_INTERRUPT_H
#include <stdbool.h>
bool in_interrupt(void);
bool irqs_disabled(void);
bool in_atomic(void);
#endif
""",
    "linux/mutex.h": r"""
#ifndef MOCK_LINUX_MUTEX_H
#define MOCK_LINUX_MUTEX_H
struct mutex { int locked; };
#define DEFINE_MUTEX(name) struct mutex name = { 0 }
void mutex_lock(struct mutex *lock);
void mutex_unlock(struct mutex *lock);
#endif
""",
    "linux/sched.h": r"""
#ifndef MOCK_LINUX_SCHED_H
#define MOCK_LINUX_SCHED_H
#include <stdbool.h>
struct task_struct { int pid; };
struct task_struct *mock_get_current(void);
#define current (mock_get_current())
bool mock_warn_on(bool cond);
#define WARN_ON(cond) mock_warn_on(!!(cond))
#endif
""",
}

HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdio.h>
#include <stddef.h>

#include <linux/interrupt.h>
#include <linux/mutex.h>
#include <linux/sched.h>

static bool mock_in_irq = false;
static bool mock_irqs_off = false;
static bool mock_in_atomic = false;
static int mock_mutex_lock_calls = 0;
static int mock_mutex_unlock_calls = 0;
static int mock_warn_calls = 0;

static struct task_struct task_a = { .pid = 101 };
static struct task_struct task_b = { .pid = 202 };
static struct task_struct *mock_current = &task_a;

bool in_interrupt(void) { return mock_in_irq; }
bool irqs_disabled(void) { return mock_irqs_off; }
bool in_atomic(void) { return mock_in_atomic; }

struct task_struct *mock_get_current(void)
{
    return mock_current;
}

bool mock_warn_on(bool cond)
{
    if (cond)
        mock_warn_calls++;
    return cond;
}

void mutex_lock(struct mutex *lock)
{
    assert(!lock->locked);
    lock->locked = 1;
    mock_mutex_lock_calls++;
}

void mutex_unlock(struct mutex *lock)
{
    assert(lock->locked);
    lock->locked = 0;
    mock_mutex_unlock_calls++;
}

#include "software_manager_adapter.c"

int main(void)
{
    /* Context guards refuse locking in IRQ / disabled-IRQ / atomic context */
    mock_in_irq = true;
    assert(nv_rs_software_manager_lock() == -EWOULDBLOCK);
    mock_in_irq = false;

    mock_irqs_off = true;
    assert(nv_rs_software_manager_lock() == -EWOULDBLOCK);
    mock_irqs_off = false;

    mock_in_atomic = true;
    assert(nv_rs_software_manager_lock() == -EWOULDBLOCK);
    mock_in_atomic = false;
    assert(mock_mutex_lock_calls == 0);

    /* Unlock while not held warns and does not touch mutex */
    nv_rs_software_manager_unlock();
    assert(mock_warn_calls == 1 && mock_mutex_unlock_calls == 0);

    /* Task A acquires lock; recursive acquire returns -EDEADLK */
    mock_current = &task_a;
    assert(nv_rs_software_manager_lock() == 0);
    assert(mock_mutex_lock_calls == 1 && manager_lock.locked == 1 && manager_owner == &task_a);

    assert(nv_rs_software_manager_lock() == -EDEADLK);
    assert(mock_mutex_lock_calls == 1);

    /* Wrong owner (task B) unlock warns and leaves task A owning lock */
    mock_current = &task_b;
    nv_rs_software_manager_unlock();
    assert(mock_warn_calls == 2 && mock_mutex_unlock_calls == 0);
    assert(manager_lock.locked == 1 && manager_owner == &task_a);

    /* Task A unlocks cleanly */
    mock_current = &task_a;
    nv_rs_software_manager_unlock();
    assert(mock_warn_calls == 2 && mock_mutex_unlock_calls == 1);
    assert(manager_lock.locked == 0 && manager_owner == NULL);

    /* Double unlock by task A warns and is a no-op */
    nv_rs_software_manager_unlock();
    assert(mock_warn_calls == 3 && mock_mutex_unlock_calls == 1);

    /* Task B can now lock and unlock cleanly */
    mock_current = &task_b;
    assert(nv_rs_software_manager_lock() == 0);
    assert(manager_owner == &task_b && manager_lock.locked == 1);
    nv_rs_software_manager_unlock();
    assert(manager_owner == NULL && manager_lock.locked == 0);
    assert(mock_mutex_lock_calls == 2 && mock_mutex_unlock_calls == 2);

    printf("PASS software_manager_adapter host unit tests\n");
    return 0;
}
"""


class SoftwareManagerAdapterHostTests(unittest.TestCase):
    def test_unmodified_software_manager_adapter_kernel_mode(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nv-rs-swmgr-adapter-") as tmp:
            tmp_path = Path(tmp)
            inc_root = tmp_path / "include"
            for rel, content in MOCK_HEADERS.items():
                path = inc_root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")

            harness = tmp_path / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = tmp_path / "swmgr_adapter_test"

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
                    f"-I{inc_root}",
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
            self.assertIn("PASS software_manager_adapter host unit tests", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
