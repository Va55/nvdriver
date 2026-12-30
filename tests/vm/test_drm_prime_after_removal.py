"""PRIME export and kernel vmap of a GEM object's memory: after the GPU's removal, and shared by two objects."""

import subprocess
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .cc_helper import cc_cmd, run_probe
    from .test_drm_wayland_syncobj import extract_function
else:
    from cc_helper import cc_cmd, run_probe
    from test_drm_wayland_syncobj import extract_function


DRIVER = Path(__file__).resolve().parents[2] / "kernel-open/nvidia-drm/nvidia_rs_drm.c"
MOCK = r'''
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef unsigned int pgprot_t;
#define __iomem
#define VM_MAP 4UL
#define PAGE_KERNEL 0U
#define pgprot_writecombine(prot) (prot)
#define pgprot_noncached(prot) (prot)
#define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, v) ((x) = (v))
#define cmpxchg(p, old, new) __sync_val_compare_and_swap((p), (old), (new))
#define ERR_PTR(error) ((void *)(intptr_t)(error))
enum { NV_RS_GEM_NVKMS, NV_RS_GEM_DMABUF, NV_RS_GEM_USERMEMORY };
struct page { int unused; };
struct sg_table { struct page **pages; unsigned int count; };
struct iosys_map { void *vaddr; };
static void iosys_map_set_vaddr(struct iosys_map *map, void *vaddr) { map->vaddr = vaddr; }
static void iosys_map_set_vaddr_iomem(struct iosys_map *map, void __iomem *io) { map->vaddr = io; }
struct mutex { int held; };
static void mutex_lock(struct mutex *lock) { assert(!lock->held); lock->held = 1; }
static void mutex_unlock(struct mutex *lock) { assert(lock->held); lock->held = 0; }
struct nv_rs_kms_device { int unused; };
struct nv_rs_kms_memory {
    bool is_vidmem, bar1_revoked, bar1_suspended;
    u64 bar1_phys, size;
    struct mutex bar1_lock;
    struct page **pages;
    u32 page_count, cpu_cache;
    void *kmap_addr;
};
struct nv_rs_drm_device { struct nv_rs_kms_device *kms_dev; struct mutex gem_lock; };
struct drm_device { int unused; };
struct drm_gem_object { struct drm_device *dev; };
struct nv_rs_gem_object {
    struct drm_gem_object base;
    int kind;
    struct nv_rs_drm_device *nv_dev;
    struct nv_rs_kms_memory *kms_mem;
    struct page **user_pages;
    unsigned long user_pages_count;
    bool is_fbdev_client, fbdev_vmap_revoked;
    struct mutex fbdev_vmap_lock;
    void __iomem *fbdev_bar1_io;
    int fbdev_vmap_active;
};
#define to_nv_gem(obj) ((struct nv_rs_gem_object *)(obj))
static int sections;
static struct nv_rs_kms_device *nv_rs_kms_enter(struct nv_rs_drm_device *nv_dev, int *idx) {
    *idx = 7;
    sections++;
    return nv_dev->kms_dev;
}
static void nv_rs_kms_exit(int idx) { assert(idx == 7); sections--; }
static struct sg_table table;
static struct sg_table *drm_prime_pages_to_sg(struct drm_device *dev, struct page **pages, unsigned int count) {
    assert(dev && pages && count);
    table = (struct sg_table) { pages, count };
    return &table;
}
/* no object here is an fbdev client's, whose video memory alone is mapped through BAR1 */
static void __iomem *ioremap_wc(u64 phys, u64 size) { (void)phys; (void)size; assert(0); return NULL; }
/* While `meanwhile` is set, another caller maps that object between this one's look at the cached mapping and its
 * own mapping. */
static struct nv_rs_gem_object *meanwhile;
static struct iosys_map meanwhile_map;
static int nv_rs_gem_vmap(struct drm_gem_object *obj, struct iosys_map *map);
static char mappings[4];
static int mapped, unmapped;
static void *vmap(struct page **pages, unsigned int count, unsigned long flags, pgprot_t prot) {
    struct nv_rs_gem_object *other = meanwhile;
    (void)prot;
    assert(sections && pages && count && flags == VM_MAP && mapped < 4);
    meanwhile = NULL;
    if (other) assert(!nv_rs_gem_vmap(&other->base, &meanwhile_map));
    return &mappings[mapped++];
}
static void *last_unmapped;
static void vunmap(void *addr) { assert(addr); last_unmapped = addr; unmapped++; }
'''
CASES = r'''
static void check(struct nv_rs_gem_object *gem, int pin, int table_error, int vmap) {
    struct iosys_map map = { 0 };
    struct sg_table *sgt;

    assert(nv_rs_gem_pin(&gem->base) == pin);
    sgt = nv_rs_gem_get_sg_table(&gem->base);
    if (table_error) {
        assert(sgt == ERR_PTR(table_error));
    } else {
        assert(sgt == &table);
        assert(table.pages == (gem->kms_mem ? gem->kms_mem->pages : gem->user_pages) && table.count == 2);
    }
    assert(nv_rs_gem_vmap(&gem->base, &map) == vmap);
    assert(!vmap == !!map.vaddr);
    assert(!sections && !gem->nv_dev->gem_lock.held);
}
int main(void) {
    struct page page[2], *pages[2] = { &page[0], &page[1] };
    struct nv_rs_kms_device kms = { 0 };
    struct nv_rs_drm_device nv = { .kms_dev = &kms };
    struct drm_device dev = { 0 };
    struct nv_rs_kms_memory sys = { .pages = pages, .page_count = 2 }, shared = sys, bare = { 0 };
    struct nv_rs_kms_memory vid = { .is_vidmem = true, .bar1_phys = 0x1000 };
    struct nv_rs_gem_object sysmem = { { &dev }, NV_RS_GEM_NVKMS, &nv, &sys };
    struct nv_rs_gem_object unbacked = { { &dev }, NV_RS_GEM_NVKMS, &nv, &bare };
    struct nv_rs_gem_object vidmem = { { &dev }, NV_RS_GEM_NVKMS, &nv, &vid };
    struct nv_rs_gem_object one = { { &dev }, NV_RS_GEM_NVKMS, &nv, &shared }, two = one;
    struct iosys_map map = { 0 };
    struct nv_rs_gem_object user = { { &dev }, NV_RS_GEM_USERMEMORY, &nv, NULL, pages, 2 };
    struct nv_rs_gem_object dmabuf = { { &dev }, NV_RS_GEM_DMABUF, &nv };

    check(&sysmem, 0, 0, 0);
    check(&unbacked, -EOPNOTSUPP, -EINVAL, -EINVAL);
    check(&vidmem, -EOPNOTSUPP, -EOPNOTSUPP, -EOPNOTSUPP);
    check(&user, 0, 0, -EINVAL);
    check(&dmabuf, -EINVAL, -EINVAL, -EINVAL);

    /* The removal has cleared the device: before its walk reaches an object, the object still holds its memory. */
    nv.kms_dev = NULL;
    check(&sysmem, 0, 0, 0);
    check(&unbacked, -ENODEV, -ENODEV, -ENODEV);
    check(&vidmem, -ENODEV, -ENODEV, -ENODEV);

    /* The walk keeps system memory with pages (disowned) and frees the rest. */
    unbacked.kms_mem = NULL;
    vidmem.kms_mem = NULL;
    check(&sysmem, 0, 0, 0);
    check(&unbacked, -ENODEV, -ENODEV, -ENODEV);
    check(&vidmem, -ENODEV, -ENODEV, -ENODEV);
    check(&user, 0, 0, -ENODEV);
    check(&dmabuf, -EINVAL, -EINVAL, -ENODEV);
    assert(mapped == 1 && !unmapped); /* one mapping for all of sysmem's calls */

    /* Two objects of one import token share the memory and map it for the first time at once: both get the mapping
     * that stays with the memory, and the other is unmapped. */
    meanwhile = &two;
    assert(!nv_rs_gem_vmap(&one.base, &map));
    assert(map.vaddr == shared.kmap_addr && meanwhile_map.vaddr == shared.kmap_addr);
    assert(mapped == 3 && unmapped == 1 && last_unmapped == &mappings[2]);
}
'''


class PrimeAfterRemovalTests(unittest.TestCase):
    def test_system_memory_outlives_the_device_and_is_mapped_once(self):
        source = DRIVER.read_text()
        functions = [extract_function(source, signature) for signature in (
            "static pgprot_t nv_rs_kms_pages_prot(",
            "static void *nv_rs_kms_pages_vmap(",
            "static struct nv_rs_kms_memory *nv_rs_gem_enter_memory(",
            "static int nv_rs_gem_pin(",
            "static struct sg_table *nv_rs_gem_get_sg_table(",
            "static int nv_rs_gem_vmap_locked(",
            "static int nv_rs_gem_vmap(",
        )]
        with tempfile.TemporaryDirectory() as directory:
            probe = Path(directory) / "probe"
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-x", "c", "-", "-o", str(probe)],
                           input="\n".join((MOCK, *functions, CASES)), text=True, check=True)
            run_probe(probe, "drm_prime_after_removal", cwd=directory)


if __name__ == "__main__":
    unittest.main()
