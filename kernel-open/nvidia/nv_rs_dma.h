/* SPDX-License-Identifier: MIT */
/* Shared scatter-list DMA mapping for the nvidia-drm and nvidia-modeset module builds.
 *
 * Maps through dma_map_sg_attrs() (not GPL-only) and records the mapped entry count in sgt->nents.
 */
#ifndef NV_RS_DMA_H
#define NV_RS_DMA_H

#include <linux/dma-mapping.h>
#include <linux/errno.h>
#include <linux/scatterlist.h>

static inline int nv_rs_dma_map_sgt(struct device *dev, struct sg_table *sgt,
				    enum dma_data_direction dir, unsigned long attrs)
{
	int nents = dma_map_sg_attrs(dev, sgt->sgl, sgt->orig_nents, dir, attrs);

	if (nents <= 0)
		return -EIO;
	sgt->nents = (unsigned int)nents;
	return 0;
}

#endif /* NV_RS_DMA_H */
