#!/usr/bin/env python3
"""Offscreen (NO_SCANOUT) buffers must be exportable to an RM file descriptor (#1157).

On a TU106 with XWayland, 24 of 30 GEM_EXPORT_NVKMS_MEMORY calls returned -EINVAL. The report
did not capture the buffers' flags, but NO_SCANOUT buffers are backed with system pages, and
those had no RM handle to export at the time. This runs the driver's own allocation and export
functions against a mock RM that counts references.
"""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import extract_function  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
MODESET_C = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_C = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"

MODESET_FUNCS = (
    "static int kms_attach_sysmem_rm_handle(",
    "static struct nv_rs_kms_memory *kms_alloc_memory(",
    "static int kms_export_memory_fd(",
    "static int kms_export_dmabuf_sgt_fd(",
)
DRM_FUNCS = (
    "static inline bool nv_rs_drm_modeset_ready(",
    "static inline int nv_rs_drm_enter_modeset_err(",
    "static inline int nv_rs_drm_enter_modeset(",
    "static void nv_rs_drm_nvkms_sgt_release(",
    "static int nv_rs_export_nvkms_sysmem_pages(",
    "static int nv_rs_ioctl_gem_export_nvkms_memory(",
)

MOCK = r"""
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef u64 dma_addr_t;
#define __user
#define GFP_KERNEL 0
#define __GFP_ZERO 0
#define __GFP_NOWARN 0
#define MAX_ORDER 10U
#define PAGE_SHIFT 12
#define PAGE_SIZE 4096ULL
#define PAGE_ALIGN(x) (((x) + PAGE_SIZE - 1ULL) & ~(PAGE_SIZE - 1ULL))
#define NV_RS_KMS_ALLOC_FORCE_SYSMEM (1U << 31)
#define NV_RS_KMS_ALLOC_STATIC_BAR1 (1U << 30)
#define kms_fail(rc, ...) (rc)
#define NV_RS_KMS_MAX_HEADS 4
#define NV_KMS_H_DEVICE 0x80001U
#define NV_KMS_H_SUBDEVICE 0x80002U
#define NV_KMS_H_CORE_CH 0x80020U
#define NV_KMS_H_WIN_CH_BASE 0x80030U
#define NV_KMS_H_FB_MEM_BASE 0x90000U
#define NV_KMS_H_FB_CTX_BASE 0xa0000U
#define DMA_BIDIRECTIONAL 0
#define DMA_TO_DEVICE 1
#define DMA_ATTR_SKIP_CPU_SYNC 1
#define READ_ONCE(x) (x)
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define kzalloc(sz, fl) calloc(1, (sz))
#define kvcalloc(n, sz, fl) calloc((n), (sz))

#define atomic64_inc_return(p) (++*(p))
#define mutex_lock(m) ((void)(m))
#define mutex_unlock(m) ((void)(m))
#define list_add_tail(n, h) ((void)(n), (void)(h))
#define CHECK(c) do { if (!(c)) { printf("line %d: %s\n", __LINE__, #c); exit(1); } } while (0)
/* Offscreen buffers must not reach video memory, BAR1 or the display engine. */
#define NEVER(name) static int name() { printf("unexpected call: " #name "\n"); exit(1); }

struct page { int dummy; };
struct sg_table { struct page *const *pages; u32 count; };
struct device { int dummy; };
struct pci_dev { struct device dev; };
struct module { int refs; };
struct drm_file { int dummy; };
struct ida { int live; int next; bool allocated[32]; u32 last_free; };
struct nv_rs_modeset_vram_alloc { u64 vram_offset, bar1_phys, size, token; u8 pte_kind; };
struct nv_rs_kms_memory {
    u64 handle_id, size; u32 page_count;
    u8 block_linear, compressible, is_vidmem, no_scanout;
    u64 vram_offset, vram_token, bar1_phys, bar1_cookie;
    bool bar1_revoked, bar1_zap_done, bar1_suspended, bar1_peer_suspended;
    u32 rm_mem_handle, rm_ctxdma_handle;
    struct page **pages; u32 refcount;
};
struct nv_rs_kms_mem_entry {
    int link; struct nv_rs_kms_memory mem; u32 fb_slot; u8 scanout_vram_valid;
    u32 unconfirmed_ctxdma_handle;
    struct sg_table *sysmem_dma_sgt; struct device *sysmem_dma_dev;
};
struct nv_rs_kms_device {
    u32 gpu_id, h_client;
    bool rm_open, rm_disp_ready, hw_channels_ready, win_ready[NV_RS_KMS_MAX_HEADS];
    struct { u64 bar1_phys; u32 generic_page_kind, window_channel_class; void *os_device_ptr; } caps;
    int mem_list; u64 bar1_revoke_epoch; struct ida fb_slot_ida; bool bar1_quiesced;
};
struct nv_rs_drm_device { struct nv_rs_kms_device *kms_dev; struct pci_dev *pdev; };
struct drm_device { struct nv_rs_drm_device *nv; };
struct drm_gem_object { u64 size; int refs; };
enum { NV_RS_GEM_NVKMS = 1 };
struct nv_rs_gem_object { struct drm_gem_object base; int kind; struct nv_rs_kms_memory *kms_mem; };
struct drm_nvidia_gem_export_nvkms_memory_params { u32 handle; u64 nvkms_params_ptr, nvkms_params_size; };

static int nv_rs_kms_lock;
static u64 nv_rs_kms_handle_gen;
static u32 max_alloc_mb = 256;
static struct module this_module;
#define THIS_MODULE (&this_module)

/* Faults to inject. */
static int fail_register_pages, fail_register_sgt, needs_sync;
static u32 fail_export, fail_free, quarantined_gpu;
static bool nv_rs_modeset_gpu_quarantined(u32 gpu_id) { return gpu_id == quarantined_gpu; }
/* Mock RM: one page-list memory object, and what the last export asked for. */
static struct { u32 handle; int refs; void (*release)(void *); void *priv; struct module *owner;
                struct page *const *pages; } ext;
static struct { int calls; u32 client, type, dev, parent, handle, fd; } export;
static struct { u32 handle; struct page **pages; u32 count; } registered;
static int dma_maps;
static struct sg_table *live_sgt;
static bool sg_entries_live;
static void *live_rel;

static void *alloc_rel(size_t size)
{
    CHECK(!live_rel);
    live_rel = calloc(1, size);
    CHECK(live_rel);
    return live_rel;
}

static void kfree(void *ptr)
{
    if (ptr && ptr == live_sgt) {
        CHECK(!sg_entries_live);
        live_sgt = NULL;
    } else {
        CHECK(ptr && ptr == live_rel);
        live_rel = NULL;
    }
    free(ptr);
}

static int ida_alloc_range(struct ida *i, int lo, int hi, int fl)
{
    int id = lo + i->next++;
    (void)fl;
    CHECK(id >= 0 && id <= hi && (unsigned int)id < sizeof(i->allocated) / sizeof(i->allocated[0]));
    CHECK(!i->allocated[id]);
    i->allocated[id] = true;
    i->live++;
    return id;
}
static void ida_free(struct ida *i, u32 id)
{
    CHECK(id < sizeof(i->allocated) / sizeof(i->allocated[0]) && i->allocated[id]);
    i->allocated[id] = false;
    i->last_free = id;
    i->live--;
}

static struct page *alloc_page(int fl) { (void)fl; return calloc(1, sizeof(struct page)); }
static struct page *alloc_pages(int fl, unsigned int o) { (void)fl; (void)o; return NULL; }
static void split_page(struct page *p, unsigned int o) { (void)p; (void)o; }
static void __free_page(struct page *p) { free(p); }
static unsigned int get_order(u64 size) { (void)size; return 0; }
static void kms_init_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }
static void kms_destroy_mem_entry_sync(struct nv_rs_kms_mem_entry *e) { (void)e; }

NEVER(kms_rm_alloc_sized) NEVER(nv_rs_modeset_query_rm_mem) NEVER(nv_rs_modeset_vram_bar1_info)
NEVER(nv_rs_modeset_bar1_map) NEVER(nv_rs_modeset_bar1_unmap) NEVER(nv_rs_modeset_vram_alloc)
NEVER(nv_rs_modeset_vram_free) NEVER(nv_rs_modeset_gsp_register_mem)
NEVER(nv_rs_modeset_gsp_alloc_ctxdma) NEVER(nv_rs_modeset_gsp_bind_ctxdma)
NEVER(kms_bind_fb_ctxdma) NEVER(kms_free_memory_entry) NEVER(kms_retain_mem_entry)
NEVER(kms_sgt_dma_contiguous) NEVER(sg_alloc_table_from_pages)
static struct device *get_device(struct device *d) { return d; }

static int nv_rs_rmapi_register_kms_pages(u32 client, u32 dev, u32 h, u32 gpu,
                                          struct page **pages, u32 count)
{
    (void)client; (void)dev; (void)gpu;
    if (fail_register_pages)
        return -EOPNOTSUPP;
    registered.handle = h; registered.pages = pages; registered.count = count;
    return 0;
}

static void ext_put(void)
{
    if (--ext.refs == 0) {
        ext.release(ext.priv);
        ext.owner->refs--;
        ext.handle = 0;
    }
}

static int nv_rs_rmapi_register_external_sgt(u32 client, u32 dev, u32 h, u32 gpu,
                                             const struct sg_table *sgt, u64 size,
                                             void (*release)(void *), void *priv,
                                             struct module *owner)
{
    (void)client; (void)dev; (void)gpu;
    if (size != sgt->count * PAGE_SIZE)
        return -EINVAL;
    if (fail_register_sgt)
        return -ENOMEM;
    ext.handle = h; ext.refs = 1; ext.release = release; ext.priv = priv; ext.owner = owner;
    ext.pages = sgt->pages;
    return 0;
}

static u32 kms_rm_control(u32 client, u32 object, u32 cmd, void *params, u32 size)
{
    u32 w[6];

    CHECK(cmd == 0x3d05U && size == sizeof(w) && client == object);
    memcpy(w, params, sizeof(w));
    export.calls++;
    export.client = client; export.type = w[0]; export.dev = w[1]; export.parent = w[2];
    export.handle = w[3]; export.fd = w[4];
    if (fail_export)
        return fail_export;
    if (w[3] == ext.handle)
        ext.refs++; /* the file descriptor holds its own reference */
    else
        CHECK(w[3] == registered.handle);
    return 0;
}

static bool kms_rm_free_confirmed(u32 client, u32 parent, u32 h)
{
    (void)client; (void)parent;
    CHECK(h == ext.handle);
    if (fail_free)
        return false;
    ext_put();
    return true;
}

static struct sg_table *drm_prime_pages_to_sg(struct drm_device *d, struct page **pages, u32 n)
{
    struct sg_table *sgt = calloc(1, sizeof(*sgt));

    (void)d;
    CHECK(sgt && !live_sgt);
    live_sgt = sgt;
    sg_entries_live = true;
    sgt->count = n;
    sgt->pages = pages;
    return sgt;
}
static int dma_map_sgtable(struct device *d, struct sg_table *s, int dir, int attrs)
{ (void)d; (void)s; (void)dir; (void)attrs; dma_maps++; return 0; }
static void dma_unmap_sgtable(struct device *d, struct sg_table *s, int dir, int attrs)
{ (void)d; (void)s; (void)dir; (void)attrs; dma_maps--; }
static void sg_free_table(struct sg_table *s) {
    CHECK(s && s == live_sgt && sg_entries_live);
    sg_entries_live = false;
}
static bool nv_rs_rmapi_sgt_needs_sync(struct pci_dev *p, const struct sg_table *s,
                                       struct page *const *pages, u32 n)
{ (void)p; (void)s; (void)pages; (void)n; return needs_sync; }
static bool try_module_get(struct module *m) { m->refs++; return true; }
static void module_put(struct module *m) { m->refs--; }

static bool modeset = true;
static struct nv_rs_gem_object gem;
static struct nv_rs_drm_device *to_nv_drm_dev(struct drm_device *d) { return d->nv; }
static struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *o) { return (void *)o; }
static bool drm_dev_enter(struct drm_device *d, int *idx) { (void)d; *idx = 0; return true; }
static void drm_dev_exit(int idx) { (void)idx; }
static void drm_gem_object_get(struct drm_gem_object *o) { o->refs++; }
static void drm_gem_object_put(struct drm_gem_object *o) { o->refs--; }
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *f, u32 h)
{ (void)f; (void)h; gem.base.refs++; return &gem.base; }
static int copy_from_user(void *d, const void *s, size_t n) { memcpy(d, s, n); return 0; }
static int copy_to_user(void *d, const void *s, size_t n) { memcpy(d, s, n); return 0; }
static struct {
    int (*export_memory_fd)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *, u32);
    int (*export_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *, u64 *);
    int (*export_dmabuf_sgt_fd)(struct nv_rs_kms_device *, const struct sg_table *, u64, u32,
                                void (*)(void *), void *, struct module *);
} nv_kms;
"""

SCENARIOS = r"""
static struct nv_rs_kms_device kms = {
    .gpu_id = 0x500, .h_client = 0xc1d00002U, .rm_open = true, .rm_disp_ready = true,
    .hw_channels_ready = true,
    .caps = { .bar1_phys = 0xd0000000ULL, .window_channel_class = 0xc57eU /* TU106 */ },
};
static struct pci_dev pdev;
static struct nv_rs_drm_device nv = { .kms_dev = &kms, .pdev = &pdev };
static struct drm_device drm = { .nv = &nv };

static void new_offscreen_buffer(void)
{
    struct nv_rs_kms_memory *mem;

    memset(&kms.fb_slot_ida, 0, sizeof(kms.fb_slot_ida));
    memset(&registered, 0, sizeof(registered));
    memset(&export, 0, sizeof(export));
    memset(&ext, 0, sizeof(ext));
    kms.caps.os_device_ptr = &pdev.dev;
    this_module.refs = 0;
    mem = kms_alloc_memory(&kms, 1920 * 1080 * 4, 1, 0, 1U /* NO_SCANOUT */);
    CHECK(mem && !mem->is_vidmem && mem->no_scanout && mem->pages && mem->page_count == 2025);
    gem = (struct nv_rs_gem_object){ .base = { .size = mem->size, .refs = 1 },
                                     .kind = NV_RS_GEM_NVKMS, .kms_mem = mem };
}

static int export_to(u32 fd)
{
    struct drm_nvidia_gem_export_nvkms_memory_params p = {
        .handle = 1, .nvkms_params_ptr = (uintptr_t)&fd, .nvkms_params_size = sizeof(fd),
    };

    return nv_rs_ioctl_gem_export_nvkms_memory(&drm, &p, NULL);
}

static void check_request(u32 fd, int calls)
{
    CHECK(export.calls == calls && export.client == kms.h_client && export.type == 1);
    CHECK(export.dev == NV_KMS_H_DEVICE && export.parent == NV_KMS_H_DEVICE && export.fd == fd);
}

/* Nothing of a page-list export is left, apart from `slots` handle slots. */
static void check_released(int slots)
{
    CHECK(gem.base.refs == 1 && this_module.refs == 0 && dma_maps == 0);
    CHECK(!live_sgt && !live_rel);
    CHECK(kms.fb_slot_ida.live == slots);
}

int main(void)
{
    nv_kms.export_memory_fd = kms_export_memory_fd;
    nv_kms.export_dmabuf_sgt_fd = kms_export_dmabuf_sgt_fd;

    /* The pages get an RM handle at allocation, and the export names that handle. */
    new_offscreen_buffer();
    CHECK(registered.handle && gem.kms_mem->rm_mem_handle == registered.handle);
    CHECK(registered.pages == gem.kms_mem->pages && registered.count == gem.kms_mem->page_count);
    CHECK(export_to(41) == 0);
    check_request(41, 1);
    CHECK(export.handle == registered.handle);
    check_released(1);

    /* RM refuses the export: the caller must see it. */
    new_offscreen_buffer();
    u32 existing_handle = gem.kms_mem->rm_mem_handle;
    CHECK(existing_handle && existing_handle == registered.handle);
    fail_export = 0x57;
    CHECK(export_to(42) == -EINVAL && export.calls == 1);
    CHECK(export.handle == existing_handle && gem.kms_mem->rm_mem_handle == existing_handle);
    CHECK(kms.fb_slot_ida.last_free == 0U);
    check_released(1);
    fail_export = 0;

    /* No handle at allocation: the buffer still exists, and its pages are exported through a
     * temporary handle. The descriptor keeps them until it is closed. */
    fail_register_pages = 1;
    new_offscreen_buffer();
    CHECK(gem.kms_mem->rm_mem_handle == 0 && kms.fb_slot_ida.live == 0);
    fail_export = 0x57;
    CHECK(export_to(43) == -EINVAL);
    check_request(43, 1);
    check_released(0);
    CHECK(ext.refs == 0 && ext.handle == 0);
    fail_export = 0;

    /* Retry on the same GEM and close the descriptor to release its reference. */
    u32 temporary_slot = 1U + kms.fb_slot_ida.next;
    CHECK(export_to(44) == 0);
    check_request(44, 2);
    CHECK(ext.handle && export.handle == ext.handle && ext.pages == gem.kms_mem->pages);
    CHECK(ext.refs == 1 && gem.base.refs == 2 && this_module.refs == 1 && dma_maps == 1);
    CHECK(kms.fb_slot_ida.live == 0 && kms.fb_slot_ida.last_free == temporary_slot);
    CHECK(live_sgt && sg_entries_live && live_rel && live_rel == ext.priv);
    ext_put(); /* close the descriptor */
    check_released(0);
    CHECK(ext.refs == 0 && ext.handle == 0);

    new_offscreen_buffer();
    fail_register_sgt = 1;
    CHECK(export_to(45) == -ENOMEM && export.calls == 0);
    check_released(0);
    fail_register_sgt = 0;

    new_offscreen_buffer();
    needs_sync = 1;
    CHECK(export_to(46) == -EOPNOTSUPP && export.calls == 0);
    check_released(0);
    needs_sync = 0;

    /* The GPU ended without a confirmed stop: a program could never free what it imports. No new buffer, and one
     * from before is not exported and keeps no reference. */
    new_offscreen_buffer();
    quarantined_gpu = kms.gpu_id;
    CHECK(!kms_alloc_memory(&kms, 4096, 0, 0, 1U));
    CHECK(export_to(48) == -ENODEV && export.calls == 0);
    check_released(0);
    quarantined_gpu = 0;

    /* RM did not confirm the free: the handle may still be live, so its slot is not reused. */
    new_offscreen_buffer();
    fail_free = 1;
    temporary_slot = 1U + kms.fb_slot_ida.next;
    CHECK(export_to(47) == 0 && kms.fb_slot_ida.live == 1);
    CHECK(kms.fb_slot_ida.allocated[temporary_slot]);
    return 0;
}
"""


class OffscreenExport(unittest.TestCase):
    def test_offscreen_buffer_exports_to_an_rm_fd(self) -> None:
        modeset, drm = MODESET_C.read_text(encoding="utf-8"), DRM_C.read_text(encoding="utf-8")
        start = drm.index("struct nv_rs_drm_nvkms_sgt_rel {")
        release_context = drm[start : drm.index("\n};", start) + 3]
        code = "\n".join(
            [MOCK]
            + [extract_function(modeset, f) for f in MODESET_FUNCS]
            + ["#undef kzalloc\n#define kzalloc(sz, fl) alloc_rel(sz)", release_context]
            + [extract_function(drm, f) for f in DRM_FUNCS]
            + [SCENARIOS]
        )
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp, "export.c"), Path(tmp, "export")
            src.write_text(code, encoding="utf-8")
            # gnu11: the NEVER() stubs take any arguments.
            built = subprocess.run(
                ["cc", "-std=gnu11", "-w", "-o", str(exe), str(src)], capture_output=True, text=True
            )
            self.assertEqual(built.returncode, 0, built.stderr)
            ran = subprocess.run([str(exe)], capture_output=True, text=True, timeout=30)
        self.assertEqual(ran.returncode, 0, ran.stdout + ran.stderr)


if __name__ == "__main__":
    unittest.main()
