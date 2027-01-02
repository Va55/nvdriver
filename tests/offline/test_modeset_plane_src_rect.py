"""Compiled-C regression tests for primary-plane source crop and DRM FB validation (#1742, #2492).

Verifies:
1. nvdisp_win_resolve_src_rect() resolves cropped sub-rectangles, falls back on
   zeroed src_w/src_h, and rejects out-of-bounds or oversized rects.
2. nv_rs_fb_create() enforces stock 580.178.04 scannable-FB registration checks:
   1 KiB offset alignment, 32x32 pitch=128->256 cursor normalization, imported
   implicit BL metadata (log2GobsPerBlockY + pitchInBlocks), explicit-BL 64B
   pitch alignment, multi-plane implicit consistency, and full pitched extent
   (height * effective_pitch <= size), while preserving the non-scanout import
   exception and GEM reference unwind.
3. nv_rs_plane_atomic_check() enforces 256B linear pitch alignment (max 0x7ff00)
   vs 64B BL pitch alignment (max 0x7ffc0), class-specific max dimensions
   (0x7fff on Volta C37E, 0xffff on EVO2 and Turing+ C57E..CC7E), strict
   modifier decoding, hardware cursor zero-offset restriction (SD-4866c), and
   fractional/out-of-range 16.16 source crop rejection.
4. kms_hw_commit_head() pushes NVDISP_WIN_SET_POINT_IN0, NVDISP_WIN_SET_CROPPED_SIZE_IN,
   and NVDISP_WIN_SET_SIZE_OUT with crop_xy / crop_wh rather than full fb_width/fb_height.
"""

import sys
import unittest
from pathlib import Path

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _modeset_source import (
    REPO_ROOT,
    compile_and_run_c,
    extract_function,
)

MODESET_SOURCE = REPO_ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_SOURCE = REPO_ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"

# Host-C fixture declarations below mirror only the minimal kernel DRM/KMS types
# referenced by the extracted driver callbacks; cannot include kernel headers on host (AGENTS.md §4).
HARNESS_PREFIX = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;

#define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
#define DRM_MODE_FB_MODIFIERS 2
#define DRM_FORMAT_MOD_NV_BL 0x0300000000606014ULL
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))
#define ERR_PTR(error) ((void *)(intptr_t)(error))
#define IS_ERR(ptr) ((uintptr_t)(ptr) >= (uintptr_t)-4095)
#define PTR_ERR(ptr) ((long)(intptr_t)(ptr))
#define check_mul_overflow __builtin_mul_overflow
#define check_add_overflow __builtin_add_overflow
#define GFP_KERNEL 0
#define kzalloc(size, flags) ((void)(flags), calloc(1, size))
#define kfree free

struct nv_rs_kms_head_commit {
    u32 fb_width;
    u32 fb_height;
    u32 src_x;
    u32 src_y;
    u32 src_w;
    u32 src_h;
};

enum drm_plane_type {
    DRM_PLANE_TYPE_OVERLAY = 0,
    DRM_PLANE_TYPE_PRIMARY = 1,
    DRM_PLANE_TYPE_CURSOR = 2,
};

#define DRM_PLANE_NO_SCALING (1 << 16)

struct drm_format_info { unsigned int num_planes, hsub, vsub, cpp; };
struct drm_mode_fb_cmd2 {
    u32 width, height, flags, handles[4], pitches[4], offsets[4];
    u64 modifier[4];
};
struct drm_gem_object { u64 size; int refs; };
struct drm_framebuffer {
    u32 width, height;
    u32 pitches[4];
    u32 offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
    struct drm_gem_object *obj[4];
    struct { u32 id; } base;
};
struct scatterlist { u64 len; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
enum nv_rs_gem_kind { NV_RS_GEM_NVKMS = 0, NV_RS_GEM_DMABUF = 1, NV_RS_GEM_USERMEMORY = 2 };
struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_memory {
    u8 block_linear;
    u8 has_surface_params;
    u32 surface_layout;
    u32 log2_gobs_per_block_y;
    u32 pitch_in_blocks;
    u8 no_scanout;
    u32 rm_ctxdma_handle;
};
#include "nv_rs_surface_valid.h"
#define DRM_FORMAT_MOD_INVALID NV_RS_DRM_MOD_INVALID
#define READ_ONCE(x) (x)
#define smp_load_acquire(p) (*(p))
struct nv_rs_gem_object {
    struct drm_gem_object base;
    enum nv_rs_gem_kind kind;
    struct nv_rs_kms_memory *kms_mem;
    struct sg_table *import_sgt;
};
struct nv_rs_drm_fb {
    struct drm_framebuffer base;
    struct nv_rs_gem_object *nv_gem;
    bool has_modifier;
    bool has_unscannable_import;
};
struct nv_rs_drm_device {
    struct nv_rs_kms_device *kms_dev;
    u64 modifiers[8];
    struct {
        uint8_t display_present;
        u32 window_channel_class;
        u8 generic_page_kind;
        u8 page_kind_generation;
        u8 sector_layout;
    } caps;
};
struct drm_device { struct nv_rs_drm_device nv; };
struct drm_file { struct nv_rs_gem_object *objects[2]; };
static inline struct nv_rs_drm_fb *to_nv_fb(struct drm_framebuffer *fb) {
    return (struct nv_rs_drm_fb *)fb;
}
static inline struct nv_rs_gem_object *to_nv_gem(struct drm_gem_object *obj) {
    return (struct nv_rs_gem_object *)obj;
}
struct drm_crtc { int id; };
struct drm_crtc_state { int dummy; };
struct drm_plane { enum drm_plane_type type; struct drm_device *dev; struct { u32 id; } base; };
#define pr_warn_ratelimited(...) ((void)0)
#define to_nv_drm_dev(dev) (&(dev)->nv)
#define sg_dma_len(sg) ((sg)->len)
static u64 drm_format_info_min_pitch(const struct drm_format_info *fmt,
                                     unsigned int plane, unsigned int width) {
    (void)plane;
    return (u64)(fmt && fmt->cpp ? fmt->cpp : 4U) * (u64)width;
}
static struct {
    int (*prepare_scanout)(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem);
} nv_kms = { .prepare_scanout = NULL };
static const int nv_rs_fb_funcs = 0;
static struct nv_rs_kms_device live_kms_dev = { 1 };
#include "drm_kms_srcu_test.h"
static void drm_helper_mode_fill_fb_struct(struct drm_device *dev,
                                           struct drm_framebuffer *fb,
                                           const struct drm_format_info *info,
                                           const struct drm_mode_fb_cmd2 *cmd) {
    (void)dev;
    fb->width = cmd->width;
    fb->height = cmd->height;
    fb->format = info;
    fb->modifier = (cmd->flags & DRM_MODE_FB_MODIFIERS) ? cmd->modifier[0] : 0ULL;
    memcpy(fb->pitches, cmd->pitches, sizeof(fb->pitches));
    memcpy(fb->offsets, cmd->offsets, sizeof(fb->offsets));
}
static int drm_framebuffer_init(struct drm_device *dev,
                                struct drm_framebuffer *fb,
                                const void *funcs) {
    (void)dev; (void)fb; (void)funcs;
    return 0;
}
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file, u32 id) {
    if (!id || id > ARRAY_SIZE(file->objects) || !file->objects[id - 1])
        return NULL;
    struct drm_gem_object *obj = &file->objects[id - 1]->base;
    obj->refs++;
    return obj;
}
static void drm_gem_object_put(struct drm_gem_object *obj) {
    assert(obj->refs > 0);
    obj->refs--;
}
struct drm_plane_state {
    struct drm_crtc *crtc;
    struct drm_framebuffer *fb;
    u32 src_x, src_y, src_w, src_h;
    s32 crtc_x, crtc_y;
    u32 crtc_w, crtc_h;
};
typedef struct drm_atomic_state {
    struct drm_plane_state *ps;
    struct drm_crtc_state *cs;
} nv_rs_drm_atomic_state_t;

static struct drm_plane_state *drm_atomic_get_new_plane_state(
    nv_rs_drm_atomic_state_t *s, struct drm_plane *p) {
    (void)p;
    return s->ps;
}
static struct drm_crtc_state *drm_atomic_get_new_crtc_state(
    nv_rs_drm_atomic_state_t *s, struct drm_crtc *c) {
    (void)c;
    return s->cs;
}
static int drm_atomic_helper_check_plane_state(struct drm_plane_state *ps,
                                               const struct drm_crtc_state *cs,
                                               int min_scale, int max_scale,
                                               bool can_position,
                                               bool can_update_disabled) {
    (void)ps; (void)cs; (void)min_scale; (void)max_scale;
    (void)can_position; (void)can_update_disabled;
    return 0;
}
"""

HARNESS_MAIN = r"""
static struct drm_device make_turing_plus_dev(u32 win_cls) {
    struct drm_device dev;
    memset(&dev, 0, sizeof(dev));
    dev.nv.kms_dev = &live_kms_dev;
    dev.nv.modifiers[0] = 0ULL;
    dev.nv.modifiers[1] = DRM_FORMAT_MOD_NV_BL;
    dev.nv.modifiers[2] = DRM_FORMAT_MOD_INVALID;
    dev.nv.caps.display_present = 1U;
    dev.nv.caps.window_channel_class = win_cls;
    dev.nv.caps.generic_page_kind = 0x06U;
    dev.nv.caps.page_kind_generation = 2U;
    dev.nv.caps.sector_layout = 1U;
    return dev;
}

static void check_fb_create_ext_class(u32 win_cls, u32 width, u32 height,
                                      u32 pitch, u32 offset, u64 obj_size,
                                      u32 flags, u64 mod,
                                      const struct nv_rs_kms_memory *kmem_in,
                                      int expect_fb_err, int expect_primary_err,
                                      int expect_cursor_err) {
    struct drm_device dev = make_turing_plus_dev(win_cls);
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1, .cpp = 4 };
    struct nv_rs_kms_memory kmem = *kmem_in;
    struct nv_rs_gem_object gem = {
        .base = { .size = obj_size },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &kmem,
    };
    struct drm_file file = { .objects = { &gem, NULL } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width,
        .height = height,
        .flags = flags,
        .handles = { 1 },
        .pitches = { pitch },
        .offsets = { offset },
        .modifier = { mod },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (expect_fb_err != 0) {
        assert(IS_ERR(fb) && PTR_ERR(fb) == expect_fb_err);
        assert(gem.base.refs == 0);
        return;
    }
    assert(!IS_ERR(fb));
    struct drm_crtc crtc = { 0 };
    struct drm_crtc_state cs = { 0 };
    struct drm_plane primary = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    struct drm_plane cursor = { .type = DRM_PLANE_TYPE_CURSOR, .dev = &dev };
    struct drm_plane_state ps = {
        .crtc = &crtc, .fb = fb,
        .src_x = 0U, .src_y = 0U,
        .src_w = width << 16, .src_h = height << 16,
        .crtc_w = width, .crtc_h = height,
    };
    nv_rs_drm_atomic_state_t st = { .ps = &ps, .cs = &cs };
    assert(nv_rs_plane_atomic_check(&primary, &st) == expect_primary_err);
    assert(nv_rs_plane_atomic_check(&cursor, &st) == expect_cursor_err);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(gem.base.refs == 0);
}

static void check_fb_create_ext(u32 width, u32 height, u32 pitch, u32 offset,
                                u64 obj_size, u32 flags, u64 mod,
                                const struct nv_rs_kms_memory *kmem_in,
                                int expect_fb_err, int expect_primary_err,
                                int expect_cursor_err) {
    check_fb_create_ext_class(0xc97eU, width, height, pitch, offset, obj_size,
                              flags, mod, kmem_in, expect_fb_err,
                              expect_primary_err, expect_cursor_err);
}

static void check_fb_create_case(u32 width, u32 height, u32 pitch, u32 flags,
                                 u64 mod, u8 block_linear, int expect_fb_err,
                                 int expect_primary_err, int expect_cursor_err) {
    struct nv_rs_kms_memory kmem = { .block_linear = block_linear };
    check_fb_create_ext(width, height, pitch, 0U, 64ULL * 1024ULL * 1024ULL,
                        flags, mod, &kmem, expect_fb_err,
                        expect_primary_err, expect_cursor_err);
}

static void check_two_plane_bl_pitch_fail(u32 pitch0, u32 pitch1) {
    struct drm_device dev = make_turing_plus_dev(0xc97eU);
    struct drm_format_info format = { .num_planes = 2, .hsub = 2, .vsub = 2, .cpp = 4 };
    struct nv_rs_kms_memory kmem = { .block_linear = 1U };
    struct nv_rs_gem_object gem0 = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &kmem,
    };
    struct nv_rs_gem_object gem1 = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &kmem,
    };
    struct drm_file file = { .objects = { &gem0, &gem1 } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = 16U,
        .height = 16U,
        .flags = DRM_MODE_FB_MODIFIERS,
        .handles = { 1U, 2U },
        .pitches = { pitch0, pitch1 },
        .modifier = { DRM_FORMAT_MOD_NV_BL, DRM_FORMAT_MOD_NV_BL },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(IS_ERR(fb) && PTR_ERR(fb) == -EINVAL);
    assert(gem0.base.refs == 0 && gem1.base.refs == 0);
}

static void check_two_plane_implicit_mismatch_fail(
    const struct nv_rs_kms_memory *m0_in, const struct nv_rs_kms_memory *m1_in) {
    struct drm_device dev = make_turing_plus_dev(0xc97eU);
    struct drm_format_info format = { .num_planes = 2, .hsub = 2, .vsub = 2, .cpp = 4 };
    struct nv_rs_kms_memory m0 = *m0_in;
    struct nv_rs_kms_memory m1 = *m1_in;
    struct nv_rs_gem_object gem0 = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &m0,
    };
    struct nv_rs_gem_object gem1 = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &m1,
    };
    struct drm_file file = { .objects = { &gem0, &gem1 } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = 64U,
        .height = 64U,
        .flags = 0U,
        .handles = { 1U, 2U },
        .pitches = { 256U, 256U },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(IS_ERR(fb) && PTR_ERR(fb) == -EINVAL);
    assert(gem0.base.refs == 0 && gem1.base.refs == 0);
}

static void check_unscannable_import_fb(u32 width, u32 height, u32 pitch,
                                        u32 offset, u32 flags, u64 mod) {
    struct drm_device dev = make_turing_plus_dev(0xc97eU);
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1, .cpp = 4 };
    struct scatterlist sgl[2] = { { .len = 4096ULL }, { .len = 64ULL * 1024ULL * 1024ULL } };
    struct sg_table sgt = { .nents = 2U, .sgl = sgl };
    struct nv_rs_gem_object gem = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_DMABUF,
        .import_sgt = &sgt,
    };
    struct drm_file file = { .objects = { &gem, NULL } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width,
        .height = height,
        .flags = flags,
        .handles = { 1U },
        .pitches = { pitch },
        .offsets = { offset },
        .modifier = { mod },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    assert(!IS_ERR(fb));
    assert(to_nv_fb(fb)->has_unscannable_import == true);
    struct drm_crtc crtc = { 0 };
    struct drm_crtc_state cs = { 0 };
    struct drm_plane primary = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    struct drm_plane_state ps = {
        .crtc = &crtc, .fb = fb,
        .src_x = 0U, .src_y = 0U,
        .src_w = width << 16, .src_h = height << 16,
        .crtc_w = width, .crtc_h = height,
    };
    nv_rs_drm_atomic_state_t st = { .ps = &ps, .cs = &cs };
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(gem.base.refs == 0);
}

int main(void) {
    u32 point_in = 0, crop_wh = 0;

    /* 1. Dual-monitor shared 3840x1080 FB: right half (1920, 0, 1920, 1080). */
    struct nv_rs_kms_head_commit c = {
        .fb_width = 3840, .fb_height = 1080,
        .src_x = 1920, .src_y = 0, .src_w = 1920, .src_h = 1080,
    };
    assert(nvdisp_win_resolve_src_rect(&c, &point_in, &crop_wh) == 0);
    assert(point_in == ((0U << 16) | 1920U));
    assert(crop_wh == ((1080U << 16) | 1920U));

    /* 2. Non-zero Y crop (e.g. vertical dual-monitor). */
    c = (struct nv_rs_kms_head_commit){
        .fb_width = 1920, .fb_height = 2160,
        .src_x = 0, .src_y = 1080, .src_w = 1920, .src_h = 1080,
    };
    assert(nvdisp_win_resolve_src_rect(&c, &point_in, &crop_wh) == 0);
    assert(point_in == ((1080U << 16) | 0U));
    assert(crop_wh == ((1080U << 16) | 1920U));

    /* 3. Zeroed src_w/src_h falls back to full framebuffer. */
    c = (struct nv_rs_kms_head_commit){ .fb_width = 2560, .fb_height = 1440 };
    assert(nvdisp_win_resolve_src_rect(&c, &point_in, &crop_wh) == 0);
    assert(point_in == 0U);
    assert(crop_wh == ((1440U << 16) | 2560U));

    /* 4. Out-of-bounds crop is rejected with -EINVAL. */
    c = (struct nv_rs_kms_head_commit){
        .fb_width = 3840, .fb_height = 1080,
        .src_x = 1921, .src_y = 0, .src_w = 1920, .src_h = 1080,
    };
    assert(nvdisp_win_resolve_src_rect(&c, &point_in, &crop_wh) == -EINVAL);

    c = (struct nv_rs_kms_head_commit){
        .fb_width = 1920, .fb_height = 1080,
        .src_x = 0, .src_y = 1, .src_w = 1920, .src_h = 1080,
    };
    assert(nvdisp_win_resolve_src_rect(&c, &point_in, &crop_wh) == -EINVAL);

    /* 5. nv_rs_plane_atomic_check: integer cropped primary plane passes. */
    struct drm_crtc crtc = { 0 };
    struct drm_crtc_state cs = { 0 };
    struct drm_format_info fmt4 = { .num_planes = 1, .hsub = 1, .vsub = 1, .cpp = 4 };
    struct drm_format_info fmt2 = { .num_planes = 1, .hsub = 1, .vsub = 1, .cpp = 2 };
    struct nv_rs_kms_memory direct_kmem = { 0 };
    struct nv_rs_gem_object direct_gem = {
        .base = { .size = 16ULL * 1024ULL * 1024ULL * 1024ULL },
        .kind = NV_RS_GEM_NVKMS,
        .kms_mem = &direct_kmem,
    };
    struct nv_rs_drm_fb fb = {
        .base = {
            .width = 3840U, .height = 1080U,
            .pitches = { 3840U * 4U },
            .format = &fmt4,
        },
        .nv_gem = &direct_gem,
        .has_modifier = true,
        .has_unscannable_import = false,
    };
    struct drm_device dev = make_turing_plus_dev(0xc67eU);
    struct drm_plane primary = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    struct drm_plane_state ps = {
        .crtc = &crtc, .fb = &fb.base,
        .src_x = 1920U << 16, .src_y = 0U,
        .src_w = 1920U << 16, .src_h = 1080U << 16,
        .crtc_w = 1920U, .crtc_h = 1080U,
    };
    nv_rs_drm_atomic_state_t st = { .ps = &ps, .cs = &cs };
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);

    /* Memory that display cannot reach is refused, but not once its ContextDma is published. */
    struct nv_rs_kms_memory mem = { .no_scanout = 1 };
    struct nv_rs_gem_object gem = { .base = direct_gem.base, .kind = NV_RS_GEM_NVKMS, .kms_mem = &mem };
    fb.nv_gem = &gem;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    mem.rm_ctxdma_handle = 1;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);

    /* Fractional src_x is rejected. */
    ps.src_x = (1920U << 16) | 0x8000U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    /* Width > 0x7fff is rejected. */
    ps.src_x = 0;
    ps.src_w = 0x8000U << 16;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    /* 6. Pitch alignment & distinct maxima: 256B linear (max 0x7ff00) vs 64B BL (max 0x7ffc0). */
    /* Exact 64U pitch boundary on explicit BL and 63U rejection at fb_create. */
    check_fb_create_case(16U, 4U, 64U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(8U, 4U, 63U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, -EINVAL, 0, 0);

    /* Explicit BL max is 0x7ffc0 (8191 * 64); 0x80000 fails primary atomic check.
     * Hardware cursor rejects block-linear surfaces regardless of pitch (nvkms-evo3.c:6511). */
    check_fb_create_case(64U, 64U, 0x7ffc0U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(64U, 64U, 0x80000U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, -EINVAL, -EINVAL);
    /* Linear primary max is 0x7ff00 (256B-aligned <= 0x7ffc0); 0x7ffc0 and 0x80040
     * are not 256B-aligned so both primary and cursor reject them. Linear 0x80000
     * exceeds the primary layer byte cap but satisfies cursor storage pitch
     * ((0x80000 >> 8) = 0x800 <= 0x1fff, nvkms-evo1.c:455-474). */
    check_fb_create_case(64U, 64U, 0x7ff00U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, 0, 0);
    check_fb_create_case(64U, 64U, 0x7ffc0U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, -EINVAL);
    check_fb_create_case(64U, 64U, 0x80000U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, 0);
    check_fb_create_case(64U, 64U, 0x80040U, 0U, 0ULL, 0U, 0, -EINVAL, -EINVAL);

    /* Same non-256B multiple (15424 = 3840*4 + 64, mod 256 == 64):
     * REJECTED on pitch-linear primary, ACCEPTED on explicit BL primary. */
    check_fb_create_case(3840U, 2160U, 15424U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, -EINVAL);
    check_fb_create_case(3840U, 2160U, 15424U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    /* 256B-aligned linear pitches (15360, 15616) pass primary; +32B (15392) fails. */
    check_fb_create_case(3840U, 2160U, 15360U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, 0, -EINVAL);
    check_fb_create_case(3840U, 2160U, 15616U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, 0, -EINVAL);
    check_fb_create_case(3840U, 2160U, 15392U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, -EINVAL);

    /* 3440x1440 explicit BL pitch=13760 (215*64, non-256B) accepted; 13792 (+32B) rejected. */
    check_fb_create_case(3440U, 1440U, 13760U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(3440U, 1440U, 13792U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, -EINVAL, 0, 0);
    /* Same 13760 pitch on linear fails primary atomic check (mod 256 == 192). */
    check_fb_create_case(3440U, 1440U, 13760U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, -EINVAL);

    /* 2-plane explicit-BL fb_create failure: aligned plane 0 + misaligned plane 1
     * rejects with -EINVAL and drops both plane 0 and plane 1 GEM refs. */
    check_two_plane_bl_pitch_fail(256U, 288U);
    check_two_plane_bl_pitch_fail(256U, 32U);

    /* 2-plane implicit layout / log2GobsPerBlockY mismatch rejects and drops refs. */
    {
        struct nv_rs_kms_memory bl_h4 = {
            .block_linear = 1U, .has_surface_params = 1U,
            .surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR,
            .log2_gobs_per_block_y = 4U, .pitch_in_blocks = 4U,
        };
        struct nv_rs_kms_memory bl_h2 = {
            .block_linear = 1U, .has_surface_params = 1U,
            .surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR,
            .log2_gobs_per_block_y = 2U, .pitch_in_blocks = 4U,
        };
        struct nv_rs_kms_memory pitch_m = {
            .block_linear = 0U, .has_surface_params = 1U,
            .surface_layout = NV_RS_SURFACE_LAYOUT_PITCH,
        };
        check_two_plane_implicit_mismatch_fail(&bl_h4, &pitch_m);
        check_two_plane_implicit_mismatch_fail(&bl_h4, &bl_h2);
    }

    /* Locally allocated implicit BL (has_surface_params=0, block_linear=1, SD-4866b):
     * fb_create accepts caller pitch; primary atomic check enforces 64B alignment. */
    check_fb_create_case(3440U, 1440U, 13760U, 0U, 0ULL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(3440U, 1440U, 13792U, 0U, 0ULL, 1U, 0, -EINVAL, -EINVAL);

    /* Imported implicit BL (NvKmsKapiPrivSurfaceParams): overrides DRM pitch with
     * pitch_in_blocks * 64 (121 * 64 = 7744 != DRM pitch 7680). */
    {
        struct nv_rs_kms_memory imp_bl = {
            .block_linear = 1U,
            .has_surface_params = 1U,
            .surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR,
            .log2_gobs_per_block_y = 2U,
            .pitch_in_blocks = 121U, /* 7744 B (non-256B, valid BL) */
        };
        /* Full extent of imported pitch (1080 * 7744 = 8363520) passes; 1080 * 7680 fails fb_create! */
        check_fb_create_ext(1920U, 1080U, 7680U, 0U, 1080ULL * 7744ULL,
                            0U, 0ULL, &imp_bl, 0, 0, -EINVAL);
        check_fb_create_ext(1920U, 1080U, 7680U, 0U, 1080ULL * 7680ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);
        /* Imported pitch_in_blocks too narrow (< width * 4) fails fb_create. */
        imp_bl.pitch_in_blocks = 119U;
        check_fb_create_ext(1920U, 1080U, 7680U, 0U, 16ULL * 1024ULL * 1024ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);
        /* Imported pitch_in_blocks > 0x1fff (0x2000 = 524288 B): fails primary AND cursor (BL). */
        imp_bl.pitch_in_blocks = 0x2000U;
        check_fb_create_ext(64U, 64U, 256U, 0U, 64ULL * 0x80000ULL,
                            0U, 0ULL, &imp_bl, 0, -EINVAL, -EINVAL);
        /* Invalid imported surface_layout or log2_gobs_per_block_y fails fb_create. */
        imp_bl.pitch_in_blocks = 121U;
        imp_bl.log2_gobs_per_block_y = 6U;
        check_fb_create_ext(1920U, 1080U, 7680U, 0U, 16ULL * 1024ULL * 1024ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);
        imp_bl.log2_gobs_per_block_y = 2U;
        imp_bl.surface_layout = 0x100U;
        check_fb_create_ext(1920U, 1080U, 7680U, 0U, 16ULL * 1024ULL * 1024ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);

        /* Reverse-pitch implicit BL (caller_pitch > imported pitch_in_blocks * 64):
         * 1920x1080 XRGB8888, 120 blocks/row (7680 B), DRM caller pitch 7744 B.
         * Exact fit 1080 * 7680 = 8,294,400 B MUST succeed (stock nvkms-kapi.c:2319);
         * 1 byte short (8,294,399 B) MUST fail with GEM refcount dropped to 0. */
        imp_bl.surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR;
        imp_bl.log2_gobs_per_block_y = 2U;
        imp_bl.pitch_in_blocks = 120U; /* 7680 B < DRM pitch 7744 B */
        check_fb_create_ext(1920U, 1080U, 7744U, 0U, 1080ULL * 7680ULL,
                            0U, 0ULL, &imp_bl, 0, 0, -EINVAL);
        check_fb_create_ext(1920U, 1080U, 7744U, 0U, 1080ULL * 7680ULL - 1ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);
        check_fb_create_ext(1920U, 1080U, 7744U, 4096U, 1080ULL * 7680ULL + 4096ULL,
                            0U, 0ULL, &imp_bl, 0, 0, -EINVAL);
        check_fb_create_ext(1920U, 1080U, 7744U, 4096U, 1080ULL * 7680ULL + 4095ULL,
                            0U, 0ULL, &imp_bl, -EINVAL, 0, 0);

        /* Hardware cursor must reject implicit block-linear FBs even when exact-fit
         * registration succeeds (stock nvkms-evo3.c:6511,6705): 64x64 ARGB8888,
         * 16,384 B, offset 0, Y=2, 4 blocks/row (256 B), DRM pitch 320 -> primary
         * PASSES, hardware cursor REJECTS with -EINVAL on C67E and C97E+. */
        imp_bl.surface_layout = NV_RS_SURFACE_LAYOUT_BLOCK_LINEAR;
        imp_bl.log2_gobs_per_block_y = 2U;
        imp_bl.pitch_in_blocks = 4U; /* 4 * 64 = 256 B; 64 * 256 = 16384 B */
        check_fb_create_ext_class(0xc67eU, 64U, 64U, 320U, 0U, 16384ULL,
                                  0U, 0ULL, &imp_bl, 0, 0, -EINVAL);
        check_fb_create_ext_class(0xc97eU, 64U, 64U, 320U, 0U, 16384ULL,
                                  0U, 0ULL, &imp_bl, 0, 0, -EINVAL);
    }

    /* Hardware cursor linear pitch boundaries (stock nvkms-evo1.c:455-474):
     * 256B-aligned linear up to (0x1fff << 8) = 0x1fff00 passes cursor; 0x200000
     * and non-256B linear 320 fail cursor; normalized 32x32 linear pitch 128 passes. */
    {
        struct nv_rs_kms_memory linear_m = { 0 };
        check_fb_create_ext_class(0xc67eU, 64U, 64U, 256U, 0U, 16384ULL,
                                  0U, 0ULL, &linear_m, 0, 0, 0);
        check_fb_create_ext_class(0xc67eU, 64U, 64U, 320U, 0U, 64ULL * 320ULL,
                                  0U, 0ULL, &linear_m, 0, -EINVAL, -EINVAL);
        check_fb_create_ext_class(0xc67eU, 64U, 64U, 0x1fff00U, 0U, 64ULL * 0x1fff00ULL,
                                  DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, 0, -EINVAL, 0);
        check_fb_create_ext_class(0xc67eU, 64U, 64U, 0x200000U, 0U, 64ULL * 0x200000ULL,
                                  DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, 0, -EINVAL, -EINVAL);
    }

    /* Detached KMS device SRCU-lifetime check (poisoned kms_mem must never be read). */
    {
        struct nv_rs_kms_memory *poison_mem = (struct nv_rs_kms_memory *)(uintptr_t)0xdeadbeefULL;
        struct drm_device detached_dev = make_turing_plus_dev(0xc97eU);
        struct drm_format_info fmt = { .num_planes = 1, .hsub = 1, .vsub = 1, .cpp = 4 };
        struct nv_rs_gem_object nvkms = {
            .base = { .size = 16ULL * 1024ULL * 1024ULL },
            .kind = NV_RS_GEM_NVKMS,
            .kms_mem = poison_mem,
        };
        struct scatterlist sg = { .len = 16ULL * 1024ULL * 1024ULL };
        struct sg_table sgt = { .nents = 1U, .sgl = &sg };
        struct nv_rs_gem_object dmabuf = {
            .base = { .size = 16ULL * 1024ULL * 1024ULL },
            .kind = NV_RS_GEM_DMABUF,
            .kms_mem = poison_mem,
            .import_sgt = &sgt,
        };
        struct drm_file file = { .objects = { &nvkms, &dmabuf } };
        struct drm_mode_fb_cmd2 cmd = {
            .width = 1920U, .height = 1080U, .flags = 0U,
            .handles = { 1U }, .pitches = { 7680U },
        };
        struct drm_plane det_primary = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &detached_dev };
        struct drm_plane det_cursor = { .type = DRM_PLANE_TYPE_CURSOR, .dev = &detached_dev };
        struct nv_rs_drm_fb det_implicit_fb = {
            .base = { .width = 1920U, .height = 1080U, .pitches = { 7680U }, .format = &fmt },
            .nv_gem = &nvkms,
            .has_modifier = false,
        };
        struct nv_rs_drm_fb det_cursor_implicit_fb = {
            .base = { .width = 64U, .height = 64U, .pitches = { 256U }, .format = &fmt },
            .nv_gem = &nvkms,
            .has_modifier = false,
        };
        struct nv_rs_drm_fb det_cursor_explicit_fb = {
            .base = {
                .width = 64U, .height = 64U, .pitches = { 256U },
                .modifier = 0ULL, .format = &fmt,
            },
            .nv_gem = &nvkms,
            .has_modifier = true,
        };
        struct nv_rs_drm_fb det_explicit_fb = {
            .base = {
                .width = 1920U, .height = 1080U, .pitches = { 7744U },
                .modifier = DRM_FORMAT_MOD_NV_BL, .format = &fmt,
            },
            .nv_gem = &nvkms,
            .has_modifier = true,
        };
        struct drm_plane_state det_ps = {
            .crtc = &crtc, .fb = &det_implicit_fb.base,
            .src_w = 1920U << 16, .src_h = 1080U << 16,
            .crtc_w = 1920U, .crtc_h = 1080U,
        };
        struct drm_plane_state det_cs = {
            .crtc = &crtc, .fb = &det_cursor_implicit_fb.base,
            .src_w = 64U << 16, .src_h = 64U << 16,
            .crtc_w = 64U, .crtc_h = 64U,
        };
        nv_rs_drm_atomic_state_t det_st = { .ps = &det_ps, .cs = &cs };
        nv_rs_drm_atomic_state_t det_cst = { .ps = &det_cs, .cs = &cs };
        struct drm_framebuffer *dfb;

        detached_dev.nv.kms_dev = NULL;

        /* Every atomic check below enters once more, for no_scanout, and leaves kms_mem alone without a device. */
        /* Implicit NV_RS_GEM_NVKMS on detached device: -ENODEV, balanced enter/exit, ref=0. */
        reset_kms_counters();
        dfb = nv_rs_fb_create(&detached_dev, &file, &fmt, &cmd);
        assert(IS_ERR(dfb) && PTR_ERR(dfb) == -ENODEV);
        assert(nvkms.base.refs == 0);
        assert(kms_depth == 0 && kms_enter_calls == 1 && kms_exit_calls == 1);

        reset_kms_counters();
        assert(nv_rs_plane_atomic_check(&det_primary, &det_st) == -ENODEV);
        assert(kms_depth == 0 && kms_enter_calls == 2 && kms_exit_calls == 2);

        reset_kms_counters();
        assert(nv_rs_plane_atomic_check(&det_cursor, &det_cst) == -ENODEV);
        assert(kms_depth == 0 && kms_enter_calls == 2 && kms_exit_calls == 2);

        det_cs.fb = &det_cursor_explicit_fb.base;
        reset_kms_counters();
        assert(nv_rs_plane_atomic_check(&det_cursor, &det_cst) == 0);
        assert(kms_depth == 0 && kms_enter_calls == 1 && kms_exit_calls == 1);

        /* Explicit modifier never enters SRCU in layout resolution or touches poisoned kms_mem. */
        cmd.flags = DRM_MODE_FB_MODIFIERS;
        cmd.modifier[0] = DRM_FORMAT_MOD_NV_BL;
        cmd.pitches[0] = 7744U;
        reset_kms_counters();
        dfb = nv_rs_fb_create(&detached_dev, &file, &fmt, &cmd);
        assert(!IS_ERR(dfb));
        /* Only the pre-existing prepare_scanout section enters/exits once and skips kms_mem on !kms. */
        assert(kms_depth == 0 && kms_enter_calls == 1 && kms_exit_calls == 1);
        drm_gem_object_put(dfb->obj[0]);
        free(dfb);
        assert(nvkms.base.refs == 0);
        cmd.flags = 0U;
        cmd.modifier[0] = 0ULL;
        cmd.pitches[0] = 7680U;

        det_ps.fb = &det_explicit_fb.base;
        reset_kms_counters();
        assert(nv_rs_plane_atomic_check(&det_primary, &det_st) == 0);
        assert(kms_depth == 0 && kms_enter_calls == 1 && kms_exit_calls == 1);

        /* Foreign scannable dma-buf stays separate: no SRCU enter, succeeds cleanly. */
        cmd.handles[0] = 2U;
        reset_kms_counters();
        dfb = nv_rs_fb_create(&detached_dev, &file, &fmt, &cmd);
        assert(!IS_ERR(dfb));
        det_ps.fb = dfb;
        assert(nv_rs_plane_atomic_check(&det_primary, &det_st) == 0);
        assert(kms_depth == 0 && kms_enter_calls == 1 && kms_exit_calls == 1);
        drm_gem_object_put(dfb->obj[0]);
        free(dfb);
        assert(dmabuf.base.refs == 0);
    }

    /* Registration accepts a small linear FB. Its pitch is too short
     * for the primary and 8x8 is not a hardware cursor size. */
    check_fb_create_case(8U, 8U, 32U, DRM_MODE_FB_MODIFIERS, 0ULL, 0U,
                         0, -EINVAL, -EINVAL);
    check_fb_create_case(8U, 8U, 32U, 0U, 0ULL, 0U,
                         0, -EINVAL, -EINVAL);

    /* Legacy CURSOR synthesizes a 128-byte pitch for a 32x32 image; stock
     * nvidia-drm-fb.c:229-232 normalizes it to 256 bytes (8192 bytes total). */
    {
        struct nv_rs_kms_memory linear_m = { 0 };
        check_fb_create_ext(32U, 32U, 128U, 0U, 8192ULL, 0U, 0ULL, &linear_m, 0, 0, 0);
        check_fb_create_ext(32U, 32U, 128U, 0U, 8191ULL, 0U, 0ULL, &linear_m, -EINVAL, 0, 0);
        check_fb_create_ext(32U, 32U, 128U, 0U, 4096ULL, 0U, 0ULL, &linear_m, -EINVAL, 0, 0);
        /* Nonzero 1 KiB-aligned offset on a 32x32 FB passes primary, fails cursor (SD-4866c). */
        check_fb_create_ext(32U, 32U, 128U, 1024U, 8192ULL + 1024ULL,
                            0U, 0ULL, &linear_m, 0, 0, -EINVAL);
    }

    /* 7. Full pitched plane extent & 1 KiB offset at registration (stock nvkms-surface.c:226-305). */
    {
        struct nv_rs_kms_memory linear_m = { 0 };
        /* 64x16 XRGB8888, pitch=4352 (256B-aligned): generic last-row formula needs 65536 B,
         * stock full pitched extent requires 16 * 4352 = 69632 B. */
        check_fb_create_ext(64U, 16U, 4352U, 0U, 65536ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, -EINVAL, 0, 0);
        check_fb_create_ext(64U, 16U, 4352U, 0U, 69631ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, -EINVAL, 0, 0);
        check_fb_create_ext(64U, 16U, 4352U, 0U, 69632ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, 0, 0, -EINVAL);
        /* Nonzero aligned offset: exact fit passes, 1 byte short fails; misaligned offset fails at fb_create. */
        check_fb_create_ext(64U, 16U, 4352U, 4096U, 69632ULL + 4096ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, 0, 0, -EINVAL);
        check_fb_create_ext(64U, 16U, 4352U, 4096U, 69632ULL + 4095ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, -EINVAL, 0, 0);
        check_fb_create_ext(64U, 16U, 4352U, 512U, 131072ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, -EINVAL, 0, 0);
        /* Over-4-GiB extent (16385 * 262144 = 0x100040000): widened u64 multiplication
         * must not truncate to 256 KiB and admit a 4 GiB object. */
        check_fb_create_ext(64U, 16385U, 0x40000U, 0U, 0x100000000ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, -EINVAL, 0, 0);
        check_fb_create_ext(64U, 16385U, 0x40000U, 0U, 0x100040000ULL,
                            DRM_MODE_FB_MODIFIERS, 0ULL, &linear_m, 0, 0, -EINVAL);
    }

    /* Unscannable imported multi-segment dma-buf FB: fb_create succeeds even with
     * non-64B pitch or misaligned offset; primary returns -EINVAL. */
    check_unscannable_import_fb(8U, 8U, 32U, 0U, DRM_MODE_FB_MODIFIERS, 0ULL);
    check_unscannable_import_fb(8U, 8U, 32U, 0U, DRM_MODE_FB_MODIFIERS, DRM_FORMAT_MOD_NV_BL);
    check_unscannable_import_fb(3440U, 1440U, 13792U, 512U, DRM_MODE_FB_MODIFIERS, 0ULL);
    check_unscannable_import_fb(3440U, 1440U, 13792U, 512U, DRM_MODE_FB_MODIFIERS, DRM_FORMAT_MOD_NV_BL);

    /* Direct nv_rs_plane_atomic_check pitch & modifier alignment tests. */
    ps.src_x = 0;
    ps.src_y = 0;
    ps.src_w = 3440U << 16;
    ps.src_h = 1440U << 16;
    ps.crtc_w = 3440U;
    ps.crtc_h = 1440U;
    fb.base.width = 3440U;
    fb.base.height = 1440U;
    fb.base.format = &fmt4;
    fb.has_modifier = true;

    /* Explicit BL accepts 0x7ffc0 and 13760/15424; rejects 0x80000 and 13792. */
    fb.base.modifier = DRM_FORMAT_MOD_NV_BL;
    fb.base.pitches[0] = 0x7ffc0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.pitches[0] = 0x80000U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 0xffffffc0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    /* No Window descriptor is emitted by the virtual path. */
    dev.nv.caps.window_channel_class = 0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    dev.nv.caps.window_channel_class = 0xc67eU;
    fb.base.pitches[0] = 13760U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.pitches[0] = 13792U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 15424U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);

    /* Explicit LINEAR rejects 13760, 15424, and 0x7ffc0; accepts 0x7ff00 and 15360. */
    fb.base.modifier = 0ULL;
    fb.base.pitches[0] = 13760U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 15424U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 0x7ffc0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 0x7ff00U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.pitches[0] = 15360U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.pitches[0] = 15392U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 32U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    /* Strict explicit modifier decoding rejects foreign vendor, NVIDIA without BL,
     * mismatched kind, and reserved bits. */
    fb.base.pitches[0] = 15360U;
    fb.base.modifier = (0x01ULL << 56) | 0x10ULL | 4ULL;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.modifier = (0x03ULL << 56) | 4ULL;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.modifier = nv_rs_surface_encode_bl_mod(0U, 1U, 0U, 0xfeU, 4U);
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.modifier = DRM_FORMAT_MOD_NV_BL | (1ULL << 28);
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.modifier = 0ULL;

    /* 8. Primary plane 1 KiB offset alignment and class-specific max dimensions
     *    with feasible pitches and matching source/destination geometry. */
    fb.base.format = &fmt4;
    fb.base.pitches[0] = 15360U;
    fb.base.width = 3840U;
    fb.base.height = 2160U;
    ps.src_w = 1920U << 16;
    ps.src_h = 1080U << 16;
    ps.crtc_w = 1920U;
    ps.crtc_h = 1080U;
    fb.base.offsets[0] = 0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.offsets[0] = 1024U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.offsets[0] = 4096U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.offsets[0] = 512U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.offsets[0] = 256U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.offsets[0] = 64U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.offsets[0] = 1023U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    /* Virtual display (window_channel_class == 0) has no hardware window check. */
    dev.nv.caps.window_channel_class = 0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.offsets[0] = 0U;

    /* Volta C37E rejects fb->width / fb->height >= 32768; EVO2 and Turing+ (including
     * Blackwell+ CB7E/CC7E) accept up to 65535 with feasible 2-Bpp pitches and reject >= 65536. */
    fb.base.format = &fmt2;
    dev.nv.caps.window_channel_class = 0xc37eU;
    dev.nv.caps.generic_page_kind = 0xfeU;
    dev.nv.caps.page_kind_generation = 0U;
    fb.base.width = 0x7fffU; fb.base.height = 1080U; fb.base.pitches[0] = 0x10000U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
    fb.base.width = 0x8000U; fb.base.height = 1080U; fb.base.pitches[0] = 0x10000U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.width = 1920U; fb.base.height = 0x8000U; fb.base.pitches[0] = 3840U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    const u32 wide_classes[] = {
        0x917cU, 0x927cU, 0xc57eU, 0xc67eU, 0xc97eU, 0xca7eU, 0xcb7eU, 0xcc7eU,
    };
    dev.nv.caps.generic_page_kind = 0x06U;
    dev.nv.caps.page_kind_generation = 2U;
    for (size_t i = 0; i < ARRAY_SIZE(wide_classes); i++) {
        dev.nv.caps.window_channel_class = wide_classes[i];
        fb.base.width = 0x8000U; fb.base.height = 1080U; fb.base.pitches[0] = 0x10000U;
        assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
        fb.base.width = 0xffffU; fb.base.height = 0xffffU; fb.base.pitches[0] = 0x20000U;
        assert(nv_rs_plane_atomic_check(&primary, &st) == 0);
        fb.base.width = 0x10000U; fb.base.height = 1080U; fb.base.pitches[0] = 0x20000U;
        assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
        fb.base.width = 1920U; fb.base.height = 0x10000U; fb.base.pitches[0] = 3840U;
        assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    }
    assert(kms_depth == 0 && kms_enter_calls == kms_exit_calls);
    return 0;
}
"""


class TestModesetPlaneSrcRect(unittest.TestCase):
    def test_compiled_src_rect_resolution_and_atomic_check(self) -> None:
        modeset_src = MODESET_SOURCE.read_text(encoding="utf-8")
        drm_src = DRM_SOURCE.read_text(encoding="utf-8")
        funcs = "\n".join(
            [
                extract_function(modeset_src, "static int nvdisp_win_resolve_src_rect("),
                extract_function(drm_src, "static bool nv_rs_has_window("),
                extract_function(drm_src, "static bool nv_rs_import_scannable("),
                extract_function(drm_src, "static int nv_rs_drm_resolve_fb_layout("),
                extract_function(drm_src, "static struct drm_framebuffer *nv_rs_fb_create("),
                extract_function(drm_src, "static int nv_rs_plane_atomic_check("),
            ]
        )
        compile_and_run_c(
            self,
            "test_src_rect",
            HARNESS_PREFIX + "\n" + funcs + "\n" + HARNESS_MAIN,
        )

    def test_window_channel_programs_point_in_and_cropped_size(self) -> None:
        modeset_src = MODESET_SOURCE.read_text(encoding="utf-8")
        self.assertRegex(modeset_src, r"#define\s+NVDISP_WIN_SET_POINT_IN0\s+0x0290U")
        body = extract_function(modeset_src, "static int kms_hw_commit_head(")
        self.assertIn("NVDISP_WIN_SET_POINT_IN0, crop_xy", body)
        self.assertIn("NVDISP_WIN_SET_CROPPED_SIZE_IN, crop_wh", body)
        self.assertIn("NVDISP_WIN_SET_SIZE_OUT, crop_wh", body)
        self.assertNotIn("NVDISP_WIN_SET_CROPPED_SIZE_IN, wh", body)
        self.assertNotIn("NVDISP_WIN_SET_SIZE_OUT, wh", body)

        drm_src = DRM_SOURCE.read_text(encoding="utf-8")
        self.assertIn("commit.src_x = ps->src_x >> 16;", drm_src)
        self.assertIn("commit.src_y = ps->src_y >> 16;", drm_src)
        self.assertIn("commit.src_w = ps->src_w >> 16;", drm_src)
        self.assertIn("commit.src_h = ps->src_h >> 16;", drm_src)


if __name__ == "__main__":
    unittest.main()
