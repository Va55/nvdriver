"""Exercise PRIME framebuffer registration and plane checks using the driver callbacks."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, extract_block, run_probe
else:
    from cc_helper import cc_cmd, extract_block, run_probe


DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MODESET_INCLUDE = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-modeset"
VM_TEST_INCLUDE = Path(__file__).resolve().parent
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define NV_RS_HAVE_DRM_FB_CREATE_FORMAT_INFO 1
#define DRM_MODE_FB_MODIFIERS 2
#define ARRAY_SIZE(array) (sizeof(array) / sizeof((array)[0]))
#define ERR_PTR(error) ((void *)(intptr_t)(error))
#define check_mul_overflow __builtin_mul_overflow
#define check_add_overflow __builtin_add_overflow
#define kzalloc(size, flags) calloc(1, size)
#define kfree free
#define DRM_PLANE_TYPE_PRIMARY 1
#define DRM_PLANE_TYPE_CURSOR 2
#define DRM_PLANE_NO_SCALING (1 << 16)
#define NV_RS_GEM_NVKMS 0
#define NV_RS_GEM_DMABUF 1
#define NV_RS_GEM_USERMEMORY 2
#define DRM_FORMAT_ARGB8888 0x34325241U
#define DRM_FORMAT_RGB565 0x36314752U
#define DRM_FORMAT_P010 0x30313050U
struct drm_format_info { unsigned int num_planes, hsub, vsub; u32 format; };
struct drm_mode_fb_cmd2 { u32 width, height, flags, handles[4], pitches[4], offsets[4]; u64 modifier[4]; };
struct drm_gem_object { u64 size; int refs; };
struct drm_framebuffer {
    u32 width, height, pitches[4], offsets[4];
    u64 modifier;
    const struct drm_format_info *format;
    struct drm_gem_object *obj[4];
    struct { u32 id; } base;
};
struct scatterlist { u64 len; };
struct sg_table { unsigned int nents; struct scatterlist *sgl; };
struct nv_rs_kms_device { int dummy; };
struct nv_rs_kms_memory {
    int prepared;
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
struct nv_rs_gem_object { struct drm_gem_object base; int kind; struct nv_rs_kms_memory *kms_mem; struct sg_table *import_sgt; };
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
struct drm_plane { int type; struct drm_device *dev; struct { u32 id; } base; };
struct drm_crtc_state { int unused; };
struct drm_plane_state { void *crtc; struct drm_framebuffer *fb; unsigned int crtc_w, crtc_h; u32 src_x, src_y, src_w, src_h; };
#define pr_warn_ratelimited(...) ((void)0)
typedef struct { struct drm_plane_state plane; struct drm_crtc_state crtc; } nv_rs_drm_atomic_state_t;
static int mock_prepare_scanout_rc = 0;
static int mock_prepare_scanout_calls = 0;
static int mock_prepare_scanout(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem) {
    (void)dev;
    mock_prepare_scanout_calls++;
    if (mock_prepare_scanout_rc)
        return mock_prepare_scanout_rc;
    mem->prepared = 1;
    return 0;
}
static struct {
    int (*prepare_scanout)(struct nv_rs_kms_device *dev, struct nv_rs_kms_memory *mem);
} nv_kms = { .prepare_scanout = mock_prepare_scanout };
#define to_nv_drm_dev(dev) (&(dev)->nv)
#include "drm_kms_srcu_test.h"
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
#define to_nv_fb(fb) ((struct nv_rs_drm_fb *)(fb))
#define sg_dma_len(sg) ((sg)->len)
static u64 drm_format_info_min_pitch(const struct drm_format_info *fmt, unsigned int plane, u32 width) {
    if (fmt->format == DRM_FORMAT_P010)
        return (plane ? 4ULL : 2ULL) * width;
    return (fmt->format == DRM_FORMAT_RGB565 ? 2ULL : 4ULL) * width;
}
#define drm_helper_mode_fill_fb_struct(dev, fb, fmt, cmd) do { \
    (fb)->width = (cmd)->width; (fb)->height = (cmd)->height; \
    (fb)->format = (fmt); \
    (fb)->modifier = ((cmd)->flags & DRM_MODE_FB_MODIFIERS) ? (cmd)->modifier[0] : 0ULL; \
    (fb)->pitches[0] = (cmd)->pitches[0]; \
    (fb)->offsets[0] = (cmd)->offsets[0]; \
} while (0)
#define drm_framebuffer_init(dev, fb, funcs) 0
#define drm_atomic_get_new_plane_state(s, p) (&(s)->plane)
#define drm_atomic_get_new_crtc_state(s, c) (&(s)->crtc)
#define drm_atomic_helper_check_plane_state(...) 0
static struct drm_gem_object *drm_gem_object_lookup(struct drm_file *file, u32 id) {
    if (!id || id > ARRAY_SIZE(file->objects) || !file->objects[id - 1]) return NULL;
    struct drm_gem_object *obj = &file->objects[id - 1]->base;
    obj->refs++;
    return obj;
}
static void drm_gem_object_put(struct drm_gem_object *obj) { assert(obj->refs > 0); obj->refs--; }
'''
CASES = r'''
static void check(unsigned int planes, unsigned int segments, u64 first_len, u64 size,
                  bool imported, int register_error, int scanout_error) {
    struct nv_rs_kms_device kms_dev = { 0 };
    struct drm_device dev = { .nv = { .kms_dev = &kms_dev, .modifiers = {0, DRM_FORMAT_MOD_INVALID} } };
    struct drm_format_info format = { .num_planes = planes, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = {.len = first_len};
    struct sg_table sgt = {.nents = segments, .sgl = &sg};
    struct nv_rs_gem_object native = {.base.size = 8192};
    struct nv_rs_gem_object buf = {.base.size = size, .kind = imported ? NV_RS_GEM_DMABUF : NV_RS_GEM_NVKMS, .import_sgt = &sgt};
    struct drm_file file = { .objects = {&native, &buf} };
    struct drm_mode_fb_cmd2 cmd = {.width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                   .handles = {planes == 1 ? 2 : 1, 2}, .pitches = {256, 256}};
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (register_error) {
        assert(fb == ERR_PTR(register_error));
    } else {
        assert((intptr_t)fb > 0);
        nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 64, .crtc_h = 32} };
        struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev};
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        plane.type = DRM_PLANE_TYPE_CURSOR;
        assert(nv_rs_plane_atomic_check(&plane, &state) == scanout_error);
        state.plane.fb = NULL;
        assert(nv_rs_plane_atomic_check(&plane, &state) == 0);
        for (unsigned int i = 0; i < planes; i++) drm_gem_object_put(fb->obj[i]);
        free(fb);
    }
    assert(!native.base.refs && !buf.base.refs);
}
static void check_window(int kind, unsigned int segments, uint8_t display_present, u32 window_class,
                         int primary_error, int cursor_error) {
    struct nv_rs_kms_device kms_dev = { 0 };
    struct drm_device dev = { .nv = { .kms_dev = &kms_dev, .modifiers = {0, DRM_FORMAT_MOD_INVALID},
                                      .caps = {display_present, window_class, 0x06U, 2U, 1U} } };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1, .format = DRM_FORMAT_ARGB8888 };
    struct scatterlist sg = {.len = 8192};
    struct sg_table sgt = {.nents = segments, .sgl = &sg};
    struct nv_rs_gem_object buf = {.base.size = 8192, .kind = kind,
                                   .import_sgt = kind == NV_RS_GEM_DMABUF ? &sgt : NULL};
    struct drm_file file = { .objects = {&buf} };
    struct drm_mode_fb_cmd2 cmd = {.width = 32, .height = 32, .handles = {1}, .pitches = {256}};
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    struct drm_plane plane = {.type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev};

    assert((intptr_t)fb > 0);
    nv_rs_drm_atomic_state_t state = { .plane = {.crtc = &state.crtc, .fb = fb, .crtc_w = 32, .crtc_h = 32} };
    assert(nv_rs_plane_atomic_check(&plane, &state) == primary_error);
    plane.type = DRM_PLANE_TYPE_CURSOR;
    assert(nv_rs_plane_atomic_check(&plane, &state) == cursor_error);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(!buf.base.refs);
}
static void check_unscannable_bl_dmabuf(u32 width, u32 height, u32 pitch, u32 offset) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0, 0x0300000000606014ULL, DRM_FORMAT_MOD_INVALID },
            .caps = { 1, 0xc97eU, 0x06U, 2U, 1U },
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sgl[2] = { { .len = 4096ULL }, { .len = 16384ULL } };
    struct sg_table sgt = { .nents = 2U, .sgl = sgl };
    struct nv_rs_gem_object buf = {
        .base.size = 16384ULL,
        .kind = NV_RS_GEM_DMABUF,
        .import_sgt = &sgt,
    };
    struct drm_file file = { .objects = { &buf } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width,
        .height = height,
        .flags = DRM_MODE_FB_MODIFIERS,
        .handles = { 1U },
        .pitches = { pitch },
        .offsets = { offset },
        .modifier = { 0x0300000000606014ULL },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    struct drm_plane plane = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    nv_rs_drm_atomic_state_t state = {
        .plane = {
            .crtc = &state.crtc, .fb = fb,
            .src_w = width << 16, .src_h = height << 16,
            .crtc_w = width, .crtc_h = height,
        },
    };

    assert((intptr_t)fb > 0);
    assert(to_nv_fb(fb)->has_unscannable_import);
    assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    plane.type = DRM_PLANE_TYPE_CURSOR;
    assert(nv_rs_plane_atomic_check(&plane, &state) == -EINVAL);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(!buf.base.refs);
}
static void check_scannable_dmabuf_bounds(u32 width, u32 height, u32 pitch, u32 offset,
                                          u64 obj_size, u64 sg_len, int expect_fb_err) {
    struct drm_device dev = {
        .nv = {
            .modifiers = { 0, 0x0300000000606014ULL, DRM_FORMAT_MOD_INVALID },
            .caps = { 1, 0xc97eU, 0x06U, 2U, 1U },
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
    struct scatterlist sg = { .len = sg_len };
    struct sg_table sgt = { .nents = 1U, .sgl = &sg };
    struct nv_rs_gem_object buf = {
        .base.size = obj_size,
        .kind = NV_RS_GEM_DMABUF,
        .import_sgt = &sgt,
    };
    struct drm_file file = { .objects = { &buf } };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width,
        .height = height,
        .flags = DRM_MODE_FB_MODIFIERS,
        .handles = { 1U },
        .pitches = { pitch },
        .offsets = { offset },
        .modifier = { 0ULL },
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
    if (expect_fb_err != 0) {
        assert(fb == ERR_PTR(expect_fb_err));
        assert(!buf.base.refs);
        return;
    }
    assert((intptr_t)fb > 0);
    struct drm_plane plane = { .type = DRM_PLANE_TYPE_PRIMARY, .dev = &dev };
    nv_rs_drm_atomic_state_t state = {
        .plane = {
            .crtc = &state.crtc, .fb = fb,
            .src_w = width << 16, .src_h = height << 16,
            .crtc_w = width, .crtc_h = height,
        },
    };
    assert(nv_rs_plane_atomic_check(&plane, &state) == 0);
    drm_gem_object_put(fb->obj[0]);
    free(fb);
    assert(!buf.base.refs);
}
static int cursor_check(u32 w, u32 h, u64 size, u32 offset, u32 cursor_w, u32 cursor_h, bool window) {
    struct nv_rs_kms_device kms_dev = { 0 };
    struct drm_device dev = {
        .nv = {
            .kms_dev = &kms_dev,
            .caps = {window, 0xc67e, 0x06U, 2U, 1U},
        },
    };
    struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1, .format = DRM_FORMAT_ARGB8888 };
    struct nv_rs_gem_object buf = { .base.size = size, .kind = NV_RS_GEM_NVKMS };
    struct nv_rs_drm_fb fb = {
        .base = {.width = w, .height = h, .format = &format,
                 .pitches = {w == 32 ? 128U : w * 4U}, .offsets = {offset}},
        .nv_gem = &buf,
    };
    struct drm_plane plane = { .type = DRM_PLANE_TYPE_CURSOR, .dev = &dev };
    nv_rs_drm_atomic_state_t state = {
        .plane = { .crtc = &state.crtc, .fb = &fb.base, .crtc_w = cursor_w, .crtc_h = cursor_h,
                   .src_w = cursor_w << 16, .src_h = cursor_h << 16 }
    };
    return nv_rs_plane_atomic_check(&plane, &state);
}
static void check_surface(u32 width, u32 height, u32 offset, u64 size,
                          u64 modifier, bool imported, int expected) {
    struct nv_rs_kms_device kms_dev = { 0 };
    struct drm_device dev = { .nv = {
        .kms_dev = &kms_dev, .modifiers = {modifier, DRM_FORMAT_MOD_INVALID},
        .caps = { 1, 0xc67eU, 0x06U, 2U, 1U },
    } };
    struct drm_format_info format = {
        .num_planes = 2, .hsub = 2, .vsub = 2, .format = DRM_FORMAT_P010,
    };
    struct nv_rs_gem_object native = { .base.size = 32768, .kind = NV_RS_GEM_NVKMS };
    struct nv_rs_gem_object second = {
        .base.size = size, .kind = imported ? NV_RS_GEM_USERMEMORY : NV_RS_GEM_NVKMS,
    };
    struct drm_file file = { .objects = {&native, &second} };
    struct drm_mode_fb_cmd2 cmd = {
        .width = width, .height = height, .flags = DRM_MODE_FB_MODIFIERS,
        .handles = {1, 2}, .pitches = {512, 256}, .offsets = {0, offset},
        .modifier = {modifier, modifier},
    };
    struct drm_framebuffer *fb = nv_rs_fb_create(&dev, &file, &format, &cmd);

    if (expected) {
        assert(fb == ERR_PTR(expected));
    } else {
        assert((intptr_t)fb > 0);
        drm_gem_object_put(fb->obj[0]);
        drm_gem_object_put(fb->obj[1]);
        free(fb);
    }
    assert(!native.base.refs && !second.base.refs);
}

int main(void) {
    for (u32 w = 32; w <= 256; w *= 2) {
        u64 size = w == 32 ? 8192 : w * w * 4;
        assert(!cursor_check(w, w, size, 0U, w, w, true));
        assert(cursor_check(w, w, size - 1, 0U, w, w, true) == -EINVAL);
        /* Nonzero offset is rejected on hardware cursor (SD-4866c). */
        assert(cursor_check(w, w, size + 1024U, 1024U, w, w, true) == -EINVAL);
    }
    assert(cursor_check(48, 48, 16384, 0U, 48, 48, true) == -EINVAL);
    assert(cursor_check(64, 32, 16384, 0U, 64, 32, true) == -EINVAL);
    assert(cursor_check(128, 128, 65536, 0U, 64, 64, true) == -EINVAL);
    assert(!cursor_check(48, 48, 16384, 1024U, 48, 48, false));
    /* The second plane has 16 rows of 256 bytes, including final padding. */
    check_surface(64, 32, 0, 4096, 0, false, 0);
    check_surface(64, 32, 0, 4095, 0, false, -EINVAL);
    check_surface(64, 32, 1023, 5120, 0, false, -EINVAL);
    check_surface(64, 32, 1024, 5120, 0, false, 0);
    check_surface(64, 32, 1024, 5119, 0x0300000000606010ULL, false, -EINVAL);
    check_surface(64, 32, 1024, 5120, 0x0300000000606010ULL, false, 0);
    /* Non-scanout memory skips NVKMS registration but still needs all pixels. */
    check_surface(64, 32, 1, 4096, 0, true, 0);
    check_surface(64, 32, 1, 3968, 0, true, -EINVAL);
    /* Odd heights need a 17th chroma row, with its padding for native surfaces. */
    check_surface(64, 33, 0, 4096, 0, false, -EINVAL);
    check_surface(64, 33, 0, 4351, 0, false, -EINVAL);
    check_surface(64, 33, 0, 4352, 0, false, 0);
    check_surface(64, 33, 1024, 5375, 0x0300000000606010ULL, false, -EINVAL);
    check_surface(64, 33, 1024, 5376, 0x0300000000606010ULL, false, 0);
    /* P010 packs four bytes per UV pair. Width 65 needs 33 pairs, even on an even-height FB. */
    check_surface(65, 32, 0, 3840 + 131, 0, true, -EINVAL);
    check_surface(65, 32, 0, 3840 + 132, 0, true, 0);
    check_surface(65, 33, 0, 4096 + 131, 0, true, -EINVAL);
    check_surface(65, 33, 0, 4096 + 132, 0, true, 0);
    check_surface(64, 33, 0, 4096 + 127, 0, true, -EINVAL);
    check_surface(64, 33, 0, 4096 + 128, 0, true, 0);
    /* With 129 pixels, 65 UV pairs no longer fit in a 256-byte pitch. */
    check_surface(128, 32, 0, 4096, 0, false, 0);
    check_surface(129, 32, 0, 4096, 0, false, -EINVAL);
    /* Width one still occupies a UV pair, but one line is too short for 4:2:0. */
    check_surface(1, 2, 0, 3, 0, true, -EINVAL);
    check_surface(1, 2, 0, 4, 0, true, 0);
    check_surface(64, 1, 0, 256, 0, false, -EINVAL);
    /* A window before C97E reads through a context DMA, which an import does not have. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0x917c, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0x927c, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc37e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc57e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc67e, -EINVAL, -EINVAL);
    /* From C97E on the primary plane takes one DMA address; the cursor never does. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xc97e, 0, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0xca7e, 0, -EINVAL);
    check_window(NV_RS_GEM_DMABUF, 2, 1, 0xc97e, -EINVAL, -EINVAL);
    /* Explicit BL modifier on unscannable multi-segment dma-buf still registers
     * cleanly even with non-64B pitch or misaligned offset, and fails on atomic check. */
    check_unscannable_bl_dmabuf(64U, 32U, 260U, 0U);
    check_unscannable_bl_dmabuf(8U, 8U, 32U, 0U);
    check_unscannable_bl_dmabuf(32U, 16U, 256U, 512U);
    /* Scannable C97E+ single-segment dma-buf (SD-88) enforces 1 KiB offset alignment
     * and full pitched extent against both obj->size and sg_dma_len at fb_create. */
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 512U, 131072ULL, 131072ULL, -EINVAL);
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 0U, 65536ULL, 65536ULL, -EINVAL);
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 0U, 69632ULL, 65536ULL, -EINVAL);
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 0U, 69632ULL, 69632ULL, 0);
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 1024U, 69632ULL + 1023ULL, 69632ULL + 1023ULL, -EINVAL);
    check_scannable_dmabuf_bounds(64U, 16U, 4352U, 1024U, 69632ULL + 1024ULL, 69632ULL + 1024ULL, 0);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0xc67e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0xc97e, -EINVAL, -EINVAL);
    check_window(NV_RS_GEM_NVKMS, 0, 1, 0xc67e, 0, 0);
    check_window(NV_RS_GEM_NVKMS, 0, 1, 0xc97e, 0, 0);
    /* Without a window nothing is programmed. */
    check_window(NV_RS_GEM_DMABUF, 1, 1, 0, 0, 0);
    check_window(NV_RS_GEM_USERMEMORY, 0, 1, 0, 0, 0);
    check_window(NV_RS_GEM_DMABUF, 1, 0, 0xc67e, 0, 0);
    check(1, 2, 4096, 8192, true, 0, -EINVAL);
    check(2, 2, 4096, 8192, true, 0, -EINVAL);
    check(1, 1, 4096, 8192, true, -EINVAL, 0);
    check(1, 0, 0, 8192, true, -EINVAL, 0);
    check(1, 1, 8192, 8192, true, 0, 0);
    check(1, 0, 0, 8192, false, 0, 0);
    check(2, 1, 4096, 4096, true, -EINVAL, 0);
    {
        struct nv_rs_kms_device kms_dev = { 0 };
        struct drm_device dev = { .nv = { .kms_dev = &kms_dev, .modifiers = {0, DRM_FORMAT_MOD_INVALID} } };
        struct drm_format_info format = { .num_planes = 1, .hsub = 1, .vsub = 1 };
        struct nv_rs_kms_memory kmem = { .prepared = 0 };
        struct nv_rs_gem_object nvkms = { .base.size = 8192, .kind = NV_RS_GEM_NVKMS, .kms_mem = &kmem };
        struct drm_file file = { .objects = {&nvkms, NULL} };
        struct drm_mode_fb_cmd2 cmd = {.width = 64, .height = 32, .flags = DRM_MODE_FB_MODIFIERS,
                                       .handles = {1}, .pitches = {256}};
        struct drm_framebuffer *fb;

        /* R580 normalizes plane zero at 32x32 with pitch 128 regardless
         * of format. Registration still reports the original DRM pitch. */
        dev.nv.caps.display_present = 1;
        dev.nv.caps.window_channel_class = 0xc67e;
        cmd.width = 32;
        cmd.pitches[0] = 128;
        nvkms.base.size = 4096;
        format.format = DRM_FORMAT_RGB565;
        mock_prepare_scanout_calls = 0;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert(fb == ERR_PTR(-EINVAL) && !nvkms.base.refs);
        assert(!mock_prepare_scanout_calls);
        nvkms.base.size = 8192;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert((intptr_t)fb > 0 && fb->pitches[0] == 128);
        drm_gem_object_put(fb->obj[0]);
        free(fb);
        assert(!nvkms.base.refs);
        kmem.prepared = 0;

        format.format = DRM_FORMAT_ARGB8888;
        nvkms.base.size = 4096;
        mock_prepare_scanout_calls = 0;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert(fb == ERR_PTR(-EINVAL) && !nvkms.base.refs);
        nvkms.base.size = 8192;
        cmd.flags = 0;
        cmd.offsets[0] = 256;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert(fb == ERR_PTR(-EINVAL) && !nvkms.base.refs);
        assert(!mock_prepare_scanout_calls);
        cmd.flags = DRM_MODE_FB_MODIFIERS;
        cmd.offsets[0] = 0;
        mock_prepare_scanout_rc = -ENOMEM;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert(fb == ERR_PTR(-ENOMEM));
        assert(mock_prepare_scanout_calls == 1 && kmem.prepared == 0 && nvkms.base.refs == 0);

        mock_prepare_scanout_rc = 0;
        fb = nv_rs_fb_create(&dev, &file, &format, &cmd);
        assert((intptr_t)fb > 0);
        assert(mock_prepare_scanout_calls == 2 && kmem.prepared == 1 && nvkms.base.refs == 1);
        drm_gem_object_put(fb->obj[0]);
        free(fb);
        assert(nvkms.base.refs == 0);
    }
    assert(kms_depth == 0 && kms_enter_calls == kms_exit_calls);
}
'''


class ImportedFramebufferTest(unittest.TestCase):
    def test_registration_and_plane_eligibility(self):
        source = DRIVER.read_text()
        callbacks = [extract_block(source, "struct nv_rs_drm_fb {", "\n};"),
                     extract_block(source, "static bool nv_rs_has_window(", "\n}"),
                     extract_block(source, "static bool nv_rs_import_scannable(", "\n}"),
                     extract_block(source, "static int nv_rs_drm_resolve_fb_layout(", "\n}"),
                     extract_block(source, "static struct drm_framebuffer *nv_rs_fb_create(", "\n}"),
                     extract_block(source, "static int nv_rs_plane_atomic_check(", "\n}")]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run([*cc_cmd(), "-std=gnu11", "-Wall", "-Werror",
                            f"-I{MODESET_INCLUDE}", f"-I{VM_TEST_INCLUDE}",
                            "-x", "c", "-", "-o", str(probe)],
                           input="\n".join([MOCK, *callbacks, CASES]), text=True, check=True)
            run_probe(probe, "drm_imported_framebuffer", cwd=directory)


if __name__ == "__main__":
    unittest.main()
