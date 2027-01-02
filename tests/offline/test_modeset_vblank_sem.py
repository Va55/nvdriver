"""Offline host-compiled tests for NVKMS ENABLE/DISABLE_VBLANK_SEM_CONTROL."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def extract_function(source: str, name: str) -> str:
    needle = name + "("
    pos = 0
    while True:
        found = source.find(needle, pos)
        if found < 0:
            raise AssertionError(f"function not found: {name}")
        line_start = source.rfind("\n", 0, found) + 1
        prefix = source[line_start:found]
        if prefix.strip() == "":
            prev_end = line_start - 1
            prev_start = source.rfind("\n", 0, prev_end) + 1
            prefix = source[prev_start:prev_end]
            line_start = prev_start
        if "static" in prefix or prefix.strip().endswith("*"):
            brace = source.find("{", found)
            if brace < 0:
                raise AssertionError(f"no body for {name}")
            depth = 0
            for i in range(brace, len(source)):
                ch = source[i]
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        return source[line_start : i + 1]
            raise AssertionError(f"unbalanced braces in {name}")
        pos = found + len(needle)


class ModesetVblankSemTests(unittest.TestCase):
    def test_sysmem_is_mapped_with_the_caching_of_its_linear_map(self) -> None:
        rmapi = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text(encoding="utf-8")
        self.assertIn("*out_cache = nv_rs_rmapi_user_cache(alloc);", rmapi)
        code = f"""
#include <assert.h>
#include <stdbool.h>
typedef unsigned int u32;
typedef int pgprot_t;
enum {{ PAGE_KERNEL = 10 }};
#define pgprot_noncached(p) ((p) + 1)
#define pgprot_writecombine(p) ((p) + 2)
struct nv_rs_rmapi_alloc {{ bool kernel_uc, wc; }};
static bool nv_rs_rmapi_kernel_is_wc(const struct nv_rs_rmapi_alloc *alloc) {{ return alloc->wc; }}
{extract_function(rmapi, "nv_rs_rmapi_user_cache")}
{extract_function(MODESET_C.read_text(encoding="utf-8"), "kms_sysmem_prot")}
static pgprot_t prot(bool uc, bool wc)
{{
    struct nv_rs_rmapi_alloc alloc = {{ uc, wc }};
    return kms_sysmem_prot(nv_rs_rmapi_user_cache(&alloc));
}}
int main(void)
{{
    assert(prot(false, false) == PAGE_KERNEL);
    assert(prot(true, false) == pgprot_noncached(PAGE_KERNEL));
    assert(prot(true, true) == pgprot_writecombine(PAGE_KERNEL));
    return 0;
}}
"""
        with tempfile.TemporaryDirectory() as tmp:
            exe = str(Path(tmp) / "t")
            subprocess.run([*cc_cmd(), "-Wall", "-Werror", "-x", "c", "-", "-o", exe], input=code, text=True, check=True)
            run_probe(exe, "vblank_sem_sysmem_prot", cwd=tmp)

    def test_enable_disable_handle_ownership_and_stock_validate(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        fns = "\n\n".join(
            extract_function(source, name)
            for name in (
                "kms_head_vblank_count",
                "kms_vblank_sem_active",
                "kms_vblank_sem_start",
                "kms_vblank_sem_write_locked",
                "kms_vblank_sem_write",
                "kms_vblank_sem_revoke_bar1",
                "kms_vblank_sem_detach_bar1_revoker",
                "kms_vblank_sem_free",
                "nv_rs_modeset_find_device_locked",
                "kms_vblank_sem_disp_locked",
                "kms_rearm_head_vblank_irq",
                "kms_vblank_sem_physical_irq_ok",
                "kms_vblank_sem_find_locked",
                "kms_vblank_sem_request",
                "nv_rs_modeset_enable_vblank_sem_control",
                "nv_rs_modeset_disable_vblank_sem_control",
                "kms_commit_head",
            )
        )

        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define kms_fail(rc, ...) (rc)
#define __user

#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_KMS_MAX_DEVICES_PER_FILE 16U
#define NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL 61u
#define NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL 62u
#define BUILD_BUG_ON(cond) ((void)sizeof(char[1 - 2 * !!(cond)]))
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define mb() do {} while (0)
static inline void ignore_warn(const char *fmt, ...) { (void)fmt; }
#define pr_warn_ratelimited(...) ignore_warn(__VA_ARGS__)

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline void list_add(struct list_head *n, struct list_head *h) {
    n->next = h->next; n->prev = h; h->next->prev = n; h->next = n;
}
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
}
static inline int list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_del_init(struct list_head *e) {
    list_del(e);
    INIT_LIST_HEAD(e);
}
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#define list_entry(ptr, type, member) container_of(ptr, type, member)
#define list_for_each_entry(pos, head, member) \
    for (pos = list_entry((head)->next, typeof(*pos), member); \
         &pos->member != (head); \
         pos = list_entry(pos->member.next, typeof(*pos), member))

struct mutex { int dummy; };
static struct mutex nv_rs_modeset_owner_lock;
static struct mutex nv_rs_kms_lock;
static void mutex_lock(struct mutex *m) { (void)m; }
static void mutex_unlock(struct mutex *m) { (void)m; }
static bool kms_mutex_lock_until(struct mutex *m, unsigned long deadline) {
    (void)m;
    (void)deadline;
    return true;
}

typedef struct { int v; } atomic_t;
static inline int atomic_read(const atomic_t *a) { return a->v; }
static inline void atomic_inc(atomic_t *a) { a->v++; }
static inline void atomic_dec(atomic_t *a) { a->v--; }

static int live_allocs;
static void *kzalloc(size_t sz, int gfp) { (void)gfp; live_allocs++; return calloc(1, sz); }
static void kfree(void *p) { if (p) { live_allocs--; free(p); } }

static unsigned long copy_from_user(void *to, const void *from, unsigned long n)
{
    memcpy(to, from, n);
    return 0;
}
static int fail_copy_to_user;
static void (*during_copy_to_user)(void);
static unsigned long copy_to_user(void *to, const void *from, unsigned long n)
{
    void (*hook)(void) = during_copy_to_user;

    during_copy_to_user = NULL;
    if (hook)
        hook();
    if (fail_copy_to_user)
        return n;
    memcpy(to, from, n);
    return 0;
}

struct file { int dummy; };
static unsigned long jiffies = 1;
#define time_after(a, b) ((long)((b) - (a)) < 0)
struct nv_rs_kms_ioctl_params { u32 cmd; u32 size; u64 address; };
struct nv_rs_kms_bar1_revoker {
    struct list_head link;
    int (*revoke)(struct nv_rs_kms_bar1_revoker *rev, unsigned long deadline, bool permanent);
};
struct nv_rs_kms_memory {
    void *kmap_addr;
    u64 size;
    u8 is_vidmem;
    bool bar1_revoked;
    bool bar1_suspended;
    struct mutex bar1_lock;
    struct mutex bar1_revoke_lock;
    struct list_head bar1_revokers;
};
typedef struct { long long v; } atomic64_t;
static inline long long atomic64_read(const atomic64_t *a) { return a->v; }
struct nv_rs_kms_head_state {
    bool hw_win_off, hw_win_off_unconfirmed;
    struct nv_rs_kms_device *dev;
    u32 vblank_seq;
    u64 virt_vblank_seq;
    u8 active;
    int vblank_work;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    int vblank_work_lock;
    int mode;
    u32 dpy_id, flip_seq;
    atomic64_t hw_vblank_seq;
    bool hw_audio_active;
    u32 hw_audio_cleanup_mask;
};
struct nv_rs_kms_head_commit { u32 head, dpy_id; u8 enable; int mode; };
struct nv_rs_kms_device {
    u32 win_put[NV_RS_KMS_MAX_HEADS];
    struct list_head vblank_sem_list;
    atomic_t vblank_sem_count;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
    u32 num_heads, h_client, gpu_id;
    bool rm_open;
    bool has_physical_connectors;
    struct mutex commit_lock;
};
struct nv_rs_kms_device_slot {
    bool in_use;
    u32 handle;
    u32 num_disps;
    struct nv_rs_kms_device *kms_dev;
};
struct nv_rs_kms_surface_backing {
    struct file *rm_filp;
    u64 size;
};
struct nv_rs_modeset_file {
    struct mutex lock;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
    struct list_head vblank_sems;
};
struct nv_rs_kms_vblank_sem_data_one_head {
    u32 request_counter_accel;
    u32 request_counter;
    u32 flags;
    u32 semaphore;
    u64 vblank_count;
};
struct nv_rs_kms_vblank_sem {
    struct list_head dev_link;
    struct list_head file_link;
    struct nv_rs_kms_device *kms_dev;
    struct nv_rs_kms_memory *mem;
    volatile struct nv_rs_kms_vblank_sem_data_one_head *data;
    u32 device_handle;
    u32 disp_handle;
    u32 handle;
    u32 prev_request[NV_RS_KMS_MAX_HEADS];
    u64 prev_vblank[NV_RS_KMS_MAX_HEADS];
    struct nv_rs_kms_bar1_revoker bar1_revoker;
    bool bar1_revoker_attached;
};

static int wq_dummy;
static void *nv_rs_kms_wq = &wq_dummy;
#define spin_lock_irqsave(l, f) do { (f) = 0; assert(!*(l)); *(l) = 1; } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(f); assert(*(l)); *(l) = 0; } while (0)
/* The delayed work is pending or not; a work pass that finds the head inactive does not queue the next one. */
static void kms_start_vblank_locked(struct nv_rs_kms_head_state *hs)
{
    assert(hs->vblank_work_lock);
    hs->vblank_work = 1;
}
static void kms_virtual_set_period(struct nv_rs_kms_head_state *hs) { (void)hs; }
static void kms_dp_adopt_retained_cleanups_locked(struct nv_rs_kms_device *dev) { (void)dev; }
#define __iomem
static void kms_audio_disable_head(struct nv_rs_kms_device *dev, struct nv_rs_kms_head_state *hs, bool pre_modeset)
{ (void)dev; (void)hs; (void)pre_modeset; }
static int kms_hw_commit_head(struct nv_rs_kms_device *dev, const struct nv_rs_kms_head_commit *commit,
                              void **ctrl, u32 *put)
{
    (void)dev; (void)commit; (void)ctrl; (void)put;
    return 0;
}
static bool nvdisp_pb_wait_idle(void *ctrl, u32 put) { (void)ctrl; (void)put; return true; }
static bool nvdisp_win_wait_off(struct nv_rs_kms_device *dev, void *ctrl) { (void)dev; (void)ctrl; return true; }

static u8 map_buf[256];
static u8 map_is_vidmem;
static struct nv_rs_kms_memory *last_mem;
static struct file fake_rm_filp;
static struct nv_rs_kms_surface_backing backing_a;
static struct nv_rs_kms_surface_backing backing_b;
static struct nv_rs_modeset_file *backing_file_a;
static struct nv_rs_modeset_file *backing_file_b;

static u32 nv_rs_nvkms_param_size_580(u32 cmd)
{
    if (cmd == 61u) return 32u;
    if (cmd == 62u || cmd == 63u) return 16u;
    return 0u;
}

static int nv_rs_nvkms_validate_vblank_sem_control(u64 address, u32 size, u32 cmd,
                                                   u32 device_handle, u32 disp_handle)
{
    u32 expected = nv_rs_nvkms_param_size_580(cmd);
    if (cmd < 61u || cmd > 63u || address == 0 || size != expected ||
        device_handle == 0 || disp_handle == 0)
        return -EINVAL;
    return 0;
}

static u8 nv_rs_nvkms_vblank_sem_offset_ok(u64 offset, u64 surface_size)
{
    return (offset % 8u) == 0 && offset <= surface_size && surface_size - offset >= 96u;
}

static u64 nv_rs_nvkms_surface_backing(u64 file_id, u32 device_handle, u32 surface_handle)
{
    if (device_handle != 1u || surface_handle != 7u)
        return 0;
    if (backing_file_a && file_id == (u64)(uintptr_t)backing_file_a)
        return (u64)(uintptr_t)&backing_a;
    if (backing_file_b && file_id == (u64)(uintptr_t)backing_file_b)
        return (u64)(uintptr_t)&backing_b;
    return 0;
}

static struct nv_rs_kms_memory *kms_vblank_sem_map(struct nv_rs_kms_device *dev,
                                                   struct file *rm_filp, u64 size)
{
    struct nv_rs_kms_memory *mem;
    (void)dev;
    if (!rm_filp || size < 96u)
        return NULL;
    mem = kzalloc(sizeof(*mem), GFP_KERNEL);
    if (!mem)
        return NULL;
    mem->kmap_addr = map_buf;
    mem->is_vidmem = map_is_vidmem;
    last_mem = mem;
    mem->size = size;
    INIT_LIST_HEAD(&mem->bar1_revokers);
    return mem;
}

static void kms_free_memory(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem)
{
    (void)dev;
    kfree(mem);
}

static struct nv_rs_kms_device *kms_dev_get(struct nv_rs_kms_device *dev)
{
    return dev;
}

static void kms_close_device(struct nv_rs_kms_device *dev)
{
    (void)dev;
}

#ifdef __KERNEL__
static int mock_rearm_rc;
static bool mock_rearm_head0_ok;
static u32 mock_rearm_calls;
static u32 mock_rearm_last_gpu;
static u32 mock_rearm_last_head;
static int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head)
{
    mock_rearm_calls++;
    mock_rearm_last_gpu = gpu_id;
    mock_rearm_last_head = head;
    return head == 0u && mock_rearm_head0_ok ? 0 : mock_rearm_rc;
}
#endif

static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f,
                                          u32 device_handle,
                                          u32 *out_rm_dev_id,
                                          u32 *out_num_disps,
                                          u32 *out_num_heads,
                                          struct nv_rs_kms_device **out_kms_dev)
{
    (void)out_rm_dev_id;
    (void)out_num_disps;
    (void)out_num_heads;
    if (device_handle != 1u || !f->devices[0].in_use || !f->devices[0].kms_dev)
        return false;
    if (out_kms_dev)
        *out_kms_dev = kms_dev_get(f->devices[0].kms_dev);
    return true;
}

"""
            + fns
            + r"""

struct enable_params {
    u32 device_handle;
    u32 disp_handle;
    u32 surface_handle;
    u32 pad;
    u64 surface_offset;
    u32 vblank_sem_control_handle;
    u32 reply_pad;
};

struct disable_params {
    u32 device_handle;
    u32 disp_handle;
    u32 vblank_sem_control_handle;
    u32 pad;
};

static void init_file(struct nv_rs_modeset_file *f, struct nv_rs_kms_device *kdev)
{
    memset(f, 0, sizeof(*f));
    INIT_LIST_HEAD(&f->vblank_sems);
    f->devices[0].in_use = true;
    f->devices[0].handle = 1;
    f->devices[0].num_disps = 2;
    f->devices[0].kms_dev = kdev;
}

static long enable_one(struct nv_rs_modeset_file *f, u32 disp, u64 offset, u32 *handle_out)
{
    struct enable_params req;
    struct nv_rs_kms_ioctl_params p;
    long rc;

    memset(&req, 0, sizeof(req));
    req.device_handle = 1;
    req.disp_handle = disp;
    req.surface_handle = 7;
    req.surface_offset = offset;
    p.cmd = NV_RS_KMS_CMD_ENABLE_VBLANK_SEM_CONTROL;
    p.size = 32;
    p.address = (u64)(uintptr_t)&req;
    rc = nv_rs_modeset_enable_vblank_sem_control(f, &p);
    if (handle_out)
        *handle_out = req.vblank_sem_control_handle;
    return rc;
}

static long disable_one(struct nv_rs_modeset_file *f, u32 disp, u32 handle)
{
    struct disable_params req;
    struct nv_rs_kms_ioctl_params p;

    memset(&req, 0, sizeof(req));
    req.device_handle = 1;
    req.disp_handle = disp;
    req.vblank_sem_control_handle = handle;
    p.cmd = NV_RS_KMS_CMD_DISABLE_VBLANK_SEM_CONTROL;
    p.size = 16;
    p.address = (u64)(uintptr_t)&req;
    return nv_rs_modeset_disable_vblank_sem_control(f, &p);
}

static struct nv_rs_modeset_file *race_file;
static u32 race_handle;
/* Another thread guesses the reserved handle while its ENABLE copies the reply, and enables a control of its own. */
static void race_disable_enable(void)
{
    int fail = fail_copy_to_user;

    fail_copy_to_user = 0;
    assert(disable_one(race_file, 1, 1) == -EINVAL);
    assert(enable_one(race_file, 1, 8, &race_handle) == 0);
    fail_copy_to_user = fail;
}
/* The device handle is freed during the copy: its reservations go with it. */
static void race_free_device(void)
{
    struct nv_rs_kms_vblank_sem *s = list_entry(race_file->vblank_sems.next, struct nv_rs_kms_vblank_sem, file_link);

    race_file->devices[0].in_use = false;
    kms_vblank_sem_free(s);
}

static void commit_head0(struct nv_rs_kms_device *kdev, u8 enable)
{
    struct nv_rs_kms_head_commit commit = { .enable = enable };

    assert(kms_commit_head(kdev, &commit) == 0);
}

int main(void)
{
    struct nv_rs_kms_device kdev;
    struct nv_rs_modeset_file file_a, file_b;
    u32 h1 = 0, h2 = 0, h3 = 0, hb = 0, hd = 0;

    memset(&kdev, 0, sizeof(kdev));
    INIT_LIST_HEAD(&kdev.vblank_sem_list);
    kdev.num_heads = 2;
    kdev.heads[0].dev = kdev.heads[1].dev = &kdev;
    backing_a.rm_filp = &fake_rm_filp;
    backing_a.size = 256;
    backing_b.rm_filp = &fake_rm_filp;
    backing_b.size = 256;
    init_file(&file_a, &kdev);
    init_file(&file_b, &kdev);
    backing_file_a = &file_a;
    backing_file_b = &file_b;

    /* Stock EnableVblankSemControlValidate: unaligned or short surfaces fail. */
    assert(enable_one(&file_a, 1, 4, &h1) == -EINVAL);
    backing_a.size = 95;
    assert(enable_one(&file_a, 1, 0, &h1) == -EINVAL);
    backing_a.size = 256;

    /* Enable returns a nonzero handle; a second enable on the same disp gets 2. */
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(h1 == 1u);
    assert(enable_one(&file_a, 1, 8, &h2) == 0);
    assert(h2 == 2u);
    assert(atomic_read(&kdev.vblank_sem_count) == 2);

    /* Per-disp ownership: handle 1 of disp 1 is not visible on disp 2. */
    assert(disable_one(&file_a, 2, 1) == -EINVAL);
    assert(enable_one(&file_a, 2, 0, &hd) == 0);
    assert(hd == 1u);

    /* Per-file ownership: another fd cannot disable this handle. */
    assert(enable_one(&file_b, 1, 0, &hb) == 0);
    assert(hb == 1u);
    assert(disable_one(&file_b, 1, 2) == -EINVAL);
    assert(disable_one(&file_a, 1, 99) == -EINVAL);
    assert(disable_one(&file_a, 1, 0) == -EINVAL);

    /* Disable succeeds once; the same handle is then unknown. Each control holds two allocations (control + mapping). */
    assert(disable_one(&file_a, 1, 1) == 0);
    assert(live_allocs == 6 && atomic_read(&kdev.vblank_sem_count) == 3);
    assert(disable_one(&file_a, 1, 1) == -EINVAL);
    assert(live_allocs == 6 && atomic_read(&kdev.vblank_sem_count) == 3);

    /* Re-enable after disable reuses the lowest free handle. */
    assert(enable_one(&file_a, 1, 0, &h3) == 0);
    assert(h3 == 1u);

    assert(disable_one(&file_a, 1, 1) == 0);
    assert(disable_one(&file_a, 1, 2) == 0);
    assert(disable_one(&file_a, 2, 1) == 0);
    assert(disable_one(&file_b, 1, 1) == 0);
    assert(atomic_read(&kdev.vblank_sem_count) == 0);
    assert(live_allocs == 0);

    /* Physical ENABLE requires an armed vblank IRQ on every head. */
    kdev.has_physical_connectors = true;
    kdev.heads[0].vblank_irq_armed = false;
    kdev.heads[1].vblank_irq_armed = true;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(live_allocs == 0);
    kdev.heads[0].vblank_irq_armed = true;
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(h1 == 1u);
    assert(disable_one(&file_a, 1, 1) == 0);

    /* Reply copy failure drops the reserved handle and mapping. */
    fail_copy_to_user = 1;
    assert(enable_one(&file_a, 1, 0, &h1) == -EFAULT);
    fail_copy_to_user = 0;
    assert(live_allocs == 0);
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(h1 == 1u);
    assert(disable_one(&file_a, 1, 1) == 0);
    assert(live_allocs == 0);

    /* A BAR1 revocation clears data; the disable must still take the control off the device list. */
    map_is_vidmem = 1;
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(!list_empty(&kdev.vblank_sem_list) && !list_empty(&last_mem->bar1_revokers));
    assert(list_entry(last_mem->bar1_revokers.next, struct nv_rs_kms_bar1_revoker, link)->revoke(
        list_entry(last_mem->bar1_revokers.next, struct nv_rs_kms_bar1_revoker, link),
        jiffies + 10, true) == 0);
    memset(map_buf, 0xaa, sizeof(map_buf));
    assert(disable_one(&file_a, 1, 1) == 0);
    for (size_t i = 0; i < sizeof(map_buf); i++)
        assert(map_buf[i] == 0xaa);     /* no write through the revoked mapping */
    memset(map_buf, 0, sizeof(map_buf));
    assert(list_empty(&kdev.vblank_sem_list) && atomic_read(&kdev.vblank_sem_count) == 0);
    assert(live_allocs == 0);
    map_is_vidmem = 0;

    /* A racing DISABLE + ENABLE cannot take over the reservation, on success and on -EFAULT. */
    race_file = &file_a;
    during_copy_to_user = race_disable_enable;
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(h1 == 1u && race_handle == 2u);
    assert(atomic_read(&kdev.vblank_sem_count) == 2);
    assert(disable_one(&file_a, 1, 1) == 0 && disable_one(&file_a, 1, 2) == 0);
    during_copy_to_user = race_disable_enable;
    fail_copy_to_user = 1;
    assert(enable_one(&file_a, 1, 0, &h1) == -EFAULT);
    fail_copy_to_user = 0;
    assert(race_handle == 2u && atomic_read(&kdev.vblank_sem_count) == 1);
    assert(disable_one(&file_a, 1, 1) == -EINVAL);
    assert(disable_one(&file_a, 1, 2) == 0);
    during_copy_to_user = race_free_device;
    assert(enable_one(&file_a, 1, 0, &h1) == -EINVAL);
    file_a.devices[0].in_use = true;
    assert(list_empty(&file_a.vblank_sems) && list_empty(&kdev.vblank_sem_list) && live_allocs == 0);

    /* Virtual heads: the work that advances the controls starts with ENABLE on an active head, with a
     * later enable of an inactive one, and again after a disable; without controls nothing starts it. */
    kdev.has_physical_connectors = false;
    commit_head0(&kdev, 1);
    assert(!kdev.heads[0].vblank_work);
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(kdev.heads[0].vblank_work && !kdev.heads[1].vblank_work);
    kdev.heads[0].vblank_work = 0;
    commit_head0(&kdev, 0);
    assert(!kdev.heads[0].vblank_work);
    commit_head0(&kdev, 1);
    assert(kdev.heads[0].vblank_work);
    assert(disable_one(&file_a, 1, 1) == 0);
    kdev.heads[0].vblank_work = 0;
    commit_head0(&kdev, 0);
    assert(enable_one(&file_a, 1, 0, &h1) == 0 && !kdev.heads[0].vblank_work);
    commit_head0(&kdev, 1);
    assert(kdev.heads[0].vblank_work);
    assert(disable_one(&file_a, 1, 1) == 0 && live_allocs == 0);

#ifdef __KERNEL__
    /* Idle-head recovery & active storm refusal under __KERNEL__. */
    kdev.has_physical_connectors = true;
    kdev.rm_open = true;
    kdev.gpu_id = 5u;
    kdev.heads[0].vblank_irq_slot = 0;
    kdev.heads[0].vblank_irq_armed = true;
    kdev.heads[1].vblank_irq_slot = 1;
    kdev.heads[1].vblank_irq_armed = false;

    /* 1. Transient unarmed idle head recovers when rearm returns 0 -> ENABLE succeeds;
     * ENABLE calls kms_vblank_sem_physical_irq_ok twice and revalidates both heads each time. */
    mock_rearm_calls = 0u;
    mock_rearm_rc = 0;
    assert(enable_one(&file_a, 1, 0, &h1) == 0);
    assert(mock_rearm_calls == 4u && mock_rearm_last_gpu == 5u && mock_rearm_last_head == 1u);
    assert(kdev.heads[1].vblank_irq_armed);
    assert(disable_one(&file_a, 1, h1) == 0);
    assert(live_allocs == 0);

    /* 2. Active storm refusal (-EBUSY) keeps vblank_irq_armed false -> ENABLE returns -EOPNOTSUPP. */
    kdev.heads[1].vblank_irq_armed = false;
    mock_rearm_calls = 0u;
    mock_rearm_rc = -EBUSY;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 1u && !kdev.heads[0].vblank_irq_armed && !kdev.heads[1].vblank_irq_armed);
    assert(live_allocs == 0);

    /* 3. A refused rearm clears head 0's stale flag and leaves unvisited head 1 armed. */
    kdev.heads[0].vblank_irq_armed = true;
    kdev.heads[1].vblank_irq_slot = 1;
    kdev.heads[1].vblank_irq_armed = true;
    mock_rearm_calls = 0u;
    mock_rearm_rc = -EBUSY;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 1u && !kdev.heads[0].vblank_irq_armed && kdev.heads[1].vblank_irq_armed);
    kdev.heads[0].vblank_irq_armed = true;
    kdev.heads[1].vblank_irq_armed = true;
    mock_rearm_calls = 0u;
    mock_rearm_rc = -ENODEV;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 1u && !kdev.heads[0].vblank_irq_armed && kdev.heads[1].vblank_irq_armed);

    /* 4. Head 0 stays armed after a successful rearm even if head 1 refuses ENABLE. */
    kdev.heads[0].vblank_irq_armed = false;
    kdev.heads[1].vblank_irq_armed = true;
    mock_rearm_calls = 0u;
    mock_rearm_head0_ok = true;
    mock_rearm_rc = -EBUSY;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 2u && mock_rearm_last_head == 1u);
    assert(kdev.heads[0].vblank_irq_armed && !kdev.heads[1].vblank_irq_armed);
    assert(list_empty(&file_a.vblank_sems) && live_allocs == 0);
    mock_rearm_head0_ok = false;

    /* 5. Unregistered slot skips rearm and still refuses with -EOPNOTSUPP. */
    kdev.heads[0].vblank_irq_slot = -1;
    kdev.heads[0].vblank_irq_armed = false;
    kdev.heads[1].vblank_irq_slot = -1;
    kdev.heads[1].vblank_irq_armed = false;
    mock_rearm_calls = 0u;
    assert(enable_one(&file_a, 1, 0, &h1) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 0u && !kdev.heads[1].vblank_irq_armed);
    assert(live_allocs == 0);
#endif
    return 0;
}
"""
        )

        with tempfile.TemporaryDirectory() as tmp:
            for extra_flags, probe_name in (
                ((), "vblank_sem_lifecycle"),
                (("-D__KERNEL__",), "vblank_sem_lifecycle_kernel"),
            ):
                with self.subTest(kernel=bool(extra_flags)):
                    exe = Path(tmp) / probe_name
                    subprocess.run(
                        [*cc_cmd(), *extra_flags, "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                        input=harness,
                        text=True,
                        check=True,
                    )
                    run_probe(exe, probe_name, cwd=tmp)

    def test_notify_vblank_revalidates_head_irq(self) -> None:
        source = MODESET_C.read_text(encoding="utf-8")
        fns = "\n\n".join(
            extract_function(source, name)
            for name in (
                "nv_rs_kms_mod_delayed_work",
                "kms_vblank_sem_active",
                "kms_vblank_irq_trampoline",
                "kms_rearm_head_vblank_irq",
                "nv_rs_modeset_notify_vblank",
            )
        )
        harness = (
            r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
#define __user
#define GFP_KERNEL 0
#define NV_RS_KMS_MAX_HEADS 4U
#define NV_RS_FD_ROLE_FRESH 0
#define NV_RS_FD_ROLE_UNICAST_EVENT 1
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))

struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    n->next = h; n->prev = h->prev; h->prev->next = n; h->prev = n;
}
struct mutex { int dummy; };
static struct mutex nv_rs_kms_lock;
static void mutex_lock(struct mutex *m) { (void)m; }
static void mutex_unlock(struct mutex *m) { (void)m; }
#define spin_lock_irqsave(l, f) do { (void)(l); (f) = 0; } while (0)
#define spin_unlock_irqrestore(l, f) do { (void)(l); (void)(f); } while (0)
typedef struct { int v; } atomic_t;
typedef struct { long long v; } atomic64_t;
static inline int atomic_read(const atomic_t *a) { return a->v; }
static inline int atomic_cmpxchg(atomic_t *a, int oldv, int newv) {
    int cur = a->v;
    if (cur == oldv) a->v = newv;
    return cur;
}
static inline long long atomic64_read(const atomic64_t *a) { return a->v; }
static inline void atomic64_inc(atomic64_t *a) { a->v++; }
static inline void atomic_set(atomic_t *a, int v) { a->v = v; }
static void atomic_inc(atomic_t *a);
static void *kzalloc(size_t sz, int gfp) { (void)gfp; return calloc(1, sz); }
static void kfree(void *p) { free(p); }
static unsigned long copy_from_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n); return 0;
}
static unsigned long copy_to_user(void *to, const void *from, unsigned long n) {
    memcpy(to, from, n); return 0;
}
struct nv_rs_kms_ioctl_params { u32 cmd; u32 size; u64 address; };
struct file_operations { int dummy; };
static const struct file_operations nv_rs_modeset_fops;
struct file { const struct file_operations *f_op; void *private_data; };
struct delayed_work { bool pending; unsigned long delay; };
struct nv_rs_kms_head_state {
    struct nv_rs_kms_device *dev;
    bool active;
    atomic_t vblank_enabled, hw_vblank_seen;
    int vblank_work_lock;
    struct delayed_work vblank_work;
    int vblank_irq_slot;
    bool vblank_irq_armed;
    atomic64_t hw_vblank_seq;
    atomic_t vblank_waiters_count;
    struct list_head vblank_waiters;
};
struct nv_rs_kms_device {
    u32 num_heads, gpu_id;
    bool rm_open, has_physical_connectors;
    atomic_t vblank_sem_count;
    struct nv_rs_kms_head_state heads[NV_RS_KMS_MAX_HEADS];
};
struct nv_rs_kms_device_slot {
    u32 num_disps;
    u32 num_heads;
    struct nv_rs_kms_device *kms_dev;
};
struct nv_rs_modeset_file {
    struct mutex lock;
    atomic_t fd_role;
    int event_wq;
};
struct nv_rs_vblank_waiter {
    struct list_head link;
    struct nv_rs_modeset_file *owner_file;
    u32 owner_device_handle;
    struct file *ev_filp;
    bool is_hw;
    u64 arm_seq;
};
static struct file g_ev_filp;
static struct nv_rs_modeset_file g_ev_file;
static struct nv_rs_kms_device_slot g_slot;
static int mock_rearm_rc;
static u32 mock_rearm_calls;
static int nv_rs_modeset_rearm_vblank_intr(u32 gpu_id, u32 head) {
    (void)gpu_id; (void)head;
    mock_rearm_calls++;
    return mock_rearm_rc;
}
static int nv_rs_nvkms_validate_notify_vblank(u64 a, u32 s, u32 d, u32 disp, u32 h) {
    (void)a; (void)s; (void)d; (void)disp; (void)h; return 0;
}
static bool nv_rs_modeset_has_disp_head(struct nv_rs_modeset_file *f, u32 d, u32 disp, u32 h) {
    (void)f; (void)d; (void)disp; (void)h; return true;
}
static bool nv_rs_modeset_get_device_info(struct nv_rs_modeset_file *f, u32 d, u32 *r, u32 *nd, u32 *nh, struct nv_rs_kms_device **out) {
    (void)f; (void)d; (void)r; (void)nd; (void)nh;
    *out = g_slot.kms_dev; return true;
}
static struct nv_rs_kms_device_slot *nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 d) {
    (void)f; (void)d; return &g_slot;
}
static struct file *fget(int fd) { return fd == 9 ? &g_ev_filp : NULL; }
static void fput(struct file *filp) { (void)filp; }
static struct workqueue_struct { int dummy; } g_wq;
static struct workqueue_struct *nv_rs_kms_wq = &g_wq;
static inline void smp_mb__after_atomic(void) {}
static bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *w, unsigned long d) {
    (void)wq;
    if (w->pending) return false;
    w->pending = true;
    w->delay = d;
    return true;
}
static void cancel_delayed_work(struct delayed_work *w) { w->pending = false; }
#define mod_delayed_work nv_rs_kms_mod_delayed_work
static void kms_close_device(struct nv_rs_kms_device *d) { (void)d; }
static void kms_start_vblank_locked(struct nv_rs_kms_head_state *hs) { (void)hs; }
"""
            + fns
            + r"""
#define WATCHDOG_DELAY 100UL
static bool irq_before_publish;
static void atomic_inc(atomic_t *a) {
    if (irq_before_publish) {
        irq_before_publish = false;
        assert(a == &g_slot.kms_dev->heads[0].vblank_waiters_count && a->v == 0);
        kms_vblank_irq_trampoline((unsigned long)g_slot.kms_dev, 0, 0);
        assert(g_slot.kms_dev->heads[0].vblank_work.delay == WATCHDOG_DELAY);
    }
    a->v++;
}
static long notify_head0(struct nv_rs_modeset_file *f, struct nv_rs_kms_device *kdev) {
    u32 req[5] = { 1u, 1u, 0u, 9u, 0u };
    struct nv_rs_kms_ioctl_params p = { .size = 20u, .address = (u64)(uintptr_t)req };
    (void)kdev;
    return nv_rs_modeset_notify_vblank(f, &p);
}
int main(void) {
    struct nv_rs_modeset_file f;
    struct nv_rs_kms_device kdev;
    memset(&f, 0, sizeof(f));
    memset(&g_ev_file, 0, sizeof(g_ev_file));
    memset(&kdev, 0, sizeof(kdev));
    INIT_LIST_HEAD(&kdev.heads[0].vblank_waiters);
    g_ev_filp.f_op = &nv_rs_modeset_fops;
    g_ev_filp.private_data = &g_ev_file;
    kdev.num_heads = 1u;
    kdev.gpu_id = 3u;
    kdev.rm_open = true;
    kdev.has_physical_connectors = true;
    kdev.heads[0].dev = &kdev;
    kdev.heads[0].active = true;
    kdev.heads[0].vblank_irq_slot = 0;
    g_slot.num_disps = 1u;
    g_slot.num_heads = 1u;
    g_slot.kms_dev = &kdev;

    /* 1. Transient false -> true recovers. A watchdog can outlive the last
     * semaphore control. Bring it forward only if an IRQ arrives between
     * sampling arm_seq and publishing the first waiter. */
    struct nv_rs_kms_head_state *hs = &kdev.heads[0];
    for (int race = 0; race <= 1; race++) {
        hs->vblank_irq_armed = false;
        mock_rearm_calls = 0u;
        mock_rearm_rc = 0;
        assert(queue_delayed_work(nv_rs_kms_wq, &hs->vblank_work, WATCHDOG_DELAY));
        irq_before_publish = race;
        assert(notify_head0(&f, &kdev) == 0);
        assert(mock_rearm_calls == 1u && hs->vblank_irq_armed);
        assert(hs->hw_vblank_seq.v == race);
        assert(hs->vblank_work.pending && hs->vblank_work.delay == (race ? 0 : WATCHDOG_DELAY));
        cancel_delayed_work(&hs->vblank_work);
        assert(hs->vblank_waiters_count.v == 1);
        free(hs->vblank_waiters.next);
        INIT_LIST_HEAD(&hs->vblank_waiters);
        atomic_set(&hs->vblank_waiters_count, 0);
    }

    /* 2. Stale true -> false on -EBUSY rejects with -EOPNOTSUPP and clears armed state. */
    kdev.heads[0].vblank_irq_armed = true;
    mock_rearm_calls = 0u;
    mock_rearm_rc = -EBUSY;
    assert(notify_head0(&f, &kdev) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 1u && !kdev.heads[0].vblank_irq_armed);

    /* 3. Stale true -> false on -ENODEV rejects with -EOPNOTSUPP and clears armed state. */
    kdev.heads[0].vblank_irq_armed = true;
    mock_rearm_calls = 0u;
    mock_rearm_rc = -ENODEV;
    assert(notify_head0(&f, &kdev) == -EOPNOTSUPP);
    assert(mock_rearm_calls == 1u && !kdev.heads[0].vblank_irq_armed);
    return 0;
}
"""
        )
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "notify_vblank_rearm"
            subprocess.run(
                [*cc_cmd(), "-D__KERNEL__", "-Wall", "-Werror", "-x", "c", "-", "-o", str(exe)],
                input=harness,
                text=True,
                check=True,
            )
            run_probe(exe, "notify_vblank_rearm", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
