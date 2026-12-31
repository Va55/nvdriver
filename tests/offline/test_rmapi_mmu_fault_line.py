"""Run nv_rs_rmapi_handle_rc_fault_ex for the records of the deferred worker and read its log line."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_VM_TESTS = str(Path(__file__).resolve().parents[1] / "vm")
if _VM_TESTS not in sys.path:
    sys.path.insert(0, _VM_TESTS)
from cc_helper import cc_cmd, run_probe  # noqa: E402


SOURCE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia/rmapi_node.c"
TEXT = (
    "MMU Fault: ENGINE GRAPHICS GPC0 GPCCLIENT_T1_0 faulted @ 0xde_adbe0000. "
    "Fault is of type FAULT_PDE ACCESS_TYPE_WRITE"
)
TAIL = "notified=1 gr_st=0xa ctx=0xb eng=0xc)"


def handler() -> str:
    text = SOURCE.read_text()
    begin = text.index("static bool nv_rs_gpu_has_mmu_nack(")
    assert text.index("static u32 nv_rs_rmapi_handle_rc_fault_ex(") > begin
    end = text.index("\n}\n", text.index("static u32 nv_rs_rmapi_handle_rc_fault_ex("))
    return text[begin:end + 3]


class MmuFaultLine(unittest.TestCase):
    def test_lines_of_the_deferred_worker(self):
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "mmu_fault_line"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                check=True, text=True,
                input=FIXTURE.replace("HANDLER", handler()).replace("TEXT", f'"{TEXT}"'),
            )
            done = run_probe(exe, "rmapi_mmu_fault_line", capture_output=True, text=True)
        self.assertEqual(
            done.stdout.splitlines(),
            [
                "recover xid=31 info=0x10100",
                "NVRM: Xid (PCI:0000:0a:00.0): 31, Channel 00000008, TSG 3, "
                f"{TEXT} (info=0x10100 inst=0x12345000 {TAIL}",
                "recover xid=13 info=0x10100",
                "NVRM: Xid (PCI:0000:0a:00.0): 13, Channel 00000008, TSG 3, "
                f"ExDetail 0xdeadbe0000 warp_esr=0x10100 (inst=0x12345000 {TAIL}",
                # Requests that find no channel to stop. An MMU_NACK belongs to the Xid 31 of its fault: no Xid.
                # An MMU fault keeps its line. The others get none, as before.
                "recover xid=13 info=0x20",
                "NVRM: GPU 0000:0a:00.0: inst=0x12345000 warp_esr=0x20: "
                "MMU_NACK, the answer to a cancelled MMU fault, stops no channel",
                "recover xid=13 info=0xe",
                "recover xid=48 info=0x20",
                "recover xid=31 info=0x10100",
                f"NVRM: Xid (PCI:0000:0a:00.0): 31, {TEXT} (info=0x10100 inst=0x12345000) "
                "stops no channel: its channel is gone or started again since",
                # The second MMU fault of a run that its Xid 31 ended: a line, but no second Xid.
                "recover xid=31 info=0x10100",
                f"NVRM: GPU 0000:0a:00.0: another fault of a channel that its Xid 31 stopped: {TEXT} "
                "(info=0x10100 inst=0x12345000)",
                "recover xid=13 info=0x20",
                "recover xid=13 info=0x20",
                "recover xid=13 info=0x20",
                "recover xid=13 info=0xe",
            ],
        )


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
typedef uint32_t u32;
typedef uint64_t u64;
#define pr_err(...) printf(__VA_ARGS__)
#define pr_err_ratelimited pr_err
#define pr_info_ratelimited pr_err
#define nv_rs_rmapi_node_unlock() (locked = false)
#define task_pid_nr(task) ((task)->pid)
static struct { int pid; const char *comm; } task = {1, "worker"}, *current = &task;
static int state, *nv_rs_rmapi_state = &state;
#define READ_ONCE(x) (x)
#define NV_RS_RMAPI_MAX_GPUS 2
/* A GV100. */
static struct nv_rs_rmapi_gpu_node { bool live; u32 gpu_id, boot0; } nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS] = {
    {false, 0xa00, 0x140000a1}, {true, 0xa00, 0x140000a1}};
static bool locked, gone, second, waiting, busy;
static void nv_rs_rmapi_lock_acquire(void) { locked = true; }
static bool nv_rs_pgraph_rc_inflight_is_stale(void) { return false; }
static u32 nv_rs_rmapi_rc_recover_fault(u32 gpu_id, u64 inst_ptr, u32 xid_code, bool cancelled,
                                        u32 *ch, u32 *tsg, u32 *diag, bool *stale, bool *retry)
{
    assert(!stale);
    return 0;
}
static u32 nv_rs_rmapi_rc_recover_pgraph_fault(u32 gpu_id, u64 runtime_gen, u64 inst_ptr,
                                               u32 xid_code, u32 mmu_fault_info, u64 restarts,
                                               u32 *ch, u32 *tsg, u32 *diag, bool *stale, bool *retry)
{
    assert(locked && gpu_id == 0xa00 && runtime_gen == 7 && inst_ptr == 0x12345000 && restarts == 5);
    printf("recover xid=%u info=0x%x\n", xid_code, mmu_fault_info);
    if (busy) {
        *retry = true;
        return 0;
    }
    if (gone) {
        *stale = true;
        *retry = waiting;
        return second;
    }
    *ch = 8;
    *tsg = 3;
    diag[0] = 0xa;
    diag[1] = 0xb;
    diag[2] = 0xc;
    return 1;
}
static void nv_rs_rmapi_mmu_fault_text(u32 gpu_id, u64 va, u32 info, char *out, size_t len)
{
    assert(locked && gpu_id == 0xa00 && va == 0xdeadbe0000ull && info == 0x10100);
    assert((size_t)snprintf(out, len, "%s", TEXT) < len);
}

HANDLER

int main(void)
{
    static const u32 xids[] = {31, 13};
    bool retry = true;

    for (int i = 0; i < 2; i++) {
        assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull,
                                              xids[i], 0x10100, 5, &retry, NULL) == 1);
        assert(!retry && !locked);
    }
    gone = true;
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0x20, 5, &retry, NULL) == 0);
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0xe, 5, &retry, NULL) == 0);
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 48, 0x20, 5, &retry, NULL) == 0);
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 31, 0x10100, 5, &retry, NULL) == 0);
    second = true;
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 31, 0x10100, 5, &retry, NULL) == 0);
    second = false;
    /* On a GP104 0x20 is a warp error of its own, and a gone request of it logs nothing, as each other one.
     * The same for a GPU that is gone. */
    nv_rs_rmapi_gpu_nodes[1].boot0 = 0x134000a1;
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0x20, 5, &retry, NULL) == 0);
    nv_rs_rmapi_gpu_nodes[1] = (struct nv_rs_rmapi_gpu_node){false, 0xa00, 0x140000a1};
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0x20, 5, &retry, NULL) == 0);
    /* A wait logs nothing and is told apart from a busy IRQ handle. */
    bool waits = false;
    waiting = true;
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0x20, 5, &retry, &waits) == 0);
    assert(retry && waits);
    /* A busy interrupt handle is no wait: its three tries count. */
    busy = true;
    assert(nv_rs_rmapi_handle_rc_fault_ex(0xa00, true, 7, 0x12345000, 0xdeadbe0000ull, 13, 0xe, 5, &retry, &waits) == 0);
    assert(retry && !waits);
    return 0;
}
"""


if __name__ == "__main__":
    unittest.main()
