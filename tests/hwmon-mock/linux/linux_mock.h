#ifndef HWMOON_LINUX_MOCK_H
#define HWMOON_LINUX_MOCK_H

#include <assert.h>
#include <limits.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t s32;
typedef int64_t s64;
typedef unsigned short umode_t;

#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
/* Optional one-shot hook fired at smp_rmb() (after skipping mock_smp_rmb_skip
 * barriers): models preemption between unlocked slot-ownership reads. */
static void (*mock_on_smp_rmb)(void) __attribute__((unused)); /* unused without CONFIG_HWMON */
static unsigned int mock_smp_rmb_skip __attribute__((unused));
#define smp_rmb() do { \
        if (mock_on_smp_rmb) { \
            if (mock_smp_rmb_skip) { \
                mock_smp_rmb_skip--; \
            } else { \
                void (*rmb_hook_)(void) = mock_on_smp_rmb; \
                mock_on_smp_rmb = NULL; \
                rmb_hook_(); \
            } \
        } \
    } while (0)
#define smp_wmb() do { } while (0)

#ifndef CONFIG_HWMON
#define CONFIG_HWMON 1
#endif
#define IS_ENABLED(config) (config)

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#define HZ 1000
static unsigned long mock_jiffies __attribute__((unused)); /* unused without CONFIG_HWMON */
/* Optional one-shot hook fired when jiffies is read during sample preparation. */
static void (*mock_on_jiffies)(void) __attribute__((unused));
static inline unsigned long mock_read_jiffies(void)
{
    if (mock_on_jiffies) {
        void (*hook_)(void) = mock_on_jiffies;
        mock_on_jiffies = NULL;
        hook_();
    }
    return mock_jiffies;
}
#define jiffies mock_read_jiffies()
#define msecs_to_jiffies(ms) ((unsigned long)(ms) * HZ / 1000)
#define NSEC_PER_MSEC 1000000ULL
#define MSEC_PER_SEC 1000UL
/* CLOCK_MONOTONIC advances with the mock jiffies (HZ 1000: one per ms). */
#define ktime_get_ns() ((u64)mock_jiffies * NSEC_PER_MSEC)
static inline u64 div_u64(u64 dividend, u32 divisor) { return dividend / divisor; }
#define time_before(a, b) ((long)(b) - (long)(a) > 0)
#define time_after(a, b) time_before(b, a)

typedef struct { int counter; } atomic_t;
typedef struct { long long counter; } atomic64_t;
#define ATOMIC64_INIT(i) { (i) }
#define atomic_read(v) ((v)->counter)
#define atomic_set(v, i) ((v)->counter = (i))
#define atomic_or(i, v) ((v)->counter |= (i))
#define atomic_andnot(i, v) ((v)->counter &= ~(i))
#define atomic64_read(v) ((v)->counter)
#define atomic64_set(v, i) ((v)->counter = (i))
#define atomic64_inc_return(v) (++(v)->counter)

struct mutex { int locked; };
#define DEFINE_MUTEX(name) struct mutex name = { .locked = 0 }
#define mutex_init(m) do { (m)->locked = 0; } while (0)
#define mutex_lock(m) do { assert(!(m)->locked); (m)->locked = 1; } while (0)
#define mutex_unlock(m) do { assert((m)->locked); (m)->locked = 0; } while (0)

typedef struct { int locked; int initialized; } spinlock_t;
/* Static spinlock initializer matching <linux/spinlock_types.h>. The non-zero
 * initialized marker catches missing static/runtime initialization in tests. */
#define __SPIN_LOCK_UNLOCKED(name) ((spinlock_t){ .locked = 0, .initialized = 1 })
static unsigned int mock_spin_lock_inits __attribute__((unused)); /* unused without CONFIG_HWMON */
#define spin_lock_init(l) do { mock_spin_lock_inits++; (l)->locked = 0; (l)->initialized = 1; } while (0)
/* Runs just before a spin_lock_irqsave acquisition: models a caller preempted
 * between finding its slot and acquiring sample_lock. One-shot. */
static void (*mock_before_spin_lock)(void) __attribute__((unused)); /* unused without CONFIG_HWMON */
#define spin_lock_irqsave(l, f) do { \
        void (*hook_)(void) = mock_before_spin_lock; \
        mock_before_spin_lock = NULL; \
        if (hook_) hook_(); \
        assert((l)->initialized == 1); \
        assert(!(l)->locked); (l)->locked = 1; (void)(f); \
    } while (0)
#define spin_unlock_irqrestore(l, f) do { assert((l)->locked); (l)->locked = 0; (void)(f); } while (0)

#define module_param(name, type, perm) \
    static void mock_set_##name(unsigned int v) { name = v; }
struct kernel_param { void *arg; };
struct kernel_param_ops {
    int (*set)(const char *val, const struct kernel_param *kp);
    int (*get)(char *buffer, const struct kernel_param *kp);
};
static inline int kstrtouint(const char *s, unsigned int base, unsigned int *res)
{
    unsigned int v = 0;
    (void)base;
    if (!s || !*s)
        return -22;
    while (*s >= '0' && *s <= '9') {
        v = v * 10u + (unsigned int)(*s - '0');
        s++;
    }
    if (*s != '\0' && *s != '\n')
        return -22;
    *res = v;
    return 0;
}
static inline int param_get_uint(char *buffer, const struct kernel_param *kp)
{
    return snprintf(buffer, 32, "%u\n", *(unsigned int *)kp->arg);
}
#define module_param_cb(name, ops, arg, perm) \
    static inline void mock_set_##name(unsigned int v) { name = v; }
#define MODULE_PARM_DESC(name, desc)
static unsigned int mock_pin_guard_warns __attribute__((unused)); /* unused without CONFIG_HWMON */
/* Counts the warnings; takes the arguments as the kernel's does, so none of them is unused. */
static inline __attribute__((format(printf, 1, 2), unused)) void mock_pr_warn(const char *fmt, ...)
{
    (void)fmt;
    mock_pin_guard_warns++;
}
#define pr_warn_ratelimited(fmt, ...) mock_pr_warn(fmt, ##__VA_ARGS__)

struct pci_dev;

struct device { void *driver_data; int is_pci; struct pci_dev *pci; };
#define dev_get_drvdata(d) ((d)->driver_data)
#define dev_set_drvdata(d, p) ((d)->driver_data = (p))
#define dev_is_pci(d) ((d)->is_pci)
static inline struct pci_dev *to_pci_dev(struct device *d) { return d->pci; }
#define PCI_VENDOR_ID_NVIDIA 0x10de

struct attribute { const char *name; unsigned short mode; };
struct attribute_group { const char *name; struct attribute **attrs; };
struct device_attribute {
    struct attribute attr;
    ssize_t (*show)(struct device *dev, struct device_attribute *attr, char *buf);
};
#define __stringify(x) #x
#define __ATTR_RO(_name) { .attr = { .name = __stringify(_name), .mode = 0444 }, .show = _name##_show }
#define DEVICE_ATTR_RO(_name) struct device_attribute dev_attr_##_name = __ATTR_RO(_name)
#define ATTRIBUTE_GROUPS(_name) \
    static const struct attribute_group _name##_group = { .attrs = _name##_attrs }; \
    static const struct attribute_group *const _name##_groups[] = { &_name##_group, NULL }

#define sysfs_emit(buf, fmt, ...) snprintf(buf, 4096, fmt, __VA_ARGS__)
#define PAGE_SIZE 4096UL
/* Kernel scnprintf: returns the bytes stored, never more than size - 1. */
static inline __attribute__((format(printf, 3, 4), unused))
int scnprintf(char *buf, size_t size, const char *fmt, ...)
{
    va_list ap;
    int n;

    if (!size)
        return 0;
    va_start(ap, fmt);
    n = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    if (n < 0)
        return 0;
    return (size_t)n >= size ? (int)(size - 1) : n;
}

enum hwmon_sensor_types {
    hwmon_temp, hwmon_in, hwmon_curr, hwmon_power, hwmon_energy,
    hwmon_humidity, hwmon_fan, hwmon_pwm, hwmon_intrusion, hwmon_max,
};
#define hwmon_temp_input 1
#define hwmon_temp_max 2
#define hwmon_temp_crit 3
#define hwmon_temp_label 4
#define hwmon_temp_max_alarm 5
#define hwmon_temp_crit_alarm 6
#define hwmon_power_average 1
#define hwmon_power_cap 2
#define hwmon_power_input 3
#define hwmon_power_label 4
#define hwmon_in_input 1
#define hwmon_in_label 2
#define hwmon_curr_input 1
#define hwmon_curr_crit 2
#define hwmon_curr_label 3
#define hwmon_fan_input 1
#define hwmon_pwm_input 0
#define BIT(x) (1UL << (x))
#define HWMON_T_INPUT BIT(0)
#define HWMON_T_MAX BIT(1)
#define HWMON_T_CRIT BIT(2)
/* Mirrors the kernel derivation: the label config bit is the label
 * attribute's bit position. */
#define HWMON_T_LABEL BIT(hwmon_temp_label)
#define HWMON_T_MAX_ALARM BIT(hwmon_temp_max_alarm)
#define HWMON_P_AVERAGE BIT(0)
#define HWMON_P_CAP BIT(1)
#define HWMON_P_INPUT BIT(hwmon_power_input)
#define HWMON_P_LABEL BIT(hwmon_power_label)
#define HWMON_I_INPUT BIT(0)
#define HWMON_I_LABEL BIT(hwmon_in_label)
#define HWMON_C_INPUT BIT(0)
#define HWMON_C_CRIT BIT(1)
#define HWMON_C_LABEL BIT(hwmon_curr_label)
#define HWMON_F_INPUT BIT(hwmon_fan_input)
#define HWMON_PWM_INPUT BIT(hwmon_pwm_input)
struct hwmon_channel_info { enum hwmon_sensor_types type; const u32 *config; };
#define HWMON_CHANNEL_INFO(stype, ...) \
    &(struct hwmon_channel_info){ .type = hwmon_##stype, .config = (u32[]){ __VA_ARGS__, 0 } }
struct hwmon_ops {
    umode_t (*is_visible)(const void *drvdata, enum hwmon_sensor_types type, u32 attr, int channel);
    int (*read)(struct device *dev, enum hwmon_sensor_types type, u32 attr, int channel, long *val);
    int (*read_string)(struct device *dev, enum hwmon_sensor_types type, u32 attr, int channel,
                       const char **str);
};
struct hwmon_chip_info { const struct hwmon_ops *ops; const struct hwmon_channel_info *const *info; };

struct hwmon_device_mock { int registered; };
struct device *hwmon_device_register_with_info(struct device *dev, const char *name,
        const void *drvdata, const struct hwmon_chip_info *chip,
        const struct attribute_group *const *groups);
void hwmon_device_unregister(struct device *hwmon);

#define ERR_PTR(err) ((void *)(long)(err))
#define IS_ERR(p) ((long)(p) < 0 && (long)(p) > -4095)
#define PTR_ERR(p) ((int)(long)(p))

struct pci_bus { unsigned char number; };
struct pci_dev {
    struct pci_bus *bus;
    unsigned int devfn;
    unsigned short vendor;
    unsigned short device;
    struct device dev;
    bool disconnected;
};
static inline int pci_domain_nr(struct pci_bus *bus) { (void)bus; return 0; }
static inline bool pci_dev_is_disconnected(const struct pci_dev *pdev)
{
    return pdev->disconnected;
}
#define PCI_SLOT(devfn) (((devfn) >> 3) & 0x1f)

#define min_t(type, a, b) ((type)(a) < (type)(b) ? (type)(a) : (type)(b))
#define max_t(type, a, b) ((type)(a) > (type)(b) ? (type)(a) : (type)(b))

#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))

/* Delayed work: the fixture records arming and runs a pending work by
 * hand (mock_run_delayed_work), so the observer's re-arming is visible. */
struct work_struct { int unused; };
struct delayed_work {
    struct work_struct work;
    void (*fn)(struct work_struct *work);
    int pending;
    unsigned long delay;
};
#define INIT_DELAYED_WORK(w, f) \
    do { (w)->fn = (f); (w)->pending = 0; (w)->delay = 0; } while (0)
#define to_delayed_work(w) container_of(w, struct delayed_work, work)
static inline bool schedule_delayed_work(struct delayed_work *w, unsigned long delay)
{
    if (w->pending)
        return false;
    w->pending = 1;
    w->delay = delay;
    return true;
}
static inline bool cancel_delayed_work_sync(struct delayed_work *w)
{
    int was = w->pending;

    w->pending = 0;
    return was;
}
static inline void mock_run_delayed_work(struct delayed_work *w)
{
    assert(w->pending);
    w->pending = 0;
    w->fn(&w->work);
}

/* errno values used by hwmon_adapter.c (kernel headers provide these
 * transitively; the mock supplies them directly). */
#define EINVAL 22
#define ENODATA 61
#define ENOSPC 28
#define EEXIST 17
#define EOPNOTSUPP 95
#define ENODEV 19
#define ENOMEM 12

#endif
