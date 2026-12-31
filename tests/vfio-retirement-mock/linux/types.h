/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef VFIO_RETIREMENT_MOCK_TYPES_H
#define VFIO_RETIREMENT_MOCK_TYPES_H
/* Minimal host stand-ins for kernel headers used by nv_rs_vfio_retirement.h. */
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
#ifndef CONFIG_IOMMUFD
#define CONFIG_IOMMUFD 1
#endif
#define IS_ENABLED(option) (option)

struct mutex { bool held; };
void mutex_lock(struct mutex *m);
void mutex_unlock(struct mutex *m);

struct iommufd_device { int unbinds; };
void iommufd_device_unbind(struct iommufd_device *idev);

struct device { int unused; };
struct pci_dev { struct device dev; };
struct list_head { struct list_head *next, *prev; };
struct work_struct { int unused; };
struct delayed_work { struct work_struct work; void (*fn)(struct work_struct *); bool queued; };

#define INIT_DELAYED_WORK(dw, f) ((dw)->fn = (f), (dw)->queued = false)
static inline struct delayed_work *to_delayed_work(struct work_struct *work)
{
	return container_of(work, struct delayed_work, work);
}
static inline unsigned long msecs_to_jiffies(unsigned int ms) { return ms; }

#endif /* VFIO_RETIREMENT_MOCK_TYPES_H */
