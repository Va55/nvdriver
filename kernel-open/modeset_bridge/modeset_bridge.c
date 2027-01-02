// SPDX-License-Identifier: LicenseRef-MITNC-1.1
/* Standalone RM<->Modeset symbol bridge module (`nvidia_rs_modeset_bridge.ko`).
 *
 * Exports `nvidia_get_rm_ops` with the exact C prototype and Linux
 * CONFIG_MODVERSIONS CRC of the release it is built for (NV_RS_MODESET_RELEASE,
 * interface form NV_RS_MODESET_INTERFACE, see nv_modeset_abi.h), forwarding
 * every modeset RM operation into `nvidia_rs.ko`'s Rust `nv_rs_modeset_*`
 * state machine. It loads only when nvidia_rs.ko runs the same interface form
 * (580.178.04 path or a driver profile, `ga10x_gsp_rm`). */
#include <linux/module.h>
#include <linux/types.h>

#include "nv_modeset_abi.h"

#ifndef NV_RS_MODESET_RELEASE
#define NV_RS_MODESET_RELEASE "580.178.04"
#endif

extern u32 nv_rs_modeset_get_rm_ops_form(void *rm_ops, u32 form);
extern int nv_rs_modeset_alloc_stack(void **sp);
extern void nv_rs_modeset_free_stack(void *sp);
extern u32 nv_rs_modeset_enumerate_gpus(void *gpu_info);
extern int nv_rs_modeset_open_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
extern void nv_rs_modeset_close_gpu_reset_aware(u32 gpu_id, void *sp, u8 reset_aware);
extern void nv_rs_modeset_op(void *sp, void *ops_cmd);
extern int nv_rs_modeset_set_callbacks(const void *cb);
extern u32 nv_rs_modeset_interface(void);

static bool debug_trace;
module_param(debug_trace, bool, 0644);
MODULE_PARM_DESC(debug_trace, "Enable verbose dmesg tracing of nvidia_get_rm_ops and RM ops");

static int bridge_alloc_stack(nvidia_modeset_stack_ptr *sp)
{
	return nv_rs_modeset_alloc_stack((void **)sp);
}

static void bridge_free_stack(nvidia_modeset_stack_ptr sp)
{
	nv_rs_modeset_free_stack((void *)sp);
}

static NvU32 bridge_enumerate_gpus(nv_gpu_info_t *gpu_info)
{
	NvU32 count = nv_rs_modeset_enumerate_gpus((void *)gpu_info);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: enumerate_gpus -> %u\n", count);
	return count;
}

static int bridge_open(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)
{
	int rc = nv_rs_modeset_open_gpu_reset_aware(gpu_id, (void *)sp, reset_aware);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: open_gpu(0x%x, reset_aware=%u) -> %d\n",
			gpu_id, reset_aware, rc);
	return rc;
}

static void bridge_close(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)
{
	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: close_gpu(0x%x, reset_aware=%u)\n",
			gpu_id, reset_aware);
	nv_rs_modeset_close_gpu_reset_aware(gpu_id, (void *)sp, reset_aware);
}

#if NV_RS_MODESET_INTERFACE == 615
/* nvidia_dev_get/put(gpu_id, sp, reset_aware) (open-gpu-kernel-modules 615
 * kernel-open/nvidia/nv.c:5476-5519). */
static int bridge_open_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)
{
	return bridge_open(gpu_id, sp, reset_aware);
}

static void bridge_close_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp, NvBool reset_aware)
{
	bridge_close(gpu_id, sp, reset_aware);
}
#else
/* 580 nvidia_dev_get/put have no reset_aware and always count the client
 * (open-gpu-kernel-modules 580 kernel-open/nvidia/nv.c:5191-5229). */
static int bridge_open_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)
{
	return bridge_open(gpu_id, sp, NV_FALSE);
}

static void bridge_close_gpu(NvU32 gpu_id, nvidia_modeset_stack_ptr sp)
{
	bridge_close(gpu_id, sp, NV_FALSE);
}
#endif

static void bridge_op(nvidia_modeset_stack_ptr sp, void *ops_cmd)
{
	u32 op = ops_cmd ? *(u32 *)ops_cmd : 0xffffffffU;

	nv_rs_modeset_op((void *)sp, ops_cmd);
	if (debug_trace && ops_cmd) {
		const u32 *p = (const u32 *)((const u8 *)ops_cmd + 8);
		switch (op) {
		case NV_RM_KERNEL_OP_ALLOC:
			pr_info("nvidia_rs_modeset_bridge: op(ALLOC hRoot=0x%x hParent=0x%x hNew=0x%x hClass=0x%x%s) -> status=0x%x\n",
				p[0], p[1], p[2], p[3],
				(p[3] == NV_RM_DISP_CLASS_COMMON || (p[3] & 0x00f0U) == 0x0070U)
					? " [DISP]" : "",
				p[10]);
			break;
		case NV_RM_KERNEL_OP_CONTROL:
			pr_info("nvidia_rs_modeset_bridge: op(CTRL hClient=0x%x hObj=0x%x cmd=0x%x%s sz=%u) -> status=0x%x\n",
				p[0], p[1], p[2],
				(p[2] >> 16) == NV_RM_DISP_CLASS_COMMON ? " [NV0073]" : "",
				p[6], p[7]);
			break;
		case NV_RM_KERNEL_OP_FREE:
			pr_info("nvidia_rs_modeset_bridge: op(FREE hRoot=0x%x hObj=0x%x) -> status=0x%x\n",
				p[0], p[2], p[3]);
			break;
		case NV_RM_KERNEL_OP_ALLOC_MEMORY:
			pr_info("nvidia_rs_modeset_bridge: op(ALLOC_MEM hRoot=0x%x hParent=0x%x hObj=0x%x hClass=0x%x)\n",
				p[0], p[1], p[2], p[3]);
			break;
		case NV_RM_KERNEL_OP_VID_HEAP_CONTROL:
			pr_info("nvidia_rs_modeset_bridge: op(VID_HEAP_CONTROL)\n");
			break;
		case NV_RM_KERNEL_OP_MAP_MEMORY:
			pr_info("nvidia_rs_modeset_bridge: op(MAP_MEM hClient=0x%x hDev=0x%x hMem=0x%x)\n",
				p[0], p[1], p[2]);
			break;
		case NV_RM_KERNEL_OP_UNMAP_MEMORY:
			pr_info("nvidia_rs_modeset_bridge: op(UNMAP_MEM hClient=0x%x hDev=0x%x hMem=0x%x)\n",
				p[0], p[1], p[2]);
			break;
		case NV_RM_KERNEL_OP_MAP_MEMORY_DMA:
			pr_info("nvidia_rs_modeset_bridge: op(MAP_MEM_DMA hClient=0x%x hDev=0x%x hDma=0x%x)\n",
				p[0], p[1], p[2]);
			break;
		case NV_RM_KERNEL_OP_UNMAP_MEMORY_DMA:
			pr_info("nvidia_rs_modeset_bridge: op(UNMAP_MEM_DMA hClient=0x%x hDev=0x%x hDma=0x%x)\n",
				p[0], p[1], p[2]);
			break;
		case NV_RM_KERNEL_OP_DUP_OBJECT:
			pr_info("nvidia_rs_modeset_bridge: op(DUP_OBJ hClient=0x%x hParent=0x%x hObj=0x%x)\n",
				p[0], p[1], p[2]);
			break;
		default:
			pr_info("nvidia_rs_modeset_bridge: op(cmd=0x%x)\n", op);
			break;
		}
	}
}

static int bridge_set_callbacks(const nvidia_modeset_callbacks_t *cb)
{
	int rc = nv_rs_modeset_set_callbacks((const void *)cb);

	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: set_callbacks(%ps) -> %d\n", cb, rc);
	return rc;
}

NV_STATUS nvidia_get_rm_ops(nvidia_modeset_rm_ops_t *rm_ops)
{
	/* Naming the form lets nvidia_rs refuse a bridge of the other form here too, not only at
	 * module init (an older bridge calls the 580-form nv_rs_modeset_get_rm_ops). */
	NV_STATUS status = nv_rs_modeset_get_rm_ops_form((void *)rm_ops, NV_RS_MODESET_INTERFACE);

	if (status == 0 && rm_ops) {
		rm_ops->alloc_stack = bridge_alloc_stack;
		rm_ops->free_stack = bridge_free_stack;
		rm_ops->enumerate_gpus = bridge_enumerate_gpus;
		rm_ops->open_gpu = bridge_open_gpu;
		rm_ops->close_gpu = bridge_close_gpu;
		rm_ops->op = bridge_op;
		rm_ops->set_callbacks = bridge_set_callbacks;
	}
	if (debug_trace)
		pr_info("nvidia_rs_modeset_bridge: nvidia_get_rm_ops -> 0x%x\n", status);
	return status;
}
EXPORT_SYMBOL(nvidia_get_rm_ops);

static int __init nv_rs_modeset_bridge_init(void)
{
	/* nvidia_rs.ko selects its interface once at load (ga10x_gsp_rm) and cannot be
	 * unloaded while this module uses its symbols, so one check here covers every
	 * later nvidia_get_rm_ops call. */
	u32 iface = nv_rs_modeset_interface();

	if (iface != NV_RS_MODESET_INTERFACE) {
		pr_err("nvidia_rs_modeset_bridge: built for the %u modeset interface (%s), but nvidia_rs runs the %u interface; rebuild with NV_RS_MODESET_RELEASE matching ga10x_gsp_rm\n",
		       (unsigned int)NV_RS_MODESET_INTERFACE, NV_RS_MODESET_RELEASE, iface);
		return -EINVAL;
	}
	pr_info("nvidia_rs_modeset_bridge: loaded (%s RM<->Modeset bridge, interface %u)\n",
		NV_RS_MODESET_RELEASE, iface);
	return 0;
}

static void __exit nv_rs_modeset_bridge_exit(void)
{
	pr_info("nvidia_rs_modeset_bridge: unloaded\n");
}

module_init(nv_rs_modeset_bridge_init);
module_exit(nv_rs_modeset_bridge_exit);

MODULE_LICENSE("Dual MIT/GPL");
MODULE_VERSION(NV_RS_MODESET_RELEASE);
MODULE_DESCRIPTION("Clean-room Rust nvidia_rs RM<->Modeset symbol bridge for stock nvidia-modeset.ko");
