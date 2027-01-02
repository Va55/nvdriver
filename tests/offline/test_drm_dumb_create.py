#!/usr/bin/env python3
"""A userspace dumb buffer is mapped in BAR1 while another backing can still be chosen, and prefers the static window."""

import subprocess
import tempfile
import unittest
from pathlib import Path

from _compiler import cc_cmd
from _modeset_source import extract_function

DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"

MOCK = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
typedef uint8_t u8; typedef uint32_t u32; typedef uint64_t u64;
#define ALIGN(x, a) (((x) + (a) - 1) / (a) * (a))
#define PAGE_ALIGN(x) ALIGN(x, 4096)
#define DIV_ROUND_UP(x, y) (((x) + (y) - 1) / (y))
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095)
#define PTR_ERR(p) ((int)(intptr_t)(p))
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define NV_RS_KMS_ALLOC_FORCE_SYSMEM 1U
#define NV_RS_KMS_ALLOC_STATIC_BAR1 2U
#define to_nv_drm_dev(dev) (dev)
struct drm_file { void *filp; };
struct drm_device { int gone; };
#define nv_rs_drm_device drm_device
struct drm_mode_create_dumb { u32 width, height, bpp, handle, pitch; u64 size; };
struct drm_gem_object { int refs; };
struct nv_rs_kms_memory { u8 is_vidmem; };
struct nv_rs_gem_object { struct drm_gem_object base; struct nv_rs_kms_memory *kms_mem; };
static struct nv_rs_kms_memory mem;
static int live, in_section, maps;
static u32 last_flags;
static bool vidmem, static_full, bar1_full, no_memory, c97e;

static bool nv_rs_has_c97e_window(const struct drm_device *d) { (void)d; return c97e; }

static void *nv_rs_kms_enter(struct drm_device *d, int *idx) { *idx = 0; in_section++; return d->gone ? NULL : d; }
static void nv_rs_kms_exit(int idx) { (void)idx; in_section--; }
static int nv_rs_kms_mem_bar1(struct drm_device *d, struct nv_rs_kms_memory *m)
{ (void)d; (void)m; assert(in_section); maps++; return bar1_full ? -ENOMEM : 0; }
static struct nv_rs_gem_object *nv_rs_gem_create_nvkms(struct drm_device *d, u64 size, u8 bl, u8 comp, u32 flags)
{
	struct nv_rs_gem_object *g;

	(void)size; (void)bl; (void)comp;
	if (d->gone)
		return ERR_PTR(-ENODEV);
	last_flags = flags;
	if ((flags == NV_RS_KMS_ALLOC_STATIC_BAR1 && (static_full || !vidmem)) || (no_memory && !flags))
		return ERR_PTR(-ENOMEM);
	g = calloc(1, sizeof(*g));
	mem = (struct nv_rs_kms_memory){ .is_vidmem = vidmem && flags != NV_RS_KMS_ALLOC_FORCE_SYSMEM };
	g->kms_mem = &mem;
	g->base.refs = 1;
	live++;
	return g;
}
static void drm_gem_object_put(struct drm_gem_object *o) { if (--o->refs == 0) { live--; free(o); } }
static int drm_gem_handle_create(struct drm_file *f, struct drm_gem_object *o, u32 *h)
{ (void)f; o->refs++; *h = 1; return 0; }
"""

MAIN = r"""
static void check(bool user, bool vram, bool no_static, bool full, bool oom, int want_vidmem, int want_maps, u32 want_flags)
{
	struct drm_device d = {0};
	struct drm_file f = { .filp = user ? &d : NULL };
	struct drm_mode_create_dumb a = { .width = 64, .height = 64, .bpp = 32 };

	vidmem = vram; static_full = no_static; bar1_full = full; no_memory = oom; live = maps = 0;
	assert(nv_rs_dumb_create(&f, &d, &a) == 0);
	assert(live == 1 && in_section == 0);
	assert(mem.is_vidmem == want_vidmem && maps == want_maps && last_flags == want_flags);
}
int main(void)
{
	struct drm_device gone = { .gone = 1 };
	struct drm_file f = { .filp = &gone };
	struct drm_mode_create_dumb a = { .width = 64, .height = 64, .bpp = 32 };

	/* the static window has the mapping already */
	check(true, true, false, false, false, 1, 0, NV_RS_KMS_ALLOC_STATIC_BAR1);
	/* static window full or absent: any video memory, mapped at creation */
	check(true, true, true, false, false, 1, 1, 0);
	/* the dynamic window is full too: system memory, not a failing mmap */
	check(true, true, true, true, false, 0, 1, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
	/* system memory already */
	check(true, false, true, false, false, 0, 0, 0);
	/* a C97E window shows system memory only from the forced allocation */
	c97e = true;
	check(true, false, true, false, false, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
	check(true, true, true, false, false, 1, 1, 0);
	c97e = false;
	/* the plain allocation fails */
	check(true, true, true, false, true, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
	/* an in-kernel client that is not the fbdev one (stock divergence SD-241) */
	check(false, true, false, false, false, 0, 0, NV_RS_KMS_ALLOC_FORCE_SYSMEM);
	live = 0;
	assert(nv_rs_dumb_create(&f, &gone, &a) == -ENODEV && live == 0 && in_section == 0);
	return 0;
}
"""


class DumbCreateTests(unittest.TestCase):
    def test_backing_is_chosen_with_the_mapping(self):
        text = DRIVER.read_text()
        body = "".join(extract_function(text, sig) for sig in (
            "static struct nv_rs_gem_object *nv_rs_gem_create_user_dumb(", "static int nv_rs_dumb_create("))
        with tempfile.TemporaryDirectory() as tmp:
            src, exe = Path(tmp) / "dumb.c", Path(tmp) / "dumb"
            src.write_text(MOCK + body + MAIN)
            built = subprocess.run([*cc_cmd(), "-UNDEBUG", "-Wall", "-Wextra", "-Werror", "-o", exe, src],
                                   capture_output=True, text=True, timeout=60)
            self.assertEqual(built.returncode, 0, built.stderr)
            ran = subprocess.run([exe], capture_output=True, text=True, timeout=20)
            self.assertEqual(ran.returncode, 0, ran.stderr)


if __name__ == "__main__":
    unittest.main()
