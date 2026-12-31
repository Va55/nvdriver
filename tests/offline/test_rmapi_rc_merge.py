"""The deferred RC ring's merge of requests for one instance, its insert, its retry of a request and
its worker with a request that waits (kernel-open/nvidia/rmapi_node.c).

An Xid 31 request is one non-replayable / Pascal MMU fault record (VA_HI:VA_LO in ex_mask:detail,
INFO in warp_esr), so only matching fault VAs coalesce (keeping the first record whole), while
distinct fault VAs remain separate instead of combining address words of different faults. The
other Xids keep their merge rules.
"""

from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
_VM_TESTS = str(ROOT / "tests/vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import run_probe  # noqa: E402
SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

HARNESS = r"""
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define max(a, b) ((a) > (b) ? (a) : (b))
/* REQ */
/* Whether the GPU of each slot has MMU_NACK. */
static bool gv100 = true;
static bool nv_rs_gpu_has_mmu_nack(u32 gpu_id) { (void)gpu_id; return gv100; }
/* MERGE */
static int check(const char *what, struct nv_rs_pgraph_rc_req s, u32 ex, u32 det, u32 esr)
{
    if (s.ex_mask == ex && s.detail == det && s.warp_esr == esr)
        return 0;
    printf("%s: got %x %x %x want %x %x %x\n", what, s.ex_mask, s.detail, s.warp_esr, ex, det, esr);
    return 1;
}
static bool merge(struct nv_rs_pgraph_rc_req *slot, u32 xid, u32 ex, u32 det, u32 esr)
{
    return nv_rs_pgraph_rc_merge_slot(slot, slot->runtime_gen, slot->inst_ptr, xid, ex, det, esr, 0);
}
int main(void)
{
    int bad = 0;
    /* Channel Xid 31: matching VA coalesces and keeps the first fault whole; distinct VAs and
     * later channel starts stay separate. */
    struct nv_rs_pgraph_rc_req mmu = { .inst_ptr = 0x1000, .xid_code = 31, .ex_mask = 1, .detail = 0x4000, .warp_esr = 0x80 };
    bad |= !merge(&mmu, 31, 1, 0x4000, 0x10100);
    bad |= check("xid31 matching VA keeps the first fault", mmu, 1, 0x4000, 0x80);
    bad |= merge(&mmu, 31, 2, 0x8000, 0x10100);
    bad |= merge(&mmu, 31, 1, 0x8000, 0x10100);
    bad |= merge(&mmu, 31, 2, 0x4000, 0x10100);
    bad |= check("xid31 distinct VA does not merge", mmu, 1, 0x4000, 0x80);
    /* One from after another start is a fault of its own even at the same VA. */
    bad |= nv_rs_pgraph_rc_merge_slot(&mmu, 0, 0x1000, 31, 1, 0x4000, 0x10100, 1) || mmu.restarts;
    bad |= check("xid31 of another run", mmu, 1, 0x4000, 0x80);
    /* Diagnostic-only Xid 31 (`inst_ptr == 0`): exact duplicate VA coalesces regardless of
     * restarts, while distinct VAs stay separate. */
    struct nv_rs_pgraph_rc_req diag_mmu = { .inst_ptr = 0, .xid_code = 31, .ex_mask = 1, .detail = 0x4000, .warp_esr = 0x80 };
    bad |= !nv_rs_pgraph_rc_merge_slot(&diag_mmu, 0, 0, 31, 1, 0x4000, 0x10100, 1);
    bad |= check("diag xid31 matching VA coalesces", diag_mmu, 1, 0x4000, 0x80);
    bad |= merge(&diag_mmu, 31, 2, 0x8000, 0x10100);
    bad |= merge(&diag_mmu, 31, 1, 0x8000, 0x10100);
    bad |= merge(&diag_mmu, 31, 2, 0x4000, 0x10100);
    bad |= check("diag xid31 distinct VA does not merge", diag_mmu, 1, 0x4000, 0x80);
    struct nv_rs_pgraph_rc_req gr = { .xid_code = 13, .ex_mask = 1, .detail = 0, .warp_esr = 0 };
    bad |= !merge(&gr, 13, 2, 0x55, 0x66);
    bad |= check("xid13 ORs the mask, fills empty words", gr, 3, 0x55, 0x66);
    /* { first, second, kept, detail }: MMU_NACK (0x20) gives way to any other error, also to one without a
     * warp ESR (0). The place goes with it. */
    static const u32 esr[][4] = {
        { 0x20, 0x20, 0x20, 1 }, { 0x20, 0xe, 0xe, 2 }, { 0xe, 0x20, 0xe, 1 }, { 0x20, 0, 0, 2 },
        { 0, 0x20, 0, 1 }, { 0xe, 0xd, 0xe, 1 },
    };
    for (u32 i = 0; i < sizeof(esr) / sizeof(esr[0]); i++) {
        struct nv_rs_pgraph_rc_req sm = { .xid_code = 13, .detail = 1, .warp_esr = esr[i][0] };
        bad |= !merge(&sm, 13, 0, 2, esr[i][1]);
        bad |= check("an MMU_NACK hides no other error", sm, 0, esr[i][3], esr[i][2]);
    }
    /* On a GP10x the first warp error stays, also 0x20. */
    gv100 = false;
    struct nv_rs_pgraph_rc_req old = { .xid_code = 13, .detail = 1, .warp_esr = 0x20 };
    bad |= !merge(&old, 13, 0, 2, 0xe);
    bad |= check("0x20 stays on a GP10x", old, 0, 1, 0x20);
    old.warp_esr = 0;
    bad |= !merge(&old, 13, 0, 2, 0x20);
    bad |= check("0x20 fills an empty word on a GP10x", old, 0, 1, 0x20);
    gv100 = true;
    struct nv_rs_pgraph_rc_req pbdma = { .xid_code = 32, .ex_mask = 1, .detail = 1, .warp_esr = 0x20 };
    bad |= !merge(&pbdma, 32, 2, 2, 2);
    bad |= check("xid32 ORs every word", pbdma, 3, 3, 0x22);
    struct nv_rs_pgraph_rc_req pbcrc = { .xid_code = 80, .ex_mask = 1, .detail = 1, .warp_esr = 0x20 };
    bad |= !merge(&pbcrc, 80, 2, 2, 2);
    bad |= check("xid80 ORs every word", pbcrc, 3, 3, 0x22);
    /* Another instance, runtime or Xid is another request. */
    static const u32 xids[] = { 8, 13, 31, 32, 48, 80 };
    for (u32 i = 0; i < 6; i++) {
        struct nv_rs_pgraph_rc_req one = { .runtime_gen = 1, .inst_ptr = 1, .xid_code = xids[i] };
        bad |= nv_rs_pgraph_rc_merge_slot(&one, 2, 1, xids[i], 1, 1, 1, 0);
        bad |= nv_rs_pgraph_rc_merge_slot(&one, 1, 2, xids[i], 1, 1, 1, 0);
        for (u32 j = 0; j < 6; j++)
            if (i != j)
                bad |= merge(&one, xids[j], 1, 1, 1);
        bad |= one.xid_code != xids[i];
        bad |= check("other requests stay apart", one, 0, 0, 0);
    }
    return bad;
}
"""

RETRY_HARNESS = r"""
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define max(a, b) ((a) > (b) ? (a) : (b))
#define NV_RS_PGRAPH_RC_GPU_RING_CAP 64u
#define NV_RS_RMAPI_MAX_GPUS 2
#define spin_lock_irqsave(lock, flags) ((void)(flags = 0))
#define spin_unlock_irqrestore(lock, flags) ((void)(flags))
#define queue_work(queue, work) ((void)0)
static bool nv_rs_gpu_has_mmu_nack(u32 gpu_id) { return gpu_id == 7; }
/* CODE */
static struct nv_rs_pgraph_rc_gpu_queue nv_rs_pgraph_rc_gpus[NV_RS_RMAPI_MAX_GPUS];
static bool nv_rs_pgraph_rc_stopping, nv_rs_pgraph_rc_inflight_stale;
static u32 lines;
static void nv_rs_pgraph_rc_log_gone(u32 gpu_id, u32 xid_code, u64 inst_ptr, u32 warp_esr)
{
    lines += gpu_id == 7 && xid_code == 13 && inst_ptr == 0x1000 && warp_esr == 3;
}
/* RETRY */
/* The queue has 2 reservations. Returns whether the request got the right result. */
static int check(const char *what, u64 epoch, bool stale, u32 logged, u32 reserved, u32 count)
{
    struct nv_rs_pgraph_rc_req req = { .gpu_id = 7, .inst_ptr = 0x1000, .xid_code = 13,
                                       .ex_mask = 1, .detail = 2, .warp_esr = 3 };
    struct nv_rs_pgraph_rc_gpu_queue *q = &nv_rs_pgraph_rc_gpus[1];
    *q = (struct nv_rs_pgraph_rc_gpu_queue){ .gpu_id = 7, .epoch = 5, .reserved = 2 };
    nv_rs_pgraph_rc_inflight_stale = stale;
    lines = 0;
    if (nv_rs_pgraph_rc_requeue_retry(&req, epoch) && lines == logged &&
        q->reserved == reserved && q->count == count)
        return 0;
    printf("%s: %u lines, %u reserved, %u queued\n", what, lines, q->reserved, q->count);
    return 1;
}
int main(void)
{
    int bad = check("queued again", 5, false, 0, 1, 1);
    bad |= check("channel gone", 5, true, 1, 1, 0);
    bad |= check("queue purged", 4, false, 1, 2, 0);
    bad |= check("channel gone and queue purged", 4, true, 1, 2, 0);
    return bad;
}
"""

# The worker with an MMU_NACK that waits for the recovery of a cancelled MMU fault. `msleep` is where
# other work arrives and where the wait ends.
WAIT_HARNESS = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define max(a, b) ((a) > (b) ? (a) : (b))
struct work_struct { int unused; };
#define NV_RS_PGRAPH_RC_GPU_RING_CAP 64u
#define NV_RS_PGRAPH_RC_MAX_QUIESCE_RETRIES 3u
#define NV_RS_RMAPI_MAX_GPUS 2
#define spin_lock_irqsave(lock, flags) ((void)(flags = 0))
#define spin_unlock_irqrestore(lock, flags) ((void)(flags))
#define queue_work(queue, work) ((void)0)
#define wake_up_all(wq) ((void)0)
#define wait_event(wq, done) assert(done)
#define mutex_unlock(lock) ((void)0)
#define nv_rs_rmapi_node_unlock() mutex_unlock(&nv_rs_rmapi_lock)
static u32 aborted;
static void pr_err(const char *format, ...) { (void)format; aborted++; }
static u32 xids_without_context;
static void pr_err_ratelimited(const char *format, ...)
{
    xids_without_context += strstr(format, "without valid FECS_CURRENT_CTX") != NULL;
}
static int state, *nv_rs_rmapi_state = &state;
static void nv_rs_rmapi_lock_acquire(void) {}
static void nv_rs_rmapi_service_interrupts_for_gpu(u32 gpu_id) { (void)gpu_id; }
/* The lines for an MMU_NACK that was read without a context. */
static u32 nacks_without_context;
static void nv_rs_pgraph_rc_log_gone(u32 gpu_id, u32 xid_code, u64 inst_ptr, u32 warp_esr)
{
    nacks_without_context += gpu_id == 7 && xid_code == 13 && !inst_ptr && warp_esr == 0x20;
}
/* A GV100 is GPU 7, and GPU 8 is a GP10x. */
static bool nv_rs_gpu_has_mmu_nack(u32 gpu_id) { return gpu_id == 7; }
/* CODE */
static struct nv_rs_pgraph_rc_gpu_queue nv_rs_pgraph_rc_gpus[NV_RS_RMAPI_MAX_GPUS];
static bool nv_rs_pgraph_rc_stopping, nv_rs_pgraph_rc_inflight, nv_rs_pgraph_rc_inflight_stale;
static bool nv_rs_pgraph_rc_delayed_armed;
static unsigned long nv_rs_pgraph_rc_delayed_deadline;
static u32 nv_rs_pgraph_rc_inflight_gpu_id, nv_rs_pgraph_rc_gpu_cursor;
static u64 nv_rs_pgraph_rc_inflight_inst_ptr, nv_rs_pgraph_rc_next_epoch;
static bool nv_rs_pgraph_rc_inflight_is_stale(void) { return nv_rs_pgraph_rc_inflight_stale; }
static u32 abandons;
static void nv_rs_rmapi_rc_abandon_pgraph_fault(u32 gpu_id, u64 runtime_gen, u64 inst_ptr, u32 xid_code)
{
    (void)gpu_id; (void)runtime_gen; (void)xid_code;
    assert(inst_ptr == 0x1000u);
    abandons++;
}

/* The request of instance WAITER waits while `recovery_to_come`. */
#define WAITER 0x1000u
static bool recovery_to_come, quiesce_busy;
static u32 sleeps, asked, others, other_gpu, asked_after_end;
static void nv_rs_rmapi_handle_rc_fault_ex(u32 gpu_id, bool deferred, u64 runtime_gen, u64 inst_ptr,
                                           u64 fault_info, u32 xid_code, u32 warp_esr, u64 restarts,
                                           bool *retry, bool *waits)
{
    (void)deferred; (void)runtime_gen; (void)fault_info; (void)xid_code; (void)warp_esr;
    *retry = *waits = false;
    if (!inst_ptr || nv_rs_pgraph_rc_inflight_stale)
        return;
    if (inst_ptr != WAITER) {
        others++;
        other_gpu += gpu_id == 8;
        return;
    }
    /* The newest of its two errors, also after each wait. */
    assert(restarts == 4);
    asked++;
    if (recovery_to_come)
        *retry = *waits = true;
    else if (quiesce_busy)
        *retry = true;
    else
        asked_after_end++;
}
static void msleep(u32 ms);
/* FUNCTIONS */
static enum { RECOVERED, GPU_GONE, CHANNEL_FREED, UNLOAD, BUSY } end;
static void add_after(u32 gpu, u64 inst, u32 esr, u64 restarts)
{
    nv_rs_rmapi_schedule_pgraph_rc_fault(gpu, 1, inst, 13, 1, 0, esr, restarts, 0);
}
static void add(u32 gpu, u64 inst, u32 esr) { add_after(gpu, inst, esr, 0); }
static void msleep(u32 ms)
{
    assert(ms == 5 && ++sleeps < 1000);
    /* A producer finds no place: the waiting request keeps its own. */
    if (sleeps == 1) {
        assert(!nv_rs_rmapi_pgraph_rc_reserve_slot(7, false));
        add(8, 0x9000, 0xe);
    }
    if (sleeps != 200)
        return;
    recovery_to_come = false;
    if (end == GPU_GONE)
        nv_rs_pgraph_rc_drain_gpu(7, false);
    if (end == CHANNEL_FREED)
        nv_rs_rmapi_cancel_pgraph_rc_faults_for_inst(7, WAITER);
    if (end == UNLOAD) {
        nv_rs_pgraph_rc_stopping = true;
        nv_rs_pgraph_rc_reset_all_locked();
    }
    quiesce_busy = end == BUSY;
}
int main(void)
{
    for (end = RECOVERED; end <= BUSY; end++) {
        struct work_struct work = {0};
        u32 i, left = 0;

        memset(nv_rs_pgraph_rc_gpus, 0, sizeof(nv_rs_pgraph_rc_gpus));
        nv_rs_pgraph_rc_stopping = false;
        recovery_to_come = true;
        quiesce_busy = false;
        aborted = abandons = sleeps = asked = others = other_gpu = asked_after_end = 0;
        nacks_without_context = xids_without_context = 0;
        add_after(7, WAITER, 0x20, 3);
        add_after(7, WAITER, 0x20, 4);
        add_after(7, WAITER, 0x20, 3);
        add(7, 0, 0x20);
        /* On a GP10x the same request is an error: the Xid that it has without this change. */
        add(8, 0, 0x20);
        for (i = 1; i < NV_RS_PGRAPH_RC_GPU_RING_CAP; i++)
            add(7, WAITER + 0x1000 * i, 0xe);
        nv_rs_pgraph_rc_work_fn(&work);
        if (nacks_without_context != 1 || xids_without_context != 1) {
            printf("end %d: %u MMU_NACK lines and %u Xids without a context\n", end, nacks_without_context,
                   xids_without_context);
            return 1;
        }
        for (i = 0; i < NV_RS_RMAPI_MAX_GPUS; i++)
            left += nv_rs_pgraph_rc_gpus[i].count + nv_rs_pgraph_rc_gpus[i].reserved +
                    nv_rs_pgraph_rc_gpus[i].dropped_count;
        /* The 63 others and the other GPU's were handled during the wait; nothing is left. */
        if (others != 64 || other_gpu != 1 || left || sleeps < 200 || asked < 200 ||
            asked_after_end != (end == RECOVERED) || aborted != (end == BUSY) || abandons != (end == BUSY) ||
            (end == BUSY && sleeps != 200 + NV_RS_PGRAPH_RC_MAX_QUIESCE_RETRIES)) {
            printf("end %d: others %u (%u), left %u, sleeps %u, asked %u (%u after), aborted %u\n", end,
                   others, other_gpu, left, sleeps, asked, asked_after_end, aborted);
            return 1;
        }
    }
    return 0;
}
"""


class RcMergeTests(unittest.TestCase):
    def run_harness(self, harness, name):
        cc = shutil.which("cc") or shutil.which("gcc")
        if cc is None:
            self.skipTest("no C compiler")
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "rc.c"
            binary = Path(directory) / "rc"
            source.write_text(harness)
            subprocess.run([cc, "-std=c11", "-Wall", "-Werror", source, "-o", binary], check=True)
            run_probe(binary, name)

    def test_queue_and_retry(self):
        text = SOURCE.read_text()

        def part(start):
            found = re.search("^" + re.escape(start) + r".*?^\}(?:;|$)", text, re.M | re.S)
            self.assertIsNotNone(found, start)
            return found.group()

        code = [
            "struct nv_rs_pgraph_rc_req {",
            "struct nv_rs_pgraph_rc_gpu_queue {",
            "static bool nv_rs_pgraph_rc_merge_slot(",
            "static bool nv_rs_pgraph_rc_gpu_idle_locked(",
        ]
        harness = RETRY_HARNESS.replace("/* CODE */", "\n".join(part(start) for start in code))
        retry = part("static bool nv_rs_pgraph_rc_requeue_retry(")
        harness = harness.replace("/* RETRY */", retry)
        self.run_harness(harness, "rmapi_rc_retry")

    def test_a_waiting_request(self):
        text = SOURCE.read_text()

        def part(start):
            found = re.search("^" + re.escape(start) + r"[^;]*?\n\{.*?^\}", text, re.M | re.S)
            self.assertIsNotNone(found, start)
            return found.group()

        def struct(name):
            found = re.search(r"^struct " + name + r" \{.*?^\};", text, re.M | re.S)
            self.assertIsNotNone(found, name)
            return found.group()

        code = [struct("nv_rs_pgraph_rc_req"), struct("nv_rs_pgraph_rc_gpu_queue")]
        functions = [
            "static bool nv_rs_is_mmu_nack(",
            "static bool nv_rs_pgraph_rc_merge_slot(",
            "static void nv_rs_pgraph_rc_fill_req(",
            "static void nv_rs_pgraph_rc_clear_gpu_locked(",
            "static void nv_rs_pgraph_rc_reset_all_locked(",
            "static struct nv_rs_pgraph_rc_gpu_queue *nv_rs_pgraph_rc_find_or_alloc_gpu_locked(",
            "static bool nv_rs_pgraph_rc_gpu_idle_locked(",
            "u64 nv_rs_rmapi_pgraph_rc_reserve_slot(",
            "void nv_rs_rmapi_pgraph_rc_release_slots(",
            "static bool nv_rs_pgraph_rc_gpu_inflight(",
            "static bool nv_rs_pgraph_rc_requeue_retry(",
            "static void nv_rs_rmapi_abandon_rc_fault(",
            "static void nv_rs_pgraph_rc_work_fn(struct work_struct *work)",
            "static void nv_rs_pgraph_rc_drain_gpu(u32 gpu_id, bool wait_inflight)",
            "void nv_rs_rmapi_cancel_pgraph_rc_faults_for_inst(",
            "void nv_rs_rmapi_schedule_pgraph_rc_fault(",
        ]
        harness = WAIT_HARNESS.replace("/* CODE */", "\n".join(code))
        harness = harness.replace("/* FUNCTIONS */", "\n".join(part(start) for start in functions))
        self.run_harness(harness, "rmapi_rc_wait")

    def test_merge_rules(self):
        text = SOURCE.read_text()
        req = re.search(r"^struct nv_rs_pgraph_rc_req \{.*?^\};", text, re.M | re.S)
        merge = re.search(r"^static bool nv_rs_pgraph_rc_merge_slot\(.*?^\}", text, re.M | re.S)
        self.assertIsNotNone(req)
        self.assertIsNotNone(merge)
        harness = HARNESS.replace("/* REQ */", req.group()).replace("/* MERGE */", merge.group())
        self.run_harness(harness, "rmapi_rc_merge")


if __name__ == "__main__":
    unittest.main()
