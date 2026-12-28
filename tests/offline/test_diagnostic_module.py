#!/usr/bin/env python3
"""Host C unit tests compiling unmodified kernel-open/nvidia/diagnostic.c
(with CONFIG_COMPAT enabled) against strict host C mocks."""
from __future__ import annotations

from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
KERNEL_NVIDIA = REPO_ROOT / "kernel-open/nvidia"
SUBPROCESS_TIMEOUT = 60

MOCK_TYPES_H = r"""
#ifndef MOCK_LINUX_TYPES_H
#define MOCK_LINUX_TYPES_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef EFAULT
#define EFAULT 14
#endif
#ifndef EBUSY
#define EBUSY 16
#endif
#ifndef ENOTTY
#define ENOTTY 25
#endif
#ifndef EOVERFLOW
#define EOVERFLOW 75
#endif
#ifndef EBADFD
#define EBADFD 77
#endif
#ifndef ERESTARTSYS
#define ERESTARTSYS 512
#endif
#ifndef EIO
#define EIO 5
#endif
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef int32_t s32;
typedef uint64_t u64;
typedef uint64_t phys_addr_t;
struct cdev;
#define __user
#define ARCH_KMALLOC_MINALIGN 8
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#endif
"""

MOCK_INIT_H = r"""
#ifndef MOCK_LINUX_INIT_H
#define MOCK_LINUX_INIT_H
#define __init
#define __exit
#endif
"""

MOCK_VERSION_H = r"""
#ifndef MOCK_LINUX_VERSION_H
#define MOCK_LINUX_VERSION_H
#define KERNEL_VERSION(a, b, c) (((a) << 16) + ((b) << 8) + (c))
#define LINUX_VERSION_CODE KERNEL_VERSION(6, 8, 0)
#endif
"""

MOCK_DELAY_H = r"""
#ifndef MOCK_LINUX_DELAY_H
#define MOCK_LINUX_DELAY_H
void msleep(unsigned int msecs);
#endif
"""

MOCK_MUTEX_H = r"""
#ifndef MOCK_LINUX_MUTEX_H
#define MOCK_LINUX_MUTEX_H
struct mutex {
    int id;
    int held;
};
#define DEFINE_MUTEX(name) struct mutex name = { .id = 1, .held = 0 }
void mock_mutex_init(struct mutex *m);
void mock_mutex_lock(struct mutex *m);
int mock_mutex_lock_interruptible(struct mutex *m);
void mock_mutex_unlock(struct mutex *m);
#define mutex_init(m) mock_mutex_init((m))
#define mutex_lock(m) mock_mutex_lock((m))
#define mutex_lock_interruptible(m) mock_mutex_lock_interruptible((m))
#define mutex_unlock(m) mock_mutex_unlock((m))
#endif
"""

MOCK_SLAB_H = r"""
#ifndef MOCK_LINUX_SLAB_H
#define MOCK_LINUX_SLAB_H
#include <linux/types.h>
#define GFP_KERNEL 0x01U
void *mock_kmalloc(size_t size, unsigned int flags, int zero);
void mock_kfree(const void *ptr);
static inline void *kzalloc(size_t size, unsigned int flags)
{
    return mock_kmalloc(size, flags, 1);
}
static inline void *kmalloc(size_t size, unsigned int flags)
{
    return mock_kmalloc(size, flags, 0);
}
static inline void kfree(const void *ptr)
{
    mock_kfree(ptr);
}
#endif
"""

MOCK_UACCESS_H = r"""
#ifndef MOCK_LINUX_UACCESS_H
#define MOCK_LINUX_UACCESS_H
#include <linux/types.h>
static inline void *u64_to_user_ptr(u64 val)
{
    return (void *)(uintptr_t)val;
}
unsigned long copy_from_user(void *to, const void *from, unsigned long n);
unsigned long copy_to_user(void *to, const void *from, unsigned long n);
#endif
"""

MOCK_COMPAT_H = r"""
#ifndef MOCK_LINUX_COMPAT_H
#define MOCK_LINUX_COMPAT_H
#include <linux/types.h>
/* The host buffer need not reside below 4 GiB. Model a compat address
 * independently from the host address so forwarding the raw argument fails. */
#define MOCK_COMPAT_ADDRESS 0x10000U
extern void *mock_compat_buffer;
static inline void *compat_ptr(u32 uptr)
{
    return uptr == MOCK_COMPAT_ADDRESS ? mock_compat_buffer : NULL;
}
#endif
"""

MOCK_WORKQUEUE_H = r"""
#ifndef MOCK_LINUX_WORKQUEUE_H
#define MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
#define WQ_MEM_RECLAIM (1U << 3)
struct workqueue_struct {
    const char *name;
};
struct work_struct {
    void (*func)(struct work_struct *work);
};
struct delayed_work {
    struct work_struct work;
};
static inline struct delayed_work *to_delayed_work(struct work_struct *w)
{
    return container_of(w, struct delayed_work, work);
}
#define INIT_DELAYED_WORK(dw, fn) do { (dw)->work.func = (fn); } while (0)
static inline unsigned long msecs_to_jiffies(unsigned int m) { return (unsigned long)m; }
struct workqueue_struct *alloc_ordered_workqueue(const char *name, unsigned int flags);
void destroy_workqueue(struct workqueue_struct *wq);
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay);
#endif
"""

MOCK_FS_H = r"""
#ifndef MOCK_LINUX_FS_H
#define MOCK_LINUX_FS_H
#include <linux/types.h>
struct module;
struct inode {
    int dummy;
};
struct file {
    void *private_data;
};
struct file_operations {
    struct module *owner;
    int (*open)(struct inode *, struct file *);
    int (*release)(struct inode *, struct file *);
    long (*unlocked_ioctl)(struct file *, unsigned int, unsigned long);
    long (*compat_ioctl)(struct file *, unsigned int, unsigned long);
    long (*llseek)(struct file *, long, int);
};
int nonseekable_open(struct inode *inode, struct file *filp);
#endif
"""

MOCK_MISCDEVICE_H = r"""
#ifndef MOCK_LINUX_MISCDEVICE_H
#define MOCK_LINUX_MISCDEVICE_H
#include <linux/fs.h>
#define MISC_DYNAMIC_MINOR 255
struct miscdevice {
    int minor;
    const char *name;
    const struct file_operations *fops;
    unsigned short mode;
};
int misc_register(struct miscdevice *misc);
void misc_deregister(struct miscdevice *misc);
#endif
"""

MOCK_MODULE_H = r"""
#ifndef MOCK_LINUX_MODULE_H
#define MOCK_LINUX_MODULE_H
#include <linux/types.h>
struct module {
    int refcount;
};
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
void __module_get(struct module *m);
void module_put(struct module *m);
void mock_pr_info(const char *fmt, ...);
void mock_pr_warn(const char *fmt, ...);
int mock_warn_on_once(int cond);
#define pr_info(...) mock_pr_info(__VA_ARGS__)
#define pr_warn(...) mock_pr_warn(__VA_ARGS__)
#define pr_warn_ratelimited(...) mock_pr_warn(__VA_ARGS__)
#define WARN_ON_ONCE(cond) mock_warn_on_once((cond) ? 1 : 0)

int mock_invoke_module_init(void);
void mock_invoke_module_exit(void);
void mock_set_run_selftest(unsigned int v);
void mock_set_protocol_version(unsigned int v);

#define module_param(name, type, perm) \
    void mock_set_##name(unsigned int v) { (name) = (v) != 0 ? (v) : 0; }
#define MODULE_PARM_DESC(name, desc)
#define MODULE_LICENSE(x)
#define MODULE_DESCRIPTION(x)
#define MODULE_AUTHOR(x)
#define MODULE_VERSION(x)
#define MODULE_INFO(tag, info)
#define module_init(fn) \
    int mock_invoke_module_init(void) { return (fn)(); }
#define module_exit(fn) \
    void mock_invoke_module_exit(void) { (fn)(); }
#endif
"""

TEST_MAIN_C = r"""
#include <assert.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <linux/compat.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/workqueue.h>
#include "dma_adapter.h"
#include "event_work_adapter.h"
#include "gpu_owner.h"
#include "ioctl_policy.h"
#include "pci_driver.h"
#include "rmapi_node.h"
#include "sriov_reveal.h"
#include "uvm_node.h"

/* External Rust / C symbols called by diagnostic.c */
u32 nv_rs_protocol_version(void);
u64 nv_rs_gpu_capabilities(void);
int nv_rs_event_selftest(void);
size_t nv_rs_device_size(void);
size_t nv_rs_file_size(void);
size_t nv_rs_state_align(void);
int nv_rs_device_init(void *state);
void nv_rs_modeset_dma_drain(void);
int nv_rs_file_open(void *device, void *file);
int nv_rs_file_close(void *device, void *file);
int nv_rs_nested_copy_error(u32 command, u8 *bytes, size_t length, bool output);
int nv_rs_rm_preflight(void *device, void *file, u32 command, u8 *bytes, size_t length);
int nv_rs_nested_plan(u32 command, const u8 *bytes, size_t length, u64 *pointer, size_t *size);
int nv_rs_rm_ioctl(void *device, void *file, u32 command, u8 *bytes, size_t length, u8 *nested, size_t nested_length);
int nv_rs_ioctl(void *device, void *file, u32 command, u8 *bytes, size_t length);
int nv_rs_software_manager_init(void);
int nv_rs_software_manager_shutdown(void);

struct module mock_this_module = { .refcount = 1 };

/* Sequence log for init/exit/unwind ordering checks */
static const char *seq_log[64];
static int seq_len = 0;
static void record(const char *ev)
{
    assert(seq_len < 64);
    seq_log[seq_len++] = ev;
}

/* Mock state & fault injectors */
static u64 mock_caps = 0;
static size_t mock_align = 8;
static size_t mock_dev_size = 64;
static size_t mock_file_size = 32;
static int mock_selftest_rc = 0;
static int mock_selftest_calls = 0;
static int mock_dev_init_rc = 0;
static int mock_wq_fail = 0;
static int mock_event_wq_rc = 0;
static int mock_sw_mgr_init_rc = 0;
static int mock_sw_mgr_shutdown_fails = 0;
static int mock_rmapi_init_rc = 0;
static int mock_uvm_init_rc = 0;
static int mock_sriov_init_rc = 0;
static int mock_pci_reg_rc = 0;
static int mock_misc_reg_rc = 0;
static int mock_init_commit_calls = 0;
static unsigned int mock_dma_retained = 0;
static int mock_msleep_calls = 0;
static int mock_pr_warn_calls = 0;
static int mock_pr_info_calls = 0;

static int mock_alloc_calls = 0;
static int mock_alloc_fail_at = 0;
static int mock_live_allocs = 0;
static int mock_next_mutex_id = 2;
static int mock_held_locks[8];
static int mock_held_depth = 0;
static int mock_lock_intr_fail_at = 0;
static int mock_lock_intr_calls = 0;

static int mock_file_open_rc = 0;
static int mock_file_close_rc = 0;
static int mock_copy_from_fail_at = 0;
static int mock_copy_from_calls = 0;
static int mock_copy_to_fail_at = 0;
static int mock_copy_to_calls = 0;

static int mock_preflight_rc = 0;
static int mock_nested_plan_rc = 0;
static u64 mock_nested_ptr = 0;
static size_t mock_nested_size = 0;
static int mock_rm_ioctl_rc = 0;
static int mock_ioctl_rc = 0;
static int mock_nested_err_calls = 0;
static bool mock_nested_err_last_output = false;
static u32 mock_last_ioctl_cmd = 0;
void *mock_compat_buffer;
static size_t mock_last_nested_len = 0;

static struct workqueue_struct mock_cleanup_wq = { .name = "cleanup" };
static struct miscdevice *mock_registered_misc = NULL;
static struct delayed_work *mock_queued_dw = NULL;

static void reset_all(void)
{
    seq_len = 0;
    mock_caps = 0;
    mock_align = 8;
    mock_dev_size = 64;
    mock_file_size = 32;
    mock_selftest_rc = 0;
    mock_selftest_calls = 0;
    mock_dev_init_rc = 0;
    mock_wq_fail = 0;
    mock_event_wq_rc = 0;
    mock_sw_mgr_init_rc = 0;
    mock_sw_mgr_shutdown_fails = 0;
    mock_rmapi_init_rc = 0;
    mock_uvm_init_rc = 0;
    mock_sriov_init_rc = 0;
    mock_pci_reg_rc = 0;
    mock_misc_reg_rc = 0;
    mock_init_commit_calls = 0;
    mock_dma_retained = 0;
    mock_msleep_calls = 0;
    mock_pr_warn_calls = 0;
    mock_pr_info_calls = 0;
    mock_alloc_calls = 0;
    mock_alloc_fail_at = 0;
    mock_lock_intr_fail_at = 0;
    mock_lock_intr_calls = 0;
    mock_file_open_rc = 0;
    mock_file_close_rc = 0;
    mock_copy_from_fail_at = 0;
    mock_copy_from_calls = 0;
    mock_copy_to_fail_at = 0;
    mock_copy_to_calls = 0;
    mock_preflight_rc = 0;
    mock_nested_plan_rc = 0;
    mock_nested_ptr = 0;
    mock_nested_size = 0;
    mock_rm_ioctl_rc = 0;
    mock_ioctl_rc = 0;
    mock_nested_err_calls = 0;
    mock_nested_err_last_output = false;
    mock_last_ioctl_cmd = 0;
    mock_last_nested_len = 0;
    mock_registered_misc = NULL;
    mock_queued_dw = NULL;
    mock_this_module.refcount = 1;
}

void __module_get(struct module *m) { m->refcount++; }
void module_put(struct module *m) { assert(m->refcount > 0); m->refcount--; }
void mock_pr_info(const char *fmt, ...) { va_list ap; va_start(ap, fmt); va_end(ap); mock_pr_info_calls++; }
void mock_pr_warn(const char *fmt, ...) { va_list ap; va_start(ap, fmt); va_end(ap); mock_pr_warn_calls++; }
int mock_warn_on_once(int cond) { return cond; }
void msleep(unsigned int msecs) { assert(msecs == 20U); mock_msleep_calls++; }

void mock_mutex_init(struct mutex *m)
{
    m->id = mock_next_mutex_id++;
    m->held = 0;
}

static void check_and_push_lock(struct mutex *m)
{
    assert(m->held == 0);
    /* Lock order invariant: per-file context->lock (id >= 2) MUST precede nv_rs_device_lock (id == 1). */
    if (mock_held_depth > 0 && m->id >= 2)
        assert(mock_held_locks[mock_held_depth - 1] != 1);
    m->held = 1;
    assert(mock_held_depth < 8);
    mock_held_locks[mock_held_depth++] = m->id;
}

void mock_mutex_lock(struct mutex *m) { check_and_push_lock(m); }

int mock_mutex_lock_interruptible(struct mutex *m)
{
    mock_lock_intr_calls++;
    if (mock_lock_intr_fail_at > 0 && mock_lock_intr_calls == mock_lock_intr_fail_at)
        return -ERESTARTSYS;
    check_and_push_lock(m);
    return 0;
}

void mock_mutex_unlock(struct mutex *m)
{
    assert(m->held == 1 && mock_held_depth > 0);
    assert(mock_held_locks[mock_held_depth - 1] == m->id);
    mock_held_depth--;
    m->held = 0;
}

void *mock_kmalloc(size_t size, unsigned int flags, int zero)
{
    assert(flags == GFP_KERNEL);
    mock_alloc_calls++;
    if (mock_alloc_fail_at > 0 && mock_alloc_calls == mock_alloc_fail_at)
        return NULL;
    void *p = zero ? calloc(1, size ? size : 1) : malloc(size ? size : 1);
    assert(p != NULL);
    if (!zero && size)
        memset(p, 0xCC, size);
    mock_live_allocs++;
    return p;
}

void mock_kfree(const void *ptr)
{
    if (!ptr)
        return;
    assert(mock_live_allocs > 0);
    mock_live_allocs--;
    free((void *)ptr);
}

unsigned long copy_from_user(void *to, const void *from, unsigned long n)
{
    mock_copy_from_calls++;
    if (mock_copy_from_fail_at > 0 && mock_copy_from_calls == mock_copy_from_fail_at)
        return n ? n : 1;
    if (n)
        memcpy(to, from, n);
    return 0;
}

unsigned long copy_to_user(void *to, const void *from, unsigned long n)
{
    mock_copy_to_calls++;
    if (mock_copy_to_fail_at > 0 && mock_copy_to_calls == mock_copy_to_fail_at)
        return n ? n : 1;
    if (n)
        memcpy(to, from, n);
    return 0;
}

struct workqueue_struct *alloc_ordered_workqueue(const char *name, unsigned int flags)
{
    assert(strcmp(name, "nvidia_rs_file_cleanup") == 0);
    assert(flags == WQ_MEM_RECLAIM);
    if (mock_wq_fail)
        return NULL;
    record("cleanup_wq_init");
    return &mock_cleanup_wq;
}

void destroy_workqueue(struct workqueue_struct *wq)
{
    assert(wq == &mock_cleanup_wq);
    record("cleanup_wq_destroy");
    assert(mock_queued_dw == NULL);
    assert(mock_this_module.refcount == 1);
}

bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay)
{
    assert(wq == &mock_cleanup_wq && delay == 100UL);
    mock_queued_dw = dw;
    return true;
}

int nonseekable_open(struct inode *inode, struct file *filp) { (void)inode; (void)filp; return 0; }

int misc_register(struct miscdevice *misc)
{
    if (mock_misc_reg_rc)
        return mock_misc_reg_rc;
    record("misc_register");
    mock_registered_misc = misc;
    return 0;
}

void misc_deregister(struct miscdevice *misc)
{
    assert(misc == mock_registered_misc);
    record("misc_deregister");
    mock_registered_misc = NULL;
}

u32 nv_rs_protocol_version(void) { return 7U; }
u64 nv_rs_gpu_capabilities(void) { return mock_caps; }
int nv_rs_event_selftest(void) { mock_selftest_calls++; return mock_selftest_rc; }
size_t nv_rs_device_size(void) { return mock_dev_size; }
size_t nv_rs_file_size(void) { return mock_file_size; }
size_t nv_rs_state_align(void) { return mock_align; }
int nv_rs_device_init(void *state) { assert(state != NULL); record("device_init"); return mock_dev_init_rc; }
int nv_rs_event_workqueue_init(void) { if (mock_event_wq_rc) return mock_event_wq_rc; record("event_wq_init"); return 0; }
void nv_rs_event_workqueue_destroy(void) { record("event_wq_destroy"); }
int nv_rs_software_manager_init(void) { if (mock_sw_mgr_init_rc) return mock_sw_mgr_init_rc; record("sw_mgr_init"); return 0; }
int nv_rs_software_manager_shutdown(void)
{
    record("sw_mgr_shutdown");
    if (mock_sw_mgr_shutdown_fails > 0) {
        mock_sw_mgr_shutdown_fails--;
        return -EBUSY;
    }
    return 0;
}
int nv_rs_rmapi_node_init(void) { if (mock_rmapi_init_rc) return mock_rmapi_init_rc; record("rmapi_init"); return 0; }
void nv_rs_rmapi_node_exit(void) { record("rmapi_exit"); }
int nv_rs_uvm_node_init(void) { if (mock_uvm_init_rc) return mock_uvm_init_rc; record("uvm_init"); return 0; }
void nv_rs_uvm_node_exit(void) { record("uvm_exit"); }
int nv_rs_sriov_reveal_init(void) { if (mock_sriov_init_rc) return mock_sriov_init_rc; record("sriov_init"); return 0; }
void nv_rs_sriov_reveal_exit(void) { record("sriov_exit"); }
int nv_rs_pci_driver_register(void) { if (mock_pci_reg_rc) return mock_pci_reg_rc; record("pci_reg"); return 0; }
void nv_rs_pci_driver_unregister(void) { record("pci_unreg"); }
void nv_rs_gpu_module_init_commit(void) { mock_init_commit_calls++; record("init_commit"); }
bool nv_rs_runtime_engines(void) { return true; }
void nv_rs_modeset_dma_drain(void) { record("modeset_dma_drain"); }
unsigned int nv_rs_dma_retained_count(void) { record("dma_retained_count"); return mock_dma_retained; }

int nv_rs_file_open(void *device, void *file)
{
    assert(device != NULL && file != NULL);
    assert(mock_held_depth == 1 && mock_held_locks[0] == 1);
    return mock_file_open_rc;
}

int nv_rs_file_close(void *device, void *file)
{
    assert(device != NULL && file != NULL);
    assert(mock_held_depth == 2 && mock_held_locks[1] == 1);
    return mock_file_close_rc;
}

int nv_rs_nested_copy_error(u32 command, u8 *bytes, size_t length, bool output)
{
    (void)command;
    if (length > 0)
        bytes[0] = output ? 0xE2 : 0xE1;
    mock_nested_err_calls++;
    mock_nested_err_last_output = output;
    return 0;
}

int nv_rs_rm_preflight(void *device, void *file, u32 command, u8 *bytes, size_t length)
{
    (void)device; (void)file; (void)command;
    if (mock_preflight_rc == 1 && length > 0)
        bytes[0] = 0xAA;
    return mock_preflight_rc;
}

int nv_rs_nested_plan(u32 command, const u8 *bytes, size_t length, u64 *pointer, size_t *size)
{
    (void)command; (void)bytes; (void)length;
    *pointer = mock_nested_ptr;
    *size = mock_nested_size;
    return mock_nested_plan_rc;
}

int nv_rs_rm_ioctl(void *device, void *file, u32 command, u8 *bytes, size_t length, u8 *nested, size_t nested_length)
{
    (void)device; (void)file;
    assert(mock_held_depth == 2 && mock_held_locks[1] == 1);
    mock_last_ioctl_cmd = command;
    mock_last_nested_len = nested_length;
    if (nested && nested_length > 0)
        nested[0] ^= 0xFF;
    if (length > 0)
        bytes[0] ^= 0x55;
    return mock_rm_ioctl_rc;
}

int nv_rs_ioctl(void *device, void *file, u32 command, u8 *bytes, size_t length)
{
    (void)device; (void)file;
    assert(mock_held_depth == 2 && mock_held_locks[1] == 1);
    mock_last_ioctl_cmd = command;
    if (length > 0)
        bytes[0] = 0x77;
    return mock_ioctl_rc;
}

static void assert_seq(const char *const *expected, int n)
{
    assert(seq_len == n);
    for (int i = 0; i < n; i++)
        assert(strcmp(seq_log[i], expected[i]) == 0);
}

static int invoke_failed_init(void)
{
    int status = mock_invoke_module_init();
    assert(mock_init_commit_calls == 0);
    return status;
}

static void test_init_validation_and_unwind(void)
{
    /* Invalid capabilities / align / sizes fail before selftest or alloc. */
    reset_all(); mock_caps = 1;
    assert(invoke_failed_init() == -EINVAL && mock_selftest_calls == 0 && mock_live_allocs == 0);
    reset_all(); mock_align = ARCH_KMALLOC_MINALIGN + 8;
    assert(invoke_failed_init() == -EINVAL && mock_live_allocs == 0);
    reset_all(); mock_dev_size = 1048577;
    assert(invoke_failed_init() == -EINVAL && mock_live_allocs == 0);
    reset_all(); mock_file_size = 65537;
    assert(invoke_failed_init() == -EINVAL && mock_live_allocs == 0);

    /* Selftest failure stops init; run_selftest=false skips it. */
    reset_all(); mock_selftest_rc = -EIO;
    assert(invoke_failed_init() == -EIO && mock_selftest_calls == 1 && mock_live_allocs == 0);

    /* kzalloc OOM */
    reset_all(); mock_alloc_fail_at = 1;
    assert(invoke_failed_init() == -ENOMEM && mock_live_allocs == 0);

    /* nv_rs_device_init failure */
    reset_all(); mock_dev_init_rc = -EIO;
    assert(invoke_failed_init() == -EIO && mock_live_allocs == 0);

    /* cleanup workqueue alloc failure */
    reset_all(); mock_wq_fail = 1;
    assert(invoke_failed_init() == -ENOMEM && mock_live_allocs == 0);

    /* event workqueue init failure unwinds cleanup_wq */
    reset_all(); mock_event_wq_rc = -ENOMEM;
    assert(invoke_failed_init() == -ENOMEM && mock_live_allocs == 0);
    {
        const char *exp[] = { "device_init", "cleanup_wq_init", "cleanup_wq_destroy" };
        assert_seq(exp, 3);
    }

    /* software_manager_init failure attempts partial shutdown, warns on non-zero unwind error */
    reset_all(); mock_sw_mgr_init_rc = -EIO; mock_sw_mgr_shutdown_fails = 1;
    assert(invoke_failed_init() == -EIO && mock_pr_warn_calls == 1 && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init",
            "sw_mgr_shutdown", "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, 6);
    }

    /* rmapi_node_init failure drains software manager (retrying on -EBUSY with msleep(20)) */
    reset_all(); mock_rmapi_init_rc = -EIO; mock_sw_mgr_shutdown_fails = 2;
    assert(invoke_failed_init() == -EIO && mock_msleep_calls == 2 && mock_pr_warn_calls == 2 && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init", "sw_mgr_init",
            "sw_mgr_shutdown", "sw_mgr_shutdown", "sw_mgr_shutdown",
            "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, sizeof(exp) / sizeof(*exp));
    }

    /* uvm / sriov / pci / misc_register failures unwind in exact reverse order and never commit. */
    reset_all(); mock_uvm_init_rc = -EIO;
    assert(invoke_failed_init() == -EIO && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init", "sw_mgr_init",
            "rmapi_init", "rmapi_exit",
            "sw_mgr_shutdown", "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, 9);
    }

    reset_all(); mock_sriov_init_rc = -EIO;
    assert(invoke_failed_init() == -EIO && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init", "sw_mgr_init",
            "rmapi_init", "uvm_init", "uvm_exit", "rmapi_exit",
            "sw_mgr_shutdown", "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, 11);
    }

    reset_all(); mock_pci_reg_rc = -EIO;
    assert(invoke_failed_init() == -EIO && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init", "sw_mgr_init",
            "rmapi_init", "uvm_init", "sriov_init", "sriov_exit", "uvm_exit", "rmapi_exit",
            "sw_mgr_shutdown", "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, 13);
    }

    reset_all(); mock_misc_reg_rc = -EBUSY;
    assert(invoke_failed_init() == -EBUSY && mock_live_allocs == 0);
    {
        const char *exp[] = {
            "device_init", "cleanup_wq_init", "event_wq_init", "sw_mgr_init",
            "rmapi_init", "uvm_init", "sriov_init", "pci_reg",
            "pci_unreg", "sriov_exit", "uvm_exit", "rmapi_exit",
            "sw_mgr_shutdown", "event_wq_destroy", "cleanup_wq_destroy"
        };
        assert_seq(exp, 15);
    }
}

static void test_init_exit_and_fops_contract(void)
{
    reset_all();
    mock_set_run_selftest(false);
    mock_dma_retained = 2;
    assert(mock_invoke_module_init() == 0);
    assert(mock_selftest_calls == 0);
    assert(mock_init_commit_calls == 1);
    assert(mock_registered_misc != NULL);
    assert(strcmp(mock_registered_misc->name, "nvidia-rsctl") == 0);
    assert(mock_registered_misc->mode == 0600);
    assert(mock_registered_misc->fops->llseek == NULL);
    assert(mock_registered_misc->fops->compat_ioctl != NULL);

    seq_len = 0;
    mock_invoke_module_exit();
    assert(mock_live_allocs == 0);
    assert(mock_pr_warn_calls == 1); /* retained DMA tokens warning */
    {
        const char *exp[] = {
            "misc_deregister", "pci_unreg", "sriov_exit", "uvm_exit", "rmapi_exit",
            "event_wq_destroy", "cleanup_wq_destroy", "sw_mgr_shutdown",
            "modeset_dma_drain", "dma_retained_count"
        };
        assert_seq(exp, 10);
    }
    mock_set_run_selftest(true);
}

static void test_open_release_and_ioctls(void)
{
    reset_all();
    assert(mock_invoke_module_init() == 0);
    const struct file_operations *fops = mock_registered_misc->fops;
    struct inode ino = { 0 };
    struct file filp = { .private_data = NULL };

    /* Open OOM paths and nv_rs_file_open error clean up without leaking. */
    mock_alloc_calls = 0; mock_alloc_fail_at = 1;
    assert(fops->open(&ino, &filp) == -ENOMEM && filp.private_data == NULL && mock_live_allocs == 1);
    mock_alloc_calls = 0; mock_alloc_fail_at = 2;
    assert(fops->open(&ino, &filp) == -ENOMEM && filp.private_data == NULL && mock_live_allocs == 1);
    mock_alloc_fail_at = 0;
    mock_file_open_rc = -EIO;
    assert(fops->open(&ino, &filp) == -EIO && filp.private_data == NULL && mock_live_allocs == 1);
    mock_file_open_rc = 0;

    /* ioctl on uninitialized private_data -> -EBADFD; release on NULL -> 0. */
    assert(fops->unlocked_ioctl(&filp, 0, 0) == -EBADFD);
    assert(fops->release(&ino, &filp) == 0);

    /* Normal open */
    assert(fops->open(&ino, &filp) == 0 && filp.private_data != NULL && mock_live_allocs == 3);

    /* Bad ioctl type -> -ENOTTY */
    assert(fops->unlocked_ioctl(&filp, _IOWR('Z', 0x10, u32), 0) == -ENOTTY);

    /* Non-RM ioctl copies back reply even on -EINVAL; copy_to_user fault takes precedence. */
    u8 outer[16];
    memset(outer, 0x11, sizeof(outer));
    unsigned int non_rm_cmd = (unsigned int)_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x10, sizeof(outer));
    mock_ioctl_rc = -EINVAL;
    assert(fops->unlocked_ioctl(&filp, non_rm_cmd, (unsigned long)(uintptr_t)outer) == -EINVAL);
    assert(mock_last_ioctl_cmd == 0x10U && outer[0] == 0x77);
    mock_copy_to_calls = 0; mock_copy_to_fail_at = 1;
    assert(fops->unlocked_ioctl(&filp, non_rm_cmd, (unsigned long)(uintptr_t)outer) == -EFAULT);
    mock_copy_to_fail_at = 0; mock_ioctl_rc = 0;

    /* RM ioctl (0x2a): preflight short-circuit (1) skips nested/rm_ioctl and copies output. */
    unsigned int rm_cmd = (unsigned int)_IOC(_IOC_READ | _IOC_WRITE, 'F', 0x2a, sizeof(outer));
    mock_preflight_rc = 1;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == 0);
    assert(outer[0] == 0xAA);
    mock_preflight_rc = -EINVAL;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == -EINVAL);
    mock_preflight_rc = 0;

    /* RM ioctl: nested_plan -EOVERFLOW triggers nested_copy_error(..., false) and copies outer. */
    mock_nested_plan_rc = -EOVERFLOW;
    mock_nested_err_calls = 0;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == 0);
    assert(mock_nested_err_calls == 1 && !mock_nested_err_last_output && outer[0] == 0xE1);
    mock_nested_plan_rc = 0;

    /* RM ioctl: nested_size > 1 MiB rejected with -ENOMEM. */
    mock_nested_size = 1024 * 1024 + 1;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == -ENOMEM);

    /* RM ioctl: nested copy_from_user fault records error and does NOT copy uninitialized nested back. */
    u8 nested[8] = { 0x42, 0x43, 0, 0, 0, 0, 0, 0 };
    mock_nested_ptr = (u64)(uintptr_t)nested;
    mock_nested_size = sizeof(nested);
    mock_copy_from_calls = 0; mock_copy_from_fail_at = 2; /* 1=outer, 2=nested */
    mock_copy_to_calls = 0; mock_nested_err_calls = 0;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == 0);
    assert(mock_nested_err_calls == 1 && !mock_nested_err_last_output);
    assert(mock_copy_to_calls == 1); /* only outer copied back, never uninitialized nested */
    assert(nested[0] == 0x42);
    mock_copy_from_fail_at = 0;

    /* RM ioctl: normal nested roundtrip copies mutated nested and outer back. */
    outer[0] = 0x10;
    mock_copy_to_calls = 0;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == 0);
    assert(mock_last_ioctl_cmd == 0x2aU && mock_last_nested_len == sizeof(nested));
    assert(nested[0] == (u8)(0x42 ^ 0xFF) && outer[0] == (u8)(0x10 ^ 0x55));
    assert(mock_copy_to_calls == 2);

    /* RM ioctl: nested copy_to_user fault triggers nested_copy_error(..., true). */
    mock_copy_to_calls = 0; mock_copy_to_fail_at = 1; mock_nested_err_calls = 0;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == 0);
    assert(mock_nested_err_calls == 1 && mock_nested_err_last_output && outer[0] == 0xE2);
    mock_copy_to_fail_at = 0;

    /* RM ioctl: interruptible lock failure on nv_rs_device_lock unlocks context->lock cleanly. */
    mock_lock_intr_calls = 0; mock_lock_intr_fail_at = 2;
    assert(fops->unlocked_ioctl(&filp, rm_cmd, (unsigned long)(uintptr_t)outer) == -ERESTARTSYS);
    assert(mock_held_depth == 0);
    mock_lock_intr_fail_at = 0;

    /* XFER envelope (NV_RS_XFER_CMD): copy_from_user fault -> -EFAULT; valid unwrap -> dispatches inner cmd. */
    struct nv_rs_xfer xfer = {
        .command = 0x10U,
        .size = sizeof(outer),
        .pointer = (u64)(uintptr_t)outer,
    };
    unsigned int xfer_cmd = (unsigned int)_IOC(_IOC_READ | _IOC_WRITE, 'F', NV_RS_XFER_CMD, sizeof(xfer));
    mock_copy_from_calls = 0; mock_copy_from_fail_at = 1;
    assert(fops->unlocked_ioctl(&filp, xfer_cmd, (unsigned long)(uintptr_t)&xfer) == -EFAULT);
    mock_copy_from_fail_at = 0;
    outer[0] = 0x22;
    assert(fops->unlocked_ioctl(&filp, xfer_cmd, (unsigned long)(uintptr_t)&xfer) == 0);
    assert(mock_last_ioctl_cmd == 0x10U && outer[0] == 0x77);

    /* compat_ioctl delegates to unlocked_ioctl via compat_ptr. */
    assert(fops->compat_ioctl(&filp, _IOWR('Z', 0x10, u32), 0) == -ENOTTY);
    mock_compat_buffer = outer;
    mock_last_ioctl_cmd = 0;
    mock_copy_to_calls = 0;
    outer[0] = 0x22;
    assert(fops->compat_ioctl(&filp, non_rm_cmd, MOCK_COMPAT_ADDRESS) == 0);
    assert(mock_last_ioctl_cmd == 0x10U && outer[0] == 0x77 && mock_copy_to_calls == 1);
    mock_compat_buffer = NULL;

    /* Release closes context and frees both context and context->state. */
    assert(fops->release(&ino, &filp) == 0);
    assert(filp.private_data == NULL && mock_live_allocs == 1 && mock_held_depth == 0);

    /* Failed close retains context + pins module until cleanup queue worker retries and succeeds. */
    assert(fops->open(&ino, &filp) == 0 && mock_live_allocs == 3);
    mock_file_close_rc = -EBUSY;
    assert(fops->release(&ino, &filp) == -EBUSY);
    assert(filp.private_data == NULL && mock_this_module.refcount == 2 && mock_live_allocs == 3);
    mock_file_close_rc = 0;
    assert(mock_queued_dw != NULL);
    struct delayed_work *dw = mock_queued_dw;
    mock_queued_dw = NULL;
    dw->work.func(&dw->work);
    assert(mock_this_module.refcount == 1 && mock_live_allocs == 1 && mock_held_depth == 0);
    mock_invoke_module_exit();
    assert(mock_this_module.refcount == 1 && mock_live_allocs == 0 && mock_held_depth == 0);
}

int main(void)
{
    test_init_validation_and_unwind();
    test_init_exit_and_fops_contract();
    test_open_release_and_ioctls();
    puts("diagnostic module host tests: ok");
    return 0;
}
"""


@unittest.skipUnless(platform.system() == "Linux", "requires Linux ioctl encoding")
@unittest.skipUnless(shutil.which("cc"), "requires C compiler")
class DiagnosticModuleHostTests(unittest.TestCase):
    def test_diagnostic_module_behavior(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inc = root / "include/linux"
            inc.mkdir(parents=True)
            for name, content in (
                ("types.h", MOCK_TYPES_H),
                ("init.h", MOCK_INIT_H),
                ("version.h", MOCK_VERSION_H),
                ("delay.h", MOCK_DELAY_H),
                ("mutex.h", MOCK_MUTEX_H),
                ("slab.h", MOCK_SLAB_H),
                ("uaccess.h", MOCK_UACCESS_H),
                ("compat.h", MOCK_COMPAT_H),
                ("workqueue.h", MOCK_WORKQUEUE_H),
                ("fs.h", MOCK_FS_H),
                ("miscdevice.h", MOCK_MISCDEVICE_H),
                ("module.h", MOCK_MODULE_H),
            ):
                (inc / name).write_text(content, encoding="utf-8")

            main_c = root / "test_main.c"
            main_c.write_text(TEST_MAIN_C, encoding="utf-8")
            exe = root / "diagnostic_module_test"

            compile_res = subprocess.run(
                [
                    "cc",
                    "-std=c11",
                    "-O2",
                    "-UNDEBUG",
                    "-DCONFIG_COMPAT=1",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wmissing-prototypes",
                    "-Wstrict-prototypes",
                    "-I",
                    str(root / "include"),
                    "-I",
                    str(KERNEL_NVIDIA),
                    str(KERNEL_NVIDIA / "diagnostic.c"),
                    str(main_c),
                    "-o",
                    str(exe),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(
                compile_res.returncode,
                0,
                f"compile failed:\n{compile_res.stderr}",
            )

            run_res = subprocess.run(
                [str(exe)],
                capture_output=True,
                text=True,
                check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )
            self.assertEqual(
                run_res.returncode,
                0,
                f"test binary failed:\nstdout:\n{run_res.stdout}\nstderr:\n{run_res.stderr}",
            )
            self.assertIn("diagnostic module host tests: ok", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
