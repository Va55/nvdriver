"""Host C unit tests for kernel-open/nvidia/pci_driver.c power management paths.

Compiles the real, unmodified kernel-open/nvidia/pci_driver.c with
-DCONFIG_PM=1 -DCONFIG_PM_SLEEP=1 -DCONFIG_SUSPEND=1 against the real
kernel-open/nvidia/*.h headers and a minimal mock Linux PM/PCI kernel layer,
then verifies:

- RTD3 probe arming / invalid rtd3_delay_ms (> INT_MAX) rejection / remove teardown
- nv_rs_pmops_prepare (DPM_FLAG_SMART_PREPARE direct_complete gating,
  s2idle_keep_gpu=2 S3 refusal, pre-sleep pci_save_state check)
- System suspend/resume (gate close timeout, parallel-GPU timeout abort,
  diagnostic_open busy rollback, alive teardown + restore, lost-GPU suspend
  DMA revocation, quarantine refusal, worker-still-active deferral, and
  runtime_start failure re-revocation)
- s2idle_keep_gpu stay-on path (suspend, suspend_noirq, resume_noirq, resume,
  and lost-during-s2idle fallback teardown)
- sleep_save_vram + hibernation (PM notifier reserve/quiesce, dmabuf_any_live
  exclusion, freeze/thaw image_made deferral, complete, PM_POST_HIBERNATION
  wake, failed restore restart fallback, and nv_rs_pm_restart_work retry)
- RTD3 runtime_suspend / runtime_resume (asleep/diagnostic refusal, -EAGAIN,
  state_saved=false handoff to PCI core, permanent quarantine refusal,
  runtime_err_recovery callback predicate, and RESUME_FROM_SYSTEM modeset hook)
"""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
PCI_DRIVER_C = ROOT / "kernel-open" / "nvidia" / "pci_driver.c"
NVIDIA_INC = ROOT / "kernel-open" / "nvidia"

sys.path.insert(0, str(ROOT / "tests" / "vm"))
sys.path.insert(0, str(ROOT / "tests" / "offline"))
from cc_helper import cc_cmd, run_probe
from pci_driver_param_mocks import (
    MOCK_BINDING_STATUS_H,
    MOCK_CTYPE_H,
    MOCK_KERNEL_H,
    MOCK_PARAM_CB,
    MOCK_SYSFS_H,
)

MOCK_TYPES_H = """\
#ifndef _MOCK_LINUX_TYPES_H
#define _MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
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
typedef int pci_power_t;
typedef int pci_channel_state_t;
typedef unsigned int pci_ers_result_t;
typedef int suspend_state_t;
#define GFP_KERNEL 0u
#define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)
#ifndef container_of
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#endif
#endif
"""

MOCK_LIMITS_H = """\
#ifndef _MOCK_LINUX_LIMITS_H
#define _MOCK_LINUX_LIMITS_H
#include <limits.h>
#define U16_MAX ((u16)0xffffu)
#define U32_MAX ((u32)0xffffffffu)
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
static inline void list_del(struct list_head *e) {
    e->prev->next = e->next; e->next->prev = e->prev;
    e->next = e; e->prev = e;
}
#define list_for_each_entry(pos, head, member) \
    for (pos = container_of((head)->next, __typeof__(*pos), member); \
         &pos->member != (head); \
         pos = container_of(pos->member.next, __typeof__(*pos), member))
#endif
"""

MOCK_MUTEX_H = """\
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex { int locked; };
#define DEFINE_MUTEX(x) struct mutex x = { 0 }
static inline void mutex_lock(struct mutex *m) { m->locked++; }
static inline void mutex_unlock(struct mutex *m) { m->locked--; }
#endif
"""

MOCK_SPINLOCK_H = """\
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
typedef struct { int locked; } spinlock_t;
#define DEFINE_SPINLOCK(x) spinlock_t x = { 0 }
static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
#define spin_lock_irqsave(l, flags) do { (flags) = 0; (l)->locked++; } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); (l)->locked--; } while (0)
#endif
"""

MOCK_WAIT_H = """\
#ifndef _MOCK_LINUX_WAIT_H
#define _MOCK_LINUX_WAIT_H
struct wait_queue_head { int woken; };
typedef struct wait_queue_head wait_queue_head_t;
#define DECLARE_WAIT_QUEUE_HEAD(name) wait_queue_head_t name = { 0 }
#define wake_up_all(wq) do { (wq)->woken++; } while (0)
#define wait_event(wq, cond) do { (void)(wq); (void)(cond); } while (0)
#define wait_event_timeout(wq, cond, timeout) \
    ({ (void)(wq); (void)(timeout); (cond) ? 1L : 0L; })
#endif
"""

MOCK_WORKQUEUE_H = """\
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct { work_func_t func; };
struct delayed_work { struct work_struct work; };
struct workqueue_struct { int id; };
extern struct workqueue_struct *system_freezable_wq;
#define DECLARE_WORK(n, f) struct work_struct n = { .func = (f) }
#define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f) } }
static inline struct delayed_work *to_delayed_work(struct work_struct *w) {
    return container_of(w, struct delayed_work, work);
}
static inline void INIT_DELAYED_WORK(struct delayed_work *dw, work_func_t fn) {
    dw->work.func = fn;
}
bool queue_work(struct workqueue_struct *wq, struct work_struct *w);
bool cancel_work_sync(struct work_struct *w);
struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags);
void destroy_workqueue(struct workqueue_struct *wq);
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay);
bool cancel_delayed_work_sync(struct delayed_work *dw);
#endif
"""

MOCK_JIFFIES_H = """\
#ifndef _MOCK_LINUX_JIFFIES_H
#define _MOCK_LINUX_JIFFIES_H
#define HZ 250UL
#define jiffies 100UL
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define jiffies_to_msecs(j) ((unsigned int)(j))
static inline unsigned long msecs_to_jiffies(const unsigned int m) { return m; }
#endif
"""

MOCK_DELAY_H = """\
#ifndef _MOCK_LINUX_DELAY_H
#define _MOCK_LINUX_DELAY_H
static inline void udelay(unsigned long usecs) { (void)usecs; }
#endif
"""

MOCK_SLAB_H = """\
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <stdlib.h>
#include <linux/types.h>
static inline void *kzalloc(size_t size, gfp_t flags) { (void)flags; return calloc(1, size); }
static inline void kfree(const void *p) { free((void *)p); }
#endif
"""

MOCK_STRING_H = """\
#ifndef _MOCK_LINUX_STRING_H
#define _MOCK_LINUX_STRING_H
#include <string.h>
#endif
"""

MOCK_MODULE_H = """\
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
/* Expose static module parameters to the host harness without editing pci_driver.c. */
#define module_param(name, type, perm) \
    void *mock_param_##name(void); \
    void *mock_param_##name(void) { return &(name); }
#define MODULE_PARM_DESC(name, desc) \
    static const char __mock_desc_##name[] __attribute__((unused)) = (desc)
""" + MOCK_PARAM_CB + """\
#endif
"""

MOCK_PM_H = """\
#ifndef _MOCK_LINUX_PM_H
#define _MOCK_LINUX_PM_H
#include <linux/types.h>
struct device;
#define DPM_FLAG_SMART_PREPARE (1u << 1)
struct dev_pm_ops {
    int (*prepare)(struct device *dev);
    void (*complete)(struct device *dev);
    int (*suspend)(struct device *dev);
    int (*resume)(struct device *dev);
    int (*suspend_noirq)(struct device *dev);
    int (*resume_noirq)(struct device *dev);
    int (*freeze)(struct device *dev);
    int (*thaw)(struct device *dev);
    int (*poweroff)(struct device *dev);
    int (*restore)(struct device *dev);
    int (*runtime_suspend)(struct device *dev);
    int (*runtime_resume)(struct device *dev);
};
void dev_pm_set_driver_flags(struct device *dev, u32 flags);
#endif
"""

MOCK_PM_RUNTIME_H = """\
#ifndef _MOCK_LINUX_PM_RUNTIME_H
#define _MOCK_LINUX_PM_RUNTIME_H
struct device;
void pm_runtime_set_autosuspend_delay(struct device *dev, int delay);
void pm_runtime_use_autosuspend(struct device *dev);
void pm_runtime_dont_use_autosuspend(struct device *dev);
void pm_runtime_mark_last_busy(struct device *dev);
void pm_runtime_allow(struct device *dev);
void pm_runtime_forbid(struct device *dev);
int pm_runtime_put_autosuspend(struct device *dev);
int pm_runtime_get_sync(struct device *dev);
int pm_runtime_resume_and_get(struct device *dev);
void pm_runtime_put_noidle(struct device *dev);
void pm_runtime_disable(struct device *dev);
void pm_runtime_enable(struct device *dev);
int pm_runtime_set_suspended(struct device *dev);
int pm_runtime_set_active(struct device *dev);
int pm_runtime_barrier(struct device *dev);
#endif
"""

MOCK_POWER_SUPPLY_H = """\
#ifndef _MOCK_LINUX_POWER_SUPPLY_H
#define _MOCK_LINUX_POWER_SUPPLY_H
int power_supply_is_system_supplied(void);
#endif
"""

MOCK_SUSPEND_H = """\
#ifndef _MOCK_LINUX_SUSPEND_H
#define _MOCK_LINUX_SUSPEND_H
#include <linux/types.h>
#define PM_SUSPEND_ON      0
#define PM_SUSPEND_TO_IDLE 1
#define PM_SUSPEND_MEM     3
#define PM_HIBERNATION_PREPARE 1UL
#define PM_POST_HIBERNATION    2UL
#define PM_SUSPEND_PREPARE     3UL
#define PM_POST_SUSPEND        4UL
#define NOTIFY_DONE            0x0000
#define NOTIFY_OK              0x0001
struct notifier_block;
typedef int (*notifier_fn_t)(struct notifier_block *nb, unsigned long action, void *data);
struct notifier_block {
    notifier_fn_t notifier_call;
};
extern suspend_state_t pm_suspend_target_state;
int register_pm_notifier(struct notifier_block *nb);
int unregister_pm_notifier(struct notifier_block *nb);
static inline int notifier_from_errno(int err) { return err ? (0x8000 | (-err)) : NOTIFY_OK; }
#endif
"""

MOCK_PCI_H = """\
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <errno.h>
#include <stdio.h>
#include <linux/types.h>
#include <linux/pm.h>
#include <linux/limits.h>
#include <linux/sysfs.h>

#define PCI_ANY_ID (~0u)
#define PCI_VENDOR_ID_NVIDIA 0x10de
#define PCI_BASE_CLASS_DISPLAY 0x03u
#define PCI_COMMAND 0x04
#define PCI_COMMAND_MASTER 0x0004
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1fu)
#define PCI_D0    0
#define PCI_D3hot 3

#define pci_channel_io_normal       1
#define pci_channel_io_frozen       2
#define pci_channel_io_perm_failure 3

#define PCI_ERS_RESULT_NONE         1u
#define PCI_ERS_RESULT_NEED_RESET   3u
#define PCI_ERS_RESULT_DISCONNECT   4u
#define PCI_ERS_RESULT_RECOVERED    5u

struct device_driver {
    const char *name;
    const struct dev_pm_ops *pm;
    const struct attribute_group **dev_groups;
};
struct bus_type { const char *name; };
extern struct bus_type pci_bus_type;

struct device {
    struct kobject kobj;
    const char *init_name;
    int lock_held;
    u32 pm_driver_flags;
};
struct pci_bus {
    int domain;
    unsigned char number;
};
struct pci_device_id {
    u32 vendor, device, subvendor, subdevice, class, class_mask;
    unsigned long driver_data;
};
struct pci_dev;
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
    const struct attribute_group **dev_groups;
    struct device_driver driver;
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
    bool state_saved;
    bool enabled;
    pci_power_t current_state;
    void *drvdata;
};

#define to_pci_dev(d) container_of((d), struct pci_dev, dev)
static inline int pci_domain_nr(struct pci_bus *bus) { return bus ? bus->domain : 0; }
static inline const char *pci_name(const struct pci_dev *pdev) { return pdev->dev.init_name; }
static inline void *pci_get_drvdata(struct pci_dev *pdev) { return pdev->drvdata; }
static inline void pci_set_drvdata(struct pci_dev *pdev, void *data) { pdev->drvdata = data; }
static inline bool pci_is_enabled(struct pci_dev *pdev) { return pdev->enabled; }

void device_lock(struct device *dev);
int device_trylock(struct device *dev);
void device_unlock(struct device *dev);
struct device *bus_find_device_by_name(const struct bus_type *bus, struct device *start, const char *name);
void put_device(struct device *dev);
__attribute__((warn_unused_result))
int driver_for_each_device(struct device_driver *drv, struct device *start, void *data,
                           int (*fn)(struct device *dev, void *data));

int pci_register_driver(struct pci_driver *drv);
void pci_unregister_driver(struct pci_driver *drv);
struct pci_dev *pci_dev_get(struct pci_dev *pdev);
void pci_dev_put(struct pci_dev *pdev);
int pci_num_vf(struct pci_dev *pdev);
int pci_vfs_assigned(struct pci_dev *pdev);
int pci_enable_sriov(struct pci_dev *pdev, int nr_virtfn);
void pci_disable_sriov(struct pci_dev *pdev);
bool pci_ari_enabled(struct pci_bus *bus);
int pci_enable_device_mem(struct pci_dev *pdev);
void pci_disable_device(struct pci_dev *pdev);
void pci_clear_master(struct pci_dev *pdev);
int pci_save_state(struct pci_dev *pdev);
void pci_restore_state(struct pci_dev *pdev);
int pci_set_power_state(struct pci_dev *pdev, pci_power_t state);
int pci_read_config_word(const struct pci_dev *pdev, int where, u16 *val);
int pci_dev_trylock(struct pci_dev *pdev);
void pci_dev_unlock(struct pci_dev *pdev);

#define dev_info(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_warn(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_err(dev, fmt, ...)  do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#endif
"""

MOCK_FS_H = """\
#ifndef _MOCK_LINUX_FS_H
#define _MOCK_LINUX_FS_H
struct file;
struct inode;
#endif
"""

MOCK_DMA_BUF_H = """\
#ifndef _MOCK_LINUX_DMA_BUF_H
#define _MOCK_LINUX_DMA_BUF_H
struct dma_buf;
#endif
"""

MOCK_PLATFORM_DEVICE_H = """\
#ifndef _MOCK_LINUX_PLATFORM_DEVICE_H
#define _MOCK_LINUX_PLATFORM_DEVICE_H
struct platform_device;
#endif
"""

MOCK_SCHED_H = """\
#ifndef _MOCK_LINUX_SCHED_H
#define _MOCK_LINUX_SCHED_H
struct task_struct;
#endif
"""

HARNESS_C = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <linux/list.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/pm.h>
#include <linux/pm_runtime.h>
#include <linux/power_supply.h>
#include <linux/suspend.h>
#include <linux/workqueue.h>

#include "dma_adapter.h"
#include "dmabuf_p2p.h"
#include "pci_adapter.h"
#include "pci_driver.h"
#include "entry_gate.h"
#include "platform_driver.h"
#include "sriov_reveal.h"
#include "gpu_owner.h"
#include "rmapi_node.h"
#include "hwmon_adapter.h"
#include "acpi_power_adapter.h"
#include "modeset_iface_exports.h"
#include "uvm_node.h"

extern void *mock_param_rtd3_enable(void);
extern void *mock_param_rtd3_idle(void);
extern void *mock_param_rtd3_delay_ms(void);
extern void *mock_param_s2idle_keep_gpu(void);
extern void *mock_param_sleep_save_vram(void);
extern int mock_param_set_sleep_save_vram(const char *val);
extern void *mock_param_pci_target(void);

struct nv_rs_pci {
    int refcount;
    bool suspend_dma_revoked;
    u64 suspend_dma_gen;
    int resume_depth;
};

struct nv_rs_gpu_owner {
    struct nv_rs_pci *lease;
    const char *worker_state;
    int gpu_state_token;
    int rm_minor;
    bool aer_recovering;
};

#include "binding_status.h"

struct bus_type pci_bus_type = { .name = "pci" };
static struct workqueue_struct g_freezable_wq = { .id = 1 };
struct workqueue_struct *system_freezable_wq = &g_freezable_wq;
suspend_state_t pm_suspend_target_state = PM_SUSPEND_ON;

struct mock_state {
    struct pci_driver *registered_drv;
    struct notifier_block *registered_pm_nb;
    int pm_notifier_reg_calls;
    int pm_notifier_unreg_calls;

    struct pci_dev *iter_dev;
    struct pci_dev *iter_dev2; /* visited after iter_dev */
    struct delayed_work *queued_dwork;
    struct delayed_work *last_dwork;
    unsigned long queued_delay;
    int queue_work_calls;
    int queue_dwork_calls;
    int cancel_dwork_calls;

    /* PCI / PM runtime counters */
    int clear_master_calls;
    int save_state_calls;
    int save_state_ret;
    int restore_state_calls;
    int enable_mem_calls;
    int enable_mem_ret;
    int disable_dev_calls;
    int set_power_state_calls;
    int set_power_state_ret;
    pci_power_t last_power_state;
    bool leave_state_d0_on_d3hot;
    bool leave_state_unknown_on_d3hot;
    int save_state_master_disabled_calls;
    int save_state_master_disabled_ret;

    int pm_rt_autosuspend_delay;
    int pm_rt_use_autosuspend_calls;
    int pm_rt_dont_use_autosuspend_calls;
    int pm_rt_mark_last_busy_calls;
    int pm_rt_allow_calls;
    int pm_rt_forbid_calls;
    int pm_rt_put_autosuspend_calls;
    int pm_rt_get_sync_calls;
    int pm_rt_disable_calls;
    int pm_rt_enable_calls;
    int pm_rt_set_suspended_calls;
    int pm_rt_set_active_calls;
    int pm_rt_barrier_calls;
    int rtd3_enabled_calls;
    bool rtd3_enabled_last;

    int power_supplied;
    bool uvm_in_use;
    bool dmabuf_live;

    /* Gate mock */
    int event_seq;
    int pci_unreg_seq;
    int cancel_dwork_seq;
    int cancel_work_seq;
    int gate_close_calls;
    int gate_close_ret;
    int gate_open_calls;
    unsigned int gate_timeouts_val;

    /* Owner / PCI adapter mocks */
    bool runtime_engines_on;
    bool runtime_active;
    bool worker_parked;
    bool diag_trylock_ok;
    int diag_unlock_calls;
    bool diag_wait_ok;
    int runtime_stop_calls;
    int runtime_stop_ret;
    int runtime_stop_bounded_calls;
    bool runtime_stop_bounded_ok;
    int runtime_start_calls;
    int runtime_start_ret;
    int pci_bus_master_calls;
    int pci_bus_master_ret;
    bool pci_bus_master_last;
    int pci_revoke_calls;
    int pci_clear_revoked_calls;
    int pci_advance_gen_calls;
    int pci_pm_resume_enter_calls;
    int pci_pm_resume_leave_calls;
    int pci_pm_err_schedule_calls;
    bool (*pci_pm_err_can_retry)(struct pci_dev *pdev);
    int pci_pm_err_flush_calls;
    int pci_pm_err_stop_calls;

    /* Rust GPU PM mocks */
    int suspend_begin_decision;
    int suspend_rollback_calls;
    int resume_begin_decision;
    u32 resume_begin_flags;
    int system_slept_calls;
    int resume_finish_calls;
    int resume_fail_calls;
    bool is_suspended;
    bool is_runtime_suspended;
    bool has_resume_failed;
    bool diagnostic_only;
    int runtime_suspend_decision;
    int runtime_resume_begin_decision;
    u32 runtime_resume_flags;
    int runtime_resume_finish_calls;
    int verify_alive_ret;
    int verify_alive_fail_on_call;
    int verify_alive_calls;
    int suspend_cleanup_calls;
    int teardown_skipped_calls;
    int forget_heap_zero_calls;
    u32 quarantine_state;
    int retry_retained_calls;

    /* GA10x sleep_save_vram / s2idle mocks */
    bool gsp_alive;
    int perf_boosts_calls;
    bool perf_boosts_last;
    bool sleep_quiesce_ok;
    bool sleep_supported;
    bool sleep_end_ok;
    int sleep_reserve_calls;
    bool sleep_reserve_last;
    bool sleep_outgrown;
    int sleep_save_calls;
    int sleep_save_ret;
    bool sleep_save_last_hibernate;
    int sleep_restore_calls;
    int acpi_sync_calls;
    int acpi_request_calls;
    int sleep_restore_ret;
    bool sleep_restore_last_powered;
    int sleep_discard_calls;
    bool ga10x_asleep;
    u32 asleep_id; /* 0: every GPU */
    bool ga10x_saved_image;
    int fail_user_mappings_calls;

    /* RMAPI / modeset mocks */
    int modeset_suspend_calls;
    int modeset_resume_calls;
    int revoke_userd_calls;
    bool revoke_userd_last_lost;
    int userd_ready_calls;
    int engine_events_later_calls;

    int register_open_ret;
    int rm_gpu_add_calls;
    int rm_gpu_add_ret;
    bool open_on_rm_publish;
    int hwmon_register_calls;
    int hwmon_register_ret;
    int hwmon_unregister_calls;
    bool hwmon_registered;
    bool hbm_ready;

    struct nv_rs_pci lease_obj;
    struct nv_rs_gpu_owner owner_obj;
};

static struct mock_state M;

static void reset_mock(void)
{
    struct pci_driver *drv = M.registered_drv;
    struct notifier_block *nb = M.registered_pm_nb;
    struct pci_dev *iter = M.iter_dev;
    struct delayed_work *last_dw = M.last_dwork;
    memset(&M, 0, sizeof(M));
    M.registered_drv = drv;
    M.registered_pm_nb = nb;
    M.iter_dev = iter;
    M.last_dwork = last_dw;
    M.power_supplied = 1;
    M.runtime_engines_on = true;
    M.runtime_active = true;
    M.diag_trylock_ok = true;
    M.diag_wait_ok = true;
    M.runtime_stop_bounded_ok = true;
    M.suspend_begin_decision = 1;
    M.resume_begin_decision = 1;
    M.resume_begin_flags = (1u << 1); /* NV_RS_PM_RESUME_RESTART_RUNTIME */
    M.runtime_suspend_decision = 1;
    M.runtime_resume_begin_decision = 1;
    M.runtime_resume_flags = (1u << 1);
    M.gsp_alive = true;
    M.sleep_quiesce_ok = true;
    M.sleep_supported = true;
    M.sleep_end_ok = true;
    M.lease_obj.refcount = 1;
    M.owner_obj.lease = &M.lease_obj;
    *(bool *)mock_param_rtd3_enable() = false;
    *(unsigned int *)mock_param_rtd3_delay_ms() = 500;
    *(int *)mock_param_s2idle_keep_gpu() = 0;
    *(int *)mock_param_sleep_save_vram() = 0;
    pm_suspend_target_state = PM_SUSPEND_ON;
}

static void init_test_pdev(struct pci_dev *pdev, struct pci_bus *bus)
{
    memset(pdev, 0, sizeof(*pdev));
    memset(bus, 0, sizeof(*bus));
    bus->domain = 0;
    bus->number = 0x01;
    pdev->bus = bus;
    pdev->dev.init_name = "0000:01:00.0";
    pdev->devfn = 0x00;
    pdev->vendor = 0x10de;
    pdev->device = 0x2684;
    pdev->subsystem_vendor = 0x10de;
    pdev->subsystem_device = 0x1685;
    pdev->class = 0x030000;
    pdev->d3cold_allowed = true;
    pdev->enabled = true;
    pdev->current_state = PCI_D0;
}

/* Mock kernel APIs */
void dev_pm_set_driver_flags(struct device *dev, u32 flags) { dev->pm_driver_flags = flags; }
void pm_runtime_set_autosuspend_delay(struct device *dev, int delay) { (void)dev; M.pm_rt_autosuspend_delay = delay; }
void pm_runtime_use_autosuspend(struct device *dev) { (void)dev; M.pm_rt_use_autosuspend_calls++; }
void pm_runtime_dont_use_autosuspend(struct device *dev) { (void)dev; M.pm_rt_dont_use_autosuspend_calls++; }
void pm_runtime_mark_last_busy(struct device *dev) { (void)dev; M.pm_rt_mark_last_busy_calls++; }
void pm_runtime_allow(struct device *dev) { (void)dev; M.pm_rt_allow_calls++; }
void pm_runtime_forbid(struct device *dev) { (void)dev; M.pm_rt_forbid_calls++; }
int pm_runtime_put_autosuspend(struct device *dev) { (void)dev; M.pm_rt_put_autosuspend_calls++; return 0; }
int pm_runtime_get_sync(struct device *dev)
{
    assert(!mock_reading_status);
    M.pm_rt_get_sync_calls++;
    return 0;
}
void pm_runtime_put_noidle(struct device *dev) { (void)dev; }
void pm_runtime_disable(struct device *dev) { (void)dev; M.pm_rt_disable_calls++; }
void pm_runtime_enable(struct device *dev) { (void)dev; M.pm_rt_enable_calls++; }
int pm_runtime_set_suspended(struct device *dev) { (void)dev; M.pm_rt_set_suspended_calls++; return 0; }
int pm_runtime_set_active(struct device *dev) { (void)dev; M.pm_rt_set_active_calls++; return 0; }
int pm_runtime_barrier(struct device *dev)
{
    assert(!mock_reading_status);
    M.pm_rt_barrier_calls++;
    return 0;
}
int power_supply_is_system_supplied(void) { return M.power_supplied; }

int register_pm_notifier(struct notifier_block *nb) {
    M.registered_pm_nb = nb;
    M.pm_notifier_reg_calls++;
    return 0;
}
int unregister_pm_notifier(struct notifier_block *nb) {
    if (M.registered_pm_nb == nb)
        M.registered_pm_nb = NULL;
    M.pm_notifier_unreg_calls++;
    return 0;
}

static struct workqueue_struct g_sriov_wq = { .id = 2 };
struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags) {
    (void)fmt; (void)flags;
    return &g_sriov_wq;
}
void destroy_workqueue(struct workqueue_struct *wq) { (void)wq; }

bool queue_work(struct workqueue_struct *wq, struct work_struct *w) {
    (void)wq; (void)w;
    M.queue_work_calls++;
    return true;
}
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay) {
    (void)wq;
    M.queued_dwork = dw;
    M.last_dwork = dw;
    M.queued_delay = delay;
    M.queue_dwork_calls++;
    return true;
}
bool cancel_work_sync(struct work_struct *w) {
    (void)w;
    M.cancel_work_seq = ++M.event_seq;
    return false;
}
bool cancel_delayed_work_sync(struct delayed_work *dw) {
    (void)dw;
    M.cancel_dwork_calls++;
    M.cancel_dwork_seq = ++M.event_seq;
    M.queued_dwork = NULL;
    return true;
}

void device_lock(struct device *dev) { assert(!mock_reading_status); dev->lock_held++; }
int device_trylock(struct device *dev) { device_lock(dev); return 1; }
void device_unlock(struct device *dev) { dev->lock_held--; }
struct device *bus_find_device_by_name(const struct bus_type *bus, struct device *start, const char *name) {
    (void)bus; (void)start; (void)name;
    return NULL;
}
void put_device(struct device *dev) { (void)dev; }
int driver_for_each_device(struct device_driver *drv, struct device *start, void *data,
                           int (*fn)(struct device *dev, void *data)) {
    (void)drv; (void)start;
    int error = M.iter_dev ? fn(&M.iter_dev->dev, data) : 0;

    return !error && M.iter_dev2 ? fn(&M.iter_dev2->dev, data) : error;
}

int pci_register_driver(struct pci_driver *drv)
{
    M.registered_drv = drv;
    drv->driver.dev_groups = drv->dev_groups;
    return 0;
}
void pci_unregister_driver(struct pci_driver *drv) {
    (void)drv;
    M.pci_unreg_seq = ++M.event_seq;
}
struct pci_dev *pci_dev_get(struct pci_dev *pdev) { return pdev; }
void pci_dev_put(struct pci_dev *pdev) { (void)pdev; }
int pci_num_vf(struct pci_dev *pdev) { (void)pdev; return 0; }
int pci_vfs_assigned(struct pci_dev *pdev) { (void)pdev; return 0; }
int pci_enable_sriov(struct pci_dev *pdev, int nr_virtfn) { (void)pdev; (void)nr_virtfn; return 0; }
void pci_disable_sriov(struct pci_dev *pdev) { (void)pdev; }
bool pci_ari_enabled(struct pci_bus *bus) { (void)bus; return false; }
int pci_enable_device_mem(struct pci_dev *pdev) {
    M.enable_mem_calls++;
    if (M.enable_mem_ret == 0)
        pdev->enabled = true;
    return M.enable_mem_ret;
}
void pci_disable_device(struct pci_dev *pdev) { M.disable_dev_calls++; pdev->enabled = false; }
void pci_clear_master(struct pci_dev *pdev) { (void)pdev; M.clear_master_calls++; }
int pci_save_state(struct pci_dev *pdev) {
    M.save_state_calls++;
    pdev->state_saved = true; /* matches Linux setting before potential failure */
    return M.save_state_ret;
}
void pci_restore_state(struct pci_dev *pdev) {
    if (!pdev->state_saved)
        return;
    M.restore_state_calls++;
    pdev->state_saved = false;
}
int pci_set_power_state(struct pci_dev *pdev, pci_power_t state) {
    assert(!mock_reading_status);
    M.set_power_state_calls++;
    M.last_power_state = state;
    if (M.set_power_state_ret)
        return M.set_power_state_ret;
    if (state == PCI_D3hot && M.leave_state_d0_on_d3hot)
        pdev->current_state = PCI_D0;
    else if (state == PCI_D3hot && M.leave_state_unknown_on_d3hot)
        pdev->current_state = 4;
    else
        pdev->current_state = state;
    return 0;
}
int pci_read_config_word(const struct pci_dev *pdev, int where, u16 *val) {
    assert(!mock_reading_status);
    (void)pdev; (void)where;
    *val = 0;
    return 0;
}
int pci_dev_trylock(struct pci_dev *pdev) { (void)pdev; return 1; }
void pci_dev_unlock(struct pci_dev *pdev) { (void)pdev; }

/* Mock driver subsystem stubs */
bool nv_rs_pci_admitted(u8 class, u32 subclass, u16 vendor, u16 device,
                        u16 subvendor, u16 subdevice, bool named) {
    (void)class; (void)subclass; (void)vendor; (void)device;
    (void)subvendor; (void)subdevice; (void)named;
    return true;
}
int nv_rs_pci_open(struct pci_dev *pdev, struct nv_rs_pci **out) {
    assert(!mock_reading_status);
    (void)pdev;
    M.lease_obj.refcount = 1;
    *out = &M.lease_obj;
    return 0;
}
bool nv_rs_pci_get(struct nv_rs_pci *pci) { pci->refcount++; return true; }
void nv_rs_pci_put(struct nv_rs_pci *pci) { pci->refcount--; }
void nv_rs_pci_mark_removed(struct nv_rs_pci *pci) { (void)pci; }
void nv_rs_pci_close_access(struct nv_rs_pci *pci) { (void)pci; }
void nv_rs_pci_set_aer_mmio_blocked(struct nv_rs_pci *pci, bool blocked) { (void)pci; (void)blocked; }
bool nv_rs_pci_is_aer_mmio_blocked(struct nv_rs_pci *pci) { (void)pci; return false; }
bool nv_rs_rmapi_aer_finish_retirement(struct nv_rs_pci *pci, u32 gpu_id, unsigned int timeout_ms)
{ (void)pci; (void)gpu_id; (void)timeout_ms; return false; }
bool nv_rs_pci_aer_quiesce_until(struct nv_rs_pci *pci, bool revoke_dma, unsigned long deadline)
{
    (void)pci; (void)revoke_dma; (void)deadline;
    return true;
}
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { (void)pci; return false; }
int nv_rs_pci_read32(struct nv_rs_pci *pci, u64 offset, u32 *value) {
    assert(!mock_reading_status);
    (void)pci;
    *value = (offset == 0) ? 0x192000a1u : 0x00000001u;
    return 0;
}
int nv_rs_pci_bus_master(struct nv_rs_pci *pci, bool enable) {
    M.pci_bus_master_calls++;
    M.pci_bus_master_last = enable;
    if (enable && pci->suspend_dma_revoked)
        return -EACCES;
    return M.pci_bus_master_ret;
}
int nv_rs_pci_aer_restore_bus_master(struct nv_rs_pci *pci) {
    return nv_rs_pci_bus_master(pci, true);
}
void nv_rs_pci_revoke_bus_master_for_suspend(struct nv_rs_pci *pci) {
    M.pci_revoke_calls++;
    pci->suspend_dma_revoked = true;
}
bool nv_rs_pci_clear_suspend_dma_revoked(struct nv_rs_pci *pci) {
    bool was = pci->suspend_dma_revoked;
    M.pci_clear_revoked_calls++;
    pci->suspend_dma_revoked = false;
    return was;
}
bool nv_rs_pci_is_suspend_dma_revoked(struct nv_rs_pci *pci) { return pci->suspend_dma_revoked; }
void nv_rs_pci_advance_suspend_dma_gen(struct nv_rs_pci *pci) { M.pci_advance_gen_calls++; pci->suspend_dma_gen++; }
int nv_rs_pci_save_state_master_disabled(struct pci_dev *pdev) {
    M.save_state_master_disabled_calls++;
    if (M.save_state_master_disabled_ret == 0)
        pdev->state_saved = true;
    return M.save_state_master_disabled_ret;
}
void nv_rs_pci_pm_resume_enter(struct nv_rs_pci *pci) { M.pci_pm_resume_enter_calls++; pci->resume_depth++; }
void nv_rs_pci_pm_resume_leave(struct nv_rs_pci *pci) { M.pci_pm_resume_leave_calls++; pci->resume_depth--; }
void nv_rs_pci_pm_runtime_err_schedule(struct nv_rs_pci *pci, bool (*can_retry)(struct pci_dev *pdev)) {
    (void)pci;
    M.pci_pm_err_schedule_calls++;
    M.pci_pm_err_can_retry = can_retry;
}
void nv_rs_pci_pm_runtime_err_flush(struct nv_rs_pci *pci) { (void)pci; M.pci_pm_err_flush_calls++; }
void nv_rs_pci_pm_runtime_err_stop(struct nv_rs_pci *pci) { (void)pci; M.pci_pm_err_stop_calls++; }
void nv_rs_pci_pm_holds_retire_all(struct nv_rs_pci *pci) { (void)pci; }
int nv_rs_pci_flr_unbound(struct pci_dev *pdev) { (void)pdev; return 0; }
void nv_rs_pci_ro_exit(void) {}
void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *pdev) { (void)pdev; }
bool nv_rs_sriov_is_armed(void) { return false; }
bool nv_rs_sriov_is_target_dev(const struct pci_dev *pdev) { (void)pdev; return false; }
int nv_rs_sriov_effective_limit(const struct pci_dev *pdev) { (void)pdev; return 0; }

int nv_rs_gpu_owner_queue_init(void) { return 0; }
void nv_rs_gpu_owner_queue_destroy(void) {}
int nv_rs_gpu_owner_create(struct nv_rs_pci *pci, const struct nv_rs_probe_info *info,
                           struct nv_rs_gpu_owner **out) {
    (void)info;
    M.owner_obj.lease = pci;
    M.owner_obj.rm_minor = -1;
    M.owner_obj.worker_state = "stopped";
    *out = &M.owner_obj;
    return 0;
}
void nv_rs_gpu_owner_remove(struct nv_rs_gpu_owner *owner) { (void)owner; }
int nv_rs_gpu_owner_register_open(struct nv_rs_gpu_owner *owner) { (void)owner; return M.register_open_ret; }
void nv_rs_gpu_owner_unregister_open(struct nv_rs_gpu_owner *owner) { (void)owner; }
void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *owner) { return &owner->gpu_state_token; }
struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *owner) {
    assert(!mock_reading_status);
    if (!owner->lease)
        return NULL;
    nv_rs_pci_get(owner->lease);
    return owner->lease;
}
bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *owner) {
    (void)owner;
    return M.diag_trylock_ok;
}
void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *owner) {
    (void)owner;
    M.diag_unlock_calls++;
}
bool nv_rs_gpu_owner_wait_diagnostic_open(struct nv_rs_gpu_owner *owner, unsigned int timeout_ms) {
    assert(!mock_reading_status);
    (void)owner; (void)timeout_ms;
    return M.diag_wait_ok;
}
bool nv_rs_gpu_owner_runtime_active(struct nv_rs_gpu_owner *owner) { (void)owner; return M.runtime_active; }
const bool *nv_rs_gpu_owner_runtime_pm_parked(struct nv_rs_gpu_owner *owner) {
    (void)owner;
    return &M.worker_parked;
}
u64 nv_rs_gpu_owner_session_id(struct nv_rs_gpu_owner *owner) { return owner ? 1ULL : 0ULL; }
int nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *owner) {
    (void)owner;
    M.runtime_stop_calls++;
    if (M.runtime_stop_ret == 0)
        M.runtime_active = false;
    return M.runtime_stop_ret;
}
int nv_rs_gpu_owner_runtime_stop_detail(struct nv_rs_gpu_owner *owner, bool *out_stopped) {
    if (out_stopped) *out_stopped = false;
    return nv_rs_gpu_owner_runtime_stop(owner);
}
bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *owner, unsigned int timeout_ms) {
    (void)owner; (void)timeout_ms;
    M.runtime_stop_bounded_calls++;
    if (M.runtime_stop_bounded_ok)
        M.runtime_active = false;
    return M.runtime_stop_bounded_ok;
}
int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *owner) {
    assert(!mock_reading_status);
    (void)owner;
    M.runtime_start_calls++;
    if (M.runtime_start_ret == 0)
        M.runtime_active = true;
    return M.runtime_start_ret;
}
int nv_rs_gpu_owner_read_bar1_static_bytes(const struct nv_rs_gpu_owner *owner, u64 *bytes)
{
    if (!M.runtime_active || M.is_suspended || M.is_runtime_suspended || owner->aer_recovering)
        return -ENODATA;
    *bytes = 1ULL << 34;
    return 0;
}
bool nv_rs_runtime_engines(void) { return M.runtime_engines_on; }
void nv_rs_open_trace(const char *stage) { (void)stage; }

int nv_rs_gate_close(const void *closer, unsigned int timeout_ms) {
    (void)closer; (void)timeout_ms;
    M.gate_close_calls++;
    return M.gate_close_ret;
}
unsigned int nv_rs_gate_timeouts(void) { return M.gate_timeouts_val; }
void nv_rs_gate_open(const void *closer) { (void)closer; M.gate_open_calls++; }

int nv_rs_rmapi_node_gpu_add_owned(struct pci_dev *pdev, u32 boot0, struct nv_rs_gpu_owner *owner) {
    (void)pdev; (void)boot0;
    M.rm_gpu_add_calls++;
    /* Schedule an RM open immediately after the owned entry is published. */
    if (!M.rm_gpu_add_ret && M.open_on_rm_publish) {
        assert(nv_rs_gpu_owner_runtime_start(owner) == 0);
        M.hbm_ready = M.hwmon_registered;
    }
    return M.rm_gpu_add_ret;
}
int nv_rs_rmapi_node_gpu_reader(struct pci_dev *pdev,
                                int (*read32)(void *cookie, u64 offset, u32 *value),
                                void (*release)(void *cookie), void *cookie) {
    (void)pdev; (void)read32; (void)release; (void)cookie;
    return 0;
}
int nv_rs_rmapi_node_gpu_runtime(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner) {
    (void)pdev; (void)owner;
    return 0;
}
int nv_rs_rmapi_node_gpu_remove(struct pci_dev *pdev, bool *out_stopped) { (void)pdev; if (out_stopped) *out_stopped = false; return 0; }
void nv_rs_rmapi_node_release_power_slot(u32 gpu_id) { (void)gpu_id; }
void nv_rs_rmapi_set_rtd3_enabled(u32 gpu_id, bool enabled) {
    (void)gpu_id;
    M.rtd3_enabled_calls++;
    M.rtd3_enabled_last = enabled;
}
void nv_rs_rmapi_hwmon_registered(u32 gpu_id) { (void)gpu_id; }
int nv_rs_rmapi_revoke_runtime_userd(u32 gpu_id, bool pm_lost) {
    (void)gpu_id;
    M.revoke_userd_calls++;
    M.revoke_userd_last_lost = pm_lost;
    return 0;
}
void nv_rs_rmapi_runtime_userd_ready(u32 gpu_id, bool verified_pm_resume) {
    (void)gpu_id; (void)verified_pm_resume;
    M.userd_ready_calls++;
}
void nv_rs_rmapi_fail_user_mappings(u32 gpu_id) { (void)gpu_id; M.fail_user_mappings_calls++; }
void nv_rs_rmapi_engine_events_later(void) { M.engine_events_later_calls++; }
bool nv_rs_rmapi_defer_pci_dma_unmap(struct nv_rs_pci *pci) { (void)pci; return false; }
void nv_rs_rmapi_unmap_pci_dma(struct nv_rs_pci *pci) { (void)pci; }
void nv_rs_rmapi_stop_backing_reclaim(void) {}
const char *nv_rs_rmapi_selected_profile(void) { return "r580"; }
bool nv_rs_rmapi_driver_version_supported(void) { return true; }
bool nv_rs_rmapi_owns_standard_nodes(void) { return false; }
bool nv_rs_rmapi_owns_nvidia_procfs(void) { return false; }
void nv_rs_gsp_clk_override_exit(void) {}
void nv_rs_laptop_tgp_exit(void) {}

void nv_rs_gsp_log_register(struct pci_dev *pdev, u32 gpu_id) { (void)pdev; (void)gpu_id; }
void nv_rs_gsp_log_unregister(struct pci_dev *pdev) { (void)pdev; }
int nv_rs_hwmon_register(struct pci_dev *pdev) {
    (void)pdev;
    M.hwmon_register_calls++;
    M.hwmon_registered = M.hwmon_register_ret == 0;
    return M.hwmon_register_ret;
}
void nv_rs_hwmon_unregister(struct pci_dev *pdev) {
    (void)pdev;
    M.hwmon_unregister_calls++;
    M.hwmon_registered = false;
}
int nv_rs_acpi_power_init(void) { return 0; }
void nv_rs_acpi_power_exit(void) {}
int nv_rs_acpi_power_register(struct pci_dev *pdev) { (void)pdev; return 0; }
void nv_rs_acpi_power_unregister(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_acpi_sync_initial(struct nv_rs_pci *pci) { assert(pci && !M.ga10x_asleep); M.acpi_sync_calls++; }
void nv_rs_acpi_request_dnotifier(struct nv_rs_pci *pci) { assert(pci && !M.ga10x_asleep); M.acpi_request_calls++; }
int nv_rs_platform_driver_register(void) { return 0; }
void nv_rs_platform_driver_unregister(void) {}
void nv_rs_modeset_dma_note_gpu_probe(struct pci_dev *pdev, u32 gpu_id, u64 s) { (void)pdev; (void)gpu_id; (void)s; }
void nv_rs_modeset_dma_note_gpu_remove(u32 gpu_id, u64 s) { (void)gpu_id; (void)s; }
bool nv_rs_modeset_dma_note_gpu_quiescence(u32 gpu_id, u64 s, bool quiesced) { (void)gpu_id; (void)s; (void)quiesced; return true; }
void nv_rs_modeset_clear_disp_instmem(u32 gpu_id) { (void)gpu_id; }
bool nv_rs_modeset_unregister_gpu(u32 gpu_id) { (void)gpu_id; return true; }
void nv_rs_modeset_notify_suspend(u32 gpu_id) { (void)gpu_id; M.modeset_suspend_calls++; }
void nv_rs_modeset_notify_resume(u32 gpu_id) { (void)gpu_id; M.modeset_resume_calls++; }
bool nv_rs_has_retained(struct device *dev) { (void)dev; return false; }
unsigned int nv_rs_free_retained(struct device *dev) { (void)dev; return 0; }
bool nv_rs_uvm_gpu_in_use(unsigned int gpu_id) { (void)gpu_id; return M.uvm_in_use; }
bool nv_rs_dmabuf_any_live(void) { return M.dmabuf_live; }
int nv_rs_dmabuf_register_block_pdev(struct pci_dev *pdev) { (void)pdev; return 0; }
void nv_rs_dmabuf_unregister_block_pdev(struct pci_dev *pdev) { (void)pdev; }
u64 nv_rs_dmabuf_block_pdev_pm(struct pci_dev *pdev) { (void)pdev; return 1; }
void nv_rs_dmabuf_block_pdev_reason(struct pci_dev *pdev, u32 reason, bool blocked) { (void)pdev; (void)reason; (void)blocked; }
int nv_rs_dmabuf_quiesce_pdev_bounded(struct pci_dev *pdev, unsigned long dl, bool perm) { (void)pdev; (void)dl; (void)perm; return 0; }
void nv_rs_dmabuf_commit_pdev_suspend(struct pci_dev *pdev) { (void)pdev; }
int nv_rs_dmabuf_commit_pdev_suspend_bounded(struct pci_dev *pdev, unsigned long dl) { (void)pdev; (void)dl; return 0; }
void nv_rs_dmabuf_restore_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_restore_pdev_bounded(struct pci_dev *pdev, unsigned long dl, u64 gen) { (void)pdev; (void)dl; (void)gen; }
void nv_rs_dmabuf_restore_aer_pdev(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_dmabuf_invalidate_pdev_nowait(struct pci_dev *pdev) { (void)pdev; }
void nv_rs_gpu_owner_set_aer_drain_ok(struct nv_rs_gpu_owner *o, bool ok) { (void)o; (void)ok; }
bool nv_rs_gpu_owner_aer_drain_ok(struct nv_rs_gpu_owner *o) { (void)o; return true; }
void nv_rs_gpu_owner_set_modeset_resume_pending(struct nv_rs_gpu_owner *o) { (void)o; }
bool nv_rs_gpu_owner_take_modeset_resume_pending(struct nv_rs_gpu_owner *o) { (void)o; return false; }
u64 nv_rs_rmapi_pm_bar1_begin(u32 gpu_id, u64 *runtime_seq_out) { (void)gpu_id; if (runtime_seq_out) *runtime_seq_out = 0; return 1; }
void nv_rs_rmapi_block_pm_bar1_admission(u32 gpu_id) { (void)gpu_id; }
void nv_rs_rmapi_restore_bar1_suspend(u32 gpu_id) { (void)gpu_id; }
void nv_rs_rmapi_commit_pm_bar1_suspend(u32 gpu_id) { (void)gpu_id; }
int nv_rs_rmapi_commit_pm_bar1_suspend_bounded(u32 gpu_id, unsigned long dl) { (void)gpu_id; (void)dl; return 0; }
void nv_rs_rmapi_rollback_pm_bar1_bounded(u32 gpu_id, unsigned long dl, bool restore_runtime, u64 expected_pm_gen, u64 expected_runtime_seq) { (void)gpu_id; (void)dl; (void)restore_runtime; (void)expected_pm_gen; (void)expected_runtime_seq; }
void nv_rs_rmapi_schedule_revoke_lost(u32 gpu_id) { (void)gpu_id; }
bool nv_rs_rmapi_runtime_retirement_pending(u32 gpu_id, bool allow_defer) { (void)gpu_id; (void)allow_defer; return false; }
int nv_rs_rmapi_revoke_runtime_userd_bounded(u32 gpu_id, bool pm_lost, unsigned long dl) {
    (void)gpu_id;
    (void)dl;
    M.revoke_userd_calls++;
    M.revoke_userd_last_lost = pm_lost;
    return 0;
}

/* Rust GPU PM exports */
int nv_rs_gpu_pm_suspend_begin(void *storage, u32 action, bool runtime_was_active, u32 *out_gpu_id) {
    (void)storage; (void)action; (void)runtime_was_active;
    *out_gpu_id = 0x00000100u;
    if (M.suspend_begin_decision == 1)
        M.is_suspended = true;
    return M.suspend_begin_decision;
}
void nv_rs_gpu_pm_suspend_rollback(void *storage) {
    (void)storage;
    M.suspend_rollback_calls++;
    M.is_suspended = false;
}
int nv_rs_gpu_pm_resume_begin(void *storage, u32 *out_flags, u32 *out_gpu_id) {
    (void)storage;
    *out_flags = M.resume_begin_flags;
    *out_gpu_id = 0x00000100u;
    return M.resume_begin_decision;
}
void nv_rs_gpu_pm_system_slept(void *storage) { (void)storage; M.system_slept_calls++; }
void nv_rs_gpu_pm_resume_finish(void *storage) {
    (void)storage;
    M.resume_finish_calls++;
    M.is_suspended = false;
    M.is_runtime_suspended = false;
    M.has_resume_failed = false;
}
void nv_rs_gpu_pm_resume_fail(void *storage) {
    M.resume_fail_calls++;
    if (M.is_suspended)
        M.has_resume_failed = true;
}
bool nv_rs_gpu_pm_is_suspended(const void *storage) { (void)storage; return M.is_suspended; }
bool nv_rs_gpu_pm_is_runtime_suspended(const void *storage) { (void)storage; return M.is_runtime_suspended; }
bool nv_rs_gpu_pm_has_resume_failed(const void *storage) { (void)storage; return M.has_resume_failed; }
bool nv_rs_gpu_is_diagnostic_only(const void *storage) { (void)storage; return M.diagnostic_only; }
u32 nv_rs_gpu_pm_resume_count(const void *storage)
{
    assert(storage == &M.owner_obj.gpu_state_token);
    return (u32)M.resume_finish_calls + (u32)M.runtime_resume_finish_calls;
}
u32 nv_rs_gpu_chip_id(const void *storage) { return 0x192u; }
int nv_rs_gpu_pm_runtime_suspend(void *storage, bool runtime_was_active, const bool *worker_parked) {
    (void)storage; (void)runtime_was_active; (void)worker_parked;
    if (M.runtime_suspend_decision == 1)
        M.is_runtime_suspended = true;
    return M.runtime_suspend_decision;
}
int nv_rs_gpu_pm_runtime_resume_begin(void *storage, u32 *out_flags) {
    (void)storage;
    *out_flags = M.runtime_resume_flags;
    return M.runtime_resume_begin_decision;
}
void nv_rs_gpu_pm_runtime_resume_finish(void *storage) {
    (void)storage;
    M.runtime_resume_finish_calls++;
    M.is_runtime_suspended = false;
    M.has_resume_failed = false;
    M.is_suspended = false;
}
int nv_rs_gpu_pm_verify_alive(void *storage) {
    assert(!mock_reading_status);
    (void)storage;
    M.verify_alive_calls++;
    if (M.verify_alive_fail_on_call > 0 && M.verify_alive_calls == M.verify_alive_fail_on_call)
        return -EIO;
    return M.verify_alive_ret;
}
int nv_rs_gpu_pm_suspend_cleanup(u32 gpu_id, bool removing) {
    (void)gpu_id; (void)removing;
    M.suspend_cleanup_calls++;
    return 0;
}
void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 gpu_id) { (void)gpu_id; M.teardown_skipped_calls++; }
bool nv_rs_gpu_owner_aer_quarantine_diagnostic(struct nv_rs_gpu_owner *o, unsigned long deadline)
{
    (void)o; (void)deadline;
    return true;
}
void nv_rs_gpu_pm_forget_heap_zero(u32 gpu_id) { (void)gpu_id; M.forget_heap_zero_calls++; }
u32 nv_rs_gpu_pm_quarantine_state(u32 gpu_id) { (void)gpu_id; return M.quarantine_state; }
u32 nv_rs_gpu_pm_quarantine_state_for_pci(u32 gpu_id, struct nv_rs_pci *lease, bool nonblocking)
{
    (void)lease;
    (void)nonblocking;
    return nv_rs_gpu_pm_quarantine_state(gpu_id);
}
int nv_rs_gpu_pm_retry_retained_cleanup(u32 gpu_id) { (void)gpu_id; M.retry_retained_calls++; return 0; }

/* GA10x sleep_save_vram / s2idle exports */
bool nv_rs_ga10x_gsp_alive(u32 gpu_id) { (void)gpu_id; return M.gsp_alive; }
void nv_rs_ga10x_sleep_perf_boosts(u32 gpu_id, bool asleep) {
    (void)gpu_id;
    M.perf_boosts_calls++;
    M.perf_boosts_last = asleep;
}
bool nv_rs_ga10x_sleep_quiesce(u32 gpu_id) { (void)gpu_id; return M.sleep_quiesce_ok; }
bool nv_rs_ga10x_sleep_supported(u32 gpu_id) { (void)gpu_id; return M.sleep_supported; }
bool nv_rs_ga10x_sleep_outgrown(u32 gpu_id) { (void)gpu_id; return M.sleep_outgrown; }
int param_get_int(char *buffer, const struct kernel_param *kp) { (void)buffer; (void)kp; return 0; }
bool nv_rs_ga10x_sleep_end(u32 gpu_id) { (void)gpu_id; return M.sleep_end_ok; }
/* idle_power.c, which tests/offline/test_idle_power.py tests */
static struct { int restarted, entered, armed, disarmed, resumed, sleep_begin, sleep_end, locks, unlocks; unsigned int failed; bool sleeping, restarting, taken, back; struct pci_dev *sleep_dev; } I;
void nv_rs_pm_restart_soon(void);
int nv_rs_idle_arm(struct pci_dev *pdev, struct nv_rs_gpu_owner *owner, u32 gpu_id) {
    (void)pdev; (void)owner; (void)gpu_id;
    I.armed++;
    return 0;
}
void nv_rs_idle_disarm(struct pci_dev *pdev) { (void)pdev; I.disarmed++; }
bool nv_rs_idle_is_sleep(struct pci_dev *pdev) { return I.sleeping && (!I.sleep_dev || pdev == I.sleep_dev); }
void nv_rs_idle_restart_lock(void) { I.locks++; }
void nv_rs_idle_restart_unlock(void) { I.unlocks++; }
void nv_rs_idle_resumed(struct pci_dev *pdev, bool back) { (void)pdev; I.resumed++; I.back = back; I.sleeping = false; I.failed = 0; }
void nv_rs_idle_entered(struct pci_dev *pdev) { (void)pdev; I.entered++; }
bool nv_rs_idle_was_taken(struct pci_dev *pdev) { (void)pdev; return I.taken; }
void nv_rs_idle_restarted(struct pci_dev *pdev, bool back) { (void)pdev; I.restarted++; I.back = back; I.restarting = false; }
bool nv_rs_idle_restart_wanted(struct pci_dev *pdev) { return !nv_rs_idle_is_sleep(pdev) || I.restarting; }
void nv_rs_idle_restart_due(struct pci_dev *pdev) { (void)pdev; I.restarting = true; }
unsigned int nv_rs_idle_wake_failed(struct pci_dev *pdev) { (void)pdev; return ++I.failed; }
void nv_rs_idle_system_sleep(bool begin) { if (begin) I.sleep_begin++; else I.sleep_end++; }
void nv_rs_ga10x_sleep_reserve(u32 gpu_id, bool reserve) {
    (void)gpu_id;
    M.sleep_reserve_calls++;
    M.sleep_reserve_last = reserve;
}
int nv_rs_ga10x_sleep_save(u32 gpu_id, bool hibernate) {
    (void)gpu_id;
    M.sleep_save_calls++;
    M.sleep_save_last_hibernate = hibernate;
    if (M.sleep_save_ret == 0) {
        M.ga10x_asleep = true;
        M.ga10x_saved_image = true;
    }
    return M.sleep_save_ret;
}
int nv_rs_ga10x_sleep_restore(u32 gpu_id, bool powered) {
    (void)gpu_id;
    M.sleep_restore_calls++;
    M.sleep_restore_last_powered = powered;
    M.ga10x_asleep = false; /* mirrors sleep_copy::wake calling sleep_powered_on() first */
    if (!M.ga10x_saved_image)
        return -EINVAL;
    M.ga10x_saved_image = false;
    return M.sleep_restore_ret;
}
void nv_rs_ga10x_sleep_discard(u32 gpu_id) {
    (void)gpu_id;
    M.sleep_discard_calls++;
    M.ga10x_saved_image = false;
}
bool nv_rs_ga10x_asleep(u32 gpu_id) { return M.ga10x_asleep && (!M.asleep_id || gpu_id == M.asleep_id); }

/* ---- Test cases ---- */

static void test_probe_hwmon_ready_before_rm_open(void)
{
    const u16 device_ids[] = { 0x1dba, 0x1db4, 0x1db5, 0x2684 };
    struct pci_dev pdev;
    struct pci_bus bus;

    for (size_t i = 0; i < sizeof(device_ids) / sizeof(device_ids[0]); i++) {
        reset_mock();
        init_test_pdev(&pdev, &bus);
        pdev.device = device_ids[i];
        M.open_on_rm_publish = true;
        assert(M.registered_drv->probe(&pdev, NULL) == 0);
        assert(M.rm_gpu_add_calls == 1 && M.runtime_start_calls == 1);
        assert(M.hbm_ready == (i < 2));
        assert(M.hwmon_register_calls == 1 && M.hwmon_registered);
        M.registered_drv->remove(&pdev);
        assert(M.hwmon_unregister_calls == 1 && !M.hwmon_registered);
    }

    reset_mock();
    init_test_pdev(&pdev, &bus);
    pdev.device = 0x1db4;
    M.register_open_ret = -ENOMEM;
    assert(M.registered_drv->probe(&pdev, NULL) == -ENOMEM);
    assert(M.rm_gpu_add_calls == 0 && M.hwmon_register_calls == 0);

    reset_mock();
    init_test_pdev(&pdev, &bus);
    pdev.device = 0x1db4;
    M.open_on_rm_publish = true;
    M.hwmon_register_ret = -ENOMEM;
    assert(M.registered_drv->probe(&pdev, NULL) == 0);
    assert(M.rm_gpu_add_calls == 1 && M.runtime_start_calls == 1);
    assert(M.hwmon_register_calls == 1 && !M.hwmon_registered && !M.hbm_ready);
    M.registered_drv->remove(&pdev);
    assert(M.hwmon_unregister_calls == 1);

    reset_mock();
    init_test_pdev(&pdev, &bus);
    pdev.device = 0x1db4;
    M.open_on_rm_publish = true;
    M.rm_gpu_add_ret = -ENOMEM;
    assert(M.registered_drv->probe(&pdev, NULL) == 0);
    assert(M.rm_gpu_add_calls == 1 && M.runtime_start_calls == 0);
    assert(M.hwmon_register_calls == 1 && M.hwmon_registered && !M.hbm_ready);
    M.registered_drv->remove(&pdev);
    assert(M.hwmon_unregister_calls == 1 && !M.hwmon_registered);
}

static void test_rtd3_probe_and_remove(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;

    /* INT_MAX is the largest valid delay: arm autosuspend and tear it down on remove. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    *(bool *)mock_param_rtd3_enable() = true;
    *(unsigned int *)mock_param_rtd3_delay_ms() = (unsigned int)INT_MAX;
    assert(M.registered_drv->probe(&pdev, NULL) == 0);
    assert(pdev.dev.pm_driver_flags == DPM_FLAG_SMART_PREPARE);
    assert(M.rtd3_enabled_calls == 1 && M.rtd3_enabled_last == true);
    assert(M.pm_rt_autosuspend_delay == INT_MAX);
    assert(M.pm_rt_use_autosuspend_calls == 1);
    assert(M.pm_rt_mark_last_busy_calls == 1);
    assert(M.pm_rt_allow_calls == 1);
    assert(M.pm_rt_put_autosuspend_calls == 1);
    assert_binding_attr(&pdev, M.registered_drv, "rtd3_armed", "1\n");
    assert_binding_attr(&pdev, M.registered_drv, "worker_state", "stopped\n");

    M.registered_drv->remove(&pdev);
    assert_binding_attr(&pdev, M.registered_drv, "rtd3_armed", NULL);
    assert(M.pm_rt_get_sync_calls == 1);
    assert(M.pm_rt_forbid_calls == 1);
    assert(M.pm_rt_dont_use_autosuspend_calls == 1);
    assert(M.pm_rt_barrier_calls == 1);
    assert(M.pci_pm_err_stop_calls == 1);

    /* rtd3_delay_ms > INT_MAX leaves RTD3 disabled on both probe and remove. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    *(bool *)mock_param_rtd3_enable() = true;
    *(unsigned int *)mock_param_rtd3_delay_ms() = (unsigned int)INT_MAX + 1u;
    assert(M.registered_drv->probe(&pdev, NULL) == 0);
    assert(M.rtd3_enabled_calls == 0);
    assert(M.pm_rt_allow_calls == 0);
    assert_binding_attr(&pdev, M.registered_drv, "rtd3_armed", "0\n");
    M.registered_drv->remove(&pdev);
    assert(M.pm_rt_get_sync_calls == 0);
    assert(M.pm_rt_forbid_calls == 0);
    assert(M.pm_rt_barrier_calls == 1);
    assert(M.pci_pm_err_stop_calls == 1);
}

static void test_idle_sleep(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    /* rtd3_idle alone arms nothing. */
    memset(&I, 0, sizeof(I));
    reset_mock();
    init_test_pdev(&pdev, &bus);
    *(bool *)mock_param_rtd3_idle() = true;
    assert(M.registered_drv->probe(&pdev, NULL) == 0 && !I.armed);
    M.registered_drv->remove(&pdev);
    reset_mock();
    init_test_pdev(&pdev, &bus);
    *(bool *)mock_param_rtd3_enable() = true;
    *(bool *)mock_param_rtd3_idle() = true;
    assert(M.registered_drv->probe(&pdev, NULL) == 0 && I.armed == 1);
    M.registered_drv->remove(&pdev);
    assert(I.disarmed == 1);
    *(bool *)mock_param_rtd3_idle() = false;

    /* It saves the GPU, leaves the power state to the PCI core and keeps the runtime worker. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.sleep_end_ok = true;
    I.sleeping = true;
    I.taken = true; /* a call that may have left a blocker: nothing is saved */
    assert(pm->runtime_suspend(&pdev.dev) == -EBUSY && M.sleep_save_calls == 0);
    I.taken = false;
    assert(pm->runtime_suspend(&pdev.dev) == 0);
    assert(I.entered == 1 && M.sleep_save_calls == 1 && !M.sleep_save_last_hibernate && M.ga10x_asleep && !pdev.state_saved);
    /* The PM core calls it again only after a resume; a second save would be refused. */
    assert(pm->runtime_suspend(&pdev.dev) == -EBUSY && M.sleep_save_calls == 1);
    assert(pm->runtime_resume(&pdev.dev) == 0);
    assert(M.sleep_restore_calls == 1 && M.sleep_restore_last_powered && I.resumed == 1 && I.back && !M.ga10x_asleep);
    /* powered on, but the programs' channels do not come back */
    I.sleeping = true;
    assert(pm->runtime_suspend(&pdev.dev) == 0);
    M.sleep_end_ok = false;
    assert(pm->runtime_resume(&pdev.dev) == 0 && I.resumed == 2 && !I.back);
    M.sleep_end_ok = true;

    /* Not saved: the GPU stays on, and the PM core may try again. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    I.sleeping = true;
    M.sleep_save_ret = -ENOMEM;
    I.entered = 0;
    assert(pm->runtime_suspend(&pdev.dev) == -EBUSY && !M.ga10x_asleep && pci_is_enabled(&pdev) && !I.entered);

    /* It does not power on: the second failure gives the programs up, the third does not do so again. */
    M.sleep_save_ret = 0;
    assert(pm->runtime_suspend(&pdev.dev) == 0);
    I.resumed = 0;
    M.verify_alive_ret = -EIO;
    assert(pm->runtime_resume(&pdev.dev) == -EIO && M.ga10x_saved_image && M.fail_user_mappings_calls == 0);
    assert(pm->runtime_resume(&pdev.dev) == -EIO && M.fail_user_mappings_calls == 1);
    assert(pm->runtime_resume(&pdev.dev) == -EIO && M.fail_user_mappings_calls == 1);
    assert(M.ga10x_asleep && !I.resumed && !M.sleep_restore_calls);
    I.sleeping = false;

    /* The restart worker visits every GPU. An idle sleep that lost nothing is left asleep, and one whose state is lost
     * is restarted. The worker runs the recorded callback, as a restart queued for later does. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.iter_dev = &pdev;
    M.ga10x_asleep = true;
    I.sleeping = true;
    I.restarting = false;
    I.restarted = 0;
    I.locks = I.unlocks = 0;
    nv_rs_pm_restart_soon();
    assert(M.queued_dwork != NULL);
    struct delayed_work *worker = M.queued_dwork;
    M.queued_dwork = NULL;
    worker->work.func(&worker->work);
    assert(I.restarted == 0 && M.ga10x_asleep && M.sleep_restore_calls == 0);
    assert(I.locks == 1 && I.unlocks == 1);
    nv_rs_idle_restart_due(&pdev);
    assert(nv_rs_idle_restart_wanted(&pdev) && I.restarting);
    M.iter_dev = NULL;
    M.ga10x_asleep = false;
    I.sleeping = false;
    I.restarting = false;

    /* With a second GPU, which no program has armed and which is not in a sleep: the worker visits both, and leaves
     * the GPU that is in an idle sleep alone. */
    struct pci_dev other;
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    init_test_pdev(&other, &bus);
    pci_set_drvdata(&other, NULL);
    M.iter_dev = &other;
    M.iter_dev2 = &pdev;
    M.ga10x_asleep = true;
    I.sleeping = true;
    I.sleep_dev = &pdev;
    I.restarting = false;
    I.restarted = 0;
    I.locks = I.unlocks = 0;
    nv_rs_pm_restart_soon();
    assert(M.queued_dwork != NULL);
    worker = M.queued_dwork;
    M.queued_dwork = NULL;
    worker->work.func(&worker->work);
    assert(I.restarted == 0 && M.ga10x_asleep && M.sleep_restore_calls == 0 && I.sleeping);
    assert(I.locks == 2 && I.unlocks == 2); /* one look for each GPU */
    M.iter_dev = M.iter_dev2 = NULL;
    M.ga10x_asleep = false;
    I.sleeping = false;
    I.sleep_dev = NULL;
}

/* A system sleep with a GPU that did not wake from its idle sleep, so that the sleep's start left it out, and a second one
 * that is awake. */
static void test_system_sleep_with_omitted_gpu(void)
{
    struct pci_dev off, held;
    struct pci_bus off_bus, held_bus;
    struct nv_rs_gpu_owner held_owner;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;
    struct notifier_block *nb = M.registered_pm_nb;

    memset(&I, 0, sizeof(I));
    reset_mock();
    M.registered_pm_nb = nb;
    init_test_pdev(&off, &off_bus);
    init_test_pdev(&held, &held_bus);
    held_bus.number = 0x02;
    held_owner = M.owner_obj;
    pci_set_drvdata(&off, &M.owner_obj);
    pci_set_drvdata(&held, &held_owner);
    M.iter_dev = &off;
    M.iter_dev2 = &held;
    M.sleep_end_ok = true;

    /* the idle sleep, and the wake-up that fails */
    I.sleeping = true;
    I.sleep_dev = &off;
    M.asleep_id = 0x100;
    assert(pm->runtime_suspend(&off.dev) == 0 && M.ga10x_asleep);
    M.verify_alive_ret = -EIO;
    assert(pm->runtime_resume(&off.dev) == -EIO && M.ga10x_asleep && M.ga10x_saved_image);
    M.verify_alive_ret = 0;

    assert(!(nb->notifier_call(nb, PM_SUSPEND_PREPARE, NULL) & 0x8000) && I.sleep_begin == 1 && !I.sleep_end);
    /* the one that is off is not saved or stopped again; the other one is suspended */
    int saves = M.sleep_save_calls;
    M.suspend_begin_decision = 1;
    M.is_suspended = false;
    assert(pm->suspend(&off.dev) == 0 && M.sleep_save_calls == saves && !M.is_suspended && M.ga10x_asleep);
    assert(pm->suspend(&held.dev) == 0 && M.is_suspended && M.sleep_save_calls == saves);
    /* each comes back in its own way: the programs' state returns to the first only */
    assert(M.sleep_restore_calls == 0);
    assert(pm->resume(&held.dev) == 0 && M.sleep_restore_calls == 0 && M.ga10x_asleep);
    assert(pm->resume(&off.dev) == 0 && M.sleep_restore_calls == 1 && !M.ga10x_asleep && !M.sleep_discard_calls);
    nb->notifier_call(nb, PM_POST_SUSPEND, NULL);
    assert(I.sleep_end == 1);

    memset(&I, 0, sizeof(I));
    M.iter_dev = M.iter_dev2 = NULL;
    M.asleep_id = 0;
}

static void test_pmops_prepare(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);

    /* Active healthy GPU returns 1 so direct_complete stays enabled for cleanly suspended GPUs. */
    assert(pm->prepare(&pdev.dev) == 1);

    /* Failed prior resume or suspended state forces 0 (disables direct_complete). */
    M.has_resume_failed = true;
    assert(pm->prepare(&pdev.dev) == 0);
    M.has_resume_failed = false;
    M.is_suspended = true;
    assert(pm->prepare(&pdev.dev) == 0);
    M.is_suspended = false;

    /* s2idle_keep_gpu=2 refuses S3 (target > PM_SUSPEND_TO_IDLE) when GPU is running & alive. */
    *(int *)mock_param_s2idle_keep_gpu() = 2;
    pm_suspend_target_state = PM_SUSPEND_MEM;
    assert(pm->prepare(&pdev.dev) == -EBUSY);

    /* s2idle_keep_gpu=1 tests pci_save_state during prepare and clears state_saved afterward. */
    *(int *)mock_param_s2idle_keep_gpu() = 1;
    pm_suspend_target_state = PM_SUSPEND_TO_IDLE;
    M.save_state_ret = -ENOMEM;
    assert(pm->prepare(&pdev.dev) == -ENOMEM);
    assert(pdev.state_saved == false);
    M.save_state_ret = 0;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pdev.state_saved == false);
    assert(M.save_state_calls == 2);
}

static void test_system_suspend_resume_and_errors(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    /* Gate close timeout refuses suspend immediately. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    assert(pm->prepare(&pdev.dev) == 1);
    M.gate_close_ret = -ETIMEDOUT;
    assert(pm->suspend(&pdev.dev) == -ETIMEDOUT);
    assert(M.modeset_suspend_calls == 0);

    /* Another GPU timing out on the gate aborts this GPU's suspend and reopens gate. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    assert(pm->prepare(&pdev.dev) == 1);
    M.gate_timeouts_val = 1;
    assert(pm->suspend(&pdev.dev) == -EBUSY);
    assert(M.gate_open_calls == 1);
    assert(M.modeset_suspend_calls == 0);

    /* Diagnostic open busy while GPU alive rolls back suspend and returns -EBUSY. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.diag_trylock_ok = false;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == -EBUSY);
    assert(M.suspend_rollback_calls == 1);
    assert(M.gate_open_calls == 1);

    /* Alive GPU normal S3 suspend and resume. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    assert_binding_attr(&pdev, M.registered_drv, "bar1_static_bytes", "17179869184\n");
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    assert(M.pci_pm_err_flush_calls == 1);
    assert(M.modeset_suspend_calls == 1);
    assert(M.revoke_userd_calls == 1 && M.revoke_userd_last_lost == false);
    assert(M.runtime_stop_calls == 1);
    assert(M.suspend_cleanup_calls == 1);
    assert(M.pci_advance_gen_calls == 1);
    assert(M.clear_master_calls >= 1);
    assert(M.save_state_master_disabled_calls == 1);
    assert(pdev.enabled == false);
    assert(pdev.current_state == PCI_D3hot);
    assert(M.diag_unlock_calls == 1);
    assert(M.is_suspended == true && M.runtime_active == false);
    assert_binding_attr_result(&pdev, M.registered_drv, "bar1_static_bytes", NULL, -ENODATA);
    assert_binding_attr(&pdev, M.registered_drv, "system_resume_failed", "0\n");
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "0\n");

    assert(pm->resume(&pdev.dev) == 0);
    assert(M.perf_boosts_calls == 0); /* stayed_on must be false on normal S3 resume */
    assert(M.system_slept_calls == 1);
    assert(pdev.current_state == PCI_D0);
    assert(pdev.enabled == true);
    assert(M.restore_state_calls == 1);
    assert(M.pci_bus_master_calls == 1 && M.pci_bus_master_last == true);
    assert(M.userd_ready_calls == 1);
    assert(M.pci_pm_resume_enter_calls == 1 && M.pci_pm_resume_leave_calls == 1);
    assert(M.runtime_start_calls == 1);
    assert(M.resume_finish_calls == 1);
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "1\n");
    assert(M.is_suspended == false && M.runtime_active == true);
    assert_binding_attr(&pdev, M.registered_drv, "bar1_static_bytes", "17179869184\n");
    assert(M.pm_rt_set_active_calls == 1);
    assert(M.modeset_resume_calls == 1);
    assert(M.gate_open_calls == 1);

    /* Lost GPU during suspend revokes bus master; resume handles worker active, quarantine,
     * runtime_start failure re-revocation, and clean recovery. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.verify_alive_ret = -EIO;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    assert(M.revoke_userd_calls == 1 && M.revoke_userd_last_lost == true);
    assert(M.pci_revoke_calls == 1 && M.lease_obj.suspend_dma_revoked == true);
    assert(M.teardown_skipped_calls == 1);
    assert(M.runtime_stop_bounded_calls == 1);

    /* Resume 1: pre-suspend worker still active -> D3hot, resume_fail, RPM_SUSPENDED. */
    M.verify_alive_ret = 0;
    M.runtime_stop_bounded_ok = false;
    assert(pm->resume(&pdev.dev) == -EIO);
    assert(pdev.current_state == PCI_D3hot);
    assert(M.resume_fail_calls == 1);
    assert(M.pm_rt_set_suspended_calls == 1);
    assert(M.lease_obj.suspend_dma_revoked == true);
    assert_binding_attr(&pdev, M.registered_drv, "system_resume_failed", "1\n");
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "0\n");

    /* Resume 2: permanent quarantine -> retry_retained_cleanup, no RPM_SUSPENDED reconcile. */
    M.runtime_stop_bounded_ok = true;
    M.quarantine_state = 2u; /* NV_RS_PM_QUARANTINE_PERMANENT */
    assert(pm->resume(&pdev.dev) == -EIO);
    assert(M.retry_retained_calls == 1);
    assert(M.pm_rt_set_suspended_calls == 1);

    /* Resume 3: runtime_start fails after clearing was_revoked -> re-revokes DMA! */
    M.quarantine_state = 0u;
    M.runtime_start_ret = -EIO;
    assert(pm->resume(&pdev.dev) == -EIO);
    assert(M.lease_obj.suspend_dma_revoked == true);
    assert(M.pci_revoke_calls == 2);
    assert(pdev.current_state == PCI_D3hot);
    assert(M.pm_rt_set_suspended_calls == 2);

    /* Resume 4: clean recovery clears revocation and schedules engine_events_later. */
    M.runtime_start_ret = 0;
    assert(pm->resume(&pdev.dev) == 0);
    assert(M.lease_obj.suspend_dma_revoked == false);
    assert(M.engine_events_later_calls == 1);
    assert(M.resume_finish_calls == 1);
    assert(M.modeset_resume_calls == 1);
    assert_binding_attr(&pdev, M.registered_drv, "system_resume_failed", "0\n");
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "1\n");
}

static void test_s2idle_keep_gpu(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    /* Happy stay-on s2idle cycle. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    *(int *)mock_param_s2idle_keep_gpu() = 1;
    pm_suspend_target_state = PM_SUSPEND_TO_IDLE;
    M.uvm_in_use = true;
    M.power_supplied = 1;

    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    assert(M.perf_boosts_calls == 1 && M.perf_boosts_last == true);
    assert(M.modeset_suspend_calls == 0);
    assert(pdev.current_state == PCI_D0);

    assert(pm->suspend_noirq(&pdev.dev) == 0);
    assert(pdev.state_saved == true);
    assert(pm->resume_noirq(&pdev.dev) == 0);
    assert(pdev.state_saved == false);

    /* On resume with session alive, clears perf boosts and opens gate without full resume. */
    M.resume_begin_decision = 0;
    assert(pm->resume(&pdev.dev) == 0);
    assert(M.perf_boosts_calls == 2 && M.perf_boosts_last == false);
    assert(M.gate_open_calls == 1);

    /* Lost-during-s2idle falls back to suspend + resume teardown. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    *(int *)mock_param_s2idle_keep_gpu() = 2;
    pm_suspend_target_state = PM_SUSPEND_TO_IDLE;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    M.gsp_alive = false;
    assert(pm->resume(&pdev.dev) == 0);
    assert(M.modeset_suspend_calls == 1);
    assert(M.modeset_resume_calls == 1);
    assert(M.gate_open_calls == 1);
}

/* 0, 1 and 2, the letters of a bool and the bare name; any other number is refused and changes nothing. */
static void test_sleep_save_vram_param(void)
{
    static const struct { const char *val; int mode; } taken[] = {
        { "0", 0 }, { "1", 1 }, { "2", 2 }, { "2\n", 2 }, { "N", 0 }, { "Y", 1 }, { "off", 0 }, { NULL, 1 },
    };
    static const char *const refused[] = { "3", "02", "10", "x", "" };
    int *mode = mock_param_sleep_save_vram();

    reset_mock();
    for (size_t i = 0; i < ARRAY_SIZE(taken); i++) {
        *mode = -1;
        assert(mock_param_set_sleep_save_vram(taken[i].val) == 0);
        assert(*mode == taken[i].mode);
    }
    *mode = 1;
    for (size_t i = 0; i < ARRAY_SIZE(refused); i++) {
        assert(mock_param_set_sleep_save_vram(refused[i]) == -EINVAL);
        assert(*mode == 1);
    }
}

/* Before a sleep: 1 saves a GPU only for a CUDA program, 2 any GPU, each once in the two passes; and a GPU whose
 * programs outgrew the reserved memory refuses the sleep. */
static void test_sleep_save_vram_modes(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    for (int mode = 1; mode <= 2; mode++) {
        for (int in_use = 0; in_use <= 1; in_use++) {
            reset_mock();
            init_test_pdev(&pdev, &bus);
            pci_set_drvdata(&pdev, &M.owner_obj);
            M.iter_dev = &pdev;
            *(int *)mock_param_sleep_save_vram() = mode;
            M.uvm_in_use = in_use;
            assert(M.registered_pm_nb->notifier_call(M.registered_pm_nb, PM_SUSPEND_PREPARE, NULL) == NOTIFY_OK);
            assert(M.sleep_reserve_calls == (mode == 2 || in_use));
        }
    }

    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    *(int *)mock_param_sleep_save_vram() = 2;
    M.sleep_outgrown = true;
    assert(pm->prepare(&pdev.dev) == -EBUSY);
}

static void test_sleep_save_vram_and_hibernate(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    /* PM_HIBERNATION_PREPARE reserves and quiesces; quiesce failure releases reservation. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.iter_dev = &pdev;
    *(int *)mock_param_sleep_save_vram() = 1;
    M.uvm_in_use = true;
    M.sleep_quiesce_ok = false;

    assert(M.registered_pm_nb->notifier_call(M.registered_pm_nb, PM_HIBERNATION_PREPARE, NULL) == NOTIFY_OK);
    assert(M.cancel_dwork_calls == 1);
    assert(M.sleep_reserve_calls == 2 && M.sleep_reserve_last == false);

    /* dmabuf_any_live=true blocks sleep_save_vram and falls back to normal teardown. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    *(int *)mock_param_sleep_save_vram() = 1;
    M.uvm_in_use = true;
    M.dmabuf_live = true;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->freeze(&pdev.dev) == 0);
    assert(M.sleep_save_calls == 0);
    assert(M.runtime_stop_calls == 1);

    /* Full hibernate save -> thaw (image_made=true) -> complete (deferred) -> PM_POST_HIBERNATION wake. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.iter_dev = &pdev;
    *(int *)mock_param_sleep_save_vram() = 1;
    M.uvm_in_use = true;

    assert(M.registered_pm_nb->notifier_call(M.registered_pm_nb, PM_HIBERNATION_PREPARE, NULL) == NOTIFY_OK);
    assert(M.sleep_reserve_calls == 1 && M.sleep_reserve_last == true);
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->freeze(&pdev.dev) == 0);
    assert(M.sleep_save_calls == 1 && M.sleep_save_last_hibernate == true);
    assert(M.ga10x_asleep == true);
    assert(pdev.current_state == PCI_D3hot);

    assert(pm->thaw(&pdev.dev) == 0);
    assert(M.gate_open_calls == 0);
    assert(pm->poweroff(&pdev.dev) == 0);

    /* complete() defers waking GPU while nv_rs_pm_image_made is set. */
    pm->complete(&pdev.dev);
    assert(M.sleep_restore_calls == 0);
    assert(M.gate_open_calls == 0);

    /* PM_POST_HIBERNATION wakes the saved GPU, restores VRAM, and opens gate. */
    assert(M.registered_pm_nb->notifier_call(M.registered_pm_nb, PM_POST_HIBERNATION, NULL) == NOTIFY_OK);
    assert(M.sleep_restore_calls == 1 && M.sleep_restore_last_powered == true);
    assert(M.acpi_sync_calls == 1 && M.acpi_request_calls == 1);
    assert(M.ga10x_asleep == false);
    assert(M.modeset_resume_calls == 1);
    assert(M.gate_open_calls >= 1);

    /* Failed power-on during restore + complete() discards saved state, fails user mappings,
     * queues nv_rs_pm_restart_work, and running the restart worker recovers when power returns. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.iter_dev = &pdev;
    *(int *)mock_param_sleep_save_vram() = 1;
    M.uvm_in_use = true;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    assert(M.ga10x_asleep == true);

    M.enable_mem_ret = -EIO;
    assert(pm->restore(&pdev.dev) == -EIO);
    assert(M.ga10x_asleep == true);
    pm->complete(&pdev.dev);
    assert(M.sleep_discard_calls == 1);
    assert(M.ga10x_asleep == true && M.ga10x_saved_image == false);
    assert(M.fail_user_mappings_calls == 1);
    assert(M.queue_dwork_calls == 1 && M.queued_dwork != NULL);

    /* Power returns and restart worker runs: sleep_restore sees discarded image (-EINVAL)
     * and falls back to teardown (nv_rs_pm_do_suspend) + runtime restart (nv_rs_pm_do_resume). */
    M.enable_mem_ret = 0;
    struct delayed_work *dw = M.queued_dwork;
    M.queued_dwork = NULL;
    dw->work.func(&dw->work);
    assert(M.ga10x_asleep == false);
    assert(M.sleep_restore_calls == 1);
    assert(M.runtime_stop_calls == 1);
    assert(M.runtime_start_calls == 1);
    assert(M.resume_finish_calls == 1);
    assert(M.modeset_resume_calls == 1);
    assert(I.restarted && I.back); /* and tells the idle sleep that it runs */
    M.has_resume_failed = true; /* a start that failed is not taken for that */
    I.restarted = 0;
    dw->work.func(&dw->work);
    assert(I.restarted == 1 && !I.back);
    M.has_resume_failed = false;
    assert(M.queued_dwork == NULL);

    /* Failed sleep_restore falls back to nv_rs_pm_do_suspend + nv_rs_pm_do_resume. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    *(int *)mock_param_sleep_save_vram() = 1;
    M.uvm_in_use = true;
    assert(pm->prepare(&pdev.dev) == 1);
    assert(pm->suspend(&pdev.dev) == 0);
    M.sleep_restore_ret = -EIO;
    assert(pm->restore(&pdev.dev) == 0);
    assert(M.acpi_sync_calls == 0 && M.acpi_request_calls == 0); /* left to the new start */
    assert(M.runtime_stop_calls == 1);
    assert(M.runtime_start_calls == 1);
    assert(M.resume_finish_calls == 1);
}

static void test_runtime_pm_suspend_resume(void)
{
    struct pci_dev pdev;
    struct pci_bus bus;
    const struct dev_pm_ops *pm = M.registered_drv->driver.pm;

    /* Refuses when ga10x_asleep or diagnostic_open held. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.ga10x_asleep = true;
    assert(pm->runtime_suspend(&pdev.dev) == -EBUSY);
    M.ga10x_asleep = false;
    M.diag_trylock_ok = false;
    assert(pm->runtime_suspend(&pdev.dev) == -EBUSY);

    /* Propagates -EAGAIN from Rust PM decision. */
    M.diag_trylock_ok = true;
    M.runtime_suspend_decision = -EAGAIN;
    assert(pm->runtime_suspend(&pdev.dev) == -EAGAIN);
    assert(M.diag_unlock_calls == 1);

    /* Alive runtime suspend leaves state_saved=false and skips pci_set_power_state(D3hot)
     * so the PCI core chooses D3cold or D3hot. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    pdev.state_saved = true;
    assert(pm->runtime_suspend(&pdev.dev) == 0);
    assert(pdev.state_saved == false);
    assert(M.set_power_state_calls == 0);
    assert(M.runtime_stop_calls == 1);
    assert(M.pci_advance_gen_calls == 1);
    assert(M.diag_unlock_calls == 1);

    /* Runtime resume permanent quarantine refuses without scheduling err recovery. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.quarantine_state = 2u; /* NV_RS_PM_QUARANTINE_PERMANENT */
    assert(pm->runtime_resume(&pdev.dev) == -EIO);
    assert(M.retry_retained_calls == 1);
    assert(M.pci_pm_err_schedule_calls == 0);
    assert(pdev.current_state == PCI_D3hot);

    /* Runtime resume power-on failure schedules runtime_err_recovery with can_retry predicate. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.verify_alive_ret = -EIO;
    M.is_runtime_suspended = true;
    M.runtime_resume_flags = 1u << 1; /* NV_RS_PM_RESUME_RESTART_RUNTIME */
    assert(pm->runtime_resume(&pdev.dev) == -EIO);
    assert(M.is_runtime_suspended && M.runtime_resume_finish_calls == 0);
    assert(pdev.current_state == PCI_D3hot && M.clear_master_calls > 0 && M.pci_bus_master_calls == 0);
    assert(M.pci_pm_err_schedule_calls == 1);
    assert(M.pci_pm_err_can_retry != NULL);
    assert_binding_attr(&pdev, M.registered_drv, "system_resume_failed", "0\n");
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "0\n");
    assert(M.pci_pm_err_can_retry(&pdev) == true);
    M.quarantine_state = 2u;
    assert(M.pci_pm_err_can_retry(&pdev) == false);
    M.quarantine_state = 0u;

    /* Once verification works again, retry on the same suspended device. */
    M.verify_alive_ret = 0;
    assert(pm->runtime_resume(&pdev.dev) == 0);
    assert(!M.is_runtime_suspended && M.runtime_resume_finish_calls == 1);
    assert(pdev.current_state == PCI_D0 && M.pci_bus_master_calls == 1 && M.pci_bus_master_last);
    assert(M.runtime_start_calls == 1 && M.pci_pm_err_schedule_calls == 1);
    assert(M.pci_pm_err_can_retry(&pdev) == false);

    /* Runtime resume with RESUME_FROM_SYSTEM | RESTART_RUNTIME restores USERD, runtime, and modeset. */
    reset_mock();
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.runtime_resume_flags = (1u << 1) | (1u << 2);
    M.is_suspended = true;
    M.has_resume_failed = true;
    assert(pm->runtime_resume(&pdev.dev) == 0);
    assert(M.userd_ready_calls == 1);
    assert(M.runtime_start_calls == 1);
    assert(M.runtime_resume_finish_calls == 1);
    assert(M.modeset_resume_calls == 1);
    assert_binding_attr(&pdev, M.registered_drv, "system_resume_failed", "0\n");
    assert_binding_attr(&pdev, M.registered_drv, "resume_count", "1\n");
}

int main(void)
{
    reset_mock();
    assert(nv_rs_pci_driver_register() == 0);
    assert(M.registered_drv != NULL);
    assert(M.registered_drv->driver.pm != NULL);
    assert(M.registered_pm_nb != NULL && M.pm_notifier_reg_calls == 1);

    test_probe_hwmon_ready_before_rm_open();
    test_rtd3_probe_and_remove();
    test_idle_sleep();
    test_system_sleep_with_omitted_gpu();
    test_pmops_prepare();
    test_system_suspend_resume_and_errors();
    test_s2idle_keep_gpu();
    test_sleep_save_vram_param();
    test_sleep_save_vram_modes();
    test_sleep_save_vram_and_hibernate();
    test_runtime_pm_suspend_resume();

    struct notifier_block *saved_nb = M.registered_pm_nb;
    struct delayed_work *saved_dw = M.last_dwork;
    assert(saved_nb != NULL);
    assert(saved_dw != NULL);

    M.event_seq = 0;
    M.pci_unreg_seq = 0;
    M.cancel_dwork_seq = 0;
    M.cancel_work_seq = 0;
    nv_rs_pci_driver_unregister();
    assert(M.pm_notifier_unreg_calls == 1);
    assert(M.cancel_dwork_calls >= 1);
    assert(M.pci_unreg_seq > 0);
    assert(M.cancel_dwork_seq > 0 && M.cancel_dwork_seq < M.pci_unreg_seq);
    assert(M.cancel_work_seq > 0 && M.cancel_work_seq < M.pci_unreg_seq);

    /* Post-unregister attempts to queue either PM worker must be suppressed. */
    struct pci_bus bus = { .number = 1 };
    struct pci_dev pdev;
    init_test_pdev(&pdev, &bus);
    pci_set_drvdata(&pdev, &M.owner_obj);
    M.iter_dev = &pdev;
    M.queue_work_calls = 0;
    M.queue_dwork_calls = 0;
    M.queued_dwork = NULL;
    assert(saved_nb->notifier_call(saved_nb, PM_POST_HIBERNATION, NULL) == NOTIFY_OK);
    assert(M.queue_work_calls == 0);
    M.ga10x_asleep = true;
    M.ga10x_saved_image = true;
    M.enable_mem_ret = -EIO;
    saved_dw->work.func(&saved_dw->work);
    assert(M.queue_dwork_calls == 0 && M.queued_dwork == NULL);

    /* Re-registering re-enables PM queueing. */
    M.enable_mem_ret = 0;
    M.ga10x_asleep = false;
    M.ga10x_saved_image = false;
    assert(nv_rs_pci_driver_register() == 0);
    assert(M.registered_pm_nb->notifier_call(M.registered_pm_nb, PM_POST_HIBERNATION, NULL) == NOTIFY_OK);
    assert(M.queue_work_calls == 1);
    nv_rs_pci_driver_unregister();

    printf("pci_driver_pm_host: PASS\n");
    return 0;
}
"""


class PciDriverPmHostTests(unittest.TestCase):
    def test_pci_driver_pm_paths(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nv-pci-driver-pm-") as tmp:
            root = pathlib.Path(tmp)
            linux_dir = root / "inc" / "linux"
            linux_dir.mkdir(parents=True)
            headers = {
                "types.h": MOCK_TYPES_H,
                "mm_types.h": (
                    "#ifndef _MOCK_LINUX_MM_TYPES_H\n"
                    "#define _MOCK_LINUX_MM_TYPES_H\n"
                    "#include <linux/types.h>\n"
                    "typedef unsigned int vm_fault_t;\n"
                    "struct mm_struct { int dummy; };\n"
                    "#endif\n"
                ),
                "limits.h": MOCK_LIMITS_H,
                "list.h": MOCK_LIST_H,
                "mutex.h": MOCK_MUTEX_H,
                "spinlock.h": MOCK_SPINLOCK_H,
                "wait.h": MOCK_WAIT_H,
                "workqueue.h": MOCK_WORKQUEUE_H,
                "jiffies.h": MOCK_JIFFIES_H,
                "delay.h": MOCK_DELAY_H,
                "slab.h": MOCK_SLAB_H,
                "string.h": MOCK_STRING_H,
                "module.h": MOCK_MODULE_H,
                "ctype.h": MOCK_CTYPE_H,
                "kernel.h": MOCK_KERNEL_H,
                "pm.h": MOCK_PM_H,
                "pm_runtime.h": MOCK_PM_RUNTIME_H,
                "power_supply.h": MOCK_POWER_SUPPLY_H,
                "suspend.h": MOCK_SUSPEND_H,
                "sysfs.h": MOCK_SYSFS_H,
                "pci.h": MOCK_PCI_H,
                "fs.h": MOCK_FS_H,
                "dma-buf.h": MOCK_DMA_BUF_H,
                "platform_device.h": MOCK_PLATFORM_DEVICE_H,
                "sched.h": MOCK_SCHED_H,
            }
            for name, content in headers.items():
                (linux_dir / name).write_text(content, encoding="utf-8")
            (root / "inc" / "binding_status.h").write_text(MOCK_BINDING_STATUS_H, encoding="utf-8")

            harness = root / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = root / "pci_driver_pm_test"

            compile_res = subprocess.run(
                cc_cmd()
                + [
                    "-std=gnu11",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wno-sign-compare",
                    "-Wno-unused-parameter",
                    "-DCONFIG_PM=1",
                    "-DCONFIG_PM_SLEEP=1",
                    "-DCONFIG_SUSPEND=1",
                    "-DCONFIG_PCI_IOV=1",
                    f"-I{root / 'inc'}",
                    f"-I{NVIDIA_INC}",
                    str(PCI_DRIVER_C),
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
                "pci_driver_pm_host",
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertIn("pci_driver_pm_host: PASS", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
