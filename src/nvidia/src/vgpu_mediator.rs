//! NVIDIA 620.73.04 vGPU-GSP guest-host mediator (`VGPU_GSP_CTRL_BUF_V1` v2 + raw `"VRPC"`).
//!
//! Zero-allocation, `#![no_std]`, `#![forbid(unsafe_code)]` protocol engine matching the
//! NVIDIA open-gpu-kernel-modules 620.73.04 (MIT) vGPU-GSP wire ABI:
//! - `src/nvidia/inc/kernel/vgpu/dev_vgpu.h` (`VGPU_GSP_CTRL_BUF_V1`, `VGPU_GSP_RESPONSE_BUF_V1`)
//! - `src/nvidia/inc/kernel/vgpu/rpc_headers.h` (`NV_VGPU_MSG_SIGNATURE_VALID = 0x43505256`)
//! - `src/nvidia/inc/kernel/vgpu/rpc_global_enums.h` (`NV_VGPU_MSG_FUNCTION_*`)
//! - `src/nvidia/interface/nv_sriov_defines.h` (`NV_VF_SCRATCH_REGISTER_GUEST_RPC_*`, doorbells)
//! - `src/common/inc/swref/published/turing/tu102/dev_vm.h` & `ampere/ga102/dev_vm.h`
//! - `src/nvidia/src/kernel/vgpu/rpc.c` (`vgpuGspSetupBuffers`, `_vgpuGspSendRequest`,
//!   `rpcRmApiAlloc_GSP`, `rpcRmApiControl_GSP`, `rpcRmApiDupObject_GSP`, `rpcRmApiFree_GSP`)

use crate::gpu::gsp_rpc::{self, RpcHeader, RPC_HEADER_BYTES};
use crate::le::idx::{put_u32 as wr_u32, put_u64 as wr_u64, u32 as rd_u32, u64 as rd_u64};

/// Default guest `NV_PMC_BOOT_1` for a vGPU VF (`NV_PMC_BOOT_1_VGPU = _VF`, `0x2 << 16`).
pub const NV_PMC_BOOT_1_VGPU_VF: u32 = 0x0002_0000;

/// Default guest `NV_PMC_BOOT_42` (`AD106` A1: `arch=0x19`, `impl=0x6`, `major=0xA`, `minor=0x1`).
///
/// Guest `nvidia-open` 620.73.04 checks `PDB_PROP_GPU_VGPU_OFFLOAD_CAPABLE`, which is `TRUE` for
/// AD102..AD107 (`0x19`) and `FALSE` for GA10x (`0x17`).
pub const DEFAULT_VGPU_BOOT42_AD106: u32 = 0x1960_00a1;

/// Default guest `NV_PMC_BOOT_0` paired with [`DEFAULT_VGPU_BOOT42_AD106`].
pub const DEFAULT_VGPU_BOOT0_AD106: u32 = 0x1960_00a1;

/// Real PF `NV_PMC_BOOT_42` for GA106 (`arch=0x17`, `impl=0x6`, `major=0xA`, `minor=0x1`).
pub const REAL_GA106_BOOT42: u32 = 0x1760_00a1;

/// `VGPU_GSP_CTRL_BUF_V1_VERSION` / `VGPU_GSP_CTRL_BUF_V2_VERSION` (`dev_vgpu.h`).
pub const VGPU_GSP_CTRL_BUF_V1_VERSION: u32 = 1;
pub const VGPU_GSP_CTRL_BUF_V2_VERSION: u32 = 2;
pub const VGPU_GSP_CTRL_BUF_SIZE_V1: usize = 4096;
pub const VGPU_GSP_RESPONSE_BUF_SIZE_V1: usize = 4096;
pub const VGPU_GSP_DEFAULT_MSG_BUF_SIZE: usize = 128 * 1024;
pub const VGPU_MAX_RPC_FRAME_BYTES: usize = VGPU_GSP_DEFAULT_MSG_BUF_SIZE;
pub const VGPU_STATIC_DATA_BYTES: usize = 77_500;
pub const VGPU_GR_STATIC_INFO_BYTES: usize = 134_512;

/// `NV_VGPU_GSP_CAPS_*` bits in `requestedGspCaps` / `enabledGspCaps` (`dev_vgpu.h:392-400`).
pub const NV_VGPU_GSP_CAPS_DEBUG_BUFF_SUPPORTED: u32 = 1 << 0;
pub const NV_VGPU_GSP_CAPS_MCTP_RPC_SUPPORTED: u32 = 1 << 1;
pub const NV_VGPU_GSP_CAPS_MCTP_EVENTS_SUPPORTED: u32 = 1 << 2;

/// `VGX` protocol version reported to guest during `SET_GUEST_SYSTEM_INFO` (`vgpu_version.h`).
pub const VGX_MAJOR_VERSION_NUMBER_620: u32 = 0x30;
pub const VGX_MINOR_VERSION_NUMBER_620: u32 = 0x0c;

/// `NV01_EVENT_CLIENT_RM` (`nvos.h:445`): the event is notified to RM, not to a user client.
pub const NV01_EVENT_CLIENT_RM: u32 = 0x0400_0000;

/// `NV2080_CTRL_GR_INFO_INDEX_SM_VERSION` (`ctrl0080gr.h:114`).
pub const GR_INFO_INDEX_SM_VERSION: u32 = 0x0c;
/// `NV2080_CTRL_GR_INFO_SM_VERSION_8_6` (`ctrl2080gr.h:318`).
pub const SM_VERSION_8_6: u32 = 0x0000_0806;
/// `NV2080_CTRL_GR_INFO_SM_VERSION_8_9` (`ctrl2080gr.h:321`).
pub const SM_VERSION_8_9: u32 = 0x0000_0809;

/// `NV2080_CTRL_CMD_MC_GET_ARCH_INFO` (`0x20801701`).
pub const CTRL_CMD_MC_GET_ARCH_INFO: u32 = 0x2080_1701;
/// `NV2080_CTRL_CMD_GR_GET_INFO` (`0x20801201`).
pub const CTRL_CMD_GR_GET_INFO: u32 = 0x2080_1201;
/// `NV2080_CTRL_CMD_GPU_GET_INFO_V2` (`0x20800102`).
pub const CTRL_CMD_GPU_GET_INFO_V2: u32 = 0x2080_0102;
/// `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (`0x00800292`).
pub const CTRL_CMD_GPU_GET_CLASSLIST_V2: u32 = 0x0080_0292;
/// `NV0080_CTRL_CMD_GPU_GET_BRAND_CAPS` (`0x00800294`).
pub const CTRL_CMD_GPU_GET_BRAND_CAPS: u32 = 0x0080_0294;
/// `NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN` (`0xc36f0108`).
pub const CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN: u32 = 0xc36f_0108;
/// `NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX` (`0xc36f010a`).
pub const CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX: u32 = 0xc36f_010a;
/// `NVA06C_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c0101`).
pub const CTRL_CMD_TSG_GPFIFO_SCHEDULE: u32 = 0xa06c_0101;
/// `NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06f0103`).
pub const CTRL_CMD_CH_GPFIFO_SCHEDULE: u32 = 0xa06f_0103;
/// `NVA06C_CTRL_CMD_PREEMPT` (`0xa06c0105`).
pub const CTRL_CMD_TSG_PREEMPT: u32 = 0xa06c_0105;
/// `NVA06C_CTRL_CMD_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS` (`0xa06c010a`).
pub const CTRL_CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS: u32 = 0xa06c_010a;
/// `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080012b`).
pub const CTRL_CMD_GPU_PROMOTE_CTX: u32 = 0x2080_012b;
/// `NV2080_CTRL_CMD_GPU_EVICT_CTX` (`0x2080012c`).
pub const CTRL_CMD_GPU_EVICT_CTX: u32 = 0x2080_012c;
/// `NV2080_CTRL_CMD_GPU_INITIALIZE_CTX` (`0x2080012d`).
pub const CTRL_CMD_GPU_INITIALIZE_CTX: u32 = 0x2080_012d;
/// `NV2080_CTRL_CMD_FB_GET_INFO_V2` (`0x20801303`).
pub const CTRL_CMD_FB_GET_INFO_V2: u32 = 0x2080_1303;
/// `NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_INFO` (`0x20801219`).
pub const CTRL_CMD_GR_GET_CTX_BUFFER_INFO: u32 = 0x2080_1219;
/// `NV2080_CTRL_CMD_KGR_GET_CTX_BUFFER_PTES` (`0x20800a28`).
pub const CTRL_CMD_KGR_GET_CTX_BUFFER_PTES: u32 = 0x2080_0a28;
/// `NV2080_CTRL_CMD_FB_GET_FS_INFO` (`0x20801346`).
pub const CTRL_CMD_FB_GET_FS_INFO: u32 = 0x2080_1346;
/// `NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO` (`0x20803801`).
pub const CTRL_CMD_GRMGR_GET_GR_FS_INFO: u32 = 0x2080_3801;
/// `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY` (`0x00801813`).
pub const CTRL_CMD_DMA_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
/// `NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY` (`0x00801814`).
pub const CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY: u32 = 0x0080_1814;
/// `NV2080_CTRL_CMD_CE_GET_CE_PCE_MASK` (`0x20802a02`).
pub const CTRL_CMD_CE_GET_CE_PCE_MASK: u32 = 0x2080_2a02;
/// `NV9096_CTRL_CMD_GET_ZBC_CLEAR_TABLE` (`0x90960103`).
pub const CTRL_CMD_GET_ZBC_CLEAR_TABLE: u32 = 0x9096_0103;
/// `NV90E6_CTRL_CMD_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK` (`0x90e60102`).
pub const CTRL_CMD_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK: u32 = 0x90e6_0102;
/// `NV2080_CTRL_CMD_MC_SERVICE_INTERRUPTS` (`0x20801702`).
pub const CTRL_CMD_MC_SERVICE_INTERRUPTS: u32 = 0x2080_1702;
/// `NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES` (`0x90f10106`).
pub const CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES: u32 = 0x90f1_0106;
/// `NV0080_CTRL_CMD_DMA_SET_DEFAULT_VASPACE` (`0x00801812`).
pub const CTRL_CMD_DMA_SET_DEFAULT_VASPACE: u32 = 0x0080_1812;
/// `NVA06F_CTRL_CMD_STOP_CHANNEL` (`0xa06f010f`).
pub const CTRL_CMD_STOP_CHANNEL: u32 = 0xa06f_010f;
/// `NV2080_CTRL_CMD_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB` (`0x20801118`).
pub const CTRL_CMD_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB: u32 = 0x2080_1118;

/// `NV_CTRL_CPU_DOORBELL_VECTORID_VALUE_CONSTANT` (`dev_ctrl.h:35`), leaf 4 bit 1.
pub const VF_CPU_DOORBELL_VECTOR: u32 = 129;
pub const VF_CPU_DOORBELL_LEAF: usize = (VF_CPU_DOORBELL_VECTOR / 32) as usize;
pub const VF_CPU_DOORBELL_BIT: u32 = 1u32 << (VF_CPU_DOORBELL_VECTOR % 32);

/// Maximum `pRpc->maxRpcSize` (`RM_PAGE_SIZE`) for legacy single-packet RPC framing.
pub const VGPU_MAX_SINGLE_RPC_BYTES: usize = 4096;

/// Logical capacity of the raw (non-MCTP, `enabled_gsp_caps = 0`) vGPU event ring
/// (`4096 / sizeof(VGPU_EVENT_BUF_ENTRY) = 102`, matching NVIDIA 620.73.04 `vgpu_events.c`).
pub const VGPU_RAW_EVENT_RING_MAX_ENTRIES: u32 = (4096 / VgpuEventBufEntry::WIRE_BYTES) as u32;

/// VF BAR0 trapped register offsets (`dev_vm.h`, `nv_ref.h`, `nv_sriov_defines.h`).
pub mod bar0_reg {
    pub const PMC_BOOT_0: u64 = 0x0000_0000;
    pub const PMC_BOOT_1: u64 = 0x0000_0004;
    pub const PMC_BOOT_42: u64 = 0x0000_0a00;

    pub const VF_L2_SYSMEM_INVALIDATE: u64 = 0x0000_0f00;
    pub const VF_L2_PEERMEM_INVALIDATE: u64 = 0x0000_0f04;
    pub const VF_BAR1_BLOCK: u64 = 0x0000_0f40;
    pub const VF_BAR2_BLOCK: u64 = 0x0000_0f48;
    pub const VF_BIND_STATUS: u64 = 0x0000_0f50;

    pub const VF_CPU_INTR_LEAF_BASE: u64 = 0x0000_1000;
    pub const VF_CPU_INTR_LEAF_END: u64 = 0x0000_1020;
    pub const VF_CPU_INTR_LEAF_EN_SET_BASE: u64 = 0x0000_1200;
    pub const VF_CPU_INTR_LEAF_EN_SET_END: u64 = 0x0000_1220;
    pub const VF_CPU_INTR_LEAF_EN_CLEAR_BASE: u64 = 0x0000_1400;
    pub const VF_CPU_INTR_LEAF_EN_CLEAR_END: u64 = 0x0000_1420;
    pub const VF_CPU_INTR_TOP: u64 = 0x0000_1600;
    pub const VF_CPU_INTR_TOP_EN_SET: u64 = 0x0000_1608;
    pub const VF_CPU_INTR_TOP_EN_CLEAR: u64 = 0x0000_1610;
    pub const VF_CPU_INTR_LEAF_TRIGGER: u64 = 0x0000_1640;

    pub const VF_MAILBOX_SCRATCH_BASE: u64 = 0x0000_2100;
    pub const VF_MAILBOX_SCRATCH_COUNT: usize = 64;
    pub const VF_MAILBOX_SCRATCH_END: u64 =
        VF_MAILBOX_SCRATCH_BASE + (VF_MAILBOX_SCRATCH_COUNT as u64) * 4;
    /// `NV_VF_SCRATCH_REGISTER_GUEST_RPC_LO` (index 2 -> `0x2108`).
    pub const VF_SCRATCH_GUEST_RPC_LO: u64 = 0x0000_2108;
    /// `NV_VF_SCRATCH_REGISTER_GUEST_RPC_HI` (index 3 -> `0x210c`).
    pub const VF_SCRATCH_GUEST_RPC_HI: u64 = 0x0000_210c;
    /// `NV_VF_SCRATCH_REGISTER_VGPU_HWS_HEADER` (index 4 -> `0x2110`).
    pub const VF_SCRATCH_VGPU_HWS_HEADER: u64 = 0x0000_2110;
    /// `NV_VF_SCRATCH_REGISTER_VGPU_HWS_PAYLOAD` (index 5 -> `0x2114`).
    pub const VF_SCRATCH_VGPU_HWS_PAYLOAD: u64 = 0x0000_2114;

    pub const VF_DOORBELL: u64 = 0x0000_2200;
    pub const VF_TIMER: u64 = 0x0000_2300;

    pub const VF_MMU_FAULT_BUFFER_LO_0: u64 = 0x0000_3000;
    pub const VF_MMU_FAULT_BUFFER_HI_0: u64 = 0x0000_3004;
    pub const VF_MMU_FAULT_BUFFER_GET_0: u64 = 0x0000_3008;
    pub const VF_MMU_FAULT_BUFFER_PUT_0: u64 = 0x0000_300c;
    pub const VF_MMU_FAULT_BUFFER_SIZE_0: u64 = 0x0000_3010;
    pub const VF_MMU_FAULT_BUFFER_LO_1: u64 = 0x0000_3020;
    pub const VF_MMU_FAULT_BUFFER_HI_1: u64 = 0x0000_3024;
    pub const VF_MMU_FAULT_BUFFER_GET_1: u64 = 0x0000_3028;
    pub const VF_MMU_FAULT_BUFFER_PUT_1: u64 = 0x0000_302c;
    pub const VF_MMU_FAULT_BUFFER_SIZE_1: u64 = 0x0000_3030;
    pub const VF_MMU_FAULT_ADDR_LO: u64 = 0x0000_3080;
    pub const VF_MMU_FAULT_ADDR_HI: u64 = 0x0000_3084;
    pub const VF_MMU_FAULT_INST_LO: u64 = 0x0000_3088;
    pub const VF_MMU_FAULT_INST_HI: u64 = 0x0000_308c;
    pub const VF_MMU_FAULT_INFO: u64 = 0x0000_3090;
    pub const VF_MMU_INVALIDATE_PDB: u64 = 0x0000_30a0;
    pub const VF_MMU_INVALIDATE_UPPER_PDB: u64 = 0x0000_30a4;
    pub const VF_MMU_INVALIDATE: u64 = 0x0000_30b0;

    pub const VF_USERMODE_TIME_0: u64 = 0x0003_0080;
    pub const VF_USERMODE_TIME_1: u64 = 0x0003_0084;
    pub const VF_USERMODE_DOORBELL: u64 = 0x0003_0090;
    pub const VF_USERMODE_ERR_CONT: u64 = 0x0003_0094;
}

/// Doorbell notification handles written to `NV_VIRTUAL_FUNCTION_PRIV_DOORBELL` (`nv_sriov_defines.h`).
pub mod doorbell_handle {
    pub const VF_RPC_SETUP: u32 = 0;
    pub const VF_RPC_MESSAGE: u32 = 1;
    pub const SERVICE_LOCKLESS_OP: u32 = 2;
    pub const VF_VGPU_HWS: u32 = 4;
}

/// Complete vGPU RPC function numbers from 620.73.04 `rpc_global_enums.h`.
pub mod vgpu_func {
    pub const NOP: u32 = 0;
    pub const SET_GUEST_SYSTEM_INFO: u32 = 1;
    pub const ALLOC_ROOT: u32 = 2;
    pub const ALLOC_DEVICE: u32 = 3;
    pub const ALLOC_MEMORY: u32 = 4;
    pub const ALLOC_CTX_DMA: u32 = 5;
    pub const ALLOC_CHANNEL_DMA: u32 = 6;
    pub const MAP_MEMORY: u32 = 7;
    pub const ALLOC_OBJECT: u32 = 9;
    pub const FREE: u32 = 10;
    pub const LOG: u32 = 11;
    pub const ALLOC_VIDMEM: u32 = 12;
    pub const UNMAP_MEMORY: u32 = 13;
    pub const MAP_MEMORY_DMA: u32 = 14;
    pub const UNMAP_MEMORY_DMA: u32 = 15;
    pub const ALLOC_SUBDEVICE: u32 = 19;
    pub const DUP_OBJECT: u32 = 21;
    pub const IDLE_CHANNELS: u32 = 22;
    pub const ALLOC_EVENT: u32 = 23;
    pub const DMA_CONTROL: u32 = 26;
    pub const DMA_FILL_PTE_MEM: u32 = 27;
    pub const ALLOC_SHARE_DEVICE: u32 = 32;
    pub const UNLOADING_GUEST_DRIVER: u32 = 47;
    pub const GET_STATIC_INFO: u32 = 51;
    pub const ALLOC_VIRTMEM: u32 = 52;
    pub const UPDATE_PDE_2: u32 = 53;
    pub const SET_PAGE_DIRECTORY: u32 = 54;
    pub const GET_STATIC_PSTATE_INFO: u32 = 55;
    pub const SET_SEMA_MEM_VALIDATION_STATE: u32 = 59;
    pub const UPDATE_GPU_PDES: u32 = 61;
    pub const SET_GUEST_SYSTEM_INFO_EXT: u32 = 64;
    pub const GET_GSP_STATIC_INFO: u32 = 65;
    pub const UPDATE_BAR_PDE: u32 = 70;
    pub const CONTINUATION_RECORD: u32 = 71;
    pub const GSP_RM_CONTROL: u32 = 76;
    pub const GET_STATIC_INFO2: u32 = 77;
    pub const UNSET_PAGE_DIRECTORY: u32 = 79;
    pub const CTRL_GET_ZBC_CLEAR_TABLE: u32 = 94;
    pub const CTRL_GPFIFO_SCHEDULE: u32 = 97;
    pub const CTRL_PREEMPT: u32 = 99;
    pub const GSP_RM_ALLOC: u32 = 103;
    pub const CTRL_GPU_PROMOTE_CTX: u32 = 111;
    pub const CTRL_GPU_INITIALIZE_CTX: u32 = 115;
    pub const CTRL_VASPACE_COPY_SERVER_RESERVED_PDES: u32 = 116;
    pub const CTRL_MC_SERVICE_INTERRUPTS: u32 = 119;
    pub const CTRL_DMA_SET_DEFAULT_VASPACE: u32 = 120;
    pub const CTRL_GET_CE_PCE_MASK: u32 = 121;
    pub const CTRL_FB_GET_INFO_V2: u32 = 142;
    pub const CTRL_GR_GET_CTX_BUFFER_INFO: u32 = 144;
    pub const CTRL_KGR_GET_CTX_BUFFER_PTES: u32 = 145;
    pub const CTRL_GPU_EVICT_CTX: u32 = 146;
    pub const CTRL_FB_GET_FS_INFO: u32 = 147;
    pub const CTRL_GRMGR_GET_GR_FS_INFO: u32 = 148;
    pub const CTRL_STOP_CHANNEL: u32 = 149;
    pub const CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB: u32 = 155;
    pub const GET_CONSOLIDATED_GR_STATIC_INFO: u32 = 156;
    pub const REGISTER_VIRTUAL_EVENT_BUFFER: u32 = 169;
    pub const CTRL_EVENT_BUFFER_UPDATE_GET: u32 = 170;
    pub const CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS: u32 = 175;
    pub const CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN: u32 = 186;
    pub const CTRL_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX: u32 = 187;
    pub const CTRL_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK: u32 = 189;
    pub const INVALIDATE_TLB: u32 = 200;
    pub const RM_API_CONTROL: u32 = 204;
    pub const GET_STATIC_DATA: u32 = 207;
    pub const CTRL_GPU_GET_INFO_V2: u32 = 209;
    pub const GET_BRAND_CAPS: u32 = 210;
    pub const CTRL_FIFO_VGPU_SWRUNLIST_SUBMIT: u32 = 230;
    pub const CTRL_FIFO_VGPU_SWRUNLIST_CHANNEL_UPDATE: u32 = 231;
}

/// RPC result codes from `rpc_headers.h:79-159`.
pub mod rpc_result {
    pub const SUCCESS: u32 = 0x0000_0000;
    pub const INVALID_ADDRESS: u32 = 0x0000_001e;
    pub const INVALID_ARGUMENT: u32 = 0x0000_001f;
    pub const INVALID_OBJECT_HANDLE: u32 = 0x0000_0033;
    pub const INVALID_PARAM_STRUCT: u32 = 0x0000_003a;
    pub const NOT_SUPPORTED: u32 = 0x0000_0056;
    pub const INVALID_STATE: u32 = 0x0000_002b;
    pub const GENERIC: u32 = 0x0000_ffff;
    pub const RPC_UNKNOWN_FUNCTION: u32 = 0xff10_0001;
    pub const RPC_INVALID_MESSAGE_FORMAT: u32 = 0xff10_0002;
    pub const RPC_API_CONTROL_NOT_SUPPORTED: u32 = 0xff10_0009;
    pub const RPC_PENDING: u32 = 0xffff_ffff;
}

/// Hardware / RM class IDs relevant to AD106 guest -> GA106 PF translation.
pub mod rm_class {
    pub const NV01_ROOT: u32 = 0x0000;
    pub const NV01_ROOT_CLIENT: u32 = 0x0041;
    pub const NV01_DEVICE_0: u32 = 0x0080;
    pub const NV20_SUBDEVICE_0: u32 = 0x2080;
    pub const FERMI_CONTEXT_SHARE_A: u32 = 0x9067;
    pub const FERMI_VASPACE_A: u32 = 0x90f1;
    pub const KEPLER_CHANNEL_GROUP_A: u32 = 0xa06c;
    pub const TURING_USERMODE_A: u32 = 0xc461;
    pub const AMPERE_USERMODE_A: u32 = 0xc561;
    pub const HOPPER_USERMODE_A: u32 = 0xc661;
    pub const AMPERE_CHANNEL_GPFIFO_A: u32 = 0xc56f;
    pub const HOPPER_CHANNEL_GPFIFO_A: u32 = 0xc86f;
    pub const AMPERE_B: u32 = 0xc797;
    pub const ADA_A: u32 = 0xc997;
    pub const AMPERE_COMPUTE_B: u32 = 0xc7c0;
    pub const ADA_COMPUTE_A: u32 = 0xc9c0;
    pub const AMPERE_DMA_COPY_B: u32 = 0xc7b5;
    pub const HOPPER_DMA_COPY_A: u32 = 0xc8b5;
}

/// Translates Ada/Hopper guest RM class IDs exposed by an `AD106` virtual chip ID
/// to the real `GA106` hardware classes on the physical PF.
pub const fn translate_guest_class_to_host(guest_class: u32) -> u32 {
    match guest_class {
        rm_class::ADA_A => rm_class::AMPERE_B,
        rm_class::ADA_COMPUTE_A => rm_class::AMPERE_COMPUTE_B,
        rm_class::HOPPER_DMA_COPY_A => rm_class::AMPERE_DMA_COPY_B,
        rm_class::HOPPER_USERMODE_A => rm_class::AMPERE_USERMODE_A,
        rm_class::HOPPER_CHANNEL_GPFIFO_A => rm_class::AMPERE_CHANNEL_GPFIFO_A,
        other => other,
    }
}

/// Inverse translation when reporting host classes back to an `AD106` guest.
pub const fn translate_host_class_to_guest(host_class: u32) -> u32 {
    match host_class {
        rm_class::AMPERE_B => rm_class::ADA_A,
        rm_class::AMPERE_COMPUTE_B => rm_class::ADA_COMPUTE_A,
        rm_class::AMPERE_DMA_COPY_B => rm_class::HOPPER_DMA_COPY_A,
        other => other,
    }
}

/// Aperture encoded in `VGPU_GSP_BUF_ADDR_V1_APERTURE` (`dev_vgpu.h:242-245`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VgpuBufAperture {
    Invalid = 0,
    Sysmem = 1,
    Fbmem = 2,
}

/// Size encoded in `VGPU_GSP_BUF_ADDR_V2_SIZE` (`dev_vgpu.h:246-250`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VgpuBufSize {
    Size4K = 0,
    Size128K = 1,
    Size2M = 2,
    Size8K = 3,
}

impl VgpuBufSize {
    pub const fn bytes(self) -> usize {
        match self {
            Self::Size4K => 4096,
            Self::Size128K => 128 * 1024,
            Self::Size2M => 2 * 1024 * 1024,
            Self::Size8K => 8 * 1024,
        }
    }
}

/// Decoded `VGPU_GSP_BUF_INFO` (`addr` + `bar2Offset`, 16 bytes) from `dev_vgpu.h:260-263`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VgpuGspBufAddr {
    pub raw_addr: u64,
    pub bar2_offset: u64,
}

impl VgpuGspBufAddr {
    pub const fn is_valid(self) -> bool {
        (self.raw_addr & 0x1) != 0
    }

    pub const fn aperture(self) -> VgpuBufAperture {
        match (self.raw_addr >> 1) & 0x3 {
            1 => VgpuBufAperture::Sysmem,
            2 => VgpuBufAperture::Fbmem,
            _ => VgpuBufAperture::Invalid,
        }
    }

    pub const fn size(self) -> VgpuBufSize {
        match (self.raw_addr >> 3) & 0x3 {
            0 => VgpuBufSize::Size4K,
            1 => VgpuBufSize::Size128K,
            2 => VgpuBufSize::Size2M,
            _ => VgpuBufSize::Size8K,
        }
    }

    pub const fn pfn(self) -> u64 {
        self.raw_addr >> 12
    }

    /// Guest physical address (GPA / IOVA) for `Sysmem`, or `None` if invalid.
    pub const fn gpa(self) -> Option<u64> {
        if self.is_valid() {
            Some(self.raw_addr & !0xfffu64)
        } else {
            None
        }
    }

    /// Constructs a `VGPU_GSP_BUF_INFO.addr` word matching `vgpuGspMakeBufferAddress` (`rpc.c:1283`).
    pub const fn encode_sysmem(gpa: u64, size: VgpuBufSize) -> u64 {
        let pfn = (gpa >> 12) << 12;
        pfn | 0x1 | ((VgpuBufAperture::Sysmem as u64) << 1) | ((size as u64) << 3)
    }
}

/// Decoded `VGPU_GSP_CTRL_BUF_V1` (`dev_vgpu.h:265-284`, 4096 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VgpuGspCtrlBuf {
    pub version: u32,
    pub request_id: u32,
    pub response_buf: VgpuGspBufAddr,
    pub msg_buf: VgpuGspBufAddr,
    pub shared_mem: VgpuGspBufAddr,
    pub event_buf: VgpuGspBufAddr,
    pub get_event_buf: u32,
    pub guest_ecc_status: u32,
    pub sysmem_bitmap_table_pfn: u64,
    pub guest_os_type: u32,
    pub requested_gsp_caps: u32,
    pub debug_buf: VgpuGspBufAddr,
}

impl VgpuGspCtrlBuf {
    pub fn decode(bytes: &[u8]) -> Result<Self, gsp_rpc::Error> {
        if bytes.len() < 0x7c {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        Ok(Self {
            version: rd_u32(bytes, 0x000),
            request_id: rd_u32(bytes, 0x004),
            response_buf: VgpuGspBufAddr {
                raw_addr: rd_u64(bytes, 0x008),
                bar2_offset: rd_u64(bytes, 0x010),
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: rd_u64(bytes, 0x018),
                bar2_offset: rd_u64(bytes, 0x020),
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: rd_u64(bytes, 0x028),
                bar2_offset: rd_u64(bytes, 0x030),
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: rd_u64(bytes, 0x038),
                bar2_offset: rd_u64(bytes, 0x040),
            },
            get_event_buf: rd_u32(bytes, 0x048),
            guest_ecc_status: rd_u32(bytes, 0x04c),
            sysmem_bitmap_table_pfn: rd_u64(bytes, 0x050),
            guest_os_type: rd_u32(bytes, 0x058),
            requested_gsp_caps: rd_u32(bytes, 0x05c),
            debug_buf: VgpuGspBufAddr {
                raw_addr: rd_u64(bytes, 0x060),
                bar2_offset: rd_u64(bytes, 0x068),
            },
        })
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<(), gsp_rpc::Error> {
        if out.len() < 0x7c {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        zero_bytes(out);
        wr_u32(out, 0x000, self.version);
        wr_u32(out, 0x004, self.request_id);
        wr_u64(out, 0x008, self.response_buf.raw_addr);
        wr_u64(out, 0x010, self.response_buf.bar2_offset);
        wr_u64(out, 0x018, self.msg_buf.raw_addr);
        wr_u64(out, 0x020, self.msg_buf.bar2_offset);
        wr_u64(out, 0x028, self.shared_mem.raw_addr);
        wr_u64(out, 0x030, self.shared_mem.bar2_offset);
        wr_u64(out, 0x038, self.event_buf.raw_addr);
        wr_u64(out, 0x040, self.event_buf.bar2_offset);
        wr_u32(out, 0x048, self.get_event_buf);
        wr_u32(out, 0x04c, self.guest_ecc_status);
        wr_u64(out, 0x050, self.sysmem_bitmap_table_pfn);
        wr_u32(out, 0x058, self.guest_os_type);
        wr_u32(out, 0x05c, self.requested_gsp_caps);
        wr_u64(out, 0x060, self.debug_buf.raw_addr);
        wr_u64(out, 0x068, self.debug_buf.bar2_offset);
        Ok(())
    }
}

/// `VGPU_EVENT_BUF_ENTRY` (`dev_vgpu.h:160-186`, 40 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VgpuEventBufEntry {
    pub h_client: u32,
    pub h_object: u32,
    pub notify_index: u32,
    pub flags: u32,
    pub timestamp_lo: u32,
    pub timestamp_hi: u32,
    pub info32: u32,
    pub info16: u32,
    pub status: u32,
    pub rc_chid: u32,
}

impl VgpuEventBufEntry {
    pub const WIRE_BYTES: usize = 40;

    pub fn encode(&self, out: &mut [u8]) -> Result<(), gsp_rpc::Error> {
        if out.len() < Self::WIRE_BYTES {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        wr_u32(out, 0x00, self.h_client);
        wr_u32(out, 0x04, self.h_object);
        wr_u32(out, 0x08, self.notify_index);
        wr_u32(out, 0x0c, self.flags);
        wr_u32(out, 0x10, self.timestamp_lo);
        wr_u32(out, 0x14, self.timestamp_hi);
        wr_u32(out, 0x18, self.info32);
        wr_u32(out, 0x1c, self.info16);
        wr_u32(out, 0x20, self.status);
        wr_u32(out, 0x24, self.rc_chid);
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, gsp_rpc::Error> {
        if bytes.len() < Self::WIRE_BYTES {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        Ok(Self {
            h_client: rd_u32(bytes, 0x00),
            h_object: rd_u32(bytes, 0x04),
            notify_index: rd_u32(bytes, 0x08),
            flags: rd_u32(bytes, 0x0c),
            timestamp_lo: rd_u32(bytes, 0x10),
            timestamp_hi: rd_u32(bytes, 0x14),
            info32: rd_u32(bytes, 0x18),
            info16: rd_u32(bytes, 0x1c),
            status: rd_u32(bytes, 0x20),
            rc_chid: rd_u32(bytes, 0x24),
        })
    }
}

/// Decoded/encoded `VGPU_GSP_RESPONSE_BUF_V1` (`dev_vgpu.h:310-323`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VgpuGspResponseBuf {
    pub response_id: u32,
    pub put_event_buf: u32,
    pub host_ecc_status: u32,
    pub usm_type: u32,
    /// `0` selects raw 32-byte `"VRPC"` (`rpc_message_header_v`) at `msgBuf + 0` with no MCTP wrapping.
    pub enabled_gsp_caps: u32,
    pub put_save_hibernate_buf: u32,
    pub get_restore_hibernate_buf: u32,
    pub is_more_hibernate_data_save: u32,
    pub covsan_info: u32,
}

impl VgpuGspResponseBuf {
    pub const WIRE_HEADER_BYTES: usize = 0x24;

    pub fn encode_header(&self, out: &mut [u8]) -> Result<(), gsp_rpc::Error> {
        if out.len() < Self::WIRE_HEADER_BYTES {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        wr_u32(out, 0x00, self.response_id);
        wr_u32(out, 0x04, self.put_event_buf);
        wr_u32(out, 0x08, self.host_ecc_status);
        wr_u32(out, 0x0c, self.usm_type);
        wr_u32(out, 0x10, self.enabled_gsp_caps);
        wr_u32(out, 0x14, self.put_save_hibernate_buf);
        wr_u32(out, 0x18, self.get_restore_hibernate_buf);
        wr_u32(out, 0x1c, self.is_more_hibernate_data_save);
        wr_u32(out, 0x20, self.covsan_info);
        Ok(())
    }

    pub fn decode_header(bytes: &[u8]) -> Result<Self, gsp_rpc::Error> {
        if bytes.len() < Self::WIRE_HEADER_BYTES {
            return Err(gsp_rpc::Error::BufferTooSmall);
        }
        Ok(Self {
            response_id: rd_u32(bytes, 0x00),
            put_event_buf: rd_u32(bytes, 0x04),
            host_ecc_status: rd_u32(bytes, 0x08),
            usm_type: rd_u32(bytes, 0x0c),
            enabled_gsp_caps: rd_u32(bytes, 0x10),
            put_save_hibernate_buf: rd_u32(bytes, 0x14),
            get_restore_hibernate_buf: rd_u32(bytes, 0x18),
            is_more_hibernate_data_save: rd_u32(bytes, 0x1c),
            covsan_info: rd_u32(bytes, 0x20),
        })
    }
}

/// Static GPU capability profile returned to the vGPU guest via `GET_GSP_STATIC_INFO`,
/// `GET_STATIC_DATA`, and `GET_CONSOLIDATED_GR_STATIC_INFO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VgpuStaticProfile {
    pub boot0: u32,
    pub boot1: u32,
    pub boot42: u32,
    pub vram_bytes: u64,
    pub bar1_size_bytes: u64,
    pub fb_bus_width: u32,
    pub fbp_mask: u32,
    pub l2_cache_bytes: u32,
    pub sm_version: u32,
    pub max_warps_per_sm: u32,
    pub max_threads_per_warp: u32,
    pub max_sp_per_sm: u32,
    pub shader_pipe_count: u32,
    pub gpc_count: u32,
    pub tpc_per_gpc: u32,
    pub sm_per_tpc: u32,
    pub rt_core_count: u32,
    pub tensor_core_count: u32,
    pub gpu_core_count: u32,
    pub internal_client: u32,
    pub internal_device: u32,
    pub internal_subdevice: u32,
    pub name: [u8; 64],
}

impl VgpuStaticProfile {
    /// Default profile for an RTX 3060 (GA106, SM86) exposed as an AD106 VF
    /// (`NV_PMC_BOOT_42 = 0x196000a1`) so guest RM activates `VGPU_GSP_CTRL_BUF_V1`
    /// while UMDs (`nvidia-3d` / Vulkan / CUDA) compile shaders for real SM86 hardware.
    pub const fn ga106_vgpu(vram_bytes: u64, boot42_override: Option<u32>) -> Self {
        let boot42 = match boot42_override {
            Some(v) if v != 0 => v,
            _ => DEFAULT_VGPU_BOOT42_AD106,
        };
        let mut name = [0u8; 64];
        let label = b"NVIDIA GeForce RTX 3060 vGPU (GA106)";
        let mut i = 0;
        while i < label.len() {
            name[i] = label[i];
            i += 1;
        }
        Self {
            boot0: boot42,
            boot1: NV_PMC_BOOT_1_VGPU_VF,
            boot42,
            vram_bytes: if vram_bytes == 0 {
                256 * 1024 * 1024
            } else {
                vram_bytes
            },
            bar1_size_bytes: 256 * 1024 * 1024,
            fb_bus_width: 192,
            fbp_mask: 0x7,
            l2_cache_bytes: 3 * 1024 * 1024,
            sm_version: SM_VERSION_8_6,
            max_warps_per_sm: 48,
            max_threads_per_warp: 32,
            max_sp_per_sm: 128,
            shader_pipe_count: 28,
            gpc_count: 3,
            tpc_per_gpc: 5,
            sm_per_tpc: 2,
            rt_core_count: 28,
            tensor_core_count: 112,
            gpu_core_count: 3584,
            internal_client: 0xc1d0_0001,
            internal_device: 0x0080_0001,
            internal_subdevice: 0x2080_0001,
            name,
        }
    }

    /// Overrides the reported VF BAR1 aperture size (bytes) from host `pci_resource_len(pdev, 1)`.
    pub const fn with_bar1_size(mut self, bar1_size_bytes: u64) -> Self {
        if bar1_size_bytes != 0 {
            self.bar1_size_bytes = bar1_size_bytes;
        }
        self
    }

    /// Writes `NV2080_CTRL_INTERNAL_STATIC_GR_GET_INFO_PARAMS_v2E_06` (`8 * 63 * 8 = 4032` bytes)
    /// into a slice at `offset..offset+size`, populating engine 0's `infoList`.
    pub fn read_consolidated_gr_info(&self, offset: u32, out: &mut [u8]) -> usize {
        // Each GR info entry is (index: u32, data: u32) = 8 bytes; index = slot number 0..63.
        // Slot 0x0c = NV0080_CTRL_GR_INFO_INDEX_SM_VERSION.
        const ENTRIES_PER_ENG: usize = 63;
        const ENG_BYTES: usize = ENTRIES_PER_ENG * 8;
        const TOTAL_GR_INFO_BYTES: usize = 8 * ENG_BYTES; // 4032

        let mut i = 0usize;
        while i < out.len() {
            let pos = (offset as usize).saturating_add(i);
            let byte = if pos < ENG_BYTES {
                let entry_idx = pos / 8;
                let word_off = pos % 8;
                let val = if word_off < 4 {
                    entry_idx as u32
                } else {
                    match entry_idx as u32 {
                        0x03 => 256, // BUFFER_ALIGNMENT
                        0x04 => 256, // SWIZZLE_ALIGNMENT
                        0x07 => self.shader_pipe_count,
                        0x0a => 4,     // SM_REG_BANK_COUNT
                        0x0b => 65536, // SM_REG_BANK_REG_COUNT
                        0x0c => self.sm_version,
                        0x0d => self.max_warps_per_sm,
                        0x0e => self.max_threads_per_warp,
                        0x13 => self.max_sp_per_sm,
                        0x14 => self.gpc_count,
                        0x15 => 3, // LITTER_NUM_FBPS
                        0x17 => self.tpc_per_gpc,
                        0x1d => self.gpu_core_count,
                        0x20 => self.sm_per_tpc,
                        0x22 => self.rt_core_count,
                        0x23 => self.tensor_core_count,
                        0x24 => 1, // LITTER_NUM_GRS
                        _ => 0,
                    }
                };
                (val >> ((word_off % 4) * 8)) as u8
            } else if pos < TOTAL_GR_INFO_BYTES {
                let in_eng = pos % ENG_BYTES;
                let entry_idx = in_eng / 8;
                let word_off = in_eng % 8;
                if word_off < 4 {
                    ((entry_idx as u32) >> (word_off * 8)) as u8
                } else {
                    0
                }
            } else {
                0
            };
            out[i] = byte;
            i += 1;
        }
        out.len()
    }
}

/// Errno (`-EADDRNOTAVAIL`) returned when a deferred RAMFC USERD follow determines that a
/// channel's moved USERD is invalid (`userd_lost`). The channel stays fenced until channel
/// teardown while the mediator rewrites the saved `SUCCESS` control reply to
/// [`rpc_result::INVALID_ADDRESS`] and delivers that definitive result to the guest without
/// resending the control.
pub const CONTROL_PUBLICATION_INVALID_ADDRESS: i32 = -99;

/// Host backend implemented by either a mock (unit tests), `ControlNode` fallback,
/// or live PF `GspRpcSession` + VFIO DMA (`vgpu_ffi.rs`).
pub trait VgpuHostBackend {
    type SetupResponse;
    fn prepare_setup_response(&mut self, gpa: u64, len: usize) -> Result<Self::SetupResponse, i32>;
    fn finish_setup_response(&mut self, prepared: Self::SetupResponse, response: Option<&[u8]>);
    fn read_guest_mem(&mut self, gpa: u64, dst: &mut [u8]) -> Result<(), i32>;
    fn write_guest_mem(&mut self, gpa: u64, src: &[u8]) -> Result<(), i32>;
    fn read_guest_fbmem(&mut self, _bar2_off: u64, _dst: &mut [u8]) -> Result<(), i32> {
        Err(-19)
    }
    fn write_guest_fbmem(&mut self, _bar2_off: u64, _src: &[u8]) -> Result<(), i32> {
        Err(-19)
    }
    fn hw_bar0_read32(&mut self, _offset: u64) -> Result<Option<u32>, i32> {
        Ok(None)
    }
    fn hw_bar0_write32(&mut self, _offset: u64, _val: u32) -> Result<(), i32> {
        Ok(())
    }
    fn inject_irq(&mut self, vector: u32);

    /// Called when a VF session is being retired (entering teardown or replaced by a new setup
    /// handshake) so the host backend cleanup owner can reclaim or reconcile VF-owned host RM/DMA
    /// state, including any completed backend operation whose RPC reply could not be delivered
    /// before retirement (`had_unpublished_reply == true`).
    fn on_session_retire(&mut self, _gfid: u32, _had_unpublished_reply: bool) -> Result<(), i32> {
        Ok(())
    }

    fn set_guest_system_info(&mut self, _vgx_major: u32, _vgx_minor: u32, _os_type: u32) -> u32 {
        rpc_result::SUCCESS
    }

    fn set_guest_system_info_ext(
        &mut self,
        _domain: u32,
        _bus: u16,
        _device: u16,
        _grid_build_csp: u32,
        _clk_enum_style: u32,
    ) -> u32 {
        rpc_result::SUCCESS
    }

    fn get_static_data(
        &mut self,
        _profile: &VgpuStaticProfile,
        _offset: u32,
        _out: &mut [u8],
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn get_consolidated_gr_static_info(
        &mut self,
        profile: &VgpuStaticProfile,
        offset: u32,
        out: &mut [u8],
    ) -> u32 {
        profile.read_consolidated_gr_info(offset, out);
        rpc_result::SUCCESS
    }

    fn get_gsp_static_info(&mut self, _profile: &VgpuStaticProfile, _out: &mut [u8]) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn rm_alloc(
        &mut self,
        client: u32,
        parent: u32,
        object: u32,
        host_class: u32,
        params: &mut [u8],
    ) -> u32;

    fn rm_free(&mut self, client: u32, parent: u32, object: u32) -> u32;

    fn rm_control(&mut self, client: u32, object: u32, cmd: u32, params: &mut [u8]) -> u32;

    /// Whether the PF still holds a control publication for this VF; its own latch is the only record.
    fn control_publication_pending(&self) -> bool {
        false
    }

    /// Whether the PF still holds an unpublished channel control (excluding any page-directory
    /// hold) for this VF. Defaults to [`Self::control_publication_pending`] for backends that do
    /// not separate channel publications from page-directory holds.
    fn channel_publication_pending(&self) -> bool {
        self.control_publication_pending()
    }

    /// Completes the PF's pending control publication. Success means the PF cleared its latch.
    /// Fails closed with `-EOPNOTSUPP` (`-95`) if a backend reports a pending publication without
    /// implementing completion.
    fn complete_control_publication(&mut self) -> Result<(), i32> {
        if self.control_publication_pending() {
            Err(-95)
        } else {
            Ok(())
        }
    }

    /// Consumes a terminal `INVALID_ADDRESS` result preserved by the PF when channel cleanup
    /// cleared a pending channel publication whose USERD had already been discovered invalid.
    fn take_retired_control_publication_invalid_address(&mut self) -> bool {
        false
    }

    fn rm_dup_object(
        &mut self,
        client: u32,
        parent: u32,
        object: u32,
        client_src: u32,
        object_src: u32,
        flags: u32,
    ) -> u32;

    #[allow(clippy::too_many_arguments)]
    fn rm_map_memory_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _dma: u32,
        _memory: u32,
        _offset: u64,
        _length: u64,
        _flags: u32,
        _kind_override: u32,
        _dma_offset: &mut u64,
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    #[allow(clippy::too_many_arguments)]
    fn rm_unmap_memory_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _dma: u32,
        _memory: u32,
        _flags: u32,
        _dma_offset: u64,
        _size: u64,
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_memory(
        &mut self,
        _client: u32,
        _device: u32,
        _memory: u32,
        _host_class: u32,
        _flags: u32,
        _pte_adjust: u32,
        _format: u32,
        _length: u64,
        _page_count: u32,
        _page_granularity: u32,
        _numa_node: i32,
        _idr: u32,
        _pte_bytes: &[u8],
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn rm_map_memory(&mut self, _payload: &mut [u8]) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn rm_unmap_memory(&mut self, _payload: &mut [u8]) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn rm_idle_channels(&mut self, _payload: &[u8]) -> u32 {
        rpc_result::SUCCESS
    }

    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_channel_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _channel: u32,
        _host_class: u32,
        _flags: u32,
        _params_v1f_04: &mut [u8],
        _chid_out: &mut u32,
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn update_bar_pde(
        &mut self,
        _bar_type: u32,
        _entry_value: u64,
        _entry_level_shift: u64,
    ) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn set_sema_mem_validation_state(&mut self, _payload: &[u8]) -> u32 {
        rpc_result::SUCCESS
    }

    fn unloading_guest_driver(&mut self, _in_pm: bool, _gc6: bool, _new_level: u32) -> u32 {
        rpc_result::SUCCESS
    }

    fn invalidate_tlb(&mut self, _pdb_gpa: u64, _reg_val: u32) -> u32 {
        rpc_result::NOT_SUPPORTED
    }

    fn vgpu_hws_command(&mut self, _header: u32, _payload: u32) -> u32 {
        rpc_result::SUCCESS
    }
}

/// Statistics tracked per VF session for diagnostics & unit tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VgpuSessionStats {
    pub setup_handshakes: u32,
    pub rpc_calls: u32,
    pub rpc_errors: u32,
    pub irqs_injected: u32,
    pub last_rpc_function: u32,
    pub last_rpc_sequence: u32,
    pub last_rpc_result: u32,
    pub class_translations: u32,
}

/// The replies the mediator still owes the guest, each kept under its own request ID until the guest has it: the
/// saved reply of the last dispatched request, FREEs executed while that reply waits for publication, and the error
/// replies to newer requests refused unadmitted. A retry of any of them is answered from its own entry, and no
/// entry's retry or refusal touches another. An entry goes when its own acknowledgment completes, when the guest
/// acknowledges a newer one, or when a newer request is admitted, each of which shows the guest moved on from it.
/// A request whose reply the queue cannot keep is refused before anything is written, so no owed reply is replaced.
#[derive(Clone, Copy)]
struct RpcReplies {
    owed: [Option<OwedReply>; RPC_OWED_REPLIES],
    short_errors: [[u8; SHORT_ERROR_INLINE_BYTES]; RPC_OWED_REPLIES],
    next_age: u64,
}

/// One owed reply and the order in which it was recorded.
#[derive(Clone, Copy)]
struct OwedReply {
    reply: PendingRpcReply,
    body: ReplyBody,
    age: u64,
}

const SHORT_ERROR_INLINE_BYTES: usize = RPC_HEADER_BYTES + 0x28 + 32;

/// Where an owed reply's bytes live: a dispatched reply and an executed FREE keep their whole frame, an error reply is
/// its header alone. Only a saved reply waits for a control publication: a FREE publishes nothing, and neither does a
/// page-directory recovery control, so their replies go at once whatever publication is still pending, which keeps
/// fencing the next request's admission. A recovery reply is never the saved reply, so acknowledging it keeps the
/// older saved reply owed.
#[derive(Clone, Copy)]
enum ReplyBody {
    Saved(usize),
    Free(usize),
    Recovery(usize),
    Error([u8; RPC_HEADER_BYTES]),
    ShortError,
    FrameError(usize),
}

impl ReplyBody {
    /// The reply to a request the dispatcher ran in `frame`; `recovery` marks a page-directory control.
    const fn dispatched(function: u32, frame: usize, recovery: bool) -> Self {
        if function == vgpu_func::FREE {
            Self::Free(frame)
        } else if recovery {
            Self::Recovery(frame)
        } else {
            Self::Saved(frame)
        }
    }

    const fn frame(&self) -> Option<usize> {
        match *self {
            Self::Saved(frame)
            | Self::Free(frame)
            | Self::Recovery(frame)
            | Self::FrameError(frame) => Some(frame),
            Self::Error(_) | Self::ShortError => None,
        }
    }
}

impl RpcReplies {
    const NONE: Self = Self {
        owed: [None; RPC_OWED_REPLIES],
        short_errors: [[0u8; SHORT_ERROR_INLINE_BYTES]; RPC_OWED_REPLIES],
        next_age: 0,
    };

    fn pending(&self) -> bool {
        self.owed.iter().any(Option::is_some)
    }

    fn has_room(&self) -> bool {
        self.owed.iter().any(Option::is_none)
    }

    /// Drops every owed reply by its tag alone, so the entries' payloads are never filled; true if any was owed.
    fn clear(&mut self) -> bool {
        self.drop_where(|_| true)
    }

    /// Drops the entries `abandoned` selects; true if any was owed.
    fn drop_where(&mut self, abandoned: impl Fn(&OwedReply) -> bool) -> bool {
        let mut dropped = false;
        for slot in &mut self.owed {
            if slot.as_ref().is_some_and(&abandoned) {
                *slot = None;
                dropped = true;
            }
        }
        dropped
    }

    fn insert(
        &mut self,
        reply: PendingRpcReply,
        body: ReplyBody,
        inline: Option<&[u8]>,
    ) -> Result<usize, i32> {
        let slot = self.owed.iter().position(Option::is_none).ok_or(-16)?;
        if let Some(bytes) = inline {
            crate::le::idx::copy(&mut self.short_errors[slot][..bytes.len()], bytes);
        }
        self.owed[slot] = Some(OwedReply {
            reply,
            body,
            age: self.next_age,
        });
        self.next_age += 1;
        Ok(slot)
    }
    /// Records a reply, or refuses it when the queue is full.
    fn record(&mut self, reply: PendingRpcReply, body: ReplyBody) -> Result<usize, i32> {
        self.insert(reply, body, None)
    }
    /// Records a bounded inline error reply directly into the slot's parallel buffer, or refuses it when full.
    fn record_short_error(&mut self, reply: PendingRpcReply, bytes: &[u8]) -> Result<usize, i32> {
        if bytes.len() > SHORT_ERROR_INLINE_BYTES || reply.reply_len != bytes.len() {
            return Err(-22);
        }
        self.insert(reply, ReplyBody::ShortError, Some(bytes))
    }

    /// The reply in `slot` was delivered to the guest: it goes, and so does every reply recorded before it, except
    /// that a `FREE`, a page-directory recovery control or an unadmitted error reply runs behind a saved reply while
    /// that reply waits for publication,
    /// so acknowledging it leaves the older `Saved` reply intact. True if any older reply was still owed and dropped
    /// (which the caller records as abandoned).
    fn acknowledged(&mut self, slot: usize) -> bool {
        let Some((age, preserve_saved)) = self
            .owed
            .get(slot)
            .and_then(Option::as_ref)
            .map(|o| (o.age, !matches!(o.body, ReplyBody::Saved(_))))
        else {
            return false;
        };
        self.owed[slot] = None;
        self.drop_where(|o| {
            o.age < age && !(preserve_saved && matches!(o.body, ReplyBody::Saved(_)))
        })
    }

    fn find(&self, request_id: u32) -> Option<usize> {
        self.owed
            .iter()
            .position(|o| o.as_ref().is_some_and(|o| o.reply.request_id == request_id))
    }

    fn saved(&self) -> Option<usize> {
        self.owed.iter().position(|o| {
            o.as_ref()
                .is_some_and(|o| matches!(o.body, ReplyBody::Saved(_)))
        })
    }

    /// Whether an owed reply holds `frame`.
    fn holds(&self, frame: usize) -> bool {
        self.owed
            .iter()
            .any(|o| o.as_ref().is_some_and(|o| o.body.frame() == Some(frame)))
    }

    fn spare_frames(&self) -> impl Iterator<Item = usize> + '_ {
        (0..RPC_FRAMES).filter(|&frame| !self.holds(frame))
    }
}

/// The session's request frames. Each owed reply that keeps its frame (the saved reply, and each FREE executed behind
/// it) holds its own, as a partly read continuation does, and a request is read only into a frame none of them holds,
/// its continuation records into the continuation's: with none spare, a new request waits (`-16`) until the guest has
/// one of those replies or completes the continuation, while a retry of any of them is still answered.
const RPC_FRAMES: usize = 3;

/// The replies owed at once: the saved reply, a recorded FREE, and error replies to the requests refused after them.
const RPC_OWED_REPLIES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingRpcReply {
    request_id: u32,
    reply_len: usize,
    stat_func: u32,
    stat_seq: u32,
    status: u32,
}

/// `NVOS00_PARAMETERS_v03_00`, a FREE's payload: hRoot, hObjectParent, hObjectOld, status.
const FREE_PARAMS_BYTES: usize = 16;

/// A single request frame the mediator reads whole: at least its header, within the negotiated `msgBuf` and the
/// largest frame.
const fn frame_len_valid(len: usize, msg_buf_bytes: usize) -> bool {
    len >= RPC_HEADER_BYTES && len <= msg_buf_bytes && len <= VGPU_MAX_RPC_FRAME_BYTES
}

/// A FREE frame carries its parameters; trailing bytes past them are allowed, as the dispatcher allows them.
const fn free_frame_valid(len: usize, msg_buf_bytes: usize) -> bool {
    frame_len_valid(len, msg_buf_bytes) && len - RPC_HEADER_BYTES >= FREE_PARAMS_BYTES
}

/// Whether `function` is a recognized vGPU RPC function handled by `dispatch_vrpc`.
const fn is_known_rpc_function(function: u32) -> bool {
    matches!(
        function,
        vgpu_func::NOP
            | vgpu_func::SET_GUEST_SYSTEM_INFO
            | vgpu_func::SET_GUEST_SYSTEM_INFO_EXT
            | vgpu_func::GET_STATIC_DATA
            | vgpu_func::GET_CONSOLIDATED_GR_STATIC_INFO
            | vgpu_func::GET_GSP_STATIC_INFO
            | vgpu_func::GET_STATIC_INFO
            | vgpu_func::GET_STATIC_INFO2
            | vgpu_func::GET_STATIC_PSTATE_INFO
            | vgpu_func::ALLOC_ROOT
            | vgpu_func::ALLOC_SHARE_DEVICE
            | vgpu_func::ALLOC_SUBDEVICE
            | vgpu_func::ALLOC_OBJECT
            | vgpu_func::ALLOC_EVENT
            | vgpu_func::GSP_RM_ALLOC
            | vgpu_func::FREE
            | vgpu_func::DUP_OBJECT
            | vgpu_func::GSP_RM_CONTROL
            | vgpu_func::RM_API_CONTROL
            | vgpu_func::UPDATE_BAR_PDE
            | vgpu_func::SET_SEMA_MEM_VALIDATION_STATE
            | vgpu_func::MAP_MEMORY_DMA
            | vgpu_func::UNMAP_MEMORY_DMA
            | vgpu_func::ALLOC_MEMORY
            | vgpu_func::MAP_MEMORY
            | vgpu_func::UNMAP_MEMORY
            | vgpu_func::IDLE_CHANNELS
            | vgpu_func::ALLOC_CHANNEL_DMA
            | vgpu_func::GET_BRAND_CAPS
            | vgpu_func::CTRL_GPFIFO_SCHEDULE
            | vgpu_func::CTRL_GPU_GET_INFO_V2
            | vgpu_func::CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN
            | vgpu_func::CTRL_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX
            | vgpu_func::CTRL_PREEMPT
            | vgpu_func::CTRL_GPU_PROMOTE_CTX
            | vgpu_func::CTRL_GPU_INITIALIZE_CTX
            | vgpu_func::CTRL_GPU_EVICT_CTX
            | vgpu_func::CTRL_FB_GET_INFO_V2
            | vgpu_func::CTRL_GR_GET_CTX_BUFFER_INFO
            | vgpu_func::CTRL_KGR_GET_CTX_BUFFER_PTES
            | vgpu_func::CTRL_FB_GET_FS_INFO
            | vgpu_func::CTRL_GRMGR_GET_GR_FS_INFO
            | vgpu_func::CTRL_GET_CE_PCE_MASK
            | vgpu_func::CTRL_GET_ZBC_CLEAR_TABLE
            | vgpu_func::CTRL_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK
            | vgpu_func::CTRL_MC_SERVICE_INTERRUPTS
            | vgpu_func::CTRL_VASPACE_COPY_SERVER_RESERVED_PDES
            | vgpu_func::CTRL_DMA_SET_DEFAULT_VASPACE
            | vgpu_func::CTRL_STOP_CHANNEL
            | vgpu_func::CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB
            | vgpu_func::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS
            | vgpu_func::SET_PAGE_DIRECTORY
            | vgpu_func::UNSET_PAGE_DIRECTORY
            | vgpu_func::LOG
            | vgpu_func::ALLOC_VIDMEM
            | vgpu_func::ALLOC_VIRTMEM
            | vgpu_func::ALLOC_CTX_DMA
            | vgpu_func::DMA_CONTROL
            | vgpu_func::DMA_FILL_PTE_MEM
            | vgpu_func::UPDATE_PDE_2
            | vgpu_func::UPDATE_GPU_PDES
            | vgpu_func::REGISTER_VIRTUAL_EVENT_BUFFER
            | vgpu_func::CTRL_EVENT_BUFFER_UPDATE_GET
            | vgpu_func::CTRL_FIFO_VGPU_SWRUNLIST_SUBMIT
            | vgpu_func::CTRL_FIFO_VGPU_SWRUNLIST_CHANNEL_UPDATE
            | vgpu_func::INVALIDATE_TLB
            | vgpu_func::UNLOADING_GUEST_DRIVER
    )
}

/// Minimum payload bytes required by `dispatch_vrpc` for `function`.
const fn min_payload_bytes(function: u32) -> usize {
    match function {
        vgpu_func::GET_BRAND_CAPS => 4,
        vgpu_func::SET_GUEST_SYSTEM_INFO
        | vgpu_func::GET_STATIC_DATA
        | vgpu_func::GET_CONSOLIDATED_GR_STATIC_INFO
        | vgpu_func::ALLOC_ROOT
        | vgpu_func::CTRL_GPU_GET_INFO_V2
        | vgpu_func::CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN
        | vgpu_func::CTRL_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX
        | vgpu_func::CTRL_PREEMPT
        | vgpu_func::CTRL_GPU_PROMOTE_CTX
        | vgpu_func::CTRL_GPU_INITIALIZE_CTX
        | vgpu_func::CTRL_GPU_EVICT_CTX
        | vgpu_func::CTRL_FB_GET_INFO_V2
        | vgpu_func::CTRL_GR_GET_CTX_BUFFER_INFO
        | vgpu_func::CTRL_KGR_GET_CTX_BUFFER_PTES
        | vgpu_func::CTRL_FB_GET_FS_INFO
        | vgpu_func::CTRL_GRMGR_GET_GR_FS_INFO
        | vgpu_func::CTRL_GET_CE_PCE_MASK
        | vgpu_func::CTRL_GET_ZBC_CLEAR_TABLE
        | vgpu_func::CTRL_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK
        | vgpu_func::CTRL_MC_SERVICE_INTERRUPTS
        | vgpu_func::CTRL_VASPACE_COPY_SERVER_RESERVED_PDES
        | vgpu_func::CTRL_DMA_SET_DEFAULT_VASPACE
        | vgpu_func::CTRL_STOP_CHANNEL
        | vgpu_func::CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB => 8,
        vgpu_func::INVALIDATE_TLB => 12,
        vgpu_func::CTRL_GPFIFO_SCHEDULE => 0x0d,
        vgpu_func::ALLOC_SHARE_DEVICE | vgpu_func::UNSET_PAGE_DIRECTORY => 0x10,
        vgpu_func::FREE => FREE_PARAMS_BYTES,
        vgpu_func::ALLOC_OBJECT | vgpu_func::UPDATE_BAR_PDE => 24,
        vgpu_func::DUP_OBJECT | vgpu_func::ALLOC_EVENT => 28,
        vgpu_func::GSP_RM_ALLOC | vgpu_func::RM_API_CONTROL => 0x20,
        vgpu_func::ALLOC_SUBDEVICE => 36,
        vgpu_func::GSP_RM_CONTROL => 0x28,
        vgpu_func::UNMAP_MEMORY_DMA => 0x2c,
        vgpu_func::SET_PAGE_DIRECTORY => 0x30,
        vgpu_func::MAP_MEMORY_DMA => 0x38,
        vgpu_func::ALLOC_MEMORY => 0x3c,
        vgpu_func::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS => 8 + 0x54,
        vgpu_func::ALLOC_CHANNEL_DMA => 0xf4,
        vgpu_func::SET_GUEST_SYSTEM_INFO_EXT => 0x10c,
        _ => 0,
    }
}

/// A request frame the dispatcher admits: its length is within bounds and carries at least the
/// minimum payload required by `dispatch_vrpc`, so a short/malformed frame is refused unadmitted
/// instead of superseding the owed replies before the dispatcher rejects it.
const fn request_frame_valid(function: u32, len: usize, msg_buf_bytes: usize) -> bool {
    frame_len_valid(len, msg_buf_bytes) && len - RPC_HEADER_BYTES >= min_payload_bytes(function)
}

/// True when the declared length at `off` is larger than the bytes `payload` holds after `hdr`.
/// Shared by `pre_admit_payload_error` and `dispatch_vrpc` so the bound is written once.
fn declared_overruns(payload: &[u8], off: usize, hdr: usize) -> bool {
    (rd_u32(payload, off) as usize) > payload.len().saturating_sub(hdr)
}

const fn promote_fault_method_buffers_entries_valid(num_entries: u32) -> bool {
    num_entries <= 2
}

/// Validates function-specific payload invariants before request admission so malformed requests
/// return a definite header-only error reply without superseding owed replies or invoking the host
/// backend.
fn pre_admit_payload_error(function: u32, payload: &[u8]) -> Option<u32> {
    match function {
        vgpu_func::ALLOC_OBJECT if payload.len() >= 24 => {
            declared_overruns(payload, 0x10, 24).then_some(rpc_result::RPC_INVALID_MESSAGE_FORMAT)
        }
        vgpu_func::GSP_RM_CONTROL if payload.len() >= 0x28 => {
            declared_overruns(payload, 0x10, 0x28).then_some(rpc_result::RPC_INVALID_MESSAGE_FORMAT)
        }
        vgpu_func::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS if payload.len() >= 8 + 0x54 => {
            (!promote_fault_method_buffers_entries_valid(rd_u32(payload, 8 + 0x50)))
                .then_some(rpc_result::INVALID_ARGUMENT)
        }
        vgpu_func::IDLE_CHANNELS => {
            let malformed =
                payload.len() < 12 || (rd_u32(payload, 8) as usize) > (payload.len() - 12) / 12;
            malformed.then_some(rpc_result::INVALID_ARGUMENT)
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct PendingSetup(u64, u64, VgpuGspCtrlBuf, u64);

/// Per-VF vGPU-GSP mediator state machine (`VGPU_GSP_CTRL_BUF_V1` v2 + raw `"VRPC"`).
pub struct VgpuSession {
    pub profile: VgpuStaticProfile,
    pub gfid: u32,
    pub scratch: [u32; bar0_reg::VF_MAILBOX_SCRATCH_COUNT],
    pub bar1_block: u32,
    pub bar2_block: u32,
    pub intr_top_en: u32,
    pub intr_leaf_en: [u32; 8],
    pub intr_leaf_pending: [u32; 8],
    pub mmu_fault_lo: [u32; 2],
    pub mmu_fault_hi: [u32; 2],
    pub mmu_fault_get: [u32; 2],
    pub mmu_fault_put: [u32; 2],
    pub mmu_fault_size: [u32; 2],
    pub mmu_invalidate_pdb: u32,
    pub mmu_invalidate_upper_pdb: u32,
    pub ctrl_buf_gpa: Option<u64>,
    pub response_buf_gpa: Option<u64>,
    pub msg_buf_gpa: Option<u64>,
    pub msg_buf_aperture: VgpuBufAperture,
    pub msg_buf_bar2_offset: u64,
    pub msg_buf_bytes: usize,
    pub shared_mem_gpa: Option<u64>,
    pub shared_mem_aperture: VgpuBufAperture,
    pub shared_mem_bar2_offset: u64,
    pub shared_mem_bytes: usize,
    pub event_buf_gpa: Option<u64>,
    pub event_buf_aperture: VgpuBufAperture,
    pub event_buf_bar2_offset: u64,
    pub event_buf_bytes: usize,
    pub put_event_buf: u32,
    pub negotiated_vgx_major: u32,
    pub negotiated_vgx_minor: u32,
    pub guest_os_type: u32,
    pub guest_domain: u32,
    pub guest_bus: u16,
    pub guest_device: u16,
    pub guest_grid_build_csp: u32,
    pub guest_clk_domain_enum_style: u32,
    pub timer_ns: u64,
    pub setup_complete: bool,
    /// Set as soon as teardown begins so RPC dispatch and event injection immediately stop
    /// accessing retiring guest buffers even if the teardown acknowledgement write fails.
    pub teardown_pending: bool,
    /// Cached `requestId` captured on the first successful teardown read so retries always
    /// acknowledge the original teardown request even if the guest mutates `ctrl_buf`.
    teardown_request_id: Option<u32>,
    retirement_pending: Option<bool>,
    pending_setup: Option<PendingSetup>,
    prepared_teardown_bufs: Option<(u64, u64)>,
    pub hide_vf_on_first_boot1_read: bool,
    boot1_probe_read_done: bool,
    pub stats: VgpuSessionStats,
    replies: RpcReplies,
    /// Set if an unpublished RPC reply was abandoned when a newer `requestId` arrived,
    /// so session retirement still reports `had_unpublished_reply = true` to the backend.
    had_abandoned_rpc_reply: bool,
    large_rpc_active: bool,
    large_rpc_request_id: u32,
    large_rpc_hdr: RpcHeader,
    large_rpc_expected: usize,
    large_rpc_received: usize,
    large_rpc_next_seq: u32,
    /// Request frames (128 KiB max each) kept in the session struct so stack frames stay far below
    /// `tools/check_kernel_module.py`'s 1,024-byte kernel limit: requests are read into and dispatched from
    /// `frames[staging]`, and an owed reply that holds a frame keeps it until the guest has that reply or it is
    /// superseded, as a partly read continuation keeps `frames[large_rpc_frame]`.
    frames: [[u8; VGPU_MAX_RPC_FRAME_BYTES]; RPC_FRAMES],
    staging: usize,
    large_rpc_frame: usize,
}

impl VgpuSession {
    /// Initializes an already zero-initialized `VgpuSession` in-place (avoids 4 KiB stack temporaries).
    pub fn init_in_place(
        &mut self,
        gfid: u32,
        vram_bytes: u64,
        boot42_override: Option<u32>,
        bar1_size_bytes: u64,
    ) {
        self.profile = VgpuStaticProfile::ga106_vgpu(vram_bytes, boot42_override)
            .with_bar1_size(bar1_size_bytes);
        self.gfid = gfid;
        (self.ctrl_buf_gpa, self.response_buf_gpa, self.msg_buf_gpa) = (None, None, None);
        (self.shared_mem_gpa, self.event_buf_gpa) = (None, None);
        self.negotiated_vgx_major = VGX_MAJOR_VERSION_NUMBER_620;
        self.negotiated_vgx_minor = VGX_MINOR_VERSION_NUMBER_620;
        self.timer_ns = 0x0000_0001_0000_0000;
        self.setup_complete = false;
        self.teardown_pending = false;
        self.teardown_request_id = None;
        self.retirement_pending = None;
        self.pending_setup = None;
        self.prepared_teardown_bufs = None;
        self.hide_vf_on_first_boot1_read = true;
        self.boot1_probe_read_done = false;
        self.replies.clear();
        self.had_abandoned_rpc_reply = false;
        self.large_rpc_active = false;
        self.large_rpc_hdr = RpcHeader::request(0, 0, 0, gfid);
        self.staging = 0;
        self.large_rpc_frame = 0;
    }

    pub const fn new(gfid: u32, profile: VgpuStaticProfile) -> Self {
        Self {
            profile,
            gfid,
            scratch: [0u32; bar0_reg::VF_MAILBOX_SCRATCH_COUNT],
            bar1_block: 0,
            bar2_block: 0,
            intr_top_en: 0,
            intr_leaf_en: [0u32; 8],
            intr_leaf_pending: [0u32; 8],
            mmu_fault_lo: [0u32; 2],
            mmu_fault_hi: [0u32; 2],
            mmu_fault_get: [0u32; 2],
            mmu_fault_put: [0u32; 2],
            mmu_fault_size: [0u32; 2],
            mmu_invalidate_pdb: 0,
            mmu_invalidate_upper_pdb: 0,
            ctrl_buf_gpa: None,
            response_buf_gpa: None,
            msg_buf_gpa: None,
            msg_buf_aperture: VgpuBufAperture::Invalid,
            msg_buf_bar2_offset: 0,
            msg_buf_bytes: 0,
            shared_mem_gpa: None,
            shared_mem_aperture: VgpuBufAperture::Invalid,
            shared_mem_bar2_offset: 0,
            shared_mem_bytes: 0,
            event_buf_gpa: None,
            event_buf_aperture: VgpuBufAperture::Invalid,
            event_buf_bar2_offset: 0,
            event_buf_bytes: 0,
            put_event_buf: 0,
            negotiated_vgx_major: VGX_MAJOR_VERSION_NUMBER_620,
            negotiated_vgx_minor: VGX_MINOR_VERSION_NUMBER_620,
            guest_os_type: 0,
            guest_domain: 0,
            guest_bus: 0,
            guest_device: 0,
            guest_grid_build_csp: 0,
            guest_clk_domain_enum_style: 0,
            timer_ns: 0x0000_0001_0000_0000,
            setup_complete: false,
            teardown_pending: false,
            teardown_request_id: None,
            retirement_pending: None,
            pending_setup: None,
            prepared_teardown_bufs: None,
            hide_vf_on_first_boot1_read: false,
            boot1_probe_read_done: false,
            stats: VgpuSessionStats {
                setup_handshakes: 0,
                rpc_calls: 0,
                rpc_errors: 0,
                irqs_injected: 0,
                last_rpc_function: 0,
                last_rpc_sequence: 0,
                last_rpc_result: 0,
                class_translations: 0,
            },
            replies: RpcReplies::NONE,
            had_abandoned_rpc_reply: false,
            large_rpc_active: false,
            large_rpc_request_id: 0,
            large_rpc_hdr: RpcHeader::request(0, 0, 0, gfid),
            large_rpc_expected: 0,
            large_rpc_received: 0,
            large_rpc_next_seq: 0,
            frames: [[0u8; VGPU_MAX_RPC_FRAME_BYTES]; RPC_FRAMES],
            staging: 0,
            large_rpc_frame: 0,
        }
    }

    /// Returns `true` if a completed RPC reply is still awaiting guest acknowledgement.
    pub fn has_pending_rpc_reply(&self) -> bool {
        self.replies.pending()
    }

    fn has_unpublished_reply(&self) -> bool {
        self.replies.pending() || self.had_abandoned_rpc_reply
    }

    /// Assembles the 64-bit `VGPU_GSP_BUF_ADDR_V1` written across
    /// `NV_VIRTUAL_FUNCTION_PRIV_MAILBOX_SCRATCH(2/3)` (`0x2108/0x210c`).
    pub const fn ctrl_scratch_raw(&self) -> u64 {
        (self.scratch[2] as u64) | ((self.scratch[3] as u64) << 32)
    }

    /// Handles a trapped VF BAR0 read (32-bit aligned or 64-bit split).
    pub fn bar0_read32(&mut self, offset: u64) -> u32 {
        match offset {
            bar0_reg::PMC_BOOT_0 => self.profile.boot0,
            bar0_reg::PMC_BOOT_1 => {
                if self.hide_vf_on_first_boot1_read && !self.boot1_probe_read_done {
                    self.boot1_probe_read_done = true;
                    0
                } else {
                    self.profile.boot1
                }
            }
            bar0_reg::PMC_BOOT_42 => self.profile.boot42,
            bar0_reg::VF_BAR1_BLOCK => self.bar1_block,
            bar0_reg::VF_BAR2_BLOCK => self.bar2_block,
            bar0_reg::VF_BIND_STATUS => 0, // Always idle (BAR1_PENDING=0, BAR2_PENDING=0)
            bar0_reg::VF_CPU_INTR_TOP => {
                let mut top = 0u32;
                let mut i = 0usize;
                while i < 8 {
                    if (self.intr_leaf_pending[i] & self.intr_leaf_en[i]) != 0 {
                        top |= 1u32 << (i / 2);
                    }
                    i += 1;
                }
                top
            }
            bar0_reg::VF_CPU_INTR_TOP_EN_SET | bar0_reg::VF_CPU_INTR_TOP_EN_CLEAR => {
                self.intr_top_en
            }
            o if (bar0_reg::VF_CPU_INTR_LEAF_BASE..bar0_reg::VF_CPU_INTR_LEAF_END).contains(&o) => {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_BASE) / 4) as usize;
                self.intr_leaf_pending[idx]
            }
            o if (bar0_reg::VF_CPU_INTR_LEAF_EN_SET_BASE
                ..bar0_reg::VF_CPU_INTR_LEAF_EN_SET_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_EN_SET_BASE) / 4) as usize;
                self.intr_leaf_en[idx]
            }
            o if (bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_BASE
                ..bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_BASE) / 4) as usize;
                self.intr_leaf_en[idx]
            }
            o if (bar0_reg::VF_MAILBOX_SCRATCH_BASE..bar0_reg::VF_MAILBOX_SCRATCH_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_MAILBOX_SCRATCH_BASE) / 4) as usize;
                self.scratch[idx]
            }
            bar0_reg::VF_TIMER => {
                self.timer_ns = self.timer_ns.wrapping_add(1024);
                (self.timer_ns >> 10) as u32
            }
            bar0_reg::VF_MMU_FAULT_BUFFER_LO_0 => self.mmu_fault_lo[0],
            bar0_reg::VF_MMU_FAULT_BUFFER_HI_0 => self.mmu_fault_hi[0],
            bar0_reg::VF_MMU_FAULT_BUFFER_GET_0 => self.mmu_fault_get[0],
            bar0_reg::VF_MMU_FAULT_BUFFER_PUT_0 => self.mmu_fault_put[0],
            bar0_reg::VF_MMU_FAULT_BUFFER_SIZE_0 => self.mmu_fault_size[0],
            bar0_reg::VF_MMU_FAULT_BUFFER_LO_1 => self.mmu_fault_lo[1],
            bar0_reg::VF_MMU_FAULT_BUFFER_HI_1 => self.mmu_fault_hi[1],
            bar0_reg::VF_MMU_FAULT_BUFFER_GET_1 => self.mmu_fault_get[1],
            bar0_reg::VF_MMU_FAULT_BUFFER_PUT_1 => self.mmu_fault_put[1],
            bar0_reg::VF_MMU_FAULT_BUFFER_SIZE_1 => self.mmu_fault_size[1],
            bar0_reg::VF_MMU_FAULT_ADDR_LO
            | bar0_reg::VF_MMU_FAULT_ADDR_HI
            | bar0_reg::VF_MMU_FAULT_INST_LO
            | bar0_reg::VF_MMU_FAULT_INST_HI
            | bar0_reg::VF_MMU_FAULT_INFO => 0,
            bar0_reg::VF_MMU_INVALIDATE_PDB => self.mmu_invalidate_pdb,
            bar0_reg::VF_MMU_INVALIDATE_UPPER_PDB => self.mmu_invalidate_upper_pdb,
            bar0_reg::VF_MMU_INVALIDATE => 0,
            bar0_reg::VF_USERMODE_TIME_0 => {
                self.timer_ns = self.timer_ns.wrapping_add(1000);
                self.timer_ns as u32
            }
            bar0_reg::VF_USERMODE_TIME_1 => (self.timer_ns >> 32) as u32,
            bar0_reg::VF_USERMODE_ERR_CONT => 0,
            _ => 0,
        }
    }

    /// Handles a trapped VF BAR0 read, forwarding hardware BAR/MMU status registers when attached.
    pub fn bar0_read32_with_backend<B: VgpuHostBackend>(
        &mut self,
        offset: u64,
        backend: &mut B,
    ) -> Result<u32, i32> {
        match offset {
            bar0_reg::VF_BAR1_BLOCK
            | bar0_reg::VF_BAR2_BLOCK
            | bar0_reg::VF_BIND_STATUS
            | bar0_reg::VF_MMU_INVALIDATE_PDB
            | bar0_reg::VF_MMU_INVALIDATE_UPPER_PDB
            | bar0_reg::VF_MMU_INVALIDATE
            | bar0_reg::VF_USERMODE_TIME_0
            | bar0_reg::VF_USERMODE_TIME_1
            | bar0_reg::VF_USERMODE_DOORBELL
            | bar0_reg::VF_USERMODE_ERR_CONT => {
                if let Some(hw) = backend.hw_bar0_read32(offset)? {
                    return Ok(hw);
                }
            }
            _ => {}
        }
        Ok(self.bar0_read32(offset))
    }

    /// Handles a trapped VF BAR0 32-bit write, triggering setup / RPC / HWS on doorbell writes.
    pub fn bar0_write32<B: VgpuHostBackend>(
        &mut self,
        offset: u64,
        val: u32,
        backend: &mut B,
    ) -> Result<(), i32> {
        self.bar0_write32_masked(offset, val, u32::MAX, backend)
    }

    /// Handles a trapped VF BAR0 write with byte-enable `mask`, preserving unaddressed bits.
    pub fn bar0_write32_masked<B: VgpuHostBackend>(
        &mut self,
        offset: u64,
        val: u32,
        mask: u32,
        backend: &mut B,
    ) -> Result<(), i32> {
        use bar0_reg::*;
        let mut val = val & mask;
        if let Some(shadow) = self.forwarded_shadow(offset) {
            if mask != u32::MAX {
                val |= backend.hw_bar0_read32(offset)?.unwrap_or(*shadow) & !mask;
            }
            backend.hw_bar0_write32(offset, val)?;
            *shadow = val;
            return Ok(());
        }
        if mask != u32::MAX {
            match offset {
                VF_DOORBELL
                | VF_CPU_INTR_LEAF_TRIGGER
                | VF_USERMODE_DOORBELL
                | VF_MMU_INVALIDATE
                | VF_L2_SYSMEM_INVALIDATE
                | VF_L2_PEERMEM_INVALIDATE => return Err(-22),
                VF_MMU_FAULT_BUFFER_SIZE_0 | VF_MMU_FAULT_BUFFER_SIZE_1 if val & (1 << 30) != 0 => {
                    return Err(-22);
                }
                VF_MAILBOX_SCRATCH_BASE..VF_MAILBOX_SCRATCH_END
                | VF_MMU_FAULT_BUFFER_LO_0..=VF_MMU_FAULT_BUFFER_SIZE_1 => {
                    val |= self.bar0_read32(offset) & !mask;
                }
                _ => {}
            }
        }
        match offset {
            bar0_reg::VF_L2_SYSMEM_INVALIDATE | bar0_reg::VF_L2_PEERMEM_INVALIDATE => {
                backend.hw_bar0_write32(offset, val)?;
            }
            bar0_reg::VF_CPU_INTR_TOP_EN_SET => self.intr_top_en |= val,
            bar0_reg::VF_CPU_INTR_TOP_EN_CLEAR => self.intr_top_en &= !val,
            o if (bar0_reg::VF_CPU_INTR_LEAF_BASE..bar0_reg::VF_CPU_INTR_LEAF_END).contains(&o) => {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_BASE) / 4) as usize;
                // Write-1-to-clear semantics
                self.intr_leaf_pending[idx] &= !val;
            }
            o if (bar0_reg::VF_CPU_INTR_LEAF_EN_SET_BASE
                ..bar0_reg::VF_CPU_INTR_LEAF_EN_SET_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_EN_SET_BASE) / 4) as usize;
                self.intr_leaf_en[idx] |= val;
            }
            o if (bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_BASE
                ..bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_CPU_INTR_LEAF_EN_CLEAR_BASE) / 4) as usize;
                self.intr_leaf_en[idx] &= !val;
            }
            bar0_reg::VF_CPU_INTR_LEAF_TRIGGER => {
                let leaf = ((val >> 5) & 0x7) as usize;
                let bit = val & 0x1f;
                self.intr_leaf_pending[leaf] |= 1u32 << bit;
                backend.inject_irq(0);
                self.stats.irqs_injected = self.stats.irqs_injected.saturating_add(1);
            }
            o if (bar0_reg::VF_MAILBOX_SCRATCH_BASE..bar0_reg::VF_MAILBOX_SCRATCH_END)
                .contains(&o) =>
            {
                let idx = ((o - bar0_reg::VF_MAILBOX_SCRATCH_BASE) / 4) as usize;
                self.scratch[idx] = val;
            }
            bar0_reg::VF_DOORBELL => {
                self.handle_doorbell(val, backend)?;
            }
            bar0_reg::VF_MMU_FAULT_BUFFER_LO_0 => self.mmu_fault_lo[0] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_HI_0 => self.mmu_fault_hi[0] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_GET_0 => self.mmu_fault_get[0] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_PUT_0 => self.mmu_fault_put[0] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_SIZE_0 => {
                // SET_DEFAULT (bit 30) populates _VAL (19:0) with default entry count (0x80 = 4 KiB).
                if mask == u32::MAX && (val & (1 << 30)) != 0 {
                    self.mmu_fault_size[0] = (val & !(0x000f_ffff | (1 << 30))) | 0x80;
                } else {
                    self.mmu_fault_size[0] = val;
                }
            }
            bar0_reg::VF_MMU_FAULT_BUFFER_LO_1 => self.mmu_fault_lo[1] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_HI_1 => self.mmu_fault_hi[1] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_GET_1 => self.mmu_fault_get[1] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_PUT_1 => self.mmu_fault_put[1] = val,
            bar0_reg::VF_MMU_FAULT_BUFFER_SIZE_1 => {
                if mask == u32::MAX && (val & (1 << 30)) != 0 {
                    self.mmu_fault_size[1] = (val & !(0x000f_ffff | (1 << 30))) | 0x80;
                } else {
                    self.mmu_fault_size[1] = val;
                }
            }
            bar0_reg::VF_MMU_INVALIDATE => {
                backend.hw_bar0_write32(offset, val)?;
            }
            bar0_reg::VF_USERMODE_DOORBELL => {
                if !self.setup_complete || self.teardown_pending {
                    return Err(-19);
                }
                backend.hw_bar0_write32(offset, val)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn forwarded_shadow(&mut self, offset: u64) -> Option<&mut u32> {
        match offset {
            bar0_reg::VF_BAR1_BLOCK => Some(&mut self.bar1_block),
            bar0_reg::VF_BAR2_BLOCK => Some(&mut self.bar2_block),
            bar0_reg::VF_MMU_INVALIDATE_PDB => Some(&mut self.mmu_invalidate_pdb),
            bar0_reg::VF_MMU_INVALIDATE_UPPER_PDB => Some(&mut self.mmu_invalidate_upper_pdb),
            _ => None,
        }
    }

    /// Services `NV_VIRTUAL_FUNCTION_PRIV_DOORBELL` (`0x2200`) writes.
    pub fn handle_doorbell<B: VgpuHostBackend>(
        &mut self,
        token: u32,
        backend: &mut B,
    ) -> Result<(), i32> {
        match token {
            doorbell_handle::VF_RPC_SETUP => self.service_setup_doorbell(backend),
            doorbell_handle::VF_RPC_MESSAGE => self.service_message_doorbell(backend),
            doorbell_handle::VF_VGPU_HWS => {
                let hdr = self.scratch[4];
                let payload = self.scratch[5];
                let st = backend.vgpu_hws_command(hdr, payload);
                self.scratch[5] = st;
                // Mark HEADER.STATUS = DONE (2 at bits 26:25)
                self.scratch[4] = (hdr & !(0x3 << 25)) | (0x2 << 25);
                Ok(())
            }
            doorbell_handle::SERVICE_LOCKLESS_OP => Ok(()),
            _ => Ok(()),
        }
    }

    fn raise_vf_irq<B: VgpuHostBackend>(&mut self, leaf: usize, bit_mask: u32, backend: &mut B) {
        if leaf < self.intr_leaf_pending.len() {
            self.intr_leaf_pending[leaf] |= bit_mask;
        }
        backend.inject_irq(0);
        self.stats.irqs_injected = self.stats.irqs_injected.saturating_add(1);
    }

    /// Latches an arbitrary GPU interrupt vector in `VF_CPU_INTR_LEAF(i)` and injects virtual IRQ 0.
    pub fn inject_hw_vector<B: VgpuHostBackend>(&mut self, vector: u32, backend: &mut B) {
        let leaf = ((vector / 32) as usize).min(self.intr_leaf_pending.len() - 1);
        let bit = 1u32 << (vector % 32);
        self.raise_vf_irq(leaf, bit, backend);
    }

    /// Writes a `VGPU_EVENT_BUF_ENTRY` into `eventBuf` (SYSMEM or FBMEM), advances `putEventBuf`
    /// in `responseBuf`, latches `VF_CPU_DOORBELL_VECTOR` (leaf 4 bit 1), and raises IRQ 0.
    ///
    /// Uses the raw ring's logical capacity (`min(event_buf_bytes / 40, 102)` when
    /// `enabled_gsp_caps = 0`, matching NVIDIA 620.73.04 `vgpu_events.c`), checks the guest's
    /// `getEventBuf` cursor before enqueueing (returning `-EAGAIN` / `-11` when full), and
    /// advances `self.put_event_buf` only after `responseBuf.putEventBuf` is written.
    pub fn inject_vgpu_event<B: VgpuHostBackend>(
        &mut self,
        entry: &VgpuEventBufEntry,
        backend: &mut B,
    ) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        let ctrl_gpa = self.ctrl_buf_gpa.ok_or(-19)?;
        let resp_gpa = self.response_buf_gpa.ok_or(-19)?;
        if self.event_buf_aperture == VgpuBufAperture::Invalid
            || self.event_buf_bytes < VgpuEventBufEntry::WIRE_BYTES
        {
            return Err(-19);
        }
        let buf_entries = (self.event_buf_bytes / VgpuEventBufEntry::WIRE_BYTES) as u32;
        let max_entries = buf_entries.min(VGPU_RAW_EVENT_RING_MAX_ENTRIES);
        if max_entries < 2 {
            return Err(-22);
        }
        let mut get_bytes = [0u8; 4];
        backend.read_guest_mem(ctrl_gpa + 0x48, &mut get_bytes)?;
        let get_idx = rd_u32(&get_bytes, 0);
        if get_idx >= max_entries {
            return Err(-22);
        }
        let cur_idx = self.put_event_buf % max_entries;
        let next_put = (cur_idx + 1) % max_entries;
        if next_put == get_idx {
            // Ring is full; do not overwrite unread entries or collide PUT with GET.
            return Err(-11);
        }
        let mut raw = [0u8; VgpuEventBufEntry::WIRE_BYTES];
        entry.encode(&mut raw).map_err(|_| -22)?;
        Self::write_buf_at(
            self.event_buf_aperture,
            self.event_buf_gpa,
            self.event_buf_bar2_offset,
            self.event_buf_bytes,
            backend,
            u64::from(cur_idx) * (VgpuEventBufEntry::WIRE_BYTES as u64),
            &raw,
        )?;
        let mut put_bytes = [0u8; 4];
        wr_u32(&mut put_bytes, 0, next_put);
        backend.write_guest_mem(resp_gpa + 0x04, &put_bytes)?;
        self.put_event_buf = next_put;
        self.raise_vf_irq(VF_CPU_DOORBELL_LEAF, VF_CPU_DOORBELL_BIT, backend);
        Ok(())
    }

    pub fn read_shared_mem_at<B: VgpuHostBackend>(
        &self,
        backend: &mut B,
        off: u64,
        dst: &mut [u8],
    ) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        Self::read_buf_at(
            self.shared_mem_aperture,
            self.shared_mem_gpa,
            self.shared_mem_bar2_offset,
            self.shared_mem_bytes,
            backend,
            off,
            dst,
        )
    }

    pub fn write_shared_mem_at<B: VgpuHostBackend>(
        &self,
        backend: &mut B,
        off: u64,
        src: &[u8],
    ) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        Self::write_buf_at(
            self.shared_mem_aperture,
            self.shared_mem_gpa,
            self.shared_mem_bar2_offset,
            self.shared_mem_bytes,
            backend,
            off,
            src,
        )
    }

    pub fn read_event_buf_at<B: VgpuHostBackend>(
        &self,
        backend: &mut B,
        off: u64,
        dst: &mut [u8],
    ) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        Self::read_buf_at(
            self.event_buf_aperture,
            self.event_buf_gpa,
            self.event_buf_bar2_offset,
            self.event_buf_bytes,
            backend,
            off,
            dst,
        )
    }

    pub fn write_event_buf_at<B: VgpuHostBackend>(
        &self,
        backend: &mut B,
        off: u64,
        src: &[u8],
    ) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        Self::write_buf_at(
            self.event_buf_aperture,
            self.event_buf_gpa,
            self.event_buf_bar2_offset,
            self.event_buf_bytes,
            backend,
            off,
            src,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn buf_ranges_overlap(
        ap_a: VgpuBufAperture,
        gpa_a: Option<u64>,
        bar2_a: u64,
        len_a: usize,
        ap_b: VgpuBufAperture,
        gpa_b: Option<u64>,
        bar2_b: u64,
        len_b: usize,
    ) -> Result<bool, i32> {
        if ap_a == VgpuBufAperture::Invalid || ap_a != ap_b || len_a == 0 || len_b == 0 {
            return Ok(false);
        }
        let (base_a, base_b) = match ap_a {
            VgpuBufAperture::Sysmem => (gpa_a.ok_or(-22)?, gpa_b.ok_or(-22)?),
            VgpuBufAperture::Fbmem => (bar2_a, bar2_b),
            VgpuBufAperture::Invalid => return Ok(false),
        };
        let end_a = base_a.checked_add(len_a as u64).ok_or(-22)?;
        let end_b = base_b.checked_add(len_b as u64).ok_or(-22)?;
        Ok(base_a < end_b && base_b < end_a)
    }

    pub fn check_ioas_replacement(&self) -> Result<(), i32> {
        let ok = self.ctrl_scratch_raw() == 0
            && self.ctrl_buf_gpa.is_none()
            && self.pending_setup.is_none()
            && self.prepared_teardown_bufs.is_none()
            && !self.teardown_pending
            && self.retirement_pending.is_none();
        ok.then_some(()).ok_or(-16)
    }

    fn retire_session<B: VgpuHostBackend>(&mut self, backend: &mut B) -> Result<(), i32> {
        let unpub = self.has_unpublished_reply();
        if self.setup_complete || unpub {
            self.retirement_pending = Some(self.retirement_pending.unwrap_or(false) || unpub);
            self.setup_complete = false;
            self.large_rpc_active = false;
            self.replies.clear();
            self.had_abandoned_rpc_reply = false;
        }
        if let Some(had_unpublished) = self.retirement_pending {
            backend.on_session_retire(self.gfid, had_unpublished)?;
            self.retirement_pending = None;
        }
        Ok(())
    }

    #[inline(never)]
    fn service_setup_doorbell<B: VgpuHostBackend>(&mut self, backend: &mut B) -> Result<(), i32> {
        let ctrl_info = VgpuGspBufAddr {
            raw_addr: self.ctrl_scratch_raw(),
            bar2_offset: 0,
        };
        if !ctrl_info.is_valid() {
            // Guest RM sends VALIDITY_INVALID on teardown (`_vgpuGspTeardownCommunicationWithPlugin`).
            // Immediately fence RPC dispatch and event injection via `teardown_pending = true` and
            // `setup_complete = false` so retiring guest buffers cannot be used for new work even if
            // reading `requestId` or writing the teardown acknowledgement fails; keep ctrl/response
            // GPAs and the captured teardown `requestId` only until the acknowledgement is delivered.
            self.teardown_pending = true;
            self.pending_setup = None;
            if let Some((ctrl_gpa, resp_gpa)) = self.prepared_teardown_bufs.take() {
                self.ctrl_buf_gpa = Some(ctrl_gpa);
                self.response_buf_gpa = Some(resp_gpa);
            }
            let td_ctrl = self.response_buf_gpa.and(self.ctrl_buf_gpa);
            let mut request = Ok(());
            if let (Some(g), None) = (td_ctrl, self.teardown_request_id) {
                let mut hdr = [0u8; 0x80];
                request = backend.read_guest_mem(g, &mut hdr);
                if request.is_ok() {
                    self.teardown_request_id = Some(rd_u32(&hdr, 0x004));
                }
            }
            self.retire_session(backend)?;
            request?;

            let had_resp = if let Some(resp_gpa) = self.response_buf_gpa {
                let resp = VgpuGspResponseBuf {
                    response_id: self.teardown_request_id.unwrap_or(0),
                    enabled_gsp_caps: 0,
                    ..VgpuGspResponseBuf::default()
                };
                let mut rbuf = [0u8; VgpuGspResponseBuf::WIRE_HEADER_BYTES];
                resp.encode_header(&mut rbuf).map_err(|_| -22)?;
                backend.write_guest_mem(resp_gpa, &rbuf)?;
                true
            } else {
                false
            };

            self.teardown_pending = false;
            self.teardown_request_id = None;
            self.boot1_probe_read_done = false;
            self.ctrl_buf_gpa = None;
            self.response_buf_gpa = None;
            self.msg_buf_aperture = VgpuBufAperture::Invalid;
            self.msg_buf_gpa = None;
            self.msg_buf_bar2_offset = 0;
            self.msg_buf_bytes = 0;
            self.shared_mem_aperture = VgpuBufAperture::Invalid;
            self.shared_mem_gpa = None;
            self.shared_mem_bar2_offset = 0;
            self.shared_mem_bytes = 0;
            self.event_buf_aperture = VgpuBufAperture::Invalid;
            self.event_buf_gpa = None;
            self.event_buf_bar2_offset = 0;
            self.event_buf_bytes = 0;
            self.put_event_buf = 0;
            self.scratch[2] = 0;
            self.scratch[3] = 0;
            if had_resp {
                self.raise_vf_irq(VF_CPU_DOORBELL_LEAF, VF_CPU_DOORBELL_BIT, backend);
            }
            return Ok(());
        }

        if self.teardown_pending {
            // Do not allow a replacement setup to overwrite old ctrl/response GPAs
            // before the pending teardown acknowledgement has been delivered.
            return Err(-16);
        }

        let Some(ctrl_gpa) = ctrl_info.gpa() else {
            return Err(-22);
        };
        let mut ctrl_hdr = [0u8; 0x80];
        backend.read_guest_mem(ctrl_gpa, &mut ctrl_hdr)?;
        let ctrl = VgpuGspCtrlBuf::decode(&ctrl_hdr).map_err(|_| -22)?;
        if ctrl.version != VGPU_GSP_CTRL_BUF_V1_VERSION
            && ctrl.version != VGPU_GSP_CTRL_BUF_V2_VERSION
        {
            return Err(-22);
        }
        if self.pending_setup.is_some_and(|p| {
            p.0 == ctrl_gpa
                && p.3 == ctrl_info.raw_addr
                && p.2.version == ctrl.version
                && p.2.request_id == ctrl.request_id
                && p.2.guest_os_type == ctrl.guest_os_type
                && p.2.response_buf == ctrl.response_buf
                && p.2.msg_buf == ctrl.msg_buf
                && p.2.shared_mem == ctrl.shared_mem
                && p.2.event_buf == ctrl.event_buf
        }) {
            return self.publish_setup_ack(backend);
        }
        self.pending_setup = None;

        let Some(resp_gpa) = ctrl.response_buf.gpa() else {
            return Err(-22);
        };
        if !ctrl.msg_buf.is_valid() {
            return Err(-22);
        }
        let msg_ap = ctrl.msg_buf.aperture();
        if msg_ap == VgpuBufAperture::Invalid {
            return Err(-22);
        }

        // Stage the replacement setup locally and write the acknowledgement header BEFORE
        // replacing any existing active session buffers or continuation state.
        let new_msg_bytes = ctrl.msg_buf.size().bytes();
        if new_msg_bytes < RPC_HEADER_BYTES {
            return Err(-22);
        }
        let new_shared_ap = if ctrl.shared_mem.is_valid() {
            ctrl.shared_mem.aperture()
        } else {
            VgpuBufAperture::Invalid
        };
        let new_shared_bytes = if ctrl.shared_mem.is_valid() {
            ctrl.shared_mem.size().bytes()
        } else {
            0
        };
        let new_event_ap = if ctrl.event_buf.is_valid() {
            ctrl.event_buf.aperture()
        } else {
            VgpuBufAperture::Invalid
        };
        let new_event_bytes = if ctrl.event_buf.is_valid() {
            ctrl.event_buf.size().bytes()
        } else {
            0
        };

        // Reject any pairwise overlap among the guest control, response, message,
        // shared-memory, and event buffers within the same aperture so event, response,
        // or shared-memory writes cannot corrupt RPC frames or response headers.
        let ctrl_bytes = ctrl_info.size().bytes().max(0x80);
        let resp_bytes = ctrl
            .response_buf
            .size()
            .bytes()
            .max(VgpuGspResponseBuf::WIRE_HEADER_BYTES);
        let bufs = [
            (VgpuBufAperture::Sysmem, Some(ctrl_gpa), 0u64, ctrl_bytes),
            (VgpuBufAperture::Sysmem, Some(resp_gpa), 0u64, resp_bytes),
            (
                msg_ap,
                ctrl.msg_buf.gpa(),
                ctrl.msg_buf.bar2_offset,
                new_msg_bytes,
            ),
            (
                new_shared_ap,
                ctrl.shared_mem.gpa(),
                ctrl.shared_mem.bar2_offset,
                new_shared_bytes,
            ),
            (
                new_event_ap,
                ctrl.event_buf.gpa(),
                ctrl.event_buf.bar2_offset,
                new_event_bytes,
            ),
        ];
        for i in 0..bufs.len() {
            for j in (i + 1)..bufs.len() {
                if Self::buf_ranges_overlap(
                    bufs[i].0, bufs[i].1, bufs[i].2, bufs[i].3, bufs[j].0, bufs[j].1, bufs[j].2,
                    bufs[j].3,
                )? {
                    return Err(-22);
                }
            }
        }

        self.pending_setup = Some(PendingSetup(ctrl_gpa, resp_gpa, ctrl, ctrl_info.raw_addr));
        self.publish_setup_ack(backend)
    }

    #[inline(never)]
    fn publish_setup_ack<B: VgpuHostBackend>(&mut self, backend: &mut B) -> Result<(), i32> {
        let PendingSetup(ctrl_gpa, resp_gpa, ctrl, _) = self.pending_setup.ok_or(-22)?;
        // Publish `VGPU_GSP_RESPONSE_BUF_V1` with `enabledGspCaps = 0` so guest RM keeps raw
        // 32-byte `"VRPC"` framing at `msgBuf + 0` (no MCTP wrapping).
        let resp = VgpuGspResponseBuf {
            response_id: ctrl.request_id,
            put_event_buf: 0,
            host_ecc_status: 0,
            usm_type: 0,
            enabled_gsp_caps: 0,
            ..VgpuGspResponseBuf::default()
        };
        let mut resp_bytes = [0u8; VgpuGspResponseBuf::WIRE_HEADER_BYTES];
        resp.encode_header(&mut resp_bytes).map_err(|_| -22)?;
        if self.setup_complete || self.retirement_pending.is_some() || self.has_unpublished_reply()
        {
            let prepared = backend.prepare_setup_response(resp_gpa, resp_bytes.len())?;
            self.prepared_teardown_bufs = Some((ctrl_gpa, resp_gpa));
            let retired = self.retire_session(backend);
            backend.finish_setup_response(prepared, retired.is_ok().then_some(&resp_bytes));
            retired?;
        } else {
            backend.write_guest_mem(resp_gpa, &resp_bytes)?;
        }
        self.pending_setup = None;
        self.prepared_teardown_bufs = None;

        // Commit the acknowledged setup before raising the IRQ.
        let inv = (VgpuBufAperture::Invalid, 0);
        let opt = |b: VgpuGspBufAddr| b.is_valid().then_some((b.aperture(), b.size().bytes()));
        let (msg_ap, new_msg_bytes) = (ctrl.msg_buf.aperture(), ctrl.msg_buf.size().bytes());
        let (new_shared_ap, new_shared_bytes) = opt(ctrl.shared_mem).unwrap_or(inv);
        let (new_event_ap, new_event_bytes) = opt(ctrl.event_buf).unwrap_or(inv);
        self.ctrl_buf_gpa = Some(ctrl_gpa);
        self.response_buf_gpa = Some(resp_gpa);
        self.msg_buf_aperture = msg_ap;
        self.msg_buf_bar2_offset = ctrl.msg_buf.bar2_offset;
        self.msg_buf_gpa = ctrl.msg_buf.gpa();
        self.msg_buf_bytes = new_msg_bytes;
        self.shared_mem_aperture = new_shared_ap;
        self.shared_mem_bar2_offset = ctrl.shared_mem.bar2_offset;
        self.shared_mem_gpa = ctrl.shared_mem.gpa();
        self.shared_mem_bytes = new_shared_bytes;
        self.event_buf_aperture = new_event_ap;
        self.event_buf_bar2_offset = ctrl.event_buf.bar2_offset;
        self.event_buf_gpa = ctrl.event_buf.gpa();
        self.event_buf_bytes = new_event_bytes;
        self.put_event_buf = 0;
        self.guest_os_type = ctrl.guest_os_type;
        self.large_rpc_active = false;
        self.replies.clear();
        self.had_abandoned_rpc_reply = false;
        self.teardown_pending = false;
        self.teardown_request_id = None;
        self.setup_complete = true;
        self.stats.setup_handshakes = self.stats.setup_handshakes.saturating_add(1);
        self.raise_vf_irq(VF_CPU_DOORBELL_LEAF, VF_CPU_DOORBELL_BIT, backend);
        Ok(())
    }

    fn check_buf_range(buf_bytes: usize, off: u64, len: usize) -> Result<(), i32> {
        let off_usize = usize::try_from(off).map_err(|_| -22)?;
        let end = off_usize.checked_add(len).ok_or(-22)?;
        if end > buf_bytes {
            return Err(-22);
        }
        Ok(())
    }

    fn read_buf_at<B: VgpuHostBackend>(
        ap: VgpuBufAperture,
        gpa: Option<u64>,
        bar2_off: u64,
        buf_bytes: usize,
        backend: &mut B,
        off: u64,
        dst: &mut [u8],
    ) -> Result<(), i32> {
        match Self::buf_addr(ap, gpa, bar2_off, buf_bytes, off, dst.len())? {
            (VgpuBufAperture::Sysmem, addr) => backend.read_guest_mem(addr, dst),
            (_, addr) => backend.read_guest_fbmem(addr, dst),
        }
    }

    /// Where [`Self::read_buf_at`] / [`Self::write_buf_at`] access `len` bytes at `off`: the range is checked
    /// against `buf_bytes`, then resolved in guest system memory (`gpa`, -19 without one) or the guest's BAR2
    /// framebuffer window (`bar2_off`); -22 when the address or its end overflows, -19 for an invalid aperture.
    fn buf_addr(
        ap: VgpuBufAperture,
        gpa: Option<u64>,
        bar2_off: u64,
        buf_bytes: usize,
        off: u64,
        len: usize,
    ) -> Result<(VgpuBufAperture, u64), i32> {
        Self::check_buf_range(buf_bytes, off, len)?;
        let len_u64 = u64::try_from(len).map_err(|_| -22)?;
        let base = match ap {
            VgpuBufAperture::Sysmem => gpa.ok_or(-19)?,
            VgpuBufAperture::Fbmem => bar2_off,
            VgpuBufAperture::Invalid => return Err(-19),
        };
        let addr = base.checked_add(off).ok_or(-22)?;
        let _ = addr.checked_add(len_u64).ok_or(-22)?;
        Ok((ap, addr))
    }

    fn write_buf_at<B: VgpuHostBackend>(
        ap: VgpuBufAperture,
        gpa: Option<u64>,
        bar2_off: u64,
        buf_bytes: usize,
        backend: &mut B,
        off: u64,
        src: &[u8],
    ) -> Result<(), i32> {
        match Self::buf_addr(ap, gpa, bar2_off, buf_bytes, off, src.len())? {
            (VgpuBufAperture::Sysmem, addr) => backend.write_guest_mem(addr, src),
            (_, addr) => backend.write_guest_fbmem(addr, src),
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn buf_holds<B: VgpuHostBackend>(
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        backend: &mut B,
        expected: &[u8],
    ) -> bool {
        if expected.is_empty() || expected.len() > msg_buf_bytes {
            return false;
        }
        let mut chunk = [0u8; 64];
        let mut off = 0usize;
        while off < expected.len() {
            let n = (expected.len() - off).min(chunk.len());
            if Self::read_buf_at(
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                backend,
                off as u64,
                &mut chunk[..n],
            )
            .is_err()
            {
                return false;
            }
            if !crate::le::idx::eq(&chunk[..n], &expected[off..off + n]) {
                return false;
            }
            off += n;
        }
        true
    }

    /// Rewrites a saved control reply in place with a definitive error `status` when deferred
    /// channel publication determines that the moved USERD is invalid (`INVALID_ADDRESS`).
    fn rewrite_saved_control_reply_status(&mut self, slot: usize, status: u32) {
        let Some(owed) = self.replies.owed[slot].as_mut() else {
            return;
        };
        let ReplyBody::Saved(frame) = owed.body else {
            return;
        };
        let reply_len = owed.reply.reply_len;
        let func = owed.reply.stat_func;
        owed.reply.status = status;
        let buf = &mut self.frames[frame][..reply_len];
        if buf.len() >= RPC_HEADER_BYTES {
            if let Ok(mut hdr) = RpcHeader::decode(&buf[..RPC_HEADER_BYTES]) {
                hdr.rpc_result = status;
                if hdr.rpc_result_private == rpc_result::SUCCESS {
                    hdr.rpc_result_private = status;
                }
                let _ = hdr.encode(&mut buf[..RPC_HEADER_BYTES]);
            }
            let payload = &mut buf[RPC_HEADER_BYTES..];
            match func {
                vgpu_func::GSP_RM_CONTROL if payload.len() >= 0x28 => wr_u32(payload, 0x0c, status),
                vgpu_func::RM_API_CONTROL if payload.len() >= 0x20 => wr_u32(payload, 0x1c, status),
                _ => {}
            }
        }
    }

    /// Records `INVALID_ADDRESS` on an owed saved `SUCCESS` control reply when deferred
    /// publication discovers that the moved USERD is invalid.
    fn record_invalid_address_on_saved_control(&mut self) {
        if let Some(slot) = self.replies.saved()
            && self.replies.owed[slot]
                .as_ref()
                .is_some_and(|o| o.reply.status == rpc_result::SUCCESS)
        {
            self.rewrite_saved_control_reply_status(slot, rpc_result::INVALID_ADDRESS);
        }
    }

    fn try_complete_control_publication<B: VgpuHostBackend>(
        &mut self,
        backend: &mut B,
    ) -> Result<(), i32> {
        if let Err(err) = backend.complete_control_publication() {
            if err == CONTROL_PUBLICATION_INVALID_ADDRESS {
                self.record_invalid_address_on_saved_control();
            }
            return Err(err);
        }
        Ok(())
    }

    /// Delivers the owed reply in `slot`, waiting for any pending PF channel publication on a
    /// successful saved reply; once acknowledged, older owed replies are superseded.
    #[allow(clippy::too_many_arguments)]
    fn publish_owed_reply<B: VgpuHostBackend>(
        &mut self,
        slot: usize,
        backend: &mut B,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        resp_gpa: u64,
    ) -> Result<(), i32> {
        let Some(owed) = self.replies.owed[slot].as_ref() else {
            return Ok(());
        };
        let mut reply = owed.reply;
        if let ReplyBody::Saved(_) = owed.body
            && reply.status == rpc_result::SUCCESS
        {
            let mut invalid = false;
            if backend.channel_publication_pending()
                && let Err(err) = backend.complete_control_publication()
            {
                if err == CONTROL_PUBLICATION_INVALID_ADDRESS {
                    invalid = true;
                } else {
                    return Err(err);
                }
            }
            if invalid || backend.take_retired_control_publication_invalid_address() {
                self.rewrite_saved_control_reply_status(slot, rpc_result::INVALID_ADDRESS);
                reply.status = rpc_result::INVALID_ADDRESS;
            }
        }
        let Some(owed) = self.replies.owed[slot].as_ref() else {
            return Ok(());
        };
        let bytes = match &owed.body {
            ReplyBody::Saved(frame)
            | ReplyBody::Free(frame)
            | ReplyBody::Recovery(frame)
            | ReplyBody::FrameError(frame) => &self.frames[*frame][..reply.reply_len],
            ReplyBody::Error(header) => &header[..],
            ReplyBody::ShortError => &self.replies.short_errors[slot][..reply.reply_len],
        };
        if let Err(write_err) = Self::write_buf_at(
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            backend,
            0,
            bytes,
        ) && !Self::buf_holds(msg_ap, msg_gpa, msg_bar2_off, msg_buf_bytes, backend, bytes)
        {
            return Err(write_err);
        }
        let mut resp_id_bytes = [0u8; 4];
        wr_u32(&mut resp_id_bytes, 0, reply.request_id);
        backend.write_guest_mem(resp_gpa, &resp_id_bytes)?;
        self.raise_vf_irq(VF_CPU_DOORBELL_LEAF, VF_CPU_DOORBELL_BIT, backend);
        self.stats.rpc_calls = self.stats.rpc_calls.saturating_add(1);
        self.stats.last_rpc_function = reply.stat_func;
        self.stats.last_rpc_sequence = reply.stat_seq;
        self.stats.last_rpc_result = reply.status;
        if reply.status != rpc_result::SUCCESS {
            self.stats.rpc_errors = self.stats.rpc_errors.saturating_add(1);
        }
        if self.replies.acknowledged(slot) {
            self.had_abandoned_rpc_reply = true;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_and_publish_dispatched_reply<B: VgpuHostBackend>(
        &mut self,
        request_id: u32,
        mut hdr: RpcHeader,
        reply_len: usize,
        status: u32,
        staging: usize,
        backend: &mut B,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        resp_gpa: u64,
    ) -> Result<(), i32> {
        hdr.rpc_result = status;
        if hdr.rpc_result_private == rpc_result::RPC_PENDING {
            hdr.rpc_result_private = status;
        }
        let _ = hdr.encode(&mut self.frames[staging][..RPC_HEADER_BYTES]);
        let reply = PendingRpcReply {
            request_id,
            reply_len,
            stat_func: hdr.function,
            stat_seq: hdr.sequence,
            status,
        };
        let recovery = self.request_may_settle_publication(hdr.function);
        let slot = self.replies.record(
            reply,
            ReplyBody::dispatched(hdr.function, staging, recovery),
        )?;
        self.publish_owed_reply(
            slot,
            backend,
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            resp_gpa,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_rpc_error_and_ack<B: VgpuHostBackend>(
        &mut self,
        backend: &mut B,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        resp_gpa: u64,
        request_id: u32,
        mut err_hdr: RpcHeader,
        stat_func: u32,
        stat_seq: u32,
        status: u32,
    ) -> Result<(), i32> {
        err_hdr.length = RPC_HEADER_BYTES as u32;
        err_hdr.rpc_result = status;
        err_hdr.rpc_result_private = status;
        let mut header = [0u8; RPC_HEADER_BYTES];
        err_hdr.encode(&mut header).map_err(|_| -22)?;
        let reply = PendingRpcReply {
            request_id,
            reply_len: RPC_HEADER_BYTES,
            stat_func,
            stat_seq,
            status,
        };
        let slot = self.replies.record(reply, ReplyBody::Error(header))?;
        self.large_rpc_active = false;
        self.publish_owed_reply(
            slot,
            backend,
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            resp_gpa,
        )
    }

    /// A well-formed FREE behind a saved reply whose control publication is still pending at the PF
    /// runs in `frame`, which holds neither an owed reply nor an active continuation, and keeps its
    /// whole declared reply. If the PF reports that channel publication cleared (the FREE retired
    /// its channel), the saved reply is rewritten to `INVALID_ADDRESS` when retired invalid or
    /// dropped otherwise; older owed replies stay until the guest acknowledges this reply.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn free_behind_saved_reply<B: VgpuHostBackend>(
        &mut self,
        rpc: RpcHeader,
        frame: usize,
        request_id: u32,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        resp_gpa: u64,
        backend: &mut B,
    ) -> Result<(), i32> {
        let reply_len = rpc.length as usize;
        Self::read_buf_at(
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            backend,
            RPC_HEADER_BYTES as u64,
            &mut self.frames[frame][RPC_HEADER_BYTES..reply_len],
        )?;
        let channel_pub_was_pending = backend.channel_publication_pending();
        let params = &mut self.frames[frame][RPC_HEADER_BYTES..];
        let status = backend.rm_free(rd_u32(params, 0), rd_u32(params, 4), rd_u32(params, 8));
        wr_u32(params, 12, status);
        if channel_pub_was_pending && !backend.channel_publication_pending() {
            if backend.take_retired_control_publication_invalid_address() {
                self.record_invalid_address_on_saved_control();
            } else if self.replies.drop_where(|o| {
                matches!(o.body, ReplyBody::Saved(_)) && o.reply.status == rpc_result::SUCCESS
            }) {
                self.had_abandoned_rpc_reply = true;
            }
        }
        self.record_and_publish_dispatched_reply(
            request_id,
            rpc,
            reply_len,
            status,
            frame,
            backend,
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            resp_gpa,
        )
    }

    /// A FREE arriving behind a saved reply whose control publication the PF still holds.
    fn free_behind_pending_publication<B: VgpuHostBackend>(
        &self,
        hdr: &[u8],
        msg_buf_bytes: usize,
        backend: &B,
    ) -> Option<(RpcHeader, usize)> {
        let free = RpcHeader::decode(hdr).ok().filter(|h| {
            h.function == vgpu_func::FREE && free_frame_valid(h.length as usize, msg_buf_bytes)
        })?;
        let continuation = self.large_rpc_active.then_some(self.large_rpc_frame);
        let frame = self
            .replies
            .spare_frames()
            .find(|&f| Some(f) != continuation)?;
        (self.replies.has_room()
            && self.replies.saved().is_some()
            && backend.control_publication_pending())
        .then_some((free, frame))
    }

    /// Selects a staging frame not held by any owed reply or active continuation (or the
    /// continuation's own frame when `continuing`). Before an ordinary request is read while a
    /// saved reply's PF control publication is pending, completes that publication first.
    #[allow(clippy::too_many_arguments)]
    fn stage_beside_owed_replies<B: VgpuHostBackend>(
        &mut self,
        request_id: u32,
        decoded_hdr: Option<RpcHeader>,
        continuing: bool,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        backend: &mut B,
    ) -> Result<(), i32> {
        let continuation = self.large_rpc_active.then_some(self.large_rpc_frame);
        if let (true, Some(frame)) = (continuing, continuation) {
            self.staging = frame;
        } else if self.replies.holds(self.staging) || continuation == Some(self.staging) {
            self.staging = self
                .replies
                .spare_frames()
                .find(|&f| Some(f) != continuation)
                .ok_or(-16)?;
        }
        if self.replies.saved().is_some() && backend.control_publication_pending() {
            match self.header_may_settle_publication(
                request_id,
                decoded_hdr,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                backend,
            )? {
                Some(true) => {}
                Some(false) => self.try_complete_control_publication(backend)?,
                None => return Err(-16),
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn header_is_fragmented_primary<B: VgpuHostBackend>(
        h: RpcHeader,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        backend: &mut B,
    ) -> Result<bool, i32> {
        let frame_len = h.length as usize;
        let (off, base, needs_full_reply) =
            if h.function == vgpu_func::ALLOC_MEMORY && frame_len >= RPC_HEADER_BYTES + 0x3c {
                (0x38usize, RPC_HEADER_BYTES + 0x40, false)
            } else if h.function == vgpu_func::GSP_RM_CONTROL
                && frame_len >= VGPU_MAX_SINGLE_RPC_BYTES
                && frame_len >= RPC_HEADER_BYTES + 0x28
            {
                (0x10usize, RPC_HEADER_BYTES + 0x28, true)
            } else if h.function == vgpu_func::ALLOC_OBJECT
                && frame_len >= VGPU_MAX_SINGLE_RPC_BYTES
                && frame_len >= RPC_HEADER_BYTES + 0x18
            {
                (0x10usize, RPC_HEADER_BYTES + 0x18, true)
            } else {
                return Ok(false);
            };
        let mut word = [0u8; 4];
        Self::read_buf_at(
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            backend,
            (RPC_HEADER_BYTES + off) as u64,
            &mut word,
        )?;
        let raw = rd_u32(&word, 0);
        let total = if h.function == vgpu_func::ALLOC_MEMORY {
            base + ((raw >> 16) as usize).saturating_mul(8)
        } else {
            base.saturating_add(raw as usize)
        };
        let max_allowed = if needs_full_reply {
            msg_buf_bytes.min(VGPU_MAX_RPC_FRAME_BYTES)
        } else {
            VGPU_MAX_RPC_FRAME_BYTES
        };
        Ok(total > frame_len && total <= max_allowed)
    }

    /// Classifies an incoming header while a saved reply is fenced behind a pending PF control
    /// publication: `Some(true)` may settle/bypass the publication, `Some(false)` is a valid
    /// non-settling request that must wait for publication completion, and `None` is a malformed,
    /// unknown, competing-primary, or mismatched-continuation doorbell that must be rejected
    /// without touching the pending publication.
    #[allow(clippy::too_many_arguments)]
    fn header_may_settle_publication<B: VgpuHostBackend>(
        &self,
        request_id: u32,
        hdr: Option<RpcHeader>,
        msg_ap: VgpuBufAperture,
        msg_gpa: Option<u64>,
        msg_bar2_off: u64,
        msg_buf_bytes: usize,
        backend: &mut B,
    ) -> Result<Option<bool>, i32> {
        let Some(h) = hdr else {
            return Ok(None);
        };
        if !request_frame_valid(h.function, h.length as usize, msg_buf_bytes) {
            return Ok(None);
        }
        if h.function == vgpu_func::CONTINUATION_RECORD {
            if !self.large_rpc_active || h.sequence != self.large_rpc_next_seq {
                return Ok(None);
            }
            return Ok(Some(
                self.request_may_settle_publication(self.large_rpc_hdr.function),
            ));
        }
        if !is_known_rpc_function(h.function) {
            return Ok(None);
        }
        if self.large_rpc_active
            && self.large_rpc_request_id != request_id
            && Self::header_is_fragmented_primary(
                h,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                backend,
            )?
        {
            return Ok(None);
        }
        if h.function == vgpu_func::FREE {
            return Ok(free_frame_valid(h.length as usize, msg_buf_bytes).then_some(true));
        }
        if matches!(
            h.function,
            vgpu_func::SET_PAGE_DIRECTORY | vgpu_func::UNSET_PAGE_DIRECTORY
        ) {
            return Ok(Some(true));
        }
        if matches!(
            h.function,
            vgpu_func::GSP_RM_CONTROL | vgpu_func::RM_API_CONTROL
        ) {
            let mut cmd_bytes = [0u8; 4];
            Self::read_buf_at(
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                backend,
                (RPC_HEADER_BYTES + 0x08) as u64,
                &mut cmd_bytes,
            )?;
            let cmd = rd_u32(&cmd_bytes, 0);
            return Ok(Some(matches!(
                cmd,
                CTRL_CMD_DMA_SET_PAGE_DIRECTORY | CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY
            )));
        }
        Ok(Some(false))
    }

    fn short_page_directory_control_reply_len(
        &self,
        function: u32,
        payload_len: usize,
    ) -> Option<usize> {
        if !matches!(
            function,
            vgpu_func::GSP_RM_CONTROL | vgpu_func::RM_API_CONTROL
        ) {
            return None;
        }
        let (hdr_len, size_off) = if function == vgpu_func::GSP_RM_CONTROL {
            (0x28usize, 0x10usize)
        } else {
            (0x20usize, 0x18usize)
        };
        if payload_len < hdr_len {
            return None;
        }
        let payload = &self.frames[self.staging][RPC_HEADER_BYTES..RPC_HEADER_BYTES + payload_len];
        let cmd = rd_u32(payload, 0x08);
        let min_params = match cmd {
            CTRL_CMD_DMA_SET_PAGE_DIRECTORY => Some(32usize),
            CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY => Some(8usize),
            _ => None,
        }?;
        let avail_params_size = payload_len.saturating_sub(hdr_len);
        let declared_params_size = rd_u32(payload, size_off) as usize;
        let effective_params_size = declared_params_size.min(avail_params_size);
        (effective_params_size < min_params)
            .then_some(RPC_HEADER_BYTES + hdr_len + effective_params_size)
    }

    fn request_may_settle_publication(&self, function: u32) -> bool {
        if matches!(
            function,
            vgpu_func::FREE | vgpu_func::SET_PAGE_DIRECTORY | vgpu_func::UNSET_PAGE_DIRECTORY
        ) {
            return true;
        }
        if matches!(
            function,
            vgpu_func::GSP_RM_CONTROL | vgpu_func::RM_API_CONTROL
        ) {
            let cmd = rd_u32(&self.frames[self.staging], RPC_HEADER_BYTES + 0x08);
            return matches!(
                cmd,
                CTRL_CMD_DMA_SET_PAGE_DIRECTORY | CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY
            );
        }
        false
    }

    /// Admits a validated request for dispatch, completing any pending PF control publication
    /// except for `FREE` or a confirming page-directory control (which may settle a PF hold while
    /// preserving any owed reply).
    fn admit_request<B: VgpuHostBackend>(
        &mut self,
        function: u32,
        backend: &mut B,
    ) -> Result<(), i32> {
        let may_settle = self.request_may_settle_publication(function);
        let pub_pending = backend.control_publication_pending();
        if !may_settle && pub_pending {
            self.try_complete_control_publication(backend)?;
        }
        if may_settle && pub_pending && self.replies.pending() {
            if !self.replies.has_room() {
                return Err(-16);
            }
        } else {
            let _ = backend.take_retired_control_publication_invalid_address();
            self.had_abandoned_rpc_reply |= self.replies.clear();
            self.large_rpc_active = false;
        }
        Ok(())
    }

    fn service_message_doorbell<B: VgpuHostBackend>(&mut self, backend: &mut B) -> Result<(), i32> {
        if self.teardown_pending || !self.setup_complete {
            return Err(-19);
        }
        let Some(ctrl_gpa) = self.ctrl_buf_gpa else {
            return Err(-19);
        };
        let Some(resp_gpa) = self.response_buf_gpa else {
            return Err(-19);
        };
        let msg_ap = self.msg_buf_aperture;
        let msg_gpa = self.msg_buf_gpa;
        let msg_bar2_off = self.msg_buf_bar2_offset;
        let msg_buf_bytes = self.msg_buf_bytes;
        if msg_ap == VgpuBufAperture::Invalid || msg_buf_bytes < RPC_HEADER_BYTES {
            return Err(-19);
        }

        // Read requestId from VGPU_GSP_CTRL_BUF_V1.
        let mut ctrl_hdr = [0u8; 16];
        backend.read_guest_mem(ctrl_gpa, &mut ctrl_hdr)?;
        let request_id = rd_u32(&ctrl_hdr, 0x04);

        // A retry of a request the mediator still owes a reply is answered from its own entry.
        if let Some(slot) = self.replies.find(request_id) {
            return self.publish_owed_reply(
                slot,
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
            );
        }

        // Read the raw 32-byte "VRPC" header at msgBuf + 0.
        let mut hdr_bytes = [0u8; RPC_HEADER_BYTES];
        Self::read_buf_at(
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            backend,
            0,
            &mut hdr_bytes,
        )?;
        if let Some((free, frame)) =
            self.free_behind_pending_publication(&hdr_bytes, msg_buf_bytes, backend)
        {
            return self.free_behind_saved_reply(
                free,
                frame,
                request_id,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
                backend,
            );
        }
        let decoded_hdr = RpcHeader::decode(&hdr_bytes).ok();
        let continuing = decoded_hdr.is_some_and(|h| h.function == vgpu_func::CONTINUATION_RECORD);
        self.stage_beside_owed_replies(
            request_id,
            decoded_hdr,
            continuing,
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            backend,
        )?;
        let staging = self.staging;
        let mut rpc = match decoded_hdr {
            Some(h) => h,
            None => {
                let raw_w0 = rd_u32(&hdr_bytes, 0);
                let raw_w1 = rd_u32(&hdr_bytes, 4);
                let err_hdr = RpcHeader::request(0, 0, 0, self.gfid);
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    err_hdr,
                    raw_w0,
                    raw_w1,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            }
        };

        if rpc.function == vgpu_func::CONTINUATION_RECORD {
            if !self.large_rpc_active || rpc.sequence != self.large_rpc_next_seq {
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    rpc,
                    rpc.function,
                    rpc.sequence,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            }

            let rpc_len = rpc.length as usize;
            let remaining = self
                .large_rpc_expected
                .saturating_sub(self.large_rpc_received);
            if rpc_len < RPC_HEADER_BYTES || rpc_len > msg_buf_bytes {
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    rpc,
                    rpc.function,
                    rpc.sequence,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            }
            let chunk_len = rpc_len - RPC_HEADER_BYTES;
            if chunk_len > remaining
                || self
                    .large_rpc_received
                    .checked_add(chunk_len)
                    .is_none_or(|end| end > VGPU_MAX_RPC_FRAME_BYTES)
            {
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    rpc,
                    rpc.function,
                    rpc.sequence,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            }
            if chunk_len > 0 {
                Self::read_buf_at(
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    backend,
                    RPC_HEADER_BYTES as u64,
                    &mut self.frames[staging]
                        [self.large_rpc_received..self.large_rpc_received + chunk_len],
                )?;
            }
            if chunk_len == remaining {
                self.admit_request(self.large_rpc_hdr.function, backend)?;
                self.large_rpc_active = false;
            }
            self.large_rpc_received += chunk_len;
            self.large_rpc_next_seq = self.large_rpc_next_seq.wrapping_add(1);

            if self.large_rpc_received < self.large_rpc_expected {
                // Wait for subsequent CONTINUATION_RECORD chunks before dispatching.
                return Ok(());
            }

            let mut primary_hdr = self.large_rpc_hdr;
            let payload_len = self.large_rpc_received.saturating_sub(RPC_HEADER_BYTES);
            let status = self.dispatch_vrpc(&mut primary_hdr, payload_len, backend);

            // Write the full reassembled reply contiguously into `msgBuf` (up to negotiated
            // `msg_buf_bytes`) so bidirectional fragmented RPCs (`GSP_RM_CONTROL`, `ALLOC_OBJECT`)
            // deliver output bytes past 4096 in a single guest-compatible transfer.
            let write_len = self.large_rpc_received.min(msg_buf_bytes);
            primary_hdr.length = write_len as u32;
            return self.record_and_publish_dispatched_reply(
                request_id,
                primary_hdr,
                write_len,
                status,
                staging,
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
            );
        }

        let frame_len = rpc.length as usize;
        if !request_frame_valid(rpc.function, frame_len, msg_buf_bytes) {
            return self.write_rpc_error_and_ack(
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
                request_id,
                rpc,
                rpc.function,
                rpc.sequence,
                rpc_result::RPC_INVALID_MESSAGE_FORMAT,
            );
        }
        if frame_len > RPC_HEADER_BYTES {
            Self::read_buf_at(
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                backend,
                RPC_HEADER_BYTES as u64,
                &mut self.frames[staging][RPC_HEADER_BYTES..frame_len],
            )?;
        }
        let _ = rpc.encode(&mut self.frames[staging][..RPC_HEADER_BYTES]);

        // Extend frame read/write length beyond fixed `rpc.length` for `RM_API_CONTROL` (204)
        // (`0x20 + paramsSize`) and `GSP_RM_ALLOC` (103) (`0x20 + paramsSize`) (`rpc.c:6019, 11773`).
        // The two messages only differ in where the params size lives.
        let control_offset = if frame_len >= RPC_HEADER_BYTES + 0x20 {
            match rpc.function {
                vgpu_func::RM_API_CONTROL => Some(0x18),
                vgpu_func::GSP_RM_ALLOC => Some(0x14),
                _ => None,
            }
        } else {
            None
        };
        let mut effective_len = frame_len;
        if let Some(params_offset) = control_offset {
            let params_size =
                rd_u32(&self.frames[staging][RPC_HEADER_BYTES..], params_offset) as usize;
            let Some(full_len) = (RPC_HEADER_BYTES + 0x20)
                .checked_add(params_size)
                .map(|n| n.max(frame_len))
            else {
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    rpc,
                    rpc.function,
                    rpc.sequence,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            };
            if full_len > msg_buf_bytes || full_len > VGPU_MAX_RPC_FRAME_BYTES {
                return self.write_rpc_error_and_ack(
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                    request_id,
                    rpc,
                    rpc.function,
                    rpc.sequence,
                    rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                );
            }
            if full_len > frame_len {
                Self::read_buf_at(
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    backend,
                    frame_len as u64,
                    &mut self.frames[staging][frame_len..full_len],
                )?;
                effective_len = full_len;
            }
        } else {
            // Check whether `_issueRpcLarge` / `_issuePteDescRpc` fragmented this RPC across
            // subsequent `CONTINUATION_RECORD` (71) messages.
            let expected_total = if rpc.function == vgpu_func::ALLOC_MEMORY
                && frame_len >= RPC_HEADER_BYTES + 0x3c
            {
                let pte_count =
                    (rd_u32(&self.frames[staging][RPC_HEADER_BYTES..], 0x38) >> 16) as usize;
                Some((RPC_HEADER_BYTES + 0x40 + pte_count.saturating_mul(8), false))
            } else if rpc.function == vgpu_func::GSP_RM_CONTROL
                && frame_len >= VGPU_MAX_SINGLE_RPC_BYTES
                && frame_len >= RPC_HEADER_BYTES + 0x28
            {
                let params_size = rd_u32(&self.frames[staging][RPC_HEADER_BYTES..], 0x10) as usize;
                Some(((RPC_HEADER_BYTES + 0x28).saturating_add(params_size), true))
            } else if rpc.function == vgpu_func::ALLOC_OBJECT
                && frame_len >= VGPU_MAX_SINGLE_RPC_BYTES
                && frame_len >= RPC_HEADER_BYTES + 0x18
            {
                let param_len = rd_u32(&self.frames[staging][RPC_HEADER_BYTES..], 0x10) as usize;
                Some(((RPC_HEADER_BYTES + 0x18).saturating_add(param_len), true))
            } else {
                None
            };

            if let Some((total, needs_full_reply)) = expected_total {
                if total > frame_len {
                    let max_allowed = if needs_full_reply {
                        msg_buf_bytes.min(VGPU_MAX_RPC_FRAME_BYTES)
                    } else {
                        VGPU_MAX_RPC_FRAME_BYTES
                    };
                    if total <= max_allowed {
                        if self.large_rpc_active && self.large_rpc_request_id != request_id {
                            return Err(-16);
                        }
                        self.large_rpc_active = true;
                        self.large_rpc_request_id = request_id;
                        self.large_rpc_frame = staging;
                        self.large_rpc_hdr = rpc;
                        self.large_rpc_expected = total;
                        self.large_rpc_received = frame_len;
                        self.large_rpc_next_seq = rpc.sequence.wrapping_add(1);
                        return Ok(());
                    }
                    return self.write_rpc_error_and_ack(
                        backend,
                        msg_ap,
                        msg_gpa,
                        msg_bar2_off,
                        msg_buf_bytes,
                        resp_gpa,
                        request_id,
                        rpc,
                        rpc.function,
                        rpc.sequence,
                        rpc_result::RPC_INVALID_MESSAGE_FORMAT,
                    );
                }
            }
        }

        let payload_len = effective_len.saturating_sub(RPC_HEADER_BYTES);
        if let Some(err_status) = pre_admit_payload_error(
            rpc.function,
            &self.frames[staging][RPC_HEADER_BYTES..RPC_HEADER_BYTES + payload_len],
        ) {
            return self.write_rpc_error_and_ack(
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
                request_id,
                rpc,
                rpc.function,
                rpc.sequence,
                err_status,
            );
        }

        if let Some(reply_len) =
            self.short_page_directory_control_reply_len(rpc.function, payload_len)
        {
            if !self.replies.has_room() {
                return Err(-16);
            }
            if !backend.control_publication_pending() {
                self.large_rpc_active = false;
            }
            let status = self.dispatch_vrpc(&mut rpc, payload_len, backend);
            rpc.length = reply_len as u32;
            rpc.rpc_result = status;
            if rpc.rpc_result_private == rpc_result::RPC_PENDING {
                rpc.rpc_result_private = status;
            }
            let _ = rpc.encode(&mut self.frames[staging][..RPC_HEADER_BYTES]);
            let reply = PendingRpcReply {
                request_id,
                reply_len,
                stat_func: rpc.function,
                stat_seq: rpc.sequence,
                status,
            };
            let slot = self
                .replies
                .record_short_error(reply, &self.frames[staging][..reply_len])?;
            return self.publish_owed_reply(
                slot,
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
            );
        }

        if rpc.function == vgpu_func::SET_GUEST_SYSTEM_INFO && payload_len >= 8 {
            let payload = &self.frames[staging][RPC_HEADER_BYTES..RPC_HEADER_BYTES + payload_len];
            if (rd_u32(payload, 0), rd_u32(payload, 4))
                < (VGX_MAJOR_VERSION_NUMBER_620, VGX_MINOR_VERSION_NUMBER_620)
            {
                rpc.rpc_result = rpc_result::NOT_SUPPORTED;
                rpc.rpc_result_private = rpc_result::NOT_SUPPORTED;
                let _ = rpc.encode(&mut self.frames[staging][..RPC_HEADER_BYTES]);
                let reply = PendingRpcReply {
                    request_id,
                    reply_len: effective_len,
                    stat_func: rpc.function,
                    stat_seq: rpc.sequence,
                    status: rpc_result::NOT_SUPPORTED,
                };
                let slot = if effective_len <= SHORT_ERROR_INLINE_BYTES {
                    self.replies
                        .record_short_error(reply, &self.frames[staging][..effective_len])?
                } else {
                    self.replies.record(reply, ReplyBody::FrameError(staging))?
                };
                return self.publish_owed_reply(
                    slot,
                    backend,
                    msg_ap,
                    msg_gpa,
                    msg_bar2_off,
                    msg_buf_bytes,
                    resp_gpa,
                );
            }
        }

        if !is_known_rpc_function(rpc.function) {
            return self.write_rpc_error_and_ack(
                backend,
                msg_ap,
                msg_gpa,
                msg_bar2_off,
                msg_buf_bytes,
                resp_gpa,
                request_id,
                rpc,
                rpc.function,
                rpc.sequence,
                rpc_result::RPC_UNKNOWN_FUNCTION,
            );
        }

        self.admit_request(rpc.function, backend)?;
        let status = self.dispatch_vrpc(&mut rpc, payload_len, backend);
        self.record_and_publish_dispatched_reply(
            request_id,
            rpc,
            effective_len,
            status,
            staging,
            backend,
            msg_ap,
            msg_gpa,
            msg_bar2_off,
            msg_buf_bytes,
            resp_gpa,
        )
    }

    fn dispatch_vrpc<B: VgpuHostBackend>(
        &mut self,
        rpc: &mut RpcHeader,
        payload_len: usize,
        backend: &mut B,
    ) -> u32 {
        let payload =
            &mut self.frames[self.staging][RPC_HEADER_BYTES..RPC_HEADER_BYTES + payload_len];
        match rpc.function {
            vgpu_func::NOP => rpc_result::SUCCESS,

            vgpu_func::SET_GUEST_SYSTEM_INFO => {
                if payload.len() < 8 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let guest_major = rd_u32(payload, 0);
                let guest_minor = rd_u32(payload, 4);
                if (guest_major, guest_minor)
                    < (VGX_MAJOR_VERSION_NUMBER_620, VGX_MINOR_VERSION_NUMBER_620)
                {
                    rpc.rpc_result_private = rpc_result::NOT_SUPPORTED;
                    return rpc_result::NOT_SUPPORTED;
                }
                self.negotiated_vgx_major = guest_major.min(VGX_MAJOR_VERSION_NUMBER_620);
                self.negotiated_vgx_minor = if guest_major <= VGX_MAJOR_VERSION_NUMBER_620 {
                    guest_minor
                } else {
                    VGX_MINOR_VERSION_NUMBER_620
                };
                wr_u32(payload, 0, self.negotiated_vgx_major);
                wr_u32(payload, 4, self.negotiated_vgx_minor);
                let st = backend.set_guest_system_info(
                    self.negotiated_vgx_major,
                    self.negotiated_vgx_minor,
                    self.guest_os_type,
                );
                rpc.rpc_result_private = st;
                st
            }

            vgpu_func::SET_GUEST_SYSTEM_INFO_EXT => {
                // `rpc_set_guest_system_info_ext_v30_06`:
                // +0x000 guestDriverBranch[0x100], +0x100 domain(u32), +0x104 bus(u16),
                // +0x106 device(u16), +0x108 gridBuildCsp(u32), +0x10c bGuestClkDomainEnumStyleEnabled(u32)
                if payload.len() < 0x10c {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                self.guest_domain = rd_u32(payload, 0x100);
                self.guest_bus = crate::le::idx::u16(payload, 0x104);
                self.guest_device = crate::le::idx::u16(payload, 0x106);
                self.guest_grid_build_csp = rd_u32(payload, 0x108);
                self.guest_clk_domain_enum_style = if payload.len() >= 0x110 {
                    rd_u32(payload, 0x10c)
                } else {
                    0
                };
                backend.set_guest_system_info_ext(
                    self.guest_domain,
                    self.guest_bus,
                    self.guest_device,
                    self.guest_grid_build_csp,
                    self.guest_clk_domain_enum_style,
                )
            }

            vgpu_func::GET_STATIC_DATA => {
                if payload.len() < 8 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let off = rd_u32(payload, 0);
                let size = (rd_u32(payload, 4) as usize).min(payload.len().saturating_sub(8));
                backend.get_static_data(&self.profile, off, &mut payload[8..8 + size])
            }

            vgpu_func::GET_CONSOLIDATED_GR_STATIC_INFO => {
                if payload.len() < 8 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let off = rd_u32(payload, 0);
                let size = (rd_u32(payload, 4) as usize).min(payload.len().saturating_sub(8));
                backend.get_consolidated_gr_static_info(
                    &self.profile,
                    off,
                    &mut payload[8..8 + size],
                )
            }

            vgpu_func::GET_GSP_STATIC_INFO => backend.get_gsp_static_info(&self.profile, payload),

            vgpu_func::GET_STATIC_INFO
            | vgpu_func::GET_STATIC_INFO2
            | vgpu_func::GET_STATIC_PSTATE_INFO => rpc_result::NOT_SUPPORTED,

            vgpu_func::ALLOC_ROOT => {
                if payload.len() < 8 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0);
                let st =
                    backend.rm_alloc(h_client, h_client, h_client, rm_class::NV01_ROOT, payload);
                rpc.rpc_result_private = st;
                st
            }

            vgpu_func::ALLOC_SHARE_DEVICE => {
                // `rpc_alloc_share_device_v03_00` (`g_rpc-structures.h:355-361`):
                // +0x00 hClient, +0x04 hDevice, +0x08 hClass, +0x0c pad[4], +0x10 NV_DEVICE_ALLOCATION_PARAMETERS_v03_00 (48 B).
                if payload.len() < 0x10 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                let h_class = rd_u32(payload, 0x08);
                let wire = &payload[0x10..];
                // Repack `NV_DEVICE_ALLOCATION_PARAMETERS_v03_00` (48 B) -> SDK `NV0080_ALLOC_PARAMETERS` (56 B).
                let mut sdk_dev = [0u8; 56];
                if wire.len() >= 48 {
                    wr_u32(&mut sdk_dev, 0x00, 0); // deviceId = 0
                    wr_u32(&mut sdk_dev, 0x04, rd_u32(wire, 0x08)); // hClientShare
                    wr_u32(&mut sdk_dev, 0x08, rd_u32(wire, 0x0c)); // hTargetClient
                    wr_u32(&mut sdk_dev, 0x0c, rd_u32(wire, 0x10)); // hTargetDevice
                    wr_u32(&mut sdk_dev, 0x10, rd_u32(wire, 0x14)); // flags
                    wr_u64(&mut sdk_dev, 0x18, rd_u64(wire, 0x18)); // vaSpaceSize
                    wr_u32(&mut sdk_dev, 0x30, rd_u32(wire, 0x20)); // vaMode
                }
                backend.rm_alloc(h_client, h_client, h_device, h_class, &mut sdk_dev)
            }

            vgpu_func::ALLOC_SUBDEVICE => {
                // `rpc_alloc_subdevice_v08_01` (`g_rpc-structures.h:243-247`):
                // +0x00 subDeviceInst, +0x04 pad[4], +0x08 hRoot, +0x0c hObjectParent,
                // +0x10 hObjectNew, +0x14 hClass, +0x18 pAllocParms(u64), +0x20 status.
                if payload.len() < 36 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x08);
                let h_parent = rd_u32(payload, 0x0c);
                let h_object = rd_u32(payload, 0x10);
                let h_class = rd_u32(payload, 0x14);
                let st = backend.rm_alloc(h_client, h_parent, h_object, h_class, &mut payload[..4]);
                wr_u32(payload, 0x20, st);
                st
            }

            vgpu_func::ALLOC_OBJECT => {
                // `rpc_alloc_object_v2C_01` (`g_rpc-structures.h:191-199`):
                // +0x00 hClient, +0x04 hParent, +0x08 hObject, +0x0c hClass,
                // +0x10 param_len, +0x14 pad[4], +0x18 params[]
                if payload.len() < 24 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_parent = rd_u32(payload, 0x04);
                let h_object = rd_u32(payload, 0x08);
                let guest_class = rd_u32(payload, 0x0c);
                let declared_param_len = rd_u32(payload, 0x10) as usize;
                if declared_overruns(payload, 0x10, 24) {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let param_len = declared_param_len;
                let host_class = Self::map_class(&mut self.stats, guest_class);
                if host_class == rm_class::FERMI_VASPACE_A && param_len >= 32 {
                    // Repack `alloc_object_FERMI_VASPACE_A_v2B_04` (40 B) -> SDK `NV_VASPACE_ALLOCATION_PARAMETERS` (56 B).
                    let wire = &mut payload[24..24 + param_len];
                    let mut sdk_vas = [0u8; 56];
                    wr_u32(&mut sdk_vas, 0x00, rd_u32(wire, 0x00)); // index
                    wr_u32(&mut sdk_vas, 0x04, rd_u32(wire, 0x04)); // flags
                    wr_u64(&mut sdk_vas, 0x08, rd_u64(wire, 0x08)); // vaSize
                    wr_u32(&mut sdk_vas, 0x20, rd_u32(wire, 0x10)); // bigPageSize
                    wr_u64(&mut sdk_vas, 0x28, rd_u64(wire, 0x18)); // vaBase
                    if wire.len() >= 36 {
                        wr_u32(&mut sdk_vas, 0x30, rd_u32(wire, 0x20)); // pasid
                    }
                    let st =
                        backend.rm_alloc(h_client, h_parent, h_object, host_class, &mut sdk_vas);
                    if st == rpc_result::SUCCESS {
                        wr_u64(wire, 0x08, rd_u64(&sdk_vas, 0x08));
                        wr_u64(wire, 0x18, rd_u64(&sdk_vas, 0x28));
                    }
                    st
                } else if host_class == rm_class::KEPLER_CHANNEL_GROUP_A && declared_param_len == 12
                {
                    // Repack `param_KEPLER_CHANNEL_GROUP_A` (12 B: hObjectError, hVASpace, engineType;
                    // `rpc.c:2852-2861`) -> SDK `NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS` (32 B on R620;
                    // `vf_alloc_params_for_firmware` truncates the zeroed tail to 20 B on R580).
                    let wire = &payload[24..24 + 12];
                    let mut sdk_tsg = [0u8; 32];
                    wr_u32(&mut sdk_tsg, 0x00, rd_u32(wire, 0x00)); // hObjectError
                    wr_u32(&mut sdk_tsg, 0x08, rd_u32(wire, 0x04)); // hVASpace
                    wr_u32(&mut sdk_tsg, 0x0c, rd_u32(wire, 0x08)); // engineType
                    backend.rm_alloc(h_client, h_parent, h_object, host_class, &mut sdk_tsg)
                } else {
                    backend.rm_alloc(
                        h_client,
                        h_parent,
                        h_object,
                        host_class,
                        &mut payload[24..24 + param_len],
                    )
                }
            }

            vgpu_func::ALLOC_EVENT => {
                // `rpc_alloc_event_v03_00` (`g_rpc-structures.h:268-277`): +0x00 hClient,
                // +0x04 hParentClient, +0x08 hChannel, +0x0c hObject, +0x10 hEvent, +0x14 hClass,
                // +0x18 notifyIndex. Allocated as `NV_RM_RPC_ALLOC_EVENT` does on a firmware client
                // (`rpc.h:340-351`): `NV0005_ALLOC_PARAMETERS` with the RM-client notify bit, no data.
                if payload.len() < 0x1c {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let mut event = [0u8; 24];
                wr_u32(&mut event, 0x00, rd_u32(payload, 0x04));
                wr_u32(&mut event, 0x08, rd_u32(payload, 0x14));
                wr_u32(
                    &mut event,
                    0x0c,
                    rd_u32(payload, 0x18) | NV01_EVENT_CLIENT_RM,
                );
                backend.rm_alloc(
                    rd_u32(payload, 0x00),
                    rd_u32(payload, 0x0c),
                    rd_u32(payload, 0x10),
                    rd_u32(payload, 0x14),
                    &mut event,
                )
            }

            vgpu_func::GSP_RM_ALLOC => {
                // `rpc_gsp_rm_alloc_v03_00` (`g_rpc-structures.h:1526`):
                // +0x00 hClient, +0x04 hParent, +0x08 hObject, +0x0c hClass,
                // +0x10 status, +0x14 paramsSize, +0x18 flags, +0x1c reserved[4], +0x20 params[]
                if payload.len() < 0x20 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_parent = rd_u32(payload, 0x04);
                let h_object = rd_u32(payload, 0x08);
                let guest_class = rd_u32(payload, 0x0c);
                let params_size =
                    (rd_u32(payload, 0x14) as usize).min(payload.len().saturating_sub(0x20));
                let host_class = Self::map_class(&mut self.stats, guest_class);
                let st = backend.rm_alloc(
                    h_client,
                    h_parent,
                    h_object,
                    host_class,
                    &mut payload[0x20..0x20 + params_size],
                );
                wr_u32(payload, 0x10, st);
                st
            }

            vgpu_func::FREE => {
                // `NVOS00_PARAMETERS_v03_00`: hRoot, hObjectParent, hObjectOld, status
                if payload.len() < FREE_PARAMS_BYTES {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_root = rd_u32(payload, 0);
                let h_parent = rd_u32(payload, 4);
                let h_object = rd_u32(payload, 8);
                let st = backend.rm_free(h_root, h_parent, h_object);
                wr_u32(payload, 12, st);
                st
            }

            vgpu_func::DUP_OBJECT => {
                // `NVOS55_PARAMETERS_v03_00`: hClient, hParent, hObject, hClientSrc, hObjectSrc, flags, status
                if payload.len() < 28 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0);
                let h_parent = rd_u32(payload, 4);
                let h_object = rd_u32(payload, 8);
                let h_client_src = rd_u32(payload, 12);
                let h_object_src = rd_u32(payload, 16);
                let flags = rd_u32(payload, 20);
                let st = backend.rm_dup_object(
                    h_client,
                    h_parent,
                    h_object,
                    h_client_src,
                    h_object_src,
                    flags,
                );
                wr_u32(payload, 24, st);
                st
            }

            vgpu_func::GSP_RM_CONTROL => {
                // `rpc_gsp_rm_control_v03_00` (`g_rpc-structures.h:1541`):
                // +0x00 hClient, +0x04 hObject, +0x08 cmd, +0x0c status, +0x10 paramsSize,
                // +0x14 rmapiRpcFlags, +0x18 rmctrlFlags, +0x1c rmctrlAccessRight, +0x20 reserved0 (u64), +0x28 params[]
                if payload.len() < 0x28 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_object = rd_u32(payload, 0x04);
                let cmd = rd_u32(payload, 0x08);
                let declared_params_size = rd_u32(payload, 0x10) as usize;
                if declared_overruns(payload, 0x10, 0x28) {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let params_size = declared_params_size;
                let st = Self::handle_rm_control(
                    &self.profile,
                    backend,
                    h_client,
                    h_object,
                    cmd,
                    &mut payload[0x28..0x28 + params_size],
                );
                wr_u32(payload, 0x0c, st);
                st
            }

            vgpu_func::RM_API_CONTROL => {
                // `rpc_rm_api_control_v`: `NVOS54_PARAMETERS_v03_00` (28B/32B aligned) + `rm_api_params` (8B) + params
                // (`NVOS54`: +0x00 hClient, +0x04 hObject, +0x08 cmd, +0x10 params (u64), +0x18 paramsSize, +0x1c status, +0x20 rm_api_params)
                if payload.len() < 0x20 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_object = rd_u32(payload, 0x04);
                let cmd = rd_u32(payload, 0x08);
                let params_size =
                    (rd_u32(payload, 0x18) as usize).min(payload.len().saturating_sub(0x20));
                let st = Self::handle_rm_control(
                    &self.profile,
                    backend,
                    h_client,
                    h_object,
                    cmd,
                    &mut payload[0x20..0x20 + params_size],
                );
                wr_u32(payload, 0x1c, st);
                st
            }

            vgpu_func::UPDATE_BAR_PDE => {
                // `UpdateBarPde_v15_00`: +0x00 barType (u32), +0x08 entryValue (u64), +0x10 entryLevelShift (u64)
                if payload.len() < 24 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let bar_type = rd_u32(payload, 0x00);
                let entry_value = rd_u64(payload, 0x08);
                let entry_shift = rd_u64(payload, 0x10);
                backend.update_bar_pde(bar_type, entry_value, entry_shift)
            }

            vgpu_func::SET_SEMA_MEM_VALIDATION_STATE => {
                backend.set_sema_mem_validation_state(payload)
            }

            vgpu_func::MAP_MEMORY_DMA => {
                // `NVOS46_PARAMETERS_v2C_05` (`g_sdk-structures.h`):
                // +0x00 hClient, +0x04 hDevice, +0x08 hDma, +0x0c hMemory,
                // +0x10 offset (u64), +0x18 length (u64), +0x20 flags (u32),
                // +0x24 kindOverride (u32), +0x28 dmaOffset (u64), +0x30 status (u32).
                if payload.len() < 0x38 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                let h_dma = rd_u32(payload, 0x08);
                let h_memory = rd_u32(payload, 0x0c);
                let offset = rd_u64(payload, 0x10);
                let length = rd_u64(payload, 0x18);
                let flags = rd_u32(payload, 0x20);
                let kind_override = rd_u32(payload, 0x24);
                let mut dma_offset = rd_u64(payload, 0x28);
                let st = backend.rm_map_memory_dma(
                    h_client,
                    h_device,
                    h_dma,
                    h_memory,
                    offset,
                    length,
                    flags,
                    kind_override,
                    &mut dma_offset,
                );
                wr_u64(payload, 0x28, dma_offset);
                wr_u32(payload, 0x30, st);
                st
            }

            vgpu_func::UNMAP_MEMORY_DMA => {
                // `NVOS47_PARAMETERS_v2C_05` (`g_sdk-structures.h:384-394`):
                // +0x00 hClient, +0x04 hDevice, +0x08 hDma, +0x0c hMemory,
                // +0x10 flags, +0x18 dmaOffset, +0x20 size, +0x28 status.
                if payload.len() < 0x2c {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                let h_dma = rd_u32(payload, 0x08);
                let h_memory = rd_u32(payload, 0x0c);
                let flags = rd_u32(payload, 0x10);
                let dma_offset = rd_u64(payload, 0x18);
                let size = rd_u64(payload, 0x20);
                let st = backend.rm_unmap_memory_dma(
                    h_client, h_device, h_dma, h_memory, flags, dma_offset, size,
                );
                wr_u32(payload, 0x28, st);
                st
            }

            vgpu_func::ALLOC_MEMORY => {
                // `rpc_alloc_memory_v30_0A` (`g_rpc-structures.h:110-124`):
                // +0x00 hClient, +0x04 hDevice, +0x08 hMemory, +0x0c hClass, +0x10 flags,
                // +0x14 pteAdjust, +0x18 format, +0x20 length, +0x28 pageCount,
                // +0x2c pageArrayGranularity, +0x30 numaNode, +0x38 pteDesc (idr/length), +0x40 pte_pde[].
                if payload.len() < 0x3c {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                let h_memory = rd_u32(payload, 0x08);
                let guest_class = rd_u32(payload, 0x0c);
                let flags = rd_u32(payload, 0x10);
                let pte_adjust = rd_u32(payload, 0x14);
                let format = rd_u32(payload, 0x18);
                let length = rd_u64(payload, 0x20);
                let page_count = rd_u32(payload, 0x28);
                let page_granularity = rd_u32(payload, 0x2c);
                let numa_node = rd_u32(payload, 0x30) as i32;
                let pte_desc_word = rd_u32(payload, 0x38);
                let idr = pte_desc_word & 0x3;
                let pte_count = ((pte_desc_word >> 16) & 0xffff) as usize;
                let avail = payload.len().saturating_sub(0x40);
                let pte_len = pte_count.saturating_mul(8).min(avail);
                let host_class = Self::map_class(&mut self.stats, guest_class);
                backend.rm_alloc_memory(
                    h_client,
                    h_device,
                    h_memory,
                    host_class,
                    flags,
                    pte_adjust,
                    format,
                    length,
                    page_count,
                    page_granularity,
                    numa_node,
                    idr,
                    &payload[0x40..0x40 + pte_len],
                )
            }

            vgpu_func::MAP_MEMORY => backend.rm_map_memory(payload),
            vgpu_func::UNMAP_MEMORY => backend.rm_unmap_memory(payload),
            vgpu_func::IDLE_CHANNELS => backend.rm_idle_channels(payload),
            vgpu_func::ALLOC_CHANNEL_DMA => {
                // `rpc_alloc_channel_dma_v1F_04` (`g_rpc-structures.h:128-137`):
                // +0x00 hClient, +0x04 hDevice, +0x08 hChannel, +0x0c hClass, +0x10 flags,
                // +0x18 NV_CHANNEL_ALLOC_PARAMS_v1F_04 (216 B), +0xf0 chid(u32).
                if payload.len() < 0xf4 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                let h_channel = rd_u32(payload, 0x08);
                let guest_class = rd_u32(payload, 0x0c);
                let flags = rd_u32(payload, 0x10);
                let host_class = Self::map_class(&mut self.stats, guest_class);
                let mut chid = rd_u32(payload, 0xf0);
                let st = backend.rm_alloc_channel_dma(
                    h_client,
                    h_device,
                    h_channel,
                    host_class,
                    flags,
                    &mut payload[0x18..0xf0],
                    &mut chid,
                );
                wr_u32(payload, 0xf0, chid);
                st
            }

            vgpu_func::GET_BRAND_CAPS => {
                if payload.len() < 4 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let st = backend.rm_control(
                    self.profile.internal_client,
                    self.profile.internal_device,
                    CTRL_CMD_GPU_GET_BRAND_CAPS,
                    &mut payload[..4],
                );
                if st == rpc_result::NOT_SUPPORTED
                    || st == rpc_result::RPC_API_CONTROL_NOT_SUPPORTED
                {
                    wr_u32(payload, 0, 0);
                    rpc_result::SUCCESS
                } else {
                    st
                }
            }

            vgpu_func::CTRL_GPFIFO_SCHEDULE => {
                // `rpc_ctrl_gpfifo_schedule_v1A_0A`: +0x00 hClient, +0x04 hObject, +0x08 cmd,
                // +0x0c bEnable (`NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS_v03_00`).
                // Physical GSP-RM expects full 3-byte `NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS`:
                // { bEnable, bSkipSubmit=0, bSkipEnable=0 }.
                if payload.len() < 0x0d {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_object = rd_u32(payload, 0x04);
                let cmd = rd_u32(payload, 0x08);
                let ctrl_cmd = if cmd != 0 {
                    cmd
                } else {
                    CTRL_CMD_CH_GPFIFO_SCHEDULE
                };
                let mut sched_params = [payload[0x0c], 0u8, 0u8];
                let st = Self::handle_rm_control(
                    &self.profile,
                    backend,
                    h_client,
                    h_object,
                    ctrl_cmd,
                    &mut sched_params,
                );
                payload[0x0c] = sched_params[0];
                st
            }

            vgpu_func::CTRL_GPU_GET_INFO_V2
            | vgpu_func::CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN
            | vgpu_func::CTRL_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX
            | vgpu_func::CTRL_PREEMPT
            | vgpu_func::CTRL_GPU_PROMOTE_CTX
            | vgpu_func::CTRL_GPU_INITIALIZE_CTX
            | vgpu_func::CTRL_GPU_EVICT_CTX
            | vgpu_func::CTRL_FB_GET_INFO_V2
            | vgpu_func::CTRL_GR_GET_CTX_BUFFER_INFO
            | vgpu_func::CTRL_KGR_GET_CTX_BUFFER_PTES
            | vgpu_func::CTRL_FB_GET_FS_INFO
            | vgpu_func::CTRL_GRMGR_GET_GR_FS_INFO
            | vgpu_func::CTRL_GET_CE_PCE_MASK
            | vgpu_func::CTRL_GET_ZBC_CLEAR_TABLE
            | vgpu_func::CTRL_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK
            | vgpu_func::CTRL_MC_SERVICE_INTERRUPTS
            | vgpu_func::CTRL_VASPACE_COPY_SERVER_RESERVED_PDES
            | vgpu_func::CTRL_DMA_SET_DEFAULT_VASPACE
            | vgpu_func::CTRL_STOP_CHANNEL
            | vgpu_func::CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB => {
                // Standard `rpc_ctrl_*` wire layout: +0x00 hClient, +0x04 hObject, +0x08 ctrlParams[]
                if payload.len() < 8 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_object = rd_u32(payload, 0x04);
                let cmd = match rpc.function {
                    vgpu_func::CTRL_GPU_GET_INFO_V2 => CTRL_CMD_GPU_GET_INFO_V2,
                    vgpu_func::CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN => {
                        CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN
                    }
                    vgpu_func::CTRL_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX => {
                        CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX
                    }
                    vgpu_func::CTRL_PREEMPT => CTRL_CMD_TSG_PREEMPT,
                    vgpu_func::CTRL_GPU_PROMOTE_CTX => CTRL_CMD_GPU_PROMOTE_CTX,
                    vgpu_func::CTRL_GPU_INITIALIZE_CTX => CTRL_CMD_GPU_INITIALIZE_CTX,
                    vgpu_func::CTRL_GPU_EVICT_CTX => CTRL_CMD_GPU_EVICT_CTX,
                    vgpu_func::CTRL_FB_GET_INFO_V2 => CTRL_CMD_FB_GET_INFO_V2,
                    vgpu_func::CTRL_GR_GET_CTX_BUFFER_INFO => CTRL_CMD_GR_GET_CTX_BUFFER_INFO,
                    vgpu_func::CTRL_KGR_GET_CTX_BUFFER_PTES => CTRL_CMD_KGR_GET_CTX_BUFFER_PTES,
                    vgpu_func::CTRL_FB_GET_FS_INFO => CTRL_CMD_FB_GET_FS_INFO,
                    vgpu_func::CTRL_GRMGR_GET_GR_FS_INFO => CTRL_CMD_GRMGR_GET_GR_FS_INFO,
                    vgpu_func::CTRL_GET_CE_PCE_MASK => CTRL_CMD_CE_GET_CE_PCE_MASK,
                    vgpu_func::CTRL_GET_ZBC_CLEAR_TABLE => CTRL_CMD_GET_ZBC_CLEAR_TABLE,
                    vgpu_func::CTRL_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK => {
                        CTRL_CMD_MASTER_GET_VIRTUAL_FUNCTION_ERROR_CONT_INTR_MASK
                    }
                    vgpu_func::CTRL_MC_SERVICE_INTERRUPTS => CTRL_CMD_MC_SERVICE_INTERRUPTS,
                    vgpu_func::CTRL_VASPACE_COPY_SERVER_RESERVED_PDES => {
                        CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES
                    }
                    vgpu_func::CTRL_DMA_SET_DEFAULT_VASPACE => CTRL_CMD_DMA_SET_DEFAULT_VASPACE,
                    vgpu_func::CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB => {
                        CTRL_CMD_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB
                    }
                    _ => CTRL_CMD_STOP_CHANNEL,
                };
                Self::handle_rm_control(
                    &self.profile,
                    backend,
                    h_client,
                    h_object,
                    cmd,
                    &mut payload[8..],
                )
            }

            vgpu_func::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS => {
                // `rpc_ctrl_internal_promote_fault_method_buffers_v1E_07`:
                // +0x00 hClient, +0x04 hObject, +0x08 NVA06C_CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS_PARAMS
                // (`methodBufferMemdesc[2]` 64 B, `bar2Addr[2]` 16 B, `numValidEntries` at +0x50,
                // plus 4 B trailing alignment padding -> 0x58 B host SDK struct).
                if payload.len() < 8 + 0x54 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_object = rd_u32(payload, 0x04);
                let num_entries = rd_u32(payload, 8 + 0x50);
                if !promote_fault_method_buffers_entries_valid(num_entries) {
                    return rpc_result::INVALID_ARGUMENT;
                }
                let mut params = [0u8; 0x58];
                let wire_len = (payload.len() - 8).min(params.len());
                crate::le::idx::copy(&mut params[..wire_len], &payload[8..8 + wire_len]);
                let st = backend.rm_control(
                    h_client,
                    h_object,
                    CTRL_CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS,
                    &mut params,
                );
                crate::le::idx::copy(&mut payload[8..8 + wire_len], &params[..wire_len]);
                st
            }

            vgpu_func::SET_PAGE_DIRECTORY => {
                // `rpc_set_page_directory_v1E_05` (`g_rpc-structures.h:458-464`):
                // +0x00 hClient, +0x04 hDevice, +0x08 pasid, +0x0c pad[4],
                // +0x10 NV0080_CTRL_DMA_SET_PAGE_DIRECTORY_PARAMS (32 B).
                if payload.len() < 0x30 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                backend.rm_control(
                    h_client,
                    h_device,
                    CTRL_CMD_DMA_SET_PAGE_DIRECTORY,
                    &mut payload[0x10..0x30],
                )
            }

            vgpu_func::UNSET_PAGE_DIRECTORY => {
                // `rpc_unset_page_directory_v1E_05` (`g_rpc-structures.h:468-473`):
                // +0x00 hClient, +0x04 hDevice,
                // +0x08 NV0080_CTRL_DMA_UNSET_PAGE_DIRECTORY_PARAMS (8 B).
                if payload.len() < 0x10 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let h_client = rd_u32(payload, 0x00);
                let h_device = rd_u32(payload, 0x04);
                backend.rm_control(
                    h_client,
                    h_device,
                    CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY,
                    &mut payload[0x08..0x10],
                )
            }

            vgpu_func::LOG => rpc_result::SUCCESS,

            vgpu_func::ALLOC_VIDMEM
            | vgpu_func::ALLOC_VIRTMEM
            | vgpu_func::ALLOC_CTX_DMA
            | vgpu_func::DMA_CONTROL
            | vgpu_func::DMA_FILL_PTE_MEM
            | vgpu_func::UPDATE_PDE_2
            | vgpu_func::UPDATE_GPU_PDES
            | vgpu_func::REGISTER_VIRTUAL_EVENT_BUFFER
            | vgpu_func::CTRL_EVENT_BUFFER_UPDATE_GET
            | vgpu_func::CTRL_FIFO_VGPU_SWRUNLIST_SUBMIT
            | vgpu_func::CTRL_FIFO_VGPU_SWRUNLIST_CHANNEL_UPDATE => rpc_result::NOT_SUPPORTED,

            vgpu_func::INVALIDATE_TLB => {
                if payload.len() < 12 {
                    return rpc_result::RPC_INVALID_MESSAGE_FORMAT;
                }
                let pdb_gpa = crate::le::idx::u64(payload, 0);
                let reg_val = rd_u32(payload, 8);
                backend.invalidate_tlb(pdb_gpa, reg_val)
            }

            vgpu_func::UNLOADING_GUEST_DRIVER => {
                let in_pm = payload.first().copied().unwrap_or(0) != 0;
                let gc6 = payload.get(1).copied().unwrap_or(0) != 0;
                let new_level = if payload.len() >= 8 {
                    rd_u32(payload, 4)
                } else {
                    0
                };
                self.boot1_probe_read_done = false;
                backend.unloading_guest_driver(in_pm, gc6, new_level)
            }

            _ => rpc_result::RPC_UNKNOWN_FUNCTION,
        }
    }

    fn map_class(stats: &mut VgpuSessionStats, guest_class: u32) -> u32 {
        let host = translate_guest_class_to_host(guest_class);
        if host != guest_class {
            stats.class_translations = stats.class_translations.saturating_add(1);
        }
        host
    }

    fn handle_rm_control<B: VgpuHostBackend>(
        profile: &VgpuStaticProfile,
        backend: &mut B,
        client: u32,
        object: u32,
        cmd: u32,
        params: &mut [u8],
    ) -> u32 {
        let st = backend.rm_control(client, object, cmd, params);
        // Ensure SM version & arch queries remain consistent with the profile.
        if st == rpc_result::SUCCESS {
            if cmd == CTRL_CMD_MC_GET_ARCH_INFO && params.len() >= 16 {
                let arch = (profile.boot42 >> 20) & 0x3f0;
                let imp = (profile.boot42 >> 20) & 0xf;
                let rev = (((profile.boot42 >> 16) & 0xf) << 4) | ((profile.boot42 >> 12) & 0xf);
                wr_u32(params, 0, arch);
                wr_u32(params, 4, imp);
                wr_u32(params, 8, rev);
            } else if cmd == CTRL_CMD_GR_GET_INFO && params.len() >= 8 {
                let count = rd_u32(params, 0) as usize;
                // Inline list check when flattened after count/ptr
                let _ = count;
            }
        }
        st
    }
}

/// Pure-Rust in-memory mock backend for unit testing the complete vGPU protocol offline.
pub struct MockVgpuHostBackend {
    pub guest_mem: [u8; 32 * 1024],
    pub fb_mem: [u8; 32 * 1024],
    pub base_gpa: u64,
    pub irqs_injected: u32,
    pub alloc_count: u32,
    pub last_alloc_host_class: u32,
    pub last_alloc_params_len: usize,
    pub last_alloc_handles: (u32, u32, u32),
    pub last_alloc_params_head: [u8; 32],
    pub last_alloc_vas_va_base: u64,
    pub last_alloc_dev_va_mode: u32,
    pub alloc_mem_count: u32,
    pub last_alloc_mem_ptes: usize,
    pub last_alloc_mem_first_pfn: u64,
    pub alloc_chan_count: u32,
    pub last_chan_chid: u32,
    pub idle_chan_count: u32,
    pub control_count: u32,
    pub last_control_handles: (u32, u32),
    pub last_control_cmd: u32,
    pub last_control_params_len: usize,
    pub last_control_params_head: [u8; 32],
    pub last_sched_params: [u8; 3],
    pub free_count: u32,
    pub unload_count: u32,
    pub dma_map_count: u32,
    pub last_dma_map_kind_override: u32,
    pub dma_unmap_count: u32,
    pub bar_pde_updates: u32,
    pub hw_doorbell_writes: u32,
    pub last_hw_doorbell_val: u32,
    pub hw_invalidate_pdb: u32,
    pub hw_read_error: i32,
    pub hw_write_error: i32,
    pub sysinfo_ext_count: u32,
}

impl MockVgpuHostBackend {
    pub const fn new(base_gpa: u64) -> Self {
        Self {
            guest_mem: [0u8; 32 * 1024],
            fb_mem: [0u8; 32 * 1024],
            base_gpa,
            irqs_injected: 0,
            alloc_count: 0,
            last_alloc_host_class: 0,
            last_alloc_params_len: 0,
            last_alloc_handles: (0, 0, 0),
            last_alloc_params_head: [0; 32],
            last_alloc_vas_va_base: 0,
            last_alloc_dev_va_mode: 0,
            alloc_mem_count: 0,
            last_alloc_mem_ptes: 0,
            last_alloc_mem_first_pfn: 0,
            alloc_chan_count: 0,
            last_chan_chid: 0,
            idle_chan_count: 0,
            control_count: 0,
            last_control_handles: (0, 0),
            last_control_cmd: 0,
            last_control_params_len: 0,
            last_control_params_head: [0; 32],
            last_sched_params: [0u8; 3],
            free_count: 0,
            unload_count: 0,
            dma_map_count: 0,
            last_dma_map_kind_override: 0,
            dma_unmap_count: 0,
            bar_pde_updates: 0,
            hw_doorbell_writes: 0,
            last_hw_doorbell_val: 0,
            hw_invalidate_pdb: 0,
            hw_read_error: 0,
            hw_write_error: 0,
            sysinfo_ext_count: 0,
        }
    }

    fn guest_slice(&self, gpa: u64, len: usize) -> Result<&[u8], i32> {
        let off = gpa.checked_sub(self.base_gpa).ok_or(-14)? as usize;
        let end = off.checked_add(len).ok_or(-14)?;
        if end > self.guest_mem.len() {
            return Err(-14);
        }
        Ok(&self.guest_mem[off..end])
    }

    fn guest_slice_mut(&mut self, gpa: u64, len: usize) -> Result<&mut [u8], i32> {
        let off = gpa.checked_sub(self.base_gpa).ok_or(-14)? as usize;
        let end = off.checked_add(len).ok_or(-14)?;
        if end > self.guest_mem.len() {
            return Err(-14);
        }
        Ok(&mut self.guest_mem[off..end])
    }
}

impl VgpuHostBackend for MockVgpuHostBackend {
    type SetupResponse = usize;
    fn prepare_setup_response(&mut self, gpa: u64, len: usize) -> Result<usize, i32> {
        self.guest_slice(gpa, len)?;
        Ok((gpa - self.base_gpa) as usize)
    }
    fn finish_setup_response(&mut self, offset: usize, response: Option<&[u8]>) {
        if let Some(r) = response {
            copy_bytes(&mut self.guest_mem[offset..offset + r.len()], r);
        }
    }
    fn read_guest_mem(&mut self, gpa: u64, dst: &mut [u8]) -> Result<(), i32> {
        let src = self.guest_slice(gpa, dst.len())?;
        copy_bytes(dst, src);
        Ok(())
    }

    fn write_guest_mem(&mut self, gpa: u64, src: &[u8]) -> Result<(), i32> {
        let dst = self.guest_slice_mut(gpa, src.len())?;
        copy_bytes(dst, src);
        Ok(())
    }

    fn read_guest_fbmem(&mut self, bar2_off: u64, dst: &mut [u8]) -> Result<(), i32> {
        let off = bar2_off as usize;
        let end = off.checked_add(dst.len()).ok_or(-14)?;
        if end > self.fb_mem.len() {
            return Err(-14);
        }
        copy_bytes(dst, &self.fb_mem[off..end]);
        Ok(())
    }

    fn write_guest_fbmem(&mut self, bar2_off: u64, src: &[u8]) -> Result<(), i32> {
        let off = bar2_off as usize;
        let end = off.checked_add(src.len()).ok_or(-14)?;
        if end > self.fb_mem.len() {
            return Err(-14);
        }
        copy_bytes(&mut self.fb_mem[off..end], src);
        Ok(())
    }

    fn hw_bar0_read32(&mut self, offset: u64) -> Result<Option<u32>, i32> {
        if self.hw_read_error != 0 {
            return Err(self.hw_read_error);
        }
        Ok(match offset {
            bar0_reg::VF_USERMODE_TIME_0 => Some(0x1234_5678),
            bar0_reg::VF_USERMODE_TIME_1 => Some(0x0000_00ab),
            bar0_reg::VF_USERMODE_ERR_CONT => Some(0x0000_0001),
            bar0_reg::VF_USERMODE_DOORBELL => Some(self.last_hw_doorbell_val),
            bar0_reg::VF_MMU_INVALIDATE_PDB => Some(self.hw_invalidate_pdb),
            _ => None,
        })
    }

    fn hw_bar0_write32(&mut self, offset: u64, val: u32) -> Result<(), i32> {
        if self.hw_write_error != 0 {
            return Err(self.hw_write_error);
        }
        if offset == bar0_reg::VF_USERMODE_DOORBELL {
            self.hw_doorbell_writes = self.hw_doorbell_writes.saturating_add(1);
            self.last_hw_doorbell_val = val;
        } else if offset == bar0_reg::VF_MMU_INVALIDATE_PDB {
            self.hw_invalidate_pdb = val;
        }
        Ok(())
    }

    fn inject_irq(&mut self, _vector: u32) {
        self.irqs_injected = self.irqs_injected.saturating_add(1);
    }

    fn set_guest_system_info_ext(
        &mut self,
        _domain: u32,
        _bus: u16,
        _device: u16,
        _grid_build_csp: u32,
        _clk_enum_style: u32,
    ) -> u32 {
        self.sysinfo_ext_count += 1;
        rpc_result::SUCCESS
    }

    fn rm_alloc(
        &mut self,
        client: u32,
        parent: u32,
        object: u32,
        host_class: u32,
        params: &mut [u8],
    ) -> u32 {
        self.alloc_count += 1;
        self.last_alloc_host_class = host_class;
        self.last_alloc_params_len = params.len();
        self.last_alloc_handles = (client, parent, object);
        crate::le::idx::zero(&mut self.last_alloc_params_head);
        let head = params.len().min(self.last_alloc_params_head.len());
        crate::le::idx::copy(&mut self.last_alloc_params_head[..head], &params[..head]);
        if host_class == rm_class::FERMI_VASPACE_A && params.len() >= 56 {
            self.last_alloc_vas_va_base = rd_u64(params, 0x28);
        } else if host_class == rm_class::NV01_DEVICE_0 && params.len() >= 56 {
            self.last_alloc_dev_va_mode = rd_u32(params, 0x30);
        }
        rpc_result::SUCCESS
    }

    fn rm_free(&mut self, _client: u32, _parent: u32, _object: u32) -> u32 {
        self.free_count += 1;
        rpc_result::SUCCESS
    }

    fn rm_control(&mut self, client: u32, object: u32, cmd: u32, params: &mut [u8]) -> u32 {
        self.control_count += 1;
        self.last_control_handles = (client, object);
        self.last_control_cmd = cmd;
        self.last_control_params_len = params.len();
        crate::le::idx::zero(&mut self.last_control_params_head);
        let head = params.len().min(self.last_control_params_head.len());
        crate::le::idx::copy(&mut self.last_control_params_head[..head], &params[..head]);
        if cmd == CTRL_CMD_MC_GET_ARCH_INFO && params.len() >= 16 {
            wr_u32(params, 12, 0);
        } else if cmd == CTRL_CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS && params.len() >= 0x48
        {
            wr_u32(params, 0x40, rd_u32(params, 0x40) ^ 0x00ff_00ff);
        } else if cmd == CTRL_CMD_CH_GPFIFO_SCHEDULE && params.len() >= 3 {
            self.last_sched_params = [params[0], params[1], params[2]];
        } else if cmd == CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN && params.len() >= 4 {
            wr_u32(params, 0, 0x0002_0007);
        } else if cmd == CTRL_CMD_CE_GET_CE_PCE_MASK && params.len() >= 8 {
            wr_u32(params, 4, 0x0000_000f);
        } else if cmd == CTRL_CMD_GPU_GET_BRAND_CAPS && params.len() >= 4 {
            wr_u32(params, 0, 0x0000_0001);
        } else if params.len() >= 4600 {
            // Mutate bytes past the first 4096-byte record to test fragmented bidirectional replies.
            wr_u32(params, 60, 0xcafe_babe);
            wr_u32(params, 4500, 0xfeed_face);
        } else if params.len() >= 64 {
            // Echo a marker beyond byte 8 to verify RM_API_CONTROL / GSP_RM_ALLOC full frame copies.
            wr_u32(params, 60, 0xcafe_babe);
        }
        rpc_result::SUCCESS
    }

    fn rm_dup_object(
        &mut self,
        _client: u32,
        _parent: u32,
        _object: u32,
        _client_src: u32,
        _object_src: u32,
        _flags: u32,
    ) -> u32 {
        rpc_result::SUCCESS
    }

    fn rm_map_memory_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _dma: u32,
        _memory: u32,
        _offset: u64,
        _length: u64,
        _flags: u32,
        kind_override: u32,
        dma_offset: &mut u64,
    ) -> u32 {
        self.dma_map_count += 1;
        self.last_dma_map_kind_override = kind_override;
        if *dma_offset == 0 {
            *dma_offset = 0x1000_0000;
        }
        rpc_result::SUCCESS
    }

    fn rm_unmap_memory_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _dma: u32,
        _memory: u32,
        _flags: u32,
        _dma_offset: u64,
        _size: u64,
    ) -> u32 {
        self.dma_unmap_count += 1;
        rpc_result::SUCCESS
    }

    fn rm_alloc_memory(
        &mut self,
        _client: u32,
        _device: u32,
        _memory: u32,
        host_class: u32,
        _flags: u32,
        _pte_adjust: u32,
        _format: u32,
        _length: u64,
        _page_count: u32,
        _page_granularity: u32,
        _numa_node: i32,
        _idr: u32,
        pte_bytes: &[u8],
    ) -> u32 {
        self.alloc_mem_count += 1;
        self.last_alloc_host_class = host_class;
        self.last_alloc_mem_ptes = pte_bytes.len() / 8;
        if pte_bytes.len() >= 8 {
            self.last_alloc_mem_first_pfn = rd_u64(pte_bytes, 0);
        }
        rpc_result::SUCCESS
    }

    fn rm_idle_channels(&mut self, _payload: &[u8]) -> u32 {
        self.idle_chan_count += 1;
        rpc_result::SUCCESS
    }

    fn rm_alloc_channel_dma(
        &mut self,
        _client: u32,
        _device: u32,
        _channel: u32,
        host_class: u32,
        _flags: u32,
        _params_v1f_04: &mut [u8],
        chid_out: &mut u32,
    ) -> u32 {
        self.alloc_chan_count += 1;
        self.last_alloc_host_class = host_class;
        *chid_out = 7;
        self.last_chan_chid = 7;
        rpc_result::SUCCESS
    }

    fn update_bar_pde(
        &mut self,
        _bar_type: u32,
        _entry_value: u64,
        _entry_level_shift: u64,
    ) -> u32 {
        self.bar_pde_updates += 1;
        rpc_result::SUCCESS
    }

    fn unloading_guest_driver(&mut self, _in_pm: bool, _gc6: bool, _new_level: u32) -> u32 {
        self.unload_count += 1;
        rpc_result::SUCCESS
    }
}

#[inline]
fn zero_bytes(buf: &mut [u8]) {
    crate::le::idx::zero(buf);
}

#[inline]
fn copy_bytes(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    crate::le::idx::copy(&mut dst[..len], &src[..len]);
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_GPA: u64 = 0x1000_0000;
    const CTRL_GPA: u64 = BASE_GPA;
    const RESP_GPA: u64 = BASE_GPA + 0x1000;
    const SHM_GPA: u64 = BASE_GPA + 0x2000;
    const EVT_GPA: u64 = BASE_GPA + 0x3000;
    const MSG_GPA: u64 = BASE_GPA + 0x4000;

    macro_rules! fwd_setup_resp {
        ($($f:ident)?) => {
            type SetupResponse = usize;
            fn prepare_setup_response(&mut self, g: u64, n: usize) -> Result<usize, i32> {
                if self.fail_write_gpa == Some(g) {
                    Err(-5)
                } else {
                    self.inner.prepare_setup_response(g, n)
                }
            }
            fn finish_setup_response(&mut self, o: usize, r: Option<&[u8]>) {
                $(
                    if r.is_some() {
                        self.$f.0 += 1
                    } else {
                        self.$f.1 += 1
                    };
                )?
                self.inner.finish_setup_response(o, r);
            }
        };
    }
    fn send_vrpc(
        session: &mut VgpuSession,
        backend: &mut MockVgpuHostBackend,
        req_id: u32,
        seq: u32,
        func_id: u32,
        payload: &[u8],
    ) -> (RpcHeader, [u8; 512]) {
        let mut frame = [0u8; 512];
        let hdr = RpcHeader::request(func_id, payload.len() as u32, seq, session.gfid);
        hdr.encode(&mut frame[..RPC_HEADER_BYTES]).unwrap();
        frame[RPC_HEADER_BYTES..RPC_HEADER_BYTES + payload.len()].copy_from_slice(payload);
        backend
            .write_guest_mem(MSG_GPA, &frame[..RPC_HEADER_BYTES + payload.len()])
            .unwrap();

        let mut req_id_bytes = [0u8; 4];
        wr_u32(&mut req_id_bytes, 0, req_id);
        backend
            .write_guest_mem(CTRL_GPA + 4, &req_id_bytes)
            .unwrap();

        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                backend,
            )
            .unwrap();

        let mut resp_id = [0u8; 4];
        backend.read_guest_mem(RESP_GPA, &mut resp_id).unwrap();
        assert_eq!(rd_u32(&resp_id, 0), req_id);

        let mut out_frame = [0u8; 512];
        backend
            .read_guest_mem(MSG_GPA, &mut out_frame[..RPC_HEADER_BYTES + payload.len()])
            .unwrap();
        let out_hdr = RpcHeader::decode(&out_frame[..RPC_HEADER_BYTES]).unwrap();
        (out_hdr, out_frame)
    }

    #[test]
    fn bar0_identity_and_bind_status_match_vgpu_vf_contract() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        assert_eq!(
            session.bar0_read32(bar0_reg::PMC_BOOT_1),
            NV_PMC_BOOT_1_VGPU_VF
        );
        assert_eq!(
            session.bar0_read32(bar0_reg::PMC_BOOT_42),
            DEFAULT_VGPU_BOOT42_AD106
        );
        assert_eq!(session.bar0_read32(bar0_reg::VF_BIND_STATUS), 0);

        // Override boot42
        let custom = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, Some(0x1920_00a1));
        let mut s2 = VgpuSession::new(2, custom);
        assert_eq!(s2.bar0_read32(bar0_reg::PMC_BOOT_42), 0x1920_00a1);
    }

    #[test]
    fn scratch_64bit_gpa_assembly_and_ctrl_buf_v2_handshake() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);

        let ctrl = VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(SHM_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(EVT_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            requested_gsp_caps: NV_VGPU_GSP_CAPS_MCTP_RPC_SUPPORTED
                | NV_VGPU_GSP_CAPS_MCTP_EVENTS_SUPPORTED,
            guest_os_type: 0x0010_000a,
            ..VgpuGspCtrlBuf::default()
        };
        let mut ctrl_bytes = [0u8; 0x80];
        ctrl.encode(&mut ctrl_bytes).unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();

        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        assert_eq!(session.ctrl_scratch_raw(), ctrl_encoded);

        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        assert!(session.setup_complete);
        assert_eq!(session.ctrl_buf_gpa, Some(CTRL_GPA));
        assert_eq!(session.response_buf_gpa, Some(RESP_GPA));
        assert_eq!(session.msg_buf_gpa, Some(MSG_GPA));
        assert_eq!(session.msg_buf_bytes, 128 * 1024);
        assert_eq!(backend.irqs_injected, 1);

        let mut resp_bytes = [0u8; VgpuGspResponseBuf::WIRE_HEADER_BYTES];
        backend.read_guest_mem(RESP_GPA, &mut resp_bytes).unwrap();
        let resp = VgpuGspResponseBuf::decode_header(&resp_bytes).unwrap();
        assert_eq!(resp.response_id, 1);
        assert_eq!(resp.enabled_gsp_caps, 0);
    }

    #[test]
    fn vrpc_header_validation_and_class_translation() {
        assert_eq!(
            translate_guest_class_to_host(rm_class::ADA_A),
            rm_class::AMPERE_B
        );
        assert_eq!(
            translate_guest_class_to_host(rm_class::ADA_COMPUTE_A),
            rm_class::AMPERE_COMPUTE_B
        );
        assert_eq!(
            translate_guest_class_to_host(rm_class::HOPPER_DMA_COPY_A),
            rm_class::AMPERE_DMA_COPY_B
        );
        assert_eq!(
            translate_guest_class_to_host(rm_class::HOPPER_USERMODE_A),
            rm_class::AMPERE_USERMODE_A
        );
        assert_eq!(
            translate_host_class_to_guest(rm_class::AMPERE_B),
            rm_class::ADA_A
        );

        // Corrupt VRPC signature -> RPC_INVALID_MESSAGE_FORMAT
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        let bad_hdr = [0xdeu8; RPC_HEADER_BYTES];
        backend.write_guest_mem(MSG_GPA, &bad_hdr).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        let mut out_hdr = [0u8; RPC_HEADER_BYTES];
        backend.read_guest_mem(MSG_GPA, &mut out_hdr).unwrap();
        let dec = RpcHeader::decode(&out_hdr).unwrap();
        assert_eq!(dec.rpc_result, rpc_result::RPC_INVALID_MESSAGE_FORMAT);
    }

    #[test]
    fn full_guest_boot_alloc_control_free_unload_roundtrip() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);

        // 1. Setup handshake
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        // 2. SET_GUEST_SYSTEM_INFO
        let mut sysinfo = [0u8; 16];
        wr_u32(&mut sysinfo, 0, 0x30);
        wr_u32(&mut sysinfo, 4, 0x0c);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            2,
            1,
            vgpu_func::SET_GUEST_SYSTEM_INFO,
            &sysinfo,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);

        // 3. GET_CONSOLIDATED_GR_STATIC_INFO (check SM86 = 0x806 at index 0x0c * 8 + 4)
        let mut gr_req = [0u8; 8 + 16 * 8];
        wr_u32(&mut gr_req, 0, 0);
        wr_u32(&mut gr_req, 4, 16 * 8);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            3,
            2,
            vgpu_func::GET_CONSOLIDATED_GR_STATIC_INFO,
            &gr_req,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        let sm_off = RPC_HEADER_BYTES + 8 + (GR_INFO_INDEX_SM_VERSION as usize) * 8;
        assert_eq!(rd_u32(&out, sm_off), GR_INFO_INDEX_SM_VERSION);
        assert_eq!(rd_u32(&out, sm_off + 4), SM_VERSION_8_6);

        // 4. GSP_RM_ALLOC for ADA_A (0xC997) -> translated to AMPERE_B (0xC797)
        let mut alloc_payload = [0u8; 0x24];
        wr_u32(&mut alloc_payload, 0x00, 0xc1d0_0001);
        wr_u32(&mut alloc_payload, 0x04, 0x0001_0001);
        wr_u32(&mut alloc_payload, 0x08, 0x0002_0001);
        wr_u32(&mut alloc_payload, 0x0c, rm_class::ADA_A);
        wr_u32(&mut alloc_payload, 0x14, 4);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            4,
            3,
            vgpu_func::GSP_RM_ALLOC,
            &alloc_payload,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_alloc_host_class, rm_class::AMPERE_B);
        assert_eq!(session.stats.class_translations, 1);

        // 5. GSP_RM_CONTROL for MC_GET_ARCH_INFO (0x20801701)
        let mut ctrl_payload = [0u8; 0x28 + 16];
        wr_u32(&mut ctrl_payload, 0x00, 0xc1d0_0001);
        wr_u32(&mut ctrl_payload, 0x04, 0x2080_0001);
        wr_u32(&mut ctrl_payload, 0x08, CTRL_CMD_MC_GET_ARCH_INFO);
        wr_u32(&mut ctrl_payload, 0x10, 16);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            5,
            4,
            vgpu_func::GSP_RM_CONTROL,
            &ctrl_payload,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_control_cmd, CTRL_CMD_MC_GET_ARCH_INFO);
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 0x28), 0x190); // AD106 arch
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 0x28 + 4), 0x6); // AD106 impl

        // 6. FREE
        let mut free_payload = [0u8; 16];
        wr_u32(&mut free_payload, 0, 0xc1d0_0001);
        wr_u32(&mut free_payload, 8, 0x0002_0001);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            6,
            5,
            vgpu_func::FREE,
            &free_payload,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.free_count, 1);

        // 7. UNLOADING_GUEST_DRIVER
        let unload_payload = [0u8; 8];
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            7,
            6,
            vgpu_func::UNLOADING_GUEST_DRIVER,
            &unload_payload,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.unload_count, 1);
    }

    #[test]
    fn unmodified_guest_boot1_probe_quirk_and_teardown_ack() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        session.hide_vf_on_first_boot1_read = true;
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);

        // First read returns 0 (non-VF) so non-GRID rm_is_vgpu_supported_device passes.
        assert_eq!(session.bar0_read32(bar0_reg::PMC_BOOT_1), 0);
        // Subsequent reads return NV_PMC_BOOT_1_VGPU_VF so rm_get_is_gsp_capable_vgpu and RM HAL see VF.
        assert_eq!(
            session.bar0_read32(bar0_reg::PMC_BOOT_1),
            NV_PMC_BOOT_1_VGPU_VF
        );
        assert_eq!(
            session.bar0_read32(bar0_reg::PMC_BOOT_1),
            NV_PMC_BOOT_1_VGPU_VF
        );

        // Setup handshake
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 10,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        // Teardown updates requestId in CTRL_BUF and writes VALIDITY_INVALID (0) to SCRATCH(2/3).
        wr_u32(&mut ctrl_bytes, 4, 11);
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, 0, &mut backend)
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, 0, &mut backend)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        let mut resp_bytes = [0u8; VgpuGspResponseBuf::WIRE_HEADER_BYTES];
        backend.read_guest_mem(RESP_GPA, &mut resp_bytes).unwrap();
        let resp = VgpuGspResponseBuf::decode_header(&resp_bytes).unwrap();
        assert_eq!(resp.response_id, 11);
        assert!(!session.setup_complete);
        // Probe quirk resets on teardown so subsequent driver reload works.
        assert_eq!(session.bar0_read32(bar0_reg::PMC_BOOT_1), 0);
        assert_eq!(
            session.bar0_read32(bar0_reg::PMC_BOOT_1),
            NV_PMC_BOOT_1_VGPU_VF
        );
    }

    fn setup_test_session(session: &mut VgpuSession, backend: &mut MockVgpuHostBackend) {
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(SHM_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(EVT_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                backend,
            )
            .unwrap();
    }

    #[test]
    fn alloc_structs_offsets_and_extended_control_alloc_framing() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut backend);

        // 1. ALLOC_SHARE_DEVICE (32): params at +0x10, repacked into NV0080_ALLOC_PARAMETERS (56B).
        let mut share_dev = [0u8; 0x40];
        wr_u32(&mut share_dev, 0x00, 0xc1d0_0001);
        wr_u32(&mut share_dev, 0x04, 0x0080_0001);
        wr_u32(&mut share_dev, 0x08, rm_class::NV01_DEVICE_0);
        // NV_DEVICE_ALLOCATION_PARAMETERS_v03_00 at +0x10: vaMode at +0x20 (so payload +0x30).
        wr_u32(&mut share_dev, 0x30, 2);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            2,
            1,
            vgpu_func::ALLOC_SHARE_DEVICE,
            &share_dev,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_alloc_host_class, rm_class::NV01_DEVICE_0);
        assert_eq!(backend.last_alloc_params_len, 56);
        assert_eq!(backend.last_alloc_dev_va_mode, 2);

        // 2. ALLOC_SUBDEVICE (19): hClient@0x08, status@0x20.
        let mut subdev = [0u8; 40];
        wr_u32(&mut subdev, 0x00, 0);
        wr_u32(&mut subdev, 0x08, 0xc1d0_0001);
        wr_u32(&mut subdev, 0x0c, 0x0080_0001);
        wr_u32(&mut subdev, 0x10, 0x2080_0001);
        wr_u32(&mut subdev, 0x14, rm_class::NV20_SUBDEVICE_0);
        wr_u32(&mut subdev, 0x20, 0xdead_beef);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            3,
            2,
            vgpu_func::ALLOC_SUBDEVICE,
            &subdev,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_alloc_host_class, rm_class::NV20_SUBDEVICE_0);
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 0x20), rpc_result::SUCCESS);

        // 3. ALLOC_OBJECT (9) for FERMI_VASPACE_A: params at +0x18, repacked to 56B SDK struct.
        let mut obj = [0u8; 24 + 40];
        wr_u32(&mut obj, 0x00, 0xc1d0_0001);
        wr_u32(&mut obj, 0x04, 0x0080_0001);
        wr_u32(&mut obj, 0x08, 0x90f1_0001);
        wr_u32(&mut obj, 0x0c, rm_class::FERMI_VASPACE_A);
        wr_u32(&mut obj, 0x10, 40);
        wr_u64(&mut obj, 24 + 0x18, 0x0000_0001_0000_0000); // vaBase
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            4,
            3,
            vgpu_func::ALLOC_OBJECT,
            &obj,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_alloc_host_class, rm_class::FERMI_VASPACE_A);
        assert_eq!(backend.last_alloc_params_len, 56);
        assert_eq!(backend.last_alloc_vas_va_base, 0x0000_0001_0000_0000);

        // 4. RM_API_CONTROL (204): fixed rpc.length = 72, real params at payload+0x20 (> 8 bytes!).
        let mut frame = [0u8; 256];
        let hdr = RpcHeader::request(vgpu_func::RM_API_CONTROL, 40, 4, 1);
        hdr.encode(&mut frame[..RPC_HEADER_BYTES]).unwrap();
        wr_u32(&mut frame, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut frame, RPC_HEADER_BYTES + 0x04, 0x2080_0001);
        wr_u32(&mut frame, RPC_HEADER_BYTES + 0x08, 0x2080_9999);
        wr_u32(&mut frame, RPC_HEADER_BYTES + 0x18, 64); // paramsSize = 64
        wr_u32(&mut frame, RPC_HEADER_BYTES + 0x1c, 0xffff_ffff);
        backend
            .write_guest_mem(MSG_GPA, &frame[..RPC_HEADER_BYTES + 0x20 + 64])
            .unwrap();
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 5);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        assert_eq!(backend.last_control_params_len, 64);
        let mut out_buf = [0u8; 256];
        backend
            .read_guest_mem(MSG_GPA, &mut out_buf[..RPC_HEADER_BYTES + 0x20 + 64])
            .unwrap();
        assert_eq!(
            rd_u32(&out_buf, RPC_HEADER_BYTES + 0x1c),
            rpc_result::SUCCESS
        );
        assert_eq!(rd_u32(&out_buf, RPC_HEADER_BYTES + 0x20 + 60), 0xcafe_babe);

        // 5. GSP_RM_ALLOC (103): fixed rpc.length = 64, real paramsSize = 48 at payload+0x20.
        let mut gsp_alloc = [0u8; 256];
        let hdr = RpcHeader::request(vgpu_func::GSP_RM_ALLOC, 32, 5, 1);
        hdr.encode(&mut gsp_alloc[..RPC_HEADER_BYTES]).unwrap();
        wr_u32(&mut gsp_alloc, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut gsp_alloc, RPC_HEADER_BYTES + 0x04, 0x0080_0001);
        wr_u32(&mut gsp_alloc, RPC_HEADER_BYTES + 0x08, 0xc997_0001);
        wr_u32(&mut gsp_alloc, RPC_HEADER_BYTES + 0x0c, rm_class::ADA_A);
        wr_u32(&mut gsp_alloc, RPC_HEADER_BYTES + 0x14, 48);
        backend
            .write_guest_mem(MSG_GPA, &gsp_alloc[..RPC_HEADER_BYTES + 0x20 + 48])
            .unwrap();
        wr_u32(&mut req_id, 0, 6);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        assert_eq!(backend.last_alloc_host_class, rm_class::AMPERE_B);
        assert_eq!(backend.last_alloc_params_len, 48);

        // 6. UNMAP_MEMORY_DMA (15): status written at +0x28.
        let mut unmap = [0u8; 48];
        wr_u32(&mut unmap, 0x00, 0xc1d0_0001);
        wr_u64(&mut unmap, 0x20, 0x2000);
        wr_u32(&mut unmap, 0x28, 0xdead_beef);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            7,
            6,
            vgpu_func::UNMAP_MEMORY_DMA,
            &unmap,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.dma_unmap_count, 1);
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 0x28), rpc_result::SUCCESS);

        // 7. CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB (155) -> RM control 0x20801118 (24B params).
        let mut zombie = [0u8; 8 + 24];
        wr_u32(&mut zombie, 0x00, 0xc1d0_0001);
        wr_u32(&mut zombie, 0x04, 0x2080_0001);
        wr_u64(&mut zombie, 0x08, 0x0010_0000); // base
        wr_u64(&mut zombie, 0x10, 0x1000); // size
        wr_u32(&mut zombie, 0x18, 2); // ADDR_FBMEM
        wr_u32(&mut zombie, 0x1c, 1); // UNCACHED
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            8,
            7,
            vgpu_func::CTRL_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB,
            &zombie,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(
            backend.last_control_cmd,
            CTRL_CMD_FIFO_SETUP_VF_ZOMBIE_SUBCTX_PDB
        );
        assert_eq!(backend.last_control_params_len, 24);
    }

    #[test]
    fn continuation_record_reassembles_large_alloc_memory() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut backend);

        // 600 PTEs -> payload = 0x40 + 600*8 = 4864 bytes -> total = 32 + 4864 = 4896 (> 4096).
        let pte_count = 600usize;
        let total_len = RPC_HEADER_BYTES + 0x40 + pte_count * 8;
        let mut full = [0u8; 5120];
        let p_hdr = RpcHeader::request(
            vgpu_func::ALLOC_MEMORY,
            (total_len - RPC_HEADER_BYTES) as u32,
            10,
            1,
        );
        p_hdr.encode(&mut full[..RPC_HEADER_BYTES]).unwrap();
        wr_u32(&mut full, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x04, 0x0080_0001);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x08, 0x0040_0001);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x0c, 0x0040);
        wr_u64(
            &mut full,
            RPC_HEADER_BYTES + 0x20,
            (pte_count as u64) * 4096,
        );
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x28, pte_count as u32);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x38, (pte_count as u32) << 16);
        for i in 0..pte_count {
            wr_u64(
                &mut full,
                RPC_HEADER_BYTES + 0x40 + i * 8,
                0x1000 + i as u64,
            );
        }

        // Packet 0: first 4096 bytes with rpc.length = 4096.
        let mut pkt0 = [0u8; 4096];
        pkt0.copy_from_slice(&full[..4096]);
        let mut pkt0_hdr = p_hdr;
        pkt0_hdr.length = 4096;
        pkt0_hdr.encode(&mut pkt0[..RPC_HEADER_BYTES]).unwrap();
        backend.write_guest_mem(MSG_GPA, &pkt0).unwrap();
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 20);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        // Not dispatched yet: responseId must still be 1 (from setup).
        assert_eq!(backend.alloc_mem_count, 0);
        let mut resp_id = [0u8; 4];
        backend.read_guest_mem(RESP_GPA, &mut resp_id).unwrap();
        assert_eq!(rd_u32(&resp_id, 0), 1);

        // Packet 1: CONTINUATION_RECORD with remaining 800 bytes.
        let rem = total_len - 4096;
        let mut pkt1 = [0u8; 1024];
        let c_hdr = RpcHeader::request(vgpu_func::CONTINUATION_RECORD, rem as u32, 11, 1);
        c_hdr.encode(&mut pkt1[..RPC_HEADER_BYTES]).unwrap();
        pkt1[RPC_HEADER_BYTES..RPC_HEADER_BYTES + rem].copy_from_slice(&full[4096..total_len]);
        backend
            .write_guest_mem(MSG_GPA, &pkt1[..RPC_HEADER_BYTES + rem])
            .unwrap();
        wr_u32(&mut req_id, 0, 21);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();

        assert_eq!(backend.alloc_mem_count, 1);
        assert_eq!(backend.last_alloc_mem_ptes, pte_count);
        assert_eq!(backend.last_alloc_mem_first_pfn, 0x1000);
        backend.read_guest_mem(RESP_GPA, &mut resp_id).unwrap();
        assert_eq!(rd_u32(&resp_id, 0), 21);
        assert_ne!(
            session.intr_leaf_pending[VF_CPU_DOORBELL_LEAF] & VF_CPU_DOORBELL_BIT,
            0
        );
    }

    #[test]
    fn fbmem_shared_event_buffers_and_dma_control_and_usermode_doorbell() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);

        // Setup with sharedMem and eventBuf in ADDR_FBMEM (aperture=2).
        let fb_shared_addr =
            0x1000_0000u64 | 0x1 | (2u64 << 1) | ((VgpuBufSize::Size8K as u64) << 3);
        let fb_event_addr =
            0x1001_0000u64 | 0x1 | (2u64 << 1) | ((VgpuBufSize::Size4K as u64) << 3);
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: fb_shared_addr,
                bar2_offset: 0x1000,
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: fb_event_addr,
                bar2_offset: 0x3000,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        assert_eq!(session.shared_mem_aperture, VgpuBufAperture::Fbmem);
        assert_eq!(session.shared_mem_bar2_offset, 0x1000);
        assert_eq!(session.event_buf_aperture, VgpuBufAperture::Fbmem);
        assert_eq!(session.event_buf_bar2_offset, 0x3000);

        // Write to FBMEM sharedMem and inject an event into FBMEM eventBuf.
        session
            .write_shared_mem_at(&mut backend, 0x90, &[0x03, 0, 0, 0])
            .unwrap();
        let mut pstate_read = [0u8; 4];
        backend.read_guest_fbmem(0x1090, &mut pstate_read).unwrap();
        assert_eq!(pstate_read, [0x03, 0, 0, 0]);

        let evt = VgpuEventBufEntry {
            h_client: 0xc1d0_0001,
            h_object: 0x2080_0001,
            notify_index: 1,
            flags: (4u32 << 16) | 1,
            status: 0,
            ..VgpuEventBufEntry::default()
        };
        session.inject_vgpu_event(&evt, &mut backend).unwrap();
        assert_eq!(session.put_event_buf, 1);
        let mut raw_evt = [0u8; VgpuEventBufEntry::WIRE_BYTES];
        backend.read_guest_fbmem(0x3000, &mut raw_evt).unwrap();
        assert_eq!(VgpuEventBufEntry::decode(&raw_evt).unwrap(), evt);

        // Verify VF_USERMODE_DOORBELL (0x30090) & 0x30080..0x30094 forwarding.
        session
            .bar0_write32(bar0_reg::VF_USERMODE_DOORBELL, 0x0002_0007, &mut backend)
            .unwrap();
        assert_eq!(backend.hw_doorbell_writes, 1);
        assert_eq!(backend.last_hw_doorbell_val, 0x0002_0007);
        assert_eq!(
            session.bar0_read32_with_backend(bar0_reg::VF_USERMODE_TIME_0, &mut backend),
            Ok(0x1234_5678)
        );
        assert_eq!(
            session.bar0_read32_with_backend(bar0_reg::VF_USERMODE_DOORBELL, &mut backend),
            Ok(0x0002_0007)
        );

        // Verify SET_GUEST_SYSTEM_INFO_EXT (64) & rpcDmaControl_wrapper commands (210, 186, 121, 97, 209, 142, 144, 145).
        let mut ext = [0u8; 0x110];
        wr_u32(&mut ext, 0x100, 0x0001);
        ext[0x104] = 0x07;
        ext[0x106] = 0x04;
        wr_u32(&mut ext, 0x10c, 1);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            2,
            1,
            vgpu_func::SET_GUEST_SYSTEM_INFO_EXT,
            &ext,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.sysinfo_ext_count, 1);
        assert_eq!(session.guest_clk_domain_enum_style, 1);

        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            3,
            2,
            vgpu_func::GET_BRAND_CAPS,
            &[0u8; 4],
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES), 1);

        let mut token_req = [0u8; 12];
        wr_u32(&mut token_req, 0, 0xc1d0_0001);
        wr_u32(&mut token_req, 4, 0xc56f_0001);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            4,
            3,
            vgpu_func::CTRL_GPFIFO_GET_WORK_SUBMIT_TOKEN,
            &token_req,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 8), 0x0002_0007);

        let mut sched_req = [0u8; 16];
        wr_u32(&mut sched_req, 0, 0xc1d0_0001);
        wr_u32(&mut sched_req, 4, 0xc56f_0001);
        wr_u32(&mut sched_req, 8, CTRL_CMD_CH_GPFIFO_SCHEDULE);
        sched_req[12] = 1;
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            5,
            4,
            vgpu_func::CTRL_GPFIFO_SCHEDULE,
            &sched_req,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_control_cmd, CTRL_CMD_CH_GPFIFO_SCHEDULE);

        let mut chan_req = [0u8; 0xf4];
        wr_u32(&mut chan_req, 0x00, 0xc1d0_0001);
        wr_u32(&mut chan_req, 0x04, 0x0080_0001);
        wr_u32(&mut chan_req, 0x08, 0xc86f_0001);
        wr_u32(&mut chan_req, 0x0c, rm_class::HOPPER_CHANNEL_GPFIFO_A);
        let (h, out) = send_vrpc(
            &mut session,
            &mut backend,
            6,
            5,
            vgpu_func::ALLOC_CHANNEL_DMA,
            &chan_req,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(
            backend.last_alloc_host_class,
            rm_class::AMPERE_CHANNEL_GPFIFO_A
        );
        assert_eq!(rd_u32(&out, RPC_HEADER_BYTES + 0xf0), 7);
    }

    #[test]
    fn event_ring_geometry_full_check_cursor_atomicity_and_buffer_bounds() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);

        // Configure 128 KiB event buffer, 4 KiB shared memory; raw ring still caps at 102 entries.
        let ctrl_encoded = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let mut ctrl_bytes = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(SHM_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(BASE_GPA + 0x5000, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_bytes)
        .unwrap();
        backend.write_guest_mem(CTRL_GPA, &ctrl_bytes).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_encoded >> 32) as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                ctrl_encoded as u32,
                &mut backend,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut backend,
            )
            .unwrap();

        // Accessor bounds: ending exactly at 4096 succeeds; crossing 4096 fails.
        let mut b1 = [0u8; 1];
        assert!(session
            .read_shared_mem_at(&mut backend, 4095, &mut b1)
            .is_ok());
        let mut b2 = [0u8; 2];
        assert_eq!(
            session.read_shared_mem_at(&mut backend, 4095, &mut b2),
            Err(-22)
        );
        assert_eq!(
            session.write_shared_mem_at(&mut backend, 4095, &b2),
            Err(-22)
        );

        // Enqueue 101 events (slots 0..=100, PUT=101) while guest GET=0 -> 102nd fails with -EAGAIN.
        let evt = VgpuEventBufEntry {
            h_client: 1,
            h_object: 2,
            ..VgpuEventBufEntry::default()
        };
        for expected_put in 1..VGPU_RAW_EVENT_RING_MAX_ENTRIES {
            session.inject_vgpu_event(&evt, &mut backend).unwrap();
            assert_eq!(session.put_event_buf, expected_put);
        }
        assert_eq!(session.inject_vgpu_event(&evt, &mut backend), Err(-11));
        assert_eq!(session.put_event_buf, VGPU_RAW_EVENT_RING_MAX_ENTRIES - 1);

        // Once guest advances GET to 1, PUT wraps 101 -> 0 cleanly (never 102!).
        let mut get_one = [0u8; 4];
        wr_u32(&mut get_one, 0, 1);
        backend.write_guest_mem(CTRL_GPA + 0x48, &get_one).unwrap();
        session.inject_vgpu_event(&evt, &mut backend).unwrap();
        assert_eq!(session.put_event_buf, 0);

        // Negotiated 4 KiB msgBuf rejects frames > 4096 bytes instead of truncating.
        let mut hdr_bytes = [0u8; RPC_HEADER_BYTES];
        let mut big_hdr = RpcHeader::request(vgpu_func::NOP, 4128 - RPC_HEADER_BYTES as u32, 1, 1);
        big_hdr.length = 4128;
        big_hdr.encode(&mut hdr_bytes).unwrap();
        backend.write_guest_mem(MSG_GPA, &hdr_bytes).unwrap();
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 2);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        backend.read_guest_mem(MSG_GPA, &mut hdr_bytes).unwrap();
        assert_eq!(
            RpcHeader::decode(&hdr_bytes).unwrap().rpc_result,
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
    }

    #[test]
    fn fragmented_bidirectional_control_kind_override_schedule_padding_and_fail_closed_defaults() {
        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut backend = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut backend);

        // 1. MAP_MEMORY_DMA passes kindOverride at +0x24.
        let mut dma_map = [0u8; 0x38];
        wr_u32(&mut dma_map, 0x00, 0xc1d0_0001);
        wr_u32(&mut dma_map, 0x24, 0x0000_0006); // kindOverride = KIND_GENERIC_MEMORY
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            2,
            1,
            vgpu_func::MAP_MEMORY_DMA,
            &dma_map,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_dma_map_kind_override, 0x06);

        // 2. CTRL_GPFIFO_SCHEDULE ignores nonzero alignment padding at +0x0d/+0x0e.
        let mut sched = [0u8; 16];
        wr_u32(&mut sched, 0, 0xc1d0_0001);
        wr_u32(&mut sched, 4, 0xc56f_0001);
        wr_u32(&mut sched, 8, CTRL_CMD_CH_GPFIFO_SCHEDULE);
        sched[0x0c] = 1;
        sched[0x0d] = 0xaa;
        sched[0x0e] = 0xbb;
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            3,
            2,
            vgpu_func::CTRL_GPFIFO_SCHEDULE,
            &sched,
        );
        assert_eq!(h.rpc_result, rpc_result::SUCCESS);
        assert_eq!(backend.last_sched_params, [1, 0, 0]);

        // 3. Unimplemented state-changing RPCs & default static-data stubs return NOT_SUPPORTED.
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            4,
            3,
            vgpu_func::UPDATE_PDE_2,
            &[0u8; 16],
        );
        assert_eq!(h.rpc_result, rpc_result::NOT_SUPPORTED);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            5,
            4,
            vgpu_func::REGISTER_VIRTUAL_EVENT_BUFFER,
            &[0u8; 16],
        );
        assert_eq!(h.rpc_result, rpc_result::NOT_SUPPORTED);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            6,
            5,
            vgpu_func::GET_STATIC_DATA,
            &[0u8; 16],
        );
        assert_eq!(h.rpc_result, rpc_result::NOT_SUPPORTED);
        let (h, _) = send_vrpc(
            &mut session,
            &mut backend,
            7,
            6,
            vgpu_func::GET_GSP_STATIC_INFO,
            &[0u8; 16],
        );
        assert_eq!(h.rpc_result, rpc_result::NOT_SUPPORTED);

        // 4. Fragmented bidirectional GSP_RM_CONTROL (>4096 bytes) returns output tail past 4096.
        let params_size = 4600usize;
        let total_len = RPC_HEADER_BYTES + 0x28 + params_size;
        let mut full = [0u8; 5120];
        let p_hdr = RpcHeader::request(
            vgpu_func::GSP_RM_CONTROL,
            (total_len - RPC_HEADER_BYTES) as u32,
            20,
            1,
        );
        p_hdr.encode(&mut full[..RPC_HEADER_BYTES]).unwrap();
        wr_u32(&mut full, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x04, 0x2080_0001);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x08, 0x2080_9999);
        wr_u32(&mut full, RPC_HEADER_BYTES + 0x10, params_size as u32);

        let mut pkt0 = [0u8; 4096];
        pkt0.copy_from_slice(&full[..4096]);
        let mut pkt0_hdr = p_hdr;
        pkt0_hdr.length = 4096;
        pkt0_hdr.encode(&mut pkt0[..RPC_HEADER_BYTES]).unwrap();
        backend.write_guest_mem(MSG_GPA, &pkt0).unwrap();
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 30);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();

        // Oversized continuation (rem + 8) is rejected without dispatching.
        let rem = total_len - 4096;
        let mut bad_pkt1 = [0u8; 1024];
        let bad_c_hdr = RpcHeader::request(vgpu_func::CONTINUATION_RECORD, (rem + 8) as u32, 21, 1);
        bad_c_hdr.encode(&mut bad_pkt1[..RPC_HEADER_BYTES]).unwrap();
        backend
            .write_guest_mem(MSG_GPA, &bad_pkt1[..RPC_HEADER_BYTES + rem + 8])
            .unwrap();
        wr_u32(&mut req_id, 0, 31);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let ctrl_before = backend.control_count;
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        assert_eq!(backend.control_count, ctrl_before);
        let mut err_hdr_bytes = [0u8; RPC_HEADER_BYTES];
        backend.read_guest_mem(MSG_GPA, &mut err_hdr_bytes).unwrap();
        assert_eq!(
            RpcHeader::decode(&err_hdr_bytes).unwrap().rpc_result,
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );

        // Resend packet 0 + exact-length continuation -> reply contains backend bytes past 4096.
        backend.write_guest_mem(MSG_GPA, &pkt0).unwrap();
        wr_u32(&mut req_id, 0, 32);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();
        let mut pkt1 = [0u8; 1024];
        let c_hdr = RpcHeader::request(vgpu_func::CONTINUATION_RECORD, rem as u32, 21, 1);
        c_hdr.encode(&mut pkt1[..RPC_HEADER_BYTES]).unwrap();
        pkt1[RPC_HEADER_BYTES..RPC_HEADER_BYTES + rem].copy_from_slice(&full[4096..total_len]);
        backend
            .write_guest_mem(MSG_GPA, &pkt1[..RPC_HEADER_BYTES + rem])
            .unwrap();
        wr_u32(&mut req_id, 0, 33);
        backend.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut backend,
            )
            .unwrap();

        let mut reply = [0u8; 5120];
        backend
            .read_guest_mem(MSG_GPA, &mut reply[..total_len])
            .unwrap();
        let reply_hdr = RpcHeader::decode(&reply[..RPC_HEADER_BYTES]).unwrap();
        assert_eq!(reply_hdr.rpc_result, rpc_result::SUCCESS);
        assert_eq!(reply_hdr.length as usize, total_len);
        assert_eq!(rd_u32(&reply, RPC_HEADER_BYTES + 0x28 + 60), 0xcafe_babe);
        assert_eq!(rd_u32(&reply, RPC_HEADER_BYTES + 0x28 + 4500), 0xfeed_face);
    }

    #[test]
    fn setup_replacement_and_teardown_ack_preserve_state_on_io_failure() {
        struct FailRespWriteBackend {
            inner: MockVgpuHostBackend,
            fail_write_gpa: Option<u64>,
            finish: (u32, u32),
            retire: (bool, usize, (u32, bool)),
        }
        impl VgpuHostBackend for FailRespWriteBackend {
            fwd_setup_resp!(finish);
            fn on_session_retire(&mut self, gfid: u32, unpub: bool) -> Result<(), i32> {
                if self.retire.0 {
                    return Err(-16);
                }
                self.retire = (false, self.retire.1 + 1, (gfid, unpub));
                Ok(())
            }
            fn read_guest_mem(&mut self, gpa: u64, dst: &mut [u8]) -> Result<(), i32> {
                self.inner.read_guest_mem(gpa, dst)
            }
            fn write_guest_mem(&mut self, gpa: u64, src: &[u8]) -> Result<(), i32> {
                if self.fail_write_gpa == Some(gpa) {
                    return Err(-5);
                }
                self.inner.write_guest_mem(gpa, src)
            }
            fn inject_irq(&mut self, vector: u32) {
                self.inner.inject_irq(vector);
            }
            fn rm_alloc(&mut self, c: u32, p: u32, o: u32, hc: u32, params: &mut [u8]) -> u32 {
                self.inner.rm_alloc(c, p, o, hc, params)
            }
            fn rm_free(&mut self, c: u32, p: u32, o: u32) -> u32 {
                self.inner.rm_free(c, p, o)
            }
            fn rm_control(&mut self, c: u32, o: u32, cmd: u32, params: &mut [u8]) -> u32 {
                self.inner.rm_control(c, o, cmd, params)
            }
            fn rm_dup_object(&mut self, c: u32, p: u32, o: u32, cs: u32, os: u32, f: u32) -> u32 {
                self.inner.rm_dup_object(c, p, o, cs, os, f)
            }
        }

        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut mock = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut mock);
        let handshakes_a = session.stats.setup_handshakes;

        // Replacement setup B whose response-header write fails must leave setup A intact.
        let resp_b_gpa = BASE_GPA + 0x6000;
        let mut ctrl_b = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 99,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(resp_b_gpa, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_b)
        .unwrap();
        let mut ctrl_a = [0u8; 0x80];
        mock.read_guest_mem(CTRL_GPA, &mut ctrl_a).unwrap();
        mock.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        let mut fb = FailRespWriteBackend {
            inner: mock,
            fail_write_gpa: Some(resp_b_gpa),
            finish: (0, 0),
            retire: (false, 0, (0, false)),
        };
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb
            ),
            Err(-5)
        );
        assert_eq!(session.response_buf_gpa, Some(RESP_GPA));
        assert_eq!(session.msg_buf_bytes, 128 * 1024);
        assert_eq!(session.stats.setup_handshakes, handshakes_a);
        let (s, db) = (&mut session, doorbell_handle::VF_RPC_SETUP);
        let rd = |b: &mut FailRespWriteBackend, g| {
            let mut a = [0; 4];
            b.read_guest_mem(g, &mut a).unwrap();
            rd_u32(&a, 0)
        };
        assert!(s.pending_setup.is_some() && fb.retire.1 == 0 && fb.finish == (0, 0));
        (fb.fail_write_gpa, fb.retire.0, s.had_abandoned_rpc_reply) = (None, true, true);
        assert_eq!(s.handle_doorbell(db, &mut fb), Err(-16));
        assert!(!s.setup_complete && fb.finish == (0, 1) && s.retirement_pending == Some(true));
        assert_eq!(rd(&mut fb, resp_b_gpa), 0);
        let saved_ver = [ctrl_b[0], ctrl_b[1], ctrl_b[2], ctrl_b[3]];
        ctrl_b[..4].fill(0);
        fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        fb.retire.0 = false;
        assert_eq!(s.handle_doorbell(db, &mut fb), Err(-22));
        assert!(
            rd(&mut fb, resp_b_gpa) == 0
                && fb.finish == (0, 1)
                && s.retirement_pending == Some(true)
        );
        ctrl_b[..4].copy_from_slice(&saved_ver);
        fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        s.handle_doorbell(db, &mut fb).unwrap();
        assert!(s.setup_complete && s.pending_setup.is_none() && fb.finish == (1, 1));
        assert!(fb.retire == (false, 1, (1, true)) && s.response_buf_gpa == Some(resp_b_gpa));
        assert_eq!(rd(&mut fb, resp_b_gpa), 99);
        let mut ctrl_c = VgpuGspCtrlBuf::decode(&ctrl_b).unwrap();
        ctrl_c.version = VGPU_GSP_CTRL_BUF_V2_VERSION;
        let (stale, resp_c_gpa) = (BASE_GPA + 0x5000, BASE_GPA + 0x7000);
        for (g, fail) in [(stale, true), (resp_c_gpa, false)] {
            ctrl_c.response_buf.raw_addr = VgpuGspBufAddr::encode_sysmem(g, VgpuBufSize::Size4K);
            ctrl_c.encode(&mut ctrl_b).unwrap();
            fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
            if fail {
                fb.fail_write_gpa = Some(stale);
                assert_eq!(s.handle_doorbell(db, &mut fb), Err(-5));
                assert!(s.pending_setup.is_some() && s.response_buf_gpa == Some(resp_b_gpa));
            } else {
                // Same request_id with updated response_buf revalidates and commits the new buffer.
                s.handle_doorbell(db, &mut fb).unwrap();
            }
        }
        assert!(
            rd(&mut fb, stale) == 0
                && rd(&mut fb, resp_c_gpa) == 99
                && s.response_buf_gpa == Some(resp_c_gpa)
                && fb.retire == (false, 2, (1, false))
        );
        // A retry whose control size changed must re-run the overlap check, not replay the staged ack.
        fb.fail_write_gpa = Some(stale);
        ctrl_c.response_buf.raw_addr = VgpuGspBufAddr::encode_sysmem(stale, VgpuBufSize::Size4K);
        ctrl_c.encode(&mut ctrl_b).unwrap();
        fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        assert_eq!(s.handle_doorbell(db, &mut fb), Err(-5));
        assert!(s.pending_setup.is_some());
        let big = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size128K);
        s.bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, big as u32, &mut fb)
            .unwrap();
        s.bar0_write32(
            bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
            (big >> 32) as u32,
            &mut fb,
        )
        .unwrap();
        assert_eq!(s.handle_doorbell(db, &mut fb), Err(-22));
        assert!(s.pending_setup.is_none() && s.response_buf_gpa == Some(resp_c_gpa));
        let small = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        s.bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, small as u32, &mut fb)
            .unwrap();
        s.bar0_write32(
            bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
            (small >> 32) as u32,
            &mut fb,
        )
        .unwrap();
        // A same-ID retry changing only `guest_os_type` must commit the updated OS type.
        fb.fail_write_gpa = Some(stale);
        ctrl_c.guest_os_type = 1;
        ctrl_c.encode(&mut ctrl_b).unwrap();
        fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        assert_eq!(s.handle_doorbell(db, &mut fb), Err(-5));
        fb.fail_write_gpa = None;
        ctrl_c.guest_os_type = 2;
        ctrl_c.encode(&mut ctrl_b).unwrap();
        fb.write_guest_mem(CTRL_GPA, &ctrl_b).unwrap();
        s.handle_doorbell(db, &mut fb).unwrap();
        assert_eq!(s.guest_os_type, 2);
        fb.write_guest_mem(CTRL_GPA, &ctrl_a).unwrap();
        s.handle_doorbell(db, &mut fb).unwrap();
        assert!(s.response_buf_gpa == Some(RESP_GPA) && fb.retire == (false, 4, (1, false)));

        // Teardown with failing response write returns Err and keeps ctrl/resp GPAs for retry.
        let mut ctrl_td = [0u8; 0x80];
        wr_u32(&mut ctrl_td, 4, 77);
        fb.inner.write_guest_mem(CTRL_GPA, &ctrl_td).unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, 0, &mut fb)
            .unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb
            ),
            Err(-5)
        );
        assert_eq!(session.ctrl_buf_gpa, Some(CTRL_GPA));
        assert_eq!(session.response_buf_gpa, Some(RESP_GPA));
        assert!(session.teardown_pending);
        assert!(!session.setup_complete);
        // While teardown is pending, neither RPC dispatch, event injection, direct shared/event
        // buffer accessors, nor a replacement setup may touch retiring buffers or overwrite
        // pending teardown handshake addresses.
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-19)
        );
        assert_eq!(
            session.inject_vgpu_event(&VgpuEventBufEntry::default(), &mut fb),
            Err(-19)
        );
        let mut scratch_byte = [0u8; 1];
        assert_eq!(
            session.read_shared_mem_at(&mut fb, 0, &mut scratch_byte),
            Err(-19)
        );
        assert_eq!(session.write_shared_mem_at(&mut fb, 0, &[0x5au8]), Err(-19));
        assert_eq!(
            session.read_event_buf_at(&mut fb, 0, &mut scratch_byte),
            Err(-19)
        );
        assert_eq!(session.write_event_buf_at(&mut fb, 0, &[0x5au8]), Err(-19));
        // Mutate requestId on CTRL_GPA to 99 while teardown ack is pending and attempt a valid
        // replacement setup -> must fail with -EBUSY (-16), and the subsequent teardown retry
        // must still acknowledge the originally captured requestId=77 (not 99).
        fb.fail_write_gpa = None;
        let mut mutated_req = [0u8; 4];
        wr_u32(&mut mutated_req, 0, 99);
        fb.inner
            .write_guest_mem(CTRL_GPA + 4, &mutated_req)
            .unwrap();
        let ctrl_b_gpa = BASE_GPA + 0x7000;
        fb.inner.write_guest_mem(ctrl_b_gpa, &ctrl_b).unwrap();
        let alt_ctrl_raw = VgpuGspBufAddr::encode_sysmem(ctrl_b_gpa, VgpuBufSize::Size4K);
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (alt_ctrl_raw >> 32) as u32,
                &mut fb,
            )
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_LO,
                alt_ctrl_raw as u32,
                &mut fb,
            )
            .unwrap();
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb
            ),
            Err(-16)
        );
        assert!(session.teardown_pending);
        assert_eq!(session.ctrl_buf_gpa, Some(CTRL_GPA));
        assert_eq!(session.response_buf_gpa, Some(RESP_GPA));

        // Restore invalid scratch and retry teardown after transient error -> succeeds and
        // writes exact original requestId=77 (ignoring mutated 99), clearing both GPAs.
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();
        assert!(!session.teardown_pending);
        assert_eq!(session.ctrl_buf_gpa, None);
        assert_eq!(session.response_buf_gpa, None);
        let mut rbuf = [0u8; VgpuGspResponseBuf::WIRE_HEADER_BYTES];
        fb.inner.read_guest_mem(RESP_GPA, &mut rbuf).unwrap();
        assert_eq!(
            VgpuGspResponseBuf::decode_header(&rbuf)
                .unwrap()
                .response_id,
            77
        );

        // Teardown after replacement setup B fails uses B's buffers when response preparation
        // succeeded (retirement failed), keeps B's prepared buffers even if a later setup C
        // fails validation or preparation, and keeps A's fallback when B was never prepared.
        let (ctrl_b2, resp_b2, resp_c2) = (BASE_GPA + 0x5000, BASE_GPA + 0x6000, BASE_GPA + 0x7000);
        let raw_a = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        let raw_b = VgpuGspBufAddr::encode_sysmem(ctrl_b2, VgpuBufSize::Size4K);
        for (mode, req_a, req_b) in [
            (0u8, 101u32, 201u32), // B retire fails -> teardown uses B
            (1, 102, 202),         // B prep fails -> teardown uses A
            (2, 103, 203),         // B retire fails, then C validation fails -> teardown uses B
            (3, 104, 204),         // B retire fails, then C prep fails -> teardown uses B
        ] {
            fb.fail_write_gpa = None;
            fb.retire.0 = false;
            fb.write_guest_mem(CTRL_GPA, &ctrl_a).unwrap();
            let set_scratch = |s: &mut VgpuSession, b: &mut FailRespWriteBackend, raw: u64| {
                s.bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, (raw >> 32) as u32, b)
                    .unwrap();
                s.bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, raw as u32, b)
                    .unwrap();
            };
            set_scratch(&mut session, &mut fb, raw_a);
            session
                .handle_doorbell(doorbell_handle::VF_RPC_SETUP, &mut fb)
                .unwrap();
            fb.write_guest_mem(RESP_GPA, &[0u8; 4]).unwrap();
            fb.write_guest_mem(resp_b2, &[0u8; 4]).unwrap();
            let mut b_buf = [0u8; 0x80];
            let mut b_cfg = VgpuGspCtrlBuf::decode(&ctrl_a).unwrap();
            b_cfg.request_id = 200;
            b_cfg.response_buf.raw_addr =
                VgpuGspBufAddr::encode_sysmem(resp_b2, VgpuBufSize::Size4K);
            b_cfg.msg_buf.raw_addr = VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size4K);
            b_cfg.shared_mem = VgpuGspBufAddr::default();
            b_cfg.event_buf = VgpuGspBufAddr::default();
            b_cfg.encode(&mut b_buf).unwrap();
            fb.write_guest_mem(ctrl_b2, &b_buf).unwrap();
            set_scratch(&mut session, &mut fb, raw_b);
            if mode == 1 {
                fb.fail_write_gpa = Some(resp_b2);
                assert_eq!(
                    session.handle_doorbell(doorbell_handle::VF_RPC_SETUP, &mut fb),
                    Err(-5)
                );
            } else {
                fb.retire.0 = true;
                assert_eq!(
                    session.handle_doorbell(doorbell_handle::VF_RPC_SETUP, &mut fb),
                    Err(-16)
                );
                if mode == 2 || mode == 3 {
                    let mut c_cfg = b_cfg;
                    c_cfg.request_id = 250;
                    if mode == 2 {
                        c_cfg.response_buf.raw_addr = raw_b; // overlaps ctrl_b2 -> -22
                    } else {
                        c_cfg.response_buf.raw_addr =
                            VgpuGspBufAddr::encode_sysmem(resp_c2, VgpuBufSize::Size4K);
                        fb.fail_write_gpa = Some(resp_c2);
                    }
                    c_cfg.encode(&mut b_buf).unwrap();
                    fb.write_guest_mem(ctrl_b2, &b_buf).unwrap();
                    assert_eq!(
                        session.handle_doorbell(doorbell_handle::VF_RPC_SETUP, &mut fb),
                        Err(if mode == 2 { -22 } else { -5 })
                    );
                }
            }
            fb.write_guest_mem(CTRL_GPA + 4, &req_a.to_le_bytes())
                .unwrap();
            fb.write_guest_mem(ctrl_b2 + 4, &req_b.to_le_bytes())
                .unwrap();
            fb.retire.0 = false;
            set_scratch(&mut session, &mut fb, 0);
            session
                .handle_doorbell(doorbell_handle::VF_RPC_SETUP, &mut fb)
                .unwrap();
            let (got_a, got_b) = (rd(&mut fb, RESP_GPA), rd(&mut fb, resp_b2));
            if mode == 1 {
                assert_eq!((got_a, got_b), (req_a, 0));
            } else {
                assert_eq!((got_a, got_b), (0, req_b));
            }
        }
        fb.fail_write_gpa = None;

        // Setup must reject overlapping msgBuf and sharedMem/eventBuf ranges in the same aperture.
        let mut overlap_ctrl = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 101,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            shared_mem: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA + 0x1000, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut overlap_ctrl)
        .unwrap();
        fb.inner.write_guest_mem(CTRL_GPA, &overlap_ctrl).unwrap();
        let ctrl_raw = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_raw >> 32) as u32,
                &mut fb,
            )
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, ctrl_raw as u32, &mut fb)
            .unwrap();
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb
            ),
            Err(-22)
        );
        // Setup must also reject overlapping responseBuf and sysmem eventBuf ranges.
        let mut resp_event_overlap = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 102,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            event_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut resp_event_overlap)
        .unwrap();
        fb.inner
            .write_guest_mem(CTRL_GPA, &resp_event_overlap)
            .unwrap();
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb
            ),
            Err(-22)
        );
        assert!(!session.setup_complete);
    }

    #[test]
    fn error_ack_retry_publishes_response_id_without_dispatching_reply() {
        struct UnloadCountingBackend {
            inner: MockVgpuHostBackend,
            fail_write_gpa: Option<u64>,
            unload_calls: u32,
        }
        impl VgpuHostBackend for UnloadCountingBackend {
            fwd_setup_resp!();
            fn read_guest_mem(&mut self, gpa: u64, dst: &mut [u8]) -> Result<(), i32> {
                self.inner.read_guest_mem(gpa, dst)
            }
            fn write_guest_mem(&mut self, gpa: u64, src: &[u8]) -> Result<(), i32> {
                if self.fail_write_gpa == Some(gpa) {
                    return Err(-5);
                }
                self.inner.write_guest_mem(gpa, src)
            }
            fn inject_irq(&mut self, vector: u32) {
                self.inner.inject_irq(vector);
            }
            fn rm_alloc(&mut self, c: u32, p: u32, o: u32, hc: u32, params: &mut [u8]) -> u32 {
                self.inner.rm_alloc(c, p, o, hc, params)
            }
            fn rm_free(&mut self, c: u32, p: u32, o: u32) -> u32 {
                self.inner.rm_free(c, p, o)
            }
            fn rm_control(&mut self, c: u32, o: u32, cmd: u32, params: &mut [u8]) -> u32 {
                self.inner.rm_control(c, o, cmd, params)
            }
            fn rm_dup_object(&mut self, c: u32, p: u32, o: u32, cs: u32, os: u32, f: u32) -> u32 {
                self.inner.rm_dup_object(c, p, o, cs, os, f)
            }
            fn unloading_guest_driver(&mut self, _in_pm: bool, _gc6: bool, _new_level: u32) -> u32 {
                self.unload_calls += 1;
                rpc_result::SUCCESS
            }
        }

        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut fb = UnloadCountingBackend {
            inner: MockVgpuHostBackend::new(BASE_GPA),
            fail_write_gpa: None,
            unload_calls: 0,
        };
        // Negotiate a 4 KiB msgBuf so a 4,128-byte UNLOADING_GUEST_DRIVER frame is rejected.
        let mut ctrl_buf = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_buf)
        .unwrap();
        fb.write_guest_mem(CTRL_GPA, &ctrl_buf).unwrap();
        let ctrl_raw = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_raw >> 32) as u32,
                &mut fb,
            )
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, ctrl_raw as u32, &mut fb)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();

        // Send oversized UNLOADING_GUEST_DRIVER (4,128 B > 4 KiB) with responseId write failing.
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 55);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let mut bad_hdr = [0u8; RPC_HEADER_BYTES];
        RpcHeader::request(vgpu_func::UNLOADING_GUEST_DRIVER, 4128, 9, 1)
            .encode(&mut bad_hdr)
            .unwrap();
        fb.write_guest_mem(MSG_GPA, &bad_hdr).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert_eq!(fb.unload_calls, 0);

        // Retry same request_id=55 after I/O recovers: must publish responseId without
        // dispatching the 32-byte error reply written into msgBuf as an unload request.
        fb.fail_write_gpa = None;
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.unload_calls, 0);
        assert_eq!(session.stats.rpc_errors, 1);
        assert_eq!(
            session.stats.last_rpc_result,
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        let mut resp_id_out = [0u8; 4];
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 55);

        // A genuinely new request (request_id=56) still runs normal validation and dispatch.
        wr_u32(&mut req_id, 0, 56);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let mut good_hdr = [0u8; RPC_HEADER_BYTES];
        RpcHeader::request(
            vgpu_func::UNLOADING_GUEST_DRIVER,
            RPC_HEADER_BYTES as u32,
            10,
            1,
        )
        .encode(&mut good_hdr)
        .unwrap();
        fb.write_guest_mem(MSG_GPA, &good_hdr).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.unload_calls, 1);
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 56);

        // Separate case: submit a genuinely new request (request_id=58) IMMEDIATELY after
        // request_id=57's error-ack responseId write fails (while its owed reply is STILL held).
        // Request 58 must clear that stale owed reply, dispatch exactly once, and publish responseId=58.
        wr_u32(&mut req_id, 0, 57);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.write_guest_mem(MSG_GPA, &bad_hdr).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert!(session.has_pending_rpc_reply());
        fb.fail_write_gpa = None;
        wr_u32(&mut req_id, 0, 58);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.write_guest_mem(MSG_GPA, &good_hdr).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.unload_calls, 2);
        assert!(!session.has_pending_rpc_reply());
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 58);
    }

    #[test]
    fn dispatched_rpc_and_continuation_retry_publish_without_redispatching() {
        struct StrictOnceBackend {
            inner: MockVgpuHostBackend,
            fail_write_gpa: Option<u64>,
            free_calls: u32,
            ctrl_calls: u32,
            retire_events: [(u32, bool); 4],
            retire_count: usize,
            fail_retirement: bool,
        }
        impl VgpuHostBackend for StrictOnceBackend {
            fwd_setup_resp!();
            fn read_guest_mem(&mut self, gpa: u64, dst: &mut [u8]) -> Result<(), i32> {
                self.inner.read_guest_mem(gpa, dst)
            }
            fn write_guest_mem(&mut self, gpa: u64, src: &[u8]) -> Result<(), i32> {
                if self.fail_write_gpa == Some(gpa) {
                    return Err(-5);
                }
                self.inner.write_guest_mem(gpa, src)
            }
            fn inject_irq(&mut self, vector: u32) {
                self.inner.inject_irq(vector);
            }
            fn on_session_retire(&mut self, gfid: u32, unpub: bool) -> Result<(), i32> {
                if self.fail_retirement {
                    return Err(-16);
                }
                if self.retire_count < self.retire_events.len() {
                    self.retire_events[self.retire_count] = (gfid, unpub);
                    self.retire_count += 1;
                }
                Ok(())
            }
            fn rm_alloc(&mut self, c: u32, p: u32, o: u32, hc: u32, params: &mut [u8]) -> u32 {
                self.inner.rm_alloc(c, p, o, hc, params)
            }
            fn rm_free(&mut self, _c: u32, _p: u32, _o: u32) -> u32 {
                self.free_calls += 1;
                if self.free_calls == 1 {
                    rpc_result::SUCCESS
                } else {
                    // Any duplicate dispatch fails, matching non-idempotent RM FREE.
                    rpc_result::INVALID_STATE
                }
            }
            fn rm_control(&mut self, _c: u32, _o: u32, _cmd: u32, params: &mut [u8]) -> u32 {
                self.ctrl_calls += 1;
                if self.ctrl_calls != 1 {
                    return rpc_result::INVALID_STATE;
                }
                // Write a sentinel past the 4 KiB boundary in the continuation output buffer.
                if params.len() >= 5000 {
                    wr_u32(params, 4500, 0x1357_9bdf);
                }
                rpc_result::SUCCESS
            }
            fn rm_dup_object(&mut self, c: u32, p: u32, o: u32, cs: u32, os: u32, f: u32) -> u32 {
                self.inner.rm_dup_object(c, p, o, cs, os, f)
            }
        }

        let profile = VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None);
        let mut session = VgpuSession::new(1, profile);
        let mut fb = StrictOnceBackend {
            inner: MockVgpuHostBackend::new(BASE_GPA),
            fail_write_gpa: None,
            free_calls: 0,
            ctrl_calls: 0,
            retire_events: [(0, false); 4],
            retire_count: 0,
            fail_retirement: false,
        };
        let mut ctrl_buf = [0u8; 0x80];
        VgpuGspCtrlBuf {
            version: VGPU_GSP_CTRL_BUF_V2_VERSION,
            request_id: 1,
            response_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(RESP_GPA, VgpuBufSize::Size4K),
                bar2_offset: 0,
            },
            msg_buf: VgpuGspBufAddr {
                raw_addr: VgpuGspBufAddr::encode_sysmem(MSG_GPA, VgpuBufSize::Size128K),
                bar2_offset: 0,
            },
            ..VgpuGspCtrlBuf::default()
        }
        .encode(&mut ctrl_buf)
        .unwrap();
        fb.write_guest_mem(CTRL_GPA, &ctrl_buf).unwrap();
        let ctrl_raw = VgpuGspBufAddr::encode_sysmem(CTRL_GPA, VgpuBufSize::Size4K);
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_raw >> 32) as u32,
                &mut fb,
            )
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, ctrl_raw as u32, &mut fb)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();

        // 1. Single-frame FREE RPC: fail responseId write -> retry must NOT call rm_free again.
        let mut req_id = [0u8; 4];
        wr_u32(&mut req_id, 0, 81);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let mut free_frame = [0u8; RPC_HEADER_BYTES + 16];
        RpcHeader::request(vgpu_func::FREE, 16, 1, 1)
            .encode(&mut free_frame[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(&mut free_frame, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut free_frame, RPC_HEADER_BYTES + 4, 0xc1d0_0002);
        wr_u32(&mut free_frame, RPC_HEADER_BYTES + 8, 0xc1d0_0003);
        fb.write_guest_mem(MSG_GPA, &free_frame).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert_eq!(fb.free_calls, 1);
        fb.fail_write_gpa = None;
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.free_calls, 1);
        assert_eq!(session.stats.last_rpc_result, rpc_result::SUCCESS);
        let mut resp_id_out = [0u8; 4];
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 81);

        // 2. Completed continuation GSP_RM_CONTROL (> 4 KiB): fail msgBuf reply write first,
        //    then fail responseId write -> retries resume publication and deliver output bytes
        //    past 4096 while calling rm_control strictly once.
        let params_size = 5000usize;
        let total_len = RPC_HEADER_BYTES + 0x28 + params_size;
        let first_len = VGPU_MAX_SINGLE_RPC_BYTES;
        let cont_payload_len = total_len - first_len;

        // First fragment
        wr_u32(&mut req_id, 0, 82);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let mut frag1 = [0u8; VGPU_MAX_SINGLE_RPC_BYTES];
        RpcHeader::request(
            vgpu_func::GSP_RM_CONTROL,
            (first_len - RPC_HEADER_BYTES) as u32,
            20,
            1,
        )
        .encode(&mut frag1[..RPC_HEADER_BYTES])
        .unwrap();
        wr_u32(&mut frag1, RPC_HEADER_BYTES, 0xc1d0_0001);
        wr_u32(&mut frag1, RPC_HEADER_BYTES + 4, 0xc1d0_0002);
        wr_u32(&mut frag1, RPC_HEADER_BYTES + 8, 0x2080_9999);
        wr_u32(&mut frag1, RPC_HEADER_BYTES + 0x10, params_size as u32);
        fb.write_guest_mem(MSG_GPA, &frag1).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.ctrl_calls, 0);

        // Final continuation fragment: fail msgBuf reply write first!
        wr_u32(&mut req_id, 0, 83);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        let mut frag2 = [0u8; 2048];
        let frag2_len = RPC_HEADER_BYTES + cont_payload_len;
        RpcHeader::request(
            vgpu_func::CONTINUATION_RECORD,
            cont_payload_len as u32,
            21,
            1,
        )
        .encode(&mut frag2[..RPC_HEADER_BYTES])
        .unwrap();
        fb.write_guest_mem(MSG_GPA, &frag2[..frag2_len]).unwrap();
        fb.fail_write_gpa = Some(MSG_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert_eq!(fb.ctrl_calls, 1);

        // Retry 1: msgBuf succeeds, responseId fails.
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert_eq!(fb.ctrl_calls, 1);

        // Retry 2: even if msgBuf was clobbered while responseId was pending, retry rewrites
        // the saved reply frame before publishing responseId, keeping output past 4096 intact.
        fb.fail_write_gpa = None;
        fb.write_guest_mem(MSG_GPA, &[0xeeu8; 64]).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.ctrl_calls, 1);
        assert_eq!(session.stats.last_rpc_result, rpc_result::SUCCESS);
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 83);
        let mut out_reply = [0u8; 6144];
        fb.read_guest_mem(MSG_GPA, &mut out_reply[..total_len])
            .unwrap();
        let out_hdr = RpcHeader::decode(&out_reply[..RPC_HEADER_BYTES]).unwrap();
        assert_eq!(out_hdr.rpc_result, rpc_result::SUCCESS);
        assert_eq!(
            rd_u32(&out_reply, RPC_HEADER_BYTES + 0x28 + 4500),
            0x1357_9bdf
        );

        // 3. Retiring a session while an RPC reply is still unpublished notifies `on_session_retire`
        //    with `had_unpublished_reply = true` so the backend can reconcile host state.
        wr_u32(&mut req_id, 0, 84);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.write_guest_mem(MSG_GPA, &free_frame).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert!(session.has_pending_rpc_reply());
        fb.fail_write_gpa = None;
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, 0, &mut fb)
            .unwrap();
        fb.fail_retirement = true;
        let (s, setup_db) = (&mut session, doorbell_handle::VF_RPC_SETUP);
        assert_eq!(s.handle_doorbell(setup_db, &mut fb), Err(-16));
        assert!(!s.setup_complete && fb.retire_count == 0 && s.check_ioas_replacement().is_err());
        wr_u32(&mut req_id, 0, 93);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.fail_retirement = false;
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();
        assert!(!session.has_pending_rpc_reply());
        assert_eq!(fb.retire_count, 1);
        assert_eq!(fb.retire_events[0], (1, true));
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 84);

        // 4. Re-setup session: test readback-verified retry when msgBuf becomes unwritable
        //    after the reply was written (succeeds when intact, fails when mutated), and
        //    test abandoned RPC completion reporting on retirement after a different requestId.
        fb.write_guest_mem(CTRL_GPA, &ctrl_buf).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_SCRATCH_GUEST_RPC_HI,
                (ctrl_raw >> 32) as u32,
                &mut fb,
            )
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, ctrl_raw as u32, &mut fb)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();

        // 4a. Attempt 1 writes reply to msgBuf, fails responseId. Guest mutates msgBuf while
        //     msgBuf writes also fail -> retry must reject ack and keep the owed reply.
        let prev_free_calls = fb.free_calls;
        wr_u32(&mut req_id, 0, 85);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.write_guest_mem(MSG_GPA, &free_frame).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert_eq!(fb.free_calls, prev_free_calls + 1);
        let mut saved_reply = [0u8; RPC_HEADER_BYTES + 16];
        fb.read_guest_mem(MSG_GPA, &mut saved_reply).unwrap();
        // Corrupt a byte in msgBuf and fail writes to MSG_GPA -> readback mismatch blocks ack.
        fb.fail_write_gpa = None;
        fb.write_guest_mem(MSG_GPA, &[0x99u8; 4]).unwrap();
        fb.fail_write_gpa = Some(MSG_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert!(session.has_pending_rpc_reply());
        // Restore exact saved reply bytes in msgBuf while keeping MSG_GPA unwritable ->
        // bounded readback confirms intact reply and publishes responseId without redispatch.
        fb.fail_write_gpa = None;
        fb.write_guest_mem(MSG_GPA, &saved_reply).unwrap();
        fb.fail_write_gpa = Some(MSG_GPA);
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.free_calls, prev_free_calls + 1);
        assert!(!session.has_pending_rpc_reply());
        fb.read_guest_mem(RESP_GPA, &mut resp_id_out).unwrap();
        assert_eq!(rd_u32(&resp_id_out, 0), 85);

        // 4b. Abandon an unpublished reply by issuing a different requestId that completes
        //     cleanly, then retire session -> `on_session_retire` must still receive `true`.
        wr_u32(&mut req_id, 0, 86);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.fail_write_gpa = None;
        fb.write_guest_mem(MSG_GPA, &free_frame).unwrap();
        fb.fail_write_gpa = Some(RESP_GPA);
        assert_eq!(
            session.bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            ),
            Err(-5)
        );
        assert!(session.has_pending_rpc_reply());
        // New requestId 87 abandons 86's pending reply and completes normally.
        fb.fail_write_gpa = None;
        wr_u32(&mut req_id, 0, 87);
        fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
        fb.write_guest_mem(MSG_GPA, &free_frame).unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_MESSAGE,
                &mut fb,
            )
            .unwrap();
        assert!(!session.has_pending_rpc_reply());
        // Teardown must still report `had_unpublished_reply = true` due to abandoned req 86.
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_HI, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(bar0_reg::VF_SCRATCH_GUEST_RPC_LO, 0, &mut fb)
            .unwrap();
        session
            .bar0_write32(
                bar0_reg::VF_DOORBELL,
                doorbell_handle::VF_RPC_SETUP,
                &mut fb,
            )
            .unwrap();
        assert_eq!(fb.retire_count, 2);
        assert_eq!(fb.retire_events[1], (1, true));
    }

    #[test]
    fn rpc_replies_lifecycle_and_frame_tracking() {
        use vgpu_func as vf;
        let mk = |id, len, func| PendingRpcReply {
            request_id: id,
            reply_len: len,
            stat_func: func,
            stat_seq: id,
            status: rpc_result::SUCCESS,
        };
        let err = ReplyBody::Error([0u8; RPC_HEADER_BYTES]);
        let mut r = RpcReplies::NONE;
        assert!(!r.pending() && r.has_room() && r.saved().is_none() && r.find(10).is_none());
        assert!(!r.holds(0) && !r.clear() && !r.acknowledged(0) && !r.acknowledged(99));
        assert!(r.spare_frames().eq([0, 1, 2]));

        let saved = ReplyBody::dispatched(vf::GSP_RM_CONTROL, 0, false);
        let free = ReplyBody::dispatched(vf::FREE, 1, true);
        let recovery = ReplyBody::dispatched(vf::RM_API_CONTROL, 3, true);
        assert_eq!((saved.frame(), free.frame()), (Some(0), Some(1)));
        assert!(matches!(free, ReplyBody::Free(1)) && matches!(recovery, ReplyBody::Recovery(3)));
        assert_eq!(recovery.frame(), Some(3));
        assert_eq!((err.frame(), ReplyBody::ShortError.frame()), (None, None));
        assert_eq!(ReplyBody::FrameError(2).frame(), Some(2));

        let s0 = r.record(mk(10, 96, vf::GSP_RM_CONTROL), saved).unwrap();
        let s1 = r.record(mk(11, 72, vf::FREE), free).unwrap();
        let short = [0xa5u8; RPC_HEADER_BYTES + 8];
        let s2 = r
            .record_short_error(mk(12, short.len(), vf::ALLOC_OBJECT), &short)
            .unwrap();
        assert_eq!(&r.short_errors[s2][..short.len()], &short[..]);
        let s3 = r
            .record(mk(13, 300, vf::GSP_RM_ALLOC), ReplyBody::FrameError(2))
            .unwrap();

        assert!(r.pending() && !r.has_room() && r.saved() == Some(s0));
        assert_eq!(
            (r.find(10), r.find(11), r.find(12), r.find(13)),
            (Some(s0), Some(s1), Some(s2), Some(s3))
        );
        assert!(r.holds(0) && r.holds(1) && r.holds(2) && r.spare_frames().count() == 0);
        assert_eq!(r.record(mk(14, RPC_HEADER_BYTES, vf::NOP), err), Err(-16));
        assert_eq!(
            r.record_short_error(mk(14, short.len(), vf::NOP), &short),
            Err(-16)
        );

        // Acknowledging FREE preserves the older Saved reply waiting on publication.
        assert!(
            !r.acknowledged(s1) && r.has_room() && r.saved() == Some(s0) && r.find(11).is_none()
        );
        assert!(r.spare_frames().eq([1]));

        // Oversized or mismatched-length inline error is rejected with -EINVAL without consuming a slot.
        let big = [0u8; SHORT_ERROR_INLINE_BYTES + 1];
        assert_eq!(
            r.record_short_error(mk(15, big.len(), vf::GSP_RM_CONTROL), &big),
            Err(-22)
        );
        assert_eq!(
            r.record_short_error(mk(15, short.len() + 4, vf::GSP_RM_CONTROL), &short),
            Err(-22)
        );
        // Acknowledging an unadmitted error reply also preserves the older Saved reply.
        assert!(!r.acknowledged(s2) && r.saved() == Some(s0) && r.find(10) == Some(s0));
        assert_eq!((r.find(12), r.find(13)), (None, Some(s3)));
        assert!(!r.acknowledged(s0) && r.saved().is_none() && r.find(10).is_none());
        assert!(r.spare_frames().eq([0, 1]));
        let tiny = [0x3cu8; RPC_HEADER_BYTES];
        let s_reuse = r
            .record_short_error(mk(16, tiny.len(), vf::NOP), &tiny)
            .unwrap();
        assert!(s_reuse < s3 && r.short_errors[s_reuse][..tiny.len()] == tiny[..]);
        assert!(r.acknowledged(s_reuse) && r.find(13).is_none() && !r.pending());
        assert!(!r.drop_where(|o| o.reply.request_id == 999));
        let s_drop = r.record(mk(17, 64, vf::NOP), err).unwrap();
        assert!(
            r.find(17) == Some(s_drop)
                && r.drop_where(|o| o.reply.request_id == 17)
                && !r.pending()
        );
        let err_hdr = [0x5au8; RPC_HEADER_BYTES];
        let s4 = r
            .record(mk(20, RPC_HEADER_BYTES, vf::NOP), ReplyBody::Error(err_hdr))
            .unwrap();
        assert!(matches!(
            r.owed[s4].unwrap().body,
            ReplyBody::Error(b) if b == err_hdr
        ));
        assert!(r.clear() && !r.pending());
    }

    #[test]
    fn rpc_frame_validation_and_constants() {
        use vgpu_func as vf;
        let (buf, max) = (4096, VGPU_MAX_RPC_FRAME_BYTES);
        assert!(!frame_len_valid(RPC_HEADER_BYTES - 1, buf) && !frame_len_valid(buf + 1, buf));
        assert!(frame_len_valid(RPC_HEADER_BYTES, buf) && frame_len_valid(buf, buf));
        assert!(frame_len_valid(max, max * 2) && !frame_len_valid(max + 1, max * 2));

        let min_free = RPC_HEADER_BYTES + FREE_PARAMS_BYTES;
        assert!(!free_frame_valid(min_free - 1, buf) && !free_frame_valid(buf + 1, buf));
        assert!(free_frame_valid(min_free, buf) && free_frame_valid(min_free + 64, buf));

        for f in [
            vf::NOP,
            vf::FREE,
            vf::GSP_RM_CONTROL,
            vf::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS,
            vf::UNLOADING_GUEST_DRIVER,
        ] {
            assert!(is_known_rpc_function(f));
        }
        for f in [vf::CONTINUATION_RECORD, vf::ALLOC_DEVICE, 0xdead_beef] {
            assert!(!is_known_rpc_function(f));
        }

        for &(func, min_p) in &[
            (vf::NOP, 0),
            (vf::GET_BRAND_CAPS, 4),
            (vf::ALLOC_ROOT, 8),
            (vf::INVALIDATE_TLB, 12),
            (vf::CTRL_GPFIFO_SCHEDULE, 0x0d),
            (vf::UNSET_PAGE_DIRECTORY, 0x10),
            (vf::FREE, FREE_PARAMS_BYTES),
            (vf::ALLOC_EVENT, 0x1c),
            (vf::GSP_RM_CONTROL, 0x28),
            (vf::SET_PAGE_DIRECTORY, 0x30),
            (vf::ALLOC_MEMORY, 0x3c),
            (vf::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS, 8 + 0x54),
            (vf::ALLOC_CHANNEL_DMA, 0xf4),
            (vf::SET_GUEST_SYSTEM_INFO_EXT, 0x10c),
            (0xdead_beef, 0),
        ] {
            assert_eq!(min_payload_bytes(func), min_p);
            let min_f = RPC_HEADER_BYTES + min_p;
            assert!(!request_frame_valid(func, min_f - 1, buf));
            assert!(request_frame_valid(func, min_f, buf));
            assert!(request_frame_valid(func, min_f + 16, buf));
            assert!(!request_frame_valid(func, buf + 1, buf));
        }

        assert_eq!(NV01_EVENT_CLIENT_RM, 0x0400_0000);
        assert_eq!(
            CTRL_CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS,
            0xa06c_010a
        );
        assert_eq!(CTRL_CMD_DMA_SET_PAGE_DIRECTORY, 0x0080_1813);
        assert_eq!(CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY, 0x0080_1814);
        assert_eq!(rpc_result::INVALID_ADDRESS, 0x0000_001e);
        assert_eq!(rpc_result::INVALID_OBJECT_HANDLE, 0x0000_0033);
        assert_eq!(rpc_result::INVALID_PARAM_STRUCT, 0x0000_003a);
        assert_eq!(CONTROL_PUBLICATION_INVALID_ADDRESS, -99);
    }

    #[test]
    fn control_publication_gate_and_invalid_address_rewrite() {
        struct PubBackend {
            inner: MockVgpuHostBackend,
            pub_pending: bool,
            retired_invalid: bool,
            pub_err: i32,
            clear_on_err: bool,
            ctrl_calls: u32,
        }
        macro_rules! fwd {
            ($($f:ident($($a:ident: $t:ty),*) -> $r:ty;)*) => { $(fn $f(&mut self $(, $a: $t)*) -> $r { self.inner.$f($($a),*) })* };
        }
        impl VgpuHostBackend for PubBackend {
            type SetupResponse = usize;
            fwd! {
                prepare_setup_response(gpa: u64, len: usize) -> Result<usize, i32>; finish_setup_response(off: usize, resp: Option<&[u8]>) -> ();
                read_guest_mem(gpa: u64, dst: &mut [u8]) -> Result<(), i32>; write_guest_mem(gpa: u64, src: &[u8]) -> Result<(), i32>;
                inject_irq(vector: u32) -> (); rm_alloc(c: u32, p: u32, o: u32, cl: u32, d: &mut [u8]) -> u32;
                rm_dup_object(c: u32, p: u32, o: u32, cs: u32, os: u32, f: u32) -> u32;
            }
            fn rm_free(&mut self, c: u32, p: u32, o: u32) -> u32 {
                if self.pub_pending {
                    self.pub_pending = false;
                    self.retired_invalid = true;
                }
                self.inner.rm_free(c, p, o)
            }
            fn rm_control(&mut self, c: u32, o: u32, cmd: u32, params: &mut [u8]) -> u32 {
                self.ctrl_calls += 1;
                self.pub_pending = true;
                self.inner.rm_control(c, o, cmd, params)
            }
            fn control_publication_pending(&self) -> bool {
                self.pub_pending
            }
            fn complete_control_publication(&mut self) -> Result<(), i32> {
                if self.pub_err != 0 {
                    if self.clear_on_err {
                        self.pub_pending = false;
                    }
                    return Err(self.pub_err);
                }
                self.pub_pending = false;
                Ok(())
            }
            fn take_retired_control_publication_invalid_address(&mut self) -> bool {
                core::mem::take(&mut self.retired_invalid)
            }
        }
        let mut session = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 << 20, None));
        let mut mock = MockVgpuHostBackend::new(BASE_GPA);
        assert!(!mock.control_publication_pending() && !mock.channel_publication_pending());
        assert_eq!(mock.complete_control_publication(), Ok(()));
        assert!(!mock.take_retired_control_publication_invalid_address());
        setup_test_session(&mut session, &mut mock);
        let mut b = PubBackend {
            inner: mock,
            pub_pending: false,
            retired_invalid: false,
            pub_err: -16,
            clear_on_err: false,
            ctrl_calls: 0,
        };
        let send = |s: &mut VgpuSession, b: &mut PubBackend, id: u32, f: &[u8]| {
            let mut rid = [0u8; 4];
            wr_u32(&mut rid, 0, id);
            b.write_guest_mem(CTRL_GPA + 4, &rid).unwrap();
            b.write_guest_mem(MSG_GPA, f).unwrap();
            s.handle_doorbell(doorbell_handle::VF_RPC_MESSAGE, b)
        };
        let mut frame = [0u8; RPC_HEADER_BYTES + 0x28];
        RpcHeader::request(vgpu_func::GSP_RM_CONTROL, 0x28, 7, 1)
            .encode(&mut frame[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(
            &mut frame,
            RPC_HEADER_BYTES + 0x08,
            CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN,
        );
        assert_eq!(send(&mut session, &mut b, 91, &frame), Err(-16));
        assert!(b.ctrl_calls == 1 && session.has_pending_rpc_reply());
        // A non-settling request while `91` is saved and fenced is refused unread before staging
        // consumes a reply slot, leaving `91` owed and `pub_pending` latched.
        let mut bad_f = [0u8; RPC_HEADER_BYTES];
        RpcHeader::request(0xdead_beef, 0, 77, 1)
            .encode(&mut bad_f[..RPC_HEADER_BYTES])
            .unwrap();
        assert_eq!(send(&mut session, &mut b, 90, &bad_f), Err(-16));
        assert!(b.ctrl_calls == 1 && b.pub_pending && session.has_pending_rpc_reply());
        // A spurious/mismatched CONTINUATION_RECORD must also be rejected without calling
        // complete_control_publication(), leaving the pending publication and saved reply intact.
        let mut bad_cont = [0u8; RPC_HEADER_BYTES + 16];
        RpcHeader::request(vgpu_func::CONTINUATION_RECORD, 16, 99, 1)
            .encode(&mut bad_cont[..RPC_HEADER_BYTES])
            .unwrap();
        b.clear_on_err = true;
        assert_eq!(send(&mut session, &mut b, 86, &bad_cont), Err(-16));
        assert!(b.pub_pending && session.replies.find(91).is_some());
        b.clear_on_err = false;
        // Short SET_PAGE_DIRECTORY control and RM_API_CONTROL UNSET_PAGE_DIRECTORY bypass the
        // pending publication gate and leave `91` saved.
        let mut short_pd = [0u8; RPC_HEADER_BYTES + 0x28 + 16];
        RpcHeader::request(vgpu_func::GSP_RM_CONTROL, 0x28 + 16, 78, 1)
            .encode(&mut short_pd[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(
            &mut short_pd,
            RPC_HEADER_BYTES + 0x08,
            CTRL_CMD_DMA_SET_PAGE_DIRECTORY,
        );
        wr_u32(&mut short_pd, RPC_HEADER_BYTES + 0x10, 16);
        assert_eq!(send(&mut session, &mut b, 88, &short_pd), Ok(()));
        assert!(b.pub_pending && session.replies.saved().is_some());
        let mut rm_unset = [0u8; RPC_HEADER_BYTES + 0x20 + 4];
        RpcHeader::request(vgpu_func::RM_API_CONTROL, 0x20 + 4, 79, 1)
            .encode(&mut rm_unset[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(
            &mut rm_unset,
            RPC_HEADER_BYTES + 0x08,
            CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY,
        );
        wr_u32(&mut rm_unset, RPC_HEADER_BYTES + 0x18, 4);
        assert_eq!(send(&mut session, &mut b, 89, &rm_unset), Ok(()));
        assert!(b.pub_pending && session.replies.saved().is_some());
        // A full-size SET_PAGE_DIRECTORY control, past the inline error buffer, is a recovery reply: it is
        // published at once and acknowledging it leaves `91` owed.
        let mut full_pd = [0u8; RPC_HEADER_BYTES + 0x28 + 0x40];
        RpcHeader::request(vgpu_func::GSP_RM_CONTROL, 0x28 + 0x40, 98, 1)
            .encode(&mut full_pd[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(
            &mut full_pd,
            RPC_HEADER_BYTES + 0x08,
            CTRL_CMD_DMA_SET_PAGE_DIRECTORY,
        );
        wr_u32(&mut full_pd, RPC_HEADER_BYTES + 0x10, 0x40);
        assert_eq!(send(&mut session, &mut b, 98, &full_pd), Ok(()));
        assert!(b.ctrl_calls == 4 && b.pub_pending && session.replies.find(91).is_some());
        // The same recovery control reassembled from a fragmented primary and a continuation is also
        // published at once, and `91` stays owed.
        let mut frag_pd = [0u8; VGPU_MAX_SINGLE_RPC_BYTES];
        RpcHeader::request(
            vgpu_func::GSP_RM_CONTROL,
            (VGPU_MAX_SINGLE_RPC_BYTES - RPC_HEADER_BYTES) as u32,
            20,
            1,
        )
        .encode(&mut frag_pd[..RPC_HEADER_BYTES])
        .unwrap();
        wr_u32(
            &mut frag_pd,
            RPC_HEADER_BYTES + 0x08,
            CTRL_CMD_DMA_SET_PAGE_DIRECTORY,
        );
        wr_u32(&mut frag_pd, RPC_HEADER_BYTES + 0x10, 4200);
        assert_eq!(send(&mut session, &mut b, 99, &frag_pd), Ok(()));
        // A competing fragmented non-recovery primary must return -16 before attempting
        // try_complete_control_publication(), leaving both the continuation and pub_pending intact.
        let mut comp_frag = [0u8; VGPU_MAX_SINGLE_RPC_BYTES];
        RpcHeader::request(
            vgpu_func::GSP_RM_CONTROL,
            (VGPU_MAX_SINGLE_RPC_BYTES - RPC_HEADER_BYTES) as u32,
            22,
            1,
        )
        .encode(&mut comp_frag[..RPC_HEADER_BYTES])
        .unwrap();
        wr_u32(&mut comp_frag, RPC_HEADER_BYTES + 0x10, 4200);
        b.clear_on_err = true;
        assert_eq!(send(&mut session, &mut b, 101, &comp_frag), Err(-16));
        assert!(session.large_rpc_active && b.pub_pending && session.replies.find(91).is_some());
        b.clear_on_err = false;
        let mut cont = [0u8; RPC_HEADER_BYTES + 176];
        RpcHeader::request(vgpu_func::CONTINUATION_RECORD, 176, 21, 1)
            .encode(&mut cont[..RPC_HEADER_BYTES])
            .unwrap();
        assert_eq!(send(&mut session, &mut b, 100, &cont), Ok(()));
        assert!(
            b.ctrl_calls == 5
                && b.pub_pending
                && !session.large_rpc_active
                && session.replies.find(91).is_some()
        );
        // FREE bypasses the fenced publication while `91` stays owed, clearing the latch and
        // latching `retired_invalid`; retrying `91` then rewrites the saved reply to INVALID_ADDRESS.
        let mut free_f = [0u8; RPC_HEADER_BYTES + FREE_PARAMS_BYTES];
        RpcHeader::request(vgpu_func::FREE, FREE_PARAMS_BYTES as u32, 8, 1)
            .encode(&mut free_f[..RPC_HEADER_BYTES])
            .unwrap();
        assert_eq!(send(&mut session, &mut b, 92, &free_f), Ok(()));
        assert!(b.inner.free_count == 1 && !b.pub_pending && session.has_pending_rpc_reply());
        assert_eq!(send(&mut session, &mut b, 91, &frame), Ok(()));
        assert!(b.ctrl_calls == 5 && !session.has_pending_rpc_reply());
        let (mut out, mut rid) = ([0u8; RPC_HEADER_BYTES + 0x28], [0u8; 4]);
        b.read_guest_mem(MSG_GPA, &mut out).unwrap();
        b.read_guest_mem(RESP_GPA, &mut rid).unwrap();
        assert_eq!(
            RpcHeader::decode(&out[..RPC_HEADER_BYTES])
                .unwrap()
                .rpc_result,
            rpc_result::INVALID_ADDRESS
        );
        assert_eq!(
            (rd_u32(&out, RPC_HEADER_BYTES + 0x0c), rd_u32(&rid, 0)),
            (rpc_result::INVALID_ADDRESS, 91)
        );
        // Non-INVALID_ADDRESS completion error must propagate even if it clears the pending latch.
        b.pub_err = -5;
        b.clear_on_err = true;
        assert_eq!(send(&mut session, &mut b, 94, &frame), Err(-5));
        assert!(!b.pub_pending && session.has_pending_rpc_reply());
        b.read_guest_mem(RESP_GPA, &mut rid).unwrap();
        assert_eq!(rd_u32(&rid, 0), 91);
        b.pub_err = 0;
        b.clear_on_err = false;
        assert_eq!(send(&mut session, &mut b, 94, &frame), Ok(()));
        assert!(!session.has_pending_rpc_reply());
        // A competing fragmented primary returns -16 without replacing an active continuation.
        let mut frag = [0u8; 4096];
        RpcHeader::request(
            vgpu_func::GSP_RM_CONTROL,
            (4096 - RPC_HEADER_BYTES) as u32,
            9,
            1,
        )
        .encode(&mut frag[..RPC_HEADER_BYTES])
        .unwrap();
        wr_u32(&mut frag, RPC_HEADER_BYTES + 0x10, 4600);
        assert_eq!(send(&mut session, &mut b, 93, &frag), Ok(()));
        assert_eq!(send(&mut session, &mut b, 95, &frag), Err(-16));
        // SET_GUEST_SYSTEM_INFO < 620 is rejected pre-admission via ShortError and FrameError.
        let mut old_small = [0u8; RPC_HEADER_BYTES + 16];
        RpcHeader::request(vgpu_func::SET_GUEST_SYSTEM_INFO, 16, 10, 1)
            .encode(&mut old_small[..RPC_HEADER_BYTES])
            .unwrap();
        wr_u32(
            &mut old_small,
            RPC_HEADER_BYTES,
            VGX_MAJOR_VERSION_NUMBER_620,
        );
        wr_u32(
            &mut old_small,
            RPC_HEADER_BYTES + 4,
            VGX_MINOR_VERSION_NUMBER_620 - 1,
        );
        assert_eq!(send(&mut session, &mut b, 96, &old_small), Ok(()));
        assert_eq!(session.stats.last_rpc_result, rpc_result::NOT_SUPPORTED);
        let mut old_large = [0u8; RPC_HEADER_BYTES + SHORT_ERROR_INLINE_BYTES];
        RpcHeader::request(
            vgpu_func::SET_GUEST_SYSTEM_INFO,
            SHORT_ERROR_INLINE_BYTES as u32,
            11,
            1,
        )
        .encode(&mut old_large[..RPC_HEADER_BYTES])
        .unwrap();
        wr_u32(
            &mut old_large,
            RPC_HEADER_BYTES,
            VGX_MAJOR_VERSION_NUMBER_620 - 1,
        );
        wr_u32(&mut old_large, RPC_HEADER_BYTES + 4, 0xff);
        assert_eq!(send(&mut session, &mut b, 97, &old_large), Ok(()));
        assert_eq!(session.stats.last_rpc_result, rpc_result::NOT_SUPPORTED);
    }

    #[test]
    fn set_guest_system_info_negotiates_guest_minor_at_major_620() {
        let mut session = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 << 20, None));
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut b);
        let mut negotiate = |id: u32, major: u32, minor: u32| {
            let mut f = [0u8; RPC_HEADER_BYTES + 0x10];
            RpcHeader::request(vgpu_func::SET_GUEST_SYSTEM_INFO, 0x10, id, 1)
                .encode(&mut f[..RPC_HEADER_BYTES])
                .unwrap();
            wr_u32(&mut f, RPC_HEADER_BYTES, major);
            wr_u32(&mut f, RPC_HEADER_BYTES + 4, minor);
            let mut rid = [0u8; 4];
            wr_u32(&mut rid, 0, id);
            b.write_guest_mem(CTRL_GPA + 4, &rid).unwrap();
            b.write_guest_mem(MSG_GPA, &f).unwrap();
            session
                .handle_doorbell(doorbell_handle::VF_RPC_MESSAGE, &mut b)
                .unwrap();
            (session.negotiated_vgx_major, session.negotiated_vgx_minor)
        };
        // A guest at major 620 keeps its own minor; a newer major is clamped to 620 with the 620 minor.
        assert_eq!(
            negotiate(1, VGX_MAJOR_VERSION_NUMBER_620, 0x20),
            (VGX_MAJOR_VERSION_NUMBER_620, 0x20)
        );
        assert_eq!(
            negotiate(2, VGX_MAJOR_VERSION_NUMBER_620 + 1, 0x01),
            (VGX_MAJOR_VERSION_NUMBER_620, VGX_MINOR_VERSION_NUMBER_620)
        );
    }

    #[test]
    fn unknown_and_short_requests_are_refused_unadmitted() {
        let mut session = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 << 20, None));
        let mut fb = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut session, &mut fb);
        // Requests the dispatcher never runs: an unknown function, and ALLOC_MEMORY one byte short of its payload.
        let cases = [
            (
                60u32,
                0xdead_beef,
                RPC_HEADER_BYTES,
                rpc_result::RPC_UNKNOWN_FUNCTION,
            ),
            (
                61,
                vgpu_func::ALLOC_MEMORY,
                RPC_HEADER_BYTES + 0x3b,
                rpc_result::RPC_INVALID_MESSAGE_FORMAT,
            ),
        ];
        for (id, function, len, status) in cases {
            let mut frame = [0u8; RPC_HEADER_BYTES + 0x3b];
            RpcHeader::request(function, (len - RPC_HEADER_BYTES) as u32, id, 1)
                .encode(&mut frame[..RPC_HEADER_BYTES])
                .unwrap();
            let mut req_id = [0u8; 4];
            wr_u32(&mut req_id, 0, id);
            fb.write_guest_mem(CTRL_GPA + 4, &req_id).unwrap();
            fb.write_guest_mem(MSG_GPA, &frame[..len]).unwrap();
            session
                .bar0_write32(
                    bar0_reg::VF_DOORBELL,
                    doorbell_handle::VF_RPC_MESSAGE,
                    &mut fb,
                )
                .unwrap();
            let mut resp_id = [0u8; 4];
            fb.read_guest_mem(RESP_GPA, &mut resp_id).unwrap();
            assert_eq!(rd_u32(&resp_id, 0), id);
            assert_eq!(session.stats.last_rpc_result, status);
            assert!(!session.has_pending_rpc_reply());
        }
        assert_eq!(fb.unload_count, 0);
    }

    fn send_vrpc_status(
        s: &mut VgpuSession,
        b: &mut MockVgpuHostBackend,
        id: u32,
        func: u32,
        payload: &[u8],
    ) -> u32 {
        send_vrpc(s, b, id, id, func, payload).0.rpc_result
    }

    #[test]
    fn alloc_object_kepler_channel_group_a_repack_and_bounds() {
        let mut s = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None));
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut s, &mut b);

        // 1. 12-byte `param_KEPLER_CHANNEL_GROUP_A` repacks into 32-byte SDK struct.
        let mut p = [0u8; 24 + 12];
        wr_u32(&mut p, 0x00, 0xc1d0_0001);
        wr_u32(&mut p, 0x04, 0xde00_0002);
        wr_u32(&mut p, 0x08, 0x7560_0003);
        wr_u32(&mut p, 0x0c, rm_class::KEPLER_CHANNEL_GROUP_A);
        wr_u32(&mut p, 0x10, 12);
        wr_u32(&mut p, 24, 0xe000_0010); // hObjectError
        wr_u32(&mut p, 28, 0x0a50_0020); // hVASpace
        wr_u32(&mut p, 32, 0x0000_0001); // engineType
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 1, vgpu_func::ALLOC_OBJECT, &p),
            rpc_result::SUCCESS
        );
        assert_eq!(b.alloc_count, 1);
        assert_eq!(
            b.last_alloc_handles,
            (0xc1d0_0001, 0xde00_0002, 0x7560_0003)
        );
        assert_eq!(b.last_alloc_host_class, rm_class::KEPLER_CHANNEL_GROUP_A);
        assert_eq!(b.last_alloc_params_len, 32);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x00), 0xe000_0010);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x04), 0);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x08), 0x0a50_0020);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x0c), 0x0000_0001);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x10), 0);

        // 2. Non-12-byte TSG params pass through without repacking.
        let mut raw_tsg = [0u8; 24 + 20];
        wr_u32(&mut raw_tsg, 0x0c, rm_class::KEPLER_CHANNEL_GROUP_A);
        wr_u32(&mut raw_tsg, 0x10, 20);
        wr_u32(&mut raw_tsg, 24 + 4, 0x55aa_1234);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 2, vgpu_func::ALLOC_OBJECT, &raw_tsg),
            rpc_result::SUCCESS
        );
        assert_eq!(b.last_alloc_params_len, 20);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x04), 0x55aa_1234);

        // 3. Declared `param_len > avail_param_len` is rejected pre-admission without calling rm_alloc.
        let mut over = [0u8; 24 + 8];
        wr_u32(&mut over, 0x0c, rm_class::KEPLER_CHANNEL_GROUP_A);
        wr_u32(&mut over, 0x10, 12);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 3, vgpu_func::ALLOC_OBJECT, &over),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        assert_eq!(b.alloc_count, 2);
    }

    #[test]
    fn alloc_event_repack_and_short_frame_rejection() {
        let mut s = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None));
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut s, &mut b);

        let mut p = [0u8; 0x1c];
        wr_u32(&mut p, 0x00, 0xc100_0001); // hClient
        wr_u32(&mut p, 0x04, 0xc100_0002); // hParentClient
        wr_u32(&mut p, 0x0c, 0x0b00_0003); // hObject (parent)
        wr_u32(&mut p, 0x10, 0xe000_0004); // hEvent
        wr_u32(&mut p, 0x14, 0x0000_0005); // hClass (NV01_EVENT)
        wr_u32(&mut p, 0x18, 0x0000_0017); // notifyIndex
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 1, vgpu_func::ALLOC_EVENT, &p),
            rpc_result::SUCCESS
        );
        assert_eq!(b.alloc_count, 1);
        assert_eq!(
            b.last_alloc_handles,
            (0xc100_0001, 0x0b00_0003, 0xe000_0004)
        );
        assert_eq!(b.last_alloc_host_class, 0x0000_0005);
        assert_eq!(b.last_alloc_params_len, 24);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x00), 0xc100_0002);
        assert_eq!(rd_u32(&b.last_alloc_params_head, 0x08), 0x0000_0005);
        assert_eq!(
            rd_u32(&b.last_alloc_params_head, 0x0c),
            0x0000_0017 | NV01_EVENT_CLIENT_RM
        );
        assert_eq!(rd_u64(&b.last_alloc_params_head, 0x10), 0);

        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 2, vgpu_func::ALLOC_EVENT, &[0u8; 0x1b]),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        assert_eq!(b.alloc_count, 1);
    }

    #[test]
    fn set_and_unset_page_directory_rpc_dispatch() {
        let mut s = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None));
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut s, &mut b);

        let mut set_pd = [0u8; 0x30];
        wr_u32(&mut set_pd, 0x00, 0xc100_0010);
        wr_u32(&mut set_pd, 0x04, 0xde00_0020);
        wr_u64(&mut set_pd, 0x10, 0x0000_0001_2345_0000);
        wr_u32(&mut set_pd, 0x18, 0x0000_0008);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 1, vgpu_func::SET_PAGE_DIRECTORY, &set_pd),
            rpc_result::SUCCESS
        );
        assert_eq!(b.control_count, 1);
        assert_eq!(b.last_control_handles, (0xc100_0010, 0xde00_0020));
        assert_eq!(b.last_control_cmd, CTRL_CMD_DMA_SET_PAGE_DIRECTORY);
        assert_eq!(b.last_control_params_len, 32);
        assert_eq!(
            rd_u64(&b.last_control_params_head, 0x00),
            0x0000_0001_2345_0000
        );
        assert_eq!(rd_u32(&b.last_control_params_head, 0x08), 0x0000_0008);

        let mut unset_pd = [0u8; 0x10];
        wr_u32(&mut unset_pd, 0x00, 0xc100_0010);
        wr_u32(&mut unset_pd, 0x04, 0xde00_0020);
        wr_u32(&mut unset_pd, 0x08, 0x0a50_0099);
        assert_eq!(
            send_vrpc_status(
                &mut s,
                &mut b,
                2,
                vgpu_func::UNSET_PAGE_DIRECTORY,
                &unset_pd
            ),
            rpc_result::SUCCESS
        );
        assert_eq!(b.control_count, 2);
        assert_eq!(b.last_control_handles, (0xc100_0010, 0xde00_0020));
        assert_eq!(b.last_control_cmd, CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY);
        assert_eq!(b.last_control_params_len, 8);
        assert_eq!(rd_u32(&b.last_control_params_head, 0x00), 0x0a50_0099);

        assert_eq!(
            send_vrpc_status(
                &mut s,
                &mut b,
                3,
                vgpu_func::SET_PAGE_DIRECTORY,
                &[0u8; 0x2f]
            ),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        assert_eq!(
            send_vrpc_status(
                &mut s,
                &mut b,
                4,
                vgpu_func::UNSET_PAGE_DIRECTORY,
                &[0u8; 0x0f]
            ),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        assert_eq!(b.control_count, 2);
    }

    #[test]
    fn promote_fault_method_buffers_and_pre_admission_validation() {
        let mut s = VgpuSession::new(1, VgpuStaticProfile::ga106_vgpu(256 * 1024 * 1024, None));
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        setup_test_session(&mut s, &mut b);

        let mut promote = [0u8; 8 + 0x54];
        wr_u32(&mut promote, 0x00, 0xc100_00aa);
        wr_u32(&mut promote, 0x04, 0x7560_00bb);
        wr_u32(&mut promote, 8, 0x1122_3344);
        wr_u32(&mut promote, 8 + 0x40, 0x5566_7788);
        wr_u32(&mut promote, 8 + 0x50, 2);
        let f = vgpu_func::CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS;
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 1, f, &promote),
            rpc_result::SUCCESS
        );
        assert_eq!(b.control_count, 1);
        assert_eq!(b.last_control_handles, (0xc100_00aa, 0x7560_00bb));
        assert_eq!(
            b.last_control_cmd,
            CTRL_CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS
        );
        assert_eq!(b.last_control_params_len, 0x58);
        let mut out = [0u8; RPC_HEADER_BYTES + 8 + 0x54];
        b.read_guest_mem(MSG_GPA, &mut out).unwrap();
        assert_eq!(
            (
                rd_u32(&out, RPC_HEADER_BYTES + 8),
                rd_u32(&out, RPC_HEADER_BYTES + 8 + 0x40),
                rd_u32(&out, RPC_HEADER_BYTES + 8 + 0x50),
            ),
            (0x1122_3344, 0x5566_7788 ^ 0x00ff_00ff, 2)
        );

        // Record an outstanding saved owed reply and verify malformed pre-admission refusals
        // leave it intact and recoverable without re-dispatching.
        let owed_slot = s
            .replies
            .record(
                PendingRpcReply {
                    request_id: 99,
                    reply_len: RPC_HEADER_BYTES,
                    stat_func: vgpu_func::NOP,
                    stat_seq: 99,
                    status: rpc_result::SUCCESS,
                },
                ReplyBody::Saved(0),
            )
            .unwrap();
        assert_eq!(s.replies.saved(), Some(owed_slot));

        wr_u32(&mut promote, 8 + 0x50, 3);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 2, f, &promote),
            rpc_result::INVALID_ARGUMENT
        );
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 3, f, &[0u8; 8 + 0x53]),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );

        let mut bad_ctrl = [0u8; 0x28 + 8];
        wr_u32(&mut bad_ctrl, 0x10, 16);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 4, vgpu_func::GSP_RM_CONTROL, &bad_ctrl),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        let mut bad_alloc = [0u8; 24 + 4];
        wr_u32(&mut bad_alloc, 0x10, 12);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 8, vgpu_func::ALLOC_OBJECT, &bad_alloc),
            rpc_result::RPC_INVALID_MESSAGE_FORMAT
        );
        assert_eq!(b.control_count, 1);

        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 5, vgpu_func::IDLE_CHANNELS, &[]),
            rpc_result::INVALID_ARGUMENT
        );
        let mut bad_idle = [0u8; 12];
        wr_u32(&mut bad_idle, 8, 1);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 6, vgpu_func::IDLE_CHANNELS, &bad_idle),
            rpc_result::INVALID_ARGUMENT
        );
        assert_eq!(b.idle_chan_count, 0);
        // Saved owed reply 99 survived every malformed pre-admission refusal and recovers cleanly.
        assert_eq!(s.replies.saved(), Some(owed_slot));
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 99, vgpu_func::NOP, &[]),
            rpc_result::SUCCESS
        );
        assert_eq!(s.replies.saved(), None);

        let mut good_idle = [0u8; 24];
        wr_u32(&mut good_idle, 8, 1);
        assert_eq!(
            send_vrpc_status(&mut s, &mut b, 7, vgpu_func::IDLE_CHANNELS, &good_idle),
            rpc_result::SUCCESS
        );
        assert_eq!(b.idle_chan_count, 1);
    }

    #[test]
    fn init_in_place_bar0_masked_hw_errors_and_ioas_check() {
        use {bar0_reg::*, doorbell_handle::VF_RPC_SETUP as SETUP};
        let mut s = VgpuSession::new(0, VgpuStaticProfile::ga106_vgpu(256 << 20, None));
        (s.setup_complete, s.teardown_pending, s.ctrl_buf_gpa) = (true, true, Some(BASE_GPA));
        s.init_in_place(3, 512 << 20, Some(0x1920_00a1), 128 << 20);
        let p = VgpuStaticProfile::ga106_vgpu(512 << 20, Some(0x1920_00a1));
        let e = VgpuSession::new(3, p.with_bar1_size(128 << 20));
        assert!(s.profile == e.profile && s.gfid == 3 && s.timer_ns == e.timer_ns);
        assert!(s.ctrl_buf_gpa.is_none() && s.large_rpc_hdr == e.large_rpc_hdr);
        assert!(s.bar0_read32(PMC_BOOT_1) == 0 && s.bar0_read32(PMC_BOOT_1) == p.boot1);
        let mut b = MockVgpuHostBackend::new(BASE_GPA);
        let (pdb, sz0) = (VF_MMU_INVALIDATE_PDB, VF_MMU_FAULT_BUFFER_SIZE_0);
        let (rpc, db, udb) = (VF_SCRATCH_GUEST_RPC_LO, VF_DOORBELL, VF_USERMODE_DOORBELL);
        (s.intr_leaf_pending[0], s.scratch[0], b.hw_invalidate_pdb) =
            (0x101, 0x1234_abcd, 0x1234_5678);
        assert!(s.bar0_write32_masked(VF_CPU_INTR_LEAF_BASE, 1, 0xff, &mut b) == Ok(()));
        assert!(s.bar0_write32_masked(VF_MAILBOX_SCRATCH_BASE, 0x5600, 0xff00, &mut b) == Ok(()));
        assert_eq!(s.bar0_write32_masked(pdb, 0xab00, 0xff00, &mut b), Ok(()));
        assert_eq!(s.bar0_write32_masked(sz0, 0x55, 0xff, &mut b), Ok(()));
        assert!(s.intr_leaf_pending[0] == 0x100 && s.scratch[0] == 0x1234_56cd);
        assert!(s.mmu_fault_size[0] == 0x55 && s.mmu_invalidate_pdb == 0x1234_ab78);
        assert_eq!(s.bar0_read32_with_backend(pdb, &mut b), Ok(0x1234_ab78));
        b.hw_read_error = -5;
        assert!(s.bar0_read32_with_backend(VF_USERMODE_TIME_0, &mut b) == Err(-5));
        assert_eq!(s.bar0_write32_masked(pdb, 1, 0xff, &mut b), Err(-5));
        (b.hw_read_error, b.hw_write_error) = (0, -19);
        assert!(s.bar0_write32(VF_BAR2_BLOCK, 2, &mut b) == Err(-19) && s.bar2_block == 0);
        b.hw_write_error = 0;
        assert!(s.check_ioas_replacement().is_ok() && s.bar0_write32(udb, 7, &mut b) == Err(-19));
        assert!(s.bar0_write32(rpc, 8, &mut b).is_ok() && s.check_ioas_replacement() == Err(-16));
        setup_test_session(&mut s, &mut b);
        b.hw_write_error = -5;
        let (tr, inv) = (VF_CPU_INTR_LEAF_TRIGGER, VF_MMU_INVALIDATE);
        let (l2s, l2p) = (VF_L2_SYSMEM_INVALIDATE, VF_L2_PEERMEM_INVALIDATE);
        let sz1 = VF_MMU_FAULT_BUFFER_SIZE_1;
        for r in [db, tr, udb, inv, l2s, l2p, sz0, sz1] {
            assert!(s.bar0_write32_masked(r, 1 << 30, 0xff << 24, &mut b) == Err(-22));
        }
        assert_eq!(s.bar0_write32(udb, 7, &mut b), Err(-5));
        b.hw_write_error = 0;
        assert!(s.bar0_write32(sz0, 3 << 30, &mut b).is_ok() && s.mmu_fault_size[0] == 0x8000_0080);
        let lo = s.ctrl_scratch_raw() as u32 & !1;
        s.bar0_write32(rpc, lo, &mut b).unwrap();
        s.bar0_write32(db, SETUP, &mut b).unwrap();
        assert!(s.ctrl_scratch_raw() == 0 && s.check_ioas_replacement().is_ok());
        s.teardown_pending = true;
        assert!(s.check_ioas_replacement().is_err() && s.bar0_write32(udb, 7, &mut b) == Err(-19));
    }
}
