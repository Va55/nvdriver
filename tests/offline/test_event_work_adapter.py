#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia/event_work_adapter.c."""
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
#include <errno.h>
#ifndef EWOULDBLOCK
#define EWOULDBLOCK EAGAIN
#endif
#ifndef EALREADY
#define EALREADY 114
#endif
#ifndef EDEADLK
#define EDEADLK 35
#endif
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#endif
"""

MOCK_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <linux/types.h>
#define GFP_KERNEL 0x01U
#define GFP_ATOMIC 0x02U
void *mock_kmalloc(size_t size, unsigned int flags, int zero);
void mock_kfree(const void *ptr);
static inline void *kzalloc(size_t size, unsigned int flags)
{
    return mock_kmalloc(size, flags, 1);
}
static inline void *kmalloc(size_t size, unsigned int flags)
{
    return mock_kmalloc(size, flags, 0);
}
static inline void kfree(const void *ptr)
{
    mock_kfree(ptr);
}
#endif
"""

MOCK_SCHED_H = r"""
#ifndef MOCK_LINUX_SCHED_H
#define MOCK_LINUX_SCHED_H
#include <linux/types.h>
#endif
"""

MOCK_ATOMIC_H = r"""
#ifndef MOCK_LINUX_ATOMIC_H
#define MOCK_LINUX_ATOMIC_H
typedef struct {
    int counter;
} atomic_t;
#define ATOMIC_INIT(v) { (v) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline void atomic_set(atomic_t *v, int i) { v->counter = i; }
static inline void atomic_inc(atomic_t *v) { v->counter += 1; }
static inline void atomic_dec(atomic_t *v) { v->counter -= 1; }
static inline int atomic_dec_and_test(atomic_t *v) { return --v->counter == 0; }
#endif
"""

MOCK_SPINLOCK_H = r"""
#ifndef MOCK_LINUX_SPINLOCK_H
#define MOCK_LINUX_SPINLOCK_H
typedef struct {
    int initialized;
    int held;
} spinlock_t;
void mock_spin_lock_irqsave(spinlock_t *lock, unsigned long *flags);
void mock_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags);
static inline void spin_lock_init(spinlock_t *lock)
{
    lock->initialized = 1;
    lock->held = 0;
}
#define spin_lock_irqsave(lock, flags) mock_spin_lock_irqsave((lock), &(flags))
#define spin_unlock_irqrestore(lock, flags) mock_spin_unlock_irqrestore((lock), (flags))
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef MOCK_LINUX_WORKQUEUE_H
#define MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
#define WQ_MEM_RECLAIM (1U << 3)
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
struct workqueue_struct {
    const char *name;
    unsigned int flags;
};
struct work_struct {
    void (*func)(struct work_struct *work);
};
#define INIT_WORK(w, fn) do { (w)->func = (fn); } while (0)
struct workqueue_struct *alloc_ordered_workqueue(const char *name, unsigned int flags);
void destroy_workqueue(struct workqueue_struct *wq);
bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
void flush_workqueue(struct workqueue_struct *wq);
struct work_struct *current_work(void);
#endif
"""

MOCK_WAIT_H = r"""
#ifndef MOCK_LINUX_WAIT_H
#define MOCK_LINUX_WAIT_H
#include <linux/types.h>
typedef struct {
    int wake_count;
} wait_queue_head_t;
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = { 0 }
void mock_wait_event_step(wait_queue_head_t *wq, int cond);
void mock_wake_up_all(wait_queue_head_t *wq);
int mock_warn_on(int cond);
#define wait_event(wq, cond) \
    do { \
        while (!(cond)) { \
            mock_wait_event_step(&(wq), 0); \
        } \
        mock_wait_event_step(&(wq), 1); \
    } while (0)
#define wake_up_all(wq) mock_wake_up_all((wq))
#define WARN_ON(cond) mock_warn_on((cond) ? 1 : 0)
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <linux/atomic.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include "clock_store_adapter.h"
#include "event_work_adapter.h"

#define MAX_QUEUE 32

static int mock_process_ctx = 1;
static int mock_alloc_fail_next = 0;
static int mock_wq_alloc_fail = 0;
static int mock_queue_work_fail = 0;
static int mock_flush_skip_drain = 0;

static unsigned int mock_last_gfp = 0;
static int mock_live_allocs = 0;
static int mock_lock_depth = 0;
static int mock_wq_alloc_calls = 0;
static int mock_wq_destroy_calls = 0;
static int mock_wait_event_calls = 0;
static int mock_last_wait_cond = -1;
static int mock_wake_calls = 0;
static int mock_warn_calls = 0;
static int mock_flush_calls = 0;

static struct workqueue_struct mock_wq_instance;
static struct work_struct *mock_queue[MAX_QUEUE];
static int mock_queue_head = 0;
static int mock_queue_tail = 0;
static struct work_struct *mock_cur_work = NULL;

bool nv_rs_clock_store_process_context(void)
{
    return mock_process_ctx != 0;
}

void *mock_kmalloc(size_t size, unsigned int flags, int zero)
{
    mock_last_gfp = flags;
    if (mock_alloc_fail_next) {
        mock_alloc_fail_next = 0;
        return NULL;
    }
    void *p = zero ? calloc(1, size) : malloc(size);
    assert(p != NULL);
    if (!zero)
        memset(p, 0xA5, size);
    mock_live_allocs++;
    return p;
}

void mock_kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

void mock_spin_lock_irqsave(spinlock_t *lock, unsigned long *flags)
{
    assert(lock != NULL && lock->initialized == 1 && lock->held == 0);
    lock->held = 1;
    mock_lock_depth++;
    *flags = 0x1234UL;
}

void mock_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags)
{
    assert(lock != NULL && lock->initialized == 1 && lock->held == 1);
    assert(flags == 0x1234UL);
    lock->held = 0;
    assert(mock_lock_depth > 0);
    mock_lock_depth--;
}

struct workqueue_struct *alloc_ordered_workqueue(const char *name, unsigned int flags)
{
    mock_wq_alloc_calls++;
    if (mock_wq_alloc_fail) {
        mock_wq_alloc_fail = 0;
        return NULL;
    }
    mock_wq_instance.name = name;
    mock_wq_instance.flags = flags;
    mock_last_wait_cond = -1;
    return &mock_wq_instance;
}

void destroy_workqueue(struct workqueue_struct *wq)
{
    assert(wq == &mock_wq_instance);
    assert(mock_last_wait_cond == 1);
    assert(mock_live_allocs == 0);
    mock_wq_destroy_calls++;
}

bool queue_work(struct workqueue_struct *wq, struct work_struct *work)
{
    assert(wq == &mock_wq_instance);
    assert(work != NULL && work->func != NULL);
    if (mock_queue_work_fail) {
        mock_queue_work_fail = 0;
        return false;
    }
    assert(mock_queue_tail < MAX_QUEUE);
    mock_queue[mock_queue_tail++] = work;
    return true;
}

static void drain_queue(void)
{
    while (mock_queue_head < mock_queue_tail) {
        struct work_struct *w = mock_queue[mock_queue_head++];
        struct work_struct *prev = mock_cur_work;
        mock_cur_work = w;
        w->func(w);
        mock_cur_work = prev;
    }
    mock_queue_head = 0;
    mock_queue_tail = 0;
}

void flush_workqueue(struct workqueue_struct *wq)
{
    assert(wq == &mock_wq_instance);
    mock_flush_calls++;
    if (!mock_flush_skip_drain)
        drain_queue();
}

struct work_struct *current_work(void)
{
    return mock_cur_work;
}

static int mock_wait_false_polls = 0;
static struct nv_rs_event_work *mock_wait_release_owner = NULL;

void mock_wait_event_step(wait_queue_head_t *wq, int cond)
{
    assert(wq != NULL);
    mock_wait_event_calls++;
    mock_last_wait_cond = cond;
    if (!cond) {
        mock_wait_false_polls++;
        assert(mock_wait_false_polls <= 2);
        assert(mock_wait_release_owner != NULL);
        struct nv_rs_event_work *owner = mock_wait_release_owner;
        mock_wait_release_owner = NULL;
        assert(nv_rs_event_work_close(owner) == 0);
    }
}

void mock_wake_up_all(wait_queue_head_t *wq)
{
    assert(wq != NULL);
    wq->wake_count++;
    mock_wake_calls++;
}

int mock_warn_on(int cond)
{
    if (cond)
        mock_warn_calls++;
    return cond;
}

struct cb_ctx {
    int id;
    int calls;
    struct nv_rs_event_work *self_handle;
    struct nv_rs_event_work *other_handle;
    int try_enqueue_self;
    int enqueue_rc;
    int try_close_self;
    int close_self_rc;
    int try_close_other;
    int close_other_rc;
};

static int order_log[16];
static int order_len = 0;

static void record_cb(void *payload)
{
    struct cb_ctx *ctx = (struct cb_ctx *)payload;
    ctx->calls++;
    assert(order_len < 16);
    order_log[order_len++] = ctx->id;
    if (ctx->try_enqueue_self) {
        ctx->try_enqueue_self = 0;
        ctx->enqueue_rc = nv_rs_event_work_enqueue(ctx->self_handle);
    }
    if (ctx->try_close_self) {
        ctx->try_close_self = 0;
        ctx->close_self_rc = nv_rs_event_work_close(ctx->self_handle);
    }
    if (ctx->try_close_other) {
        ctx->try_close_other = 0;
        ctx->close_other_rc = nv_rs_event_work_close(ctx->other_handle);
    }
}

static void unrelated_work_fn(struct work_struct *work)
{
    (void)work;
}

static void reset_mocks(void)
{
    mock_process_ctx = 1;
    mock_alloc_fail_next = 0;
    mock_wq_alloc_fail = 0;
    mock_queue_work_fail = 0;
    mock_flush_skip_drain = 0;
    mock_last_gfp = 0;
    mock_wq_alloc_calls = 0;
    mock_wq_destroy_calls = 0;
    mock_wait_event_calls = 0;
    mock_wait_false_polls = 0;
    mock_wait_release_owner = NULL;
    mock_last_wait_cond = -1;
    mock_wake_calls = 0;
    mock_warn_calls = 0;
    mock_flush_calls = 0;
    mock_queue_head = 0;
    mock_queue_tail = 0;
    mock_cur_work = NULL;
    order_len = 0;
}

static void test_workqueue_init_and_destroy(void)
{
    reset_mocks();

    /* Destroy before init is a no-op. */
    nv_rs_event_workqueue_destroy();
    assert(mock_wait_event_calls == 0);
    assert(mock_wq_destroy_calls == 0);

    /* Allocation failure returns -ENOMEM. */
    mock_wq_alloc_fail = 1;
    assert(nv_rs_event_workqueue_init() == -ENOMEM);
    assert(mock_wq_alloc_calls == 1);

    /* Create/enqueue/close before workqueue init fail with -EINVAL. */
    struct nv_rs_event_work *out = (struct nv_rs_event_work *)(uintptr_t)0x1;
    struct cb_ctx ctx = { .id = 1 };
    assert(nv_rs_event_work_create(record_cb, &ctx, &out) == -EINVAL);
    assert(out == NULL);
    assert(nv_rs_event_work_enqueue((struct nv_rs_event_work *)(uintptr_t)0x1) == -EINVAL);
    assert(nv_rs_event_work_close((struct nv_rs_event_work *)(uintptr_t)0x1) == -EINVAL);

    /* Normal init verifies name and flags; second init returns -EALREADY. */
    assert(nv_rs_event_workqueue_init() == 0);
    assert(strcmp(mock_wq_instance.name, "nvidia_rs_events") == 0);
    assert(mock_wq_instance.flags == WQ_MEM_RECLAIM);
    assert(nv_rs_event_workqueue_init() == -EALREADY);
    assert(mock_wq_alloc_calls == 2);

    /* Destroy checks wait_event(controls == 0), destroys queue, allows re-init. */
    nv_rs_event_workqueue_destroy();
    assert(mock_wait_event_calls == 1);
    assert(mock_last_wait_cond == 1);
    assert(mock_wq_destroy_calls == 1);
    assert(nv_rs_event_workqueue_init() == 0);
    nv_rs_event_workqueue_destroy();
    assert(mock_live_allocs == 0 && mock_lock_depth == 0);
}

static void test_create_validation_and_oom(void)
{
    reset_mocks();
    assert(nv_rs_event_workqueue_init() == 0);
    struct cb_ctx ctx = { .id = 2 };
    struct nv_rs_event_work *sentinel = (struct nv_rs_event_work *)(uintptr_t)0xDEADBEEF;
    struct nv_rs_event_work *out;

    /* NULL out returns -EINVAL even outside process context. */
    mock_process_ctx = 0;
    assert(nv_rs_event_work_create(record_cb, &ctx, NULL) == -EINVAL);

    /* Non-process context clears *out and returns -EWOULDBLOCK. */
    out = sentinel;
    assert(nv_rs_event_work_create(record_cb, &ctx, &out) == -EWOULDBLOCK);
    assert(out == NULL);
    mock_process_ctx = 1;

    /* NULL callback or payload clears *out and returns -EINVAL. */
    out = sentinel;
    assert(nv_rs_event_work_create(NULL, &ctx, &out) == -EINVAL);
    assert(out == NULL);
    out = sentinel;
    assert(nv_rs_event_work_create(record_cb, NULL, &out) == -EINVAL);
    assert(out == NULL);

    /* kzalloc OOM clears *out, uses GFP_KERNEL, returns -ENOMEM. */
    mock_alloc_fail_next = 1;
    out = sentinel;
    assert(nv_rs_event_work_create(record_cb, &ctx, &out) == -ENOMEM);
    assert(out == NULL);
    assert(mock_last_gfp == GFP_KERNEL);
    assert(mock_live_allocs == 0);

    nv_rs_event_workqueue_destroy();
    assert(mock_live_allocs == 0 && mock_lock_depth == 0);
}

static void test_enqueue_ordering_errors_and_stopping(void)
{
    reset_mocks();
    assert(nv_rs_event_workqueue_init() == 0);

    struct cb_ctx a = { .id = 10 };
    struct cb_ctx b = { .id = 20 };
    struct nv_rs_event_work *wa = NULL;
    struct nv_rs_event_work *wb = NULL;
    assert(nv_rs_event_work_create(record_cb, &a, &wa) == 0);
    assert(nv_rs_event_work_create(record_cb, &b, &wb) == 0);
    a.self_handle = wa;
    a.other_handle = wb;
    b.self_handle = wb;
    b.other_handle = wa;

    /* NULL owner fails without allocating. */
    assert(nv_rs_event_work_enqueue(NULL) == -EINVAL);
    assert(mock_live_allocs == 2);

    /* kmalloc OOM uses GFP_ATOMIC and returns -ENOMEM. */
    mock_alloc_fail_next = 1;
    assert(nv_rs_event_work_enqueue(wa) == -ENOMEM);
    assert(mock_last_gfp == GFP_ATOMIC);
    assert(mock_live_allocs == 2);

    /* queue_work failure frees message, rolls back pending, returns -EIO. */
    mock_queue_work_fail = 1;
    assert(nv_rs_event_work_enqueue(wa) == -EIO);
    assert(mock_live_allocs == 2);
    assert(mock_lock_depth == 0);

    /* Distinct enqueues preserve asymmetric FIFO order (wa, wa, wb -> [10, 10, 20])
     * without coalescing, including enqueues from IRQ context (mock_process_ctx == 0). */
    assert(nv_rs_event_work_enqueue(wa) == 0);
    mock_process_ctx = 0;
    assert(nv_rs_event_work_enqueue(wa) == 0);
    mock_process_ctx = 1;
    assert(nv_rs_event_work_enqueue(wb) == 0);
    assert(mock_live_allocs == 5);

    /* During close(wa), flush runs callbacks; callback checks:
     * 1) enqueueing stopping handle returns -EBUSY
     * 2) closing self or another handle from execute() returns -EDEADLK. */
    a.try_enqueue_self = 1;
    a.try_close_self = 1;
    a.try_close_other = 1;
    assert(nv_rs_event_work_close(wa) == 0);
    assert(a.calls == 2 && b.calls == 1);
    assert(order_len == 3 && order_log[0] == 10 && order_log[1] == 10 && order_log[2] == 20);
    assert(a.enqueue_rc == -EBUSY);
    assert(a.close_self_rc == -EDEADLK);
    assert(a.close_other_rc == -EDEADLK);
    /* Closing first of two controls does not wake control_wait. */
    assert(mock_wake_calls == 0);
    assert(mock_live_allocs == 1);

    /* Closing wb from an unrelated work_struct is allowed (not execute). */
    struct work_struct unrelated = { .func = unrelated_work_fn };
    mock_cur_work = &unrelated;
    assert(nv_rs_event_work_close(wb) == 0);
    mock_cur_work = NULL;
    /* Closing the last control wakes control_wait. */
    assert(mock_wake_calls == 1);
    assert(mock_live_allocs == 0);

    nv_rs_event_workqueue_destroy();
    assert(mock_last_wait_cond == 1);
    assert(mock_live_allocs == 0 && mock_lock_depth == 0);
}

static void test_close_guards_and_pending_leak_retention(void)
{
    reset_mocks();
    assert(nv_rs_event_workqueue_init() == 0);

    struct cb_ctx ctx = { .id = 30 };
    struct nv_rs_event_work *w = NULL;
    assert(nv_rs_event_work_create(record_cb, &ctx, &w) == 0);

    /* NULL owner -> -EINVAL; non-process context -> -EWOULDBLOCK. */
    assert(nv_rs_event_work_close(NULL) == -EINVAL);
    mock_process_ctx = 0;
    assert(nv_rs_event_work_close(w) == -EWOULDBLOCK);
    mock_process_ctx = 1;

    /* Simulate a stuck pending item surviving flush_workqueue:
     * close must WARN_ON, return -EBUSY, retain owner and controls count. */
    assert(nv_rs_event_work_enqueue(w) == 0);
    mock_flush_skip_drain = 1;
    assert(nv_rs_event_work_close(w) == -EBUSY);
    assert(mock_flush_calls == 1);
    assert(mock_warn_calls == 1);
    assert(mock_wake_calls == 0);
    assert(mock_live_allocs == 2); /* owner + queued message both retained */

    /* Further enqueue on the stopping owner fails with -EBUSY. */
    assert(nv_rs_event_work_enqueue(w) == -EBUSY);
    assert(mock_live_allocs == 2);

    /* Once the work drains, a retry close frees owner and wakes control_wait. */
    mock_flush_skip_drain = 0;
    assert(nv_rs_event_work_close(w) == 0);
    assert(mock_flush_calls == 2);
    assert(ctx.calls == 1);
    assert(mock_wake_calls == 1);
    assert(mock_live_allocs == 0);

    nv_rs_event_workqueue_destroy();
    assert(mock_last_wait_cond == 1);
    assert(mock_live_allocs == 0 && mock_lock_depth == 0);
}

static void test_destroy_waits_for_live_control(void)
{
    reset_mocks();
    assert(nv_rs_event_workqueue_init() == 0);

    struct cb_ctx ctx = { .id = 40 };
    struct nv_rs_event_work *w = NULL;
    assert(nv_rs_event_work_create(record_cb, &ctx, &w) == 0);

    /* With a live control, wait_event first observes controls != 0, then proceeds
     * once the control closes and drops controls to 0. */
    mock_wait_release_owner = w;
    nv_rs_event_workqueue_destroy();
    assert(mock_wait_false_polls == 1);
    assert(mock_wait_event_calls == 2);
    assert(mock_last_wait_cond == 1);
    assert(mock_wake_calls == 1);
    assert(mock_wq_destroy_calls == 1);
    assert(mock_live_allocs == 0 && mock_lock_depth == 0);
}

int main(void)
{
    test_workqueue_init_and_destroy();
    test_create_validation_and_oom();
    test_enqueue_ordering_errors_and_stopping();
    test_close_guards_and_pending_leak_retention();
    test_destroy_waits_for_live_control();
    puts("event_work_adapter host tests: ok");
    return 0;
}
"""


@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class EventWorkAdapterHostTests(unittest.TestCase):
    def test_event_work_adapter_behavior(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            (inc / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
            (inc / "slab.h").write_text(MOCK_SLAB_H, encoding="utf-8")
            (inc / "sched.h").write_text(MOCK_SCHED_H, encoding="utf-8")
            (inc / "atomic.h").write_text(MOCK_ATOMIC_H, encoding="utf-8")
            (inc / "spinlock.h").write_text(MOCK_SPINLOCK_H, encoding="utf-8")
            (inc / "workqueue.h").write_text(MOCK_WORKQUEUE_H, encoding="utf-8")
            (inc / "wait.h").write_text(MOCK_WAIT_H, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / "event_work_adapter_test"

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
                    str(KERNEL_NVIDIA / "event_work_adapter.c"),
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
            self.assertIn("event_work_adapter host tests: ok", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
