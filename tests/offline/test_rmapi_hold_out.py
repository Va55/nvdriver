#!/usr/bin/env python3
"""While memory of a process moves, its calls wait at the RM API node's lock and those of others go on (SD-243)."""

import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

HARNESS = r"""
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <unistd.h>
typedef uint32_t u32;
#define likely(x) (x)
#define unlikely(x) (x)
#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_SEQ_CST)
#define WRITE_ONCE(x, v) __atomic_store_n(&(x), v, __ATOMIC_SEQ_CST)
static _Thread_local u32 current;
static _Thread_local _Atomic bool *interrupted;
#define task_tgid_nr(task) (task)
static pthread_mutex_t nv_rs_rmapi_lock = PTHREAD_MUTEX_INITIALIZER;
#define mutex_trylock(m) (pthread_mutex_trylock(m) == 0)
#define mutex_lock(m) pthread_mutex_lock(m)
#define mutex_lock_interruptible(m) pthread_mutex_lock(m)
#define mutex_unlock(m) pthread_mutex_unlock(m)
static atomic_int nv_rs_rmapi_lock_waiters;
#define atomic_inc(a) atomic_fetch_add(a, 1)
#define atomic_dec(a) atomic_fetch_sub(a, 1)
static atomic_int sleepers;
/* a waiter sees a cleared process only after the wake, as one that sleeps in the kernel does */
#define DECLARE_WAIT_QUEUE_HEAD(name) atomic_int name
#define wake_up_all(wq) atomic_fetch_add(wq, 1)
#define wait_event_interruptible(wq, cond) ({ int rc_ = 0, seen_; \
    atomic_inc(&sleepers); \
    while (seen_ = atomic_load(&wq), !(cond)) { \
        while (atomic_load(&wq) == seen_ && !(interrupted && *interrupted)) usleep(100); \
        if (interrupted && *interrupted) { rc_ = -EINTR; break; } } \
    atomic_dec(&sleepers); rc_; })
#define wait_event(wq, cond) ((void)wait_event_interruptible(wq, cond))
@CODE@
static atomic_int entered;
static _Atomic bool signal_pending;
static void *owner(void *interruptible)
{
    current = 7;
    if (interruptible) {
        interrupted = &signal_pending;
        assert(nv_rs_rmapi_lock_acquire_interruptible() == -EINTR);
        return NULL;
    }
    nv_rs_rmapi_lock_acquire();
    atomic_inc(&entered);
    pthread_mutex_unlock(&nv_rs_rmapi_lock);
    return NULL;
}
static void sleeping(int count)
{
    while (atomic_load(&sleepers) != count)
        usleep(100);
}
int main(void)
{
    pthread_t waits, gives_up;

    alarm(20);
    current = 1; /* the process that moves the memory */
    nv_rs_rmapi_lock_acquire();
    nv_rs_rmapi_hold_out(7);
    assert(!pthread_create(&waits, NULL, owner, NULL));
    assert(!pthread_create(&gives_up, NULL, owner, &signal_pending));
    pthread_mutex_unlock(&nv_rs_rmapi_lock); /* between two parts */
    sleeping(2);

    /* another process gets in, both ways, and the owner does not */
    current = 9;
    nv_rs_rmapi_lock_acquire();
    pthread_mutex_unlock(&nv_rs_rmapi_lock);
    assert(nv_rs_rmapi_lock_acquire_interruptible() == 0);
    pthread_mutex_unlock(&nv_rs_rmapi_lock);
    assert(atomic_load(&entered) == 0);

    /* a signal ends the wait, without the lock */
    signal_pending = true;
    pthread_join(gives_up, NULL);
    assert(mutex_trylock(&nv_rs_rmapi_lock));
    assert(atomic_load(&entered) == 0);

    nv_rs_rmapi_hold_out(0);
    pthread_mutex_unlock(&nv_rs_rmapi_lock);
    pthread_join(waits, NULL);
    assert(atomic_load(&entered) == 1 && atomic_load(&nv_rs_rmapi_lock_waiters) == 0);
    return 0;
}
"""


class HoldOut(unittest.TestCase):
    def test_only_the_held_out_process_waits(self) -> None:
        source = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")
        start = source.index("static u32 nv_rs_rmapi_held_out;")
        code = source[start : source.index("#ifndef NV_RS_PCI_TEST_EDU", start)]
        self.assertIn("nv_rs_rmapi_lock_acquire_interruptible(void)", code)
        with tempfile.TemporaryDirectory() as tmp:
            c, exe = Path(tmp, "test.c"), Path(tmp, "test")
            c.write_text(HARNESS.replace("@CODE@", code), encoding="utf-8")
            subprocess.run(["cc", "-std=gnu11", "-Wall", "-Werror", "-pthread", c, "-o", exe], check=True)
            subprocess.run([exe], check=True, timeout=30)


if __name__ == "__main__":
    unittest.main()
