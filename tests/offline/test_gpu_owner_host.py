"""Host C unit tests for kernel-open/nvidia/gpu_owner.c.

Compiles the real, unmodified kernel-open/nvidia/gpu_owner.c against the real
kernel-open/nvidia/*.h and kernel-open/common/nv_rs_trace_emit.h headers with
a POSIX-threaded mock Linux kernel layer, then exercises:

- GSP clock override sysfs parameter validation (gpc_clk_max_mhz bounds,
  signed/unsigned BDF map parsing, trailing commas, i32/u32 overflow),
  snapshot capture, exponential retry backoff (250..4000 ms, capped at 5),
  and clean shutdown via nv_rs_gsp_clk_override_exit()
- Laptop TGP override safety gate (allow_laptop_tgp_override -EPERM gating,
  sysfs get masking, max-mW clamp), power-transition failclosed_epoch &
  first-error budget reset, retry cap at 5000 ms, and exit cancellation
- Voltage clamping (nv_rs_v100_p0_volt_uv), PCIe upstream link-gen helpers,
  PCI BDF/GPU-ID/DSN queries, and nv_rs_boot_input_sha256 validation
- GPU owner create/remove lifecycle, diagnostic /dev/nvidia-rs-<bdf> misc
  open/release (including PM hold, open_removing, AER/suspend gating,
  runtime_started reuse), registry retirement failure retention, and
  delayed DMA lease retirement worker (retry_worker)
- Multi-threaded runtime kthread lifecycle (start, nv_rs_is_runtime_kthread,
  nv_rs_runtime_park_wait readiness & PM unpin, GR reset round-trip /
  unstarted -ETIMEDOUT cancel / in-flight -EINPROGRESS drain, HSHUB update
  round-trip & stop refusal, bounded stop timeout + reclaim on next start)
- hwmon startup staging, readiness publication, and retirement on failed
  startup, suspend revocation, stop, and AER
"""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
GPU_OWNER_C = ROOT / "kernel-open" / "nvidia" / "gpu_owner.c"
NVIDIA_INC = ROOT / "kernel-open" / "nvidia"
COMMON_INC = ROOT / "kernel-open" / "common"

sys.path.insert(0, str(ROOT / "tests" / "vm"))
from cc_helper import cc_cmd, run_probe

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
/* Use the host UAPI when available. Equal-width stdint types can conflict
 * with the long long aliases pulled in by the scheduler headers. */
#if __has_include_next(<linux/types.h>)
#include_next <linux/types.h>
#elif __has_include(<asm/types.h>)
#include <asm/types.h>
#else
typedef uint32_t __u32;
typedef uint64_t __u64;
typedef int32_t __s32;
typedef int64_t __s64;
#endif
_Static_assert(sizeof(__u32) == 4 && sizeof(__s32) == 4 && sizeof(__u64) == 8,
               "linux/types.h must preserve the scheduler ABI");
typedef uint64_t dma_addr_t;
typedef uint64_t phys_addr_t;
typedef uint64_t resource_size_t;
typedef unsigned int gfp_t;
typedef unsigned short umode_t;

#define GFP_KERNEL 0u
#define ARCH_KMALLOC_MINALIGN 64u
#define U32_MAX ((u32)0xffffffffu)
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define IS_REACHABLE(x) (x)
#define CONFIG_CRYPTO_HASH 1
#define PAGE_SIZE 4096UL

#define READ_ONCE(x) __atomic_load_n(&(x), __ATOMIC_RELAXED)
#define WRITE_ONCE(x, val) __atomic_store_n(&(x), (val), __ATOMIC_RELAXED)
#define barrier() __asm__ __volatile__("" ::: "memory")
#define smp_wmb() __atomic_thread_fence(__ATOMIC_RELEASE)
#define smp_rmb() __atomic_thread_fence(__ATOMIC_ACQUIRE)
#define smp_mb__after_atomic() __atomic_thread_fence(__ATOMIC_SEQ_CST)
#define smp_load_acquire(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define smp_store_release(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define might_sleep() do { } while (0)

#ifndef container_of
#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))
#endif

static inline void *ERR_PTR(long error) { return (void *)(intptr_t)error; }
static inline long PTR_ERR(const void *ptr) { return (long)(intptr_t)ptr; }
static inline bool IS_ERR(const void *ptr) {
    return (uintptr_t)ptr >= (uintptr_t)-4095L;
}

#define pr_info(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_info_once(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_warn(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_warn_ratelimited(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define pr_err(fmt, ...) do { if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_info(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_warn(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)
#define dev_err(dev, fmt, ...) do { (void)(dev); if (0) printf(fmt, ##__VA_ARGS__); } while (0)

int scnprintf(char *buf, size_t size, const char *fmt, ...);
int kstrtouint(const char *s, unsigned int base, unsigned int *res);
#endif
"""

MOCK_ATOMIC_H = """\
#ifndef _MOCK_LINUX_ATOMIC_H
#define _MOCK_LINUX_ATOMIC_H
#include <linux/types.h>
typedef struct { int counter; } atomic_t;
typedef struct { long long counter; } atomic64_t;
#define ATOMIC_INIT(i) { (i) }
#define ATOMIC64_INIT(i) { (i) }
static inline int atomic_read(const atomic_t *v) {
    return __atomic_load_n(&v->counter, __ATOMIC_RELAXED);
}
static inline int atomic_read_acquire(const atomic_t *v) {
    return __atomic_load_n(&v->counter, __ATOMIC_ACQUIRE);
}
static inline void atomic_set(atomic_t *v, int i) {
    __atomic_store_n(&v->counter, i, __ATOMIC_RELAXED);
}
static inline void atomic_set_release(atomic_t *v, int i) {
    __atomic_store_n(&v->counter, i, __ATOMIC_RELEASE);
}
static inline void atomic_inc(atomic_t *v) {
    __atomic_add_fetch(&v->counter, 1, __ATOMIC_SEQ_CST);
}
static inline void atomic_dec(atomic_t *v) {
    __atomic_sub_fetch(&v->counter, 1, __ATOMIC_SEQ_CST);
}
static inline bool atomic_dec_and_test(atomic_t *v) {
    return __atomic_sub_fetch(&v->counter, 1, __ATOMIC_SEQ_CST) == 0;
}
static inline int atomic_xchg(atomic_t *v, int new_val) {
    return __atomic_exchange_n(&v->counter, new_val, __ATOMIC_SEQ_CST);
}
static inline int atomic_cmpxchg(atomic_t *v, int old_val, int new_val) {
    int expected = old_val;
    __atomic_compare_exchange_n(&v->counter, &expected, new_val, false,
                                __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    return expected;
}
static inline long long atomic64_inc_return(atomic64_t *v) {
    return __atomic_add_fetch(&v->counter, 1, __ATOMIC_SEQ_CST);
}
#endif
"""

MOCK_MUTEX_H = """\
#ifndef _MOCK_LINUX_MUTEX_H
#define _MOCK_LINUX_MUTEX_H
#include <pthread.h>
#include <stdbool.h>
struct mutex {
    pthread_mutex_t m;
};
#define DEFINE_MUTEX(name) struct mutex name = { .m = PTHREAD_MUTEX_INITIALIZER }
static inline void mutex_init(struct mutex *lock) {
    pthread_mutex_init(&lock->m, NULL);
}
static inline void mutex_lock(struct mutex *lock) { pthread_mutex_lock(&lock->m); }
static inline bool mutex_trylock(struct mutex *lock) {
    return pthread_mutex_trylock(&lock->m) == 0;
}
static inline void mutex_unlock(struct mutex *lock) { pthread_mutex_unlock(&lock->m); }
#endif
"""

MOCK_SPINLOCK_H = """\
#ifndef _MOCK_LINUX_SPINLOCK_H
#define _MOCK_LINUX_SPINLOCK_H
#include <pthread.h>
typedef struct {
    pthread_mutex_t m;
} spinlock_t;
#define DEFINE_SPINLOCK(name) spinlock_t name = { .m = PTHREAD_MUTEX_INITIALIZER }
static inline void spin_lock_init(spinlock_t *l) { pthread_mutex_init(&l->m, NULL); }
static inline void spin_lock(spinlock_t *l) { pthread_mutex_lock(&l->m); }
static inline void spin_unlock(spinlock_t *l) { pthread_mutex_unlock(&l->m); }
#define spin_lock_irqsave(l, flags) do { (flags) = 0; pthread_mutex_lock(&(l)->m); } while (0)
#define spin_unlock_irqrestore(l, flags) do { (void)(flags); pthread_mutex_unlock(&(l)->m); } while (0)
#endif
"""

MOCK_WAIT_H = """\
#ifndef _MOCK_LINUX_WAIT_H
#define _MOCK_LINUX_WAIT_H
#include <pthread.h>
#include <time.h>
#include <linux/types.h>

typedef struct {
    pthread_mutex_t m;
    pthread_cond_t c;
    bool init;
} wait_queue_head_t;

#define DECLARE_WAIT_QUEUE_HEAD(name) \
    wait_queue_head_t name = { .m = PTHREAD_MUTEX_INITIALIZER, .c = PTHREAD_COND_INITIALIZER, .init = true }

static inline void init_waitqueue_head(wait_queue_head_t *wq) {
    if (!wq->init) {
        pthread_mutex_init(&wq->m, NULL);
        pthread_cond_init(&wq->c, NULL);
        wq->init = true;
    }
}
static inline void wake_up(wait_queue_head_t *wq) {
    pthread_mutex_lock(&wq->m);
    pthread_cond_broadcast(&wq->c);
    pthread_mutex_unlock(&wq->m);
}
static inline void wake_up_all(wait_queue_head_t *wq) { wake_up(wq); }

unsigned long mock_effective_timeout_ms(unsigned long jiffies_timeout);
unsigned long mock_idle_hrtimeout_ms(unsigned long ns, int state);
void mock_abs_deadline(struct timespec *ts, unsigned long ms);

#define wait_event(wq, cond) do { \
    pthread_mutex_lock(&(wq).m); \
    while (!(cond)) \
        pthread_cond_wait(&(wq).c, &(wq).m); \
    pthread_mutex_unlock(&(wq).m); \
} while (0)

#define wait_event_timeout(wq, cond, timeout) ({ \
    long __ret = 1L; \
    struct timespec __ts; \
    unsigned long __ms = mock_effective_timeout_ms((timeout)); \
    mock_abs_deadline(&__ts, __ms); \
    pthread_mutex_lock(&(wq).m); \
    while (!(cond)) { \
        if (pthread_cond_timedwait(&(wq).c, &(wq).m, &__ts) != 0) { \
            __ret = (cond) ? 1L : 0L; \
            break; \
        } \
    } \
    pthread_mutex_unlock(&(wq).m); \
    __ret; \
})

#define wait_event_idle_timeout(wq, cond, timeout) wait_event_timeout((wq), (cond), (timeout))
#define NSEC_PER_MSEC 1000000UL
#define TASK_IDLE 0x402
#define ns_to_ktime(ns) (ns)
#define __wait_event_hrtimeout(wq, cond, timeout, state) \
    wait_event_timeout((wq), (cond), mock_idle_hrtimeout_ms((timeout), (state)))
#endif
"""

MOCK_COMPLETION_H = """\
#ifndef _MOCK_LINUX_COMPLETION_H
#define _MOCK_LINUX_COMPLETION_H
#include <pthread.h>
#include <stdbool.h>
#include <time.h>

struct completion {
    pthread_mutex_t m;
    pthread_cond_t c;
    unsigned int done;
    bool inited;
};

void init_completion(struct completion *x);
void reinit_completion(struct completion *x);
void complete(struct completion *x);
void complete_all(struct completion *x);
void wait_for_completion(struct completion *x);
unsigned long wait_for_completion_timeout(struct completion *x, unsigned long timeout);
bool try_wait_for_completion(struct completion *x);
bool completion_done(struct completion *x);
#endif
"""

MOCK_KTHREAD_H = """\
#ifndef _MOCK_LINUX_KTHREAD_H
#define _MOCK_LINUX_KTHREAD_H
#include <pthread.h>
#include <stdbool.h>

struct task_struct {
    pthread_t tid;
    int (*fn)(void *data);
    void *data;
    int ret;
    int refcount;
    bool started;
    bool joined;
    bool should_stop;
    bool wake_pending;
    pthread_mutex_t m;
    pthread_cond_t c;
};

struct task_struct *mock_get_current(void);
#define current (mock_get_current())

/* Scheduler states and helpers that the kernel's kthread.h exposes. */
#define TASK_RUNNING 0
#define TASK_INTERRUPTIBLE 1
#define set_current_state(state) do { (void)(state); } while (0)
#define __set_current_state(state) do { (void)(state); } while (0)
void schedule(void);
bool kthread_should_stop(void);

struct task_struct *kthread_create(int (*threadfn)(void *data), void *data, const char *namefmt, ...);
int wake_up_process(struct task_struct *p);
int kthread_stop(struct task_struct *k);
void get_task_struct(struct task_struct *t);
void put_task_struct(struct task_struct *t);
#endif
"""

MOCK_WORKQUEUE_H = """\
#ifndef _MOCK_LINUX_WORKQUEUE_H
#define _MOCK_LINUX_WORKQUEUE_H
#include <linux/types.h>
#define WQ_MEM_RECLAIM (1u << 3)
struct work_struct;
typedef void (*work_func_t)(struct work_struct *work);
struct work_struct { work_func_t func; };
struct delayed_work { struct work_struct work; bool pending; unsigned long delay; };
struct workqueue_struct { int id; };
extern struct workqueue_struct *system_wq;
extern struct workqueue_struct *system_unbound_wq;

#define DECLARE_DELAYED_WORK(n, f) \
    struct delayed_work n = { .work = { .func = (f) }, .pending = false, .delay = 0 }
static inline struct delayed_work *to_delayed_work(struct work_struct *w) {
    return container_of(w, struct delayed_work, work);
}
static inline void INIT_DELAYED_WORK(struct delayed_work *dw, work_func_t fn) {
    dw->work.func = fn;
    dw->pending = false;
    dw->delay = 0;
}
struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags);
void destroy_workqueue(struct workqueue_struct *wq);
static inline void INIT_WORK(struct work_struct *w, work_func_t fn) { w->func = fn; }
bool queue_work(struct workqueue_struct *wq, struct work_struct *work);
bool flush_work(struct work_struct *work);
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay);
bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay);
bool cancel_delayed_work_sync(struct delayed_work *dw);
bool cancel_delayed_work(struct delayed_work *dw);
void flush_workqueue(struct workqueue_struct *wq);
bool delayed_work_pending(struct delayed_work *dw);
#endif
"""

MOCK_JIFFIES_H = """\
#ifndef _MOCK_LINUX_JIFFIES_H
#define _MOCK_LINUX_JIFFIES_H
unsigned long mock_jiffies(void);
#define jiffies (mock_jiffies())
static inline unsigned long msecs_to_jiffies(const unsigned int m) { return m; }
#define time_before(a, b) ((long)((a) - (b)) < 0)
#define time_after_eq(a, b) ((long)((a) - (b)) >= 0)
#endif
"""

MOCK_DELAY_H = """\
#ifndef _MOCK_LINUX_DELAY_H
#define _MOCK_LINUX_DELAY_H
void msleep(unsigned int msecs);
#endif
"""

MOCK_SLAB_H = """\
#ifndef _MOCK_LINUX_SLAB_H
#define _MOCK_LINUX_SLAB_H
#include <stdarg.h>
#include <stdlib.h>
#include <linux/types.h>
static inline void *kmalloc(size_t size, gfp_t flags) { (void)flags; return malloc(size ? size : 1); }
static inline void *kzalloc(size_t size, gfp_t flags) { (void)flags; return calloc(1, size ? size : 1); }
static inline void kfree(const void *p) { free((void *)p); }
char *kasprintf(gfp_t gfp, const char *fmt, ...);
#endif
"""

MOCK_MODULE_H = """\
#ifndef _MOCK_LINUX_MODULE_H
#define _MOCK_LINUX_MODULE_H
#include <linux/types.h>
struct module { int refcount; };
extern struct module mock_this_module;
#define THIS_MODULE (&mock_this_module)
bool try_module_get(struct module *m);
void module_put(struct module *m);
void kernel_param_lock(struct module *m);
void kernel_param_unlock(struct module *m);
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
struct kparam_string {
    unsigned int maxlen;
    char *string;
};
struct kernel_param {
    const char *name;
    const struct kernel_param_ops *ops;
    union {
        void *arg;
        const struct kparam_string *str;
    };
};

int param_set_int(const char *val, const struct kernel_param *kp);
int param_get_int(char *buffer, const struct kernel_param *kp);
int param_set_uint(const char *val, const struct kernel_param *kp);
int param_get_uint(char *buffer, const struct kernel_param *kp);
int param_set_copystring(const char *val, const struct kernel_param *kp);
int param_get_string(char *buffer, const struct kernel_param *kp);

#define module_param(name, type, perm) \
    void *mock_param_##name(void); \
    void *mock_param_##name(void) { return &(name); }
#define module_param_named(name, value, type, perm) \
    static const void *const __mock_named_##name __attribute__((unused)) = &(value)
#define module_param_string(name, string, len, perm) \
    void *mock_param_##name(void); \
    void *mock_param_##name(void) { return (string); }
#define module_param_cb(name, ops, arg, perm) \
    const struct kernel_param_ops *mock_cb_ops_##name(void); \
    const struct kernel_param_ops *mock_cb_ops_##name(void) { return (ops); } \
    void *mock_cb_arg_##name(void); \
    void *mock_cb_arg_##name(void) { return (arg); }
#define MODULE_PARM_DESC(name, desc) \
    static const char __mock_desc_##name[] __attribute__((unused)) = (desc)
#endif
"""

MOCK_SYSFS_H = """\
#ifndef _MOCK_LINUX_SYSFS_H
#define _MOCK_LINUX_SYSFS_H
#include <stdarg.h>
int sysfs_emit(char *buf, const char *fmt, ...);
#endif
"""

MOCK_LIST_H = """\
#ifndef _MOCK_LINUX_LIST_H
#define _MOCK_LINUX_LIST_H
struct list_head { struct list_head *next, *prev; };
#endif
"""

MOCK_PCI_H = """\
#ifndef _MOCK_LINUX_PCI_H
#define _MOCK_LINUX_PCI_H
#include <linux/types.h>
#include <linux/list.h>

#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1fu)
#define PCI_FUNC(devfn) ((devfn) & 0x07u)
#define PCI_EXP_LNKCAP 0x0c
#define PCI_EXP_LNKCAP_SLS 0x0000000fu
#define PCI_EXP_LNKCTL2 0x30
#define PCI_EXP_LNKCTL2_TLS 0x000fu
#define PCI_CFG_SPACE_SIZE 256
#define PCI_CFG_SPACE_EXP_SIZE 4096
#define PCI_EXT_CAP_ID(header) ((header) & 0x0000ffffu)
#define PCI_EXT_CAP_NEXT(header) (((header) >> 20) & 0xffcu)
#define PCI_EXT_CAP_ID_DSN 0x03

struct device {
    const char *init_name;
};
struct pci_bus {
    int domain;
    unsigned char number;
};
struct pci_dev {
    struct device dev;
    struct pci_bus *bus;
    struct pci_bus *subordinate;
    struct pci_dev *upstream_bridge;
    unsigned int devfn;
    u8 hdr_type;
    bool is_virtfn;
    bool is_pcie;
    int cfg_size;
    u16 vendor;
    u16 device;
    u16 subsystem_vendor;
    u16 subsystem_device;
    u32 lnkcap;
    u16 lnkctl2;
    unsigned int lnkctl2_writes;
    u64 dsn;
    int dsn_cfg_fail_where;
    int dsn_cfg_fail_rc;
    u32 dsn_cfg_fail_val;
    int dsn_cfg_hdr_after_fail;
    int dsn_cfg_hdr_reads;
};

#define PCI_HEADER_TYPE_BRIDGE 1
#define to_pci_dev(d) container_of((d), struct pci_dev, dev)
static inline const char *dev_name(const struct device *dev) { return dev->init_name; }
static inline const char *pci_name(const struct pci_dev *pdev) { return dev_name(&pdev->dev); }
static inline int pci_domain_nr(struct pci_bus *bus) { return bus ? bus->domain : 0; }
static inline struct pci_dev *pci_upstream_bridge(struct pci_dev *dev) { return dev->upstream_bridge; }
static inline bool pci_is_pcie(const struct pci_dev *dev) { return dev->is_pcie; }
static inline u64 pci_get_dsn(struct pci_dev *dev) { return dev->dsn; }
struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from);
void pci_dev_put(struct pci_dev *dev);
int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val);
int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val);
int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val);
int pcie_capability_write_word(struct pci_dev *dev, int pos, u16 val);
#endif
"""

MOCK_FS_H = """\
#ifndef _MOCK_LINUX_FS_H
#define _MOCK_LINUX_FS_H
#include <linux/types.h>
struct module;
struct inode { int unused; };
struct file { void *private_data; };
struct file_operations {
    struct module *owner;
    int (*open)(struct inode *, struct file *);
    int (*release)(struct inode *, struct file *);
    loff_t (*llseek)(struct file *, loff_t, int);
};
#endif
"""

MOCK_MISCDEVICE_H = """\
#ifndef _MOCK_LINUX_MISCDEVICE_H
#define _MOCK_LINUX_MISCDEVICE_H
#include <linux/fs.h>
#define MISC_DYNAMIC_MINOR 255
struct device;
struct miscdevice {
    int minor;
    const char *name;
    const struct file_operations *fops;
    struct device *parent;
    umode_t mode;
};
int misc_register(struct miscdevice *misc);
void misc_deregister(struct miscdevice *misc);
#endif
"""

MOCK_FIRMWARE_H = """\
#ifndef _MOCK_LINUX_FIRMWARE_H
#define _MOCK_LINUX_FIRMWARE_H
#include <linux/types.h>
struct device;
struct firmware {
    size_t size;
    const u8 *data;
};
int request_firmware(const struct firmware **fw, const char *name, struct device *device);
void release_firmware(const struct firmware *fw);
#endif
"""

MOCK_CRYPTO_HASH_H = """\
#ifndef _MOCK_CRYPTO_HASH_H
#define _MOCK_CRYPTO_HASH_H
#include <linux/types.h>
struct crypto_shash { int id; };
struct shash_desc { struct crypto_shash *tfm; };
struct crypto_shash *crypto_alloc_shash(const char *alg_name, u32 type, u32 mask);
unsigned int crypto_shash_descsize(struct crypto_shash *tfm);
int crypto_shash_digest(struct shash_desc *desc, const u8 *data, unsigned int len, u8 *out);
void crypto_free_shash(struct crypto_shash *tfm);
#endif
"""

MOCK_INTERRUPT_H = """\
#ifndef _MOCK_LINUX_INTERRUPT_H
#define _MOCK_LINUX_INTERRUPT_H
#include <stdbool.h>
bool mock_in_interrupt(void);
bool mock_irqs_disabled(void);
bool mock_in_atomic(void);
#define in_interrupt() mock_in_interrupt()
#define irqs_disabled() mock_irqs_disabled()
#define in_atomic() mock_in_atomic()
#endif
"""

MOCK_EMPTY_H = """\
#ifndef _MOCK_EMPTY_H
#define _MOCK_EMPTY_H
#endif
"""

HARNESS_C = r"""
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <linux/atomic.h>
#include <linux/completion.h>
#include <linux/delay.h>
#include <linux/firmware.h>
#include <linux/fs.h>
#include <linux/interrupt.h>
#include <linux/jiffies.h>
#include <linux/kthread.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/sysfs.h>
#include <linux/types.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <crypto/hash.h>

#include "clock_store_adapter.h"
#include "pci_adapter.h"
#include "gpu_owner.h"
#include "hwmon_adapter.h"
#include "rmapi_node.h"

/* Parameter accessors emitted by our mock module_param / module_param_cb macros */
extern void *mock_param_allow_laptop_tgp_override(void);
extern void *mock_param_v100_p0_volt_uv(void);
extern void *mock_param_v100_disable_dbi(void);
extern void *mock_param_runtime_engines(void);
extern void *mock_param_firmware_provenance(void);
extern const struct kernel_param_ops *mock_cb_ops_gpc_clk_offset_mhz(void);
extern void *mock_cb_arg_gpc_clk_offset_mhz(void);
extern const struct kernel_param_ops *mock_cb_ops_gpc_clk_max_mhz(void);
extern void *mock_cb_arg_gpc_clk_max_mhz(void);
extern const struct kernel_param_ops *mock_cb_ops_gpc_clk_offset_map(void);
extern void *mock_cb_arg_gpc_clk_offset_map(void);
extern const struct kernel_param_ops *mock_cb_ops_gpc_clk_max_map(void);
extern void *mock_cb_arg_gpc_clk_max_map(void);
extern const struct kernel_param_ops *mock_cb_ops_laptop_tgp_target_mw(void);
extern void *mock_cb_arg_laptop_tgp_target_mw(void);

struct nv_rs_pci {
    struct device *dev;
    int refcount;
    bool removed;
    bool suspended;
    bool pm_resume_caller;
    bool pm_resuming_current;
    bool suspend_revoked;
    bool aer_recovering;
    int retire_gsp_dma_calls;
    int finish_remove_calls;
    int power_refs;
    int pm_hold_count;
};

struct module mock_this_module = { .refcount = 1 };
static struct workqueue_struct g_sys_wq = { .id = 1 };
static struct workqueue_struct g_sys_unb_wq = { .id = 2 };
static struct workqueue_struct g_cleanup_wq = { .id = 3 };
struct workqueue_struct *system_wq = &g_sys_wq;
struct workqueue_struct *system_unbound_wq = &g_sys_unb_wq;

static pthread_mutex_t g_param_lock = PTHREAD_MUTEX_INITIALIZER;
static _Thread_local struct task_struct *tls_current = NULL;
static struct task_struct g_main_task;

struct task_struct *mock_get_current(void) {
    return tls_current ? tls_current : &g_main_task;
}

enum mock_hwmon_state {
    MOCK_HWMON_RETIRED,
    MOCK_HWMON_STAGED,
    MOCK_HWMON_READY,
};

/* Global mock state */
static struct {
    unsigned long timeout_cap_ms;
    bool in_atomic_flag;
    bool process_ctx;

    /* Workqueue tracking */
    struct delayed_work *last_dwork;
    unsigned long last_dwork_delay;
    int queue_dwork_calls;
    int mod_dwork_calls;
    int cancel_dwork_calls;

    /* GSP clk / laptop TGP sync mocks */
    bool gsp_clk_sync_ok;
    u32 laptop_tgp_sync_res;
    int rmapi_lock_depth;

    /* Owner / Rust bridge mocks */
    size_t gpu_state_size;
    size_t gpu_state_align;
    int prepare_owned_ret;
    int set_probe_id_ret;
    int registry_publish_ret;
    int registry_retire_ret;
    int first_open_calls;
    int first_open_ret;
    bool first_open_runs_runtime_loop;
    bool idle_poll_first_tick;
    bool idle_poll_timed_out;
    bool first_open_hang_gr_reset;
    bool first_open_ignore_stop_once;
    bool wait_gr_claimed_on_timeout;
    struct completion worker_gr_claimed;
    struct completion worker_allow_gr_done;
    struct completion worker_allow_exit;
    bool pm_is_suspended;
    bool pm_is_runtime_suspended;
    bool pm_has_resume_failed;
    int vram_read_calls;
    int vram_read_error;
    struct nv_rs_gpu_owner *vram_aer_owner;
    bool retry_dma_leases_ok;
    int retry_dma_leases_calls;
    int release_driver_calls;
    int retry_cleanup_calls;
    int hbm_restore_calls;
    int p0_restore_calls;
    int misc_reg_ret;
    struct miscdevice *registered_misc;
    int misc_reg_calls;
    int misc_dereg_calls;
    int pm_hold_acquire_ret;

    /* Saved callbacks from prepare_owned */
    void *saved_owner_ctx;
    void (*saved_destroy)(void *);
    void (*saved_retry)(void *);
    int (*saved_lock)(void *);
    void (*saved_unlock)(void *);
    struct nv_rs_pci *active_pci;
    struct nv_rs_gpu_owner *worker_state_owner;
    enum mock_hwmon_state hwmon_state;
    bool stop_before_runtime_ready;
    struct nv_rs_gpu_owner *aer_before_runtime_ready;
    enum mock_hwmon_state aer_hwmon_state;
    bool bar1_trigger_aer;
    unsigned int bar1_reads;
    struct pci_dev *pci_devs[8];
    unsigned int pci_dev_count;
    int pci_dev_refs;
} M;

static void reset_mock(void)
{
    __atomic_store_n(&M.timeout_cap_ms, 0UL, __ATOMIC_RELEASE);
    M.in_atomic_flag = false;
    M.process_ctx = true;
    M.last_dwork = NULL;
    M.last_dwork_delay = 0;
    M.queue_dwork_calls = 0;
    M.mod_dwork_calls = 0;
    M.cancel_dwork_calls = 0;
    M.gsp_clk_sync_ok = true;
    M.laptop_tgp_sync_res = 0;
    M.gpu_state_size = 256;
    M.gpu_state_align = 8;
    M.prepare_owned_ret = 0;
    M.set_probe_id_ret = 0;
    M.registry_publish_ret = 0;
    M.registry_retire_ret = 0;
    M.first_open_calls = 0;
    M.first_open_ret = 0;
    M.first_open_runs_runtime_loop = false;
    M.idle_poll_first_tick = false;
    M.idle_poll_timed_out = false;
    __atomic_store_n(&M.first_open_hang_gr_reset, false, __ATOMIC_RELEASE);
    __atomic_store_n(&M.first_open_ignore_stop_once, false, __ATOMIC_RELEASE);
    __atomic_store_n(&M.wait_gr_claimed_on_timeout, false, __ATOMIC_RELEASE);
    M.pm_is_suspended = false;
    M.pm_is_runtime_suspended = false;
    M.pm_has_resume_failed = false;
    M.vram_read_calls = 0;
    M.vram_read_error = 0;
    M.vram_aer_owner = NULL;
    M.retry_dma_leases_ok = true;
    M.retry_dma_leases_calls = 0;
    M.release_driver_calls = 0;
    M.retry_cleanup_calls = 0;
    M.hbm_restore_calls = 0;
    M.p0_restore_calls = 0;
    M.misc_reg_ret = 0;
    M.registered_misc = NULL;
    M.misc_reg_calls = 0;
    M.misc_dereg_calls = 0;
    M.pm_hold_acquire_ret = 0;
    M.worker_state_owner = NULL;
    M.active_pci = NULL;
    __atomic_store_n(&M.hwmon_state, MOCK_HWMON_RETIRED, __ATOMIC_RELEASE);
    M.stop_before_runtime_ready = false;
    M.aer_before_runtime_ready = NULL;
    M.bar1_trigger_aer = false;
    M.bar1_reads = 0;
    M.pci_dev_count = 0;
    M.pci_dev_refs = 0;
}

/* Time / completion / kthread / kernel primitive implementations */
unsigned long mock_jiffies(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (unsigned long)ts.tv_sec * 1000UL + (unsigned long)(ts.tv_nsec / 1000000L);
}

unsigned long mock_effective_timeout_ms(unsigned long jiffies_timeout) {
    unsigned long cap = __atomic_load_n(&M.timeout_cap_ms, __ATOMIC_ACQUIRE);
    if (cap > 0 && jiffies_timeout > cap)
        return cap;
    return jiffies_timeout;
}

unsigned long mock_idle_hrtimeout_ms(unsigned long ns, int state) {
    assert(ns == NSEC_PER_MSEC && state == TASK_IDLE);
    return ns / NSEC_PER_MSEC;
}

void mock_abs_deadline(struct timespec *ts, unsigned long ms) {
    clock_gettime(CLOCK_REALTIME, ts);
    ts->tv_sec += (time_t)(ms / 1000UL);
    ts->tv_nsec += (long)((ms % 1000UL) * 1000000UL);
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec += 1;
        ts->tv_nsec -= 1000000000L;
    }
}

void msleep(unsigned int msecs) { usleep((useconds_t)msecs * 1000u); }

void init_completion(struct completion *x) {
    if (!x->inited) {
        pthread_mutex_init(&x->m, NULL);
        pthread_cond_init(&x->c, NULL);
        x->inited = true;
    }
    pthread_mutex_lock(&x->m);
    x->done = 0;
    pthread_mutex_unlock(&x->m);
}
void reinit_completion(struct completion *x) { init_completion(x); }
void complete(struct completion *x) {
    pthread_mutex_lock(&x->m);
    if (x->done < UINT_MAX)
        x->done++;
    pthread_cond_signal(&x->c);
    pthread_mutex_unlock(&x->m);
}
void complete_all(struct completion *x) {
    pthread_mutex_lock(&x->m);
    x->done = UINT_MAX;
    pthread_cond_broadcast(&x->c);
    pthread_mutex_unlock(&x->m);
}
void wait_for_completion(struct completion *x) {
    pthread_mutex_lock(&x->m);
    while (x->done == 0)
        pthread_cond_wait(&x->c, &x->m);
    if (x->done != UINT_MAX)
        x->done--;
    pthread_mutex_unlock(&x->m);
}
unsigned long wait_for_completion_timeout(struct completion *x, unsigned long timeout) {
    if (__atomic_exchange_n(&M.wait_gr_claimed_on_timeout, false, __ATOMIC_ACQ_REL))
        wait_for_completion(&M.worker_gr_claimed);
    struct timespec ts;
    unsigned long ms = mock_effective_timeout_ms(timeout);
    mock_abs_deadline(&ts, ms);
    pthread_mutex_lock(&x->m);
    while (x->done == 0) {
        if (pthread_cond_timedwait(&x->c, &x->m, &ts) != 0)
            break;
    }
    unsigned long ret = 0;
    if (x->done > 0) {
        if (x->done != UINT_MAX)
            x->done--;
        ret = 1;
    }
    pthread_mutex_unlock(&x->m);
    return ret;
}
bool try_wait_for_completion(struct completion *x) {
    bool ok = false;
    pthread_mutex_lock(&x->m);
    if (x->done > 0) {
        if (x->done != UINT_MAX)
            x->done--;
        ok = true;
    }
    pthread_mutex_unlock(&x->m);
    return ok;
}
bool completion_done(struct completion *x) {
    bool d;
    pthread_mutex_lock(&x->m);
    d = x->done > 0;
    pthread_mutex_unlock(&x->m);
    return d;
}

static void *kthread_trampoline(void *arg) {
    struct task_struct *t = arg;
    tls_current = t;
    pthread_mutex_lock(&t->m);
    while (!t->started)
        pthread_cond_wait(&t->c, &t->m);
    pthread_mutex_unlock(&t->m);
    t->ret = t->fn(t->data);
    return NULL;
}

struct task_struct *kthread_create(int (*threadfn)(void *data), void *data, const char *namefmt, ...) {
    (void)namefmt;
    struct task_struct *t = calloc(1, sizeof(*t));
    if (!t)
        return ERR_PTR(-ENOMEM);
    t->fn = threadfn;
    t->data = data;
    t->refcount = 1;
    pthread_mutex_init(&t->m, NULL);
    pthread_cond_init(&t->c, NULL);
    if (pthread_create(&t->tid, NULL, kthread_trampoline, t) != 0) {
        free(t);
        return ERR_PTR(-ENOMEM);
    }
    return t;
}
int wake_up_process(struct task_struct *p) {
    pthread_mutex_lock(&p->m);
    p->started = true;
    p->wake_pending = true;
    pthread_cond_broadcast(&p->c);
    pthread_mutex_unlock(&p->m);
    return 1;
}
/* Blocks the calling kthread until wake_up_process() or kthread_stop(). */
void schedule(void) {
    struct task_struct *t = current;
    pthread_mutex_lock(&t->m);
    while (!t->wake_pending && !t->should_stop)
        pthread_cond_wait(&t->c, &t->m);
    t->wake_pending = false;
    pthread_mutex_unlock(&t->m);
}
bool kthread_should_stop(void) {
    struct task_struct *t = current;
    bool stop;
    pthread_mutex_lock(&t->m);
    stop = t->should_stop;
    pthread_mutex_unlock(&t->m);
    return stop;
}
void get_task_struct(struct task_struct *t) { __atomic_add_fetch(&t->refcount, 1, __ATOMIC_SEQ_CST); }
void put_task_struct(struct task_struct *t) {
    if (__atomic_sub_fetch(&t->refcount, 1, __ATOMIC_SEQ_CST) == 0)
        free(t);
}
int kthread_stop(struct task_struct *k) {
    int r;
    pthread_mutex_lock(&k->m);
    k->should_stop = true;
    pthread_mutex_unlock(&k->m);
    wake_up_process(k);
    if (!k->joined) {
        pthread_join(k->tid, NULL);
        k->joined = true;
    }
    r = k->ret;
    put_task_struct(k);
    return r;
}

int scnprintf(char *buf, size_t size, const char *fmt, ...) {
    if (!size)
        return 0;
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    if (n < 0)
        return 0;
    return (size_t)n >= size ? (int)(size - 1) : n;
}
int sysfs_emit(char *buf, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, 4096, fmt, ap);
    va_end(ap);
    return n < 0 ? 0 : n;
}
char *kasprintf(gfp_t gfp, const char *fmt, ...) {
    (void)gfp;
    va_list ap, ap2;
    va_start(ap, fmt);
    va_copy(ap2, ap);
    int len = vsnprintf(NULL, 0, fmt, ap);
    va_end(ap);
    if (len < 0) {
        va_end(ap2);
        return NULL;
    }
    char *s = malloc((size_t)len + 1);
    if (s)
        vsnprintf(s, (size_t)len + 1, fmt, ap2);
    va_end(ap2);
    return s;
}
int kstrtouint(const char *s, unsigned int base, unsigned int *res) {
    if (!s || !s[0])
        return -EINVAL;
    while (*s == ' ' || *s == '\t')
        s++;
    if (*s == '-' || *s == '\0')
        return -EINVAL;
    char *end = NULL;
    errno = 0;
    unsigned long v = strtoul(s, &end, (int)base);
    if (end == s || errno == ERANGE || v > UINT_MAX)
        return -EINVAL;
    while (*end == '\n' || *end == '\r' || *end == ' ')
        end++;
    if (*end != '\0')
        return -EINVAL;
    *res = (unsigned int)v;
    return 0;
}

int param_set_int(const char *val, const struct kernel_param *kp) {
    char *end = NULL;
    long v = strtol(val, &end, 0);
    if (end == val || v < INT_MIN || v > INT_MAX)
        return -EINVAL;
    *(int *)kp->arg = (int)v;
    return 0;
}
int param_get_int(char *buffer, const struct kernel_param *kp) {
    return sprintf(buffer, "%d\n", *(int *)kp->arg);
}
int param_set_uint(const char *val, const struct kernel_param *kp) {
    unsigned int v = 0;
    int rc = kstrtouint(val, 0, &v);
    if (rc == 0)
        *(unsigned int *)kp->arg = v;
    return rc;
}
int param_get_uint(char *buffer, const struct kernel_param *kp) {
    return sprintf(buffer, "%u\n", *(unsigned int *)kp->arg);
}
int param_set_copystring(const char *val, const struct kernel_param *kp) {
    const struct kparam_string *kps = kp->str;
    size_t len = strlen(val);
    if (len >= kps->maxlen)
        return -ENOSPC;
    memcpy(kps->string, val, len + 1);
    return 0;
}
int param_get_string(char *buffer, const struct kernel_param *kp) {
    const struct kparam_string *kps = kp->str;
    return sprintf(buffer, "%s\n", kps->string);
}

bool try_module_get(struct module *m) { m->refcount++; return true; }
void module_put(struct module *m) { assert(m->refcount > 0); m->refcount--; }
void kernel_param_lock(struct module *m) { (void)m; pthread_mutex_lock(&g_param_lock); }
void kernel_param_unlock(struct module *m) { (void)m; pthread_mutex_unlock(&g_param_lock); }

bool mock_in_interrupt(void) { return M.in_atomic_flag; }
bool mock_irqs_disabled(void) { return false; }
bool mock_in_atomic(void) { return M.in_atomic_flag; }

struct workqueue_struct *alloc_ordered_workqueue(const char *fmt, unsigned int flags) {
    (void)fmt; (void)flags;
    return &g_cleanup_wq;
}
void destroy_workqueue(struct workqueue_struct *wq) { (void)wq; }
static struct work_struct *mock_pending_work;
static int mock_quarantine_calls;
bool queue_work(struct workqueue_struct *wq, struct work_struct *work)
{
    assert(wq == system_unbound_wq && !mock_pending_work);
    mock_pending_work = work;
    return true;
}
bool flush_work(struct work_struct *work)
{
    if (mock_pending_work != work)
        return false;
    mock_pending_work = NULL;
    work->func(work);
    return true;
}
bool queue_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay) {
    (void)wq;
    if (dw->pending)
        return false;
    dw->pending = true;
    dw->delay = delay;
    M.last_dwork = dw;
    M.last_dwork_delay = delay;
    M.queue_dwork_calls++;
    return true;
}
bool mod_delayed_work(struct workqueue_struct *wq, struct delayed_work *dw, unsigned long delay) {
    (void)wq;
    dw->pending = true;
    dw->delay = delay;
    M.last_dwork = dw;
    M.last_dwork_delay = delay;
    M.mod_dwork_calls++;
    return true;
}
bool cancel_delayed_work_sync(struct delayed_work *dw) {
    dw->pending = false;
    M.cancel_dwork_calls++;
    return true;
}
bool cancel_delayed_work(struct delayed_work *dw) {
    bool was_pending = dw->pending;
    dw->pending = false;
    M.cancel_dwork_calls++;
    return was_pending;
}
void flush_workqueue(struct workqueue_struct *wq) {
    assert(wq != NULL);
}
bool delayed_work_pending(struct delayed_work *dw) { return dw->pending; }

struct pci_dev *pci_get_device(unsigned int vendor, unsigned int device, struct pci_dev *from) {
    unsigned int start = 0;
    if (from) {
        M.pci_dev_refs--;
        for (unsigned int i = 0; i < M.pci_dev_count; i++) {
            if (M.pci_devs[i] == from) {
                start = i + 1;
                break;
            }
        }
    }
    for (unsigned int i = start; i < M.pci_dev_count; i++) {
        struct pci_dev *cand = M.pci_devs[i];
        if (!cand)
            continue;
        if ((vendor == 0xffffu || cand->vendor == vendor) &&
            (device == 0xffffu || cand->device == device)) {
            M.pci_dev_refs++;
            return cand;
        }
    }
    return NULL;
}

void pci_dev_put(struct pci_dev *dev) {
    if (dev)
        M.pci_dev_refs--;
}

int pci_read_config_dword(const struct pci_dev *dev, int where, u32 *val) {
    if (!dev || !val || where < 0 || where > dev->cfg_size - 4)
        return -EINVAL;
    if (dev->dsn_cfg_fail_where >= PCI_CFG_SPACE_SIZE &&
        dev->dsn_cfg_fail_where == where) {
        *val = dev->dsn_cfg_fail_val;
        return dev->dsn_cfg_fail_rc;
    }
    if (where == PCI_CFG_SPACE_SIZE) {
        if (dev->dsn_cfg_hdr_after_fail &&
            ((struct pci_dev *)dev)->dsn_cfg_hdr_reads++ > 0) {
            *val = 0xffffffffu;
            return 0;
        }
        *val = dev->dsn ? (u32)PCI_EXT_CAP_ID_DSN : 0u;
        return 0;
    }
    if (where == PCI_CFG_SPACE_SIZE + 4) {
        *val = (u32)dev->dsn;
        return 0;
    }
    if (where == PCI_CFG_SPACE_SIZE + 8) {
        *val = (u32)(dev->dsn >> 32);
        return 0;
    }
    *val = 0u;
    return 0;
}
int pcie_capability_read_dword(struct pci_dev *dev, int pos, u32 *val) {
    if (pos == PCI_EXP_LNKCAP) { *val = dev->lnkcap; return 0; }
    return -EINVAL;
}
int pcie_capability_read_word(struct pci_dev *dev, int pos, u16 *val) {
    if (pos == PCI_EXP_LNKCTL2) { *val = dev->lnkctl2; return 0; }
    return -EINVAL;
}
int pcie_capability_write_word(struct pci_dev *dev, int pos, u16 val) {
    if (pos == PCI_EXP_LNKCTL2) { dev->lnkctl2 = val; dev->lnkctl2_writes++; return 0; }
    return -EINVAL;
}

int misc_register(struct miscdevice *misc) {
    M.misc_reg_calls++;
    if (M.misc_reg_ret)
        return M.misc_reg_ret;
    M.registered_misc = misc;
    return 0;
}
void misc_deregister(struct miscdevice *misc) {
    M.misc_dereg_calls++;
    if (M.registered_misc == misc)
        M.registered_misc = NULL;
}

int request_firmware(const struct firmware **fw, const char *name, struct device *device) {
    (void)fw; (void)name; (void)device;
    return -ENOENT;
}
void release_firmware(const struct firmware *fw) { (void)fw; }

static struct crypto_shash g_tfm = { .id = 1 };
struct crypto_shash *crypto_alloc_shash(const char *alg_name, u32 type, u32 mask) {
    (void)alg_name; (void)type; (void)mask;
    return &g_tfm;
}
unsigned int crypto_shash_descsize(struct crypto_shash *tfm) { (void)tfm; return 16; }
int crypto_shash_digest(struct shash_desc *desc, const u8 *data, unsigned int len, u8 *out) {
    (void)desc;
    for (unsigned int i = 0; i < 32; i++)
        out[i] = (u8)((data[i % len] ^ (u8)i) + 1u);
    return 0;
}
void crypto_free_shash(struct crypto_shash *tfm) { (void)tfm; }

/* Driver subsystem mocks */
bool nv_rs_clock_store_process_context(void) { return M.process_ctx; }
void nv_rs_rmapi_node_lock(void) { M.rmapi_lock_depth++; }
void nv_rs_rmapi_node_unlock(void) { assert(M.rmapi_lock_depth > 0); M.rmapi_lock_depth--; }
bool nv_rs_ga10x_sync_clock_overrides(void) { return M.gsp_clk_sync_ok; }
u32 nv_rs_ga10x_sync_laptop_tgp_overrides(void) { return M.laptop_tgp_sync_res; }

struct device *nv_rs_pci_device(struct nv_rs_pci *pci) { return pci ? pci->dev : NULL; }
static enum mock_hwmon_state mock_hwmon_state(void) {
    return __atomic_load_n(&M.hwmon_state, __ATOMIC_ACQUIRE);
}
static void set_mock_hwmon_state(struct device *dev, enum mock_hwmon_state state) {
    if (M.active_pci && dev == M.active_pci->dev)
        __atomic_store_n(&M.hwmon_state, state, __ATOMIC_RELEASE);
}
void nv_rs_hwmon_worker_session_open(struct device *dev) {
    set_mock_hwmon_state(dev, MOCK_HWMON_STAGED);
}
void nv_rs_hwmon_worker_stop(struct device *dev) {
    set_mock_hwmon_state(dev, MOCK_HWMON_RETIRED);
}
void nv_rs_hwmon_worker_ready(struct device *dev) {
    enum mock_hwmon_state staged = MOCK_HWMON_STAGED;

    if (M.active_pci && dev == M.active_pci->dev)
        __atomic_compare_exchange_n(&M.hwmon_state, &staged, MOCK_HWMON_READY,
                                    false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
}
bool nv_rs_pci_get(struct nv_rs_pci *pci) {
    if (!pci) return false;
    __atomic_add_fetch(&pci->refcount, 1, __ATOMIC_SEQ_CST);
    return true;
}
void nv_rs_pci_put(struct nv_rs_pci *pci) {
    assert(pci && pci->refcount > 0);
    __atomic_sub_fetch(&pci->refcount, 1, __ATOMIC_SEQ_CST);
}
void nv_rs_pci_mark_removed(struct nv_rs_pci *pci) { pci->removed = true; }
bool nv_rs_pci_is_removed(struct nv_rs_pci *pci) { return pci ? pci->removed : true; }
int nv_rs_gpu_retry_legacy_pcie_restore(void *storage) { (void)storage; return 0; }
bool nv_rs_pci_is_suspended(struct nv_rs_pci *pci) { return pci->suspended; }
bool nv_rs_pci_is_pm_resume_caller(struct nv_rs_pci *pci) { return pci->pm_resume_caller; }
bool nv_rs_pci_is_pm_resuming_current(struct nv_rs_pci *pci) { return pci->pm_resuming_current; }
void nv_rs_pci_pm_resume_set_rt_task(struct nv_rs_pci *pci, struct task_struct *task) { (void)pci; (void)task; }
int nv_rs_pci_power_get(struct nv_rs_pci *pci) {
    __atomic_add_fetch(&pci->power_refs, 1, __ATOMIC_SEQ_CST);
    return 0;
}
void nv_rs_pci_power_put(struct nv_rs_pci *pci) {
    __atomic_sub_fetch(&pci->power_refs, 1, __ATOMIC_SEQ_CST);
}
void nv_rs_pci_power_get_noresume(struct nv_rs_pci *pci) {
    __atomic_add_fetch(&pci->power_refs, 1, __ATOMIC_SEQ_CST);
}
void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *pci) {
    __atomic_sub_fetch(&pci->power_refs, 1, __ATOMIC_SEQ_CST);
}
int nv_rs_pci_pm_hold_acquire(struct nv_rs_pci *pci, struct nv_rs_pci_pm_hold *hold) {
    if (M.pm_hold_acquire_ret)
        return M.pm_hold_acquire_ret;
    hold->pci = pci;
    hold->active = true;
    __atomic_add_fetch(&pci->pm_hold_count, 1, __ATOMIC_SEQ_CST);
    return 0;
}
void nv_rs_pci_pm_hold_release(struct nv_rs_pci_pm_hold *hold) {
    if (hold->active && hold->pci) {
        __atomic_sub_fetch(&hold->pci->pm_hold_count, 1, __ATOMIC_SEQ_CST);
        hold->active = false;
    }
}
int nv_rs_pci_call_while_operational(struct nv_rs_pci *pci, void (*fn)(void *), void *ctx) {
    if (fn && M.aer_before_runtime_ready && mock_hwmon_state() == M.aer_hwmon_state) {
        nv_rs_gpu_owner_set_aer_recovering(M.aer_before_runtime_ready, true);
        assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
        M.aer_before_runtime_ready = NULL;
    }
    if (pci->suspend_revoked || pci->aer_recovering)
        return -EIO;
    if (fn)
        fn(ctx);
    return 0;
}
void nv_rs_pci_set_aer_recovering(struct nv_rs_pci *pci, bool recovering) {
    if (pci)
        __atomic_store_n(&pci->aer_recovering, recovering, __ATOMIC_RELEASE);
}
bool nv_rs_pci_is_aer_recovering(struct nv_rs_pci *pci) {
    return pci ? __atomic_load_n(&pci->aer_recovering, __ATOMIC_ACQUIRE) : false;
}
void nv_rs_pci_retire_gsp_dma(struct nv_rs_pci *pci) {
    if (pci)
        pci->retire_gsp_dma_calls++;
}
void nv_rs_pci_finish_remove(struct nv_rs_pci *pci) {
    if (pci)
        pci->finish_remove_calls++;
}

bool nv_rs_gpu_pm_is_suspended(const void *storage) { (void)storage; return M.pm_is_suspended; }
bool nv_rs_gpu_pm_is_runtime_suspended(const void *storage) { (void)storage; return M.pm_is_runtime_suspended; }
bool nv_rs_gpu_pm_has_resume_failed(const void *storage) { (void)storage; return M.pm_has_resume_failed; }
u64 nv_rs_rmapi_bar1_sample_begin(const struct nv_rs_gpu_owner *owner)
{
    assert(owner == M.worker_state_owner);
    return 7;
}
void nv_rs_rmapi_bar1_sample_update(u64 ticket, const u64 *bytes)
{
    assert(ticket == 7);
    assert(!bytes || *bytes == 0);
}
int nv_rs_rmapi_read_bar1_static_bytes(const struct nv_rs_gpu_owner *owner, u64 *bytes)
{
    assert(owner == M.worker_state_owner && M.rmapi_lock_depth == 0);
    M.bar1_reads++;
    *bytes = 0;
    if (M.bar1_trigger_aer)
        nv_rs_gpu_owner_set_aer_recovering(M.worker_state_owner, true);
    return 0;
}
int nv_rs_rmapi_read_client_vram(u32 minor, u64 generation, struct nv_rs_client_vram_snapshot *out)
{
    assert(minor == 3 && generation == 7);
    assert(M.rmapi_lock_depth == 0);
    M.vram_read_calls++;
    if (M.vram_read_error)
        return M.vram_read_error;
    *out = (struct nv_rs_client_vram_snapshot){8, 100, 90, 70, 60};
    if (M.vram_aer_owner)
        nv_rs_gpu_owner_set_aer_recovering(M.vram_aer_owner, true);
    return 0;
}
int nv_rs_gpu_pm_verify_alive(void *storage) { (void)storage; return 0; }
u32 nv_rs_gpu_pm_quarantine_state(u32 gpu_id) { (void)gpu_id; return 0; }
void nv_rs_gpu_pm_mark_suspend_teardown_skipped(u32 gpu_id)
{
    assert(gpu_id != U32_MAX);
    mock_quarantine_calls++;
}
bool nv_rs_rmapi_pm_lost_latched(u32 gpu_id) { (void)gpu_id; return false; }
u64 nv_rs_rmapi_pm_bar1_gen(u32 gpu_id) { (void)gpu_id; return 0; }
bool nv_rs_rmapi_runtime_userd_ready_pm_gen(u32 gpu_id, u64 expected_pm_gen) { (void)gpu_id; (void)expected_pm_gen; return true; }
u64 nv_rs_rmapi_runtime_bar1_seq(u32 gpu_id) { (void)gpu_id; return 0; }
void nv_rs_rmapi_restore_runtime_bar1_seq(u32 gpu_id, u64 expected_seq) { (void)gpu_id; (void)expected_seq; }
bool nv_rs_gpu_pm_retry_dma_leases(u32 gpu_id) {
    (void)gpu_id;
    M.retry_dma_leases_calls++;
    return M.retry_dma_leases_ok;
}

size_t nv_rs_gpu_state_size(void) { return M.gpu_state_size; }
size_t nv_rs_gpu_state_align(void) { return M.gpu_state_align; }
int nv_rs_gpu_prepare_owned(struct nv_rs_pci *pci, const struct nv_rs_probe_info *info,
                            void *storage, void *owner, void (*destroy)(void *),
                            void (*retry)(void *), int (*lock)(void *), void (*unlock)(void *)) {
    (void)pci; (void)info; (void)storage;
    if (M.prepare_owned_ret)
        return M.prepare_owned_ret;
    M.saved_owner_ctx = owner;
    M.saved_destroy = destroy;
    M.saved_retry = retry;
    M.saved_lock = lock;
    M.saved_unlock = unlock;
    return 0;
}
int nv_rs_gpu_set_probe_identity(void *storage, u32 d, u32 b, u32 s, u32 f, u32 flags) {
    (void)storage; (void)d; (void)b; (void)s; (void)f; (void)flags;
    return M.set_probe_id_ret;
}
int nv_rs_gpu_registry_publish(void *storage, struct nv_rs_pci *pci, struct nv_rs_gpu_key *key) {
    (void)storage; (void)pci;
    if (M.registry_publish_ret)
        return M.registry_publish_ret;
    key->index = 1;
    key->generation = 7;
    return 0;
}
int nv_rs_gpu_registry_retire(void *storage, const struct nv_rs_gpu_key *key) {
    (void)storage; (void)key;
    return M.registry_retire_ret;
}
void nv_rs_gpu_mark_removed(void *storage) { (void)storage; }
void nv_rs_gpu_release_driver(void *storage) {
    (void)storage;
    M.release_driver_calls++;
    if (M.saved_destroy && M.saved_owner_ctx) {
        void (*fn)(void *) = M.saved_destroy;
        void *ctx = M.saved_owner_ctx;
        M.saved_destroy = NULL;
        M.saved_owner_ctx = NULL;
        fn(ctx);
    }
}
void nv_rs_gpu_retry_cleanup(void *storage) { (void)storage; M.retry_cleanup_calls++; }
int nv_rs_gpu_retry_gp100_hbm_restore(void *storage) { (void)storage; M.hbm_restore_calls++; return 0; }
int nv_rs_gpu_retry_gv100_p0_restore(void *storage) { (void)storage; M.p0_restore_calls++; return 0; }

int nv_rs_gpu_first_open(const struct nv_rs_gpu_key *key) {
    (void)key;
    __atomic_add_fetch(&M.first_open_calls, 1, __ATOMIC_SEQ_CST);
    if (M.worker_state_owner) {
        struct nv_rs_client_vram_snapshot sample;
        bool staging_blocked = M.active_pci->suspend_revoked ||
            nv_rs_gpu_owner_aer_recovering(M.worker_state_owner);

        assert(strcmp(nv_rs_gpu_owner_worker_state(M.worker_state_owner), "starting") == 0);
        assert(nv_rs_gpu_owner_read_client_vram(M.worker_state_owner, &sample) == -ENODATA);
        assert(mock_hwmon_state() == (staging_blocked ? MOCK_HWMON_RETIRED : MOCK_HWMON_STAGED));
        if (M.stop_before_runtime_ready) {
            /* The start caller owns runtime_lock while it waits for first open. */
            assert(!nv_rs_gpu_owner_runtime_stop_bounded(M.worker_state_owner, 0));
            assert(mock_hwmon_state() == MOCK_HWMON_STAGED);
        }
    }
    if (!M.first_open_runs_runtime_loop)
        return M.first_open_ret;

    /* Mirror with_open_power() (gpu.rs:948-954): worker holds its own PM reference
     * before parking (park_wait drops it while parked and reacquires on exit). */
    assert(nv_rs_pci_power_get(M.active_pci) == 0);
    nv_rs_rm_api_lock();
    assert(nv_rs_is_runtime_kthread() == true);
    u64 ticket = nv_rs_runtime_bar1_sample_begin(M.active_pci);
    assert(ticket == 7);
    nv_rs_runtime_bar1_sample_publish(ticket, 0);
    bool idle_poll = M.idle_poll_first_tick;
    nv_rs_runtime_set_short_wait(M.active_pci, true, idle_poll);
    for (;;) {
        int ev = nv_rs_runtime_park_wait(M.active_pci);
        if (ev <= 0) {
            if (__atomic_exchange_n(&M.first_open_ignore_stop_once, false, __ATOMIC_ACQ_REL)) {
                wait_for_completion(&M.worker_allow_exit);
            }
            nv_rs_runtime_bar1_sample_retire(ticket);
            nv_rs_rm_api_unlock();
            nv_rs_pci_power_put(M.active_pci);
            return ev;
        }
        if (ev == 1) {
            if (__atomic_load_n(&M.first_open_hang_gr_reset, __ATOMIC_ACQUIRE)) {
                complete(&M.worker_gr_claimed);
                wait_for_completion(&M.worker_allow_gr_done);
            }
            nv_rs_runtime_gr_reset_complete(M.active_pci, 0);
        } else if (ev == 2 && idle_poll) {
            idle_poll = false;
            nv_rs_runtime_set_short_wait(M.active_pci, true, idle_poll);
            __atomic_store_n(&M.idle_poll_timed_out, true, __ATOMIC_RELEASE);
        } else if (ev == 3) {
            u32 args[4] = {0};
            nv_rs_runtime_hshub_get_args(M.active_pci, args);
            int rc = (args[0] == 0x11 && args[1] == 0x22 && args[2] == 0x33 && args[3] == 0x44) ? 0 : -EINVAL;
            nv_rs_runtime_hshub_complete(M.active_pci, rc);
        }
    }
}

/* ---- Test suites ---- */

static void test_gsp_clk_overrides(void)
{
    struct kernel_param kp;
    struct nv_rs_gsp_clk_snapshot snap;

    reset_mock();
    nv_rs_gpu_module_init_commit();
    assert(nv_rs_gpu_module_init_committed() == true);

    /* gpc_clk_max_mhz bounds: 0 allowed, <210 and >5000 rejected, 210..5000 accepted. */
    kp.ops = mock_cb_ops_gpc_clk_max_mhz();
    kp.arg = mock_cb_arg_gpc_clk_max_mhz();
    assert(kp.ops->set("209", &kp) == -EINVAL);
    assert(kp.ops->set("5001", &kp) == -EINVAL);
    assert(kp.ops->set("abc", &kp) == -EINVAL);
    assert(kp.ops->set("210", &kp) == 0);
    assert(nv_rs_gpc_clk_max_mhz() == 210u);
    assert(nv_rs_gsp_clk_any_override_configured() == true);
    assert(M.cancel_dwork_calls == 1 && M.queue_dwork_calls == 1 && M.last_dwork_delay == 0);

    /* Signed BDF map parsing: valid & invalid edge cases. */
    kp.ops = mock_cb_ops_gpc_clk_offset_map();
    kp.str = mock_cb_arg_gpc_clk_offset_map();
    assert(kp.ops->set("0000:01:00.0=+180, 02:00.0=-100", &kp) == 0);
    assert(kp.ops->set("ff:1f.7=-2147483648,0000:ff:1f.0=2147483647", &kp) == 0);
    assert(kp.ops->set("01:00.0=2147483648", &kp) == -EINVAL);
    assert(kp.ops->set("01:00.0=-2147483649", &kp) == -EINVAL);
    assert(kp.ops->set("01:00.0=10,", &kp) == -EINVAL);
    assert(kp.ops->set("100:00.0=10", &kp) == -EINVAL);
    assert(kp.ops->set("01:00.100=10", &kp) == -EINVAL);
    assert(kp.ops->set("01:02:03:04.0=10", &kp) == -EINVAL);
    assert(kp.ops->set("01:00=10", &kp) == -EINVAL);
    assert(kp.ops->set("   ", &kp) == 0);

    /* Unsigned max MHz map parsing: 0 and 210..5000 valid; 209/5001/negative rejected. */
    kp.ops = mock_cb_ops_gpc_clk_max_map();
    kp.str = mock_cb_arg_gpc_clk_max_map();
    assert(kp.ops->set("0000:01:00.0=2550,02:00.0=0", &kp) == 0);
    assert(kp.ops->set("01:00.0=209", &kp) == -EINVAL);
    assert(kp.ops->set("01:00.0=5001", &kp) == -EINVAL);
    assert(kp.ops->set("01:00.0=-210", &kp) == -EINVAL);

    /* Snapshot captures current state. */
    kp.ops = mock_cb_ops_gpc_clk_offset_mhz();
    kp.arg = mock_cb_arg_gpc_clk_offset_mhz();
    assert(kp.ops->set("-75", &kp) == 0);
    nv_rs_gsp_clk_override_snapshot(&snap);
    assert(snap.gpc_offset_mhz == -75);
    assert(snap.gpc_max_mhz == 210u);
    assert(snap.max_map_len == strlen("0000:01:00.0=2550,02:00.0=0"));
    assert(snap._pad == 0);

    /* Exponential retry backoff: 250, 500, 1000, 2000, 4000 ms, then stops at 5 retries. */
    struct delayed_work *dw = M.last_dwork;
    assert(dw != NULL);
    M.gsp_clk_sync_ok = false;
    unsigned long expected_delays[5] = { 250, 500, 1000, 2000, 4000 };
    for (int i = 0; i < 5; i++) {
        dw->pending = false;
        int q_before = M.queue_dwork_calls;
        dw->work.func(&dw->work);
        assert(M.queue_dwork_calls == q_before + 1);
        assert(M.last_dwork_delay == expected_delays[i]);
    }
    /* 6th failure exceeds NV_RS_GSP_CLK_RETRY_MAX=5 -> no more retries queued. */
    dw->pending = false;
    int q_before = M.queue_dwork_calls;
    dw->work.func(&dw->work);
    assert(M.queue_dwork_calls == q_before);

    /* Success resets retry counter; exit prevents any further queuing. */
    M.gsp_clk_sync_ok = true;
    dw->work.func(&dw->work);
    nv_rs_gsp_clk_override_exit();
    assert(M.cancel_dwork_calls >= 1);
    q_before = M.queue_dwork_calls;
    nv_rs_gsp_clk_override_schedule_retry();
    assert(M.queue_dwork_calls == q_before);
}

static void test_laptop_tgp_overrides(void)
{
    struct kernel_param kp;
    struct nv_rs_laptop_tgp_snapshot snap, snap2;
    char buf[64];

    reset_mock();
    kp.ops = mock_cb_ops_laptop_tgp_target_mw();
    kp.arg = mock_cb_arg_laptop_tgp_target_mw();

    /* Rejected when > 1_000_000 mW or nonzero without allow_laptop_tgp_override. */
    assert(kp.ops->set("1000001", &kp) == -EINVAL);
    assert(kp.ops->set("150000", &kp) == -EPERM);
    assert(kp.ops->set("0", &kp) == 0);
    assert(kp.ops->get(buf, &kp) > 0 && strcmp(buf, "0\n") == 0);

    /* Enable safety gate and set target. */
    *(bool *)mock_param_allow_laptop_tgp_override() = true;
    assert(kp.ops->set("150000", &kp) == 0);
    assert(kp.ops->get(buf, &kp) > 0 && strcmp(buf, "150000\n") == 0);
    nv_rs_laptop_tgp_snapshot(&snap);
    assert(snap.target_mw == 150000u && snap.allow_override == 1u);

    /* Disabling safety gate masks the stored nonzero target in both getter and snapshot. */
    *(bool *)mock_param_allow_laptop_tgp_override() = false;
    assert(kp.ops->get(buf, &kp) > 0 && strcmp(buf, "0\n") == 0);
    nv_rs_laptop_tgp_snapshot(&snap);
    assert(snap.target_mw == 0u && snap.allow_override == 0u);
    *(bool *)mock_param_allow_laptop_tgp_override() = true;
    assert(kp.ops->get(buf, &kp) > 0 && strcmp(buf, "150000\n") == 0);
    nv_rs_laptop_tgp_snapshot(&snap);
    assert(snap.target_mw == 150000u && snap.allow_override == 1u);
    struct delayed_work *dw = M.last_dwork;
    assert(dw != NULL && M.last_dwork_delay == 0);

    /* Power transition: first force_rollback increments failclosed_epoch AND budget_gen;
     * second force_rollback with reset_budget=false increments failclosed_epoch only. */
    nv_rs_laptop_tgp_on_power_transition(false, true, true);
    nv_rs_laptop_tgp_snapshot(&snap2);
    assert(snap2.failclosed_epoch == snap.failclosed_epoch + 1);
    assert(snap2.budget_gen == snap.budget_gen + 1);

    dw->pending = false;
    nv_rs_laptop_tgp_on_power_transition(false, true, true);
    struct nv_rs_laptop_tgp_snapshot snap3;
    nv_rs_laptop_tgp_snapshot(&snap3);
    assert(snap3.failclosed_epoch == snap2.failclosed_epoch + 1);
    assert(snap3.budget_gen == snap2.budget_gen);

    /* Retry worker: backs off 250..4000 then caps at 5000 ms; APPLY_FRESH resets to 250 ms. */
    M.laptop_tgp_sync_res = 1u; /* SYNC_RETRY_APPLY */
    unsigned long expected[6] = { 250, 500, 1000, 2000, 4000, 5000 };
    dw->pending = false;
    nv_rs_laptop_tgp_on_power_transition(true, false, false); /* resets retry_count=0 */
    for (int i = 0; i < 6; i++) {
        dw->pending = false;
        dw->work.func(&dw->work);
        assert(M.last_dwork_delay == expected[i]);
    }
    M.laptop_tgp_sync_res = 2u; /* SYNC_RETRY_APPLY_FRESH */
    dw->pending = false;
    dw->work.func(&dw->work);
    assert(M.last_dwork_delay == 250u);

    nv_rs_laptop_tgp_exit();
    int q_before = M.queue_dwork_calls;
    nv_rs_laptop_tgp_schedule_retry(true);
    assert(M.queue_dwork_calls == q_before);
}

static void test_metadata_clamps_and_sha256(void)
{
    struct pci_bus bus = { .domain = 0x0002, .number = 0x41 };
    struct pci_dev bridge = { .is_pcie = true, .lnkcap = 0x104u, .lnkctl2 = 0x0032u };
    struct pci_dev pdev = {
        .dev = { .init_name = "0002:41:00.0" },
        .bus = &bus,
        .upstream_bridge = &bridge,
        .devfn = (3u << 3) | 1u,
        .is_pcie = true,
        .cfg_size = PCI_CFG_SPACE_EXP_SIZE,
        .dsn = 0x1122334455667788ULL,
        .dsn_cfg_fail_where = -1,
    };
    struct nv_rs_pci pci = { .dev = &pdev.dev, .refcount = 1 };

    reset_mock();
    /* Voltage clamping */
    *(unsigned int *)mock_param_v100_p0_volt_uv() = 0;
    assert(nv_rs_v100_p0_volt_uv() == 0u);
    *(unsigned int *)mock_param_v100_p0_volt_uv() = 500000u;
    assert(nv_rs_v100_p0_volt_uv() == 800000u);
    *(unsigned int *)mock_param_v100_p0_volt_uv() = 925000u;
    assert(nv_rs_v100_p0_volt_uv() == 925000u);
    *(unsigned int *)mock_param_v100_p0_volt_uv() = 2000000u;
    assert(nv_rs_v100_p0_volt_uv() == 1050000u);

    /* PCI identity and upstream link gen */
    assert(nv_rs_pci_gpu_id(&pci) == ((2u << 16) | (0x41u << 8) | 3u));
    u16 dom = 0; u8 b = 0, d = 0, f = 0;
    assert(nv_rs_pci_bdf(&pci, &dom, &b, &d, &f) && dom == 2 && b == 0x41 && d == 3 && f == 1);
    assert(nv_rs_pci_dsn(&pci) == 0x1122334455667788ULL);
    /* Fault injection: partial link-down reads on DSN lo/hi or header re-read fail closed (-EIO). */
    bridge.bus = &bus;
    bridge.is_pcie = true;
    bridge.cfg_size = PCI_CFG_SPACE_EXP_SIZE;
    bridge.dsn = 0x1122334455667788ULL;
    bridge.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE + 4;
    bridge.dsn_cfg_fail_rc = 0;
    bridge.dsn_cfg_fail_val = 0xffffffffu;
    u64 u_bdf = 0, u_dsn = 0;
    u32 u_vid = 0;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO);
    bridge.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE + 8;
    bridge.dsn_cfg_fail_val = 0xffffffffu;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO);
    bridge.dsn_cfg_fail_where = -1;
    bridge.dsn_cfg_hdr_after_fail = 1;
    bridge.dsn_cfg_hdr_reads = 0;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO);
    bridge.dsn_cfg_hdr_after_fail = 0;
    /* Inaccessible extended config space (cfg_size <= 256) cannot verify DSN absence: fail closed (-EIO). */
    bridge.cfg_size = PCI_CFG_SPACE_SIZE;
    u_bdf = 0;
    u_dsn = 0xdeadbeefULL;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO &&
           u_bdf != 0ULL && u_dsn == 0ULL);
    bridge.lnkctl2_writes = 0;
    assert(nv_rs_pci_upstream_restore_target_gen(&pci, 2, u_bdf, u_vid, 0ULL) == -EIO);
    assert(bridge.lnkctl2_writes == 0);
    /* Genuine DSN absence established by readable extended capability headers returns 0 with dsn == 0. */
    bridge.cfg_size = PCI_CFG_SPACE_EXP_SIZE;
    bridge.dsn = 0;
    u_dsn = 0xdeadbeefULL;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == 0 && u_dsn == 0ULL);
    bridge.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE;
    bridge.dsn_cfg_fail_rc = 0;
    bridge.dsn_cfg_fail_val = 0x0001u; /* non-DSN ext cap (AER) with next == 0 */
    u_dsn = 0xdeadbeefULL;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == 0 && u_dsn == 0ULL);
    bridge.dsn_cfg_fail_where = -1;
    bridge.dsn = 0x1122334455667788ULL;
    /* Corrupt/truncated next pointer past cfg_size - 4 during the walk fails closed (-EIO). */
    bridge.cfg_size = 0x200;
    bridge.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE;
    bridge.dsn_cfg_fail_rc = 0;
    bridge.dsn_cfg_fail_val = (0x200u << 20) | 0x0001u;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO);
    bridge.dsn_cfg_fail_where = -1;
    bridge.cfg_size = PCI_CFG_SPACE_SIZE + 2;
    assert(nv_rs_pci_upstream_identity(&pci, &u_bdf, &u_vid, &u_dsn) == -EIO);
    bridge.cfg_size = PCI_CFG_SPACE_EXP_SIZE;
    bridge.dsn = 0;
    pdev.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE + 4;
    pdev.dsn_cfg_fail_rc = 0;
    pdev.dsn_cfg_fail_val = 0xffffffffu;
    assert(nv_rs_pci_dsn(&pci) == 0ULL);
    pdev.dsn_cfg_fail_where = -1;
    assert(nv_rs_pci_upstream_max_gen(&pci) == 4u);
    assert(nv_rs_pci_upstream_get_target_gen(&pci) == 2u);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 0) == -EINVAL);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 5) == -EINVAL); /* > max_gen=4 */
    bridge.lnkcap = ~0u;
    bridge.lnkctl2_writes = 0;
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == -EIO);
    assert(bridge.lnkctl2_writes == 0 && bridge.lnkctl2 == 0x0032u);
    bridge.lnkcap = 0x104u;
    bridge.lnkctl2 = 0xffffu;
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == -EIO);
    assert(bridge.lnkctl2_writes == 0 && bridge.lnkctl2 == 0xffffu);
    bridge.lnkctl2 = 0x0032u;
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == 0);
    assert(bridge.lnkctl2_writes == 1 && bridge.lnkctl2 == 0x0033u); /* preserves upper bits */

    /* PCI-wide bridge identity presence scan for safe renumbering vs replacement */
    struct pci_dev br_a = {
        .bus = &bus, .devfn = (0x01u << 3) | 0u, .hdr_type = PCI_HEADER_TYPE_BRIDGE,
        .is_pcie = true, .cfg_size = PCI_CFG_SPACE_EXP_SIZE,
        .vendor = 0x8086u, .device = 0x2f08u, .dsn = 0x1111222233334444ULL,
        .dsn_cfg_fail_where = -1,
    };
    struct pci_dev br_b = {
        .bus = &bus, .devfn = (0x02u << 3) | 0u, .hdr_type = PCI_HEADER_TYPE_BRIDGE,
        .is_pcie = true, .cfg_size = PCI_CFG_SPACE_EXP_SIZE,
        .vendor = 0x8086u, .device = 0x2f08u, .dsn = 0x5555666677778888ULL,
        .dsn_cfg_fail_where = -1,
    };
    struct pci_dev br_nodsn = {
        .bus = &bus, .devfn = (0x03u << 3) | 0u, .hdr_type = PCI_HEADER_TYPE_BRIDGE,
        .is_pcie = true, .cfg_size = PCI_CFG_SPACE_SIZE,
        .vendor = 0x10deu, .device = 0x0be5u, .dsn = 0ULL,
        .dsn_cfg_fail_where = -1,
    };
    struct pci_dev ep_same_vid = {
        .bus = &bus, .devfn = (0x04u << 3) | 0u, .hdr_type = 0,
        .is_pcie = true, .cfg_size = PCI_CFG_SPACE_EXP_SIZE,
        .vendor = 0x1022u, .device = 0x1483u, .dsn = 0x9999aaaabbbbccccULL,
        .dsn_cfg_fail_where = -1,
    };
    M.pci_devs[0] = &br_a;
    M.pci_devs[1] = &br_b;
    M.pci_devs[2] = &br_nodsn;
    M.pci_devs[3] = &ep_same_vid;
    M.pci_dev_count = 4;
    M.pci_dev_refs = 0;
    assert(nv_rs_pci_bridge_identity_present(0u, 0ULL) == -EINVAL);
    assert(nv_rs_pci_bridge_identity_present(~0u, 0ULL) == -EINVAL);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0x1111222233334444ULL) == 1);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0x5555666677778888ULL) == 1);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0xdeadbeefcafebabeULL) == 0);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0ULL) == 0);
    assert(nv_rs_pci_bridge_identity_present(0x10de0be5u, 0ULL) == -EIO);
    assert(nv_rs_pci_bridge_identity_present(0x10de0be5u, 0x123456789abcdef0ULL) == -EIO);
    br_nodsn.cfg_size = PCI_CFG_SPACE_EXP_SIZE;
    assert(nv_rs_pci_bridge_identity_present(0x10de0be5u, 0x123456789abcdef0ULL) == 0);
    assert(nv_rs_pci_bridge_identity_present(0x10de0be5u, 0ULL) == 1);
    br_nodsn.cfg_size = PCI_CFG_SPACE_SIZE;
    assert(nv_rs_pci_bridge_identity_present(0x10221483u, 0x9999aaaabbbbccccULL) == 0);
    br_b.cfg_size = PCI_CFG_SPACE_SIZE;
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0xdeadbeefcafebabeULL) == -EIO);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0x1111222233334444ULL) == 1);
    br_b.cfg_size = PCI_CFG_SPACE_EXP_SIZE;
    br_b.dsn_cfg_fail_where = PCI_CFG_SPACE_SIZE + 4;
    br_b.dsn_cfg_fail_val = 0xffffffffu;
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0xdeadbeefcafebabeULL) == -EIO);
    assert(nv_rs_pci_bridge_identity_present(0x80862f08u, 0x1111222233334444ULL) == 1);
    br_b.dsn_cfg_fail_where = -1;
    assert(M.pci_dev_refs == 0);
    M.pci_dev_count = 0;

    /* Boot input SHA-256 validation & known-answer digest */
    u8 input[4] = { 0xaa, 0xbb, 0xcc, 0xdd };
    u8 abc[3] = { 'a', 'b', 'c' };
    /* FIPS 180-4 example vector: SHA-256("abc"). */
    static const u8 abc_digest[32] = {
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea,
        0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
        0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c,
        0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
    };
    u8 out[32];
    assert(nv_rs_boot_input_sha256(NULL, 4, out) == -EINVAL);
    assert(nv_rs_boot_input_sha256(input, 0, out) == -EINVAL);
    assert(nv_rs_boot_input_sha256(input, 64 * 1024 * 1024 + 1, out) == -EINVAL);
    M.process_ctx = false;
    assert(nv_rs_boot_input_sha256(input, 4, out) == -EWOULDBLOCK);
    M.process_ctx = true;
    assert(nv_rs_boot_input_sha256(abc, sizeof(abc), out) == 0);
    assert(memcmp(out, abc_digest, sizeof(out)) == 0);
}

static void test_owner_lifecycle_and_diag_open(void)
{
    struct pci_bus bus = { .domain = 0, .number = 0x10 };
    struct pci_dev pdev = {
        .dev = { .init_name = "0000:10:00.0" },
        .bus = &bus,
        .devfn = 0,
    };
    struct nv_rs_pci pci = { .dev = &pdev.dev, .refcount = 1 };
    struct nv_rs_probe_info info = { .vendor = 0x10de, .device = 0x1db4, .boot0 = 0x140000a1u };
    struct nv_rs_gpu_owner *owner = NULL;

    reset_mock();
    assert(nv_rs_gpu_owner_queue_init() == 0);

    /* Reject oversized state size or excessive alignment. */
    M.gpu_state_size = 70000;
    assert(nv_rs_gpu_owner_create(&pci, &info, &owner) == -EINVAL);
    M.gpu_state_size = 256;
    M.gpu_state_align = ARCH_KMALLOC_MINALIGN * 2;
    assert(nv_rs_gpu_owner_create(&pci, &info, &owner) == -EINVAL);
    M.gpu_state_align = 8;

    /* Registry publish failure releases partial owner without consuming caller's PCI ref. */
    M.registry_publish_ret = -ENOSPC;
    assert(nv_rs_gpu_owner_create(&pci, &info, &owner) == -ENOSPC);
    assert(pci.refcount == 1 && nv_rs_gpu_owner_pending() == 0);
    M.registry_publish_ret = 0;

    /* Normal create + register_open */
    assert(nv_rs_gpu_owner_create(&pci, &info, &owner) == 0 && owner != NULL);
    assert(nv_rs_gpu_owner_pending() == 1);
    assert(nv_rs_gpu_owner_register_open(owner) == 0);
    assert(M.registered_misc != NULL);
    assert(strcmp(M.registered_misc->name, "nvidia-rs-0000:10:00.0") == 0);
    assert(M.registered_misc->mode == 0600);
    assert(M.registered_misc->fops->llseek == NULL);

    /* An expired AER deadline leaves quarantine queued. Repeated callbacks
     * for that recovery observe its completion, and a new recovery can queue it again. */
    nv_rs_gpu_owner_set_aer_recovering(owner, true);
    mock_quarantine_calls = 0;
    assert(!nv_rs_gpu_owner_aer_quarantine_diagnostic(owner, jiffies));
    assert(!nv_rs_gpu_owner_aer_quarantine_diagnostic(owner, jiffies));
    assert(mock_pending_work && mock_quarantine_calls == 0);
    assert(flush_work(mock_pending_work));
    assert(nv_rs_gpu_owner_aer_quarantine_diagnostic(owner, jiffies));
    assert(mock_quarantine_calls == 1);
    nv_rs_gpu_owner_set_aer_recovering(owner, false);

    /* Diagnostic open/release gating */
    struct inode inode = {0};
    struct file filp = { .private_data = M.registered_misc };
    /* Suspended without resume_failed -> -EBUSY */
    M.pm_is_suspended = true;
    M.pm_has_resume_failed = false;
    assert(M.registered_misc->fops->open(&inode, &filp) == -EBUSY);
    assert(pci.pm_hold_count == 0);
    /* Suspended WITH resume_failed -> allowed so recovery can run */
    M.pm_has_resume_failed = true;
    filp.private_data = M.registered_misc;
    assert(M.registered_misc->fops->open(&inode, &filp) == 0);
    assert(M.first_open_calls == 1 && pci.pm_hold_count == 1);
    assert(M.registered_misc->fops->release(&inode, &filp) == 0);
    assert(pci.pm_hold_count == 0);
    M.pm_is_suspended = false;
    M.pm_has_resume_failed = false;

    /* AER recovering -> -EBUSY */
    nv_rs_gpu_owner_set_aer_recovering(owner, true);
    filp.private_data = M.registered_misc;
    assert(M.registered_misc->fops->open(&inode, &filp) == -EBUSY);
    nv_rs_gpu_owner_set_aer_recovering(owner, false);

    /* Lock operation rejects atomic/interrupt context with -EWOULDBLOCK */
    M.in_atomic_flag = true;
    assert(M.saved_lock(M.saved_owner_ctx) == -EWOULDBLOCK);
    M.in_atomic_flag = false;
    assert(M.saved_lock(M.saved_owner_ctx) == 0);
    M.saved_unlock(M.saved_owner_ctx);

    /* Remove retires GSP DMA, finishes PCI removal, and releases the driver immediately. */
    assert(!nv_rs_gpu_owner_aer_quarantine_diagnostic(owner, jiffies));
    nv_rs_gpu_owner_remove(owner);
    assert(mock_quarantine_calls == 2 && !mock_pending_work);
    assert(M.hbm_restore_calls == 1 && M.p0_restore_calls == 1);
    assert(pci.removed == true);
    assert(pci.retire_gsp_dma_calls == 1 && pci.finish_remove_calls == 1);
    assert(nv_rs_gpu_owner_pending() == 0);
    assert(pci.refcount == 0);
    nv_rs_gpu_owner_queue_destroy();
}

static void test_runtime_kthread_and_requests(void)
{
    struct pci_bus bus = { .domain = 0, .number = 0x20 };
    struct pci_dev pdev = {
        .dev = { .init_name = "0000:20:00.0" },
        .bus = &bus,
        .devfn = 0,
    };
    struct nv_rs_pci pci = { .dev = &pdev.dev, .refcount = 1 };
    struct nv_rs_probe_info info = { .vendor = 0x10de, .device = 0x1db4, .boot0 = 0x140000a1u };
    struct nv_rs_gpu_owner *owner = NULL;

    reset_mock();
    assert(nv_rs_gpu_owner_queue_init() == 0);
    assert(nv_rs_gpu_owner_create(&pci, &info, &owner) == 0);
    M.active_pci = &pci;
    M.worker_state_owner = owner;
    init_completion(&M.worker_gr_claimed);
    init_completion(&M.worker_allow_gr_done);
    init_completion(&M.worker_allow_exit);

    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);
    assert(!nv_rs_gpu_owner_aer_recovering(NULL));
    struct nv_rs_client_vram_snapshot sample;
    u64 bar1_bytes = 1;
    assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == -ENODATA);
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    assert(bar1_bytes == 1 && !M.bar1_reads);
    assert(nv_rs_runtime_bar1_sample_begin(&pci) == 0);
    assert(M.first_open_calls == 0 && pci.power_refs == 0);

    /* AER recovering blocks runtime_start with -EAGAIN; suspended blocks with -EIO. */
    nv_rs_gpu_owner_set_aer_recovering(owner, true);
    assert(nv_rs_gpu_owner_runtime_start(owner) == -EAGAIN);
    nv_rs_gpu_owner_set_aer_recovering(owner, false);
    pci.suspended = true;
    assert(nv_rs_gpu_owner_runtime_start(owner) == -EIO);
    pci.suspended = false;
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);

    /* Requests fail with -ENODEV before runtime worker is parked. */
    assert(nv_rs_runtime_request_gr_reset(&pci) == -ENODEV);
    assert(nv_rs_runtime_request_hshub_update(&pci, 1, 2, 3, 4) == -ENODEV);

    /* Start live runtime worker thread */
    M.first_open_runs_runtime_loop = true;
    M.idle_poll_first_tick = true;
    assert(nv_rs_gpu_owner_runtime_start(owner) == 0);
    for (int i = 0; i < 100 && !__atomic_load_n(&M.idle_poll_timed_out, __ATOMIC_ACQUIRE); i++)
        usleep(5000);
    assert(__atomic_load_n(&M.idle_poll_timed_out, __ATOMIC_ACQUIRE));
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "started") == 0);
    assert(nv_rs_gpu_owner_runtime_active(owner) == true);
    assert(mock_hwmon_state() == MOCK_HWMON_READY);
    assert(nv_rs_is_runtime_kthread() == false);
    assert(nv_rs_runtime_bar1_sample_begin(&pci) == 0);
    assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == 0 && bar1_bytes == 0);
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    assert(M.vram_read_calls == 0);
    nv_rs_gpu_owner_set_rm_minor(owner, 3);
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == 0);
    assert(sample.revision == 8 && sample.effective_total == 100 && sample.heap_total == 90 &&
           sample.heap_free == 70 && sample.largest_free == 60 && M.vram_read_calls == 1);

    bool *pm_gates[] = { &M.pm_is_suspended, &M.pm_is_runtime_suspended, &M.pm_has_resume_failed };
    for (size_t i = 0; i < ARRAY_SIZE(pm_gates); i++) {
        *pm_gates[i] = true;
        assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
        assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == -ENODATA);
        *pm_gates[i] = false;
    }
    assert(M.vram_read_calls == 1);
    M.vram_read_error = -ENODATA;
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    M.vram_read_error = 0;
    assert(M.vram_read_calls == 2 && M.first_open_calls == 1);

    assert(M.bar1_reads == 1);
    M.bar1_trigger_aer = true;
    assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == -ENODATA);
    M.bar1_trigger_aer = false;
    assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == -ENODATA);
    assert(M.bar1_reads == 2);
    nv_rs_gpu_owner_set_aer_recovering(owner, false);

    /* Normal GR reset round-trip */
    assert(nv_rs_runtime_request_gr_reset(&pci) == 0);
    assert(nv_rs_runtime_gr_reset_in_flight(&pci) == false);

    /* Normal HSHUB update round-trip verifies all 4 arguments reach worker and PM refs stay balanced */
    assert(nv_rs_runtime_request_hshub_update(&pci, 0x11, 0x22, 0x33, 0x44) == 0);
    assert(__atomic_load_n(&pci.power_refs, __ATOMIC_SEQ_CST) == 0);

    /* In-flight GR reset timeout returns -EINPROGRESS strictly after worker claims ev==1,
     * then clears in_flight once worker completes. */
    reinit_completion(&M.worker_gr_claimed);
    reinit_completion(&M.worker_allow_gr_done);
    __atomic_store_n(&M.timeout_cap_ms, 20UL, __ATOMIC_RELEASE);
    __atomic_store_n(&M.first_open_hang_gr_reset, true, __ATOMIC_RELEASE);
    __atomic_store_n(&M.wait_gr_claimed_on_timeout, true, __ATOMIC_RELEASE);
    assert(nv_rs_runtime_request_gr_reset(&pci) == -EINPROGRESS);
    assert(nv_rs_runtime_gr_reset_in_flight(&pci) == true);
    complete(&M.worker_allow_gr_done);
    for (int i = 0; i < 100 && nv_rs_runtime_gr_reset_in_flight(&pci); i++)
        usleep(5000);
    assert(nv_rs_runtime_gr_reset_in_flight(&pci) == false);
    __atomic_store_n(&M.first_open_hang_gr_reset, false, __ATOMIC_RELEASE);
    __atomic_store_n(&M.timeout_cap_ms, 0UL, __ATOMIC_RELEASE);

    /* Bounded stop timeout defers join; subsequent runtime_start returns -EBUSY
     * until worker exits, then reclaims cleanly and restarts! */
    __atomic_store_n(&M.first_open_ignore_stop_once, true, __ATOMIC_RELEASE);
    assert(nv_rs_gpu_owner_runtime_stop_bounded(owner, 25) == false);
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    assert(M.vram_read_calls == 2);
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopping") == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    assert(nv_rs_gpu_owner_read_bar1_static_bytes(owner, &bar1_bytes) == -ENODATA);
    assert(nv_rs_gpu_owner_runtime_active(owner) == true);
    assert(nv_rs_gpu_owner_runtime_start(owner) == -EBUSY);
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopping") == 0);

    /* Allow deferred worker to exit, wait briefly, then start reclaims and spawns fresh worker. */
    complete(&M.worker_allow_exit);
    int restart_rc = -EBUSY;
    for (int i = 0; i < 100; i++) {
        restart_rc = nv_rs_gpu_owner_runtime_start(owner);
        if (restart_rc == 0)
            break;
        usleep(5000);
    }
    assert(restart_rc == 0);
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "started") == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_READY);
    /* Enter AER during the snapshot read and check both readers retire. */
    M.vram_aer_owner = owner;
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    M.vram_aer_owner = NULL;
    assert(nv_rs_gpu_owner_read_client_vram(owner, &sample) == -ENODATA);
    assert(M.vram_read_calls == 3);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    nv_rs_gpu_owner_set_aer_recovering(owner, false);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    assert(nv_rs_gpu_owner_runtime_stop(owner) == 0);
    assert(nv_rs_gpu_owner_runtime_active(owner) == false);
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);

    /* PM resume may enter the start path while the GPU is still suspended.
     * Revocation before readiness must leave hwmon retired. */
    M.pm_is_suspended = true;
    pci.pm_resume_caller = true;
    pci.suspend_revoked = true;
    assert(nv_rs_gpu_owner_runtime_start(owner) == -EIO);
    assert(!nv_rs_gpu_owner_runtime_active(owner));
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);

    pci.suspend_revoked = false;
    pci.pm_resume_caller = false;
    M.pm_is_suspended = false;

    /* A failed first open retires the hidden session as the worker exits. */
    M.stop_before_runtime_ready = true;
    M.first_open_runs_runtime_loop = false;
    M.first_open_ret = -EIO;
    assert(nv_rs_gpu_owner_runtime_start(owner) == -EIO);
    assert(!nv_rs_gpu_owner_runtime_active(owner));
    assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    M.stop_before_runtime_ready = false;
    M.first_open_ret = 0;
    M.first_open_runs_runtime_loop = true;

    /* Inject AER before preparation and again between staging and readiness.
     * nv_rs_pci_call_while_operational rejects publication under AER containment
     * with -EIO, leaving the worker stopped and hwmon retired. */
    const enum mock_hwmon_state aer_states[] = { MOCK_HWMON_RETIRED, MOCK_HWMON_STAGED };
    for (size_t i = 0; i < ARRAY_SIZE(aer_states); i++) {
        M.aer_hwmon_state = aer_states[i];
        M.aer_before_runtime_ready = owner;
        assert(nv_rs_gpu_owner_runtime_start(owner) == -EIO);
        assert(M.aer_before_runtime_ready == NULL);
        assert(!nv_rs_gpu_owner_runtime_active(owner));
        assert(strcmp(nv_rs_gpu_owner_worker_state(owner), "stopped") == 0);
        assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
        nv_rs_gpu_owner_set_aer_recovering(owner, false);
        assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    }
    assert(nv_rs_gpu_owner_runtime_start(owner) == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_READY);
    assert(nv_rs_gpu_owner_runtime_stop(owner) == 0);
    assert(mock_hwmon_state() == MOCK_HWMON_RETIRED);
    assert(__atomic_load_n(&pci.power_refs, __ATOMIC_SEQ_CST) == 0);

    nv_rs_gpu_owner_remove(owner);
    assert(nv_rs_gpu_owner_pending() == 0);
    nv_rs_gpu_owner_queue_destroy();
}

static void test_v100_dbi_admission(void)
{
    struct pci_dev pdev = {
        .dev = { .init_name = "0000:61:00.0" },
        .vendor = 0x10de, .device = 0x1db1,
        .subsystem_vendor = 0x10de, .subsystem_device = 0x1212,
    };
    struct nv_rs_pci pci = { .dev = &pdev.dev };
    char **selector = mock_param_v100_disable_dbi();
    char *saved = *selector;

    assert(!nv_rs_v100_disable_dbi(&pci));
    *selector = "0000:61:00.0";
    assert(nv_rs_v100_disable_dbi(&pci));
    u16 *fields[] = { &pdev.vendor, &pdev.device, &pdev.subsystem_vendor, &pdev.subsystem_device };
    for (size_t i = 0; i < ARRAY_SIZE(fields); ++i) {
        *fields[i] ^= 1;
        assert(!nv_rs_v100_disable_dbi(&pci));
        *fields[i] ^= 1;
    }
    *selector = "0000:61:00.1";
    assert(!nv_rs_v100_disable_dbi(&pci));
    *selector = saved;
}

int main(void)
{
    test_v100_dbi_admission();
    test_gsp_clk_overrides();
    test_laptop_tgp_overrides();
    test_metadata_clamps_and_sha256();
    test_owner_lifecycle_and_diag_open();
    test_runtime_kthread_and_requests();
    printf("gpu_owner_host: PASS\n");
    return 0;
}
"""


class GpuOwnerHostTests(unittest.TestCase):
    def test_gpu_owner_host_paths(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nv-gpu-owner-host-") as tmp:
            root = pathlib.Path(tmp)
            linux_dir = root / "inc" / "linux"
            sched_dir = linux_dir / "sched"
            crypto_dir = root / "inc" / "crypto"
            sched_dir.mkdir(parents=True)
            crypto_dir.mkdir(parents=True)

            linux_headers = {
                "types.h": MOCK_TYPES_H,
                "atomic.h": MOCK_ATOMIC_H,
                "mutex.h": MOCK_MUTEX_H,
                "spinlock.h": MOCK_SPINLOCK_H,
                "wait.h": MOCK_WAIT_H,
                "completion.h": MOCK_COMPLETION_H,
                "kthread.h": MOCK_KTHREAD_H,
                "workqueue.h": MOCK_WORKQUEUE_H,
                "jiffies.h": MOCK_JIFFIES_H,
                "delay.h": MOCK_DELAY_H,
                "slab.h": MOCK_SLAB_H,
                "module.h": MOCK_MODULE_H,
                "moduleparam.h": MOCK_MODULEPARAM_H,
                "sysfs.h": MOCK_SYSFS_H,
                "list.h": MOCK_LIST_H,
                "pci.h": MOCK_PCI_H,
                "fs.h": MOCK_FS_H,
                "miscdevice.h": MOCK_MISCDEVICE_H,
                "firmware.h": MOCK_FIRMWARE_H,
                "interrupt.h": MOCK_INTERRUPT_H,
                "preempt.h": MOCK_EMPTY_H,
                "version.h": MOCK_EMPTY_H,
            }
            for name, content in linux_headers.items():
                (linux_dir / name).write_text(content, encoding="utf-8")
            (sched_dir / "task.h").write_text(MOCK_EMPTY_H, encoding="utf-8")
            (crypto_dir / "hash.h").write_text(MOCK_CRYPTO_HASH_H, encoding="utf-8")

            harness = root / "harness.c"
            harness.write_text(HARNESS_C, encoding="utf-8")
            binary = root / "gpu_owner_host_test"

            compile_res = subprocess.run(
                cc_cmd()
                + [
                    "-std=gnu11",
                    "-pthread",
                    "-UNDEBUG",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "-Wno-sign-compare",
                    "-Wno-unused-parameter",
                    f"-I{root / 'inc'}",
                    f"-I{NVIDIA_INC}",
                    f"-I{COMMON_INC}",
                    str(GPU_OWNER_C),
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
                "gpu_owner_host",
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertIn("gpu_owner_host: PASS", run_res.stdout)


if __name__ == "__main__":
    unittest.main()
