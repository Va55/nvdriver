#!/usr/bin/env python3
"""Offline C-compile unit test for bounded-slice retry in nv_rs_rmapi_restore_runtime_bar1_seq()."""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


def extract_function(rel_path: str, ret_type: str, name: str) -> str:
    source = (ROOT / rel_path).read_text()
    pattern = rf"(?m)^{re.escape(ret_type)} {re.escape(name)}\([\s\S]*?\n\}}"
    match = re.search(pattern, source)
    if not match:
        raise AssertionError(f"could not find `{ret_type} {name}` in {rel_path}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint32_t u32;
typedef uint64_t u64;

#define NV_RS_BAR1_OP_RESTORE_RUNTIME 7U

struct mutex { bool locked; };
struct rw_semaphore { int readers; };

struct pci_dev { int dummy; };
static struct pci_dev test_pdev;
static unsigned long jiffies = 10;
static struct mutex nv_rs_bar1_op_locks[2];
static struct rw_semaphore nv_rs_modeset_bar1_revoke_rwsem;
static int test_slot = 0;
static u64 test_seq = 5;
static int calls;
static int native_snapshot_calls;
static bool native_snapshot_saw_op_lock;
static int native_restore_calls;
static bool native_restore_saw_op_lock;
static unsigned long native_restore_deadline;
static u64 native_restore_gen;
static int native_restore_fail_before_ok;
static int pci_puts;
static int sleeps;
static int busy_before_ok;
static int op_lock_timeouts;
static int rwsem_timeouts;
static bool bump_seq_on_sleep;
static bool saw_bad_flags;
static unsigned long last_deadline;
static int deadline_checks;

static unsigned long msecs_to_jiffies(unsigned int ms) { return ms / 10; }
static int nv_rs_bar1_gpu_slot(u32 gpu_id) { (void)gpu_id; return test_slot; }
static u64 nv_rs_rmapi_runtime_bar1_seq(u32 gpu_id) { (void)gpu_id; return test_seq; }
static struct pci_dev *nv_rs_rmapi_take_native_dmabuf_restore_target(u32 gpu_id,
                                                                      u64 expected_seq,
                                                                      u64 *expected_rt_gen_out)
{
    (void)gpu_id;
    (void)expected_seq;
    native_snapshot_calls++;
    native_snapshot_saw_op_lock = nv_rs_bar1_op_locks[0].locked;
    if (expected_rt_gen_out)
        *expected_rt_gen_out = 42u;
    return &test_pdev;
}
static bool nv_rs_dmabuf_restore_runtime_bounded(struct pci_dev *pdev, unsigned long deadline,
                                                 u64 expected_rt_gen)
{
    assert(pdev == &test_pdev);
    native_restore_calls++;
    native_restore_saw_op_lock = nv_rs_bar1_op_locks[0].locked;
    native_restore_deadline = deadline;
    native_restore_gen = expected_rt_gen;
    if (native_restore_fail_before_ok > 0) {
        native_restore_fail_before_ok--;
        jiffies = deadline;
        return false;
    }
    return true;
}
static void pci_dev_put(struct pci_dev *pdev)
{
    assert(pdev == &test_pdev);
    pci_puts++;
}

static void check_fresh_deadline(unsigned long deadline)
{
    if (deadline <= jiffies)
        saw_bad_flags = true;
    if (deadline_checks > 0 && deadline <= last_deadline)
        saw_bad_flags = true;
    last_deadline = deadline;
    deadline_checks++;
}

static bool nv_rs_mutex_lock_until(struct mutex *m, unsigned long deadline)
{
    assert(!m->locked);
    check_fresh_deadline(deadline);
    if (op_lock_timeouts > 0) {
        op_lock_timeouts--;
        /* Simulate waiting until the current slice deadline expires. */
        jiffies = deadline;
        return false;
    }
    m->locked = true;
    return true;
}
static void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = false; }
static bool nv_rs_down_read_until(struct rw_semaphore *s, unsigned long deadline)
{
    assert(deadline > jiffies);
    if (rwsem_timeouts > 0) {
        rwsem_timeouts--;
        /* Simulate waiting until the current slice deadline expires. */
        jiffies = deadline;
        return false;
    }
    s->readers++;
    return true;
}
static void up_read(struct rw_semaphore *s) { assert(s->readers > 0); s->readers--; }

static void msleep(unsigned int ms)
{
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);
    jiffies += ms ? ms : 1;
    sleeps++;
    if (bump_seq_on_sleep)
        test_seq++;
}

static int (*nv_rs_modeset_bar1_revoke_fn)(u32 gpu_id, u32 op,
                                           bool has_deadline, unsigned long deadline);

static int fake_revoke(u32 gpu_id, u32 op, bool has_deadline, unsigned long deadline)
{
    (void)gpu_id;
    assert(op == NV_RS_BAR1_OP_RESTORE_RUNTIME);
    if (!has_deadline || deadline <= jiffies)
        saw_bad_flags = true;
    calls++;
    if (busy_before_ok > 0) {
        busy_before_ok--;
        /* Simulate blocking until the slice deadline expires inside NVKMS. */
        jiffies = deadline;
        return -EBUSY;
    }
    return 0;
}
"""

CHECKS = r"""
int main(void)
{
    nv_rs_modeset_bar1_revoke_fn = fake_revoke;

    /* 1. Transient -EBUSY advances jiffies past each slice deadline and retries with a fresh one. */
    jiffies = 10; calls = 0; sleeps = 0; deadline_checks = 0; last_deadline = 0;
    busy_before_ok = 2; op_lock_timeouts = 0; rwsem_timeouts = 0;
    bump_seq_on_sleep = false; test_seq = 5;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 5u);
    assert(calls == 3 && sleeps == 2 && deadline_checks == 3);
    assert(!saw_bad_flags);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 2. If runtime_bar1_seq advances while locks are released after -EBUSY, stop retrying. */
    jiffies = 100; calls = 0; sleeps = 0; deadline_checks = 0; last_deadline = 0;
    busy_before_ok = 5; op_lock_timeouts = 0; rwsem_timeouts = 0;
    bump_seq_on_sleep = true; test_seq = 5;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 5u);
    assert(calls == 1 && sleeps == 1 && deadline_checks == 2);
    assert(!saw_bad_flags);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 3. op-lock timeout advances jiffies past expiry and retries with fresh deadlines. */
    jiffies = 200; calls = 0; sleeps = 0; deadline_checks = 0; last_deadline = 0;
    busy_before_ok = 0; op_lock_timeouts = 2; rwsem_timeouts = 0;
    bump_seq_on_sleep = false; test_seq = 5;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 5u);
    assert(calls == 1 && sleeps == 2 && deadline_checks == 3);
    assert(!saw_bad_flags);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 4. rwsem timeout releases op-lock and stops if runtime_bar1_seq advances during sleep. */
    jiffies = 300; calls = 0; sleeps = 0; deadline_checks = 0; last_deadline = 0;
    busy_before_ok = 0; op_lock_timeouts = 0; rwsem_timeouts = 1;
    bump_seq_on_sleep = true; test_seq = 5;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 5u);
    assert(calls == 0 && sleeps == 1 && deadline_checks == 2);
    assert(!saw_bad_flags);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 5. NULL modeset callback snapshots under op-lock, unlocks, then runs bounded native restore. */
    nv_rs_modeset_bar1_revoke_fn = NULL;
    jiffies = 400; calls = 0; native_snapshot_calls = 0; native_snapshot_saw_op_lock = false;
    native_restore_calls = 0; native_restore_saw_op_lock = true; native_restore_deadline = 0;
    native_restore_gen = 0; pci_puts = 0;
    sleeps = 0; deadline_checks = 0; last_deadline = 0;
    test_seq = 9;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 9u);
    assert(calls == 0 && native_snapshot_calls == 1 && native_snapshot_saw_op_lock);
    assert(native_restore_calls == 1 && !native_restore_saw_op_lock);
    assert(native_restore_deadline > jiffies && native_restore_gen == 42u && pci_puts == 1);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 6. Stale sequence skips native dma-buf restore even when modeset callback is NULL. */
    native_restore_calls = 0; test_seq = 10;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 9u);
    assert(native_restore_calls == 0);
    assert(!nv_rs_bar1_op_locks[0].locked);
    assert(nv_rs_modeset_bar1_revoke_rwsem.readers == 0);

    /* 7. Transient native dma-buf restore refusal retries until accepted or seq advances. */
    jiffies = 500; calls = 0; sleeps = 0; native_restore_calls = 0;
    native_restore_fail_before_ok = 2; bump_seq_on_sleep = false; test_seq = 11;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 11u);
    assert(native_restore_calls == 3 && sleeps == 2 && !native_restore_saw_op_lock);
    assert(native_restore_deadline > jiffies);
    assert(!nv_rs_bar1_op_locks[0].locked);

    jiffies = 600; calls = 0; sleeps = 0; native_restore_calls = 0;
    native_restore_fail_before_ok = 5; bump_seq_on_sleep = true; test_seq = 12;
    nv_rs_rmapi_restore_runtime_bar1_seq(0x101u, 12u);
    assert(native_restore_calls == 1 && sleeps == 1 && !native_restore_saw_op_lock);
    assert(!nv_rs_bar1_op_locks[0].locked);
    return 0;
}
"""


class AerRuntimeRestoreRetryTests(unittest.TestCase):
    def test_restore_runtime_bar1_seq_yields_locks_on_ebusy_and_stops_on_seq_bump(self) -> None:
        src_text = "\n".join((
            FIXTURE,
            extract_function("kernel-open/nvidia/rmapi_node.c", "void", "nv_rs_rmapi_restore_runtime_bar1_seq"),
            CHECKS,
        ))
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "aer_runtime_restore_retry.c"
            binary = Path(tmp) / "aer_runtime_restore_retry"
            src.write_text(src_text)
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Werror", str(src), "-o", str(binary)],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
