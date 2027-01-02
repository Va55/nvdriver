#!/usr/bin/env python3
"""Compiled-C regression tests for Stock 580.178.04 modeset=0 DRM ioctl gates (#1612).

Extracts the real ioctl handlers from kernel-open/nvidia-drm/nvidia_rs_drm.c and
verifies every modeset-gated DRM_IOCTL_NVIDIA_* handler under:
  - modeset=0 with kms_dev != NULL and kms_dev == NULL
  - modeset=1 with kms_dev == NULL
  - unplugged device (drm_dev_enter() == false -> -ENODEV)
  - exact Stock 580.178.04 error code and check ordering:
      * GEM_IMPORT_NVKMS_MEMORY -> -EOPNOTSUPP before mem_size == 0 (-EINVAL)
      * GEM_EXPORT_NVKMS_MEMORY -> -EOPNOTSUPP before handle lookup
      * GEM_EXPORT_DMABUF_MEMORY -> -EINVAL before __pad and handle lookup
      * GEM_IDENTIFY_OBJECT -> -EOPNOTSUPP before handle lookup
      * GEM_PRIME_FENCE_ATTACH -> -EOPNOTSUPP before handle lookup
      * SEMSURF_FENCE_CREATE -> -EOPNOTSUPP before handle lookup
      * SEMSURF_FENCE_ATTACH -> -EOPNOTSUPP before handle lookup
      * GET_DPY_ID_FOR_CONNECTOR_ID / GET_CONNECTOR_ID_FOR_DPY_ID -> -EOPNOTSUPP
      * GET_CRTC_CRC32 / GET_CRTC_CRC32_V2 / GRANT_PERMISSIONS / REVOKE_PERMISSIONS
        / GEM_ALLOC_NVKMS_MEMORY / PRIME_FENCE_CONTEXT_CREATE / SEMSURF_FENCE_CTX_CREATE -> -EOPNOTSUPP
      * DMABUF_SUPPORTED / FENCE_SUPPORTED -> -EINVAL when !modeset, 0 when ready
      * GET_DEV_INFO -> 0 with capability fields zeroed when !modeset, populated when ready
      * Non-modeset ioctls (GEM_IMPORT_USERSPACE_MEMORY, GET_CLIENT_CAPABILITY,
        GET_DRM_FILE_UNIQUE_ID, GEM_MAP_OFFSET) continue to bypass modeset gates when modeset=0
"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "tools"), str(Path(__file__).resolve().parent)]
from check_drm_ioctl_abi import extract_rs_drm_uapi_section
from test_drm_master_lifecycle import DRM_SOURCE, cc_cmd, extract_function, run_probe
from test_modeset_dp_dpms import extract_defines

SURFACE_VALID_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_surface_valid.h"
KMS_ABI_H = ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h"

FUNCTIONS = (
    "static inline struct nv_rs_drm_device *to_nv_drm_dev(",
    "static inline bool nv_rs_drm_modeset_ready(",
    "static inline int nv_rs_drm_enter_modeset_err(",
    "static inline int nv_rs_drm_enter_modeset(",
    "static int nv_rs_ioctl_get_dev_info(",
    "static int nv_rs_ioctl_get_client_capability(",
    "static int nv_rs_ioctl_get_drm_file_unique_id(",
    "static int nv_rs_ioctl_dmabuf_supported(",
    "static int nv_rs_ioctl_fence_supported(",
    "static int nv_rs_ioctl_gem_alloc_nvkms_memory(",
    "static int nv_rs_ioctl_gem_import_nvkms_memory(",
    "static int nv_rs_ioctl_gem_import_userspace_memory(",
    "static int nv_rs_ioctl_gem_export_nvkms_memory(",
    "static int nv_rs_ioctl_gem_export_dmabuf_memory(",
    "static int nv_rs_ioctl_gem_map_offset(",
    "static int nv_rs_ioctl_gem_identify_object(",
    "static int nv_rs_ioctl_prime_fence_ctx_create(",
    "static int nv_rs_ioctl_gem_prime_fence_attach(",
    "static int nv_rs_ioctl_semsurf_fence_ctx_create(",
    "static int nv_rs_ioctl_semsurf_fence_create(",
    "static int nv_rs_ioctl_semsurf_fence_attach(",
    "static int nv_rs_ioctl_get_crtc_crc32(",
    "static int nv_rs_ioctl_get_crtc_crc32_v2(",
    "static int nv_rs_ioctl_get_dpy_for_conn(",
    "static int nv_rs_ioctl_get_conn_for_dpy(",
    "static u64 nv_rs_drm_issuer_id(",
    "static int nv_rs_ioctl_grant_permissions(",
    "static int nv_rs_ioctl_revoke_permissions(",
)

STUBS = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;

#define __user
#define __iomem
#define GFP_KERNEL 0
#define PAGE_SHIFT 12
#define PAGE_SIZE 4096ULL
#define RLIMIT_MEMLOCK 8
#define CAP_IPC_LOCK 14
#define FOLL_WRITE 1
#define FOLL_LONGTERM 2
#define THIS_MODULE ((struct module *)0x1)
#define DRM_COMMAND_BASE 0x40
#define DRM_IO(nr) _IO('d', nr)
#define DRM_IOW(nr, type) _IOW('d', nr, type)
#define DRM_IOWR(nr, type) _IOWR('d', nr, type)
#define DRM_CLIENT_CAP_STEREO_3D 1
#define DRM_CLIENT_CAP_UNIVERSAL_PLANES 2
#define DRM_CLIENT_CAP_ATOMIC 3
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095L)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define check_mul_overflow(a, b, d) __builtin_mul_overflow((a), (b), (d))
#define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
"""

HARNESS = r"""
struct list_head { struct list_head *next, *prev; };
static inline void INIT_LIST_HEAD(struct list_head *h) { h->next = h; h->prev = h; }
typedef int spinlock_t;
typedef int atomic_t;
struct mutex { int dummy; };
#define spin_lock_init(l) do { *(l) = 0; } while (0)
#define mutex_init(m) do { (m)->dummy = 0; } while (0)
#define mutex_destroy(m) do { (void)(m); } while (0)
#define mutex_lock(m) do { (void)(m); } while (0)
#define mutex_unlock(m) do { (void)(m); } while (0)
#define atomic_set(a, v) do { *(a) = (v); } while (0)

enum nv_rs_gem_kind {
    NV_RS_GEM_NVKMS = 0,
    NV_RS_GEM_DMABUF = 1,
    NV_RS_GEM_USERMEMORY = 2,
    NV_RS_GEM_FENCE_CTX = 3,
    NV_RS_GEM_PRIME_FENCE_CTX = 4,
};

struct module { int dummy; };
struct drm_minor { int index; };
struct drm_device { struct drm_minor *primary; void *dev_private; };
struct nv_rs_drm_file_priv { u64 unique_id; };
struct drm_file {
    void *driver_priv;
    bool stereo_allowed;
    bool universal_planes;
    bool atomic;
};
struct drm_vma_offset_node { u64 addr; };
struct dma_resv { int dummy; };
struct drm_gem_object_funcs { int dummy; };
struct drm_gem_object {
    size_t size;
    int refs;
    struct dma_resv *resv;
    struct drm_vma_offset_node vma_node;
    const struct drm_gem_object_funcs *funcs;
};
struct scatterlist { int dummy; };
struct sg_table { struct scatterlist *sgl; };
struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_memory {
    size_t size;
    u32 rm_mem_handle;
    bool is_vidmem;
    void *pages;
    u32 page_count;
    u64 bar1_phys;
    bool bar1_revoked;
    bool bar1_suspended;
    struct mutex bar1_lock;
    u8 compressible;
    u8 block_linear;
    u8 has_surface_params;
    u32 surface_layout;
    u32 log2_gobs_per_block_y;
    u32 pitch_in_blocks;
};
struct nv_rs_kms_semsurf { int dummy; };
struct nv_rs_kms_gpu_caps {
    u32 generic_page_kind;
    u32 page_kind_generation;
    u32 sector_layout;
};
struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    struct nv_rs_kms_gpu_caps caps;
    u32 gpu_id;
};
struct nv_rs_gem_object {
    struct drm_gem_object base;
    struct nv_rs_drm_device *nv_dev;
    enum nv_rs_gem_kind kind;
    struct nv_rs_kms_memory *kms_mem;
    struct nv_rs_kms_semsurf *semsurf;
    struct sg_table *import_sgt;
    struct page **user_pages;
    unsigned long user_pages_count;
    struct mm_struct *pinned_mm;
    void __iomem *prime_bar1_io;
    u64 fence_ctx_id;
    u64 fence_sem_index;
    spinlock_t vidmem_dmabuf_lock;
    struct list_head vidmem_dmabufs;
    spinlock_t fence_signal_lock;
    struct list_head fence_signal_list;
    struct mutex fence_signal_mutex;
    struct mutex fence_ctx_lifecycle_lock;
    atomic_t fence_signal_err;
};
struct page { int dummy; };
struct mm_struct { s64 pinned_vm; };
struct task_struct { struct mm_struct *mm; };
static struct mm_struct mock_mm;
static struct task_struct mock_current = { .mm = &mock_mm };
#define current (&mock_current)
struct dma_fence { u64 context; u64 seqno; int refs; };
struct drm_crtc { int dummy; };
struct nv_rs_drm_crtc { struct drm_crtc base; u32 head; };
struct drm_mode_object { u32 id; };
struct drm_connector { struct drm_mode_object base; };
struct nv_rs_kms_connector_info { u32 dpy_id; };
struct nv_rs_drm_connector { struct drm_connector base; struct nv_rs_kms_connector_info info; };
struct drm_connector_list_iter { int pos; };

#define to_nv_gem(o) ((struct nv_rs_gem_object *)(o))
#define to_nv_crtc(c) ((struct nv_rs_drm_crtc *)(c))
#define to_nv_conn(c) ((struct nv_rs_drm_connector *)(c))

static void nv_rs_conn_get_route_info(struct nv_rs_drm_connector *nv_conn,
                                      bool prefer_pending,
                                      struct nv_rs_kms_connector_info *out)
{
    (void)prefer_pending;
    *out = nv_conn->info;
}

static bool nv_rs_conn_matches_dpy(struct nv_rs_drm_connector *nv_conn, u32 dpy_id)
{
    return dpy_id != 0U && nv_conn->info.dpy_id == dpy_id;
}

static bool modeset = true;
static const struct drm_gem_object_funcs nv_rs_gem_object_funcs;
static struct nv_rs_kms_device mock_kms;
static struct drm_minor mock_primary = { .index = 3 };
static struct nv_rs_drm_device mock_nv = {
    .kms_dev = &mock_kms,
    .gpu_id = 0x100U,
    .caps = { .generic_page_kind = 6U, .page_kind_generation = 2U, .sector_layout = 1U },
};
static struct drm_device mock_dev = { .primary = &mock_primary, .dev_private = &mock_nv };
static struct nv_rs_drm_file_priv mock_fpriv = { .unique_id = 0x55ULL };
static struct drm_file mock_file = {
    .driver_priv = &mock_fpriv,
    .stereo_allowed = true,
    .universal_planes = true,
    .atomic = false,
};
static struct nv_rs_gem_object mock_gem;
static struct nv_rs_drm_crtc mock_crtc = { .head = 0 };
static struct nv_rs_drm_connector mock_conn = { .base = { .base = { .id = 77U } }, .info = { .dpy_id = 0x100U } };

static struct {
    bool unplugged;
    bool return_gem;
    bool return_crtc;
    bool return_conn;
    int entered;
    int gem_lookups;
    int crtc_lookups;
    int conn_lookups;
    int validate_calls;
} st;

static void reset_state(bool m, struct nv_rs_kms_device *kms, bool unplugged)
{
    memset(&st, 0, sizeof(st));
    modeset = m;
    mock_nv.kms_dev = kms;
    st.unplugged = unplugged;
    memset(&mock_gem, 0, sizeof(mock_gem));
    mock_gem.kind = NV_RS_GEM_USERMEMORY;
    mock_gem.base.vma_node.addr = 0x1234000ULL;
}

static bool drm_dev_enter(struct drm_device *d, int *idx)
{
    (void)d;
    *idx = 9;
    if (st.unplugged)
        return false;
    st.entered++;
    return true;
}
static void drm_dev_exit(int idx)
{
    assert(idx == 9 && st.entered > 0);
    st.entered--;
}
static void drm_dev_get(struct drm_device *d) { (void)d; }
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *f, u32 h)
{
    (void)f;
    (void)h;
    st.gem_lookups++;
    if (!st.return_gem)
        return NULL;
    mock_gem.base.refs++;
    return &mock_gem.base;
}
static void drm_gem_object_get(struct drm_gem_object *o) { o->refs++; }
static void drm_gem_object_put(struct drm_gem_object *o) { assert(o->refs > 0); o->refs--; }
static int drm_gem_object_init(struct drm_device *d, struct drm_gem_object *o, size_t sz)
{ (void)d; o->size = sz; return 0; }
static int drm_gem_handle_create(struct drm_file *f, struct drm_gem_object *o, u32 *h)
{ (void)f; (void)o; *h = 1U; return 0; }
static int drm_gem_create_mmap_offset(struct drm_gem_object *o) { (void)o; return 0; }
static u64 drm_vma_node_offset_addr(struct drm_vma_offset_node *n) { return n->addr; }
static struct drm_crtc *drm_crtc_find(struct drm_device *d, struct drm_file *f, u32 id)
{ (void)d; (void)f; (void)id; st.crtc_lookups++; return st.return_crtc ? &mock_crtc.base : NULL; }
static struct drm_connector *drm_connector_lookup(struct drm_device *d, struct drm_file *f, u32 id)
{ (void)d; (void)f; (void)id; st.conn_lookups++; return st.return_conn ? &mock_conn.base : NULL; }
static void drm_connector_put(struct drm_connector *c) { (void)c; }
static void drm_connector_list_iter_begin(struct drm_device *d, struct drm_connector_list_iter *i)
{ (void)d; i->pos = 0; st.conn_lookups++; }
static void drm_connector_list_iter_end(struct drm_connector_list_iter *i) { (void)i; }
#define drm_for_each_connector_iter(conn, iter) \
    for ((conn) = ((iter)->pos++ == 0 && st.return_conn) ? &mock_conn.base : NULL; (conn); (conn) = NULL)

static void *kzalloc(size_t sz, int fl) { (void)fl; return calloc(1, sz); }
static void kfree(void *p) { free(p); }
static unsigned long copy_from_user(void *to, const void __user *from, unsigned long n)
{ memcpy(to, from, n); return 0; }
static unsigned long copy_to_user(void __user *to, const void *from, unsigned long n)
{ memcpy(to, from, n); return 0; }
static bool try_module_get(struct module *m) { (void)m; return true; }
static u64 dma_fence_context_alloc(unsigned num) { (void)num; return 1ULL; }
static void dma_fence_put(struct dma_fence *f) { (void)f; }
static void __iomem *ioremap_wc(u64 phys, size_t sz) { (void)phys; (void)sz; return NULL; }
static void *nv_rs_kms_pages_vmap(struct nv_rs_kms_memory *m) { (void)m; return NULL; }
static int nv_rs_kms_mem_bar1(struct nv_rs_drm_device *d, struct nv_rs_kms_memory *m) { (void)d; (void)m; return 0; }
static void nv_rs_gem_track(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_gem_attach_bar1_revoker(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_gem_attach_bar1_revoker_fn(struct nv_rs_gem_object *g, void *a, void *b, void *c)
{ (void)g; (void)a; (void)b; (void)c; }
static void nv_rs_gem_detach_bar1_revoker(struct nv_rs_gem_object *g) { (void)g; }
static void nv_rs_prime_fence_revoke_bar1(void) {}
static void nv_rs_prime_fence_commit_bar1(void) {}
static void nv_rs_prime_fence_unmap_bar1(struct nv_rs_gem_object *g) { (void)g; }
static struct nv_rs_gem_object *nv_rs_gem_create_nvkms(struct nv_rs_drm_device *d, u64 sz,
                                                       u8 bl, u8 comp, u32 fl)
{ (void)d; (void)sz; (void)bl; (void)comp; (void)fl; return ERR_PTR(-ENOMEM); }
static int nv_rs_export_nvkms_sysmem_pages(struct drm_device *d, struct nv_rs_drm_device *nv,
                                           struct drm_gem_object *o, struct nv_rs_gem_object *g,
                                           u32 fd)
{ (void)d; (void)nv; (void)o; (void)g; (void)fd; return -EIO; }
static void nv_rs_drm_gem_ext_release(void *priv) { (void)priv; }
static struct dma_fence *nv_rs_create_prime_fence(struct nv_rs_gem_object *g, u32 th)
{ (void)g; (void)th; return ERR_PTR(-EINVAL); }
static struct dma_fence *nv_rs_create_semsurf_fence(struct nv_rs_gem_object *g, u64 wv, u64 tm)
{ (void)g; (void)wv; (void)tm; return ERR_PTR(-EINVAL); }
static int nv_rs_dma_resv_attach_fence(struct dma_resv *r, struct dma_fence *f, bool shared)
{ (void)r; (void)f; (void)shared; return 0; }
static int nv_rs_create_sync_file_fd(struct dma_fence *f) { (void)f; return -ENOMEM; }
enum { NV_RS_SEMSURF_ATTACH = 1 };
#define nv_rs_trace_semsurf(ev, a, b, c, d, e) do { (void)(ev); (void)(a); (void)(b); (void)(c); (void)(d); (void)(e); } while (0)

static struct {
    struct nv_rs_kms_memory *(*import_memory_fd)(struct nv_rs_kms_device *, u32, u64, u8);
    struct nv_rs_kms_memory *(*import_memory)(struct nv_rs_kms_device *, u64, u64);
    void (*free_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *);
    int (*export_memory_fd)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *, u32);
    int (*export_memory)(struct nv_rs_kms_device *, struct nv_rs_kms_memory *, u64 *);
    int (*export_dmabuf_sgt_fd)(struct nv_rs_kms_device *, struct sg_table *, u64, u32,
                                void (*)(void *), void *, struct module *);
    struct nv_rs_kms_semsurf *(*semsurf_import)(struct nv_rs_kms_device *, u32, u32, u64);
    struct nv_rs_kms_semsurf *(*semsurf_create)(struct nv_rs_kms_device *, u64);
    void (*semsurf_destroy)(struct nv_rs_kms_device *, struct nv_rs_kms_semsurf *);
    int (*get_crc32)(struct nv_rs_kms_device *, u32, u32 *, u32 *, u32 *);
    int (*grant_permissions)(struct nv_rs_kms_device *, u64, s32, u32, u32);
    int (*revoke_permissions)(struct nv_rs_kms_device *, u64, u32, u32);
} nv_kms;

static int nv_rs_drm_validate_gem_alloc_nvkms(u8 m, u16 p0, u32 p1, u64 sz, u64 ps, u64 *out)
{ (void)p0; (void)p1; (void)sz; (void)ps; (void)out; st.validate_calls++; return m ? 0 : -EOPNOTSUPP; }
static int nv_rs_drm_validate_gem_import_userspace(u64 addr, u64 sz, u64 ps, u64 *out)
{ (void)addr; (void)sz; (void)ps; *out = 1; st.validate_calls++; return -ERANGE; }
static int nv_rs_drm_validate_gem_export_dmabuf(u8 m, u32 pad, u32 kind, u64 ptr, u64 sz)
{ (void)pad; (void)kind; (void)ptr; (void)sz; st.validate_calls++; return m ? 0 : -EINVAL; }
static unsigned long rlimit(unsigned int r) { (void)r; return 16ULL * PAGE_SIZE; }
static bool capable(int cap) { (void)cap; return false; }
static s64 atomic64_add_return(unsigned long n, s64 *v) { *v += (s64)n; return *v; }
static void atomic64_sub(unsigned long n, s64 *v) { *v -= (s64)n; }
static void *kvcalloc(size_t n, size_t sz, int fl) { (void)fl; return calloc(n, sz); }
static void kvfree(void *p) { free(p); }
static long pin_user_pages_fast(unsigned long start, int nr, unsigned int fl, struct page **p)
{ (void)start; (void)nr; (void)fl; (void)p; return -EFAULT; }
static void unpin_user_pages(struct page **p, unsigned long n) { (void)p; (void)n; }
static void mmgrab(struct mm_struct *mm) { (void)mm; }
static void mmdrop(struct mm_struct *mm) { (void)mm; }

@DRIVER@

static void check_balanced(void)
{
    assert(st.entered == 0);
    assert(mock_gem.base.refs == 0);
}

static void check_all_gated_when_disabled(bool m, struct nv_rs_kms_device *kms, bool unplugged)
{
    int want_eop = unplugged ? -ENODEV : -EOPNOTSUPP;
    int want_inv = unplugged ? -ENODEV : -EINVAL;

    /* 0x01 GEM_IMPORT_NVKMS_MEMORY: -EOPNOTSUPP even when mem_size == 0. */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_gem_import_nvkms_memory_params p = { .mem_size = 0 };
        assert(nv_rs_ioctl_gem_import_nvkms_memory(&mock_dev, &p, &mock_file) == want_eop);
        check_balanced();
    }

    /* 0x09 GEM_EXPORT_NVKMS_MEMORY: -EOPNOTSUPP before handle lookup (unknown and non-NVKMS). */
    for (int have_gem = 0; have_gem <= 1; have_gem++) {
        reset_state(m, kms, unplugged);
        st.return_gem = have_gem != 0;
        struct drm_nvidia_gem_export_nvkms_memory_params p = { .handle = 1U };
        assert(nv_rs_ioctl_gem_export_nvkms_memory(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.gem_lookups == 0);
        check_balanced();
    }

    /* 0x0d GEM_EXPORT_DMABUF_MEMORY: Stock returns -EINVAL before __pad and before lookup
     * (and -ENODEV when unplugged even with __pad != 0). */
    for (u32 pad = 0; pad <= 1; pad++) {
        reset_state(m, kms, unplugged);
        struct drm_nvidia_gem_export_dmabuf_memory_params p = { .handle = 99U, .__pad = pad };
        assert(nv_rs_ioctl_gem_export_dmabuf_memory(&mock_dev, &p, &mock_file) == want_inv);
        assert(st.gem_lookups == 0 && st.validate_calls == 0);
        check_balanced();
    }

    /* 0x0e GEM_IDENTIFY_OBJECT: -EOPNOTSUPP before lookup, even for valid USERMEMORY handle. */
    for (int have_gem = 0; have_gem <= 1; have_gem++) {
        reset_state(m, kms, unplugged);
        st.return_gem = have_gem != 0;
        struct drm_nvidia_gem_identify_object_params p = { .handle = 1U, .object_type = 0x55U };
        assert(nv_rs_ioctl_gem_identify_object(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.gem_lookups == 0 && p.object_type == 0x55U);
        check_balanced();
    }

    /* 0x06 GEM_PRIME_FENCE_ATTACH: -EOPNOTSUPP before lookup. */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_gem_prime_fence_attach_params p = { .handle = 1U, .fence_context_handle = 2U };
        assert(nv_rs_ioctl_gem_prime_fence_attach(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.gem_lookups == 0);
        check_balanced();
    }

    /* 0x15 SEMSURF_FENCE_CREATE: -EOPNOTSUPP before lookup. */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_semsurf_fence_create_params p = { .fence_context_handle = 2U, .fd = -1 };
        assert(nv_rs_ioctl_semsurf_fence_create(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.gem_lookups == 0 && p.fd == -1);
        check_balanced();
    }

    /* 0x17 SEMSURF_FENCE_ATTACH: -EOPNOTSUPP before lookup. */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_semsurf_fence_attach_params p = { .handle = 1U, .fence_context_handle = 2U };
        assert(nv_rs_ioctl_semsurf_fence_attach(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.gem_lookups == 0);
        check_balanced();
    }

    /* Sister modeset-gated ioctls all share nv_rs_drm_modeset_ready(). */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_gem_alloc_nvkms_memory_params p = { .memory_size = 4096U };
        assert(nv_rs_ioctl_gem_alloc_nvkms_memory(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.validate_calls == 0);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_prime_fence_context_create_params p = { .size = 4096U };
        assert(nv_rs_ioctl_prime_fence_ctx_create(&mock_dev, &p, &mock_file) == want_eop);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_semsurf_fence_ctx_create_params p = { 0 };
        assert(nv_rs_ioctl_semsurf_fence_ctx_create(&mock_dev, &p, &mock_file) == want_eop);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_get_crtc_crc32_params p = { .crtc_id = 1U };
        assert(nv_rs_ioctl_get_crtc_crc32(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.crtc_lookups == 0);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_get_crtc_crc32_v2_params p = { .crtc_id = 1U };
        assert(nv_rs_ioctl_get_crtc_crc32_v2(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.crtc_lookups == 0);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_get_dpy_id_for_connector_id_params p = { .connectorId = 77U };
        assert(nv_rs_ioctl_get_dpy_for_conn(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.conn_lookups == 0);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_get_connector_id_for_dpy_id_params p = { .dpyId = 0x100U };
        assert(nv_rs_ioctl_get_conn_for_dpy(&mock_dev, &p, &mock_file) == want_eop);
        assert(st.conn_lookups == 0);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_grant_permissions_params p = { .fd = 3, .dpyId = 0x100U, .type = 1U };
        assert(nv_rs_ioctl_grant_permissions(&mock_dev, &p, &mock_file) == want_eop);
        check_balanced();
    }
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_revoke_permissions_params p = { .dpyId = 0x100U, .type = 1U };
        assert(nv_rs_ioctl_revoke_permissions(&mock_dev, &p, &mock_file) == want_eop);
        check_balanced();
    }

    /* Capability query ioctls return -EINVAL when !modeset / !kms_dev (-ENODEV when unplugged). */
    reset_state(m, kms, unplugged);
    assert(nv_rs_ioctl_dmabuf_supported(&mock_dev, NULL, &mock_file) == want_inv);
    check_balanced();
    reset_state(m, kms, unplugged);
    assert(nv_rs_ioctl_fence_supported(&mock_dev, NULL, &mock_file) == want_inv);
    check_balanced();

    /* GET_DEV_INFO succeeds when modeset=0 with capability fields zeroed. */
    reset_state(m, kms, unplugged);
    {
        struct drm_nvidia_get_dev_info_params p;
        memset(&p, 0xff, sizeof(p));
        int rc = nv_rs_ioctl_get_dev_info(&mock_dev, &p, &mock_file);
        if (unplugged) {
            assert(rc == -ENODEV);
        } else {
            assert(rc == 0);
            assert(p.gpu_id == 0x100U && p.primary_index == 3U);
            assert(p.supports_alloc == 0 && p.supports_sync_fd == 0 && p.supports_semsurf == 0);
            assert(p.generic_page_kind == 0 && p.page_kind_generation == 0 && p.sector_layout == 0);
        }
        check_balanced();
    }
}

int main(void)
{
    /* All three disabled/unplugged matrices. */
    check_all_gated_when_disabled(false, &mock_kms, false);
    check_all_gated_when_disabled(false, NULL, false);
    check_all_gated_when_disabled(true, NULL, false);
    check_all_gated_when_disabled(true, &mock_kms, true);

    /* Non-modeset ioctls continue working with modeset=0 (0x02, 0x08, 0x0a, 0x18). */
    reset_state(false, NULL, false);
    {
        struct drm_nvidia_gem_import_userspace_memory_params uimp = { .address = 0x1000ULL, .size = 4096ULL };
        struct drm_nvidia_get_client_capability_params cap = { .capability = DRM_CLIENT_CAP_STEREO_3D };
        struct drm_nvidia_get_drm_file_unique_id_params uid = { 0 };
        struct drm_nvidia_gem_map_offset_params map = { .handle = 1U };

        /* 0x02 reaches validation without a modeset gate when modeset=0. */
        assert(nv_rs_ioctl_gem_import_userspace_memory(&mock_dev, &uimp, &mock_file) == -ERANGE);
        assert(st.validate_calls == 1);

        st.return_gem = true;
        assert(nv_rs_ioctl_get_client_capability(&mock_dev, &cap, &mock_file) == 0 && cap.value == 1U);
        assert(nv_rs_ioctl_get_drm_file_unique_id(&mock_dev, &uid, &mock_file) == 0 && uid.id == 0x55ULL);
        assert(nv_rs_ioctl_gem_map_offset(&mock_dev, &map, &mock_file) == 0 && map.offset == 0x1234000ULL);
        check_balanced();
    }
    reset_state(false, NULL, true);
    {
        struct drm_nvidia_gem_import_userspace_memory_params uimp = { .address = 0x1000ULL, .size = 4096ULL };
        assert(nv_rs_ioctl_gem_import_userspace_memory(&mock_dev, &uimp, &mock_file) == -ENODEV);
        assert(st.validate_calls == 0);
        check_balanced();
    }

    /* When modeset=1 and kms_dev != NULL, gates pass through to normal validation/lookup
     * for every changed handler (enabled invalid-handle and bad-pad controls). */
    reset_state(true, &mock_kms, false);
    {
        struct drm_nvidia_gem_import_nvkms_memory_params imp = { .mem_size = 0 };
        struct drm_nvidia_gem_export_nvkms_memory_params exp_nv = { .handle = 1U };
        struct drm_nvidia_gem_export_dmabuf_memory_params exp_db_pad = { .handle = 1U, .__pad = 1U };
        struct drm_nvidia_gem_export_dmabuf_memory_params exp_db = { .handle = 1U, .__pad = 0U };
        struct drm_nvidia_gem_identify_object_params ident = { .handle = 1U };
        struct drm_nvidia_gem_prime_fence_attach_params prime_att = { .handle = 1U, .fence_context_handle = 2U };
        struct drm_nvidia_semsurf_fence_create_params ss_create = { .fence_context_handle = 2U, .fd = -1 };
        struct drm_nvidia_semsurf_fence_attach_params ss_att = { .handle = 1U, .fence_context_handle = 2U };
        struct drm_nvidia_get_dev_info_params info = { 0 };

        assert(nv_rs_ioctl_dmabuf_supported(&mock_dev, NULL, &mock_file) == 0);
        assert(nv_rs_ioctl_fence_supported(&mock_dev, NULL, &mock_file) == 0);
        assert(nv_rs_ioctl_get_dev_info(&mock_dev, &info, &mock_file) == 0);
        assert(info.supports_alloc == 1 && info.supports_sync_fd == 1 && info.supports_semsurf == 1);
        assert(info.generic_page_kind == 6U && info.page_kind_generation == 2U && info.sector_layout == 1U);

        /* 0x01: gate passes through to mem_size == 0 check. */
        assert(nv_rs_ioctl_gem_import_nvkms_memory(&mock_dev, &imp, &mock_file) == -EINVAL);

        /* 0x09, 0x0d, 0x0e, 0x06, 0x15, 0x17: enabled controls with missing handle and bad pad. */
        st.return_gem = false;
        st.gem_lookups = 0;
        assert(nv_rs_ioctl_gem_export_nvkms_memory(&mock_dev, &exp_nv, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.gem_lookups = 0;
        assert(nv_rs_ioctl_gem_export_dmabuf_memory(&mock_dev, &exp_db_pad, &mock_file) == -EINVAL);
        assert(st.gem_lookups == 0);
        assert(nv_rs_ioctl_gem_export_dmabuf_memory(&mock_dev, &exp_db, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.gem_lookups = 0;
        assert(nv_rs_ioctl_gem_identify_object(&mock_dev, &ident, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.gem_lookups = 0;
        assert(nv_rs_ioctl_gem_prime_fence_attach(&mock_dev, &prime_att, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.gem_lookups = 0;
        assert(nv_rs_ioctl_semsurf_fence_create(&mock_dev, &ss_create, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.gem_lookups = 0;
        assert(nv_rs_ioctl_semsurf_fence_attach(&mock_dev, &ss_att, &mock_file) == -ENOENT);
        assert(st.gem_lookups == 1);

        st.return_gem = true;
        st.gem_lookups = 0;
        assert(nv_rs_ioctl_gem_identify_object(&mock_dev, &ident, &mock_file) == 0);
        assert(st.gem_lookups == 1 && ident.object_type == NV_GEM_OBJECT_USERMEMORY);

        st.return_conn = true;
        struct drm_nvidia_get_dpy_id_for_connector_id_params dpy = { .connectorId = 77U };
        struct drm_nvidia_get_connector_id_for_dpy_id_params conn = { .dpyId = 0x100U };
        assert(nv_rs_ioctl_get_dpy_for_conn(&mock_dev, &dpy, &mock_file) == 0 && dpy.dpyId == 0x100U);
        assert(nv_rs_ioctl_get_conn_for_dpy(&mock_dev, &conn, &mock_file) == 0 && conn.connectorId == 77U);
        check_balanced();
    }

    return 0;
}
"""


class DrmModesetGateIoctlsTest(unittest.TestCase):
    def test_modeset_zero_ioctl_gates_match_stock_580(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        driver = "\n".join(extract_function(source, name) for name in FUNCTIONS)
        layouts = extract_defines(SURFACE_VALID_H.read_text(encoding="utf-8"), ("#define NV_RS_SURFACE_LAYOUT_",))
        layouts += "\n" + extract_defines(KMS_ABI_H.read_text(encoding="utf-8"), ("#define NV_RS_KMS_ALLOC_",))
        uapi = extract_rs_drm_uapi_section(source)
        code = STUBS + layouts + "\n" + uapi + HARNESS.replace("@DRIVER@", driver)
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "drm_modeset_gate_ioctls"
            Path(tmp, "test.c").write_text(code, encoding="utf-8")
            build = [*cc_cmd(), "-UNDEBUG", "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter"]
            subprocess.run([*build, str(Path(tmp, "test.c")), "-o", str(binary)], check=True, timeout=60)
            run_probe(binary, "drm_modeset_gate_ioctls", timeout=60)

    def test_dmabuf_export_checks_modeset_before_pad_and_lookup(self) -> None:
        source = DRM_SOURCE.read_text(encoding="utf-8")
        fn = extract_function(source, "static int nv_rs_ioctl_gem_export_dmabuf_memory(")
        gate_pos = fn.find("nv_rs_drm_enter_modeset_err(dev, &idx, -EINVAL)")
        pad_pos = fn.find("p->__pad != 0")
        lookup_pos = fn.find("drm_gem_object_lookup(")
        self.assertGreater(gate_pos, 0)
        self.assertGreater(pad_pos, gate_pos)
        self.assertGreater(lookup_pos, pad_pos)


if __name__ == "__main__":
    unittest.main()
