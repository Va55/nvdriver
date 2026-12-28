"""Host C unit tests compiling kernel-open/nvidia/thread_state_adapter.c verbatim."""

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
#endif
"""

LINUX_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <stddef.h>
typedef unsigned int gfp_t;
#define GFP_KERNEL 0x0cc0U
void *kzalloc(size_t size, gfp_t gfp);
void *kmalloc(size_t size, gfp_t gfp);
void kfree(const void *ptr);
#endif
"""

LINUX_SPINLOCK_H = r"""
#ifndef MOCK_LINUX_SPINLOCK_H
#define MOCK_LINUX_SPINLOCK_H
#include <stdbool.h>
typedef struct mock_spinlock {
    bool initialized;
    bool locked;
    unsigned long last_unlock_flags;
    int lock_calls;
    int unlock_calls;
} spinlock_t;
void mock_spin_lock_init(spinlock_t *lock);
unsigned long mock_spin_lock_irqsave(spinlock_t *lock);
void mock_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags);
#define spin_lock_init(l) mock_spin_lock_init(l)
#define spin_lock_irqsave(l, f) do { (f) = mock_spin_lock_irqsave(l); } while (0)
#define spin_unlock_irqrestore(l, f) mock_spin_unlock_irqrestore((l), (f))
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

LINUX_SCHED_TASK_H = r"""
#ifndef MOCK_LINUX_SCHED_TASK_H
#define MOCK_LINUX_SCHED_TASK_H
#include <stdint.h>
#define PF_EXITING 0x00000004U
#define PF_KTHREAD 0x00200000U
struct task_struct {
    unsigned int flags;
    int refcount;
};
extern struct task_struct *mock_current_task;
#define current (mock_current_task)
void get_task_struct(struct task_struct *t);
void put_task_struct(struct task_struct *t);
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <linux/interrupt.h>
#include <linux/sched/task.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include "thread_state_adapter.h"

static bool mock_in_interrupt;
static bool mock_irqs_disabled;
static bool mock_in_atomic;

static bool mock_fail_alloc;
static int mock_alloc_calls;
static int mock_live_allocs;
static gfp_t mock_last_gfp;

static unsigned long mock_irq_flags_to_return;

struct task_struct *mock_current_task;

bool in_interrupt(void) { return mock_in_interrupt; }
bool irqs_disabled(void) { return mock_irqs_disabled; }
bool in_atomic(void) { return mock_in_atomic; }

void *kzalloc(size_t size, gfp_t gfp)
{
    ++mock_alloc_calls;
    mock_last_gfp = gfp;
    if (mock_fail_alloc)
        return NULL;
    void *p = calloc(1, size);
    assert(p != NULL);
    ++mock_live_allocs;
    return p;
}

void *kmalloc(size_t size, gfp_t gfp)
{
    ++mock_alloc_calls;
    mock_last_gfp = gfp;
    if (mock_fail_alloc)
        return NULL;
    void *p = malloc(size);
    assert(p != NULL);
    /* Poison to verify spin_lock_init runs before use. */
    memset(p, 0xa5, size);
    ++mock_live_allocs;
    return p;
}

void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    --mock_live_allocs;
    free((void *)ptr);
}

void mock_spin_lock_init(spinlock_t *lock)
{
    assert(lock != NULL);
    lock->initialized = true;
    lock->locked = false;
    lock->last_unlock_flags = 0;
    lock->lock_calls = 0;
    lock->unlock_calls = 0;
}

unsigned long mock_spin_lock_irqsave(spinlock_t *lock)
{
    assert(lock != NULL && lock->initialized && !lock->locked);
    lock->locked = true;
    ++lock->lock_calls;
    return mock_irq_flags_to_return;
}

void mock_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags)
{
    assert(lock != NULL && lock->initialized && lock->locked);
    lock->locked = false;
    lock->last_unlock_flags = flags;
    ++lock->unlock_calls;
}

void get_task_struct(struct task_struct *t)
{
    assert(t != NULL && t->refcount > 0);
    ++t->refcount;
}

void put_task_struct(struct task_struct *t)
{
    assert(t != NULL && t->refcount > 0);
    --t->refcount;
}

static void reset_context(void)
{
    mock_in_interrupt = false;
    mock_irqs_disabled = false;
    mock_in_atomic = false;
    mock_fail_alloc = false;
    mock_alloc_calls = 0;
    mock_last_gfp = 0;
}

static void test_process_context_truth_table(void)
{
    for (int mask = 0; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_thread_process_context() == (mask == 0));
    }
    reset_context();
}

static void test_storage_alloc_and_free(void)
{
    reset_context();

    /* Zero-byte request must not call kzalloc. */
    assert(nv_rs_thread_storage_alloc(0) == NULL);
    assert(mock_alloc_calls == 0 && mock_live_allocs == 0);

    /* Non-process contexts must refuse allocation without calling kzalloc. */
    for (int mask = 1; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_thread_storage_alloc(64) == NULL);
    }
    assert(mock_alloc_calls == 0 && mock_live_allocs == 0);

    /* OOM propagates NULL cleanly. */
    reset_context();
    mock_fail_alloc = true;
    assert(nv_rs_thread_storage_alloc(64) == NULL);
    assert(mock_alloc_calls == 1 && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 0);

    /* Normal allocation uses GFP_KERNEL and returns zeroed memory. */
    reset_context();
    unsigned char *buf = nv_rs_thread_storage_alloc(128);
    assert(buf != NULL);
    assert(mock_alloc_calls == 1 && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 1);
    for (size_t i = 0; i < 128; ++i)
        assert(buf[i] == 0);

    /* Freeing NULL is a no-op; freeing buf releases the allocation. */
    nv_rs_thread_storage_free(NULL);
    assert(mock_live_allocs == 1);
    nv_rs_thread_storage_free(buf);
    assert(mock_live_allocs == 0);
}

static void test_lock_lifecycle_and_irq_flags(void)
{
    reset_context();

    /* Non-process contexts refuse lock creation without allocating. */
    for (int mask = 1; mask < 8; ++mask) {
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_thread_lock_create() == NULL);
    }
    assert(mock_alloc_calls == 0 && mock_live_allocs == 0);

    /* OOM returns NULL cleanly. */
    reset_context();
    mock_fail_alloc = true;
    assert(nv_rs_thread_lock_create() == NULL);
    assert(mock_alloc_calls == 1 && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 0);

    /* Create initializes spinlock; lock/unlock preserve saved IRQ flags. */
    reset_context();
    void *raw_lock = nv_rs_thread_lock_create();
    assert(raw_lock != NULL && mock_last_gfp == GFP_KERNEL && mock_live_allocs == 1);
    spinlock_t *lock = (spinlock_t *)raw_lock;
    assert(lock->initialized && !lock->locked);

    mock_irq_flags_to_return = 0x246UL;
    unsigned long saved = nv_rs_thread_lock(raw_lock);
    assert(saved == 0x246UL && lock->locked && lock->lock_calls == 1);
    nv_rs_thread_unlock(raw_lock, saved);
    assert(!lock->locked && lock->unlock_calls == 1 && lock->last_unlock_flags == 0x246UL);

    nv_rs_thread_lock_destroy(NULL);
    assert(mock_live_allocs == 1);
    nv_rs_thread_lock_destroy(raw_lock);
    assert(mock_live_allocs == 0);
}

static void test_task_get_put_and_identity(void)
{
    struct task_struct task_a = { .flags = 0, .refcount = 1 };
    struct task_struct task_b = { .flags = 0, .refcount = 1 };
    mock_current_task = &task_a;
    reset_context();

    /* NULL flags pointer rejected without taking a reference. */
    assert(nv_rs_thread_task_get(NULL) == NULL);
    assert(task_a.refcount == 1);

    /* Non-process contexts rejected without overwriting flags or bumping refcount. */
    for (int mask = 1; mask < 8; ++mask) {
        u32 out_flags = 0xdeadbeefU;
        mock_in_interrupt = (mask & 1) != 0;
        mock_irqs_disabled = (mask & 2) != 0;
        mock_in_atomic = (mask & 4) != 0;
        assert(nv_rs_thread_task_get(&out_flags) == NULL);
        assert(out_flags == 0xdeadbeefU);
        assert(task_a.refcount == 1);
    }

    /* Verify PF_KTHREAD (bit 0) and PF_EXITING (bit 1) encoding, ignoring other flags. */
    reset_context();
    const struct {
        unsigned int task_flags;
        u32 expected;
    } cases[] = {
        { 0U, 0U },
        { 0x10000001U, 0U },
        { PF_KTHREAD, 1U },
        { PF_EXITING, 2U },
        { PF_KTHREAD | PF_EXITING | 0x00000100U, 3U },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
        task_a.flags = cases[i].task_flags;
        u32 encoded = 0xffffffffU;
        void *got = nv_rs_thread_task_get(&encoded);
        assert(got == &task_a);
        assert(encoded == cases[i].expected);
        assert(task_a.refcount == 2);
        assert(nv_rs_thread_task_current(got));
        assert(!nv_rs_thread_task_current(&task_b));
        assert(!nv_rs_thread_task_current(NULL));
        nv_rs_thread_task_put(NULL);
        assert(task_a.refcount == 2);
        nv_rs_thread_task_put(got);
        assert(task_a.refcount == 1);
    }
}

int main(void)
{
    test_process_context_truth_table();
    test_storage_alloc_and_free();
    test_lock_lifecycle_and_irq_flags();
    test_task_get_put_and_identity();
    assert(mock_live_allocs == 0);
    return 0;
}
"""


class ThreadStateAdapterTests(unittest.TestCase):
    def test_thread_state_adapter_host_unit(self) -> None:
        source_path = ROOT / "kernel-open/nvidia/thread_state_adapter.c"
        header_dir = ROOT / "kernel-open/nvidia"
        cc = cc_cmd()
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            inc = p / "include" / "linux"
            (inc / "sched").mkdir(parents=True)
            (inc / "types.h").write_text(LINUX_TYPES_H, encoding="utf-8")
            (inc / "slab.h").write_text(LINUX_SLAB_H, encoding="utf-8")
            (inc / "spinlock.h").write_text(LINUX_SPINLOCK_H, encoding="utf-8")
            (inc / "interrupt.h").write_text(LINUX_INTERRUPT_H, encoding="utf-8")
            (inc / "sched" / "task.h").write_text(LINUX_SCHED_TASK_H, encoding="utf-8")
            main_c = p / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = p / "test_thread_state_adapter"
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
                    str(source_path),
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
