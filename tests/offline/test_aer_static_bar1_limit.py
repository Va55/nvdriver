#!/usr/bin/env python3
"""Offline C-compile unit test for static BAR1 limit handling across AER/PM commits."""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


def extract_function(rel_path: str, qualifiers: str, name: str) -> str:
    source = (ROOT / rel_path).read_text()
    pattern = rf"(?m)^{re.escape(qualifiers)} {re.escape(name)}\([\s\S]*?\n\}}"
    match = re.search(pattern, source)
    if not match:
        raise AssertionError(f"could not find `{qualifiers} {name}` in {rel_path}")
    return match.group()


FIXTURE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef uint32_t u32;
typedef uint64_t u64;

enum nv_rs_bar1_op {
    NV_RS_BAR1_OP_COMMIT_PM_SUSPEND = 1,
    NV_RS_BAR1_OP_COMMIT_RUNTIME = 6,
};

struct pci_dev { int id; };
struct mutex { int dummy; };
struct list_head { struct list_head *next, *prev; };
struct nv_rs_rmapi_file {
    u32 userd_gpu_id;
    struct list_head userd_link;
};

struct nv_rs_rmapi_gpu_node {
    bool live;
    u32 gpu_id;
    struct pci_dev *pdev;
    bool pascal_userd_gpu;
    bool userd_runtime_live;
    bool userd_runtime_quiescing;
    bool userd_pm_lost;
    bool dyn_bar1_runtime_live;
    bool dyn_bar1_runtime_quiescing;
    bool dyn_bar1_pm_lost;
    bool dyn_bar1_configured;
    u64 dyn_bar1_static_end;
    bool pm_bar1_committed;
    u64 pm_bar1_gen;
    u64 runtime_bar1_seq;
    u64 userd_rollback_seq;
    u64 dyn_bar1_rollback_seq;
    u64 dyn_bar1_rollback_static_end;
    u64 dyn_bar1_static_rollback_seq;
    u64 runtime_dmabuf_gen;
};

#define NV_RS_RMAPI_MAX_GPUS 2
#define spin_lock_irqsave(lock, flags) do { (void)(lock); (flags) = 0; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(lock); (void)(flags); } while (0)
#define mutex_lock(m) do { (void)(m); } while (0)
#define mutex_unlock(m) do { (void)(m); } while (0)
#define time_after(a, b) ((long)((a) - (b)) > 0)
#define list_for_each_entry_safe(pos, n, head, member) \
    for ((pos) = NULL, (n) = NULL; false; (void)(head), (void)(pos), (void)(n))

static unsigned long jiffies;
static int nv_rs_rmapi_gpu_dev_lock;
static struct mutex nv_rs_rmapi_userd_revoke_lock;
static struct mutex nv_rs_rmapi_userd_lock;
static struct mutex nv_rs_dyn_bar1_revoke_lock;
static struct list_head nv_rs_rmapi_userd_files;
static struct nv_rs_rmapi_gpu_node nv_rs_rmapi_gpu_nodes[NV_RS_RMAPI_MAX_GPUS];
static int revoke_dyn_calls;

static bool nv_rs_mutex_lock_until(struct mutex *m, unsigned long deadline)
{
    (void)m;
    (void)deadline;
    return true;
}

static int nv_rs_rmapi_revoke_userd_locked_until(struct nv_rs_rmapi_file *f,
                                                 bool has_deadline,
                                                 unsigned long deadline,
                                                 bool *userd_locked)
{
    (void)f;
    (void)has_deadline;
    (void)deadline;
    if (userd_locked)
        *userd_locked = true;
    return 0;
}

static int nv_rs_rmapi_revoke_dyn_bar1_matching_locked_until(bool check_gen, u32 gpu_id, u64 gen,
                                                             bool has_slot, int slot, u32 target_gen,
                                                             bool has_deadline, unsigned long deadline)
{
    (void)check_gen;
    (void)gpu_id;
    (void)gen;
    (void)has_slot;
    (void)slot;
    (void)target_gen;
    (void)has_deadline;
    (void)deadline;
    return 0;
}

static struct pci_dev *pci_dev_get(struct pci_dev *pdev) { return pdev; }
static void pci_dev_put(struct pci_dev *pdev) { (void)pdev; }
static void nv_rs_dmabuf_revoke_dyn_bar1(struct pci_dev *pdev) { (void)pdev; revoke_dyn_calls++; }
static void nv_rs_dmabuf_flush_unpins(void) {}
static void nv_rs_dmabuf_mark_runtime_committed(struct pci_dev *pdev, u64 expected_rt_gen)
{
    (void)pdev;
    (void)expected_rt_gen;
}

static int nv_rs_notify_modeset_bar1_op_until(u32 gpu_id, u32 op,
                                              bool has_deadline, unsigned long deadline)
{
    (void)gpu_id;
    (void)op;
    (void)has_deadline;
    (void)deadline;
    return 0;
}
"""

CHECKS = r"""
int main(void)
{
    const u32 gpu_id = 0x101u;
    const u64 static_end = 0x10000000ULL;
    struct pci_dev pdev = { .id = 1 };
    u64 limit = 0;

    memset(nv_rs_rmapi_gpu_nodes, 0, sizeof(nv_rs_rmapi_gpu_nodes));
    nv_rs_rmapi_gpu_nodes[0] = (struct nv_rs_rmapi_gpu_node){
        .live = true,
        .gpu_id = gpu_id,
        .pdev = &pdev,
        .dyn_bar1_configured = true,
        .dyn_bar1_static_end = static_end,
    };

    /* 1. Steady state exposes published static limit. */
    assert(nv_rs_rmapi_pdev_bar1_static_limit(&pdev, &limit));
    assert(limit == static_end);

    /* 2. No-worker AER/PM suspend commit gates limit to 0 while committed,
     *    yet keeps dyn_bar1_static_end so verified resume restores it. */
    nv_rs_rmapi_set_pm_bar1_committed(gpu_id, true);
    assert(nv_rs_rmapi_commit_bar1_with_op_until(gpu_id, NV_RS_BAR1_OP_COMMIT_PM_SUSPEND,
                                                 true, jiffies + 100) == 0);
    assert(nv_rs_rmapi_gpu_nodes[0].dyn_bar1_static_end == static_end);
    limit = 0xdeadULL;
    assert(nv_rs_rmapi_pdev_bar1_static_limit(&pdev, &limit));
    assert(limit == 0);

    assert(nv_rs_rmapi_runtime_userd_ready_until(gpu_id, true, false, 0,
                                                 false, 0, false, 0, NULL) == 0);
    limit = 0;
    assert(nv_rs_rmapi_pdev_bar1_static_limit(&pdev, &limit));
    assert(limit == static_end);

    /* 3. dyn_bar1_pm_lost also fails closed at limit 0. */
    nv_rs_rmapi_gpu_nodes[0].dyn_bar1_pm_lost = true;
    limit = 0xdeadULL;
    assert(nv_rs_rmapi_pdev_bar1_static_limit(&pdev, &limit));
    assert(limit == 0);
    nv_rs_rmapi_gpu_nodes[0].dyn_bar1_pm_lost = false;

    /* 4. Runtime BAR1 teardown commit zeroes dyn_bar1_static_end so resume
     *    cannot reopen exports without republishing BAR1 geometry. */
    nv_rs_rmapi_set_pm_bar1_committed(gpu_id, true);
    assert(nv_rs_rmapi_commit_bar1_with_op_until(gpu_id, NV_RS_BAR1_OP_COMMIT_RUNTIME,
                                                 false, 0) == 0);
    assert(nv_rs_rmapi_gpu_nodes[0].dyn_bar1_static_end == 0);
    assert(revoke_dyn_calls == 1);
    assert(nv_rs_rmapi_runtime_userd_ready_until(gpu_id, true, false, 0,
                                                 false, 0, false, 0, NULL) == 0);
    limit = 0xdeadULL;
    assert(nv_rs_rmapi_pdev_bar1_static_limit(&pdev, &limit));
    assert(limit == 0);
    return 0;
}
"""


class AerStaticBar1LimitTests(unittest.TestCase):
    def test_static_limit_preserved_on_pm_commit_and_zeroed_on_runtime_commit(self) -> None:
        src_text = "\n".join((
            FIXTURE,
            extract_function("kernel-open/nvidia/rmapi_node.c", "bool", "nv_rs_rmapi_pdev_bar1_static_limit"),
            extract_function("kernel-open/nvidia/rmapi_node.c", "static bool", "nv_rs_mutex_lock_pair"),
            extract_function("kernel-open/nvidia/rmapi_node.c", "static int", "nv_rs_rmapi_commit_bar1_with_op_until"),
            extract_function("kernel-open/nvidia/rmapi_node.c", "static void", "nv_rs_rmapi_set_pm_bar1_committed"),
            extract_function("kernel-open/nvidia/rmapi_node.c", "static int", "nv_rs_rmapi_runtime_userd_ready_until"),
            CHECKS,
        ))
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "aer_static_bar1_limit.c"
            binary = Path(tmp) / "aer_static_bar1_limit"
            src.write_text(src_text)
            subprocess.run(
                [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Werror", str(src), "-o", str(binary)],
                check=True,
            )
            subprocess.run([str(binary)], check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
