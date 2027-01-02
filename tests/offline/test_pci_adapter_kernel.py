#!/usr/bin/env python3
"""Host C unit tests for kernel-open/nvidia/pci_adapter.c in non-fixture kernel mode.

Compiles the real, unmodified kernel-open/nvidia/pci_adapter.c WITHOUT
NV_RS_PCI_HOST_FIXTURE (with -DCONFIG_PM=1 -DCONFIG_64BIT=1 -DCONFIG_X86_64=1)
against the real kernel-open/nvidia/pci_adapter.h, sriov_reveal.h, and
kernel-open/common/nv_rs_trace_emit.h headers, verifying:

- BAR index resolution for 32-bit BAR0 (BAR1=1, BAR3=3) and 64-bit BAR0 (BAR1=2, BAR3=4)
- nv_rs_pci_open validation (-EPERM wrong driver, -ENODEV wrong vendor/class, -ENXIO tiny BAR0),
  DMA mask setup, and rollback on pci_enable_device_mem / pci_iomap failure
- Relaxed Ordering param callback (0..2 valid, >2 rejected), DEVCTL set/restore, deferred
  pending restore across release failure and nv_rs_pci_ro_exit()
- Runtime PM hold lifecycle (nv_rs_pci_pm_hold_acquire / release / retire_all),
  nv_rs_pci_pm_runtime_err_schedule / flush / stop, nv_rs_pci_power_get retry on
  -EACCES/-EINVAL recovery race, PM resume caller bypass, and nv_rs_pci_dev_pm_may_need_wake
- DMA width negotiation (negotiate_dma, dma_acquire -EBUSY mismatch, widen_dma monotonic
  upward-only streaming mask), suspend DMA revocation & generation counter
  (bus_master -EACCES while revoked, module pin, TRPND drain check, disable_for_gen -ESTALE,
  write32/call/store_u32_release_for_gen gating), and save_state_master_disabled
- Unbound FLR (nv_rs_pci_flr_unbound: bound -EBUSY, D3 without No_Soft_Reset -EOPNOTSUPP,
  GSP after-reset poll, PBUS_SW_SCRATCH30 reset witness set & cleanup)
- Retained removed DMA tracking (retain_removed_dma, drain_removed_dma, recover_retained
  blocking re-open with -EAGAIN until released)
- 64-bit kernel BAR0/BAR2/BAR1 & BAR1-WC MMIO paths (bar0_read64/write64/is_zero64/fill32/
  write_vram_ptes/write_sysmem_ptes, bar1_zero_wc/zero/wc_map/wc_read64/wc_read_block/
  wc_write64_batch/wc_zero64_batch, function_present, read_config32)
"""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
PCI_ADAPTER_C = ROOT / "kernel-open" / "nvidia" / "pci_adapter.c"
NVIDIA_INC = ROOT / "kernel-open" / "nvidia"
COMMON_INC = ROOT / "kernel-open" / "common"

sys.path.insert(0, str(ROOT / "tests" / "vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

MOCK_TYPES_H = """\
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int8_t s8;
typedef int16_t s16;
typedef int32_t s32;
typedef int64_t s64;
typedef uint64_t dma_addr_t;
typedef uint64_t phys_addr_t;
typedef uint64_t resource_size_t;
typedef unsigned int gfp_t;

#define __iomem
#if defined(__LP64__) || defined(_LP64) || defined(__x86_64__) || defined(__aarch64__)
#ifndef CONFIG_64BIT
#define CONFIG_64BIT 1
#endif
#endif
#if defined(__x86_64__)
#ifndef CONFIG_X86_64
#define CONFIG_X86_64 1
#endif
#elif defined(__aarch64__)
#ifndef CONFIG_ARM64
#define CONFIG_ARM64 1
#endif
#endif
#define GFP_KERNEL 0u
#define SZ_2M (2ULL << 20)
#define U16_MAX ((u16)0xffffu)
#define U32_MAX ((u32)0xffffffffu)
#define U64_MAX ((u64)0xffffffffffffffffULL)
#define BIT_ULL(nr) (1ULL << (nr))
#define DMA_BIT_MASK(n) (((n) == 64) ? ~0ULL : ((1ULL << (n)) - 1ULL))
#define min_t(type, x, y) ({ type __x = (x); type __y = (y); __x < __y ? __x : __y; })
#define IS_ENABLED(x) 0
#define WARN_ON_ONCE(cond) ({ bool __c = !!(cond); __c; })

#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_RELAXED)
#define WRITE_ONCE(x, val) __atomic_store_n(&(x), (val), __ATOMIC_RELAXED)
#define smp_wmb() __atomic_thread_fence(__ATOMIC_RELEASE)
#define smp_rmb() __atomic_thread_fence(__ATOMIC_ACQUIRE)
#define smp_mb__before_atomic() __atomic_thread_fence(__ATOMIC_SEQ_CST)
#define smp_mb__after_atomic() __atomic_thread_fence(__ATOMIC_SEQ_CST)
#define smp_load_acquire(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define smp_store_release(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define wmb() __asm__ __volatile__("" ::: "memory")

#ifndef container_of
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#endif

#define pr_info(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_warn(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_warn_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_dbg(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_info(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_warn(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_err(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)

int kstrtouint(const char *s, unsigned int base, unsigned int *res);
#endif
"""

MOCK_VERSION_H = """\
#ifndef _MOCK_LINUX_VERSION_H
#define _MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 8, 0)
#endif
"""

MOCK_UTSRELEASE_H = """\
#ifndef _MOCK_UTSRELEASE_H
#define _MOCK_UTSRELEASE_H
#define UTS_RELEASE "6.8.0-mock"
#endif
"""

MOCK_BITOPS_H = """\
#ifndef _MOCK_LINUX_BITOPS_H
#define _MOCK_LINUX_BITOPS_H
static inline int fls(unsigned int x) {
    return x ? (32 - __builtin_clz(x)) : 0;
}
static inline void clear_bit(int nr, volatile unsigned long *addr) {
    *addr &= ~(1UL << nr);
}
#endif
"""

MOCK_ATOMIC_H = """\
#ifndef _MOCK_LINUX_ATOMIC_H
#define _MOCK_LINUX_ATOMIC_H
#include <stdbool.h>
typedef struct { int counter; } atomic_t;
static inline int atomic_read(const atomic_t *v) { return __atomic_load_n(&v->counter, __ATOMIC_RELAXED); }
static inline void atomic_set(atomic_t *v, int i) { __atomic_store_n(&v->counter, i, __ATOMIC_RELAXED); }
static inline void atomic_inc(atomic_t *v) { __atomic_add_fetch(&v->counter, 1, __ATOMIC_SEQ_CST); }
#endif
"""

MOCK_KREF_H = """\
#ifndef _MOCK_LINUX_KREF_H
#define _MOCK_LINUX_KREF_H
#include <stdbool.h>
struct kref { int refcount; };
static inline void kref_init(struct kref *k) { k->refcount = 1; }
static inline void kref_get(struct kref *k) { k->refcount++; }
static inline bool kref_get_unless_zero(struct kref *k) {
    if (k->refcount == 0) return false;
    k->refcount++;
    return true;
}
static inline int kref_put(struct kref *k, void (*release)(struct kref *)) {
    if (--k->refcount == 0) {
        release(k);
        return 1;
    }
    return 0;
}
#endif
"""

MOCK_LIST_H = """\
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
#include <linux/types.h>
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h) {
    struct list_head *p = h->prev;
    h->prev = n; n->next = h; n->prev = p; p->next = n;
}
static inline void list_del_init(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
    e->next = e; e->prev = e;
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#define list_for_each_entry_safe(pos, n, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member), \
         n = container_of(pos->member.next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = n, n = container_of(n->member.next, __typeof__(*n), member))
#endif
"""

MOCK_MUTEX_H = """\
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
#include <assert.h>
extern int mock_active_mutex_locks;
struct mutex { int locked; };
#define DEFINE_MUTEX(n) struct mutex n = { 0 }
static inline void mutex_init(struct mutex *m) { m->locked = 0; }
static inline void mutex_lock(struct mutex *m) {
    assert(m->locked == 0);
    m->locked = 1;
    mock_active_mutex_locks++;
}
static inline bool mutex_trylock(struct mutex *m) {
    if (m->locked) return false;
    mutex_lock(m);
    return true;
}
static inline void mutex_unlock(struct mutex *m) {
    assert(m->locked == 1);
    assert(mock_active_mutex_locks > 0);
    m->locked = 0;
    mock_active_mutex_locks--;
}
#endif
"""

MOCK_SPINLOCK_H = """\
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
typedef struct { int locked; } spinlock_t;
typedef struct { int locked; } raw_spinlock_t;
#define DEFINE_SPINLOCK(n) spinlock_t n = { 0 }
static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
static inline void raw_spin_lock_init(raw_spinlock_t *l) { l->locked = 0; }
#define spin_lock_irqsave(l, flags) do { (flags) = 0; (l)->locked++; } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); (l)->locked--; } while (0)
#define raw_spin_lock_irqsave(l, flags) do { (flags) = 0; (l)->locked++; } while (0)
#define raw_spin_unlock_irqrestore(l, flags) do { (void)(flags); (l)->locked--; } while (0)
#endif
"""

MOCK_SCHED_H = """\
#ifndef _MOCK_LINUX_SCHED_H
#define _MOCK_LINUX_SCHED_H
struct task_struct { int id; };
extern struct task_struct *mock_current;
#define current (mock_current)
static inline void cond_resched(void) {}
#endif
"""

MOCK_WORKQUEUE_H = """\
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <stdbool.h>
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct { work_func_t func; bool queued; };
static inline void INIT_WORK(struct work_struct *w, work_func_t fn) { w->func = fn; w->queued = false; }
bool schedule_work(struct work_struct *w);
bool flush_work(struct work_struct *w);
bool cancel_work_sync(struct work_struct *w);
#endif
"""

MOCK_SLAB_H = """\
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <stdlib.h>
#include <linux/types.h>
static inline void *kzalloc(size_t size, gfp_t flags) { (void)flags; return calloc(1, size ? size : 1); }
static inline void kfree(const void *p) { free((void *)p); }
#endif
"""

MOCK_JIFFIES_H = """#ifndef _MOCK_LINUX_JIFFIES_H
#define _MOCK_LINUX_JIFFIES_H
#define jiffies 0UL
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#endif
"""

MOCK_DELAY_H = """\
#ifndef _MOCK_LINUX_DELAY_H
#define _MOCK_LINUX_DELAY_H
static inline void udelay(unsigned long us) { (void)us; }
static inline void msleep(unsigned int ms) { (void)ms; }
static inline void usleep_range(unsigned long lo, unsigned long hi) { (void)lo; (void)hi; }
#endif
"""

MOCK_IO_H = """\
#ifndef _MOCK_LINUX_IO_H
#define _MOCK_LINUX_IO_H
#include <linux/types.h>
u8 readb(const volatile void __iomem *addr);
void writeb(u8 val, volatile void __iomem *addr);
u32 readl(const volatile void __iomem *addr);
void writel(u32 val, volatile void __iomem *addr);
void writel_relaxed(u32 val, volatile void __iomem *addr);
u64 readq(const volatile void __iomem *addr);
void writeq(u64 val, volatile void __iomem *addr);
void writeq_relaxed(u64 val, volatile void __iomem *addr);
void memcpy_fromio(void *dst, const volatile void __iomem *src, size_t count);
void memcpy_toio(volatile void __iomem *dst, const void *src, size_t count);
void memset_io(volatile void __iomem *dst, int c, size_t count);
void __iomem *ioremap_wc(resource_size_t phys_addr, unsigned long size);
void iounmap(volatile void __iomem *addr);
#endif
"""

MOCK_MODULE_H = """\
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <stdbool.h>
struct module { int refcount; };
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
bool try_module_get(struct module *m);
void __module_get(struct module *m);
void module_put(struct module *m);
#endif
"""

MOCK_MODULEPARAM_H = """\
#ifndef _MOCK_LINUX_MODULEPARAM_H
#define _MOCK_LINUX_MODULEPARAM_H
#include <linux/types.h>
struct kernel_param;
struct kernel_param_ops {
    int (*set)(const char *val, const struct kernel_param *kp);
    int (*get)(char *buffer, const struct kernel_param *kp);
};
struct kernel_param {
    const char *name;
    const struct kernel_param_ops *ops;
    void *arg;
};
int param_get_uint(char *buffer, const struct kernel_param *kp);
#define module_param(name, type, perm) \
    void *mock_param_##name(void); \
    void *mock_param_##name(void) { return &(name); }
#define module_param_cb(name, ops, arg, perm) \
    const struct kernel_param_ops *mock_cb_ops_##name(void); \
    const struct kernel_param_ops *mock_cb_ops_##name(void) { return (ops); } \
    void *mock_cb_arg_##name(void); \
    void *mock_cb_arg_##name(void) { return (arg); }
#define MODULE_PARM_DESC(name, desc) \
    static const char __mock_desc_##name[] __attribute__((unused)) = (desc)
#endif
"""

MOCK_DMA_MAPPING_H = """\
#ifndef _MOCK_LINUX_DMA_MAPPING_H
#define _MOCK_LINUX_DMA_MAPPING_H
#include <linux/types.h>
struct device;
int dma_set_mask_and_coherent(struct device *dev, u64 mask);
int dma_set_mask(struct device *dev, u64 mask);
u64 dma_get_mask(struct device *dev);
int dma_set_max_seg_size(struct device *dev, unsigned int size);
#endif
"""

MOCK_PM_RUNTIME_H = """\
#ifndef _MOCK_LINUX_PM_RUNTIME_H
#define _MOCK_LINUX_PM_RUNTIME_H
#include <stdbool.h>
struct device;
bool pm_runtime_enabled(struct device *dev);
void pm_runtime_disable(struct device *dev);
void pm_runtime_enable(struct device *dev);
int pm_runtime_set_suspended(struct device *dev);
int pm_runtime_resume_and_get(struct device *dev);
void pm_runtime_get_noresume(struct device *dev);
void pm_runtime_put_noidle(struct device *dev);
void pm_runtime_mark_last_busy(struct device *dev);
int pm_runtime_put_autosuspend(struct device *dev);
int pm_runtime_get_if_active(struct device *dev);
#endif
"""

MOCK_VGAARB_H = """\
#ifndef _MOCK_LINUX_VGAARB_H
#define _MOCK_LINUX_VGAARB_H
struct pci_dev;
struct pci_dev *vga_default_device(void);
#endif
"""

MOCK_PCI_H = """\
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/atomic.h>
#include <linux/types.h>
#include <linux/list.h>

#define PCIBIOS_SUCCESSFUL 0
#define PCI_BASE_CLASS_DISPLAY 0x03u
#define PCI_COMMAND 0x04
#define PCI_COMMAND_MEMORY 0x0002
#define PCI_COMMAND_MASTER 0x0004
#define PCI_EXP_DEVCTL 0x08
#define PCI_EXP_DEVCTL_RELAX_EN 0x0010
#define PCI_EXP_DEVSTA 0x0a
#define PCI_EXP_DEVSTA_TRPND 0x0020
#define PCI_EXP_DEVCAP2 0x24
#define PCI_EXP_DEVCAP2_ATOMIC_ROUTE 0x00000040u
#define PCI_EXP_DEVCAP2_ATOMIC_COMP32 0x00000080u
#define PCI_EXP_DEVCAP2_ATOMIC_COMP64 0x00000100u
#define PCI_EXP_DEVCTL2 0x28
#define PCI_EXP_DEVCTL2_ATOMIC_REQ 0x0040u
#define PCI_EXP_DEVCTL2_ATOMIC_EGRESS_BLOCK 0x0080u
#define PCI_PM_CTRL 0x04
#define PCI_PM_CTRL_STATE_MASK 0x0003
#define PCI_PM_CTRL_NO_SOFT_RESET 0x0008
#define PCI_DEV_FLAGS_NO_RELAXED_ORDERING (1u << 11)
#define PCI_D0 0
#define PCI_D3hot 3
#define PCI_DEVFN(slot, func) ((((slot) & 0x1fu) << 3) | ((func) & 0x07u))

#define IORESOURCE_MEM      0x00000200UL
#define IORESOURCE_PREFETCH 0x00002000UL
#define IORESOURCE_MEM_64   0x00100000UL
#define IORESOURCE_UNSET    0x20000000UL
#define IORESOURCE_BUSY     0x80000000UL

struct resource {
    resource_size_t start;
    resource_size_t end;
    unsigned long flags;
    struct resource *parent;
    struct resource *child;
};
static inline resource_size_t resource_size(const struct resource *res) {
    return res->end >= res->start ? (res->end - res->start + 1) : 0;
}

struct bus_dma_region;
struct dma_map_ops;
struct iommu_domain;
struct device {
    const char *init_name;
    int lock_held;
    u64 dma_mask;
    u64 coherent_dma_mask;
    unsigned int max_seg_size;
    const struct bus_dma_region *dma_range_map;
    struct { atomic_t usage_count; } power;
};
struct pci_driver { const char *name; };
struct pci_host_bridge { bool preserve_config; };
struct pci_dev;
struct pci_bus {
    struct pci_dev *self;
    struct pci_host_bridge *host_bridge;
};
struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    struct pci_driver *driver;
    u16 vendor, device;
    u32 class;
    u32 dev_flags;
    bool is_physfn;
    bool is_pcie;
    bool disconnected;
    bool present;
    bool enabled;
    bool state_saved;
    int current_state;
    u8 pm_cap;
    u16 pci_command;
    u16 pcie_devctl;
    u16 pcie_devsta;
    u16 pmcsr;
    u32 saved_config_space[16];
    struct resource resource[12];
    int refcount;
};

static inline const char *pci_name(const struct pci_dev *p) { return p->dev.init_name; }
#define to_pci_dev(n) container_of(n, struct pci_dev, dev)
static inline unsigned long pci_resource_flags(const struct pci_dev *p, int bar) { return p->resource[bar].flags; }
static inline resource_size_t pci_resource_start(const struct pci_dev *p, int bar) { return p->resource[bar].start; }
static inline resource_size_t pci_resource_len(const struct pci_dev *p, int bar) {
    return p->resource[bar].flags ? resource_size(&p->resource[bar]) : 0;
}
static inline bool pci_is_pcie(const struct pci_dev *p) { return p->is_pcie; }
static inline bool pci_dev_is_disconnected(const struct pci_dev *p) { return p->disconnected; }
static inline bool pci_device_is_present(struct pci_dev *p) { return p->present && !p->disconnected; }
static inline bool pci_is_enabled(struct pci_dev *p) { return p->enabled; }
static inline struct pci_host_bridge *pci_find_host_bridge(struct pci_bus *bus) {
    return bus ? bus->host_bridge : NULL;
}

void device_lock(struct device *dev);
int device_trylock(struct device *dev);
void device_unlock(struct device *dev);

struct pci_dev *pci_dev_get(struct pci_dev *p);
void pci_dev_put(struct pci_dev *p);
int pci_enable_device_mem(struct pci_dev *p);
void pci_disable_device(struct pci_dev *p);
int pci_enable_atomic_ops_to_root(struct pci_dev *p, u32 comp_caps);
struct pci_dev *pci_upstream_bridge(struct pci_dev *p);
struct pci_dev *pcie_find_root_port(struct pci_dev *p);
int pci_request_region(struct pci_dev *p, int bar, const char *res_name);
void pci_release_region(struct pci_dev *p, int bar);
void __iomem *pci_iomap(struct pci_dev *p, int bar, unsigned long maxlen);
void __iomem *pci_iomap_range(struct pci_dev *p, int bar, unsigned long offset, unsigned long maxlen);
void pci_iounmap(struct pci_dev *p, void __iomem *addr);
void pci_set_master(struct pci_dev *p);
void pci_clear_master(struct pci_dev *p);
int pci_read_config_word(const struct pci_dev *p, int where, u16 *val);
int pci_write_config_word(struct pci_dev *p, int where, u16 val);
int pci_read_config_dword(const struct pci_dev *p, int where, u32 *val);
int pcie_capability_read_word(struct pci_dev *p, int pos, u16 *val);
int pcie_capability_read_dword(struct pci_dev *p, int pos, u32 *val);
int pcie_capability_set_word(struct pci_dev *p, int pos, u16 set);
int pcie_capability_clear_word(struct pci_dev *p, int pos, u16 clear);
int pci_save_state(struct pci_dev *p);
void pci_restore_state(struct pci_dev *p);
int pci_set_power_state(struct pci_dev *p, int state);
int pci_wait_for_pending_transaction(struct pci_dev *p);
int pcie_reset_flr(struct pci_dev *p, bool probe);
struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn);

/* ReBAR helpers */
u32 pci_rebar_get_possible_sizes(struct pci_dev *p, int bar);
int pci_rebar_bytes_to_size(u64 bytes);
int pci_resize_resource(struct pci_dev *p, int bar, int size);
void pci_release_resource(struct pci_dev *p, int bar);
int pci_assign_resource(struct pci_dev *p, int bar);
void pci_assign_unassigned_bus_resources(struct pci_bus *bus);
#endif
"""

MOCK_EMPTY_H = """\
#ifndef _MOCK_EMPTY_H
#define _MOCK_EMPTY_H
#endif
"""

MOCK_BUS_H = "#define BUS_NOTIFY_DEL_DEVICE 2\n#define BUS_NOTIFY_UNBOUND_DRIVER 6\n#define NOTIFY_DONE 0\nstruct bus_type { int unused; };\nstruct notifier_block { int (*notifier_call)(struct notifier_block *, unsigned long, void *); };\nextern struct bus_type pci_bus_type;\nint bus_register_notifier(struct bus_type *, struct notifier_block *);\nint bus_unregister_notifier(struct bus_type *, struct notifier_block *);\n"
MOCK_IOMMU_H = "struct device; struct iommu_domain;\nstatic inline struct iommu_domain *iommu_get_domain_for_dev(struct device *d) { (void)d; return NULL; }\nstatic inline bool device_iommu_mapped(struct device *d) { (void)d; return false; }\n"
MOCK_DMA_MAP_OPS_H = "struct device; struct dma_map_ops;\nstatic inline const struct dma_map_ops *get_dma_ops(struct device *d) { (void)d; return NULL; }\n"
MOCK_KTIME_H = "#include <linux/types.h>\nu64 ktime_get_ns(void);\n"

HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/atomic.h>
#include <linux/device/bus.h>
#include <linux/dma-mapping.h>
#include <linux/dma-map-ops.h>
#include <linux/io.h>
#include <linux/iommu.h>
#include <linux/ktime.h>
#include <linux/list.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/pci.h>
#include <linux/pm_runtime.h>
#include <linux/sched.h>
#include <linux/vgaarb.h>
#include <linux/workqueue.h>

#include "pci_adapter.h"
#include "pci_dma_retention.h"
#include "sriov_reveal.h"

extern void *mock_param_enable_resizable_bar(void);
extern const struct kernel_param_ops *mock_cb_ops_enable_pcie_relaxed_ordering(void);
extern void *mock_cb_arg_enable_pcie_relaxed_ordering(void);

struct module mock_this_module = { .refcount = 1 };
static struct task_struct g_task_main = { .id = 1 };
static struct task_struct g_task_rt = { .id = 2 };
static struct task_struct g_task_other = { .id = 3 };
struct task_struct *mock_current = &g_task_main;

static u8 g_bar0_mem[0x4000] __attribute__((aligned(64)));
static u8 g_bar1_mem[0x4000] __attribute__((aligned(64)));
static u8 g_bar2_mem[0x4000] __attribute__((aligned(64)));
static struct resource g_parent_res = { .start = 0x10000000ULL, .end = 0xffffffffULL, .flags = IORESOURCE_MEM };

int mock_active_mutex_locks = 0;

static struct {
    int enable_mem_ret;
    int request_region_ret;
    bool fail_iomap;
    int dma_mask_ret;
    int dma_widen_ret;
    int ro_clear_fail_count;
    int atomic_ops_ret;
    int atomic_ops_calls;
    int atomic_clear_calls;
    int atomic_clear_fail_count;
    u32 atomic_devcap2;
    u16 atomic_ep_devctl2;
    struct pci_dev *mock_upstream_bridge;
    struct pci_dev *mock_root_port;
    u32 bridge_devcap2;
    u16 bridge_devctl2;
    u32 rp_devcap2;
    u16 rp_devctl2;
    int pm_rt_enabled;
    int pm_rt_resume_get_ret;
    int pm_rt_resume_get_calls;
    int pm_rt_get_noresume_calls;
    int pm_rt_put_noidle_calls;
    int pm_rt_put_autosuspend_calls;
    int pm_rt_set_suspended_calls;
    int pm_rt_outstanding;
    bool pm_rt_fail_once_with_eacces;
    struct nv_rs_pci *pm_rt_reschedule_target;
    int schedule_work_calls;
    int flush_work_calls;
    int cancel_work_calls;
    int flr_probe_ret;
    int flr_exec_ret;
    int flr_exec_calls;
    bool flr_saw_witness_bit;
    bool flr_clears_scratch30;
    int readb_calls;
    int writeb_calls;
    int readl_calls;
    int writel_calls;
    int writel_relaxed_calls;
    int readq_calls;
    int writeq_calls;
    int writeq_relaxed_calls;
    int memcpy_fromio_calls;
    int memcpy_toio_calls;
    int gsp_after_reset_ret;
    int gsp_after_reset_calls;
    int wait_pending_tx_ok;
    int save_state_ret;
    bool save_state_leaks_master;
    struct pci_dev *lookup_dev;
    u32 config_dword_val;
    int config_dword_ret;
    int dev_trylock_ok;
    struct device *retired_hwmon_dev;
    u64 now_ns;
    int recover_claim_ret;
    int reap_claim_calls;
    int bus_notifiers_registered;
    bool retry_dma_leases_ok;
    struct nv_rs_pci *retire_race_pci;
    struct nv_rs_pci *bar1_zero_aer;
} M;

static void assert_bar1_zero_holds_access(void)
{
    if (M.bar1_zero_aer)
        assert(!nv_rs_pci_aer_quiesce_until(M.bar1_zero_aer, false, 0));
}

struct bus_type pci_bus_type;
u64 ktime_get_ns(void) { return M.now_ns; }
int bus_register_notifier(struct bus_type *b, struct notifier_block *n) { (void)b; (void)n; M.bus_notifiers_registered++; return 0; }
int bus_unregister_notifier(struct bus_type *b, struct notifier_block *n) { (void)b; (void)n; M.bus_notifiers_registered--; return 0; }
u32 nv_rs_pci_gpu_id(struct nv_rs_pci *p) { (void)p; return 0x100u; }
bool nv_rs_gpu_pm_retry_dma_leases(u32 id) {
    (void)id;
    if (M.retire_race_pci) {
        struct nv_rs_pci *rp = M.retire_race_pci;
        M.retire_race_pci = NULL; M.retry_dma_leases_ok = true;
        nv_rs_pci_retire_gsp_dma(rp);
        return false;
    }
    return M.retry_dma_leases_ok;
}
int nvdriver_pci_drain_dma(struct pci_dev *pdev) {
    u16 cmd, status;
    if (!pci_is_pcie(pdev)) return -ENODEV;
    pci_clear_master(pdev);
    if (pci_read_config_word(pdev, PCI_COMMAND, &cmd) || cmd == U16_MAX || (cmd & PCI_COMMAND_MASTER)) return -EIO;
    if (!pci_wait_for_pending_transaction(pdev)) return -ETIMEDOUT;
    if (pcie_capability_read_word(pdev, PCI_EXP_DEVSTA, &status) || status == U16_MAX || (status & PCI_EXP_DEVSTA_TRPND)) return -EIO;
    return 0;
}
void nvdriver_pci_reap_claim_dma(struct nv_rs_pci_claim *c) { M.reap_claim_calls++; c->dma = NULL; }
void nvdriver_pci_release_claim(struct nv_rs_pci_claim *c) {
    struct pci_dev *p = c->pdev;
    if (c->bar2) pci_iounmap(p, c->bar2);
    if (c->bar1_wc) iounmap(c->bar1_wc);
    if (c->bar2_wc) iounmap(c->bar2_wc);
    if (c->bar1) pci_iounmap(p, c->bar1);
    pci_iounmap(p, c->bar0); pci_disable_device(p); pci_release_region(p, 0); pci_dev_put(p); free(c);
}
int nvdriver_pci_recover_claim(struct pci_dev *p) { (void)p; return M.recover_claim_ret; }

void nv_rs_hwmon_worker_stop(struct device *dev)
{
    assert(mock_active_mutex_locks == 1);
    M.retired_hwmon_dev = dev;
}

static void reset_mock(void)
{
    memset(&M, 0, sizeof(M));
    memset(g_bar0_mem, 0, sizeof(g_bar0_mem));
    memset(g_bar1_mem, 0, sizeof(g_bar1_mem));
    memset(g_bar2_mem, 0, sizeof(g_bar2_mem));
    M.pm_rt_enabled = 1;
    M.wait_pending_tx_ok = 1;
    M.dev_trylock_ok = 1;
    mock_current = &g_task_main;
    *(bool *)mock_param_enable_resizable_bar() = false;
    mock_this_module.refcount = 1;
}

static struct pci_driver g_drv_nvrs = { .name = "nvidia_rs" };
static struct pci_driver g_drv_other = { .name = "other_drv" };

static void init_pdev(struct pci_dev *pdev, struct pci_bus *bus, bool bar0_64bit)
{
    memset(pdev, 0, sizeof(*pdev));
    memset(bus, 0, sizeof(*bus));
    pdev->dev.init_name = "0000:01:00.0";
    pdev->bus = bus;
    pdev->driver = &g_drv_nvrs;
    pdev->vendor = 0x10de;
    pdev->device = 0x2684;
    pdev->class = (PCI_BASE_CLASS_DISPLAY << 16);
    pdev->is_pcie = true;
    pdev->present = true;
    pdev->current_state = PCI_D0;
    pdev->refcount = 1;
    pdev->pm_cap = 0x60;
    pdev->pmcsr = PCI_PM_CTRL_NO_SOFT_RESET;

    /* BAR0: 16 MiB */
    pdev->resource[0].start = 0x80000000ULL;
    pdev->resource[0].end = 0x80000000ULL + sizeof(g_bar0_mem) - 1;
    pdev->resource[0].flags = IORESOURCE_MEM | (bar0_64bit ? IORESOURCE_MEM_64 : 0);
    pdev->resource[0].parent = &g_parent_res;

    int bar1 = bar0_64bit ? 2 : 1;
    int bar3 = bar0_64bit ? 4 : 3;
    pdev->resource[bar1].start = 0x90000000ULL;
    pdev->resource[bar1].end = 0x90000000ULL + sizeof(g_bar1_mem) - 1;
    pdev->resource[bar1].flags = IORESOURCE_MEM | IORESOURCE_MEM_64 | IORESOURCE_PREFETCH;
    pdev->resource[bar1].parent = &g_parent_res;

    pdev->resource[bar3].start = 0xa0000000ULL;
    pdev->resource[bar3].end = 0xa0000000ULL + sizeof(g_bar2_mem) - 1;
    pdev->resource[bar3].flags = IORESOURCE_MEM | IORESOURCE_MEM_64;
    pdev->resource[bar3].parent = &g_parent_res;
}

/* Mock kernel API implementations */
int kstrtouint(const char *s, unsigned int base, unsigned int *res) {
    char *end = NULL;
    unsigned long v = strtoul(s, &end, (int)base);
    if (!s || end == s || *end != '\0' || v > UINT_MAX)
        return -EINVAL;
    *res = (unsigned int)v;
    return 0;
}
int param_get_uint(char *buffer, const struct kernel_param *kp) {
    return sprintf(buffer, "%u\n", *(unsigned int *)kp->arg);
}
bool try_module_get(struct module *m) { m->refcount++; return true; }
void __module_get(struct module *m) { m->refcount++; }
void module_put(struct module *m) { assert(m->refcount > 0); m->refcount--; }

void device_lock(struct device *dev) { dev->lock_held++; }
int device_trylock(struct device *dev) {
    if (!M.dev_trylock_ok) return 0;
    dev->lock_held++;
    return 1;
}
void device_unlock(struct device *dev) { dev->lock_held--; }

struct pci_dev *pci_dev_get(struct pci_dev *p) { p->refcount++; return p; }
void pci_dev_put(struct pci_dev *p) { assert(p->refcount > 0); p->refcount--; }
int pci_enable_device_mem(struct pci_dev *p) {
    if (M.enable_mem_ret) return M.enable_mem_ret;
    p->enabled = true;
    return 0;
}
void pci_disable_device(struct pci_dev *p) { p->enabled = false; }
unsigned int nv_rs_force_p2p = 0x11;
int pci_enable_atomic_ops_to_root(struct pci_dev *p, u32 comp_caps) {
    (void)p;
    assert(comp_caps == (PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP64));
    M.atomic_ops_calls++;
    return M.atomic_ops_ret;
}
struct pci_dev *pci_upstream_bridge(struct pci_dev *p) {
    if (p == M.mock_root_port)
        return NULL;
    if (p == M.mock_upstream_bridge)
        return M.mock_root_port;
    return M.mock_upstream_bridge ? M.mock_upstream_bridge : M.mock_root_port;
}
struct pci_dev *pcie_find_root_port(struct pci_dev *p) {
    (void)p;
    return M.mock_root_port;
}
int pci_request_region(struct pci_dev *p, int bar, const char *res_name) {
    (void)p; (void)bar; (void)res_name;
    return M.request_region_ret;
}
void pci_release_region(struct pci_dev *p, int bar) { (void)p; (void)bar; }

void __iomem *pci_iomap(struct pci_dev *p, int bar, unsigned long maxlen) {
    (void)maxlen;
    if (M.fail_iomap) return NULL;
    if (bar == 0) return g_bar0_mem;
    if (bar == nv_rs_pci_bar_index(p, 1)) return g_bar1_mem;
    if (bar == nv_rs_pci_bar_index(p, 2)) return g_bar2_mem;
    return NULL;
}
void __iomem *pci_iomap_range(struct pci_dev *p, int bar, unsigned long offset, unsigned long maxlen) {
    (void)maxlen;
    if (M.fail_iomap) return NULL;
    if (bar == nv_rs_pci_bar_index(p, 1)) return g_bar1_mem + offset;
    return NULL;
}
void pci_iounmap(struct pci_dev *p, void __iomem *addr) { (void)p; (void)addr; }
void __iomem *ioremap_wc(resource_size_t phys_addr, unsigned long size) {
    (void)size;
    assert_bar1_zero_holds_access();
    if (M.fail_iomap) return NULL;
    if (phys_addr >= 0x90000000ULL && phys_addr < 0x90000000ULL + sizeof(g_bar1_mem))
        return g_bar1_mem + (phys_addr - 0x90000000ULL);
    return NULL;
}
void iounmap(volatile void __iomem *addr) { (void)addr; }

void memset_io(volatile void __iomem *dst, int c, size_t count)
{
    if (M.bar1_zero_aer)
        nv_rs_pci_set_aer_mmio_blocked(M.bar1_zero_aer, true);
    assert_bar1_zero_holds_access();
    memset((void *)dst, c, count);
}

static struct nv_rs_pci *aer_during_set_master;
void pci_set_master(struct pci_dev *p)
{
    if (aer_during_set_master)
        nv_rs_pci_set_aer_recovering(aer_during_set_master, true);
    p->pci_command |= PCI_COMMAND_MASTER;
}
void pci_clear_master(struct pci_dev *p) { p->pci_command &= (u16)~PCI_COMMAND_MASTER; }
int pci_read_config_word(const struct pci_dev *p, int where, u16 *val) {
    if (where == PCI_COMMAND) { *val = p->pci_command; return PCIBIOS_SUCCESSFUL; }
    if (p->pm_cap && where == p->pm_cap + PCI_PM_CTRL) { *val = p->pmcsr; return PCIBIOS_SUCCESSFUL; }
    *val = 0;
    return PCIBIOS_SUCCESSFUL;
}
int pci_write_config_word(struct pci_dev *p, int where, u16 val) {
    if (where == PCI_COMMAND) { p->pci_command = val; return PCIBIOS_SUCCESSFUL; }
    return PCIBIOS_SUCCESSFUL;
}
int pci_read_config_dword(const struct pci_dev *p, int where, u32 *val) {
    (void)p; (void)where;
    if (M.config_dword_ret) return M.config_dword_ret;
    *val = M.config_dword_val;
    return PCIBIOS_SUCCESSFUL;
}
int pcie_capability_read_word(struct pci_dev *p, int pos, u16 *val) {
    if (pos == PCI_EXP_DEVCTL) { *val = p->pcie_devctl; return 0; }
    if (pos == PCI_EXP_DEVSTA) { *val = p->pcie_devsta; return 0; }
    if (pos == PCI_EXP_DEVCTL2) {
        if (p == M.mock_upstream_bridge) { *val = M.bridge_devctl2; return PCIBIOS_SUCCESSFUL; }
        if (p == M.mock_root_port) { *val = M.rp_devctl2; return PCIBIOS_SUCCESSFUL; }
        *val = M.atomic_ep_devctl2;
        return PCIBIOS_SUCCESSFUL;
    }
    return -EINVAL;
}
int pcie_capability_read_dword(struct pci_dev *p, int pos, u32 *val) {
    if (pos == PCI_EXP_DEVCAP2) {
        if (p == M.mock_upstream_bridge) { *val = M.bridge_devcap2; return PCIBIOS_SUCCESSFUL; }
        if (p == M.mock_root_port) { *val = M.rp_devcap2; return PCIBIOS_SUCCESSFUL; }
        *val = M.atomic_devcap2;
        return PCIBIOS_SUCCESSFUL;
    }
    return -EINVAL;
}
int pcie_capability_set_word(struct pci_dev *p, int pos, u16 set) {
    if (pos == PCI_EXP_DEVCTL) { p->pcie_devctl |= set; return 0; }
    return -EINVAL;
}
int pcie_capability_clear_word(struct pci_dev *p, int pos, u16 clear) {
    if (pos == PCI_EXP_DEVCTL2) {
        M.atomic_clear_calls++;
        if (M.atomic_clear_fail_count > 0) {
            M.atomic_clear_fail_count--;
            return -EIO;
        }
        M.atomic_ep_devctl2 &= (u16)~clear;
        return 0;
    }
    if (pos == PCI_EXP_DEVCTL) {
        if (M.ro_clear_fail_count > 0) {
            M.ro_clear_fail_count--;
            return -EIO;
        }
        p->pcie_devctl &= (u16)~clear;
        return 0;
    }
    return -EINVAL;
}
int pci_save_state(struct pci_dev *p) {
    if (M.save_state_ret)
        return M.save_state_ret;
    p->state_saved = true;
    p->saved_config_space[PCI_COMMAND / 4] = M.save_state_leaks_master ? PCI_COMMAND_MASTER : p->pci_command;
    return 0;
}
void pci_restore_state(struct pci_dev *p) { (void)p; }
int pci_set_power_state(struct pci_dev *p, int state) { p->current_state = state; return 0; }
int pci_wait_for_pending_transaction(struct pci_dev *p) { (void)p; return M.wait_pending_tx_ok; }
u8 readb(const volatile void __iomem *addr)
{
    M.readb_calls++;
    return *(const volatile u8 *)addr;
}
void writeb(u8 val, volatile void __iomem *addr) { M.writeb_calls++; *(volatile u8 *)addr = val; }
u32 readl(const volatile void __iomem *addr)
{
    assert_bar1_zero_holds_access();
    M.readl_calls++;
    return *(const volatile u32 *)addr;
}
void writel(u32 val, volatile void __iomem *addr) { M.writel_calls++; *(volatile u32 *)addr = val; }
void writel_relaxed(u32 val, volatile void __iomem *addr) { M.writel_relaxed_calls++; *(volatile u32 *)addr = val; }
u64 readq(const volatile void __iomem *addr) { M.readq_calls++; return *(const volatile u64 *)addr; }
void writeq(u64 val, volatile void __iomem *addr) { M.writeq_calls++; *(volatile u64 *)addr = val; }
void writeq_relaxed(u64 val, volatile void __iomem *addr) { M.writeq_relaxed_calls++; *(volatile u64 *)addr = val; }
void memcpy_fromio(void *dst, const volatile void __iomem *src, size_t count) {
    M.memcpy_fromio_calls++;
    memcpy(dst, (const void *)src, count);
}
void memcpy_toio(volatile void __iomem *dst, const void *src, size_t count) {
    M.memcpy_toio_calls++;
    memcpy((void *)dst, src, count);
}

int pcie_reset_flr(struct pci_dev *p, bool probe) {
    if (probe) return M.flr_probe_ret;
    M.flr_exec_calls++;
    M.flr_saw_witness_bit = ((*(u32 *)(g_bar0_mem + 0x1478) & 1u) != 0);
    if (M.flr_exec_ret) return M.flr_exec_ret;
    if (M.flr_clears_scratch30)
        *(u32 *)(g_bar0_mem + 0x1478) &= ~1u;
    (void)p;
    return 0;
}
struct pci_dev *pci_get_domain_bus_and_slot(int domain, unsigned int bus, unsigned int devfn) {
    (void)domain; (void)bus; (void)devfn;
    if (!M.lookup_dev) return NULL;
    return pci_dev_get(M.lookup_dev);
}

int dma_set_mask_and_coherent(struct device *dev, u64 mask) {
    if (M.dma_mask_ret) return M.dma_mask_ret;
    dev->dma_mask = mask;
    dev->coherent_dma_mask = mask;
    return 0;
}
int dma_set_mask(struct device *dev, u64 mask) {
    if (M.dma_widen_ret) return M.dma_widen_ret;
    dev->dma_mask = mask;
    return 0;
}
u64 dma_get_mask(struct device *dev) { return dev->dma_mask; }
int dma_set_max_seg_size(struct device *dev, unsigned int size) { dev->max_seg_size = size; return 0; }

bool pm_runtime_enabled(struct device *dev) { (void)dev; return M.pm_rt_enabled > 0; }
void pm_runtime_disable(struct device *dev) { (void)dev; M.pm_rt_enabled--; }
void pm_runtime_enable(struct device *dev) { (void)dev; M.pm_rt_enabled++; }
int pm_runtime_set_suspended(struct device *dev) { (void)dev; M.pm_rt_set_suspended_calls++; return 0; }
int pm_runtime_resume_and_get(struct device *dev) {
    (void)dev;
    M.pm_rt_resume_get_calls++;
    if (M.pm_rt_fail_once_with_eacces) {
        M.pm_rt_fail_once_with_eacces = false;
        if (M.pm_rt_reschedule_target)
            nv_rs_pci_pm_runtime_err_schedule(M.pm_rt_reschedule_target, NULL);
        return -EACCES;
    }
    if (M.pm_rt_resume_get_ret == 0)
        M.pm_rt_outstanding++;
    return M.pm_rt_resume_get_ret;
}
void pm_runtime_get_noresume(struct device *dev) {
    (void)dev;
    M.pm_rt_get_noresume_calls++;
    M.pm_rt_outstanding++;
}
void pm_runtime_put_noidle(struct device *dev) {
    (void)dev;
    assert(M.pm_rt_outstanding > 0);
    M.pm_rt_outstanding--;
    M.pm_rt_put_noidle_calls++;
}
void pm_runtime_mark_last_busy(struct device *dev) { (void)dev; }
int pm_runtime_put_autosuspend(struct device *dev) {
    (void)dev;
    assert(M.pm_rt_outstanding > 0);
    M.pm_rt_outstanding--;
    M.pm_rt_put_autosuspend_calls++;
    return 0;
}
int pm_runtime_get_if_active(struct device *dev) {
    (void)dev;
    M.pm_rt_outstanding++;
    return 1;
}

bool schedule_work(struct work_struct *w) { M.schedule_work_calls++; w->queued = true; return true; }
bool flush_work(struct work_struct *w) {
    M.flush_work_calls++;
    if (w->queued) {
        w->queued = false;
        w->func(w);
        return true;
    }
    return false;
}
bool cancel_work_sync(struct work_struct *w) { M.cancel_work_calls++; w->queued = false; return true; }

struct pci_dev *vga_default_device(void) { return NULL; }
u32 pci_rebar_get_possible_sizes(struct pci_dev *p, int bar) { (void)p; (void)bar; return 0; }
int pci_rebar_bytes_to_size(u64 bytes) { (void)bytes; return 0; }
int pci_resize_resource(struct pci_dev *p, int bar, int size) { (void)p; (void)bar; (void)size; return 0; }
void pci_release_resource(struct pci_dev *p, int bar) { (void)p; (void)bar; }
int pci_assign_resource(struct pci_dev *p, int bar) { (void)p; (void)bar; return 0; }
void pci_assign_unassigned_bus_resources(struct pci_bus *bus) { (void)bus; }

int nv_rs_sriov_is_verified_reveal_target(const struct pci_dev *pdev) { (void)pdev; return 0; }
bool nv_rs_gsp_after_reset_regs(u32 boot0, u32 boot42, u32 (*regs)[5]) {
    (void)boot0; (void)boot42;
    for (int i = 0; i < 5; i++) (*regs)[i] = 0x100u + (u32)i * 4u;
    return true;
}
int nv_rs_gsp_after_reset(u32 boot0, u32 boot42, const u32 (*values)[5]) {
    (void)boot0; (void)boot42; (void)values;
    M.gsp_after_reset_calls++;
    return M.gsp_after_reset_ret;
}

/* ---- Test suites ---- */

static void test_bar_index_open_and_ro(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    struct nv_rs_pci *p = NULL;

    reset_mock();
    init_pdev(&pdev, &bus, false);
    assert(nv_rs_pci_bar_index(&pdev, 0) == 0);
    assert(nv_rs_pci_bar_index(&pdev, 1) == 1);
    assert(nv_rs_pci_bar_index(&pdev, 2) == 3);

    init_pdev(&pdev, &bus, true);
    assert(nv_rs_pci_bar_index(&pdev, 0) == 0);
    assert(nv_rs_pci_bar_index(&pdev, 1) == 2);
    assert(nv_rs_pci_bar_index(&pdev, 2) == 4);

    /* Open validation */
    pdev.driver = &g_drv_other;
    assert(nv_rs_pci_open(&pdev, &p) == -EPERM);
    pdev.driver = &g_drv_nvrs;
    pdev.vendor = 0x8086;
    assert(nv_rs_pci_open(&pdev, &p) == -ENODEV);
    pdev.vendor = 0x10de;
    M.fail_iomap = true;
    assert(nv_rs_pci_open(&pdev, &p) == -ENOMEM && pdev.refcount == 1);
    M.fail_iomap = false;

    /* Default force_p2p=0x11 never touches the AtomicOp requester (no enable, no clear). */
    nv_rs_force_p2p = 0x11;
    M.atomic_ops_calls = 0;
    M.atomic_clear_calls = 0;
    M.atomic_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP64;
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.atomic_ops_ret = 0;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(M.atomic_ops_calls == 0 && M.atomic_clear_calls == 0);
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    nv_rs_force_p2p = 0x211;

    /* A refused AtomicOp requester enable is not fatal and keeps nv_rs_pci_atomic_ops_enabled
     * false even when firmware left ATOMIC_REQ set and endpoint DEVCAP2 advertises 32/64-bit.
     * The refusal clears DevCtl2.ATOMIC_REQ and leaves unrelated bits (0x0400) untouched. */
    M.atomic_ops_ret = -EOPNOTSUPP;
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ | 0x0400u;
    M.atomic_clear_calls = 0;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(M.atomic_ops_calls == 1);
    assert(M.atomic_clear_calls == 1);
    assert(M.atomic_ep_devctl2 == 0x0400u);
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    /* A transient clear failure is retried; the read-back then confirms ATOMIC_REQ is clear. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ | 0x0400u;
    M.atomic_clear_calls = 0;
    M.atomic_clear_fail_count = 1;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(M.atomic_clear_calls == 2);
    assert(M.atomic_clear_fail_count == 0);
    assert(M.atomic_ep_devctl2 == 0x0400u);
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    /* If every bounded clear attempt fails, the open still succeeds, ATOMIC_REQ stays set
     * (reported by dev_warn), and nv_rs_pci_atomic_ops_enabled stays false. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ | 0x0400u;
    M.atomic_clear_calls = 0;
    M.atomic_clear_fail_count = 100;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(M.atomic_clear_calls == 3);
    assert(M.atomic_ep_devctl2 == (PCI_EXP_DEVCTL2_ATOMIC_REQ | 0x0400u));
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    M.atomic_clear_fail_count = 0;
    /* rc=0 without ATOMIC_REQ set in read-back DEVCTL2 keeps atomic_ops_enabled false. */
    M.atomic_ops_ret = 0;
    M.atomic_ep_devctl2 = 0;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    /* Endpoint missing 64-bit completer support keeps atomic_ops_enabled false even on rc=0,
     * and its ATOMIC_REQ is cleared. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.atomic_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_COMP32;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(!nv_rs_pci_atomic_ops_enabled(p));
    assert((M.atomic_ep_devctl2 & PCI_EXP_DEVCTL2_ATOMIC_REQ) == 0);
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    /* Both rc=0 and endpoint 32/64-bit completer bits enable nv_rs_pci_atomic_ops_enabled.
     * Verify root-port ATOMIC_ROUTE and bridge/root-port ATOMIC_EGRESS_BLOCK gating. Each case
     * starts with ATOMIC_REQ set on the endpoint, since a refused case clears it. */
    struct pci_dev sw_port, rp_dev;
    struct pci_bus sw_bus, rp_bus;
    init_pdev(&sw_port, &sw_bus, true);
    init_pdev(&rp_dev, &rp_bus, true);
    M.mock_upstream_bridge = &sw_port;
    M.mock_root_port = &rp_dev;
    M.atomic_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP64;
    /* Bridge blocking egress disables both enabled and root_route. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.bridge_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_ROUTE;
    M.bridge_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_EGRESS_BLOCK;
    M.rp_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_ROUTE;
    M.rp_devctl2 = 0;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(!nv_rs_pci_atomic_ops_enabled(p) && !nv_rs_pci_atomic_ops_root_route(p));
    assert((M.atomic_ep_devctl2 & PCI_EXP_DEVCTL2_ATOMIC_REQ) == 0);
    nv_rs_pci_put(p);
    /* Root port blocking egress also disables both enabled and root_route. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.bridge_devctl2 = 0;
    M.rp_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_EGRESS_BLOCK;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(!nv_rs_pci_atomic_ops_enabled(p) && !nv_rs_pci_atomic_ops_root_route(p));
    assert((M.atomic_ep_devctl2 & PCI_EXP_DEVCTL2_ATOMIC_REQ) == 0);
    nv_rs_pci_put(p);
    /* Root port without ATOMIC_ROUTE keeps enabled=true (same-switch) but root_route=false. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.rp_devctl2 = 0;
    M.rp_devcap2 = 0;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(nv_rs_pci_atomic_ops_enabled(p) && !nv_rs_pci_atomic_ops_root_route(p));
    assert((M.atomic_ep_devctl2 & PCI_EXP_DEVCTL2_ATOMIC_REQ) != 0);
    nv_rs_pci_put(p);
    /* Root port with ATOMIC_ROUTE and no egress block sets both enabled=true and root_route=true. */
    M.atomic_ep_devctl2 = PCI_EXP_DEVCTL2_ATOMIC_REQ;
    M.rp_devcap2 = PCI_EXP_DEVCAP2_ATOMIC_ROUTE;
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(nv_rs_pci_atomic_ops_enabled(p) && nv_rs_pci_atomic_ops_root_route(p));
    nv_rs_pci_put(p);
    assert(pdev.refcount == 1);
    M.mock_upstream_bridge = NULL;
    M.mock_root_port = NULL;
    M.bridge_devcap2 = 0;
    M.bridge_devctl2 = 0;
    M.rp_devcap2 = 0;
    M.rp_devctl2 = 0;
    M.atomic_ep_devctl2 = 0;
    M.atomic_devcap2 = 0;
    M.atomic_clear_fail_count = 0;

    /* Relaxed Ordering param callback & deferred restore via nv_rs_pci_ro_exit() */
    struct kernel_param kp = {
        .ops = mock_cb_ops_enable_pcie_relaxed_ordering(),
        .arg = mock_cb_arg_enable_pcie_relaxed_ordering(),
    };
    assert(kp.ops->set("3", &kp) == -EINVAL);
    assert(kp.ops->set("1", &kp) == 0 && nv_rs_pci_relaxed_ordering_mode() == 1u);

    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL);
    assert(nv_rs_pci_relaxed_ordering_active(p) == true);
    assert((pdev.pcie_devctl & PCI_EXP_DEVCTL_RELAX_EN) != 0);

    /* Simulate clear failure twice (both retries fail) on release -> deferred to ro_pending_head! */
    M.ro_clear_fail_count = 2;
    nv_rs_pci_put(p);
    assert((pdev.pcie_devctl & PCI_EXP_DEVCTL_RELAX_EN) != 0);
    assert(pdev.refcount == 2); /* pending list holds pci_dev_get() */
    pdev.driver = NULL;
    nv_rs_pci_ro_exit();
    assert((pdev.pcie_devctl & PCI_EXP_DEVCTL_RELAX_EN) == 0);
    assert(pdev.refcount == 1);
    assert(kp.ops->set("0", &kp) == 0);
}

static void test_pm_holds_and_runtime_err_recovery(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    struct nv_rs_pci *p = NULL;
    struct nv_rs_pci_pm_hold h1, h2;

    reset_mock();
    init_pdev(&pdev, &bus, false);
    assert(nv_rs_pci_open(&pdev, &p) == 0);

    /* Acquire two holds; release one, retire_all drains the second and rejects further acquires. */
    assert(nv_rs_pci_pm_hold_acquire(p, &h1) == 0 && h1.active);
    assert(nv_rs_pci_pm_hold_acquire(p, &h2) == 0 && h2.active);
    nv_rs_pci_pm_hold_release(&h1);
    assert(!h1.active && M.pm_rt_put_autosuspend_calls == 1);
    nv_rs_pci_pm_holds_retire_all(p);
    assert(!h2.active && M.pm_rt_put_noidle_calls == 1);
    assert(nv_rs_pci_pm_hold_acquire(p, &h1) == -ENODEV);

    /* Runtime PM error recovery schedule + power_get retry on -EACCES + may_need_wake. */
    M.pm_rt_fail_once_with_eacces = true;
    M.pm_rt_reschedule_target = p;
    assert(nv_rs_pci_power_get(p) == 0);
    assert(M.pm_rt_resume_get_calls >= 2);
    assert(M.pm_rt_set_suspended_calls == 1);
    nv_rs_pci_power_put(p);

    /* PM resume caller bypass uses pm_runtime_get_noresume instead of resume_and_get. */
    int before_nores = M.pm_rt_get_noresume_calls;
    nv_rs_pci_pm_resume_enter(p);
    assert(nv_rs_pci_is_pm_resuming_current(p) && nv_rs_pci_is_pm_resume_caller(p));
    nv_rs_pci_pm_resume_set_rt_task(p, &g_task_rt);
    mock_current = &g_task_rt;
    assert(!nv_rs_pci_is_pm_resuming_current(p) && nv_rs_pci_is_pm_resume_caller(p));
    assert(nv_rs_pci_power_get(p) == 0);
    assert(M.pm_rt_get_noresume_calls == before_nores + 1);
    nv_rs_pci_power_put(p);
    mock_current = &g_task_other;
    assert(!nv_rs_pci_is_pm_resume_caller(p));
    int before_rg = M.pm_rt_resume_get_calls;
    assert(nv_rs_pci_power_get(p) == 0);
    assert(M.pm_rt_resume_get_calls == before_rg + 1);
    nv_rs_pci_power_put(p);
    mock_current = &g_task_main;
    nv_rs_pci_pm_resume_leave(p);

    /* Device not in D0 causes power_get to fail -EIO and release its PM ref. */
    pdev.current_state = PCI_D3hot;
    int put_before = M.pm_rt_put_noidle_calls;
    assert(nv_rs_pci_power_get(p) == -EIO);
    assert(M.pm_rt_put_noidle_calls == put_before + 1);
    pdev.current_state = PCI_D0;

    nv_rs_pci_mark_removed(p);
    assert(M.cancel_work_calls == 1);
    nv_rs_pci_put(p);
    assert(M.pm_rt_outstanding == 0);
    assert(mock_active_mutex_locks == 0);
}

static void test_dma_bus_master_suspend_gen_and_flr(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    struct nv_rs_pci *p = NULL;

    reset_mock();
    init_pdev(&pdev, &bus, false);
    assert(nv_rs_pci_open(&pdev, &p) == 0);

    /* DMA negotiation / acquire / widen */
    assert(nv_rs_pci_negotiate_dma(p, 31) == -EINVAL);
    assert(nv_rs_pci_dma_acquire(p, 40) == 0);
    assert(nv_rs_pci_dma_acquire(p, 47) == -EBUSY);
    assert(nv_rs_pci_widen_dma(p, 47) == 0 && pdev.dev.dma_mask == DMA_BIT_MASK(47));
    assert(pdev.dev.coherent_dma_mask == DMA_BIT_MASK(40)); /* coherent mask unchanged */
    nv_rs_pci_dma_release(p);

    /* Bus master enable pins module; suspend revocation blocks enable with -EACCES. */
    u64 gen0 = nv_rs_pci_suspend_dma_gen(p);
    assert(nv_rs_pci_bus_master(p, true) == 0);
    assert(mock_this_module.refcount == 2);
    assert(nv_rs_pci_bus_master_disable_for_gen(p, gen0 + 99) == -ESTALE);
    assert(nv_rs_pci_bus_master_disable_for_gen(p, gen0) == 0);

    nv_rs_pci_revoke_bus_master_for_suspend(p);
    assert(M.retired_hwmon_dev == &pdev.dev);
    assert(nv_rs_pci_is_suspend_dma_revoked(p));
    assert(nv_rs_pci_bus_master(p, true) == -EACCES);
    assert(nv_rs_pci_write32_unless_suspend_revoked(p, 0, 0x1234u) == -EIO);
    u32 shared = 0;
    assert(nv_rs_pci_store_u32_release_unless_suspend_revoked(p, &shared, 7) == -EIO);

    assert(nv_rs_pci_clear_suspend_dma_revoked(p) == true);
    u64 gen_now = nv_rs_pci_suspend_dma_gen(p);
    assert(nv_rs_pci_store_u32_release_for_gen(p, &shared, 7, gen_now - 1) == -ESTALE);
    assert(nv_rs_pci_store_u32_release_for_gen(p, &shared, 7, gen_now) == 0 && shared == 7);

    /* save_state_master_disabled rejects live MASTER or leaked saved_config_space MASTER */
    pdev.pci_command = PCI_COMMAND_MASTER;
    assert(nv_rs_pci_save_state_master_disabled(&pdev) == -EIO && !pdev.state_saved);
    pdev.pci_command = 0;
    M.save_state_leaks_master = true;
    assert(nv_rs_pci_save_state_master_disabled(&pdev) == -EIO && !pdev.state_saved);
    M.save_state_leaks_master = false;
    assert(nv_rs_pci_save_state_master_disabled(&pdev) == 0 && pdev.state_saved);

    /* Retained removed DMA blocks re-open with -EAGAIN after draining */
    nv_rs_pci_retain_removed_dma(p);
    nv_rs_pci_mark_removed(p);
    struct nv_rs_pci *p2 = NULL;
    assert(nv_rs_pci_open(&pdev, &p2) == -EAGAIN);
    nv_rs_pci_put(p); /* drops retain ref */
    nv_rs_pci_put(p); /* drops open ref -> releases module pin */
    assert(mock_this_module.refcount == 1);

    /* Unbound FLR */
    pdev.resource[0].end = pdev.resource[0].start + SZ_2M - 1;
    assert(nv_rs_pci_flr_unbound(&pdev) == -EBUSY); /* driver still bound */
    pdev.driver = NULL;
    pdev.pmcsr = 0x3; /* D3hot without NO_SOFT_RESET */
    assert(nv_rs_pci_flr_unbound(&pdev) == -EOPNOTSUPP);
    pdev.pmcsr = PCI_PM_CTRL_NO_SOFT_RESET;
    /* Scratch30 bit0 survives FLR -> finish_witness clears it back to 0! */
    *(u32 *)(g_bar0_mem + 0x1478) = 0x10u;
    M.flr_clears_scratch30 = false;
    M.flr_exec_calls = 0;
    M.flr_saw_witness_bit = false;
    assert(nv_rs_pci_flr_unbound(&pdev) == 0);
    assert(M.flr_exec_calls == 1 && M.flr_saw_witness_bit);
    assert(*(u32 *)(g_bar0_mem + 0x1478) == 0x10u);
    assert(M.gsp_after_reset_calls == 2);
}

static void reset_mmio_counts(void)
{
    M.readb_calls = 0;
    M.writeb_calls = 0;
    M.readl_calls = 0;
    M.writel_calls = 0;
    M.writel_relaxed_calls = 0;
    M.readq_calls = 0;
    M.writeq_calls = 0;
    M.writeq_relaxed_calls = 0;
    M.memcpy_fromio_calls = 0;
    M.memcpy_toio_calls = 0;
}

static void assert_pte64_writes(int expected_count)
{
#ifdef CONFIG_64BIT
    assert(M.writeq_relaxed_calls == expected_count && M.writeq_calls == 0 &&
           M.writel_calls == 0 && M.writel_relaxed_calls == 0);
#else
    assert(M.writel_relaxed_calls == expected_count * 2 && M.writel_calls == 0 &&
           M.writeq_calls == 0 && M.writeq_relaxed_calls == 0);
#endif
}

static void assert_wc_read64(int expected_count)
{
#ifdef CONFIG_64BIT
    assert(M.readq_calls == expected_count && M.readl_calls == 0);
#else
    assert(M.readl_calls == expected_count * 2 && M.readq_calls == 0);
#endif
}

static void test_bar_mmio_and_config_access(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    struct nv_rs_pci *p = NULL;

    reset_mock();
    init_pdev(&pdev, &bus, true); /* 64-bit BAR0 */
    assert(nv_rs_pci_open(&pdev, &p) == 0);

    /* BAR0 64-bit read/write/is_zero64/fill32/PTE helpers */
    assert(nv_rs_pci_bar0_write64(p, 0x100, 0x1122334455667788ULL) == 0);
    u64 v64 = 0;
    assert(nv_rs_pci_bar0_read64(p, 0x100, &v64) == 0 && v64 == 0x1122334455667788ULL);
    bool all_zero = true;
    assert(nv_rs_pci_bar0_is_zero64(p, 0x100, 1, &all_zero) == 0 && !all_zero);
    assert(nv_rs_pci_bar0_fill32(p, 0x100, 0, 2) == 0);
    assert(nv_rs_pci_bar0_is_zero64(p, 0x100, 1, &all_zero) == 0 && all_zero);

    reset_mmio_counts();
    assert(nv_rs_pci_bar0_write_vram_ptes(p, 0x200, 0x10000ULL, 0x1000ULL, 0x3ULL, 2) == 0);
    assert_pte64_writes(2);
    assert(nv_rs_pci_bar0_read64(p, 0x200, &v64) == 0 && v64 == ((0x10000ULL >> 4) | 0x3ULL));
    assert(nv_rs_pci_bar0_read64(p, 0x208, &v64) == 0 && v64 == ((0x11000ULL >> 4) | 0x3ULL));

    /* BAR2 map/read/write/unmap on 64-bit BAR0 (resource index 4) */
    assert(nv_rs_pci_bar2_map(p, 0x1000) == 0);
    assert(nv_rs_pci_bar2_write32(p, 0x20, 0xdeadbeefu) == 0);
    assert(*(u32 *)(g_bar2_mem + 0x20) == 0xdeadbeefu);
    assert(*(u32 *)(g_bar1_mem + 0x20) == 0u);
    u32 v32 = 0;
    assert(nv_rs_pci_bar2_read32(p, 0x20, &v32) == 0 && v32 == 0xdeadbeefu);
    nv_rs_pci_bar2_unmap(p);

    /* BAR1 WC 64-bit kernel paths (CONFIG_64BIT when native 64-bit) */
    u64 bar1_sz = 0;
    assert(nv_rs_pci_bar1_bytes(p, &bar1_sz) == 0 && bar1_sz == sizeof(g_bar1_mem));
    memset(g_bar1_mem, 0xaa, sizeof(g_bar1_mem));
    assert(nv_rs_pci_bar1_zero_wc(p, 0, 0x1000) == 0);
    assert(*(u64 *)g_bar1_mem == 0ULL && *(u32 *)(g_bar1_mem + 0xffc) == 0u);
    assert(nv_rs_pci_bar1_zero(p, 0x1000, 0x1000) == 0);
    assert(*(u32 *)(g_bar1_mem + 0x1000) == 0u);

    assert(nv_rs_pci_bar1_wc_map(p, 0, 0, 0x2000) == 0);
    u64 wvals[2] = { 0x0102030405060708ULL, 0xfedcba9876543210ULL };
    u64 rvals[2] = { 0, 0 };
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_write64_batch(p, 0x40, wvals, 2) == 0);
    assert_pte64_writes(2);
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_read64(p, 0x40, &v64) == 0 && v64 == wvals[0]);
    assert_wc_read64(1);
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_read_block(p, 0x40, rvals, 2) == 0);
    assert(M.memcpy_fromio_calls == 1 && M.readl_calls == 0 && M.readq_calls == 0);
    assert(rvals[0] == wvals[0] && rvals[1] == wvals[1]);
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_zero64_batch(p, 0x40, 2) == 0);
    assert_pte64_writes(2);
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_read64(p, 0x48, &v64) == 0 && v64 == 0ULL);
    assert_wc_read64(1);

    /* 4-byte-aligned WC byte copy: offset and length checks, then one memcpy_toio */
    u8 src8[8] = { 1, 2, 3, 4, 5, 6, 7, 8 };
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x80, src8, sizeof(src8)) == 0);
    assert(M.memcpy_toio_calls == 1);
    assert(g_bar1_mem[0x80] == 1 && g_bar1_mem[0x87] == 8 && g_bar1_mem[0x88] == 0);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x82, src8, 4) == -EINVAL);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x80, src8, 6) == -EINVAL);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x80, NULL, 4) == -EINVAL);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x1ffc, src8, 8) == -ERANGE);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x2000, src8, 4) == -ERANGE);
    reset_mmio_counts();
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x80, src8, 0) == 0 && M.memcpy_toio_calls == 0);
    assert(nv_rs_pci_bar1_wc_write_bytes(p, 0x2000, src8, 0) == 0 && M.memcpy_toio_calls == 0);
    nv_rs_pci_bar1_wc_unmap(p);

    /* Byte BAR0 accessors: width 1 allows any offset, bounds are checked against the BAR length */
    reset_mmio_counts();
    assert(nv_rs_pci_write8(p, 0x101, 0x1234u) == 0 && M.writeb_calls == 1);
    assert(g_bar0_mem[0x101] == 0x34 && g_bar0_mem[0x100] == 0 && g_bar0_mem[0x102] == 0);
    assert(nv_rs_pci_read8(p, 0x101, &v32) == 0 && v32 == 0x34u && M.readb_calls == 1);
    assert(nv_rs_pci_read8(p, 0x102, &v32) == 0 && v32 == 0u);
    assert(nv_rs_pci_read8(p, 0x3fff, &v32) == 0);
    assert(nv_rs_pci_read8(p, 0x4000, &v32) == -ERANGE);
    assert(nv_rs_pci_write8(p, 0x4000, 1u) == -ERANGE);
    assert(nv_rs_pci_read32(p, 0x102, &v32) == -EINVAL);
    assert(M.readb_calls == 3 && M.writeb_calls == 1 && M.readl_calls == 0 && M.writel_calls == 0);

    /* function_present & read_config32 validation */
    bool present = false;
    assert(nv_rs_pci_function_present(p, 0, 256, 0, 0, &present) == -EINVAL);
    M.lookup_dev = &pdev;
    M.config_dword_val = 0x268410deu;
    assert(nv_rs_pci_function_present(p, 0, 1, 0, 0, &present) == 0 && present);
    assert(nv_rs_pci_read_config32(p, 0, 1, 0, 0, 0x1000, &v32) == -ERANGE);
    assert(nv_rs_pci_read_config32(p, 0, 1, 0, 0, 0x00, &v32) == 0 && v32 == 0x268410deu);

    nv_rs_pci_put(p);
}

static void test_aer_drains_bar1_zero(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    struct nv_rs_pci *p = NULL;

    reset_mock();
    init_pdev(&pdev, &bus, true);
    assert(nv_rs_pci_open(&pdev, &p) == 0);

    /* Range and mapping errors release access. */
    assert(nv_rs_pci_bar1_zero(p, sizeof(g_bar1_mem), 0x1000) == -ENXIO);
    assert(mock_active_mutex_locks == 0);
    M.fail_iomap = true;
    assert(nv_rs_pci_bar1_zero(p, 0, 0x1000) == -ENOMEM);
    assert(mock_active_mutex_locks == 0);
    M.fail_iomap = false;

    memset(g_bar1_mem, 0xaa, sizeof(g_bar1_mem));
    reset_mmio_counts();
    M.bar1_zero_aer = p;
    /* The mock freezes the link during memset_io and attempts an immediate
     * AER drain during mapping, zeroing, and the posted-write readback. */
    assert(nv_rs_pci_bar1_zero(p, 0, 0x1000) == 0);
    assert(nv_rs_pci_is_aer_mmio_blocked(p));
    assert(nv_rs_pci_aer_quiesce_until(p, false, 0));
    assert(nv_rs_pci_bar1_zero(p, 0x1000, 0x1000) == -ENODEV);
    M.bar1_zero_aer = NULL;
    assert(M.readl_calls == 1 && g_bar1_mem[0xfff] == 0 && g_bar1_mem[0x1000] == 0xaa);
    nv_rs_pci_put(p);
}

static void test_retention_and_aer_recovery_hooks(void)
{
    reset_mock();
    struct pci_bus bus; struct pci_dev pdev; struct nv_rs_pci *p = NULL;
    init_pdev(&pdev, &bus, false);
    assert(nv_rs_pci_retained_dma_register() == 0 && M.bus_notifiers_registered == 1);
    assert(nv_rs_pci_open(&pdev, &p) == 0 && p != NULL && !nv_rs_pci_is_aer_recovering(p));
    assert(nv_rs_pci_aer_enable_mmu_flush(p) == -EACCES && !(pdev.pci_command & PCI_COMMAND_MASTER));
    u32 qword = 1;
    /* The gate can be published while a pre-AER enable owns access. */
    aer_during_set_master = p;
    assert(nv_rs_pci_bus_master(p, true) == -EIO);
    aer_during_set_master = NULL;
    assert(nv_rs_pci_is_aer_recovering(p) && !(pdev.pci_command & PCI_COMMAND_MASTER));
    assert(nv_rs_pci_bus_master(p, true) == -EACCES && nv_rs_pci_aer_restore_bus_master(p) == 0 && (pdev.pci_command & PCI_COMMAND_MASTER));
    assert(nv_rs_pci_write32_boot(p, 0x10, 0x1234, NULL, NULL, U64_MAX) == -EAGAIN && nv_rs_pci_write32_pair_boot(p, 0x10, 1, 0x14, 2) == -EAGAIN);
    assert(nv_rs_pci_call_while_operational(p, NULL, NULL) == -EIO && nv_rs_pci_store_queue_word(p, &qword, 2, true) == -EIO && qword == 1);
    assert(nv_rs_pci_store_queue_word(p, &qword, 3, false) == 0 && qword == 3);

    /* A runtime poll must see an error, even when the bus would return all ones. */
    u32 value = 0;
    *(u32 *)(g_bar0_mem + 0x10) = U32_MAX;
    assert(nv_rs_pci_read32(p, 0x10, &value) == 0 && value == U32_MAX);
    nv_rs_pci_set_aer_mmio_blocked(p, true);
    assert(!nv_rs_pci_is_removed(p));
    assert(nv_rs_pci_read32(p, 0x10, &value) == -ENODEV);
    assert(nv_rs_pci_read32_irq(p, 0x10, &value) == -ENODEV);
    assert(nv_rs_pci_bar1_read32(p, 0x10, &value) == -ENODEV);
    assert(nv_rs_pci_bar2_read32(p, 0x10, &value) == -ENODEV);
    assert(nv_rs_pci_write32_pair_boot(p, 0x10, 1, 0x14, 2) == -ENODEV);
    assert(nv_rs_pci_store_queue_word(p, &qword, 2, false) == -ENODEV && qword == 3);
    assert(nv_rs_pci_aer_restore_bus_master(p) == -ENODEV);
    assert(nv_rs_pci_aer_quiesce_until(p, true, 0));
    assert(nv_rs_pci_is_suspend_dma_revoked(p) && !(pdev.pci_command & PCI_COMMAND_MASTER));
    assert(nv_rs_pci_aer_enable_mmu_flush(p) == -EACCES);
    assert(*(u32 *)(g_bar0_mem + 0x10) == U32_MAX);
    nv_rs_pci_set_aer_mmio_blocked(p, false);
    assert(nv_rs_pci_read32(p, 0x10, &value) == 0 && value == U32_MAX);
    assert(nv_rs_pci_aer_enable_mmu_flush(p) == 0 && (pdev.pci_command & PCI_COMMAND_MASTER));
    assert(nv_rs_pci_is_aer_recovering(p) && nv_rs_pci_is_suspend_dma_revoked(p));
    assert(nv_rs_pci_bus_master(p, true) == -EACCES);
    assert(nv_rs_pci_aer_enable_mmu_flush(p) == -EACCES);
    assert(nv_rs_pci_bus_master(p, false) == 0 && !(pdev.pci_command & PCI_COMMAND_MASTER));
    assert(nv_rs_pci_clear_suspend_dma_revoked(p));
    assert(nv_rs_pci_bus_master(p, true) == -EACCES);

    nv_rs_pci_set_aer_recovering(p, false);
    M.now_ns = 100;
    assert(!nv_rs_pci_is_aer_recovering(p) && nv_rs_pci_write32_boot(p, 0x10, 0xdeadbeef, NULL, NULL, 99) == -ETIMEDOUT);
    assert(nv_rs_pci_write32_boot(p, 0x10, 0x11223344, NULL, NULL, 100) == 0 && nv_rs_pci_write32_pair_boot(p, 0x10, 0xaa, 0x14, 0xbb) == 0);
    assert(*(u32 *)(g_bar0_mem + 0x10) == 0xaa && *(u32 *)(g_bar0_mem + 0x14) == 0xbb);
    assert(nv_rs_pci_call_while_operational(p, NULL, NULL) == 0 && nv_rs_pci_store_queue_word(p, &qword, 4, true) == 0 && qword == 4);
    struct nv_rs_dma_context *fake_ctx = (struct nv_rs_dma_context *)(uintptr_t)0x1000, *next_ctx = (struct nv_rs_dma_context *)(uintptr_t)0x2000;
    assert(nv_rs_pci_dma_acquire(p, 32) == 0);
    nv_rs_pci_abandon_dma_context(p, fake_ctx, &next_ctx);
    assert(next_ctx == NULL);
    nv_rs_pci_close_access(p);
    nv_rs_pci_set_aer_mmio_blocked(p, false);
    assert(nv_rs_pci_is_removed(p) && nv_rs_pci_read32(p, 0x10, &value) == -ENODEV);
    nv_rs_pci_finish_remove(p);
    assert(M.reap_claim_calls == 0);
    nv_rs_pci_mark_removed(p);
    nv_rs_pci_finish_remove(p);
    assert(M.reap_claim_calls == 0);
    pdev.disconnected = true;
    nv_rs_pci_finish_remove(p);
    assert(M.reap_claim_calls == 1);
    pdev.disconnected = false;
    M.retry_dma_leases_ok = false;
    nv_rs_pci_retire_gsp_dma(p);
    M.retire_race_pci = p;
    nv_rs_pci_retire_gsp_dma(p);
    nv_rs_pci_put(p);
    assert(!pdev.enabled);
    nv_rs_pci_retained_dma_unregister();
    assert(M.bus_notifiers_registered == 0);
}

int main(void)
{
    test_bar_index_open_and_ro();
    assert(mock_active_mutex_locks == 0);
    test_pm_holds_and_runtime_err_recovery();
    assert(mock_active_mutex_locks == 0);
    test_dma_bus_master_suspend_gen_and_flr();
    assert(mock_active_mutex_locks == 0);
    test_bar_mmio_and_config_access();
    assert(mock_active_mutex_locks == 0);
    test_aer_drains_bar1_zero();
    assert(mock_active_mutex_locks == 0);
    test_retention_and_aer_recovery_hooks();
    assert(mock_active_mutex_locks == 0);
    printf("pci_adapter_kernel: PASS\n");
    return 0;
}
"""


class PciAdapterKernelHostTests(unittest.TestCase):
    def test_pci_adapter_kernel_mode(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nv-pci-adapter-kernel-") as tmp:
            root = pathlib.Path(tmp)
            linux_dir = root / "inc" / "linux"
            gen_dir = root / "inc" / "generated"
            linux_dir.mkdir(parents=True)
            gen_dir.mkdir(parents=True)

            linux_headers = {
                "types.h": MOCK_TYPES_H,
                "version.h": MOCK_VERSION_H,
                "bitops.h": MOCK_BITOPS_H,
                "atomic.h": MOCK_ATOMIC_H,
                "kref.h": MOCK_KREF_H,
                "list.h": MOCK_LIST_H,
                "mutex.h": MOCK_MUTEX_H,
                "spinlock.h": MOCK_SPINLOCK_H,
                "sched.h": MOCK_SCHED_H,
                "workqueue.h": MOCK_WORKQUEUE_H,
                "slab.h": MOCK_SLAB_H,
                "delay.h": MOCK_DELAY_H,
                "jiffies.h": MOCK_JIFFIES_H,
                "io.h": MOCK_IO_H,
                "io-64-nonatomic-lo-hi.h": MOCK_EMPTY_H,
                "string.h": MOCK_EMPTY_H,
                "module.h": MOCK_MODULE_H,
                "moduleparam.h": MOCK_MODULEPARAM_H,
                "dma-mapping.h": MOCK_DMA_MAPPING_H,
                "pm_runtime.h": MOCK_PM_RUNTIME_H,
                "vgaarb.h": MOCK_VGAARB_H,
                "pci.h": MOCK_PCI_H,
                "iommu.h": MOCK_IOMMU_H,
                "dma-map-ops.h": MOCK_DMA_MAP_OPS_H,
                "ktime.h": MOCK_KTIME_H,
            }
            for name, content in linux_headers.items():
                (linux_dir / name).write_text(content, encoding="utf-8")
            (linux_dir / "device").mkdir(parents=True)
            (linux_dir / "device" / "bus.h").write_text(MOCK_BUS_H, encoding="utf-8")
            (gen_dir / "utsrelease.h").write_text(MOCK_UTSRELEASE_H, encoding="utf-8")

            harness = root / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = root / "pci_adapter_kernel_test"

            compile_res = subprocess.run(
                cc_cmd()
                + [
                    "-std=gnu11",
                    "-UNDEBUG",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wno-sign-compare",
                    "-Wno-unused-parameter",
                    "-DCONFIG_PM=1",
                    f"-I{root / 'inc'}",
                    f"-I{NVIDIA_INC}",
                    f"-I{COMMON_INC}",
                    str(PCI_ADAPTER_C),
                    str(harness),
                    "-o",
                    str(binary),
                ],
                check=False,
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\n{compile_res.stderr}",
            )

            run_res = run_probe(
                binary,
                "pci_adapter_kernel",
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertIn("pci_adapter_kernel: PASS", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
