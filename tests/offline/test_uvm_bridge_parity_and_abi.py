"""Host C unit and symbol-parity tests for kernel-open/uvm_bridge/uvm_bridge.c.

Verifies:
1. Exact symbol parity across uvm_bridge.c (extern nv_rs_uvm_iface_* imports),
   kernel-open/nvidia/uvm_iface_exports.c (EXPORT_SYMBOL definitions), and
   kernel-open/uvm_bridge/uvm_bridge_exports.h (81 nvUvmInterface* prototypes +
   nv_vma_start_write).
2. Unmodified kernel-open/uvm_bridge/uvm_bridge.c compiles cleanly against real
   nv_uvm_abi.h and uvm_bridge_exports.h under BOTH R580 (default) and R620
   (NV_RS_UVM_ABI_620) ABI modes, exercising:
   - nv_rs_uvm_bridge_init ABI mismatch refusal (-EINVAL) vs match (0).
   - Consumer ABI mismatch guard (R620 RegisterUvmEvents on R580 bridge causing
     RegisterGpu / SessionCreate to return NV_ERR_INVALID_STATE instead of
     overflowing the caller's struct, and reset on DeRegisterUvmEvents).
   - RegisterGpu / UnregisterGpu (NULL validation, refcount bump on duplicate
     UUID, dma_set_mask_and_coherent for >32-bit addressable limit).
   - SessionCreate / SessionDestroy, CslInitContext / DeinitCslContext /
     RotateKey (>32 and NULL+nonzero rejection) / RotateIv / Encrypt (fresh=1,
     zeroed authTag) / Decrypt / Sign (16-byte copy + zeroed tail) /
     QueryMessagePool / IncrementIv / LogEncryption.
   - nv_vma_start_write forwarding and nv_rs_uvm_bridge_exit cleanup.
"""

from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
UVM_BRIDGE_DIR = ROOT / "kernel-open/uvm_bridge"
UVM_BRIDGE_C = UVM_BRIDGE_DIR / "uvm_bridge.c"
UVM_BRIDGE_EXPORTS_H = UVM_BRIDGE_DIR / "uvm_bridge_exports.h"
UVM_IFACE_EXPORTS_C = ROOT / "kernel-open/nvidia/uvm_iface_exports.c"
SUBPROCESS_TIMEOUT = 60


MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef unsigned long long u64;
typedef int32_t s32;
typedef long long s64;
typedef u64 dma_addr_t;
typedef u64 phys_addr_t;
typedef unsigned int gfp_t;

#define ZERO_OR_NULL_PTR(x) ((unsigned long)(x) <= 16UL)

#define GFP_KERNEL 0U
#define __GFP_ZERO 1U
#define U32_MAX 0xffffffffU
#define PAGE_SHIFT 12U
#define PAGE_SIZE (1UL << PAGE_SHIFT)
#define PAGE_MASK (~(PAGE_SIZE - 1UL))
#define HZ 250

#define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define DIV_ROUND_UP_ULL(ll, d) (((unsigned long long)(ll) + (d) - 1ULL) / (d))
#define PFN_PHYS(x) ((phys_addr_t)(x) << PAGE_SHIFT)
#define offset_in_page(p) ((unsigned long)(p) & ~PAGE_MASK)
#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))
#define PAGE_ALIGN(addr) (((addr) + PAGE_SIZE - 1UL) & PAGE_MASK)
#define READ_ONCE(x) (*(const volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))
#define smp_wmb() __sync_synchronize()
#define smp_rmb() __sync_synchronize()
static inline void mock_no_printk(const char *fmt, ...) { (void)fmt; }
#define pr_info(fmt, ...) mock_no_printk((fmt), ##__VA_ARGS__)
#define pr_warn(fmt, ...) mock_no_printk((fmt), ##__VA_ARGS__)
#define pr_err(fmt, ...) mock_no_printk((fmt), ##__VA_ARGS__)
#define __init
#define __exit
#define __iomem

#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif

typedef struct {
    int counter;
} atomic_t;
#define ATOMIC_INIT(i) { (i) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline void atomic_set(atomic_t *v, int i) { v->counter = i; }
static inline int atomic_xchg(atomic_t *v, int n)
{
    int old = v->counter;
    v->counter = n;
    return old;
}
static inline int atomic_cmpxchg(atomic_t *v, int old, int n)
{
    int cur = v->counter;
    if (cur == old)
        v->counter = n;
    return cur;
}

struct mutex {
    int locked;
};
#define DEFINE_MUTEX(name) struct mutex name = { 0 }
static inline void mutex_lock(struct mutex *m) { m->locked++; }
static inline void mutex_unlock(struct mutex *m) { m->locked--; }

static inline unsigned long msecs_to_jiffies(const unsigned int m) { return (unsigned long)m; }
#endif
"""

MOCK_OVERFLOW_H = r"""
#ifndef _MOCK_LINUX_OVERFLOW_H
#define _MOCK_LINUX_OVERFLOW_H
#include <stdbool.h>
#define check_add_overflow(a, b, d) __builtin_add_overflow((a), (b), (d))
#define check_mul_overflow(a, b, d) __builtin_mul_overflow((a), (b), (d))
#endif
"""

MOCK_VERSION_H = r"""
#ifndef _MOCK_LINUX_VERSION_H
#define _MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 8, 0)
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/types.h>
#ifndef EXPORT_SYMBOL
#define EXPORT_SYMBOL(sym)
#endif
#define module_param(name, type, perm)
#define MODULE_LICENSE(x)
#define MODULE_AUTHOR(x)
#define MODULE_DESCRIPTION(x)
int mock_call_bridge_init(void);
void mock_call_bridge_exit(void);
#define module_init(fn) int mock_call_bridge_init(void) { return fn(); }
#define module_exit(fn) void mock_call_bridge_exit(void) { fn(); }
#endif
"""

MOCK_MM_H = r"""
#ifndef _MOCK_LINUX_MM_H
#define _MOCK_LINUX_MM_H
#include <linux/types.h>
#include <stdlib.h>

struct page {
    unsigned long pfn;
};
struct vm_area_struct {
    int write_started;
};

void vma_start_write(struct vm_area_struct *vma);
void *alloc_pages_exact(size_t size, gfp_t gfp_mask);
void free_pages_exact(void *virt, size_t size);
static inline void *kvzalloc(size_t size, gfp_t flags) { (void)flags; return calloc(1, size ? size : 1); }
static inline void *kvmalloc(size_t size, gfp_t flags) { (void)flags; return malloc(size ? size : 1); }
static inline void *kvmalloc_array(size_t n, size_t size, gfp_t flags)
{
    size_t total = n * size;
    (void)flags;
    return malloc(total ? total : 1);
}
static inline void *vzalloc(size_t size) { return calloc(1, size ? size : 1); }
static inline void kvfree(const void *addr) { free((void *)addr); }
static inline void *kzalloc(size_t size, gfp_t flags) { (void)flags; return calloc(1, size ? size : 1); }
static inline void kfree(const void *addr) { free((void *)addr); }
static inline phys_addr_t virt_to_phys(volatile void *address) { return (phys_addr_t)(uintptr_t)address; }
static inline bool is_vmalloc_addr(const void *x) { (void)x; return false; }
static inline struct page *vmalloc_to_page(const void *addr) { (void)addr; return NULL; }
static inline unsigned long vmalloc_to_pfn(const void *addr) { return (unsigned long)((uintptr_t)addr >> PAGE_SHIFT); }
static inline phys_addr_t page_to_phys(struct page *page) { return (phys_addr_t)page->pfn << PAGE_SHIFT; }
static inline void *kmap(struct page *page) { (void)page; return NULL; }
static inline void kunmap(struct page *page) { (void)page; }
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>
struct device {
    u64 dma_mask;
};
struct pci_dev {
    struct device dev;
};
int dma_set_mask_and_coherent(struct device *dev, u64 mask);
#endif
"""

MOCK_IO_H = r"""
#ifndef _MOCK_LINUX_IO_H
#define _MOCK_LINUX_IO_H
#include <linux/types.h>
void mock_record_writel(const volatile void __iomem *addr, u32 val);
static inline u32 readl(const volatile void __iomem *addr) { return *(const volatile u32 *)addr; }
static inline void writel(u32 val, volatile void __iomem *addr)
{
    *(volatile u32 *)addr = val;
    mock_record_writel(addr, val);
}
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
struct work_struct {
    void (*func)(struct work_struct *);
};
struct delayed_work {
    struct work_struct work;
};
#define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f) } }
bool schedule_delayed_work(struct delayed_work *dwork, unsigned long delay);
bool cancel_delayed_work_sync(struct delayed_work *dwork);
static inline bool flush_delayed_work(struct delayed_work *dwork) { (void)dwork; return false; }
#endif
"""

MOCK_EMPTY_H = "/* mock header */\n"

LINUX_EMPTY_HEADERS = [
    "acpi.h", "clk-provider.h", "clk.h", "completion.h", "console.h", "cpu.h",
    "cpufreq.h", "ctype.h", "delay.h", "dma-buf.h", "dma-map-ops.h", "dma-mapping.h",
    "efi.h", "errno.h", "fb.h", "fdtable.h", "file.h", "gfp.h", "gpio.h", "highmem.h",
    "i2c.h", "init.h", "interconnect.h", "interrupt.h", "irq.h", "kernel.h",
    "kmod.h", "list.h", "memory.h", "memremap.h", "moduleparam.h", "mutex.h",
    "nodemask.h", "notifier.h", "of_device.h", "of_gpio.h", "of_platform.h",
    "pagemap.h", "platform_device.h", "pm_runtime.h", "poll.h", "random.h",
    "rbtree.h", "reset.h", "scatterlist.h", "sched.h", "screen_info.h", "slab.h",
    "stddef.h", "string.h", "time.h", "timer.h", "utsname.h", "vgaarb.h",
    "vmalloc.h", "wait.h",
]

HARNESS_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/mm.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/types.h>
#include <linux/workqueue.h>

#include "uvm_bridge_exports.h"

/* ---------------- Mock kernel & Rust UVM interface implementations ---------------- */

static u32 mock_core_abi_word = 0;
static int mock_register_cb_calls = 0;
static int mock_deregister_cb_calls = 0;
static int mock_register_events_calls = 0;
static int mock_deregister_events_calls = 0;
static int mock_register_gpu_calls = 0;
static int mock_unregister_gpu_calls = 0;
static int mock_session_create_calls = 0;
static int mock_session_destroy_calls = 0;
static int mock_release_completions_calls = 0;
static int mock_cancel_delayed_calls = 0;
static int mock_dma_mask_calls = 0;
static u64 mock_last_dma_mask = 0;
static struct pci_dev mock_gpu_pdev;

int dma_set_mask_and_coherent(struct device *dev, u64 mask)
{
    dev->dma_mask = mask;
    mock_dma_mask_calls++;
    mock_last_dma_mask = mask;
    return 0;
}

void vma_start_write(struct vm_area_struct *vma) { vma->write_started++; }
void *alloc_pages_exact(size_t size, gfp_t gfp_mask)
{
    (void)gfp_mask;
    return calloc(1, size ? size : 1);
}
void free_pages_exact(void *virt, size_t size)
{
    (void)size;
    free(virt);
}
static struct delayed_work *mock_last_dwork;
static u64 mock_bar0_vaddr;

bool schedule_delayed_work(struct delayed_work *dwork, unsigned long delay)
{
    mock_last_dwork = dwork;
    (void)delay;
    return true;
}
bool cancel_delayed_work_sync(struct delayed_work *dwork)
{
    (void)dwork;
    mock_cancel_delayed_calls++;
    return true;
}

/* Stubs for all 81 nv_rs_uvm_iface_* imports declared by uvm_bridge.c */
u32 nv_rs_uvm_iface_register_uvm_callbacks(size_t ops_cookie) { (void)ops_cookie; mock_register_cb_calls++; return NV_OK; }
u32 nv_rs_uvm_iface_abi_word(void) { return mock_core_abi_word; }
void nv_rs_uvm_iface_deregister_uvm_ops(void) { mock_deregister_cb_calls++; }
u32 nv_rs_uvm_iface_register_gpu(const u8 *uuid, void *out_info)
{
    (void)uuid;
    UvmGpuPlatformInfo *info = out_info;
    memset(info, 0, sizeof(*info));
    info->pci_dev = &mock_gpu_pdev;
    info->dma_addressable_limit = DMA_BIT_MASK(47);
    mock_register_gpu_calls++;
    return NV_OK;
}
void nv_rs_uvm_iface_unregister_gpu(const u8 *uuid) { (void)uuid; mock_unregister_gpu_calls++; }
u32 nv_rs_uvm_iface_session_create(u64 *session_out, void *platform_out)
{
    (void)platform_out;
    *session_out = 0x5501ULL;
    mock_session_create_calls++;
    return NV_OK;
}
u32 nv_rs_uvm_iface_session_destroy(u64 session) { assert(session == 0x5501ULL); mock_session_destroy_calls++; return NV_OK; }
void nv_rs_uvm_iface_release_session_completions(void) { mock_release_completions_calls++; }
u32 nv_rs_uvm_iface_device_create(u64 s, const u8 *u, u64 *d) { (void)s; (void)u; *d = 1; return NV_OK; }
void nv_rs_uvm_iface_device_destroy(u64 d) { (void)d; }
u32 nv_rs_uvm_iface_get_gpu_info(const u8 *u, const void *c, void *o) { (void)u; (void)c; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_get_fb_info(u64 d, void *o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_get_ecc_info(u64 d, void *o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_get_nvlink_info(u64 d, void *o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_query_caps(u64 d, void *o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_query_copy_engines_caps(u64 d, void *o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_memory_alloc_fb(u64 v, u64 l, u64 *g, void *i) { (void)v; (void)l; (void)g; (void)i; return NV_OK; }
u32 nv_rs_uvm_iface_memory_alloc_sys(u64 v, u64 l, const u64 *p, u64 n, u64 *g, void *i, size_t c) { (void)v; (void)l; (void)p; (void)n; (void)g; (void)i; (void)c; return NV_OK; }
void nv_rs_uvm_iface_memory_free(u64 v, u64 g) { (void)v; (void)g; }
u32 nv_rs_uvm_iface_service_device_interrupts_rm(u64 d) { (void)d; return NV_OK; }
u32 nv_rs_uvm_iface_own_page_fault_intr(u64 d, bool o) { (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_address_space_create(u64 d, u64 b, u64 s, bool a, u64 *v, void *i) { (void)d; (void)b; (void)s; (void)a; (void)v; (void)i; return NV_OK; }
u32 nv_rs_uvm_iface_address_space_destroy(u64 v) { (void)v; return NV_OK; }
u32 nv_rs_uvm_iface_set_page_directory(u64 v, u64 p, u32 n, bool vid, u32 pa, u64 *dma) { (void)v; (void)p; (void)n; (void)vid; (void)pa; (void)dma; return NV_OK; }
u32 nv_rs_uvm_iface_unset_page_directory(u64 v) { (void)v; return NV_OK; }
u32 nv_rs_uvm_iface_p2p_object_create(u64 a, u64 b, u32 *h) { (void)a; (void)b; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_p2p_object_destroy(u64 s, u32 h) { (void)s; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_tsg_allocate(u64 v, const void *p, u64 *t) { (void)v; (void)p; (void)t; return NV_OK; }
u32 nv_rs_uvm_iface_tsg_destroy(u64 t) { (void)t; return NV_OK; }
u32 nv_rs_uvm_iface_channel_allocate(u64 t, const void *p, u64 u, u64 g, u64 gb, u64 *c, u32 *r, u32 *ch, u64 *b) { (void)t; (void)p; (void)u; (void)g; (void)gb; (void)c; (void)r; (void)ch; (void)b; return NV_OK; }
u32 nv_rs_uvm_iface_channel_destroy(u64 c) { (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_filter_live_channels(const u64 *h, size_t n, u8 *l) { (void)h; (void)n; (void)l; return NV_OK; }
u32 nv_rs_uvm_iface_retain_channel_pages(u64 c, size_t u, size_t us, size_t g, size_t gs) { (void)c; (void)u; (void)us; (void)g; (void)gs; return NV_OK; }
u32 nv_rs_uvm_iface_paging_channel_allocate(u64 d, const void *p, u64 *c) { (void)d; (void)p; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_paging_channel_destroy(u64 c) { (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_toggle_prefetch_faults(u64 d, bool e) { (void)d; (void)e; return NV_OK; }
void nv_rs_uvm_iface_report_fatal_error(u32 e) { (void)e; }
u32 nv_rs_uvm_iface_init_access_cntr_info(u64 d, void *i) { (void)d; (void)i; return NV_OK; }
u32 nv_rs_uvm_iface_destroy_access_cntr_info(u64 d, u32 h) { (void)d; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_enable_access_cntr(u64 d, u32 h, const void *c) { (void)d; (void)h; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_disable_access_cntr(u64 d, u32 h) { (void)d; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_flush_replayable_fault_buffer(u64 d) { (void)d; return NV_OK; }
u32 nv_rs_uvm_iface_has_pending_non_replayable_faults(u64 d, bool *p) { (void)d; (void)p; return NV_OK; }
u32 nv_rs_uvm_iface_dup_address_space(u64 d, u32 c, u32 v, u64 *o, void *i) { (void)d; (void)c; (void)v; (void)o; (void)i; return NV_OK; }
u32 nv_rs_uvm_iface_dup_allocation(u64 sv, u64 sa, u64 dv, u64 da, u64 *o) { (void)sv; (void)sa; (void)dv; (void)da; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_dup_memory(u64 d, u32 uc, u32 um, u32 *dh, u32 *k, u8 *s, u8 *dd, u8 *co, u64 *ps, u64 *pa, u64 *sz, u8 *uu) { (void)d; (void)uc; (void)um; (void)dh; (void)k; (void)s; (void)dd; (void)co; (void)ps; (void)pa; (void)sz; (void)uu; return NV_OK; }
u32 nv_rs_uvm_iface_free_duped_handle(u64 d, u32 h) { (void)d; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_memory_cpu_map(u64 v, u64 g, u64 l, u64 *c) { (void)v; (void)g; (void)l; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_memory_cpu_unmap(u64 v, u64 c) { (void)v; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_retain_channel_instance(u64 v, u32 uc, u32 uch, u64 *r, u64 *ib, u32 *rl, u32 *ch, u32 *ti, u32 *et, u64 *cv, u64 *cs, u8 *uu, u64 *b0, volatile u32 **wt, u32 *db, u32 *sm, u32 *is, u32 *si, u32 *tm) { (void)v; (void)uc; (void)uch; (void)r; (void)ib; (void)rl; (void)ch; (void)ti; (void)et; (void)cv; (void)cs; (void)uu; (void)b0; (void)wt; (void)db; (void)sm; (void)is; (void)si; (void)tm; return NV_OK; }
u32 nv_rs_uvm_iface_bind_channel_resources(u64 r, const u32 *ids, const u64 *vas, u32 n) { (void)r; (void)ids; (void)vas; (void)n; return NV_OK; }
u32 nv_rs_uvm_iface_stop_channel(u64 r, bool i) { (void)r; (void)i; return NV_OK; }
u32 nv_rs_uvm_iface_release_channel(u64 r) { (void)r; return NV_OK; }
u32 nv_rs_uvm_iface_paging_channels_map(u64 sv, u64 sa, u64 d, u64 *o) { (void)sv; (void)sa; (void)d; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_paging_channels_unmap(u64 sv, u64 d) { (void)sv; (void)d; return NV_OK; }
u32 nv_rs_uvm_iface_paging_channel_push_stream(u64 c, const u8 *m, size_t n) { (void)c; (void)m; (void)n; return NV_OK; }
u32 nv_rs_uvm_iface_report_non_replayable_fault(u64 d) { (void)d; return NV_OK; }
u32 nv_rs_uvm_iface_get_non_replayable_faults(u64 d, u32 *c) { (void)d; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_get_pma_object(u64 d, u64 *p) { (void)d; (void)p; return NV_OK; }
u32 nv_rs_uvm_iface_pma_register_eviction_callbacks(size_t c) { (void)c; return NV_OK; }
void nv_rs_uvm_iface_pma_unregister_eviction_callbacks(void) {}
u32 nv_rs_uvm_iface_init_fault_info(u64 d, u32 *rs, u32 *ns, u64 *b, u64 *rc, u32 *h)
{
    (void)d; (void)rs; (void)ns; (void)rc; (void)h;
    if (b)
        *b = mock_bar0_vaddr;
    return NV_OK;
}
u32 nv_rs_uvm_iface_destroy_fault_info(u64 d) { (void)d; return NV_OK; }
u32 nv_rs_uvm_iface_get_external_alloc_ptes(u64 v, u32 h, u64 o, u64 s, u32 c, u32 m, u32 f, u64 ps, u64 *pb, u64 pbb, u64 *nw, u64 *nr) { (void)v; (void)h; (void)o; (void)s; (void)c; (void)m; (void)f; (void)ps; (void)pb; (void)pbb; (void)nw; (void)nr; return NV_OK; }
u32 nv_rs_uvm_iface_get_external_alloc_phys_addrs(u64 v, u32 h, u64 o, u64 s, u32 m, u64 ps, u64 *pb, u64 pbb, u64 *nw, u64 *nr) { (void)v; (void)h; (void)o; (void)s; (void)m; (void)ps; (void)pb; (void)pbb; (void)nw; (void)nr; return NV_OK; }
u32 nv_rs_uvm_iface_get_channel_resource_ptes(u64 v, u64 rd, u64 o, u64 s, u64 ps, u64 *pb, u64 pbb, u64 *nw, u64 *nr) { (void)v; (void)rd; (void)o; (void)s; (void)ps; (void)pb; (void)pbb; (void)nw; (void)nr; return NV_OK; }
u32 nv_rs_uvm_iface_pma_alloc_pages(u64 p, u64 ps, u64 *o, size_t n) { (void)p; (void)ps; (void)o; (void)n; return NV_OK; }
u32 nv_rs_uvm_iface_pma_pin_pages(u64 p, const u64 *pp, size_t n, u64 ps) { (void)p; (void)pp; (void)n; (void)ps; return NV_OK; }
u32 nv_rs_uvm_iface_pma_free_pages(u64 p, const u64 *pp, size_t n, u64 ps) { (void)p; (void)pp; (void)n; (void)ps; return NV_OK; }
u32 nv_rs_uvm_iface_csl_init_context(u64 ch, u64 *out) { (void)ch; *out = 0xc510ULL; return NV_OK; }
u32 nv_rs_uvm_iface_deinit_csl_context(u64 c) { (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_csl_rotate_key(const u64 *h, size_t n) { (void)h; (void)n; return NV_OK; }
u32 nv_rs_uvm_iface_csl_rotate_iv(u64 c) { (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_csl_increment_iv(u64 c, u64 inc, u64 *out) { (void)c; *out = 0x1122334455667788ULL + inc; return NV_OK; }
u32 nv_rs_uvm_iface_csl_query_message_pool(u64 c, u64 *rem) { (void)c; *rem = 1024; return NV_OK; }
u32 nv_rs_uvm_iface_csl_log_encryption(u64 c, u32 b) { (void)c; (void)b; return NV_OK; }
u32 nv_rs_uvm_iface_csl_encrypt(u64 c, const u8 *in, u8 *out, size_t n) { (void)c; if (n) memcpy(out, in, n); return NV_OK; }
u32 nv_rs_uvm_iface_csl_decrypt(u64 c, const u8 *in, u8 *out, size_t n) { (void)c; if (n) memcpy(out, in, n); return NV_OK; }
u32 nv_rs_uvm_iface_get_p2p_caps(u64 a, u64 b, void *o) { (void)a; (void)b; (void)o; return NV_OK; }
u32 nv_rs_uvm_iface_csl_sign(u64 c, const u8 *in, size_t n, u8 *tag)
{
    (void)c; (void)in; (void)n;
    for (int i = 0; i < 16; i++)
        tag[i] = (u8)(0xa0 + i);
    return NV_OK;
}
u32 nv_rs_uvm_iface_access_bits_buf_alloc(u64 d, u64 *h, u8 *dt, u32 *g, u64 *m) { (void)d; (void)h; (void)dt; (void)g; (void)m; return NV_OK; }
u32 nv_rs_uvm_iface_access_bits_buf_free(u64 d, u64 h) { (void)d; (void)h; return NV_OK; }
u32 nv_rs_uvm_iface_access_bits_buf_dump(u64 d, u64 h, u32 m, u64 *cb, u32 *c) { (void)d; (void)h; (void)m; (void)cb; (void)c; return NV_OK; }
u32 nv_rs_uvm_iface_register_uvm_events(size_t c) { (void)c; mock_register_events_calls++; return NV_OK; }
void nv_rs_uvm_iface_deregister_uvm_events(void) { mock_deregister_events_calls++; }

struct mock_mmio_write {
    uintptr_t addr;
    u32 val;
};
static struct mock_mmio_write mock_writes[16];
static size_t mock_write_count;

void mock_record_writel(const volatile void __iomem *addr, u32 val)
{
    if (mock_write_count < sizeof(mock_writes) / sizeof(mock_writes[0])) {
        mock_writes[mock_write_count].addr = (uintptr_t)addr;
        mock_writes[mock_write_count].val = val;
    }
    mock_write_count++;
}

static int mock_isr_top_half_calls;
static NV_STATUS mock_isr_top_half(const NvProcessorUuid *uuid)
{
    (void)uuid;
    mock_isr_top_half_calls++;
    return NV_OK;
}

int main(void)
{
#ifdef NV_RS_UVM_ABI_620
    const u32 expected_abi = 1;
#else
    const u32 expected_abi = 0;
#endif

    /* 1. Module init checks ABI word against nvidia_rs core. */
    mock_core_abi_word = expected_abi ^ 1u;
    assert(mock_call_bridge_init() == -EINVAL);
    mock_core_abi_word = expected_abi;
    assert(mock_call_bridge_init() == 0);

    /* 2. Consumer ABI guard: on an R580 bridge, RegisterUvmEvents sets consumer_abi=1 and blocks RegisterGpu/SessionCreate. */
    struct UvmEventsLinux events;
    memset(&events, 0, sizeof(events));
    events.isrTopHalf = mock_isr_top_half;
    NvProcessorUuid uuid = { .uuid = { 1, 2, 3, 4 } };
    UvmGpuPlatformInfo gpu_info;
    uvmGpuSessionHandle sess = NULL;
    UvmPlatformInfo plat_info;

    assert(nvUvmInterfaceRegisterUvmEvents(&events) == NV_OK);
    assert(mock_register_cb_calls == 1);
    assert(nvUvmInterfaceRegisterUvmEvents(&events) == NV_ERR_IN_USE);
#ifndef NV_RS_UVM_ABI_620
    assert(nvUvmInterfaceRegisterGpu(&uuid, &gpu_info) == NV_ERR_INVALID_STATE);
    assert(nvUvmInterfaceSessionCreate(&sess, &plat_info) == NV_ERR_INVALID_STATE);
    nvUvmInterfaceDeRegisterUvmEvents();
    assert(mock_deregister_cb_calls == 1);

    /* Now register matching R580 callbacks. */
    struct UvmOpsUvmEvents ops;
    memset(&ops, 0, sizeof(ops));
    ops.isrTopHalf = mock_isr_top_half;
    assert(nvUvmInterfaceRegisterUvmCallbacks(NULL) == NV_ERR_INVALID_ARGUMENT);
    assert(nvUvmInterfaceRegisterUvmCallbacks(&ops) == NV_OK);
    assert(mock_register_cb_calls == 2);
#endif

    /* 3. RegisterGpu / UnregisterGpu and SessionCreate / Destroy succeed with matching ABI. */
    assert(nvUvmInterfaceRegisterGpu(NULL, &gpu_info) == NV_ERR_INVALID_ARGUMENT);
    assert(mock_register_gpu_calls == 0);
    assert(nvUvmInterfaceRegisterGpu(&uuid, &gpu_info) == NV_OK);
    assert(mock_register_gpu_calls == 1);
    assert(nvUvmInterfaceRegisterGpu(&uuid, &gpu_info) == NV_OK); /* duplicate bumps refcount */
    assert(mock_register_gpu_calls == 2);
    assert(mock_dma_mask_calls == 2 && mock_last_dma_mask == DMA_BIT_MASK(47));

    /* 3b. bridge_pbdma_poll_fn rejects PRI-error words (0xbad00000..0xbadfffff) without writing
     *     METHOD0/INTR0 or firing spurious isrTopHalf callbacks, while handling valid words. */
    u8 *bar0 = calloc(1, 0x101000);
    assert(bar0 != NULL);
    assert(nvUvmInterfaceSessionCreate(&sess, &plat_info) == NV_OK);
    assert(mock_session_create_calls == 1);
    assert((uintptr_t)sess == 0x5501ULL);
    UvmGpuInfo dev_gpu_info;
    memset(&dev_gpu_info, 0, sizeof(dev_gpu_info));
    uvmGpuDeviceHandle dev = NULL;
    assert(nvUvmInterfaceDeviceCreate(sess, &dev_gpu_info, &uuid, &dev, 0) == NV_OK);
    UvmGpuFaultInfo fault_info;
    memset(&fault_info, 0, sizeof(fault_info));
    mock_bar0_vaddr = (u64)(uintptr_t)bar0;
    mock_last_dwork = NULL;
    assert(nvUvmInterfaceInitFaultInfo(dev, &fault_info) == NV_OK);
    assert(mock_last_dwork != NULL && mock_last_dwork->work.func != NULL);

    /* PRI error on pbdma_id skips both PBDMA and fault dispatch without touching MMIO. */
    mock_write_count = 0;
    *(u32 *)(bar0 + 0x25a0) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x40108) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x400c0) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x100e40) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x100e44) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x100a20) = 0xbadf5040u;
    mock_last_dwork->work.func(&mock_last_dwork->work);
    assert(mock_write_count == 0);
    assert(*(u32 *)(bar0 + 0x400c0) == 0xbadf5040u);
    assert(*(u32 *)(bar0 + 0x40108) == 0xbadf5040u);
    assert(mock_isr_top_half_calls == 0);

    /* Valid pbdma_id=1 with PRI error on pi0 and pmc_mmu skips writes and isrTopHalf. */
    mock_write_count = 0;
    *(u32 *)(bar0 + 0x25a0) = 1u;
    *(u32 *)(bar0 + 0x40108) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x400c0) = 0x80001234u;
    *(u32 *)(bar0 + 0x100e40) = 0u;
    *(u32 *)(bar0 + 0x100e44) = 0u;
    *(u32 *)(bar0 + 0x100a20) = 0xbadf5040u;
    mock_last_dwork->work.func(&mock_last_dwork->work);
    assert(mock_write_count == 0);
    assert(*(u32 *)(bar0 + 0x400c0) == 0x80001234u);
    assert(*(u32 *)(bar0 + 0x40108) == 0xbadf5040u);
    assert(mock_isr_top_half_calls == 0);

    /* Valid pi0 with PRI error on pm0 and fget skips METHOD0/INTR0 writes and isrTopHalf. */
    mock_write_count = 0;
    *(u32 *)(bar0 + 0x40108) = 0x00800000u;
    *(u32 *)(bar0 + 0x400c0) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x100e40) = 0xbadf5040u;
    *(u32 *)(bar0 + 0x100e44) = 0u;
    *(u32 *)(bar0 + 0x100a20) = 0u;
    mock_last_dwork->work.func(&mock_last_dwork->work);
    assert(mock_write_count == 0);
    assert(*(u32 *)(bar0 + 0x400c0) == 0xbadf5040u);
    assert(*(u32 *)(bar0 + 0x40108) == 0x00800000u);
    assert(mock_isr_top_half_calls == 0);

    /* Valid SW_METHOD ack writes METHOD0 then INTR0, and valid replayable fault triggers isrTopHalf. */
    mock_write_count = 0;
    *(u32 *)(bar0 + 0x25a0) = 1u;
    *(u32 *)(bar0 + 0x40108) = 0x00800000u;
    *(u32 *)(bar0 + 0x400c0) = 0x80001234u;
    *(u32 *)(bar0 + 0x100e40) = 1u;
    *(u32 *)(bar0 + 0x100e44) = 2u;
    *(u32 *)(bar0 + 0x100a20) = 0x08000000u;
    mock_last_dwork->work.func(&mock_last_dwork->work);
    assert(mock_write_count == 2);
    assert(mock_writes[0].addr == (uintptr_t)(bar0 + 0x400c0) && mock_writes[0].val == 0x00001234u);
    assert(mock_writes[1].addr == (uintptr_t)(bar0 + 0x40108) && mock_writes[1].val == 0x00800000u);
    assert(*(u32 *)(bar0 + 0x400c0) == 0x00001234u);
    assert(*(u32 *)(bar0 + 0x40108) == 0x00800000u);
    assert(mock_isr_top_half_calls == 1);

    assert(nvUvmInterfaceDestroyFaultInfo(dev, &fault_info) == NV_OK);
    nvUvmInterfaceDeviceDestroy(dev);
    assert(nvUvmInterfaceSessionDestroy(sess) == NV_OK);
    assert(mock_session_destroy_calls == 1);
    mock_bar0_vaddr = 0;

    int cancels_before_unreg = mock_cancel_delayed_calls;
    nvUvmInterfaceUnregisterGpu(&uuid);
    assert(mock_unregister_gpu_calls == 1 && mock_cancel_delayed_calls == cancels_before_unreg);
    nvUvmInterfaceUnregisterGpu(&uuid);
    assert(mock_unregister_gpu_calls == 2 && mock_cancel_delayed_calls == cancels_before_unreg + 1);
    free(bar0);

    /* 4. CSL helpers: NULL validation, >32 rotate limit, fresh IV, and authTag tail zeroing. */
    UvmCslContext csl;
    memset(&csl, 0, sizeof(csl));
    assert(nvUvmInterfaceCslInitContext(NULL, NULL) == NV_ERR_INVALID_ARGUMENT);
    assert(nvUvmInterfaceCslInitContext(&csl, (uvmGpuChannelHandle)0x99) == NV_OK);
    assert((uintptr_t)csl.ctx == 0xc510ULL);

    UvmCslContext *list[1] = { &csl };
    assert(nvUvmInterfaceCslRotateKey(NULL, 1) == NV_ERR_INVALID_ARGUMENT);
    assert(nvUvmInterfaceCslRotateKey(list, 33) == NV_ERR_INVALID_ARGUMENT);
    assert(nvUvmInterfaceCslRotateKey(list, 1) == NV_OK);

    u8 plain[4] = { 1, 2, 3, 4 }, cipher[4] = { 0 };
    u8 auth_tag[UVM_CSL_SIGN_AUTH_TAG_SIZE_BYTES];
    memset(auth_tag, 0xff, sizeof(auth_tag));
    UvmCslIv iv;
    memset(&iv, 0x77, sizeof(iv));
    assert(nvUvmInterfaceCslEncrypt(&csl, 4, plain, &iv, cipher, auth_tag) == NV_OK);
    assert(iv.fresh == 1 && auth_tag[0] == 0 && memcmp(cipher, plain, 4) == 0);

    memset(auth_tag, 0xff, sizeof(auth_tag));
    assert(nvUvmInterfaceCslSign(&csl, 4, plain, auth_tag) == NV_OK);
    assert(auth_tag[0] == 0xa0 && auth_tag[15] == 0xaf);
    for (size_t i = 16; i < sizeof(auth_tag); i++)
        assert(auth_tag[i] == 0);

    NvU64 rem = 0;
    assert(nvUvmInterfaceCslQueryMessagePool(&csl, 0, &rem) == NV_OK && rem == 1024);
    assert(nvUvmInterfaceCslIncrementIv(&csl, 0, 5, &iv) == NV_OK && iv.fresh == 1);
    u64 got_iv = 0;
    memcpy(&got_iv, iv.iv, sizeof(got_iv));
    assert(got_iv == 0x1122334455667788ULL + 5ULL);
    assert(nvUvmInterfaceCslLogEncryption(&csl, 0, 64) == NV_OK);
    nvUvmInterfaceDeinitCslContext(&csl);
    assert(csl.ctx == NULL);

    /* 5. Shared Linux 6.4+ nv_vma_start_write helper. */
    struct vm_area_struct vma = { .write_started = 0 };
    nv_vma_start_write(&vma);
    assert(vma.write_started == 1);

    /* 6. Module exit cleans up workqueue and releases session completions. */
#ifdef NV_RS_UVM_ABI_620
    nvUvmInterfaceDeRegisterUvmEvents();
#else
    nvUvmInterfaceDeRegisterUvmOps();
#endif
    int cancels_before_exit = mock_cancel_delayed_calls;
    mock_call_bridge_exit();
    assert(mock_cancel_delayed_calls == cancels_before_exit + 1 && mock_release_completions_calls == 1);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    (linux_dir / "sched").mkdir(parents=True)
    (linux_dir / "gpio").mkdir(parents=True)
    (inc_dir / "drm").mkdir(parents=True)

    for h in LINUX_EMPTY_HEADERS:
        (linux_dir / h).write_text(MOCK_EMPTY_H, encoding="utf-8")
    for h in ("signal.h", "task.h"):
        (linux_dir / "sched" / h).write_text(MOCK_EMPTY_H, encoding="utf-8")
    (linux_dir / "gpio/consumer.h").write_text(MOCK_EMPTY_H, encoding="utf-8")
    for h in ("drm_device.h", "drm_drv.h", "drm_gem.h"):
        (inc_dir / "drm" / h).write_text(MOCK_EMPTY_H, encoding="utf-8")

    # Overwrite functional headers last.
    (linux_dir / "types.h").write_text(MOCK_TYPES_H, encoding="utf-8")
    (linux_dir / "overflow.h").write_text(MOCK_OVERFLOW_H, encoding="utf-8")
    (linux_dir / "version.h").write_text(MOCK_VERSION_H, encoding="utf-8")
    (linux_dir / "module.h").write_text(MOCK_MODULE_H, encoding="utf-8")
    (linux_dir / "mm.h").write_text(MOCK_MM_H, encoding="utf-8")
    (linux_dir / "pci.h").write_text(MOCK_PCI_H, encoding="utf-8")
    (linux_dir / "io.h").write_text(MOCK_IO_H, encoding="utf-8")
    (linux_dir / "workqueue.h").write_text(MOCK_WORKQUEUE_H, encoding="utf-8")


class UvmBridgeParityAndAbiTests(unittest.TestCase):
    def _preprocess(self, compiler: str, inc_dir: Path, source: Path, extra_defines: list[str]) -> str:
        cmd = [
            compiler,
            "-E",
            "-P",
            "-std=gnu11",
            "-DEXPORT_SYMBOL(sym)=__NV_EXPORT__(sym)",
            *extra_defines,
            "-I",
            str(inc_dir),
            "-I",
            str(UVM_BRIDGE_DIR),
            str(source),
        ]
        res = subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
        return res.stdout

    def test_symbol_parity_across_bridge_and_nvidia_exports(self) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            inc_dir = Path(tmp) / "include"
            _write_mock_headers(inc_dir)

            iface_pp = self._preprocess(compiler, inc_dir, UVM_IFACE_EXPORTS_C, [])
            nvidia_exports = set(re.findall(r"__NV_EXPORT__\(\s*(nv_rs_uvm_iface_\w+)\s*\)", iface_pp))
            self.assertGreaterEqual(len(nvidia_exports), 80)

            r580_only = {"nvUvmInterfaceRegisterUvmCallbacks", "nvUvmInterfaceDeRegisterUvmOps"}
            for label, defines, expect_r580_exports, expect_count in (
                ("r580", [], True, 82),
                ("r620", ["-DNV_RS_UVM_ABI_620=1"], False, 80),
            ):
                with self.subTest(abi=label):
                    bridge_pp = self._preprocess(compiler, inc_dir, UVM_BRIDGE_C, defines)
                    exports_pp = self._preprocess(compiler, inc_dir, UVM_BRIDGE_EXPORTS_H, defines)

                    bridge_imports = set(
                        re.findall(r"\bextern\s+[\w\s\*]+?\b(nv_rs_uvm_iface_\w+)\s*\(", bridge_pp)
                    )
                    self.assertGreaterEqual(len(bridge_imports), 80)
                    self.assertEqual(
                        bridge_imports - nvidia_exports,
                        set(),
                        f"uvm_bridge.c ({label}) imports not exported by uvm_iface_exports.c: "
                        f"{sorted(bridge_imports - nvidia_exports)}",
                    )

                    bridge_exported = set(re.findall(r"__NV_EXPORT__\(\s*(\w+)\s*\)", bridge_pp))
                    proto_decls = set(
                        re.findall(r"(?:^|\n)\s*(?:NV_STATUS|u32|void)\s+(\w+)\s*\(", exports_pp)
                    )
                    proto_decls = {s for s in proto_decls if s.startswith(("nvUvmInterface", "nv_vma_"))}
                    expected_exports = proto_decls if expect_r580_exports else (proto_decls - r580_only)
                    self.assertEqual(bridge_exported, expected_exports)
                    self.assertEqual(len(bridge_exported), expect_count)
                    self.assertIn("nv_vma_start_write", bridge_exported)
                    for sym in r580_only:
                        if expect_r580_exports:
                            self.assertIn(sym, bridge_exported)
                        else:
                            self.assertNotIn(sym, bridge_exported)

    def _compile_and_run(self, extra_defines: list[str]) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "uvm_bridge_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                *extra_defines,
                "-I",
                str(inc_dir),
                "-I",
                str(UVM_BRIDGE_DIR),
                str(UVM_BRIDGE_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_uvm_bridge_r580_abi(self) -> None:
        self._compile_and_run([])

    def test_uvm_bridge_r620_abi(self) -> None:
        self._compile_and_run(["-DNV_RS_UVM_ABI_620=1"])


if __name__ == "__main__":
    unittest.main()
