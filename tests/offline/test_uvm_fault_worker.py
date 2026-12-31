"""The reasons of the UVM fault worker for cancelled faults that stock's nvidia-uvm.ko left to nvidia_rs, and for
managed pages that its take left out (kernel-open/nvidia/uvm_node.c): the worker delivers the faults, maps the pages and
then drops the reason itself."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402

SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/uvm_node.c"

HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
struct work_struct { int unused; };
typedef int atomic_t;
static int interleave_clear_mask;
static inline int mock_atomic_read(atomic_t *a)
{
    int v = *a;
    if (interleave_clear_mask) {
        *a &= ~interleave_clear_mask;
        interleave_clear_mask = 0;
    }
    return v;
}
static inline void mock_atomic_or(int v, atomic_t *a)
{
    if (interleave_clear_mask) {
        *a &= ~interleave_clear_mask;
        interleave_clear_mask = 0;
    }
    *a |= v;
}
static inline void mock_atomic_andnot(int v, atomic_t *a)
{
    if (interleave_clear_mask) {
        *a &= ~interleave_clear_mask;
        interleave_clear_mask = 0;
    }
    *a &= ~v;
}
#define atomic_read(a) mock_atomic_read(a)
#define atomic_set(a, v) (*(a) = (v))
#define atomic_or(v, a) mock_atomic_or((v), (a))
#define atomic_andnot(v, a) (assert(!in_worker || node_locked), mock_atomic_andnot((v), (a)))
#define ATOMIC_INIT(v) (v)
static int nv_rs_uvm_fault_work, nv_rs_uvm_fault_legacy_mutex, nv_rs_uvm_fault_poll_mutex, nv_rs_uvm_lock;
static u32 nv_rs_uvm_fault_poll_r620_count;
static bool nv_rs_uvm_fault_poll_closed, node_locked, queued;
/* The worker never takes the mutex of a stopper, which waits for it. */
static bool in_worker;
#define mutex_lock(m) assert(!in_worker || (m) != &nv_rs_uvm_fault_poll_mutex)
#define mutex_unlock(m) ((void)(m))
#define mutex_trylock(m) (true)
#define DEFINE_SPINLOCK(n) int n
#define spin_lock(l) assert((*(l))++ == 0)
#define spin_unlock(l) assert((*(l))-- == 1)
#define queue_delayed_work(wq, work, delay) (queued = true)
#define cancel_delayed_work_sync(work) (queued = false)
#define pr_info(...) ((void)0)
static char xid[256], note[256];
#define pr_err(...) snprintf(xid, sizeof(xid), __VA_ARGS__)
#define pr_info_ratelimited(...) snprintf(note, sizeof(note), __VA_ARGS__)
static u32 rmapi_tries, fail_rmapi_try;
static bool nv_rs_rmapi_node_trylock(void)
{
    assert(!node_locked);
    if (++rmapi_tries == fail_rmapi_try)
        return false;
    return node_locked = true;
}
static void nv_rs_rmapi_node_unlock(void) { node_locked = false; }
/* Cancelled faults of stock's rings, and whether their recovery asks to come again. */
static u32 cancels, delivered;
/* Passes until the pages that a take left out are mapped. */
static u32 owed_passes;
static bool busy, second, pending_replay, notify_during_pass;
void nv_rs_uvm_fault_poll_start(void);
static u32 nv_rs_uvm_service_replayable_faults(bool legacy, u32 *mapped, u32 *replays, u32 *gpu,
                                               u64 *inst, u64 *va, bool *keep_legacy_polling)
{
    (void)mapped; (void)replays;
    *keep_legacy_polling = legacy && pending_replay;
    if (notify_during_pass) {
        notify_during_pass = false;
        assert(legacy);
        nv_rs_uvm_fault_poll_start();
    }
    if (legacy && owed_passes)
        owed_passes--;
    if (legacy && cancels) {
        cancels--;
        *gpu = 7;
        *inst = 0x1000;
        *va = 0x7000;
    }
    return 0;
}
static u32 nv_rs_rmapi_rc_recover_fault(u32 gpu, u64 inst, u32 xid, bool cancelled, u32 *ch,
                                        u32 *tsg, u32 *diag, bool *stale, bool *retry)
{
    assert(gpu == 7 && inst == 0x1000 && xid == 31 && cancelled);
    (void)ch; (void)tsg; (void)diag;
    *stale = second;
    *retry = busy;
    delivered += !busy;
    return 1;
}
static void nv_rs_rmapi_requeue_replayable_cancelled(u32 gpu, u64 inst, u64 va)
{
    (void)gpu; (void)inst; (void)va;
    cancels++;
}
static bool nv_rs_rmapi_has_ready_cancelled(void) { assert(node_locked); return cancels != 0; }
static bool nv_rs_rmapi_owes_take_backfill(void) { assert(node_locked); return owed_passes != 0; }
static u32 nv_rs_uvm_service_r620(bool held) { (void)held; return 0; }
static void nv_rs_uvm_hmm_pass(void) {}
/* CODE */
static void tick(void)
{
    struct work_struct work = {0};

    assert(queued);
    queued = false;
    in_worker = true;
    nv_rs_uvm_fault_work_fn(&work);
    in_worker = false;
}
int main(void)
{
    assert(!queued && !nv_rs_uvm_fault_poll_active);
    pending_replay = true;
    nv_rs_uvm_fault_poll_start();
    tick();
    assert(queued && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_LEGACY);
    pending_replay = false;
    tick();
    assert(!queued && !nv_rs_uvm_fault_poll_active);

    /* A notification during an empty pass must survive its transition to idle. */
    nv_rs_uvm_fault_poll_start();
    notify_during_pass = true;
    tick();
    assert(queued && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_LEGACY);
    tick();
    assert(!queued && !nv_rs_uvm_fault_poll_active);

    /* Stock took the only ring: the legacy stop leaves the worker to the cancels. */
    nv_rs_uvm_fault_poll_start();
    cancels = 2;
    nv_rs_uvm_fault_poll_cancels();
    nv_rs_uvm_fault_poll_stop();
    busy = true;
    tick();
    assert(queued && cancels == 2 && !delivered);
    busy = false;
    tick();
    assert(delivered == 2 && !cancels && !queued && !nv_rs_uvm_fault_poll_active);
    /* With a serviced ring the worker goes on for that one only. */
    pending_replay = true;
    nv_rs_uvm_fault_poll_start();
    cancels = 1;
    nv_rs_uvm_fault_poll_cancels();
    tick();
    assert(delivered == 3 && queued && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_LEGACY);
    nv_rs_uvm_fault_poll_stop();
    pending_replay = false;
    assert(!queued);
    /* A second page of a run that its Xid 31 ended: a line, but no second Xid. */
    assert(strstr(xid, "31, Channel") && !note[0]);
    xid[0] = 0;
    second = true;
    cancels = 1;
    nv_rs_uvm_fault_poll_start();
    nv_rs_uvm_fault_poll_cancels();
    tick();
    assert(delivered == 4 && !xid[0] && strstr(note, "FaultVA 0x7000 (inst=0x1000)"));
    nv_rs_uvm_fault_poll_stop();
    /* Pages that a take left out keep the worker, with no ring to service, until a pass has mapped them. */
    owed_passes = 2;
    nv_rs_uvm_fault_poll_backfill();
    nv_rs_uvm_fault_poll_stop();
    tick();
    assert(queued && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_BACKFILL);
    tick();
    assert(!queued && !nv_rs_uvm_fault_poll_active);
    /* Concurrent worker CANCEL/BACKFILL clears must not be resurrected by LEGACY/R620 updates. */
    nv_rs_uvm_fault_poll_cancels();
    interleave_clear_mask = NV_RS_UVM_FAULT_POLL_CANCEL;
    nv_rs_uvm_fault_poll_start();
    assert(interleave_clear_mask == 0);
    assert(nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_LEGACY);

    nv_rs_uvm_fault_poll_backfill();
    interleave_clear_mask = NV_RS_UVM_FAULT_POLL_BACKFILL;
    nv_rs_uvm_fault_poll_r620(true);
    assert(interleave_clear_mask == 0);
    assert(nv_rs_uvm_fault_poll_active == (NV_RS_UVM_FAULT_POLL_LEGACY | NV_RS_UVM_FAULT_POLL_R620));

    nv_rs_uvm_fault_poll_cancels();
    interleave_clear_mask = NV_RS_UVM_FAULT_POLL_CANCEL;
    nv_rs_uvm_fault_poll_stop();
    assert(interleave_clear_mask == 0);
    assert(nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_R620);

    nv_rs_uvm_fault_poll_backfill();
    interleave_clear_mask = NV_RS_UVM_FAULT_POLL_BACKFILL;
    nv_rs_uvm_fault_poll_r620(false);
    assert(interleave_clear_mask == 0);
    assert(nv_rs_uvm_fault_poll_active == 0 && !queued);

    nv_rs_uvm_fault_poll_r620(true);
    assert(queued);
    nv_rs_uvm_fault_poll_cancels();
    interleave_clear_mask = NV_RS_UVM_FAULT_POLL_CANCEL;
    nv_rs_uvm_fault_poll_r620_abandon();
    assert(interleave_clear_mask == 0);
    assert(nv_rs_uvm_fault_poll_active == 0 && queued);
    queued = false;

    /* A cancelled replayable fault still reaches Xid 31 after the ring is idle. */
    nv_rs_uvm_fault_poll_start();
    cancels = 1;
    busy = true;
    tick();
    assert(queued && cancels == 1 && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_CANCEL);
    busy = false;
    tick();
    assert(!queued && !cancels && !nv_rs_uvm_fault_poll_active);

    /* An IRQ pass leaves a second ready cancellation after hardware polling stops.
     * A competing RM caller takes the node lock between the worker's passes. */
    u32 before = delivered;
    pending_replay = false;
    cancels = 2;
    fail_rmapi_try = rmapi_tries + 2;
    nv_rs_uvm_fault_poll_start();
    tick();
    assert(delivered == before + 1 && cancels == 1);
    assert(queued && nv_rs_uvm_fault_poll_active == NV_RS_UVM_FAULT_POLL_CANCEL);
    tick();
    assert(delivered == before + 2 && !cancels && !queued && !nv_rs_uvm_fault_poll_active);

    /* A pass that did not deliver a cancellation still checks the queue. */
    nv_rs_uvm_fault_poll_r620(true);
    cancels = 1;
    tick();
    assert(delivered == before + 2 && queued && cancels == 1);
    assert(nv_rs_uvm_fault_poll_active == (NV_RS_UVM_FAULT_POLL_R620 | NV_RS_UVM_FAULT_POLL_CANCEL));
    nv_rs_uvm_fault_poll_r620(false);
    tick();
    assert(delivered == before + 3 && !cancels && !queued && !nv_rs_uvm_fault_poll_active);
    return 0;
}
"""


class UvmFaultWorker(unittest.TestCase):
    def test_the_worker_drops_its_reason_for_cancels(self):
        text = SOURCE.read_text()

        def part(pattern):
            found = re.search(pattern, text, re.M | re.S)
            self.assertIsNotNone(found, pattern)
            return found.group()

        def function(start):
            return part("^" + re.escape(start) + r"[^;]*?\n\{.*?^\}")

        code = [part(r"(?:^#define NV_RS_UVM_FAULT_POLL_\w+ \d+\n)+"),
                part(r"^static atomic_t nv_rs_uvm_fault_poll_active[^\n]*"),
                part(r"^static DEFINE_SPINLOCK\(nv_rs_uvm_fault_poll_irq_lock\);"),
                function("static void nv_rs_uvm_fault_work_fn(struct work_struct *work)"),
                function("static void nv_rs_uvm_fault_poll_set_locked("),
                function("static void nv_rs_uvm_fault_poll_want("),
                function("void nv_rs_uvm_fault_poll_start(void)"),
                function("void nv_rs_uvm_fault_poll_cancels(void)"),
                function("void nv_rs_uvm_fault_poll_backfill(void)"),
                function("void nv_rs_uvm_fault_poll_stop(void)"),
                function("static void nv_rs_uvm_fault_poll_r620_update_locked(void)"),
                function("void nv_rs_uvm_fault_poll_r620(bool on)"),
                function("void nv_rs_uvm_fault_poll_r620_abandon(void)")]
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "uvm_fault_worker"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-Wno-unused-variable",
                 "-Wno-unused-but-set-variable", "-x", "c", "-", "-o", str(exe)],
                check=True, text=True, input=HARNESS.replace("/* CODE */", "\n".join(code)),
            )
            run_probe(exe, "uvm_fault_worker")


if __name__ == "__main__":
    unittest.main()
