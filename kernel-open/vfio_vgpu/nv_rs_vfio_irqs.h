/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef NV_RS_VFIO_IRQS_H
#define NV_RS_VFIO_IRQS_H

/* A SET_IRQS request for an interrupt index, as vfio_pci_set_irqs_ioctl() and vfio_pci_set_msi_trigger() read it. */
enum nv_rs_vfio_irq_op {
	NV_RS_VFIO_IRQ_UNSUPPORTED, /* not exactly ACTION_TRIGGER + one DATA flag: -ENOTTY before anything changes */
	NV_RS_VFIO_IRQ_DISABLE,     /* DATA_NONE with no vectors */
	NV_RS_VFIO_IRQ_EVENTFDS,    /* DATA_EVENTFD: register or unset each vector's eventfd */
	NV_RS_VFIO_IRQ_LOOPBACK,    /* DATA_NONE or DATA_BOOL over vectors: signal their registered eventfds */
};

static inline enum nv_rs_vfio_irq_op nv_rs_vfio_irq_op(u32 flags, u32 count)
{
	u32 data_flags = flags & VFIO_IRQ_SET_DATA_TYPE_MASK;

	if ((flags & VFIO_IRQ_SET_ACTION_TYPE_MASK) != VFIO_IRQ_SET_ACTION_TRIGGER)
		return NV_RS_VFIO_IRQ_UNSUPPORTED;
	if (data_flags == VFIO_IRQ_SET_DATA_EVENTFD)
		return NV_RS_VFIO_IRQ_EVENTFDS;
	if (data_flags == VFIO_IRQ_SET_DATA_NONE)
		return count ? NV_RS_VFIO_IRQ_LOOPBACK : NV_RS_VFIO_IRQ_DISABLE;
	if (data_flags == VFIO_IRQ_SET_DATA_BOOL)
		return NV_RS_VFIO_IRQ_LOOPBACK;
	return NV_RS_VFIO_IRQ_UNSUPPORTED;
}

#endif /* NV_RS_VFIO_IRQS_H */
