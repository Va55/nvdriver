"""Kernel module-parameter and string helpers that both pci_driver.c host tests mock."""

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
