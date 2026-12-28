#!/usr/bin/env python3
"""Compiled-C regression tests for primary-plane source crop programming (#1742).

Verifies:
1. nvdisp_win_resolve_src_rect() resolves a cropped sub-rectangle (e.g. right half
   of a 3840x1080 shared framebuffer: src_x=1920, src_y=0, src_w=1920, src_h=1080)
   to exact NVC37E..NVCC7E SET_POINT_IN(0) and SET_CROPPED_SIZE_IN / SET_SIZE_OUT words.
2. Zeroed src_w/src_h falls back to the full framebuffer dimensions.
3. Out-of-bounds or oversized source rectangles are rejected with -EINVAL.
4. nv_rs_plane_atomic_check() rejects fractional 16.16 primary-plane source rects
   and out-of-range coordinates, while accepting integer cropped rects.
5. kms_hw_commit_head() pushes NVDISP_WIN_SET_POINT_IN0, NVDISP_WIN_SET_CROPPED_SIZE_IN,
   and NVDISP_WIN_SET_SIZE_OUT with crop_xy / crop_wh rather than full fb_width/fb_height.
"""

from pathlib import Path
import os
import shlex
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
DRM_SOURCE = ROOT / "kernel-open/nvidia-drm/nvidia_rs_drm.c"


def extract_function(source: str, signature_prefix: str) -> str:
    """Extract a complete C function definition starting with signature_prefix."""
    pos = 0
    while True:
        start = source.index(signature_prefix, pos)
        open_paren = source.index("(", start)
        depth = 0
        close_paren = -1
        for i in range(open_paren, len(source)):
            ch = source[i]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    close_paren = i
                    break
        if close_paren < 0:
            raise ValueError(f"Unmatched '(' in {signature_prefix}")
        after = source[close_paren + 1 :].lstrip()
        if after.startswith("{"):
            end = source.index("\n}\n", close_paren) + 3
            return source[start:end]
        pos = close_paren + 1


def cc_cmd() -> list[str]:
    return shlex.split(os.environ.get("CC", "cc")) or ["cc"]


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
#define DRM_FORMAT_MOD_INVALID UINT64_MAX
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

struct drm_format_info { unsigned int num_planes, hsub, vsub; };
struct drm_mode_fb_cmd2 {
    u32 width, height, flags, handles[4], pitches[4], offsets[4];
    u64 modifier[4];
};
struct drm_gem_object { u64 size; int refs; };
struct drm_framebuffer {
    u32 width, height;
    u32 pitches[4];
    struct drm_gem_object *obj[4];
};
struct scatterlist { u64 len; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
enum nv_rs_gem_kind { NV_RS_GEM_NVKMS = 0, NV_RS_GEM_DMABUF = 1, NV_RS_GEM_USERMEMORY = 2 };
struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_memory { u8 block_linear; };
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
    struct { uint8_t display_present; u32 window_channel_class; } caps;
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
struct drm_plane { enum drm_plane_type type; struct drm_device *dev; };
#define to_nv_drm_dev(dev) (&(dev)->nv)
#define sg_dma_len(sg) ((sg)->len)
#define drm_format_info_min_pitch(format, plane, width) (4U * (width))
static struct {
    int (*prepare_scanout)(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem);
} nv_kms = { .prepare_scanout = NULL };
static const int nv_rs_fb_funcs = 0;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx) {
    *idx = 0;
    return nv_dev->kms_dev;
}
static void nv_rs_kms_exit(int idx) { (void)idx; }
static void drm_helper_mode_fill_fb_struct(struct drm_device *dev,
                                           struct drm_framebuffer *fb,
                                           const struct drm_format_info *info,
                                           const struct drm_mode_fb_cmd2 *cmd) {
    (void)dev; (void)info;
    fb->width = cmd->width;
    fb->height = cmd->height;
    memcpy(fb->pitches, cmd->pitches, sizeof(fb->pitches));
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
static void check_fb_create_case(u32 width, u32 height, u32 pitch, u32 flags,
                                 u64 mod, u8 block_linear, int expect_fb_err,
                                 int expect_primary_err, int expect_cursor_err) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0ULL, DRM_FORMAT_MOD_NV_BL, DRM_FORMAT_MOD_INVALID },
            .caps = { .display_present = 1, .window_channel_class = 0xc97eU },
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct nv_rs_kms_memory kmem = { .block_linear = block_linear };
    struct nv_rs_gem_object gem = {
        .base = { .size = 64ULL * 1024ULL * 1024ULL },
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

static void check_two_plane_bl_pitch_fail(u32 pitch0, u32 pitch1) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0ULL, DRM_FORMAT_MOD_NV_BL, DRM_FORMAT_MOD_INVALID },
            .caps = { .display_present = 1, .window_channel_class = 0xc97eU },
        },
    };
    struct drm_format_info format = { .num_planes = 2, .hsub = 2, .vsub = 2 };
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

static void check_unscannable_import_fb(u32 width, u32 height, u32 pitch,
                                        u32 flags, u64 mod) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0ULL, DRM_FORMAT_MOD_NV_BL, DRM_FORMAT_MOD_INVALID },
            .caps = { .display_present = 1, .window_channel_class = 0xc97eU },
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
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
    struct nv_rs_drm_fb fb = {
        .base = { 3840, 1080, { 3840U * 4U } },
        .has_unscannable_import = false,
    };
    struct drm_device dev = { .nv.caps = { .display_present = 1, .window_channel_class = 0xc67eU } };
    struct drm_plane primary = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    struct drm_plane_state ps = {
        .crtc = &crtc, .fb = &fb.base,
        .src_x = 1920U << 16, .src_y = 0U,
        .src_w = 1920U << 16, .src_h = 1080U << 16,
        .crtc_w = 1920U, .crtc_h = 1080U,
    };
    nv_rs_drm_atomic_state_t st = { .ps = &ps, .cs = &cs };
    assert(nv_rs_plane_atomic_check(&primary, &st) == 0);

    /* Fractional src_x is rejected. */
    ps.src_x = (1920U << 16) | 0x8000U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    /* Width > 0x7fff is rejected. */
    ps.src_x = 0;
    ps.src_w = 0x8000U << 16;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);

    /* 6. 64-byte pitch alignment in nv_rs_fb_create (scannable explicit BL)
     *    and nv_rs_plane_atomic_check (primary plane). */
    /* Exact 64U pitch boundary (guards >= 64U vs > 64U) and 63U rejection. */
    check_fb_create_case(16U, 4U, 64U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(8U, 4U, 63U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, -EINVAL, 0, 0);

    /* SET_PLANAR_STORAGE.PITCH is 13 bits in 64-byte units. An aligned
     * pitch can wrap to zero or one even with a small, valid source. */
    check_fb_create_case(64U, 64U, 0x7ffc0U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, 0);
    check_fb_create_case(64U, 64U, 0x80000U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, -EINVAL, 0);
    check_fb_create_case(64U, 64U, 0x80040U, 0U, 0ULL, 0U, 0, -EINVAL, 0);

    /* 3440x1440 explicit BL pitch=13760 (215*64, non-256B) accepted; 13792 (+32B) rejected. */
    check_fb_create_case(3440U, 1440U, 13760U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(3440U, 1440U, 13792U, DRM_MODE_FB_MODIFIERS,
                         DRM_FORMAT_MOD_NV_BL, 1U, -EINVAL, 0, 0);

    /* 2-plane explicit-BL fb_create failure: aligned plane 0 + misaligned plane 1
     * rejects with -EINVAL and drops both plane 0 and plane 1 GEM refs. */
    check_two_plane_bl_pitch_fail(256U, 288U);
    check_two_plane_bl_pitch_fail(256U, 32U);

    /* 3440x1440 implicit BL (no DRM_MODE_FB_MODIFIERS, kms_mem->block_linear=1):
     * fb_create succeeds even with unaligned pitch 13792U; primary atomic check
     * enforces 64B alignment. */
    check_fb_create_case(3440U, 1440U, 13760U, 0U, 0ULL, 1U, 0, 0, -EINVAL);
    check_fb_create_case(3440U, 1440U, 13792U, 0U, 0ULL, 1U, 0, -EINVAL, -EINVAL);

    /* Linear 3840x2160 pitch=15424 (3840*4 + 64) accepted on primary;
     * pitch=15392 (+32B) succeeds fb_create and is rejected on primary atomic check. */
    check_fb_create_case(3840U, 2160U, 15424U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, 0, -EINVAL);
    check_fb_create_case(3840U, 2160U, 15392U, DRM_MODE_FB_MODIFIERS,
                         0ULL, 0U, 0, -EINVAL, -EINVAL);

    /* Registration accepts a small linear FB. Its pitch is too short
     * for the primary and 8x8 is not a hardware cursor size. */
    check_fb_create_case(8U, 8U, 32U, DRM_MODE_FB_MODIFIERS, 0ULL, 0U,
                         0, -EINVAL, -EINVAL);
    check_fb_create_case(8U, 8U, 32U, 0U, 0ULL, 0U,
                         0, -EINVAL, -EINVAL);

    /* Legacy CURSOR synthesizes a 128-byte pitch for a 32x32 image.
     * The object has room for the hardware's 256-byte rows. */
    check_fb_create_case(32U, 32U, 128U, 0U, 0ULL, 0U, 0, 0, 0);

    /* Unscannable imported multi-segment dma-buf FB: fb_create succeeds even with
     * non-64B or <64B pitch and explicit BL modifier; primary returns -EINVAL. */
    check_unscannable_import_fb(8U, 8U, 32U, DRM_MODE_FB_MODIFIERS, 0ULL);
    check_unscannable_import_fb(8U, 8U, 32U, DRM_MODE_FB_MODIFIERS, DRM_FORMAT_MOD_NV_BL);
    check_unscannable_import_fb(3440U, 1440U, 13792U, DRM_MODE_FB_MODIFIERS, 0ULL);
    check_unscannable_import_fb(3440U, 1440U, 13792U, DRM_MODE_FB_MODIFIERS, DRM_FORMAT_MOD_NV_BL);

    /* Direct nv_rs_plane_atomic_check pitch alignment tests. */
    ps.src_x = 0;
    ps.src_y = 0;
    ps.src_w = 3440U << 16;
    ps.src_h = 1440U << 16;
    ps.crtc_w = 3440U;
    ps.crtc_h = 1440U;
    fb.base.width = 3440U;
    fb.base.height = 1440U;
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
    fb.base.pitches[0] = 15392U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 32U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
    fb.base.pitches[0] = 0U;
    assert(nv_rs_plane_atomic_check(&primary, &st) == -EINVAL);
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
                extract_function(drm_src, "static bool nv_rs_pitch_aligned_64b("),
                extract_function(drm_src, "static struct drm_framebuffer *nv_rs_fb_create("),
                extract_function(drm_src, "static int nv_rs_plane_atomic_check("),
            ]
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            src_path = Path(tmpdir) / "test_src_rect.c"
            bin_path = Path(tmpdir) / "test_src_rect"
            src_path.write_text(
                HARNESS_PREFIX + "\n" + funcs + "\n" + HARNESS_MAIN,
                encoding="utf-8",
            )
            compile_res = subprocess.run(
                [*cc_cmd(), "-Wall", "-Wextra", "-Werror", str(src_path), "-o", str(bin_path)],
                check=False, capture_output=True,
                text=True,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\nSTDOUT:\n{compile_res.stdout}\nSTDERR:\n{compile_res.stderr}",
            )
            run_res = subprocess.run([str(bin_path)], check=False, capture_output=True, text=True)
            self.assertEqual(
                run_res.returncode,
                0,
                f"test binary failed:\nSTDOUT:\n{run_res.stdout}\nSTDERR:\n{run_res.stderr}",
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
