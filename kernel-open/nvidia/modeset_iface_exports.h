/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_MODESET_IFACE_EXPORTS_H
#define NV_RS_MODESET_IFACE_EXPORTS_H

#include <linux/types.h>

/* Records whether the last teardown/reset of `gpu_id` proved the GPU stopped writing to
 * parked modeset DMA buffers. False if the verdict table is full. */
bool nv_rs_modeset_dma_note_gpu_quiescence(u32 gpu_id, bool quiesced);

/* Persists the display FE instance-memory pointer (0x610010/0x610014, SD-98) across
 * nvidia_rs_modeset unload/reload while nvidia_rs stays loaded; cleared on GPU remove,
 * PM suspend teardown, or FLR so a fresh GSP boot never restores a stale pointer. */
bool nv_rs_modeset_save_disp_instmem(u32 gpu_id, u32 cfg, u32 addr);
bool nv_rs_modeset_get_disp_instmem(u32 gpu_id, u32 *out_cfg, u32 *out_addr);
void nv_rs_modeset_clear_disp_instmem(u32 gpu_id);

#endif
