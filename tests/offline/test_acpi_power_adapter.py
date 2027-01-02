"""Host C unit tests compiling unmodified kernel-open/nvidia/acpi_power_adapter.c.

Compiles acpi_power_adapter.c in both configurations:
1. Full ACPI + x86 enabled, exercising _PSR/NVPCF discovery and notifier
   registration/teardown, GPU slot registration (including 32-slot limit and
   post-powerstate DSM callback probing across NBCI/NVHG/MXM/GPS), initial and
   event-driven _PSR sync (including fail-closed TGP rollback on -EIO, retry
   exhaustion, recovery, and gpu invalidation), D-notifier (0xD1..0xD5) work
   delivery, retries and replay at a GPU start, GPS REQUESTDXSTATE, NVPCF notify/DSM evaluation, and
   fail-closed nv_rs_acpi_is_ac_online().
2. Disabled (#else) stub configuration, verifying every fallback compiles
   cleanly and returns its documented default.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NVIDIA_DIR = ROOT / "kernel-open/nvidia"
ACPI_C = NVIDIA_DIR / "acpi_power_adapter.c"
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
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned int gfp_t;

#define GFP_KERNEL 0U
#define BIT_ULL(nr) (1ULL << (nr))
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define READ_ONCE(x) (*(const volatile typeof(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile typeof(x) *)&(x) = (v))
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

#ifndef EIO
#define EIO 5
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef ENODEV
#define ENODEV 19
#endif
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef ENOSPC
#define ENOSPC 28
#endif
#ifndef ENODATA
#define ENODATA 61
#endif
#ifndef EOPNOTSUPP
#define EOPNOTSUPP 95
#endif

#define pr_info(...) ((void)0)
#define pr_info_ratelimited(...) ((void)0)
#define pr_warn(...) ((void)0)
#define dev_info(dev, ...) ((void)(dev))
#define dev_warn(dev, ...) ((void)(dev))

#endif
"""

MOCK_LIST_H = r"""
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
struct list_head {
    struct list_head *next;
    struct list_head *prev;
};
#endif
"""

MOCK_ATOMIC_H = r"""
#ifndef _MOCK_LINUX_ATOMIC_H
#define _MOCK_LINUX_ATOMIC_H
typedef struct {
    int counter;
} atomic_t;
#define ATOMIC_INIT(i) { (i) }
static inline int atomic_read(const atomic_t *v) { return v->counter; }
static inline void atomic_set(atomic_t *v, int i) { v->counter = i; }
static inline void atomic_inc(atomic_t *v) { v->counter++; }
#endif
"""

MOCK_JIFFIES_H = r"""
#ifndef _MOCK_LINUX_JIFFIES_H
#define _MOCK_LINUX_JIFFIES_H
static inline unsigned long msecs_to_jiffies(const unsigned int m) { return (unsigned long)m; }
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
struct mutex {
    int locked;
};
#define DEFINE_MUTEX(name) struct mutex name = { 0 }
void mock_mutex_lock(struct mutex *m);
void mock_mutex_unlock(struct mutex *m);
static inline void mutex_lock(struct mutex *m) { mock_mutex_lock(m); }
static inline void mutex_unlock(struct mutex *m) { mock_mutex_unlock(m); }
#endif
"""

MOCK_SPINLOCK_H = r"""
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
typedef struct {
    int locked;
} spinlock_t;
static inline void spin_lock_init(spinlock_t *l) { l->locked = 0; }
#define spin_lock_irqsave(l, flags) do { (flags) = 0; (l)->locked++; } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); (l)->locked--; } while (0)
#endif
"""

MOCK_SLAB_H = r"""
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <linux/types.h>
void *mock_kmemdup(const void *src, size_t len);
void mock_kfree(const void *p);
static inline void *kmemdup(const void *src, size_t len, gfp_t gfp) { (void)gfp; return mock_kmemdup(src, len); }
static inline void kfree(const void *p) { mock_kfree(p); }
#endif
"""

MOCK_UUID_H = r"""
#ifndef _MOCK_LINUX_UUID_H
#define _MOCK_LINUX_UUID_H
#include <linux/types.h>
typedef struct {
    u8 b[16];
} guid_t;

#define GUID_INIT(a, b_, c, d0, d1, d2, d3, d4, d5, d6, d7) \
    ((guid_t){{ \
        (u8)((a) & 0xffu), (u8)(((a) >> 8) & 0xffu), \
        (u8)(((a) >> 16) & 0xffu), (u8)(((a) >> 24) & 0xffu), \
        (u8)((b_) & 0xffu), (u8)(((b_) >> 8) & 0xffu), \
        (u8)((c) & 0xffu), (u8)(((c) >> 8) & 0xffu), \
        (u8)(d0), (u8)(d1), (u8)(d2), (u8)(d3), \
        (u8)(d4), (u8)(d5), (u8)(d6), (u8)(d7) \
    }})
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>

struct workqueue_struct {
    int id;
};
extern struct workqueue_struct *system_wq;

struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);

struct work_struct {
    work_func_t func;
    bool pending;
};

struct delayed_work {
    struct work_struct work;
    unsigned long delay;
};

#define DECLARE_WORK(n, f) struct work_struct n = { .func = (f), .pending = false }
#define DECLARE_DELAYED_WORK(n, f) struct delayed_work n = { .work = { .func = (f), .pending = false }, .delay = 0 }
#define INIT_DELAYED_WORK(dw, f) do { (dw)->work.func = (f); (dw)->work.pending = false; (dw)->delay = 0; } while (0)
static inline struct delayed_work *to_delayed_work(struct work_struct *work)
{
    return container_of(work, struct delayed_work, work);
}

bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay);
bool cancel_work_sync(struct work_struct *work);
bool cancel_delayed_work_sync(struct delayed_work *dwork);
bool flush_work(struct work_struct *work);
#endif
"""

MOCK_PCI_H = r"""
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>

#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1fU)

struct device {
    void *acpi_handle;
};

struct pci_bus {
    u32 domain_nr;
    u8 number;
};

struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    unsigned int devfn;
    int refcount;
};

static inline int pci_domain_nr(struct pci_bus *bus) { return (int)bus->domain_nr; }
struct pci_dev *pci_dev_get(struct pci_dev *dev);
void pci_dev_put(struct pci_dev *dev);
#endif
"""

MOCK_ACPI_H = r"""
#ifndef _MOCK_LINUX_ACPI_H
#define _MOCK_LINUX_ACPI_H
#include <linux/pci.h>
#include <linux/types.h>
#include <linux/uuid.h>

typedef void *acpi_handle;
typedef u32 acpi_status;

#define AE_OK 0U
#define AE_ERROR 1U
#define AE_NOT_FOUND 5U
#define AE_CTRL_TERMINATE 0x4003U

#define ACPI_SUCCESS(a) (!(a))
#define ACPI_FAILURE(a) (!!(a))

#define ACPI_TYPE_INTEGER 1U
#define ACPI_TYPE_BUFFER 3U
#define ACPI_TYPE_DEVICE 6U
#define ACPI_ROOT_OBJECT ((acpi_handle)(uintptr_t)-1)
#define ACPI_UINT32_MAX 0xffffffffU

#define ACPI_DEVICE_NOTIFY 0x02U
#define ACPI_ALL_NOTIFY 0x03U

#define ACPI_HANDLE(dev) ((dev)->acpi_handle)

union acpi_object {
    u32 type;
    struct {
        u32 type;
        u64 value;
    } integer;
    struct {
        u32 type;
        u32 length;
        u8 *pointer;
    } buffer;
};

typedef acpi_status (*acpi_walk_callback)(acpi_handle object, u32 nesting_level, void *context, void **return_value);
typedef void (*acpi_notify_handler)(acpi_handle device, u32 value, void *context);

acpi_status acpi_walk_namespace(u32 type, acpi_handle start_object, u32 max_depth,
                                acpi_walk_callback descending_callback,
                                acpi_walk_callback ascending_callback,
                                void *context, void **return_value);
acpi_status acpi_get_handle(acpi_handle parent, const char *pathname, acpi_handle *ret_handle);
acpi_status acpi_install_notify_handler(acpi_handle device, u32 handler_type,
                                        acpi_notify_handler handler, void *context);
acpi_status acpi_remove_notify_handler(acpi_handle device, u32 handler_type,
                                       acpi_notify_handler handler);
acpi_status acpi_evaluate_integer(acpi_handle handle, const char *pathname, void *arguments,
                                  unsigned long long *data);
bool acpi_check_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 funcs);
union acpi_object *acpi_evaluate_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 func,
                                     union acpi_object *argv4);
void mock_acpi_free(void *ptr);
#define ACPI_FREE(ptr) mock_acpi_free(ptr)
#endif
"""

HARNESS_FULL_C = r"""
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <linux/acpi.h>
#include <linux/atomic.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/types.h>
#include <linux/uuid.h>
#include <linux/workqueue.h>

#include "acpi_power_adapter.h"
#include "pci_adapter.h"

/* External Rust callbacks expected by acpi_power_adapter.c */
void nv_rs_rmapi_node_lock(void);
void nv_rs_rmapi_node_unlock(void);
int nv_rs_ga10x_set_power_source(u32 gpu_id, u32 on_battery, u32 *out_aux_state, bool *out_has_aux);
int nv_rs_ga10x_set_aux_power_state(u32 gpu_id, u32 aux_state, u32 *out_aux_state, bool *out_has_aux);
void nv_rs_laptop_tgp_on_power_transition(bool reset_budget, bool queue_immediate, bool force_rollback);
void nv_rs_ga10x_nvpcf_event(void);

/* ---------------- Global mock state ---------------- */

static struct workqueue_struct mock_wq = { .id = 1 };
struct workqueue_struct *system_wq = &mock_wq;

struct nv_rs_pci {
    struct pci_dev *pdev;
};

void *nv_rs_pci_pdev(struct nv_rs_pci *pci) { return pci ? pci->pdev : NULL; }

static int mock_live_allocs = 0;
static int mock_live_acpi_objs = 0;
static int mock_mutex_depth = 0;
static int mock_rmapi_lock_depth = 0;

void *mock_kmemdup(const void *src, size_t len)
{
    void *p = malloc(len ? len : 1);
    if (p) {
        if (len)
            memcpy(p, src, len);
        mock_live_allocs++;
    }
    return p;
}

void mock_kfree(const void *p)
{
    if (!p)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)p);
}

void mock_acpi_free(void *p)
{
    if (!p)
        return;
    assert(mock_live_acpi_objs > 0);
    mock_live_acpi_objs--;
    free(p);
}

void mock_mutex_lock(struct mutex *m)
{
    assert(m->locked == 0);
    m->locked = 1;
    mock_mutex_depth++;
}

void mock_mutex_unlock(struct mutex *m)
{
    assert(m->locked == 1);
    m->locked = 0;
    mock_mutex_depth--;
}

void nv_rs_rmapi_node_lock(void)
{
    assert(mock_rmapi_lock_depth == 0);
    mock_rmapi_lock_depth = 1;
}

void nv_rs_rmapi_node_unlock(void)
{
    assert(mock_rmapi_lock_depth == 1);
    mock_rmapi_lock_depth = 0;
}

struct pci_dev *pci_dev_get(struct pci_dev *dev)
{
    if (dev)
        dev->refcount++;
    return dev;
}

void pci_dev_put(struct pci_dev *dev)
{
    if (dev) {
        assert(dev->refcount > 0);
        dev->refcount--;
    }
}

/* ---------------- Workqueue mocks ---------------- */

static struct work_struct *mock_last_queued_work = NULL;
static int mock_queue_work_calls = 0;
static struct delayed_work *mock_last_delayed_work = NULL;
static int mock_queue_delayed_calls = 0;
static int mock_mod_delayed_calls = 0;
static int mock_cancel_work_calls = 0;
static int mock_cancel_delayed_calls = 0;
static int mock_flush_work_calls = 0;

bool queue_work(struct workqueue_struct *wq, struct work_struct *work)
{
    assert(wq == system_wq);
    work->pending = true;
    mock_last_queued_work = work;
    mock_queue_work_calls++;
    return true;
}

bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
    assert(wq == system_wq);
    dwork->work.pending = true;
    dwork->delay = delay;
    mock_last_delayed_work = dwork;
    mock_queue_delayed_calls++;
    return true;
}

bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dwork, unsigned long delay)
{
    assert(wq == system_wq);
    dwork->work.pending = true;
    dwork->delay = delay;
    mock_last_delayed_work = dwork;
    mock_mod_delayed_calls++;
    return true;
}

bool cancel_work_sync(struct work_struct *work)
{
    work->pending = false;
    mock_cancel_work_calls++;
    return true;
}

bool cancel_delayed_work_sync(struct delayed_work *dwork)
{
    dwork->work.pending = false;
    mock_cancel_delayed_calls++;
    return true;
}

bool flush_work(struct work_struct *work)
{
    (void)work;
    mock_flush_work_calls++;
    return true;
}

/* ---------------- ACPI mocks ---------------- */

static int mock_psr_dev_tok = 1;
static int mock_nvpcf_dev_tok = 2;
static int mock_gpu_dev_tok = 3;
static bool mock_has_psr_dev = true;
static bool mock_has_nvpcf_dev = true;
static acpi_status mock_install_psr_status = AE_OK;
static acpi_status mock_install_nvpcf_status = AE_OK;
static acpi_status mock_install_dev_status = AE_OK;

static acpi_notify_handler mock_psr_notify_fn = NULL;
static acpi_notify_handler mock_nvpcf_notify_fn = NULL;
static acpi_notify_handler mock_dev_notify_fn = NULL;
static void *mock_dev_notify_ctx = NULL;
static int mock_notify_installed_count = 0;

static acpi_status mock_psr_eval_status = AE_OK;
static unsigned long long mock_psr_eval_val = 1ULL;

acpi_status acpi_walk_namespace(u32 type, acpi_handle start_object, u32 max_depth,
                                acpi_walk_callback descending_callback,
                                acpi_walk_callback ascending_callback,
                                void *context, void **return_value)
{
    (void)type;
    (void)start_object;
    (void)max_depth;
    (void)ascending_callback;
    if (mock_has_psr_dev && descending_callback) {
        acpi_status st = descending_callback(&mock_psr_dev_tok, 1, context, return_value);
        if (st == AE_CTRL_TERMINATE)
            return AE_OK;
    }
    return AE_OK;
}

acpi_status acpi_get_handle(acpi_handle parent, const char *pathname, acpi_handle *ret_handle)
{
    if (parent == &mock_psr_dev_tok && strcmp(pathname, "_PSR") == 0) {
        *ret_handle = &mock_psr_dev_tok;
        return AE_OK;
    }
    if (parent == NULL && strcmp(pathname, "\\_SB.NPCF") == 0 && mock_has_nvpcf_dev) {
        *ret_handle = &mock_nvpcf_dev_tok;
        return AE_OK;
    }
    return AE_NOT_FOUND;
}

acpi_status acpi_install_notify_handler(acpi_handle device, u32 handler_type,
                                        acpi_notify_handler handler, void *context)
{
    if (device == &mock_psr_dev_tok) {
        assert(handler_type == ACPI_ALL_NOTIFY);
        if (ACPI_FAILURE(mock_install_psr_status))
            return mock_install_psr_status;
        mock_psr_notify_fn = handler;
        mock_notify_installed_count++;
        return AE_OK;
    }
    if (device == &mock_nvpcf_dev_tok) {
        assert(handler_type == ACPI_DEVICE_NOTIFY);
        if (ACPI_FAILURE(mock_install_nvpcf_status))
            return mock_install_nvpcf_status;
        mock_nvpcf_notify_fn = handler;
        mock_notify_installed_count++;
        return AE_OK;
    }
    if (ACPI_FAILURE(mock_install_dev_status))
        return mock_install_dev_status;
    mock_dev_notify_fn = handler;
    mock_dev_notify_ctx = context;
    mock_notify_installed_count++;
    return AE_OK;
}

acpi_status acpi_remove_notify_handler(acpi_handle device, u32 handler_type,
                                       acpi_notify_handler handler)
{
    (void)handler_type;
    if (device == &mock_psr_dev_tok) {
        assert(handler == mock_psr_notify_fn);
        mock_psr_notify_fn = NULL;
    } else if (device == &mock_nvpcf_dev_tok) {
        assert(handler == mock_nvpcf_notify_fn);
        mock_nvpcf_notify_fn = NULL;
    } else {
        assert(handler == mock_dev_notify_fn);
        mock_dev_notify_fn = NULL;
        mock_dev_notify_ctx = NULL;
    }
    assert(mock_notify_installed_count > 0);
    mock_notify_installed_count--;
    return AE_OK;
}

acpi_status acpi_evaluate_integer(acpi_handle handle, const char *pathname, void *arguments,
                                  unsigned long long *data)
{
    (void)arguments;
    assert(handle == &mock_psr_dev_tok && strcmp(pathname, "_PSR") == 0);
    if (ACPI_FAILURE(mock_psr_eval_status))
        return mock_psr_eval_status;
    *data = mock_psr_eval_val;
    return AE_OK;
}

/* DSM mock state */
static u64 mock_gps2_funcs = 0;
static u64 mock_gps1_funcs = 0;
static u64 mock_nvpcf_funcs = 0;
static int mock_gps1_probe_calls = 0;
static int mock_dsm_post_cb_calls = 0;
static u32 mock_last_post_cb_arg = 0;
static int mock_req_dnot_calls = 0;
static int mock_mod_delayed_at_request = 0;

static u32 mock_nvpcf_reply_type = ACPI_TYPE_BUFFER;
static u8 mock_nvpcf_reply_buf[16];
static u32 mock_nvpcf_reply_len = 0;
static u64 mock_nvpcf_reply_int = 0;
static bool mock_nvpcf_return_null = false;

static const guid_t k_gps_guid = GUID_INIT(
    0xA3132D01u, 0x8CDAu, 0x49BAu,
    0xA5u, 0x2Eu, 0xBCu, 0x9Du, 0x46u, 0xDFu, 0x6Bu, 0x81u);
static const guid_t k_nvpcf_guid = GUID_INIT(
    0x36b49710u, 0x2483u, 0x11e7u,
    0x95u, 0x98u, 0x08u, 0x00u, 0x20u, 0x0cu, 0x9au, 0x66u);

static bool guid_eq(const guid_t *a, const guid_t *b)
{
    return memcmp(a->b, b->b, 16) == 0;
}

bool acpi_check_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 funcs)
{
    if (handle == &mock_gpu_dev_tok && guid_eq(guid, &k_gps_guid)) {
        if (rev == 0x200u)
            return (mock_gps2_funcs & funcs) == funcs;
        if (rev == 0x100u) {
            mock_gps1_probe_calls++;
            return (mock_gps1_funcs & funcs) == funcs;
        }
    }
    if (handle == &mock_nvpcf_dev_tok && guid_eq(guid, &k_nvpcf_guid) && rev == 0x200u)
        return (mock_nvpcf_funcs & funcs) == funcs;
    return false;
}

static union acpi_object *alloc_int_obj(u64 val)
{
    union acpi_object *o = calloc(1, sizeof(*o));
    assert(o != NULL);
    o->type = ACPI_TYPE_INTEGER;
    o->integer.value = val;
    mock_live_acpi_objs++;
    return o;
}

static union acpi_object *alloc_buf_obj(const u8 *src, u32 len)
{
    size_t total = sizeof(union acpi_object) + len;
    union acpi_object *o = calloc(1, total);
    assert(o != NULL);
    o->type = ACPI_TYPE_BUFFER;
    o->buffer.length = len;
    o->buffer.pointer = (u8 *)(o + 1);
    if (len)
        memcpy(o->buffer.pointer, src, len);
    mock_live_acpi_objs++;
    return o;
}

static u64 mock_nvpcf_expect_func = 0;
static u32 mock_nvpcf_expect_in_len = 4;
static u8 mock_nvpcf_expect_in_buf[16] = { 0 };
static int mock_nvpcf_dsm_calls = 0;

static void set_nvpcf_expect(u64 func, const void *buf, u32 len)
{
    static const u8 zero_arg[4] = { 0, 0, 0, 0 };
    mock_nvpcf_expect_func = func;
    if (buf && len > 0) {
        assert(len <= sizeof(mock_nvpcf_expect_in_buf));
        mock_nvpcf_expect_in_len = len;
        memcpy(mock_nvpcf_expect_in_buf, buf, len);
    } else {
        mock_nvpcf_expect_in_len = sizeof(zero_arg);
        memcpy(mock_nvpcf_expect_in_buf, zero_arg, sizeof(zero_arg));
    }
}

union acpi_object *acpi_evaluate_dsm(acpi_handle handle, const guid_t *guid, u64 rev, u64 func,
                                     union acpi_object *argv4)
{
    if (handle == &mock_gpu_dev_tok && guid_eq(guid, &k_gps_guid)) {
        if (rev == 0x200u && func == 0x13u) {
            u32 arg = 0;
            memcpy(&arg, argv4->buffer.pointer, sizeof(arg));
            if (arg == 0)
                return alloc_int_obj(1u << 2); /* POSTPOWERSTATE_BIT */
            mock_dsm_post_cb_calls++;
            mock_last_post_cb_arg = arg;
            return alloc_int_obj(0);
        }
        if (rev == 0x200u && func == 0x12u) {
            mock_req_dnot_calls++;
            mock_mod_delayed_at_request = mock_mod_delayed_calls;
            return alloc_int_obj(0);
        }
    }
    if (handle == &mock_nvpcf_dev_tok && guid_eq(guid, &k_nvpcf_guid)) {
        assert(rev == 0x200u);
        assert(func == mock_nvpcf_expect_func);
        assert(argv4 != NULL && argv4->buffer.type == ACPI_TYPE_BUFFER);
        assert(argv4->buffer.length == mock_nvpcf_expect_in_len);
        assert(argv4->buffer.pointer != NULL);
        assert(memcmp(argv4->buffer.pointer, mock_nvpcf_expect_in_buf, mock_nvpcf_expect_in_len) == 0);
        mock_nvpcf_dsm_calls++;
        if (mock_nvpcf_return_null)
            return NULL;
        if (mock_nvpcf_reply_type == ACPI_TYPE_INTEGER)
            return alloc_int_obj(mock_nvpcf_reply_int);
        return alloc_buf_obj(mock_nvpcf_reply_buf, mock_nvpcf_reply_len);
    }
    return NULL;
}

/* ---------------- Driver Rust callback mocks ---------------- */

static int mock_set_pwr_calls = 0;
static u32 mock_last_pwr_gpu = 0;
static u32 mock_last_on_battery = 99;
static int mock_set_pwr_rc = 0;
static u32 mock_set_pwr_aux = 0;
static bool mock_set_pwr_has_aux = false;

int nv_rs_ga10x_set_power_source(u32 gpu_id, u32 on_battery, u32 *out_aux_state, bool *out_has_aux)
{
    assert(mock_rmapi_lock_depth == 1);
    mock_set_pwr_calls++;
    mock_last_pwr_gpu = gpu_id;
    mock_last_on_battery = on_battery;
    *out_aux_state = mock_set_pwr_aux;
    *out_has_aux = mock_set_pwr_has_aux;
    return mock_set_pwr_rc;
}

static int mock_set_aux_calls = 0;
static u32 mock_last_aux_req = 99;
static int mock_set_aux_rc = 0;
static u32 mock_set_aux_post = 0;
static bool mock_set_aux_has_post = false;

int nv_rs_ga10x_set_aux_power_state(u32 gpu_id, u32 aux_state, u32 *out_aux_state, bool *out_has_aux)
{
    (void)gpu_id;
    assert(mock_rmapi_lock_depth == 1);
    mock_set_aux_calls++;
    mock_last_aux_req = aux_state;
    *out_aux_state = mock_set_aux_post;
    *out_has_aux = mock_set_aux_has_post;
    return mock_set_aux_rc;
}

static int mock_tgp_calls = 0;
static bool mock_last_tgp_reset = false;
static bool mock_last_tgp_imm = false;
static bool mock_last_tgp_rollback = false;

void nv_rs_laptop_tgp_on_power_transition(bool reset_budget, bool queue_immediate, bool force_rollback)
{
    mock_tgp_calls++;
    mock_last_tgp_reset = reset_budget;
    mock_last_tgp_imm = queue_immediate;
    mock_last_tgp_rollback = force_rollback;
}

static int mock_nvpcf_event_calls = 0;
void nv_rs_ga10x_nvpcf_event(void)
{
    assert(mock_rmapi_lock_depth == 1);
    mock_nvpcf_event_calls++;
}

/* ---------------- Test cases ---------------- */

static void test_init_ac_online_and_nvpcf(void)
{
    /* Fail-closed when _PSR notifier install fails. */
    mock_has_psr_dev = true;
    mock_has_nvpcf_dev = true;
    mock_install_psr_status = AE_ERROR;
    assert(nv_rs_acpi_power_init() == 0);
    assert(!nv_rs_acpi_is_ac_online());
    assert(nv_rs_acpi_nvpcf_present());
    nv_rs_acpi_power_exit();
    assert(!nv_rs_acpi_nvpcf_present());
    assert(mock_notify_installed_count == 0);

    /* Healthy init: _PSR online/offline + NVPCF event + NVPCF DSM evaluation. */
    mock_install_psr_status = AE_OK;
    mock_psr_eval_status = AE_OK;
    mock_psr_eval_val = 1ULL;
    assert(nv_rs_acpi_power_init() == 0);
    assert(nv_rs_acpi_is_ac_online());
    mock_psr_eval_val = 0ULL;
    assert(!nv_rs_acpi_is_ac_online());
    mock_psr_eval_val = 1ULL;
    mock_psr_eval_status = AE_ERROR;
    assert(!nv_rs_acpi_is_ac_online());
    mock_psr_eval_status = AE_OK;

    /* NVPCF notify 0xC0 posts event under RM API lock; other events ignored. */
    mock_nvpcf_event_calls = 0;
    assert(mock_nvpcf_notify_fn != NULL);
    mock_nvpcf_notify_fn(&mock_nvpcf_dev_tok, 0x80u, NULL);
    assert(mock_nvpcf_event_calls == 0);
    mock_nvpcf_notify_fn(&mock_nvpcf_dev_tok, 0xc0u, NULL);
    assert(mock_nvpcf_event_calls == 1);

    /* NVPCF DSM argument validation, BUFFER/INTEGER replies, error range, and ENOSPC. */
    u8 out[16];
    u16 len = 0;
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 0, NULL, &len) == -EINVAL);
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 0, out, &len) == -EINVAL);
    len = sizeof(out);
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 4, out, &len) == -EINVAL);
    assert(nv_rs_acpi_eval_nvpcf_dsm(64, NULL, 0, out, &len) == -EINVAL);

    /* subfunc != 0 requires acpi_check_dsm bit. */
    mock_nvpcf_funcs = 0;
    assert(nv_rs_acpi_eval_nvpcf_dsm(2, NULL, 0, out, &len) == -EOPNOTSUPP);

    /* subfunc == 0 skips acpi_check_dsm and returns BUFFER payload. */
    mock_nvpcf_dsm_calls = 0;
    mock_nvpcf_reply_type = ACPI_TYPE_BUFFER;
    mock_nvpcf_reply_len = 6;
    memcpy(mock_nvpcf_reply_buf, "\x11\x22\x33\x44\x55\x66", 6);
    len = 4;
    set_nvpcf_expect(0, NULL, 0);
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 0, out, &len) == -ENOSPC);
    len = sizeof(out);
    u8 in_arg[4] = { 1, 2, 3, 4 };
    set_nvpcf_expect(0, in_arg, 4);
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, in_arg, 4, out, &len) == 0);
    assert(len == 6 && memcmp(out, "\x11\x22\x33\x44\x55\x66", 6) == 0);

    /* 4-byte DSM error value in [0x80000001..0x80000003] returns -EIO. */
    mock_nvpcf_funcs = BIT_ULL(3);
    u32 dsm_err = 0x80000003u;
    memcpy(mock_nvpcf_reply_buf, &dsm_err, 4);
    mock_nvpcf_reply_len = 4;
    len = sizeof(out);
    set_nvpcf_expect(3, NULL, 0);
    assert(nv_rs_acpi_eval_nvpcf_dsm(3, NULL, 0, out, &len) == -EIO);

    /* INTEGER reply succeeds when cap >= 4, else -ENOSPC, and rejects DSM error range. */
    mock_nvpcf_reply_type = ACPI_TYPE_INTEGER;
    mock_nvpcf_reply_int = 0x12345678ULL;
    len = 2;
    set_nvpcf_expect(3, NULL, 0);
    assert(nv_rs_acpi_eval_nvpcf_dsm(3, NULL, 0, out, &len) == -ENOSPC);
    len = sizeof(out);
    set_nvpcf_expect(3, NULL, 0);
    assert(nv_rs_acpi_eval_nvpcf_dsm(3, NULL, 0, out, &len) == 0);
    u32 got = 0;
    memcpy(&got, out, 4);
    assert(len == 4 && got == 0x12345678u);

    mock_nvpcf_reply_int = 0x80000001ULL;
    len = sizeof(out);
    set_nvpcf_expect(3, NULL, 0);
    assert(nv_rs_acpi_eval_nvpcf_dsm(3, NULL, 0, out, &len) == -EIO);
    assert(mock_nvpcf_dsm_calls == 6);

    nv_rs_acpi_power_exit();
    len = sizeof(out);
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 0, out, &len) == -ENODEV);
    assert(!nv_rs_acpi_is_ac_online());
    assert(mock_notify_installed_count == 0);
}

static void test_register_psr_sync_and_dnotifier(void)
{
    struct pci_bus bus = { .domain_nr = 0, .number = 0x01 };
    struct pci_dev pdev = {
        .dev = { .acpi_handle = &mock_gpu_dev_tok },
        .bus = &bus,
        .devfn = (0x00u << 3) | 0x00u,
        .refcount = 1,
    };
    struct nv_rs_pci pci = { .pdev = &pdev };

    mock_has_psr_dev = true;
    mock_has_nvpcf_dev = false;
    mock_install_psr_status = AE_OK;
    mock_install_dev_status = AE_OK;
    mock_psr_eval_status = AE_OK;
    mock_psr_eval_val = 1ULL;
    assert(nv_rs_acpi_power_init() == 0);

    assert(nv_rs_acpi_power_register(NULL) == -EINVAL);

    /* GPS 2x provides POSTPOWERSTATE_BIT; GPS 1x probe must be skipped once GPS 2x succeeds. */
    mock_gps2_funcs = BIT_ULL(0x13) | BIT_ULL(0x12);
    mock_gps1_funcs = BIT_ULL(0x13);
    mock_gps1_probe_calls = 0;
    assert(nv_rs_acpi_power_register(&pdev) == 0);
    assert(mock_gps1_probe_calls == 0);
    assert(mock_dev_notify_fn != NULL);

    /* nv_rs_acpi_request_dnotifier invokes GPS 2x subfunc 0x12. */
    mock_req_dnot_calls = 0;
    nv_rs_acpi_request_dnotifier(&pci);
    assert(mock_req_dnot_calls == 1);

    /* Initial sync on AC (psr=1 -> on_battery=0) with post-powerstate callback (aux=3). */
    mock_set_pwr_calls = 0;
    mock_set_pwr_rc = 0;
    mock_set_pwr_aux = 3;
    mock_set_pwr_has_aux = true;
    mock_dsm_post_cb_calls = 0;
    nv_rs_acpi_sync_initial(&pci);
    assert(mock_set_pwr_calls == 1 && mock_last_on_battery == 0 && mock_last_pwr_gpu == 0x00000100u);
    assert(mock_dsm_post_cb_calls == 1 && mock_last_post_cb_arg == ((1u << 2) | (3u << 4)));
    assert(pdev.refcount == 1);

    /* _PSR notify (0x80) while still AC: slot is already synced -> no duplicate PMU RPC, TGP reconciled. */
    mock_queue_work_calls = 0;
    mock_psr_notify_fn(&mock_psr_dev_tok, 0x80u, NULL);
    assert(mock_queue_work_calls == 1 && mock_last_queued_work != NULL);
    mock_tgp_calls = 0;
    mock_last_queued_work->func(mock_last_queued_work);
    assert(mock_set_pwr_calls == 1);
    assert(mock_tgp_calls >= 1 && !mock_last_tgp_rollback);

    /* Invalidate GPU -> next _PSR sync re-delivers even with same AC value. */
    nv_rs_acpi_invalidate_gpu(0x00000100u);
    mock_last_queued_work->func(mock_last_queued_work);
    assert(mock_set_pwr_calls == 2);

    /* _PSR read error (-EIO) triggers fail-closed TGP rollback and queues retry work. */
    mock_psr_eval_status = AE_ERROR;
    mock_tgp_calls = 0;
    mock_queue_delayed_calls = 0;
    mock_last_queued_work->func(mock_last_queued_work);
    assert(mock_tgp_calls == 1 && mock_last_tgp_rollback && mock_last_tgp_imm);
    assert(mock_queue_delayed_calls == 1 && mock_last_delayed_work != NULL);

    /* Recovery to battery (psr=0 -> on_battery=1) via retry work clears rollback and delivers to GPU. */
    mock_psr_eval_status = AE_OK;
    mock_psr_eval_val = 0ULL;
    mock_tgp_calls = 0;
    mock_last_delayed_work->work.func(&mock_last_delayed_work->work);
    assert(mock_set_pwr_calls == 3 && mock_last_on_battery == 1);
    assert(mock_tgp_calls == 1 && mock_last_tgp_reset && mock_last_tgp_imm && !mock_last_tgp_rollback);

    /* D-notifier 0xD3 -> aux=2 delivered to nv_rs_ga10x_set_aux_power_state + post callback. */
    mock_mod_delayed_calls = 0;
    mock_dev_notify_fn(&mock_gpu_dev_tok, 0xd0u, mock_dev_notify_ctx); /* out of range -> ignored */
    assert(mock_mod_delayed_calls == 0);
    mock_dev_notify_fn(&mock_gpu_dev_tok, 0xd3u, mock_dev_notify_ctx);
    assert(mock_mod_delayed_calls == 1 && mock_last_delayed_work != NULL);

    mock_set_aux_calls = 0;
    mock_set_aux_rc = 0;
    mock_set_aux_post = 2;
    mock_set_aux_has_post = true;
    mock_dsm_post_cb_calls = 0;
    mock_last_delayed_work->work.func(&mock_last_delayed_work->work);
    assert(mock_set_aux_calls == 1 && mock_last_aux_req == 2);
    assert(mock_dsm_post_cb_calls == 1 && mock_last_post_cb_arg == ((1u << 2) | (2u << 4)));

    /* Transient D-notifier failure requeues up to NV_RS_PSR_MAX_RETRIES (4) then stops. */
    mock_set_aux_rc = -EIO;
    mock_set_aux_has_post = false;
    mock_dev_notify_fn(&mock_gpu_dev_tok, 0xd5u, mock_dev_notify_ctx);
    struct delayed_work *dnot_dw = mock_last_delayed_work;
    mock_set_aux_calls = 0;
    mock_queue_delayed_calls = 0;
    for (int i = 0; i < 6; i++) {
        if (!dnot_dw->work.pending)
            break;
        dnot_dw->work.pending = false;
        dnot_dw->work.func(&dnot_dw->work);
    }
    assert(mock_set_aux_calls == 5); /* 1 initial + 4 retries */
    assert(mock_queue_delayed_calls == 4);

    /* A GPU start applies the last level again, before it asks the firmware: here nothing answers. */
    mock_set_aux_rc = 0;
    mock_set_aux_calls = 0;
    mock_mod_delayed_calls = 0;
    nv_rs_acpi_request_dnotifier(&pci);
    assert(mock_mod_delayed_calls == 1 && mock_mod_delayed_at_request == 1 && mock_last_delayed_work == dnot_dw);
    dnot_dw->work.func(&dnot_dw->work);
    assert(mock_set_aux_calls == 1 && mock_last_aux_req == 4);

    /* A level that arrives while the GPU is off (-ENODEV) is not retried, and the next start applies it. */
    mock_set_aux_rc = -ENODEV;
    mock_queue_delayed_calls = 0;
    mock_dev_notify_fn(&mock_gpu_dev_tok, 0xd2u, mock_dev_notify_ctx);
    dnot_dw->work.func(&dnot_dw->work);
    assert(mock_set_aux_calls == 2 && mock_queue_delayed_calls == 0);
    mock_set_aux_rc = 0;
    nv_rs_acpi_request_dnotifier(&pci);
    dnot_dw->work.func(&dnot_dw->work);
    assert(mock_set_aux_calls == 3 && mock_last_aux_req == 1);

    /* An answer of the firmware replaces the old level before the work runs. */
    nv_rs_acpi_request_dnotifier(&pci);
    mock_dev_notify_fn(&mock_gpu_dev_tok, 0xd1u, mock_dev_notify_ctx);
    dnot_dw->work.func(&dnot_dw->work);
    assert(mock_set_aux_calls == 4 && mock_last_aux_req == 0);

    /* Fill remaining 31 slots; 33rd registration must return -ENOSPC. */
    struct pci_dev extras[32];
    for (int i = 0; i < 31; i++) {
        memset(&extras[i], 0, sizeof(extras[i]));
        extras[i].bus = &bus;
        extras[i].devfn = (unsigned int)((i + 1) << 3);
        assert(nv_rs_acpi_power_register(&extras[i]) == 0);
    }
    memset(&extras[31], 0, sizeof(extras[31]));
    extras[31].bus = &bus;
    assert(nv_rs_acpi_power_register(&extras[31]) == -ENOSPC);

    for (int i = 0; i < 31; i++)
        nv_rs_acpi_power_unregister(&extras[i]);
    nv_rs_acpi_power_unregister(&pdev);

    /* Unregistering must release slots so another device can register before exit, without the old level. */
    extras[31].dev.acpi_handle = &mock_gpu_dev_tok;
    assert(nv_rs_acpi_power_register(&extras[31]) == 0);
    mock_mod_delayed_calls = 0;
    nv_rs_acpi_request_dnotifier(&(struct nv_rs_pci){ .pdev = &extras[31] });
    assert(mock_mod_delayed_calls == 0);
    nv_rs_acpi_power_unregister(&extras[31]);
    assert(extras[31].refcount == 0);

    nv_rs_acpi_power_exit();
    assert(mock_notify_installed_count == 0);
    assert(pdev.refcount == 1);
}

int main(void)
{
    test_init_ac_online_and_nvpcf();
    test_register_psr_sync_and_dnotifier();
    assert(mock_live_allocs == 0);
    assert(mock_live_acpi_objs == 0);
    assert(mock_mutex_depth == 0);
    assert(mock_rmapi_lock_depth == 0);
    puts("OK");
    return 0;
}
"""

HARNESS_STUBS_C = r"""
#include <assert.h>
#include <stdio.h>

#include <linux/types.h>
#include "acpi_power_adapter.h"

int main(void)
{
    u8 buf[8];
    u16 len = sizeof(buf);
    assert(nv_rs_acpi_power_init() == 0);
    assert(nv_rs_acpi_power_register(NULL) == 0);
    nv_rs_acpi_power_unregister(NULL);
    nv_rs_acpi_sync_initial(NULL);
    nv_rs_acpi_invalidate_gpu(0);
    nv_rs_acpi_request_dnotifier(NULL);
    assert(!nv_rs_acpi_nvpcf_present());
    assert(nv_rs_acpi_eval_nvpcf_dsm(0, NULL, 0, buf, &len) == -EOPNOTSUPP);
    assert(!nv_rs_acpi_is_ac_online());
    nv_rs_acpi_power_exit();
    puts("OK");
    return 0;
}
"""


def _write_mock_headers(inc_dir: Path) -> None:
    linux_dir = inc_dir / "linux"
    linux_dir.mkdir(parents=True)
    headers = {
        "acpi.h": MOCK_ACPI_H,
        "atomic.h": MOCK_ATOMIC_H,
        "jiffies.h": MOCK_JIFFIES_H,
        "list.h": MOCK_LIST_H,
        "mutex.h": MOCK_MUTEX_H,
        "pci.h": MOCK_PCI_H,
        "slab.h": MOCK_SLAB_H,
        "spinlock.h": MOCK_SPINLOCK_H,
        "types.h": MOCK_TYPES_H,
        "uuid.h": MOCK_UUID_H,
        "workqueue.h": MOCK_WORKQUEUE_H,
    }
    for name, content in headers.items():
        (linux_dir / name).write_text(content, encoding="utf-8")


class AcpiPowerAdapterHostTests(unittest.TestCase):
    def _compile_and_run(self, harness_src: str, extra_defines: list[str]) -> None:
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            inc_dir = td / "include"
            _write_mock_headers(inc_dir)
            harness = td / "harness.c"
            harness.write_text(harness_src, encoding="utf-8")
            binary = td / "acpi_power_test"
            cmd = [
                compiler,
                "-std=gnu11",
                "-O2",
                "-UNDEBUG",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wmissing-prototypes",
                "-Wstrict-prototypes",
                *extra_defines,
                "-I",
                str(inc_dir),
                "-I",
                str(NVIDIA_DIR),
                str(ACPI_C),
                str(harness),
                "-o",
                str(binary),
            ]
            subprocess.run(cmd, check=True, timeout=SUBPROCESS_TIMEOUT)
            res = subprocess.run([str(binary)], check=True, capture_output=True, text=True, timeout=SUBPROCESS_TIMEOUT)
            self.assertEqual(res.stdout.strip(), "OK")

    def test_acpi_power_adapter_enabled(self) -> None:
        self._compile_and_run(HARNESS_FULL_C, ["-DCONFIG_ACPI=1", "-DCONFIG_X86=1"])

    def test_acpi_power_adapter_disabled_stubs(self) -> None:
        self._compile_and_run(HARNESS_STUBS_C, [])


if __name__ == "__main__":
    unittest.main()
