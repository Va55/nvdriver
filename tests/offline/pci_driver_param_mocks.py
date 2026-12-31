"""Kernel helpers shared by the pci_driver.c host tests."""

MOCK_SYSFS_H = r"""
#ifndef _MOCK_LINUX_SYSFS_H
#define _MOCK_LINUX_SYSFS_H
#include <linux/types.h>
#include <stdio.h>

typedef unsigned short umode_t;
struct kobject { int unused; };
struct attribute { const char *name; umode_t mode; };
struct attribute_group {
    const char *name;
    struct attribute **attrs;
    umode_t (*is_visible)(struct kobject *, struct attribute *, int);
};
struct device;
#define kobj_to_dev(kobj) container_of(kobj, struct device, kobj)
struct device_driver;
struct device_attribute {
    struct attribute attr;
    ssize_t (*show)(struct device *dev, struct device_attribute *attr, char *buf);
    ssize_t (*store)(struct device *dev, struct device_attribute *attr, const char *buf, size_t count);
};
struct driver_attribute {
    struct attribute attr;
    ssize_t (*show)(struct device_driver *drv, char *buf);
    ssize_t (*store)(struct device_driver *drv, const char *buf, size_t count);
};
#define DRIVER_ATTR_RO(_name) \
    struct driver_attribute driver_attr_##_name = { .attr = { .name = #_name, .mode = 0444 }, .show = _name##_show }
#define DRIVER_ATTR_WO(_name) \
    struct driver_attribute driver_attr_##_name = { .attr = { .name = #_name, .mode = 0200 }, .store = _name##_store }
#define DEVICE_ATTR_RO(_name) \
    struct device_attribute dev_attr_##_name = { .attr = { .name = #_name, .mode = 0444 }, .show = _name##_show }
#define __ATTR(_name, _mode, _show, _store) \
    { .attr = { .name = #_name, .mode = _mode }, .show = _show, .store = _store }
#define ATTRIBUTE_GROUPS(_name) \
    static const struct attribute_group _name##_group = { .attrs = _name##_attrs }; \
    static const struct attribute_group *_name##_groups[] = { &_name##_group, NULL }
#define sysfs_emit(buf, ...) snprintf(buf, 4096, __VA_ARGS__)
#endif
"""

MOCK_BINDING_STATUS_H = r"""
static _Thread_local bool mock_reading_status;

int pm_runtime_resume_and_get(struct device *dev)
{
    (void)dev;
    assert(!mock_reading_status);
    return 0;
}

void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *owner, bool recovering) {
    owner->aer_recovering = recovering;
}
bool nv_rs_gpu_owner_aer_recovering(const struct nv_rs_gpu_owner *owner) { return owner->aer_recovering; }

const char *nv_rs_gpu_owner_worker_state(const struct nv_rs_gpu_owner *owner)
{
    assert(mock_reading_status);
    return owner->worker_state;
}

static int (*mock_vram_read)(const struct nv_rs_gpu_owner *, struct nv_rs_client_vram_snapshot *);

void nv_rs_gpu_owner_set_rm_minor(struct nv_rs_gpu_owner *owner, int minor)
{
    owner->rm_minor = minor;
}

int nv_rs_gpu_owner_read_client_vram(const struct nv_rs_gpu_owner *owner,
                                    struct nv_rs_client_vram_snapshot *out)
{
    assert(mock_reading_status);
    return mock_vram_read ? mock_vram_read(owner, out) : -ENODATA;
}

static void assert_binding_attr_result(struct pci_dev *pdev, const struct pci_driver *drv,
                                       const char *name, const char *value, ssize_t expected)
{
    const struct attribute_group **groups = drv->driver.dev_groups;
    char buf[4096];
    int index = 0;

    assert(groups && groups[0] && !groups[1]);
    assert(strcmp(groups[0]->name, "nvdriver") == 0);
    for (struct attribute **entry = groups[0]->attrs; *entry; entry++, index++) {
        if (strcmp((*entry)->name, name) != 0)
            continue;
        struct device_attribute *attr = container_of(*entry, struct device_attribute, attr);

        assert(groups[0]->is_visible);
        umode_t mode = groups[0]->is_visible(&pdev->dev.kobj, *entry, index);
        if (expected == -ENOENT) {
            assert(mode == 0);
            return;
        }
        assert(mode == 0444 && attr->show && !attr->store);
        mock_reading_status = true;
        ssize_t ret = attr->show(&pdev->dev, attr, buf);
        mock_reading_status = false;
        assert(ret == expected);
        if (value)
            assert(strcmp(buf, value) == 0);
        return;
    }
    assert(false);
}

static void assert_binding_attr(struct pci_dev *pdev, const struct pci_driver *drv,
                                const char *name, const char *value)
{
    assert_binding_attr_result(pdev, drv, name, value, value ? (ssize_t)strlen(value) : -ENODEV);
}
"""

MOCK_CTYPE_H = """\
#ifndef _MOCK_LINUX_CTYPE_H
#define _MOCK_LINUX_CTYPE_H
/* a macro: a function of this name shadows the compiler's own */
#define isdigit(c) ((unsigned int)((c) - '0') < 10u)
#endif
"""

MOCK_KERNEL_H = """\
#ifndef _MOCK_LINUX_KERNEL_H
#define _MOCK_LINUX_KERNEL_H
#include <errno.h>
#include <linux/types.h>
#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif
#ifndef WRITE_ONCE
#define WRITE_ONCE(x, val) do { *(volatile __typeof__(x) *)&(x) = (val); } while (0)
#endif
/* lib/kstrtox.c: the first letter decides, and the second one after an 'o' */
static inline int kstrtobool(const char *s, bool *res)
{
    if (!s)
        return -EINVAL;
    switch (s[0]) {
    case 'y': case 'Y': case 't': case 'T': case '1':
        *res = true;
        return 0;
    case 'n': case 'N': case 'f': case 'F': case '0':
        *res = false;
        return 0;
    case 'o': case 'O':
        if (s[1] == 'n' || s[1] == 'N') {
            *res = true;
            return 0;
        }
        if (s[1] == 'f' || s[1] == 'F') {
            *res = false;
            return 0;
        }
        return -EINVAL;
    default:
        return -EINVAL;
    }
}
#endif
"""

# For the tests' linux/module.h, next to their own module_param
MOCK_PARAM_CB = """\
#include <linux/kernel.h>
struct kernel_param { const char *name; void *arg; };
struct kernel_param_ops {
    unsigned int flags;
    int (*set)(const char *val, const struct kernel_param *kp);
    int (*get)(char *buffer, const struct kernel_param *kp);
};
#define KERNEL_PARAM_OPS_FL_NOARG 1u
int param_get_int(char *buffer, const struct kernel_param *kp);
/* mock_param_<name>() is the variable, mock_param_set_<name>() what a write of the parameter does */
#define module_param_cb(name, ops, ptr, perm) \\
    void *mock_param_##name(void); \\
    void *mock_param_##name(void) { return (ptr); } \\
    int mock_param_set_##name(const char *val); \\
    int mock_param_set_##name(const char *val) \\
    { \\
        struct kernel_param kp = { #name, (ptr) }; \\
        return (ops)->set(val, &kp); \\
    }
"""
