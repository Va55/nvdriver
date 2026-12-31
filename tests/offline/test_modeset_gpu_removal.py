"""GPU removal frees every open modeset file's KMS device, and only the removed GPU's (issue #1693).

Compiles the real removal and probe callbacks, the removal marks and the revocation of the open files' devices from
nvidia_rs_modeset.c. A GPU probed again gets the same gpu_id, so nothing of the old instance may reach the new one.
"""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
ABI_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"

FUNCTIONS = (
    "static void kms_creating_begin_locked(",
    "static bool kms_creating_end_locked(",
    "static bool kms_gpu_removing_locked(",
    "static bool kms_dev_removing_locked(",
    "static void kms_set_gpu_removing(",
    "static struct nv_rs_kms_device *kms_dev_get(",
    "static struct nv_rs_kms_device *nv_rs_modeset_revoke_one_locked(",
    "static void nv_rs_modeset_revoke_gpu_devices(",
    "static void nv_rs_ms_cb_probe(",
    "static void nv_rs_ms_cb_remove(",
)


def extract(source: str, signature: str) -> str:
    match = re.search(rf"(?ms)^{re.escape(signature)}[^;{{]*?\)\n\{{.*?^\}}$", source)
    if match is None:
        raise AssertionError(f"not found: {signature}")
    return match.group(0)


HEAD = r"""
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD(name) struct list_head name = { &(name), &(name) }
#define list_for_each_entry(pos, head, member) \
    for (pos = (void *)((char *)(head)->next - offsetof(__typeof__(*pos), member)); &pos->member != (head); \
         pos = (void *)((char *)pos->member.next - offsetof(__typeof__(*pos), member)))
static void list_add_tail(struct list_head *n, struct list_head *h)
{ n->prev = h->prev; n->next = h; h->prev->next = n; h->prev = n; }
static void list_del(struct list_head *n) { n->prev->next = n->next; n->next->prev = n->prev; }

/* Every lock is a flag: a second lock, a stray unlock or a lock held across a close fails. */
struct mutex { bool held; };
static u32 locks_held;
static void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; locks_held++; }
static void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; locks_held--; }
#define spin_lock_irqsave(l, f) ((f) = 0, mutex_lock(l))
#define spin_unlock_irqrestore(l, f) ((void)(f), mutex_unlock(l))
#define lockdep_assert_held(l) assert((l)->held)
#define down_read(l) ((void)0)
#define up_read(l) ((void)0)
#define pr_info(...) ((void)0)

#define NV_RS_KMS_MAX_DEVICES_PER_FILE 4U
struct nv_rs_modeset_gpu_info { u32 gpu_id; };
struct nv_rs_kms_device { struct list_head link; u32 gpu_id, refcount; bool removing; };
struct nv_rs_kms_device_slot {
    bool in_use, has_ownership, conns_valid;
    u32 handle, gpu_id, rm_device_id, mig_device, num_disps, num_heads, num_conns;
    struct nv_rs_kms_device *kms_dev;
};
struct nv_rs_modeset_file {
    struct list_head open_link;
    struct mutex lock;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
};
static struct mutex nv_rs_kms_lock, nv_rs_modeset_files_mutex, nv_rs_modeset_owner_lock, nv_rs_modeset_files_lock;
static LIST_HEAD(nv_rs_kms_devices);
static LIST_HEAD(nv_rs_modeset_open_files);
static bool nv_rs_kms_creating, nv_rs_kms_creating_removed, nv_rs_drm_cbs_set = true;
static u32 nv_rs_kms_creating_gpu;
static u32 nv_rs_kms_removing_gpus[NV_RS_KMS_MAX_GPUS], nv_rs_kms_removing_count;
static struct { void (*gpu_probe)(u32); void (*gpu_remove)(u32); } nv_rs_drm_cbs;

static struct nv_rs_kms_device old, successor, other, *drm_ref;
#define GPU 0x100U
#define OTHER_GPU 0x200U
static struct nv_rs_modeset_file a, b;
#define EBUSY 16
#define HZ 250UL
static unsigned long jiffies;
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#define pr_warn(...) ((void)0)
static void msleep(unsigned int ms) { (void)ms; }
static u32 drm_probes, step, bar1_revoked, owner_released, waiters_cancelled;

static void kms_bar1_quiesce_reset_locked(u32 gpu_id) { (void)gpu_id; }
static void kms_close_device(struct nv_rs_kms_device *dev)
{
    assert(!locks_held && dev->refcount > 0);
    if (--dev->refcount == 0)
        list_del(&dev->link);
}
static int kms_revoke_bar1_deadline(u32 gpu_id, bool include_static,
                                    bool permanent, bool runtime_owner,
                                    bool has_deadline, unsigned long deadline)
{
    assert(gpu_id == GPU && include_static && permanent && !runtime_owner && has_deadline);
    assert(step == 0U && !bar1_revoked && !locks_held);
    (void)deadline;
    bar1_revoked = 1U;
    return 0;
}
static void nv_rs_modeset_release_owner_locked(struct nv_rs_modeset_file *f, u32 handle, bool all)
{
    assert(nv_rs_modeset_owner_lock.held && f->lock.held && handle && !all);
    owner_released += handle;
}
static void kms_cancel_vblank_waiters(struct nv_rs_kms_device *dev, struct nv_rs_modeset_file *f, u32 handle, bool all)
{
    assert(!locks_held && dev->refcount > 0 && f && handle && !all);
    assert(bar1_revoked == 1U && step == 1U && f == (handle == 0x1U || handle == 0x4U ? &a : &b));
    waiters_cancelled += handle;
}
/* #2000 also ends the display session in the removal callback; that is not under test here. */
__attribute__((unused)) static void kms_teardown_gpu_display(u32 gpu_id) { (void)gpu_id; assert(!locks_held); }
"""

RELEASE_MOCKS = r"""
struct inode;
struct file { void *private_data; };
static bool file_freed;
static void kfree(void *p)
{
    assert(!locks_held && p == &b && !file_freed);
    file_freed = true;
}
static void list_del_init(struct list_head *n) { list_del(n); n->next = n->prev = n; }
static void release_file_owner(struct nv_rs_modeset_file *f, u32 handle, bool all)
{
    assert(nv_rs_modeset_owner_lock.held && f == &b && f->lock.held && !handle && all);
}
#define nv_rs_modeset_release_owner_locked release_file_owner
"""

MAIN = r"""

static struct nv_rs_kms_device *get(struct nv_rs_kms_device *dev) { return kms_dev_get(dev); }
/* nvidia-drm: the unplugged DRM device gives its KMS device back. No new reference is admitted by then. */
static void drm_remove(u32 gpu_id)
{
    assert(step == 0 && drm_ref->gpu_id == gpu_id && drm_ref->removing && !get(drm_ref));
    step = 1U;
    kms_close_device(drm_ref);
    drm_ref = NULL;
}
static void drm_probe(u32 gpu_id)
{
    mutex_lock(&nv_rs_kms_lock);
    assert(gpu_id == GPU && !kms_gpu_removing_locked(gpu_id));
    drm_probes++;
    mutex_unlock(&nv_rs_kms_lock);
}
static void open_dev(struct nv_rs_kms_device *dev, u32 gpu_id)
{
    dev->gpu_id = gpu_id;
    dev->refcount = 1U;
    list_add_tail(&dev->link, &nv_rs_kms_devices);
}
static void hold(struct nv_rs_modeset_file *f, u32 slot, struct nv_rs_kms_device *dev, u32 handle)
{
    f->devices[slot] = (struct nv_rs_kms_device_slot){ true, true, true, handle, dev->gpu_id, 1, 1, 1, 1, 1, get(dev) };
    assert(f->devices[slot].kms_dev == dev);
}
static void check_free(const struct nv_rs_kms_device_slot *s)
{
    assert(!s->in_use && !s->kms_dev && !s->handle && !s->gpu_id && !s->rm_device_id && !s->mig_device);
    assert(!s->has_ownership && !s->conns_valid && !s->num_disps && !s->num_heads && !s->num_conns);
}
static void remove_gpu(void)
{
    step = bar1_revoked = owner_released = waiters_cancelled = 0;
    nv_rs_ms_cb_remove(GPU);
    assert(bar1_revoked == 1U && step == 1U && !drm_ref && !locks_held);
}

int main(void)
{
    const struct nv_rs_modeset_gpu_info info = { GPU };
    struct nv_rs_kms_device *ioctl_ref;

    nv_rs_drm_cbs.gpu_probe = drm_probe;
    nv_rs_drm_cbs.gpu_remove = drm_remove;
    list_add_tail(&a.open_link, &nv_rs_modeset_open_files);
    list_add_tail(&b.open_link, &nv_rs_modeset_open_files);
    open_dev(&old, GPU);
    open_dev(&other, OTHER_GPU);
    drm_ref = &old;
    hold(&a, 0, &old, 0x1U);
    hold(&a, 1, &other, 0x2U);
    hold(&a, 3, &old, 0x4U);
    hold(&b, 2, &old, 0x8U);
    ioctl_ref = get(&old); /* an ioctl that is still running */
    assert(old.refcount == 5U);

    /* A second device of this GPU is being created: the removal finds it on no list. */
    mutex_lock(&nv_rs_kms_lock);
    kms_creating_begin_locked(GPU);
    mutex_unlock(&nv_rs_kms_lock);

    remove_gpu();
    assert(old.refcount == 1U && owner_released == 0xdU && waiters_cancelled == 0xdU);
    check_free(&a.devices[0]);
    check_free(&a.devices[3]);
    check_free(&b.devices[2]);
    assert(a.devices[1].in_use && a.devices[1].kms_dev == &other && a.devices[1].handle == 0x2U);
    assert(a.devices[1].has_ownership && a.devices[1].conns_valid);
    assert(other.refcount == 2U && !other.removing);

    /* The GPU is back under its old gpu_id. The old device and the one in creation stay refused. */
    nv_rs_ms_cb_probe(&info);
    assert(drm_probes == 1U);
    mutex_lock(&nv_rs_kms_lock);
    assert(kms_creating_end_locked() && !nv_rs_kms_creating);
    mutex_unlock(&nv_rs_kms_lock);
    assert(!get(&old) && old.refcount == 1U);
    open_dev(&successor, GPU);
    drm_ref = &successor;
    hold(&b, 0, &successor, 0x10U);

    /* The late last reference closes the old device, not its successor. */
    kms_close_device(ioctl_ref);
    assert(old.refcount == 0 && successor.refcount == 2U && !successor.removing);

    /* The next removal finds the successor. */
    remove_gpu();
    assert(successor.refcount == 0 && owner_released == 0x10U && waiters_cancelled == 0x10U);
    check_free(&b.devices[0]);
    assert(other.refcount == 2U && get(&other) == &other);
    kms_close_device(&other);

    /* Closing b must not cancel waiters or drop references for its revoked slots. */
    struct file removed_file = { .private_data = &b };
    assert(nv_rs_modeset_release(NULL, &removed_file) == 0);
    assert(file_freed && !removed_file.private_data && !locks_held);
    assert(b.open_link.next == &b.open_link && a.open_link.next == &nv_rs_modeset_open_files);

    /* A device keeps its mark when later removals push its GPU out of the table. */
    kms_set_gpu_removing(OTHER_GPU, true);
    for (u32 i = 0; i < NV_RS_KMS_MAX_GPUS; i++)
        kms_set_gpu_removing(0x1000U + i, true);
    mutex_lock(&nv_rs_kms_lock);
    assert(!kms_gpu_removing_locked(OTHER_GPU) && kms_dev_removing_locked(&other));
    mutex_unlock(&nv_rs_kms_lock);
    assert(!get(&other) && other.refcount == 2U);
    return 0;
}
"""


class ModesetGpuRemovalTests(unittest.TestCase):
    def test_removal_frees_the_devices_of_the_removed_instance_only(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        max_gpus = re.search(r"(?m)^#define NV_RS_KMS_MAX_GPUS[ \t]+\d+", ABI_H.read_text(encoding="utf-8"))
        self.assertIsNotNone(max_gpus)
        parts = [
            max_gpus.group(0), HEAD, *(extract(source, sig) for sig in FUNCTIONS),
            RELEASE_MOCKS, extract(source, "static int nv_rs_modeset_release("),
            "#undef nv_rs_modeset_release_owner_locked", MAIN,
        ]
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "gpu_removal"
            subprocess.run(
                [*cc_cmd(), "-std=gnu11", "-UNDEBUG", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input="\n".join(parts),
                text=True,
                check=True,
            )
            run_probe(exe, "gpu_removal", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
