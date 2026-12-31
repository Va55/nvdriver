import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def function(file, name):
    source = (ROOT / "kernel-open/nvidia" / file).read_text()
    return re.search(rf"(?m)^(?:static )?(?:void|int) {name}\([^;]*?\)\n\{{[\s\S]*?\n\}}", source).group()


FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

#include <stdint.h>

typedef uint32_t u32;
typedef uint64_t u64;

struct device { bool tree_backing, cpu_dma, rmapi_dma; };
struct pci_dev { struct device dev; };
struct nv_rs_pci {
    struct device dev;
    struct pci_dev *pdev;
    unsigned refs;
    bool access, gsp_dma_retained;
    u64 gsp_dma_retire_seq;
};
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; };

#define WRITE_ONCE(x, v) ((x) = (v))
#define dev_warn(...) ((void)0)
#define DECLARE_DELAYED_WORK(name, fn) struct delayed_work name
#define DEFINE_SPINLOCK(name) bool name
#define spin_lock_irqsave(lock, flags) do { (flags) = 0; assert(!*(lock)); *(lock) = true; } while (0)
#define spin_unlock_irqrestore(lock, flags) do { (void)(flags); assert(*(lock)); *(lock) = false; } while (0)
#define msecs_to_jiffies(ms) (ms)
#define atomic_read(x) (*(x))
#define wait_event(q, condition) assert(condition)

static bool drained, timer_pending, nv_rs_uvm_lock;
static struct pci_dev pdev_stub;
static struct nv_rs_pci pci;
static unsigned callback_delay, pending_owners;
static void *cleanup_queue = (void *)1;

static void destroy_workqueue(void *queue) { assert(queue && !timer_pending); }
static u32 nv_rs_pci_gpu_id(struct nv_rs_pci *lease) { assert(lease == &pci); return 7; }
static void mutex_lock(bool *lock) { assert(!*lock); *lock = true; }
static void mutex_unlock(bool *lock) { assert(*lock); *lock = false; }
static struct device *nv_rs_pci_device(struct nv_rs_pci *lease) { return &lease->dev; }
static void nv_rs_rmapi_allocs_unmap_dev(struct device *dev)
{
    assert(drained && dev->rmapi_dma);
    dev->rmapi_dma = false;
}
static void nv_rs_uvm_retire_gpu_page_trees(struct device *dev)
{
    assert(nv_rs_uvm_lock && drained && dev->tree_backing && dev->cpu_dma);
    dev->tree_backing = false;
}
static void nv_rs_uvm_unmap_gpu_dev(struct device *dev)
{
    assert(nv_rs_uvm_lock && drained && !dev->tree_backing && dev->cpu_dma);
    dev->cpu_dma = false;
}
void nv_rs_uvm_retire_pci_dma(struct device *dev);
void nv_rs_rmapi_retire_pci_dma(struct nv_rs_pci *lease);

static bool nv_rs_gpu_pm_retry_dma_leases(u32 gpu)
{
    assert(gpu == 7 && !pci.access);
    if (!drained)
        return false;
    nv_rs_rmapi_retire_pci_dma(&pci);
    return true;
}

static void nv_rs_pci_track_retained_dma_locked(struct nv_rs_pci *lease)
{
    assert(lease == &pci && lease->access);
}
static void kref_get(unsigned *refs) { assert(*refs); (*refs)++; }
static void nv_rs_pci_put(struct nv_rs_pci *lease) { assert(lease->refs); lease->refs--; }

static void schedule_delayed_work(struct delayed_work *work, unsigned delay)
{
    assert(work);
    timer_pending = true;
    callback_delay = delay;
}

static void cancel_delayed_work_sync(struct delayed_work *work) { assert(work); timer_pending = false; }
"""

CHECKS = r"""
int main(void)
{
    pci.dev = (struct device){ true, true, true };
    pci.pdev = &pdev_stub;
    pci.refs = 1;
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 2 && pci.gsp_dma_retained);
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 2 && pci.gsp_dma_retained);
    assert(pci.dev.tree_backing && pci.dev.cpu_dma && pci.dev.rmapi_dma);
    drained = true;
    nv_rs_pci_retire_gsp_dma(&pci);
    assert(pci.refs == 1 && !pci.gsp_dma_retained);
    nv_rs_gpu_owner_queue_destroy();
    assert(!cleanup_queue && !timer_pending && pending_owners == 0);
    assert(!pci.dev.tree_backing && !pci.dev.cpu_dma && !pci.dev.rmapi_dma);

    nv_rs_uvm_queue_backing_reclaim(false);
    assert(timer_pending && callback_delay == 0);
    timer_pending = false;
    nv_rs_uvm_queue_backing_reclaim(true);
    assert(timer_pending && callback_delay > 0);
    nv_rs_rmapi_stop_backing_reclaim();
    assert(!timer_pending);
    nv_rs_uvm_queue_backing_reclaim(true);
    nv_rs_uvm_queue_backing_reclaim(false);
    assert(!timer_pending);
}
"""


# The table from which the hard interrupt posts the events of the engines, while some call changes it.
NONSTALL_FIXTURE = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

typedef unsigned int u32;
typedef unsigned long long u64;
#define NV_RS_RMAPI_MAX_GPUS 2
#define DEFINE_SPINLOCK(name) int name
#define spin_lock_irqsave(lock, flags) ((void)(flags = 0), assert(!*(lock)), *(lock) = 1)
#define spin_unlock_irqrestore(lock, flags) ((void)flags, assert(*(lock)), *(lock) = 0)
#define rcu_read_lock() ((void)0)
#define rcu_read_unlock() ((void)0)
#define unlikely(x) (x)
static unsigned posts[8];
static void nv_rs_rmapi_file_post(u64 owner) { posts[owner]++; }
"""

NONSTALL_CHECKS = r"""
enum { GPU = 7, GR = 1, CE = 2, A = 1, B = 2, C = 3 };

static void sync(u32 n, bool has_async, bool overflow)
{
    static const struct nv_rs_fast_nonstall_entry entries[] = {{GPU, GR, A}, {GPU, GR | CE, B}, {GPU, GR, C}};

    nv_rs_rmapi_nonstall_fast_sync(entries, n, NULL, 0, has_async, overflow);
}

int main(void)
{
    /* before the first table nothing can be posted: the thread has to */
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && !posts[A]);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR) == GR);
    sync(2, false, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == 0 && posts[A] == 1 && posts[B] == 1);

    /* another program allocates: the files are posted as before, nothing is owed, and the thread runs as well */
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[A] == 2 && posts[B] == 2);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR | CE) == 0);
    /* a file closes meanwhile: it is out before it is freed, the other one stays */
    nv_rs_rmapi_fast_nonstall_purge_owner(A);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[A] == 2 && posts[B] == 3);
    /* the call ends: its new event is in, and the thread is needed only if a waiter is there */
    sync(3, false, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == 0 && posts[C] == 1);
    sync(3, true, false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[C] == 2);

    /* too many files: the thread posts, also for what came during a change */
    sync(0, false, true);
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, CE) == CE && posts[B] == 5);
    sync(3, false, false);
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR | CE) == CE);

    /* the node goes: off, and it stays off */
    nv_rs_rmapi_nonstall_fast_invalidate(true);
    nv_rs_rmapi_nonstall_fast_invalidate(false);
    assert(nv_rs_rmapi_fast_post_nonstall(GPU, GR) == GR && posts[C] == 2);
    nv_rs_rmapi_fast_nonstall_reset();
    assert(nv_rs_rmapi_nonstall_fast_take_unposted(GPU, GR) == 0);
}
"""


def run_c(name, text):
    out = ROOT / "target/pci-bridge"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory(dir=out) as work:
        src = Path(tmp) / f"{name}.c"
        binary = Path(work) / name
        src.write_text(text)
        subprocess.run(
            [os.environ.get("CC", "cc"), "-std=c11", "-Wall", "-Wextra", "-Wno-unused-parameter", "-Werror", src, "-o", binary],
            check=True,
        )
        subprocess.run([binary], check=True, timeout=5)


if __name__ == "__main__":
    rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
    reclaim = re.search(r"static DECLARE_DELAYED_WORK\(nv_rs_uvm_backing_reclaim_work,.*?\n#endif", rmapi, re.S)
    run_c("rmapi-workqueues", "\n".join((
        FIXTURE,
        function("uvm_node.c", "nv_rs_uvm_retire_pci_dma"),
        function("rmapi_node.c", "nv_rs_rmapi_retire_pci_dma"),
        function("pci_adapter.c", "nv_rs_pci_retire_gsp_dma"),
        function("gpu_owner.c", "nv_rs_gpu_owner_queue_destroy"),
        reclaim.group().removesuffix("\n#endif"),
        function("rmapi_node.c", "nv_rs_rmapi_stop_backing_reclaim"),
        CHECKS,
    )))
    nonstall = re.search(r"#define NV_RS_FAST_NONSTALL_MAX .*?\nu32 nv_rs_rmapi_nonstall_fast_take_unposted\(u32 gpu_id, u32 mask\)\n\{.*?\n\}", rmapi, re.S)
    run_c("rmapi-fast-nonstall", "\n".join((NONSTALL_FIXTURE, nonstall.group(), NONSTALL_CHECKS)))
    print("DMA recovery, unconfirmed final drain, reclaim shutdown and the events posted by the hard interrupt passed")
