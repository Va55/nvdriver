#!/usr/bin/env python3
"""Host C unit tests for unmodified kernel-open/nvidia/pci_driver.c.

Compiles unmodified kernel-open/nvidia/pci_driver.c (with -DCONFIG_PCI_IOV=1) against
the repository's real kernel-open/nvidia headers and mock Linux PCI/workqueue headers.
Captures the real `struct pci_driver` passed to `pci_register_driver()` and drives:
  1. `nv_rs_pci_driver_register()` / `nv_rs_pci_driver_unregister()` rollback paths
     (queue init failure, pci_register_driver failure, platform_driver failure, clean exit).
  2. `probe()` admission/VF/boot0-0xffffffff/0xbadxxxxx rejection, `register_open` rollback,
     and healthy probe with RMAPI reader lease balance.
  3. `sriov_configure()` validation (<0, assigned VFs -EBUSY, non-physfn -ENODEV, limit
     exceeded -ERANGE, enable/disable) and deferred SR-IOV disable during `remove()`
     (including `device_trylock` busy requeue, rebind probe `-EBUSY` guard, and drain).
  4. `remove()` quiescence signaling (`nv_rs_modeset_dma_note_gpu_quiescence`),
     asleep-GPU restore drop, deferred vs immediate PCI DMA unmap, and gate reopen.
  5. `shutdown()` modeset unregister, bounded worker stop, and `pci_clear_master()`.
  6. PCIe AER `error_detected` / `slot_reset` / `resume` recovery:
     - permanent failure -> DISCONNECT; worker timeout -> DISCONNECT; locked diagnostic open
       revokes bus master + marks suspend teardown skipped; healthy -> NEED_RESET.
     - `slot_reset`: permanent quarantine confirms bus master off and retries retained cleanup;
       `verify_alive` failure disables device and disconnects; healthy clears suspend DMA
       revocation, restores bus master via lease, and schedules engine events (`RECOVERED`);
       diagnostic-only GPU preserves bus master OFF and DMA revocation (`RECOVERED`).
"""
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/vm"))
sys.path.insert(0, str(ROOT / "tests/offline"))
from cc_helper import cc_cmd, run_probe  # noqa: E402
from pci_driver_param_mocks import MOCK_CTYPE_H, MOCK_KERNEL_H, MOCK_PARAM_CB  # noqa: E402

NVIDIA_DIR = ROOT / "kernel-open/nvidia"
PCI_DRIVER_C = NVIDIA_DIR / "pci_driver.c"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/types.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned int uint;
typedef unsigned int gfp_t;
typedef uint64_t resource_size_t;
typedef uint64_t dma_addr_t;
typedef uint64_t phys_addr_t;

#define U16_MAX ((u16)0xffffu)
#define U32_MAX ((u32)0xffffffffu)
#define GFP_KERNEL 0u
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#endif
"""

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
#include <linux/types.h>
struct list_head { struct list_head *next, *prev; };
#define LIST_HEAD_INIT(name) { &(name), &(name) }
#define LIST_HEAD(name) struct list_head name = LIST_HEAD_INIT(name)
static inline void INIT_LIST_HEAD(struct list_head *l) { l->next = l; l->prev = l; }
static inline bool list_empty(const struct list_head *h) { return h->next == h; }
static inline void list_add_tail(struct list_head *n, struct list_head *h)
{
    struct list_head *prev = h->prev;
    n->next = h;
    n->prev = prev;
    prev->next = n;
    h->prev = n;
}
static inline void list_del(struct list_head *e)
{
    e->prev->next = e->next;
    e->next->prev = e->prev;
    e->next = e->prev = e;
}
#define list_for_each_entry(pos, head, member) \
    for ((pos) = container_of((head)->next, typeof(*(pos)), member); \
         &(pos)->member != (head); \
         (pos) = container_of((pos)->member.next, typeof(*(pos)), member))
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex { int locked; };
#define DEFINE_MUTEX(name) struct mutex name = { .locked = 0 }
void mutex_lock(struct mutex *m);
void mutex_unlock(struct mutex *m);
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *kzalloc(size_t size, gfp_t flags);
void kfree(const void *ptr);
#endif
"""

MOCK_MODULE_H = r"""
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/types.h>
#define module_param(name, type, perm) \
    static const void *const __mock_param_##name __attribute__((unused)) = &(name)
#define MODULE_PARM_DESC(name, desc)
""" + MOCK_PARAM_CB + r"""
#endif
"""

MOCK_WAIT_H = r"""
#ifndef _MOCK_LINUX_WAIT_H
#define _MOCK_LINUX_WAIT_H
typedef struct { int wake_calls; } wait_queue_head_t;
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = { 0 }
void wake_up_all(wait_queue_head_t *q);
extern int mock_wait_event_timeout_rc;
#define wait_event(wq, cond) do { while (!(cond)) { break; } } while (0)
#define wait_event_timeout(wq, cond, timeout) \
    ((cond) ? 1 : (mock_wait_event_timeout_rc ? ((void)(cond), 1) : 0))
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct { work_func_t func; };
struct delayed_work { struct work_struct work; unsigned long delay; };
struct workqueue_struct { const char *name; int active; };
static inline struct delayed_work *to_delayed_work(struct work_struct *w)
{
    return container_of(w, struct delayed_work, work);
}
#define INIT_DELAYED_WORK(dw, fn) do { (dw)->work.func = (fn); (dw)->delay = 0; } while (0)
struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags);
void destroy_workqueue(struct workqueue_struct *wq);
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
static inline unsigned long msecs_to_jiffies(unsigned int m) { return m; }
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>

struct attribute { const char *name; };
struct attribute_group { struct attribute **attrs; };
struct device_driver { const char *name; const void *pm; };
struct driver_attribute {
    struct attribute attr;
    ssize_t (*store)(struct device_driver *drv, const char *buf, size_t count);
};
#define DRIVER_ATTR_WO(_name) \
    struct driver_attribute driver_attr_##_name = { .attr = { .name = #_name }, .store = _name##_store }
#define ATTRIBUTE_GROUPS(_name) \
    static const struct attribute_group _name##_group = { .attrs = _name##_attrs }; \
    static const struct attribute_group *_name##_groups[] = { &_name##_group, NULL }

struct bus_type { const char *name; };
extern struct bus_type pci_bus_type;

struct device {
    const char *name;
    void *driver_data;
    int refcount;
    bool locked;
};

struct pci_bus {
    int domain_nr;
    unsigned char number;
    bool ari_enabled;
};

struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    struct pci_driver *driver;
    unsigned int devfn;
    u16 vendor, device, subsystem_vendor, subsystem_device;
    u32 class;
    bool is_virtfn;
    bool is_physfn;
    bool d3cold_allowed;
    bool enabled;
    bool bus_master;
    int num_vfs;
    int vfs_assigned;
    u16 pci_command;
};

struct pci_device_id {
    u32 vendor, device, subvendor, subdevice, class, class_mask;
};

typedef enum {
    pci_channel_io_normal = 1,
    pci_channel_io_frozen = 2,
    pci_channel_io_perm_failure = 3,
} pci_channel_state_t;

typedef unsigned int pci_ers_result_t;
#define PCI_ERS_RESULT_NONE       1u
#define PCI_ERS_RESULT_CAN_RECOVER 2u
#define PCI_ERS_RESULT_NEED_RESET 3u
#define PCI_ERS_RESULT_DISCONNECT 4u
#define PCI_ERS_RESULT_RECOVERED  5u

struct pci_error_handlers {
    pci_ers_result_t (*error_detected)(struct pci_dev *dev, pci_channel_state_t state);
    pci_ers_result_t (*slot_reset)(struct pci_dev *dev);
    void (*resume)(struct pci_dev *dev);
};

struct pci_driver {
    const char *name;
    const struct pci_device_id *id_table;
    int (*probe)(struct pci_dev *dev, const struct pci_device_id *id);
    void (*remove)(struct pci_dev *dev);
    int (*sriov_configure)(struct pci_dev *dev, int num_vfs);
    void (*shutdown)(struct pci_dev *dev);
    const struct pci_error_handlers *err_handler;
    const struct attribute_group **groups;
    struct device_driver driver;
};

#define PCI_ANY_ID (~0u)
#define PCI_BASE_CLASS_DISPLAY 0x03
#define PCI_COMMAND 0x04
#define PCI_COMMAND_MASTER 0x04
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)
#define PCI_DEVFN(slot, func) ((((slot) & 0x1f) << 3) | ((func) & 0x07))

static inline struct pci_dev *to_pci_dev(struct device *d) { return (struct pci_dev *)d; }
static inline int pci_domain_nr(const struct pci_bus *b) { return b ? b->domain_nr : 0; }
static inline const char *pci_name(const struct pci_dev *p) { return p->dev.name; }
static inline void pci_set_drvdata(struct pci_dev *p, void *d) { p->dev.driver_data = d; }
static inline void *pci_get_drvdata(struct pci_dev *p) { return p->dev.driver_data; }
static inline bool pci_ari_enabled(struct pci_bus *b) { return b && b->ari_enabled; }
static inline bool pci_is_enabled(struct pci_dev *p) { return p->enabled; }
static inline int pci_num_vf(struct pci_dev *p) { return p->num_vfs; }
static inline int pci_vfs_assigned(struct pci_dev *p) { return p->vfs_assigned; }

int pci_register_driver(struct pci_driver *drv);
void pci_unregister_driver(struct pci_driver *drv);
struct pci_dev *pci_dev_get(struct pci_dev *dev);
void pci_dev_put(struct pci_dev *dev);
void put_device(struct device *dev);
struct device *bus_find_device_by_name(struct bus_type *bus, struct device *start, const char *name);
int device_trylock(struct device *dev);
void device_unlock(struct device *dev);
int pci_dev_trylock(struct pci_dev *dev);
void pci_dev_unlock(struct pci_dev *dev);
int pci_enable_sriov(struct pci_dev *dev, int nr_virtfn);
void pci_disable_sriov(struct pci_dev *dev);
void pci_clear_master(struct pci_dev *dev);
int pci_enable_device_mem(struct pci_dev *dev);
void pci_disable_device(struct pci_dev *dev);
int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val);
int pm_runtime_resume_and_get(struct device *dev);
int pm_runtime_put_noidle(struct device *dev);
void dev_info(const struct device *dev, const char *fmt, ...);
void dev_warn(const struct device *dev, const char *fmt, ...);
void dev_err(const struct device *dev, const char *fmt, ...);
#endif
"""

MOCK_DELAY_H = r"""
#ifndef _MOCK_LINUX_DELAY_H
#define _MOCK_LINUX_DELAY_H
void udelay(unsigned long us);
#endif
"""

MOCK_EMPTY_H = "/* mock header */\n"

HARNESS_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/delay.h>
#include <linux/list.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include "acpi_power_adapter.h"
#include "dma_adapter.h"
#include "dmabuf_p2p.h"
#include "entry_gate.h"
#include "gpu_owner.h"
#include "hwmon_adapter.h"
#include "modeset_iface_exports.h"
#include "pci_adapter.h"
#include "pci_driver.h"
#include "platform_driver.h"
#include "rmapi_node.h"
#include "sriov_reveal.h"
#include "uvm_node.h"

/* ---------------- Mock Linux core & driver subsystem state ---------------- */

struct bus_type pci_bus_type = { .name = "pci" };
int mock_wait_event_timeout_rc = 0;

static int mock_live_allocs = 0;
void *kzalloc(size_t size, gfp_t flags)
{
    (void)flags;
    void *p = calloc(1, size);
    if (p)
        mock_live_allocs++;
    return p;
}
void kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

static int mock_mutex_depth = 0;
void mutex_lock(struct mutex *m) { assert(!m->locked); m->locked = 1; mock_mutex_depth++; }
void mutex_unlock(struct mutex *m) { assert(m->locked); m->locked = 0; mock_mutex_depth--; }
void wake_up_all(wait_queue_head_t *q) { q->wake_calls++; }

static struct workqueue_struct mock_wq_storage = { .name = "nv_rs_sriov", .active = 0 };
static struct delayed_work *mock_queued_dwork = NULL;
static int mock_wq_queue_calls = 0;
static int mock_wq_destroy_calls = 0;
static bool mock_wq_alloc_fail = false;

struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags)
{
    (void)fmt; (void)flags;
    if (mock_wq_alloc_fail)
        return NULL;
    assert(mock_wq_storage.active == 0);
    mock_wq_storage.active = 1;
    return &mock_wq_storage;
}
void destroy_workqueue(struct workqueue_struct *wq)
{
    assert(wq == &mock_wq_storage && wq->active == 1);
    wq->active = 0;
    mock_wq_destroy_calls++;
}
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
    assert(wq == &mock_wq_storage && wq->active == 1);
    dwork->delay = delay;
    mock_queued_dwork = dwork;
    mock_wq_queue_calls++;
    return true;
}

static struct pci_driver *mock_registered_driver = NULL;
static int mock_pci_register_ret = 0;
static int mock_pci_unregister_calls = 0;

int pci_register_driver(struct pci_driver *drv)
{
    if (mock_pci_register_ret)
        return mock_pci_register_ret;
    mock_registered_driver = drv;
    return 0;
}
void pci_unregister_driver(struct pci_driver *drv)
{
    assert(drv == mock_registered_driver);
    mock_pci_unregister_calls++;
    mock_registered_driver = NULL;
}

struct pci_dev *pci_dev_get(struct pci_dev *dev) { dev->dev.refcount++; return dev; }
void pci_dev_put(struct pci_dev *dev) { assert(dev->dev.refcount > 0); dev->dev.refcount--; }
void put_device(struct device *dev) { assert(dev->refcount > 0); dev->refcount--; }

static struct device *mock_bus_find_dev = NULL;
struct device *bus_find_device_by_name(struct bus_type *bus, struct device *start, const char *name)
{
    (void)bus; (void)start;
    if (mock_bus_find_dev && strcmp(mock_bus_find_dev->name, name) == 0) {
        mock_bus_find_dev->refcount++;
        return mock_bus_find_dev;
    }
    return NULL;
}

static bool mock_dev_trylock_ok = true;
int device_trylock(struct device *dev)
{
    if (!mock_dev_trylock_ok || dev->locked)
        return 0;
    dev->locked = true;
    return 1;
}
void device_unlock(struct device *dev) { assert(dev->locked); dev->locked = false; }
int pci_dev_trylock(struct pci_dev *dev) { return device_trylock(&dev->dev); }
void pci_dev_unlock(struct pci_dev *dev) { device_unlock(&dev->dev); }

static int mock_sriov_enable_ret = 0;
static int mock_sriov_disable_calls = 0;
int pci_enable_sriov(struct pci_dev *dev, int nr_virtfn)
{
    if (mock_sriov_enable_ret)
        return mock_sriov_enable_ret;
    dev->num_vfs = nr_virtfn;
    return 0;
}
void pci_disable_sriov(struct pci_dev *dev)
{
    mock_sriov_disable_calls++;
    dev->num_vfs = 0;
}

static int mock_event_seq = 0;
static int mock_clear_master_calls = 0;
static int mock_clear_master_seq = 0;
static bool mock_pci_command_master_sticky = false;
static int mock_enable_mem_ret = 0;
static int mock_disable_dev_calls = 0;
void pci_clear_master(struct pci_dev *dev)
{
    dev->bus_master = false;
    if (!mock_pci_command_master_sticky)
        dev->pci_command &= (u16)~PCI_COMMAND_MASTER;
    mock_clear_master_calls++;
    mock_clear_master_seq = ++mock_event_seq;
}
int pci_enable_device_mem(struct pci_dev *dev)
{
    if (mock_enable_mem_ret)
        return mock_enable_mem_ret;
    dev->enabled = true;
    return 0;
}
void pci_disable_device(struct pci_dev *dev) { dev->enabled = false; mock_disable_dev_calls++; }
int pci_read_config_word(const struct pci_dev *dev, int where, u16 *val)
{
    assert(where == PCI_COMMAND);
    *val = dev->pci_command;
    return 0;
}
int pm_runtime_resume_and_get(struct device *dev) { (void)dev; return 0; }
int pm_runtime_put_noidle(struct device *dev) { (void)dev; return 0; }
int param_get_int(char *buffer, const struct kernel_param *kp) { (void)buffer; (void)kp; return 0; }
void dev_info(const struct device *dev, const char *fmt, ...) { assert(dev); (void)fmt; }
void dev_warn(const struct device *dev, const char *fmt, ...) { assert(dev); (void)fmt; }
void dev_err(const struct device *dev, const char *fmt, ...) { assert(dev); (void)fmt; }
void udelay(unsigned long us) { (void)us; }

/* ---------------- Driver subsystem mocks ---------------- */

struct nv_rs_pci {
    struct pci_dev *pdev;
    int refcount;
    bool removed;
    bool suspend_dma_revoked;
    bool bm_enabled;
    int bm_set_ret;
};

struct nv_rs_gpu_owner {
    struct nv_rs_pci *lease;
    int state_tok;
    bool aer_recovering;
    bool diag_locked;
    bool diagnostic_only;
};

static struct nv_rs_pci mock_lease;
static struct nv_rs_gpu_owner mock_owner;

static bool mock_admitted = true;
bool nv_rs_pci_admitted(u8 cls, u32 sub, u16 ven, u16 dev, u16 sven, u16 sdev, bool named)
{ (void)cls; (void)sub; (void)ven; (void)dev; (void)sven; (void)sdev; (void)named; return mock_admitted; }

static int mock_pci_open_ret = 0;
int nv_rs_pci_open(struct pci_dev *pdev, struct nv_rs_pci **out)
{
    if (mock_pci_open_ret)
        return mock_pci_open_ret;
    memset(&mock_lease, 0, sizeof(mock_lease));
    mock_lease.pdev = pdev;
    mock_lease.refcount = 1;
    *out = &mock_lease;
    return 0;
}
bool nv_rs_pci_get(struct nv_rs_pci *pci) { if (!pci) return false; pci->refcount++; return true; }
void nv_rs_pci_put(struct nv_rs_pci *pci) { assert(pci && pci->refcount > 0); pci->refcount--; }
void nv_rs_pci_mark_removed(struct nv_rs_pci *pci) { pci->removed = true; }
static u32 mock_boot0 = 0x172000a1u, mock_boot1 = 0u, mock_boot42 = 0x172000a1u;
int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 offset, u32 *value)
{
    (void)pci;
    if (offset == 0) *value = mock_boot0;
    else if (offset == 4) *value = mock_boot1;
    else if (offset == 0xa00) *value = mock_boot42;
    else *value = 0;
    return 0;
}
static int mock_ro_exit_calls = 0;
void nv_rs_pci_ro_exit(void) { mock_ro_exit_calls++; }
static int mock_revoke_bm_calls = 0;
void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *pci)
{
    mock_revoke_bm_calls++;
    pci->suspend_dma_revoked = true;
    pci->bm_enabled = false;
}
bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *pci) { return pci->suspend_dma_revoked; }
bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *pci)
{
    bool prev = pci->suspend_dma_revoked;
    pci->suspend_dma_revoked = false;
    return prev;
}
int nv_rs_pci_bus_master(struct nv_rs_pci *pci, bool enable)
{
    if (enable && pci->suspend_dma_revoked)
        return -EACCES;
    if (pci->bm_set_ret)
        return pci->bm_set_ret;
    pci->bm_enabled = enable;
    return 0;
}
static int mock_pm_holds_retire_calls = 0;
void nv_rs_pci_pm_holds_retire_all(struct nv_rs_pci *pci) { (void)pci; mock_pm_holds_retire_calls++; }
static int mock_flr_ret = 0;
int nv_rs_pci_flr_unbound(struct pci_dev *pdev) { (void)pdev; return mock_flr_ret; }

/* gpu_owner mocks */
static int mock_queue_init_ret = 0;
static int mock_queue_destroy_calls = 0;
static int mock_owner_create_ret = 0;
static int mock_owner_reg_open_ret = 0;
static int mock_owner_remove_calls = 0;
static int mock_owner_unreg_open_calls = 0;
static bool mock_worker_stop_ok = true;
static int mock_worker_stop_bounded_calls = 0;
static struct nv_rs_gpu_owner *mock_worker_stop_bounded_last_owner = NULL;
static unsigned int mock_worker_stop_bounded_last_ms = 0;
static int mock_worker_stop_bounded_seq = 0;
static bool mock_wait_diag_ok = true;

int nv_rs_gpu_owner_queue_init(void) { return mock_queue_init_ret; }
void nv_rs_gpu_owner_queue_destroy(void) { mock_queue_destroy_calls++; }
int nv_rs_gpu_owner_create(struct nv_rs_pci *pci, const struct nv_rs_probe_info *info, struct nv_rs_gpu_owner **out)
{
    (void)info;
    if (mock_owner_create_ret)
        return mock_owner_create_ret;
    memset(&mock_owner, 0, sizeof(mock_owner));
    mock_owner.lease = pci;
    *out = &mock_owner;
    return 0;
}
int nv_rs_gpu_owner_register_open(struct nv_rs_gpu_owner *o) { (void)o; return mock_owner_reg_open_ret; }
void nv_rs_gpu_owner_unregister_open(struct nv_rs_gpu_owner *o) { (void)o; mock_owner_unreg_open_calls++; }
void nv_rs_gpu_owner_remove(struct nv_rs_gpu_owner *o)
{
    mock_owner_remove_calls++;
    if (o && o->lease) {
        nv_rs_pci_put(o->lease);
        o->lease = NULL;
    }
}
void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *o) { return &o->state_tok; }
struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *o)
{
    if (!o || !o->lease)
        return NULL;
    nv_rs_pci_get(o->lease);
    return o->lease;
}
bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *o)
{
    if (o->diag_locked) return false;
    o->diag_locked = true;
    return true;
}
void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *o) { assert(o->diag_locked); o->diag_locked = false; }
bool nv_rs_gpu_owner_wait_diagnostic_open(struct nv_rs_gpu_owner *o, unsigned int ms) { (void)o; (void)ms; return mock_wait_diag_ok; }
int nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *o) { (void)o; return 0; }
static struct pci_dev *mock_worker_stop_reenable_bm_pdev = NULL;
bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *o, unsigned int ms)
{
    mock_worker_stop_bounded_calls++;
    mock_worker_stop_bounded_last_owner = o;
    mock_worker_stop_bounded_last_ms = ms;
    mock_worker_stop_bounded_seq = ++mock_event_seq;
    if (mock_worker_stop_reenable_bm_pdev) {
        mock_worker_stop_reenable_bm_pdev->bus_master = true;
        mock_worker_stop_reenable_bm_pdev->pci_command |= PCI_COMMAND_MASTER;
    }
    return mock_worker_stop_ok;
}
void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *o, bool v) { o->aer_recovering = v; }
void nv_rs_open_trace(const char *where) { (void)where; }
bool nv_rs_runtime_engines(void) { return true; }
void nv_rs_gsp_clk_override_exit(void) {}
void nv_rs_laptop_tgp_exit(void) {}

/* ACPI / hwmon / platform / SR-IOV / entry_gate / modeset / RMAPI / PM mocks */
static int mock_acpi_exit_calls = 0, mock_acpi_reg_calls = 0, mock_acpi_unreg_calls = 0;
int nv_rs_acpi_power_init(void) { return 0; }
void nv_rs_acpi_power_exit(void) { mock_acpi_exit_calls++; }
int nv_rs_acpi_power_register(struct pci_dev *p) { (void)p; mock_acpi_reg_calls++; return 0; }
void nv_rs_acpi_power_unregister(struct pci_dev *p) { (void)p; mock_acpi_unreg_calls++; }

static int mock_hwmon_reg_calls = 0, mock_hwmon_unreg_calls = 0;
int nv_rs_hwmon_register(struct pci_dev *p) { (void)p; mock_hwmon_reg_calls++; return 0; }
void nv_rs_hwmon_unregister(struct pci_dev *p) { (void)p; mock_hwmon_unreg_calls++; }

static int mock_plat_reg_ret = 0, mock_plat_unreg_calls = 0;
int nv_rs_platform_driver_register(void) { return mock_plat_reg_ret; }
void nv_rs_platform_driver_unregister(void) { mock_plat_unreg_calls++; }

static int mock_sriov_eff_limit = 4;
void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *p) { (void)p; }
bool nv_rs_sriov_is_armed(void) { return false; }
bool nv_rs_sriov_is_target_dev(const struct pci_dev *p) { (void)p; return false; }
int nv_rs_sriov_effective_limit(const struct pci_dev *p) { (void)p; return mock_sriov_eff_limit; }

static int mock_gate_open_calls = 0;
void nv_rs_gate_open(const void *dev) { (void)dev; mock_gate_open_calls++; }

static int mock_modeset_unreg_calls = 0;
static int mock_modeset_unreg_seq = 0;
static int mock_modeset_quiesce_calls = 0;
static bool mock_modeset_last_quiescent = false;
static bool mock_modeset_quiesce_ret = true;
bool nv_rs_modeset_unregister_gpu(u32 gpu_id)
{
    (void)gpu_id;
    mock_modeset_unreg_calls++;
    mock_modeset_unreg_seq = ++mock_event_seq;
    return true;
}
bool nv_rs_modeset_dma_note_gpu_quiescence(u32 gpu_id, bool q)
{ (void)gpu_id; mock_modeset_quiesce_calls++; mock_modeset_last_quiescent = q; return mock_modeset_quiesce_ret; }

static void (*mock_reader_release)(void *) = NULL;
static void *mock_reader_cookie = NULL;
static int mock_rmapi_gpu_remove_calls = 0;
static int mock_rmapi_stop_reclaim_calls = 0;
static int mock_rmapi_engine_events_calls = 0;
static bool mock_defer_dma_unmap = false;
static int mock_unmap_pci_dma_calls = 0;

int nv_rs_rmapi_node_gpu_add_owned(struct pci_dev *p, u32 boot0, struct nv_rs_gpu_owner *o)
{ (void)p; (void)boot0; (void)o; return 0; }
int nv_rs_rmapi_node_gpu_reader(struct pci_dev *p, int (*r)(void *, u64, u32 *), void (*rel)(void *), void *c)
{ (void)p; (void)r; mock_reader_release = rel; mock_reader_cookie = c; return 0; }
int nv_rs_rmapi_node_gpu_runtime(struct pci_dev *p, struct nv_rs_gpu_owner *o) { (void)p; (void)o; return 0; }
void nv_rs_rmapi_node_gpu_remove(struct pci_dev *p)
{
    (void)p;
    mock_rmapi_gpu_remove_calls++;
    if (mock_reader_release) {
        mock_reader_release(mock_reader_cookie);
        mock_reader_release = NULL;
        mock_reader_cookie = NULL;
    }
}
void nv_rs_rmapi_node_release_power_slot(u32 gpu_id) { (void)gpu_id; }
void nv_rs_rmapi_stop_backing_reclaim(void) { mock_rmapi_stop_reclaim_calls++; }
void nv_rs_rmapi_engine_events_later(void) { mock_rmapi_engine_events_calls++; }
bool nv_rs_rmapi_defer_pci_dma_unmap(struct nv_rs_pci *l) { (void)l; return mock_defer_dma_unmap; }
void nv_rs_rmapi_unmap_pci_dma(struct nv_rs_pci *l) { (void)l; mock_unmap_pci_dma_calls++; }

static bool mock_ga10x_is_asleep = false;
static int mock_ga10x_restore_calls = 0;
static bool mock_ga10x_last_powered = true;
bool nv_rs_ga10x_asleep(u32 gpu_id) { (void)gpu_id; return mock_ga10x_is_asleep; }
int nv_rs_ga10x_sleep_restore(u32 gpu_id, bool powered)
{ (void)gpu_id; mock_ga10x_restore_calls++; mock_ga10x_last_powered = powered; mock_ga10x_is_asleep = false; return 0; }
void nv_rs_ga10x_sleep_reserve(u32 gpu_id, bool reserve) { (void)gpu_id; (void)reserve; }

static int mock_suspend_cleanup_ret = 0;
static int mock_mark_skip_calls = 0;
static u32 mock_quarantine_state = 0;
static int mock_retry_retained_calls = 0;
static int mock_verify_alive_ret = 0;
int nv_rs_gpu_pm_suspend_cleanup(u32 gpu_id, bool removing) { (void)gpu_id; (void)removing; return mock_suspend_cleanup_ret; }
void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 gpu_id) { (void)gpu_id; mock_mark_skip_calls++; }
u32 nv_rs_gpu_pm_quarantine_state(u32 gpu_id) { (void)gpu_id; return mock_quarantine_state; }
int nv_rs_gpu_pm_retry_retained_cleanup(u32 gpu_id) { (void)gpu_id; mock_retry_retained_calls++; return 0; }
int nv_rs_gpu_pm_verify_alive(void *storage) { (void)storage; return mock_verify_alive_ret; }
bool nv_rs_gpu_is_diagnostic_only(const void *storage) { (void)storage; return mock_owner.diagnostic_only; }

static bool mock_has_retained_val = false;
static unsigned int mock_free_retained_calls = 0;
bool nv_rs_has_retained(struct device *dev) { (void)dev; return mock_has_retained_val; }
unsigned int nv_rs_free_retained(struct device *dev) { (void)dev; mock_free_retained_calls++; return 2; }

/* ---------------- Test cases ---------------- */

static void test_register_and_rollback(void)
{
    /* 1. queue_init failure destroys SR-IOV wq cleanly. */
    mock_queue_init_ret = -ENOMEM;
    mock_wq_destroy_calls = 0;
    assert(nv_rs_pci_driver_register() == -ENOMEM);
    assert(mock_wq_destroy_calls == 1 && mock_wq_storage.active == 0);
    mock_queue_init_ret = 0;

    /* 2. pci_register_driver failure unwinds ACPI, SR-IOV wq, and owner queue. */
    mock_pci_register_ret = -EBUSY;
    mock_acpi_exit_calls = 0;
    mock_queue_destroy_calls = 0;
    assert(nv_rs_pci_driver_register() == -EBUSY);
    assert(mock_acpi_exit_calls == 1 && mock_queue_destroy_calls == 1 && mock_wq_storage.active == 0);
    mock_pci_register_ret = 0;

    /* 3. platform_driver failure unregisters PCI driver and cleans up everything. */
    mock_plat_reg_ret = -ENODEV;
    mock_pci_unregister_calls = 0;
    mock_rmapi_stop_reclaim_calls = 0;
    mock_ro_exit_calls = 0;
    assert(nv_rs_pci_driver_register() == -ENODEV);
    assert(mock_pci_unregister_calls == 1 && mock_rmapi_stop_reclaim_calls == 1 && mock_ro_exit_calls == 1);
    assert(mock_registered_driver == NULL && mock_wq_storage.active == 0);
    mock_plat_reg_ret = 0;

    /* 4. Healthy register exposes all driver callbacks. */
    assert(nv_rs_pci_driver_register() == 0);
    assert(mock_registered_driver != NULL);
    assert(mock_registered_driver->probe != NULL && mock_registered_driver->remove != NULL);
    assert(mock_registered_driver->sriov_configure != NULL && mock_registered_driver->shutdown != NULL);
    assert(mock_registered_driver->err_handler != NULL);
}

static void test_probe_sriov_remove_and_shutdown(void)
{
    struct pci_bus bus = { .domain_nr = 0, .number = 0x10, .ari_enabled = true };
    struct pci_dev pdev = {
        .dev = { .name = "0000:10:00.0", .refcount = 1 },
        .bus = &bus, .devfn = PCI_DEVFN(0, 0),
        .vendor = 0x10de, .device = 0x2204, .subsystem_vendor = 0x10de, .subsystem_device = 0x1467,
        .class = PCI_BASE_CLASS_DISPLAY << 16, .is_physfn = true, .enabled = true, .bus_master = true,
    };

    /* Rejected by pci_admitted -> -ENODEV */
    mock_admitted = false;
    assert(mock_registered_driver->probe(&pdev, NULL) == -ENODEV);
    mock_admitted = true;

    /* VF probe refused -> -ENODEV */
    pdev.is_virtfn = true;
    assert(mock_registered_driver->probe(&pdev, NULL) == -ENODEV);
    pdev.is_virtfn = false;

    /* Bus-fault boot0 (0xffffffff / 0xbadxxxxx) -> -ENODEV and lease cleaned up */
    mock_boot0 = U32_MAX;
    assert(mock_registered_driver->probe(&pdev, NULL) == -ENODEV);
    assert(mock_lease.removed && mock_lease.refcount == 0);
    mock_boot0 = 0xbadf1000u;
    assert(mock_registered_driver->probe(&pdev, NULL) == -ENODEV);
    assert(mock_lease.removed && mock_lease.refcount == 0);
    mock_boot0 = 0x172000a1u;

    /* register_open failure unregisters ACPI and removes owner */
    mock_owner_reg_open_ret = -EIO;
    mock_acpi_unreg_calls = 0;
    mock_owner_remove_calls = 0;
    assert(mock_registered_driver->probe(&pdev, NULL) == -EIO);
    assert(mock_acpi_unreg_calls == 1 && mock_owner_remove_calls == 1 && mock_lease.refcount == 0);
    mock_owner_reg_open_ret = 0;

    /* Healthy probe */
    assert(mock_registered_driver->probe(&pdev, NULL) == 0);
    assert(pci_get_drvdata(&pdev) == &mock_owner && mock_lease.refcount == 2); /* owner + rmapi reader */
    pdev.driver = mock_registered_driver;

    /* SR-IOV configure validation & enable/disable */
    assert(mock_registered_driver->sriov_configure(&pdev, -1) == -EINVAL);
    mock_sriov_eff_limit = 4;
    assert(mock_registered_driver->sriov_configure(&pdev, 5) == -ERANGE);
    assert(mock_registered_driver->sriov_configure(&pdev, 2) == 2 && pdev.num_vfs == 2);
    pdev.vfs_assigned = 1;
    assert(mock_registered_driver->sriov_configure(&pdev, 0) == -EBUSY);
    pdev.vfs_assigned = 0;

    /* Shutdown unregisters modeset, stops runtime worker (3000 ms), then clears bus master */
    pdev.bus_master = true;
    mock_modeset_unreg_calls = 0;
    mock_modeset_unreg_seq = 0;
    mock_worker_stop_bounded_calls = 0;
    mock_worker_stop_bounded_last_owner = NULL;
    mock_worker_stop_bounded_last_ms = 0;
    mock_worker_stop_bounded_seq = 0;
    mock_clear_master_calls = 0;
    mock_clear_master_seq = 0;
    mock_registered_driver->shutdown(&pdev);
    assert(mock_modeset_unreg_calls == 1);
    assert(mock_worker_stop_bounded_calls == 1 &&
           mock_worker_stop_bounded_last_owner == &mock_owner &&
           mock_worker_stop_bounded_last_ms == 3000u);
    assert(!pdev.bus_master && mock_clear_master_calls == 1);
    assert(mock_modeset_unreg_seq < mock_worker_stop_bounded_seq);
    assert(mock_worker_stop_bounded_seq < mock_clear_master_seq);

    /* Remove with unassigned VFs queues deferred disable work, drops asleep GPU, notes quiescence */
    mock_ga10x_is_asleep = true;
    mock_ga10x_restore_calls = 0;
    mock_suspend_cleanup_ret = -EIO; /* failed teardown -> quiescent=false */
    mock_modeset_quiesce_calls = 0;
    mock_defer_dma_unmap = false;
    mock_unmap_pci_dma_calls = 0;
    mock_hwmon_unreg_calls = 0;
    mock_owner_unreg_open_calls = 0;
    mock_rmapi_gpu_remove_calls = 0;
    mock_pm_holds_retire_calls = 0;
    mock_queued_dwork = NULL;
    mock_registered_driver->remove(&pdev);
    pdev.driver = NULL;
    assert(pci_get_drvdata(&pdev) == NULL && mock_lease.refcount == 0);
    assert(mock_hwmon_unreg_calls == 1 && mock_owner_unreg_open_calls == 1);
    assert(mock_rmapi_gpu_remove_calls == 1 && mock_pm_holds_retire_calls == 1);
    assert(mock_ga10x_restore_calls == 1 && !mock_ga10x_last_powered);
    assert(mock_modeset_quiesce_calls == 1 && !mock_modeset_last_quiescent);
    assert(mock_unmap_pci_dma_calls == 1 && mock_queued_dwork != NULL);

    /* Rebind probe while deferred SR-IOV teardown is pending must return -EBUSY! */
    assert(mock_registered_driver->probe(&pdev, NULL) == -EBUSY);

    /* Run deferred work while device_trylock is contended -> requeues without disabling yet */
    mock_dev_trylock_ok = false;
    mock_sriov_disable_calls = 0;
    int q_before = mock_wq_queue_calls;
    mock_queued_dwork->work.func(&mock_queued_dwork->work);
    assert(mock_wq_queue_calls == q_before + 1 && mock_sriov_disable_calls == 0);
    assert(mock_registered_driver->probe(&pdev, NULL) == -EBUSY);

    /* Run deferred work when lock is free -> disables SR-IOV, unlinks, frees dw, puts pdev */
    mock_dev_trylock_ok = true;
    mock_queued_dwork->work.func(&mock_queued_dwork->work);
    assert(mock_sriov_disable_calls == 1 && pdev.num_vfs == 0 && pdev.dev.refcount == 1);
    assert(mock_live_allocs == 0);

    /* Remove with owner == NULL still opens entry gate */
    mock_gate_open_calls = 0;
    mock_registered_driver->remove(&pdev);
    assert(mock_gate_open_calls == 1);
    mock_suspend_cleanup_ret = 0;
}

static void test_aer_recovery(void)
{
    struct pci_bus bus = { .domain_nr = 0, .number = 0x20 };
    struct pci_dev pdev = {
        .dev = { .name = "0000:20:00.0", .refcount = 1 },
        .bus = &bus, .devfn = PCI_DEVFN(0, 0),
        .vendor = 0x10de, .device = 0x2204, .subsystem_vendor = 0x10de, .subsystem_device = 0x1467,
        .class = PCI_BASE_CLASS_DISPLAY << 16, .enabled = true, .bus_master = true,
    };
    const struct pci_error_handlers *eh = mock_registered_driver->err_handler;

    assert(mock_registered_driver->probe(&pdev, NULL) == 0);

    /* 1. error_detected: perm failure -> DISCONNECT; worker timeout -> DISCONNECT; locked diag -> revokes DMA */
    assert(eh->error_detected(&pdev, pci_channel_io_perm_failure) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_owner.aer_recovering && !pdev.bus_master);

    mock_worker_stop_ok = false;
    mock_worker_stop_bounded_last_owner = NULL;
    assert(eh->error_detected(&pdev, pci_channel_io_frozen) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_worker_stop_bounded_last_owner == &mock_owner);
    mock_worker_stop_ok = true;

    mock_owner.diag_locked = true;
    mock_revoke_bm_calls = 0;
    mock_mark_skip_calls = 0;
    pdev.bus_master = true;
    pdev.pci_command = PCI_COMMAND_MASTER;
    mock_worker_stop_reenable_bm_pdev = &pdev;
    assert(eh->error_detected(&pdev, pci_channel_io_frozen) == PCI_ERS_RESULT_NEED_RESET);
    mock_worker_stop_reenable_bm_pdev = NULL;
    assert(!pdev.bus_master && (pdev.pci_command & PCI_COMMAND_MASTER) == 0);
    assert(mock_revoke_bm_calls == 1 && mock_mark_skip_calls == 1 && mock_lease.suspend_dma_revoked);
    mock_owner.diag_locked = false;

    /* 2. slot_reset: BOOT_IN_PROGRESS timeout disconnects cleanly */
    mock_quarantine_state = 3u; /* BOOT_IN_PROGRESS */
    mock_wait_event_timeout_rc = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_DISCONNECT);

    /* 3. slot_reset: permanent quarantine clears Bus Master, checks PCI_COMMAND_MASTER off, and retries retained cleanup */
    mock_quarantine_state = 2u; /* PERMANENT */
    pdev.bus_master = true;
    pdev.pci_command = PCI_COMMAND_MASTER;
    mock_pci_command_master_sticky = false;
    mock_clear_master_calls = 0;
    mock_retry_retained_calls = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_clear_master_calls == 1 && !pdev.bus_master && (pdev.pci_command & PCI_COMMAND_MASTER) == 0);
    assert(mock_retry_retained_calls == 1);

    /* If PCI_COMMAND still has MASTER set after clear, refuses without calling retry_retained_cleanup */
    pdev.bus_master = true;
    pdev.pci_command = PCI_COMMAND_MASTER;
    mock_pci_command_master_sticky = true;
    mock_retry_retained_calls = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_retry_retained_calls == 0);
    mock_pci_command_master_sticky = false;
    pdev.pci_command = 0;
    mock_quarantine_state = 0u; /* NONE */

    /* 4. slot_reset: verify_alive failure disables device and disconnects */
    mock_verify_alive_ret = -EIO;
    mock_disable_dev_calls = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_disable_dev_calls == 1 && !pdev.enabled);
    mock_verify_alive_ret = 0;

    /* 5. slot_reset: bus-master restore failure re-revokes suspend DMA and disables device */
    mock_owner.diagnostic_only = false;
    mock_lease.suspend_dma_revoked = true;
    mock_lease.bm_set_ret = -EIO;
    mock_disable_dev_calls = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_DISCONNECT);
    assert(mock_lease.suspend_dma_revoked && !pdev.enabled && mock_disable_dev_calls == 1);
    mock_lease.bm_set_ret = 0;

    /* 6. slot_reset: diagnostic_only GPU keeps bus master OFF and DMA revoked, returns RECOVERED */
    mock_owner.diagnostic_only = true;
    mock_lease.suspend_dma_revoked = true;
    mock_lease.bm_enabled = false;
    mock_rmapi_engine_events_calls = 0;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_RECOVERED);
    assert(mock_lease.suspend_dma_revoked && !mock_lease.bm_enabled && mock_rmapi_engine_events_calls == 0);

    /* 7. slot_reset: full GPU clears suspend DMA revocation, restores bus master, schedules events */
    mock_owner.diagnostic_only = false;
    assert(eh->slot_reset(&pdev) == PCI_ERS_RESULT_RECOVERED);
    assert(!mock_lease.suspend_dma_revoked && mock_lease.bm_enabled && mock_rmapi_engine_events_calls == 1);

    /* 8. resume clears aer_recovering */
    eh->resume(&pdev);
    assert(!mock_owner.aer_recovering);

    mock_registered_driver->remove(&pdev);
    assert(mock_lease.refcount == 0);
}

int main(void)
{
    test_register_and_rollback();
    test_probe_sriov_remove_and_shutdown();
    test_aer_recovery();

    /* Clean driver unregister */
    mock_plat_unreg_calls = 0;
    mock_pci_unregister_calls = 0;
    mock_wq_destroy_calls = 0;
    nv_rs_pci_driver_unregister();
    assert(mock_plat_unreg_calls == 1 && mock_pci_unregister_calls == 1 && mock_wq_destroy_calls == 1);
    assert(mock_wq_storage.active == 0 && mock_live_allocs == 0 && mock_mutex_depth == 0);
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    (inc_dir / "linux").mkdir(parents=True)
    headers = {
        "linux/types.h": MOCK_TYPES_H,
        "linux/list.h": MOCK_LIST_H,
        "linux/mutex.h": MOCK_MUTEX_H,
        "linux/slab.h": MOCK_SLAB_H,
        "linux/module.h": MOCK_MODULE_H,
        "linux/ctype.h": MOCK_CTYPE_H,
        "linux/kernel.h": MOCK_KERNEL_H,
        "linux/wait.h": MOCK_WAIT_H,
        "linux/workqueue.h": MOCK_WORKQUEUE_H,
        "linux/pci.h": MOCK_PCI_H,
        "linux/delay.h": MOCK_DELAY_H,
        "linux/jiffies.h": MOCK_EMPTY_H,
        "linux/limits.h": MOCK_EMPTY_H,
        "linux/pm.h": MOCK_EMPTY_H,
        "linux/pm_runtime.h": MOCK_EMPTY_H,
        "linux/power_supply.h": MOCK_EMPTY_H,
        "linux/string.h": MOCK_EMPTY_H,
        "linux/suspend.h": MOCK_EMPTY_H,
    }
    for rel, content in headers.items():
        (inc_dir / rel).write_text(content, encoding="utf-8")


class PciDriverHostTests(unittest.TestCase):
    def test_pci_driver_probe_sriov_remove_shutdown_and_aer(self) -> None:
        compiler = cc_cmd()
        if not shutil.which(compiler[0]):
            self.skipTest(f"requires {compiler[0]}")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = td / "pci_driver_host_test"
            cmd = [
                *compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Wno-sign-compare",
                "-Wno-unused-parameter",
                "-Wshadow",
                "-Werror",
                "-DCONFIG_PCI_IOV=1",
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(PCI_DRIVER_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = run_probe(
                binary,
                "pci_driver_host",
                timeout=SUBPROCESS_TIMEOUT,
                capture_output=True,
                text=True,
            )
            self.assertEqual(res.stdout.strip(), "OK")


if __name__ == "__main__":
    unittest.main()
