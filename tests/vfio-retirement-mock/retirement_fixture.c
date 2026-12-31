/* SPDX-License-Identifier: GPL-2.0-only */
/* Host fixture for the VFIO variant's VF retirement owner (kernel-open/vfio_vgpu/nv_rs_vfio_retirement.h). */
#include "linux/types.h"
#include <stdio.h>

#define lockdep_assert_held(lock) assert((lock) && (lock)->held)
#define dev_warn_ratelimited(dev, ...) ((void)(dev))
static bool schedule_delayed_work(struct delayed_work *dw, unsigned long delay)
{
	(void)delay;
	dw->queued = true;
	return true;
}
static bool cancel_delayed_work(struct delayed_work *dw)
{
	bool queued = dw->queued;

	dw->queued = false;
	return queued;
}

#define VFIO_IRQ_SET_DATA_NONE (1u << 0)
#define VFIO_IRQ_SET_DATA_BOOL (1u << 1)
#define VFIO_IRQ_SET_DATA_EVENTFD (1u << 2)
#define VFIO_IRQ_SET_DATA_TYPE_MASK (VFIO_IRQ_SET_DATA_NONE | VFIO_IRQ_SET_DATA_BOOL | VFIO_IRQ_SET_DATA_EVENTFD)
#define VFIO_IRQ_SET_ACTION_MASK (1u << 3)
#define VFIO_IRQ_SET_ACTION_UNMASK (1u << 4)
#define VFIO_IRQ_SET_ACTION_TRIGGER (1u << 5)
#define VFIO_IRQ_SET_ACTION_TYPE_MASK (VFIO_IRQ_SET_ACTION_MASK | VFIO_IRQ_SET_ACTION_UNMASK | VFIO_IRQ_SET_ACTION_TRIGGER)
#include "../../kernel-open/vfio_vgpu/nv_rs_vfio_irqs.h"
#include "../../kernel-open/vfio_vgpu/nv_rs_vfio_retirement.h"

static unsigned int checks, detaches, settles, fences;
static bool detach_fails, fence_fails, settle_fails, mediator_attached;
#define CHECK(v) do { assert(v); checks++; } while (0)

void mutex_lock(struct mutex *m) { assert(!m->held); m->held = true; }
void mutex_unlock(struct mutex *m) { assert(m->held); m->held = false; }
void iommufd_device_unbind(struct iommufd_device *idev) { idev->unbinds++; }

struct nv_rs_vgpu { int id; };
static struct nv_rs_vgpu mediator = { 3 };

int nv_rs_vgpu_detach_vf(struct nv_rs_vgpu *vf)
{
	assert(vf == &mediator);
	if (detach_fails)
		return -EBUSY;
	detaches++;
	mediator_attached = false;
	return 0;
}
int nv_rs_vgpu_settle_vf(struct nv_rs_vgpu *vf)
{
	assert(vf == &mediator);
	if (settle_fails)
		return -EAGAIN;
	settles++;
	return 0;
}
int nv_rs_vgpu_fence_vf_dma(struct pci_dev *vf)
{
	(void)vf;
	fences++;
	return fence_fails ? -EIO : 0;
}

int main(void)
{
	struct mutex lock = {0};
	struct pci_dev vf = {0};
	struct iommufd_device binding = {0};
	struct nv_rs_vfio_retirement owner = {
		.lock = &lock, .pdev = &vf, .mediator = &mediator, .action = NV_RS_VFIO_RETIRE_MEDIATOR,
	};

	INIT_DELAYED_WORK(&owner.work, nv_rs_vfio_retire_work);
	mediator_attached = true;

	/* PF retirement fails: DMA is still fenced immediately, retry is queued, and retirement stays pending. */
	detach_fails = true;
	mutex_lock(&lock);
	CHECK(nv_rs_vfio_retire_steps_locked(&owner) == -EBUSY);
	mutex_unlock(&lock);
	CHECK(owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_MEDIATOR && mediator_attached && fences == 1);

	/* A synchronous close then finishes it, which cancels the queued retry. */
	detach_fails = false;
	mutex_lock(&lock);
	CHECK(nv_rs_vfio_retire_steps_locked(&owner) == 0);
	mutex_unlock(&lock);
	CHECK(!owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_NONE && detaches == 1 && settles == 1 && fences == 2);

	/* A reopen attaches a new mediator; a worker already past the cancel then runs and does nothing. */
	mediator_attached = true;
	owner.work.fn(&owner.work.work);
	CHECK(mediator_attached && detaches == 1 && settles == 1 && fences == 2 && !owner.work.queued && !lock.held);

	/* A retirement still pending is retried by the worker (re-fencing DMA on failed PF retirement) until it finishes. */
	owner.action = NV_RS_VFIO_RETIRE_MEDIATOR;
	detach_fails = true;
	owner.work.fn(&owner.work.work);
	CHECK(owner.work.queued && mediator_attached && detaches == 1 && fences == 3);
	detach_fails = false;
	owner.work.fn(&owner.work.work);
	CHECK(!owner.work.queued && !mediator_attached && detaches == 2 && owner.action == NV_RS_VFIO_RETIRE_NONE && fences == 4);

	/* Type1 (no retained IOMMUFD binding) must still confirm hardware DMA containment before
	 * settling or clearing the pending retirement action; otherwise retry stays queued. */
	owner.action = NV_RS_VFIO_RETIRE_MEDIATOR;
	fence_fails = true;
	mutex_lock(&lock);
	CHECK(nv_rs_vfio_retire_steps_locked(&owner) == 0);
	mutex_unlock(&lock);
	CHECK(owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_MEDIATOR && settles == 2 && fences == 5);
	fence_fails = false;
	owner.work.queued = false;
	owner.work.fn(&owner.work.work);
	CHECK(!owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_NONE && settles == 3 && fences == 6);

	/* IOMMUFD binding unbind waits for DMA fence and does not double-unbind if settle_vf retries. */
	owner.binding = &binding;
	owner.action = NV_RS_VFIO_UNBIND_IOMMUFD;
	fence_fails = true;
	owner.work.fn(&owner.work.work);
	CHECK(owner.work.queued && binding.unbinds == 0 && owner.binding == &binding);
	fence_fails = false;
	settle_fails = true;
	owner.work.queued = false;
	owner.work.fn(&owner.work.work);
	CHECK(owner.work.queued && owner.action == NV_RS_VFIO_UNBIND_IOMMUFD && settles == 3);
#if IS_ENABLED(CONFIG_IOMMUFD)
	CHECK(binding.unbinds == 1 && nv_rs_vfio_binding(&owner) == NULL);
#else
	CHECK(binding.unbinds == 0 && nv_rs_vfio_binding(&owner) == NULL);
#endif
	settle_fails = false;
	owner.work.queued = false;
	owner.work.fn(&owner.work.work);
	CHECK(!owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_NONE && settles == 4);
#if IS_ENABLED(CONFIG_IOMMUFD)
	CHECK(binding.unbinds == 1);
#endif

	/* Null-safety and mediator-less retirement invariants. */
	CHECK(nv_rs_vfio_binding(NULL) == NULL);
	CHECK(nv_rs_vfio_retire_steps_locked(NULL) == -EINVAL);
	nv_rs_vfio_retire_work(NULL);
	owner.mediator = NULL;
	owner.action = NV_RS_VFIO_DETACH_IOAS;
	owner.work.fn(&owner.work.work);
	CHECK(!owner.work.queued && owner.action == NV_RS_VFIO_RETIRE_NONE && settles == 4);

	/* SET_IRQS decodes as vfio_pci_set_irqs_ioctl() dispatches MSI and MSI-X: only lone TRIGGER + one DATA flag acts. */
	const u32 trigger = VFIO_IRQ_SET_ACTION_TRIGGER;
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_EVENTFD | trigger | VFIO_IRQ_SET_ACTION_MASK, 1) == NV_RS_VFIO_IRQ_UNSUPPORTED);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_ACTION_UNMASK, 1) == NV_RS_VFIO_IRQ_UNSUPPORTED);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_EVENTFD, 1) == NV_RS_VFIO_IRQ_UNSUPPORTED);
	CHECK(nv_rs_vfio_irq_op(trigger, 1) == NV_RS_VFIO_IRQ_UNSUPPORTED);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_DATA_NONE | trigger, 1) == NV_RS_VFIO_IRQ_UNSUPPORTED);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_EVENTFD | trigger, 1) == NV_RS_VFIO_IRQ_EVENTFDS);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_NONE | trigger, 0) == NV_RS_VFIO_IRQ_DISABLE);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_NONE | trigger, 1) == NV_RS_VFIO_IRQ_LOOPBACK);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_BOOL | trigger, 1) == NV_RS_VFIO_IRQ_LOOPBACK);
	CHECK(nv_rs_vfio_irq_op(VFIO_IRQ_SET_DATA_BOOL | trigger, 0) == NV_RS_VFIO_IRQ_LOOPBACK);
	printf("{\"vfio_retirement_checks\":%u}\n", checks);
	return 0;
}
