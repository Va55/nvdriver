/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * The VFIO variant's VF retirement owner: the steps it retires and its retry worker.
 * It holds the VF's lock and PCI device by pointer, so this code also builds in the
 * host fixture (tests/vfio-retirement-mock).
 */
#ifndef NV_RS_VFIO_RETIREMENT_H
#define NV_RS_VFIO_RETIREMENT_H

#include "nv_rs_vgpu_bridge.h"

#define NV_RS_VFIO_RETIRE_RETRY_MS 100

enum nv_rs_vfio_retire_action {
	NV_RS_VFIO_RETIRE_NONE,
	NV_RS_VFIO_RETIRE_MEDIATOR,
	NV_RS_VFIO_DETACH_IOAS,
	NV_RS_VFIO_UNBIND_IOMMUFD,
};

struct nv_rs_vfio_vdev;

struct nv_rs_vfio_retirement {
	struct list_head entry;
	struct delayed_work work;
	struct iommufd_device *binding;
	struct nv_rs_vfio_vdev *vf;
	/* The VF's lock, which every step below runs under, and the VF itself. */
	struct mutex *lock;
	struct pci_dev *pdev;
	u32 pf_gpu_id;
	u32 gfid;
	struct nv_rs_vgpu *mediator;
	enum nv_rs_vfio_retire_action action;
};

static inline struct iommufd_device *nv_rs_vfio_binding(struct nv_rs_vfio_retirement *owner)
{
#if IS_ENABLED(CONFIG_IOMMUFD)
	return owner ? owner->binding : NULL;
#else
	(void)owner;
	return NULL;
#endif
}

static inline int nv_rs_vfio_retire_pf_locked(struct nv_rs_vfio_retirement *owner)
{
	int ret;

	if (!owner || !owner->lock)
		return -EINVAL;
	lockdep_assert_held(owner->lock);
	if (!owner->mediator)
		return 0;
	ret = nv_rs_vgpu_detach_vf(owner->mediator);
	if (ret && owner->pdev)
		dev_warn_ratelimited(&owner->pdev->dev, "VF mediator retirement is pending: %d\n", ret);
	return ret;
}

/* After PF retirement. Hardware DMA containment (Bus Master confirmed off) is
 * required before unbinding any retained IOMMUFD binding or settling the
 * retirement record, including Type1 paths without a retained binding;
 * otherwise the binding and the retirement stay for a retry. The nvidia_rs VF
 * is released last: until then a removal hands it over, whatever step is left.
 * A finished retirement cancels its queued retry. */
static inline bool nv_rs_vfio_finish_retirement_locked(struct nv_rs_vfio_retirement *owner)
{
	if (!owner || !owner->lock)
		return false;
	lockdep_assert_held(owner->lock);
	if (!owner->pdev || nv_rs_vgpu_fence_vf_dma(owner->pdev))
		return false;
#if IS_ENABLED(CONFIG_IOMMUFD)
	if (owner->binding) {
		iommufd_device_unbind(owner->binding);
		owner->binding = NULL;
	}
#endif
	if (owner->mediator && nv_rs_vgpu_settle_vf(owner->mediator))
		return false;
	owner->action = NV_RS_VFIO_RETIRE_NONE;
	cancel_delayed_work(&owner->work);
	return true;
}

/* The worker runs only while the variant is bound: removal cancels it and hands a
 * pending retirement to nvidia_rs, so the worker pins neither the module nor the VF. */
static inline void nv_rs_vfio_queue_retirement_locked(struct nv_rs_vfio_retirement *owner)
{
	if (!owner || !owner->lock)
		return;
	lockdep_assert_held(owner->lock);
	schedule_delayed_work(&owner->work, msecs_to_jiffies(NV_RS_VFIO_RETIRE_RETRY_MS));
}

/* One attempt at every step still left; anything left queues the retry. */
static inline int nv_rs_vfio_retire_steps_locked(struct nv_rs_vfio_retirement *owner)
{
	int ret;

	if (!owner)
		return -EINVAL;
	ret = nv_rs_vfio_retire_pf_locked(owner);
	if (ret) {
		/* Fence VF DMA even while PF firmware retirement is still pending so callers
		 * that leave the physical IOAS attached (such as VFIO_DEVICE_RESET on an open
		 * cdev) cannot leave hardware DMA live after discarding the mediator handle. */
		if (owner->pdev)
			nv_rs_vgpu_fence_vf_dma(owner->pdev);
		nv_rs_vfio_queue_retirement_locked(owner);
		return ret;
	}
	if (!nv_rs_vfio_finish_retirement_locked(owner))
		nv_rs_vfio_queue_retirement_locked(owner);
	return 0;
}

/* Only a retirement still pending is retried: one that a close or unbind already
 * finished leaves nothing to do, even after a reopen attached a new mediator. */
static inline void nv_rs_vfio_retire_work(struct work_struct *work)
{
	struct nv_rs_vfio_retirement *owner;

	if (!work)
		return;
	owner = container_of(to_delayed_work(work), struct nv_rs_vfio_retirement, work);
	if (!owner->lock)
		return;
	mutex_lock(owner->lock);
	if (owner->action != NV_RS_VFIO_RETIRE_NONE)
		nv_rs_vfio_retire_steps_locked(owner);
	mutex_unlock(owner->lock);
}

#endif /* NV_RS_VFIO_RETIREMENT_H */
