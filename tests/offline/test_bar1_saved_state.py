"""Distinguish the static BAR1 enforcement bound from verified telemetry."""

import re
import sys
import unittest

if __package__:
    from ._modeset_source import extract_function
    from .test_aer_static_bar1_limit import FIXTURE, ROOT
else:
    from _modeset_source import extract_function
    from test_aer_static_bar1_limit import FIXTURE, ROOT

sys.path.insert(0, str(ROOT / "tests/kernel-module-gate"))
from c_fixture import run_c_harness

SOURCE = ROOT / "kernel-open/nvidia/rmapi_node.c"

STUBS = r"""
#include <stdio.h>
#include <stdlib.h>

#define HZ 1000
#define U64_MAX UINT64_MAX
#define lockdep_assert_held(lock) ((void)(lock))
#define pr_warn(...) abort()

struct nv_rs_gpu_owner { int id; };

static struct mutex nv_rs_dyn_bar1_lock, nv_rs_rmapi_lock;
static unsigned int publish_calls;

static void nv_rs_rmapi_lock_acquire(void) { mutex_lock(&nv_rs_rmapi_lock); }
static void nv_rs_rmapi_node_unlock(void) { mutex_unlock(&nv_rs_rmapi_lock); }
static void nv_rs_dmabuf_revoke_bar1_above(struct pci_dev *pdev, u64 static_end)
{
    (void)pdev;
    (void)static_end;
    publish_calls++;
}
static void nv_rs_dmabuf_drop_pdev_pins(struct pci_dev *pdev) { (void)pdev; }

/* These callbacks belong to reversible native-export quiesce. The loss fixture
 * takes the permanent revocation path and must never reach them. */
static u64 nv_rs_dmabuf_block_pdev_runtime(struct pci_dev *pdev, bool *was_held)
{
    (void)pdev;
    (void)was_held;
    abort();
}
static int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *pdev, unsigned long deadline,
                                           bool pm_lost)
{
    (void)pdev;
    (void)deadline;
    (void)pm_lost;
    abort();
}
static void nv_rs_rmapi_rollback_native_dmabuf_retry(struct pci_dev *pdev,
                                                    unsigned long deadline, u64 gen)
{
    (void)pdev;
    (void)deadline;
    (void)gen;
    abort();
}
static int nv_rs_notify_modeset_bar1_op_until_gen(u32 gpu_id, u32 op,
                                                 bool has_deadline, unsigned long deadline,
                                                 bool has_gen, int slot, unsigned int gen)
{
    (void)gpu_id;
    (void)has_deadline;
    (void)deadline;
    (void)has_gen;
    (void)slot;
    (void)gen;
    assert(op == NV_RS_BAR1_OP_REVOKE_LOST);
    return 0;
}

static int nv_rs_rmapi_revoke_dyn_bar1_runtime(u32 gpu_id, bool pm_lost, u32 op,
                                             bool has_deadline, unsigned long deadline,
                                             bool has_gen, int target_slot,
                                             unsigned int target_gen);
"""

CHECKS = r"""
static struct pci_dev pdev = { .id = 1 }, peer = { .id = 2 };
static struct nv_rs_gpu_owner owner = { .id = 1 }, peer_owner = { .id = 2 };
static const u32 gpu_id = 0x101, peer_id = 0x102;
static const u64 static_end = 128ULL << 20, next_end = 64ULL << 20;

static void expect_limit(struct pci_dev *dev, bool bounded, u64 expected)
{
    u64 output = UINT64_MAX;
    unsigned int calls = publish_calls;
    int revokes = revoke_dyn_calls;

    assert(nv_rs_rmapi_pdev_bar1_static_limit(dev, &output) == bounded);
    assert(output == (bounded ? expected : UINT64_MAX));
    assert(publish_calls == calls && revoke_dyn_calls == revokes);
}

static void resume_verified(void)
{
    assert(nv_rs_rmapi_runtime_userd_ready_until(gpu_id, true, false, 0,
                                                 false, 0, false, 0, NULL) == 0);
}

static void expect_sample(struct nv_rs_gpu_owner *binding, int error, u64 expected)
{
    u64 output = UINT64_MAX;
    unsigned int calls = publish_calls;
    int revokes = revoke_dyn_calls;

    assert(nv_rs_rmapi_read_bar1_static_bytes(binding, &output) == error);
    assert(output == (error ? UINT64_MAX : expected));
    assert(publish_calls == calls && revoke_dyn_calls == revokes);
}

static void check_unknown_and_preverified_ceiling(void)
{
    expect_limit(&pdev, false, 0);

    /* GSP setup sets this ceiling before switching and verifying the root.
     * At this point a failed restore can deliberately keep the bound in force. */
    nv_rs_rmapi_bar1_static_ready(gpu_id, static_end);
    expect_limit(&pdev, true, static_end);
    expect_sample(&owner, -ENODATA, 0);
    assert(!nv_rs_rmapi_gpu_nodes[0].dyn_bar1_runtime_live);

    /* With a successful restore the caller withdraws the early bound. */
    nv_rs_rmapi_bar1_static_clear(gpu_id);
    expect_limit(&pdev, false, 0);

    /* A verified static-only publication presents the very same bound and
     * runtime-live state as the early publication above. */
    nv_rs_rmapi_bar1_static_ready(gpu_id, static_end);
    expect_limit(&pdev, true, static_end);
    assert(!nv_rs_rmapi_gpu_nodes[0].dyn_bar1_runtime_live);
    expect_sample(&owner, -ENODATA, 0);
    puts("unknown, early ceiling, withdrawal, and verified static ceiling");
}

static void check_pm_commit(void)
{
    const u64 extended = 8ULL << 30;
    u64 ticket = nv_rs_rmapi_bar1_sample_begin(&owner);

    assert(ticket);
    expect_sample(&owner, -ENODATA, 0);
    nv_rs_rmapi_bar1_sample_update(ticket, &extended);
    expect_sample(&owner, 0, extended);
    expect_limit(&pdev, true, static_end);
    nv_rs_rmapi_set_pm_bar1_committed(gpu_id, true);
    expect_sample(&owner, -ENODATA, 0);
    assert(nv_rs_rmapi_commit_bar1_with_op_until(gpu_id, NV_RS_BAR1_OP_COMMIT_PM_SUSPEND,
                                                 true, jiffies + 100) == 0);
    assert(nv_rs_rmapi_gpu_nodes[0].dyn_bar1_static_end == static_end);
    nv_rs_rmapi_bar1_static_ready(gpu_id, next_end);
    expect_limit(&pdev, true, 0);
    resume_verified();
    expect_limit(&pdev, true, static_end);
    nv_rs_rmapi_bar1_sample_update(ticket, &extended);
    expect_sample(&owner, -ENODATA, 0);
    puts("PM commit, ignored publication, and verified enforcement restore");
}

static void check_zero_and_restart(void)
{
    const u64 zero = 0;
    u64 old = nv_rs_rmapi_bar1_sample_begin(&owner), ticket;

    /* The dynamic-only GV100 setup publishes a genuine empty static prefix. */
    assert(old);
    nv_rs_rmapi_dyn_bar1_ready(gpu_id, 0);
    expect_limit(&pdev, true, 0);
    assert(nv_rs_rmapi_gpu_nodes[0].dyn_bar1_runtime_live);
    expect_sample(&owner, -ENODATA, 0);
    nv_rs_rmapi_bar1_sample_update(old, &zero);
    expect_sample(&owner, 0, 0);

    nv_rs_rmapi_bar1_static_ready(gpu_id, static_end);
    assert(nv_rs_rmapi_commit_runtime_bar1(gpu_id));
    assert(!nv_rs_rmapi_gpu_nodes[0].dyn_bar1_pm_lost);
    assert(!nv_rs_rmapi_gpu_nodes[0].pm_bar1_committed);
    expect_limit(&pdev, true, 0);
    expect_sample(&owner, -ENODATA, 0);
    resume_verified();
    expect_limit(&pdev, true, 0);
    nv_rs_rmapi_bar1_static_ready(gpu_id, next_end);
    expect_limit(&pdev, true, next_end);
    ticket = nv_rs_rmapi_bar1_sample_begin(&owner);
    assert(ticket && ticket != old);
    nv_rs_rmapi_bar1_sample_update(ticket, &next_end);
    nv_rs_rmapi_bar1_sample_update(old, &zero);
    nv_rs_rmapi_bar1_sample_update(old, NULL);
    expect_sample(&owner, 0, next_end);
    nv_rs_rmapi_bar1_sample_update(ticket, NULL);
    nv_rs_rmapi_bar1_sample_update(ticket, &next_end);
    expect_sample(&owner, -ENODATA, 0);
    expect_limit(&pdev, true, next_end);
    puts("empty static prefix, retired zero bound, and new runtime publication");
}

static void check_loss_and_rebind(void)
{
    const unsigned int old_gen = nv_rs_rmapi_gpu_nodes[0].generation;
    const unsigned int calls = publish_calls;
    int revokes = revoke_dyn_calls;
    u64 old = nv_rs_rmapi_bar1_sample_begin(&owner), ticket;

    assert(old);
    nv_rs_rmapi_bar1_sample_update(old, &next_end);
    assert(nv_rs_rmapi_revoke_runtime_userd_op_gen(gpu_id, true, NV_RS_BAR1_OP_REVOKE_LOST,
                                                  false, 0, true, 0, old_gen, NULL) == 0);
    assert(revoke_dyn_calls == revokes + 1);
    assert(nv_rs_rmapi_gpu_nodes[0].dyn_bar1_pm_lost);
    nv_rs_rmapi_bar1_static_ready(gpu_id, static_end);
    assert(publish_calls == calls);
    expect_limit(&pdev, true, 0);
    resume_verified();
    expect_limit(&pdev, true, 0);
    nv_rs_rmapi_bar1_sample_update(old, &next_end);
    expect_sample(&owner, -ENODATA, 0);

    /* Model removal and slot initialization on a new binding at the same BDF. */
    nv_rs_rmapi_gpu_nodes[0].live = false;
    expect_limit(&pdev, false, 0);
    nv_rs_rmapi_gpu_nodes[0] = (struct nv_rs_rmapi_gpu_node){
        .live = true, .gpu_id = gpu_id, .pdev = &pdev, .generation = old_gen + 1,
        .owner = &owner,
    };
    expect_limit(&pdev, false, 0);
    nv_rs_rmapi_bar1_static_ready(gpu_id, static_end);
    ticket = nv_rs_rmapi_bar1_sample_begin(&owner);
    assert(ticket && ticket != old);
    nv_rs_rmapi_bar1_sample_update(ticket, &static_end);
    nv_rs_rmapi_bar1_sample_update(old, NULL);
    assert(nv_rs_rmapi_revoke_runtime_userd_op_gen(gpu_id, true, NV_RS_BAR1_OP_REVOKE_LOST,
                                                  false, 0, true, 0, old_gen, NULL) == 0);
    assert(revoke_dyn_calls == revokes + 1);
    expect_limit(&pdev, true, static_end);
    expect_limit(&peer, true, next_end);
    expect_sample(&owner, 0, static_end);
    expect_sample(&peer_owner, 0, next_end);
    puts("lost bound, new binding, stale revoke rejection, and unaffected peer");
}

int main(void)
{
    nv_rs_rmapi_gpu_nodes[0] = (struct nv_rs_rmapi_gpu_node){
        .live = true, .gpu_id = gpu_id, .pdev = &pdev, .generation = 1, .owner = &owner,
    };
    nv_rs_rmapi_gpu_nodes[1] = (struct nv_rs_rmapi_gpu_node){
        .live = true, .gpu_id = peer_id, .pdev = &peer, .generation = 1, .owner = &peer_owner,
    };
    nv_rs_rmapi_bar1_static_ready(peer_id, next_end);
    nv_rs_rmapi_bar1_sample_update(nv_rs_rmapi_bar1_sample_begin(&peer_owner), &next_end);
    check_unknown_and_preverified_ceiling();
    check_pm_commit();
    check_zero_and_restart();
    check_loss_and_rebind();
    return 0;
}
"""


class Bar1SavedStateTests(unittest.TestCase):
    def test_saved_enforcement_state_across_provider_and_lifetime_transitions(self) -> None:
        # Extend the existing host declarations for generation-qualified loss.
        header = (ROOT / "kernel-open/nvidia/rmapi_node.h").read_text()
        operations = re.search(r"enum nv_rs_bar1_op \{[^}]+\};", header).group()
        harness = re.sub(r"enum nv_rs_bar1_op \{[^}]+\};", operations, FIXTURE)
        harness = harness.replace(
            "    u32 gpu_id;",
            "    u32 gpu_id;\n    unsigned int generation;\n    struct nv_rs_gpu_owner *owner;\n"
            "    u64 bar1_sample_ticket, bar1_sample_runtime_seq, bar1_sample_bytes;\n"
            "    bool bar1_sample_verified;",
        )
        harness = harness.replace("    u32 userd_gpu_id;", "    u32 userd_gpu_id;\n    int gpu;\n    u32 generation;")
        signatures = (
            "static bool nv_rs_mutex_lock_pair(",
            "static bool nv_rs_bar1_gen_live(",
            "static int nv_rs_rmapi_revoke_runtime_userd_op_gen(",
            "static struct nv_rs_rmapi_gpu_node *nv_rs_rmapi_bar1_sample_node(",
            "static bool nv_rs_rmapi_bar1_sample_available(",
            "static bool nv_rs_rmapi_bar1_sample_current(",
            "u64 nv_rs_rmapi_bar1_sample_begin(",
            "void nv_rs_rmapi_bar1_sample_update(",
            "int nv_rs_rmapi_read_bar1_static_bytes(",
            "static void nv_rs_rmapi_bar1_publish_state(",
            "void nv_rs_rmapi_bar1_static_ready(",
            "void nv_rs_rmapi_bar1_static_clear(",
            "void nv_rs_rmapi_dyn_bar1_ready(",
            "bool nv_rs_rmapi_pdev_bar1_static_limit(",
            "static int nv_rs_rmapi_revoke_dyn_bar1_runtime(",
            "static int nv_rs_rmapi_commit_bar1_with_op_until(",
            "static void nv_rs_rmapi_commit_bar1_with_op(",
            "static void nv_rs_rmapi_set_pm_bar1_committed(",
            "u64 nv_rs_rmapi_commit_runtime_bar1(",
            "static int nv_rs_rmapi_runtime_userd_ready_until(",
        )
        production = SOURCE.read_text()
        functions = [extract_function(production, signature) for signature in signatures]
        source = "\n".join((harness, STUBS, *functions, CHECKS))
        run_c_harness("bar1_saved_state", source, ("-std=c11",))


if __name__ == "__main__":
    unittest.main()
