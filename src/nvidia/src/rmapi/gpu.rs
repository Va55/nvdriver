//! GPU-bound classes of the RM API and the information controls that need no engine state.
//!
//! Classes: `NV01_DEVICE_0` (0x80, Device), `NV20_SUBDEVICE_0` (0x2080, Subdevice),
//! `NV2081_BINAPI` (0x2081, BinaryApi) and `NV_CONFIDENTIAL_COMPUTE` (0xcb33).
//!
//! Every rule was observed by executing the original (580.178.04) on a GPU object that its
//! own probe and attach routines built for a GV100 (`tools/check_rmapi_binary.py`, record
//! `target/rmapi/original-rmapi-gpu.txt`, replayed without a mask by `rmapi::gpu_tests`).
//! That object is constructed but not initialized: the state stages that follow the attach
//! in the original's first open are not executed there, and they do not exist in this
//! driver. The commands implemented here are the ones whose inputs are fixed by the PCI
//! function, by the registers the attach reads, or by request-time bookkeeping; the table
//! [`UNAVAILABLE`] names what each other workload command is missing.
//!
//! | command | original handler | inputs |
//! |---|---|---|
//! | 0x800280 | `_nv022207rm` -> `_nv031413rm` | GPUs of the device instance |
//! | 0x800289 | `_nv022213rm` | `os_is_grid_supported`, GPU+0xe00, GPU+0x4de6 |
//! | 0x20800119 | `_nv057843rm` | GPU+0x4de3, +0x4de4, +0x4de5, +0x90e, +0x4de2 |
//! | 0x20800131 | `_nv057864rm` | GPU+0x1e2c |
//! | 0x20800145 / 0x20800146 | `_nv057773rm` / `_nv057886rm` | GPU+0x1e2c, GPU+0x1e34 |
//! | 0x20801701 | `_nv058218rm` | GPU+0xd10..+0xd1c (`_nv030823rm` from PMC_BOOT_0), +0xd38 |
//! | 0x20801801 | `_nv057435rm` | GPU+0xcec, +0xcf4, +0xcf8 (`_nv030601rm`) |
//! | 0x2080182b | `_nv057419rm` -> `_nv057420rm` | none on GV100 (`_nv017359rm` is empty) |
//! | 0x20803601 | `_nv057956rm` -> `_nv057957rm` | none without GSP |
//! | 0x20808159 | `_nv057845rm` -> `_nv030743rm` | GPU+0x6d66..+0x6d8e |
//! | 0x20808162 | `_nv057749rm` | GPU+0x541f on GV100 |
//! | 0x20810108 | `_nv017850rm` -> `_nv029325rm` | none on GV100 (no entries) |
//! | 0xcb330101 | `_nv021482rm` | system properties +0xa4..+0xa8, GPU manager capabilities |
//!
//! Slice 3b adds the commands whose state the original's constructors and the start of its
//! PreInit pass build; the producers are in `rmapi::providers`:
//!
//! | command | original handler | producer |
//! |---|---|---|
//! | 0x800292 | `_nv022202rm` -> `_nv030463rm` | `providers::class_db` |
//! | 0x801402 | `_nv022229rm` -> `_nv013913rm` -> `_nv039407rm` | `providers::kernel_bus` |
//! | 0x2080182a | `_nv057446rm` -> `_nv057447rm` | `providers::bif` |
//! | 0x2080220c / 0x20802210 | `_nv058617rm` / `_nv058619rm` -> `_nv042163rm` | `providers::kernel_rc` |
//!
//! Slice 3c adds the engine list, whose state the copy-engine stage bodies of the first
//! open produce (`providers::kernel_ce`), and slice 4 the address-space objects
//! (`rmapi::vaspace`):
//!
//! | command or class | original | producer |
//! |---|---|---|
//! | 0x20800170 | `_nv057800rm` -> `_nv031235rm` | `providers::kernel_ce` |
//! | 0x90f1, 0x801806 | `_nv059869rm`, `_nv022155rm` | `vaspace::construct`, `vaspace::va_caps` |
//! | 0x503c, 0x503c0102, 0x503c0103 | `_nv059452rm`, `_nv059454rm`, `_nv059457rm` | `vaspace::P2p` |
//!
//! Slice 6 adds the channel classes and their controls (`rmapi::channel`, hardware effects
//! behind `channel::Engine`) and the event class (`rmapi::event`).
use super::mem_mapper::{MemMapperNode, ObjectIdentities, MM_OBJ_ID_MISSING};
use crate::gpu::gv100_ce_scrub::{CopyPath, ScrubCeOutcome};
use crate::gpu::{
    chip_arch::{ArchFamily, MmuFormat},
    cpu_rm_info,
};
use crate::mmu::ramin::Aperture;
use crate::resources::ResourceDescriptor;
use crate::rmapi::channel::{self, Engine, MemoryInfo, PageDir, Resolver, SpaceInfo};
use crate::rmapi::control_table::ControlMethod;
use crate::rmapi::ctrl_ext;
use crate::rmapi::ctrl_ext10;
use crate::rmapi::ctrl_ext2;
use crate::rmapi::ctrl_ext3;
use crate::rmapi::ctrl_ext4;
use crate::rmapi::ctrl_ext5;
use crate::rmapi::ctrl_ext6;
use crate::rmapi::ctrl_ext7;
use crate::rmapi::ctrl_ext8;
use crate::rmapi::ctrl_ext9;
use crate::rmapi::event;
use crate::rmapi::memory::{self, Backing, OsMemory, Stay, VideoRegion};
use crate::rmapi::providers::bif::{self, Atomics};
use crate::rmapi::providers::class_db::{self, DisplayFuse, Stage};
use crate::rmapi::providers::kernel_bus::{self, Chipset};
use crate::rmapi::providers::kernel_ce::{self, CeMapping};
use crate::rmapi::providers::kernel_rc::{self, Requests, Watchdog};
use crate::rmapi::providers::tmr;
use crate::rmapi::rusd;
use crate::rmapi::server::{Caller, ObjectRef, Objects, Scope};
use crate::rmapi::slab::{DefaultAlloc, DynVec, HandleIndex, RmAlloc, Slab};
use crate::rmapi::status;
use crate::rmapi::system::GpuTable;
use crate::rmapi::vaspace::{self, Constructed, P2p, VaSpace};
use nv_rs_abi::NvStatus;
#[cfg(test)]
extern crate std;

pub const CLASS_DEVICE: u32 = 0x80;
pub const CLASS_SUBDEVICE: u32 = 0x2080;
pub const CLASS_BINARY_API: u32 = 0x2081;
pub const CLASS_P2P: u32 = 0x503b;
pub const CLASS_DEBUGGER: u32 = 0x83de;
pub const CLASS_DEBUGGER_V2: u32 = 0x83df;
pub const CLASS_GF100_PROFILER: u32 = 0x90cc;
pub const CLASS_MAXWELL_PROFILER: u32 = 0xb0cc;
pub const CLASS_MAXWELL_PROFILER_CONTEXT: u32 = 0xb1cc;
pub const CLASS_MAXWELL_PROFILER_DEVICE: u32 = 0xb2cc;
pub const CLASS_ACCESS_COUNTER_NOTIFY_BUFFER: u32 = 0xc365;
pub const CLASS_MAXWELL_SEC2: u32 = 0xb6b9;
pub const CLASS_NVENC_SW_SESSION: u32 = 0xa0bc;
pub const CLASS_NVFBC_SW_SESSION: u32 = 0xa0bd;
pub const CLASS_GF100_TIMED_SEMAPHORE_SW: u32 = 0x9074;
pub const CLASS_SUBDEVICE_DIAG: u32 = 0x208f;
pub const CLASS_NV40_I2C: u32 = 0x402c;
pub const CLASS_GF100_DISP_SF_USER: u32 = 0x9072;
pub const CLASS_GF100_ZBC_CLEAR: u32 = 0x9096;
pub const CLASS_MEMORY_MAPPER: u32 = 0x00fe;
pub const CLASS_AMPERE_SMC_PARTITION_REF: u32 = 0xc637;
pub const CLASS_AMPERE_SMC_EXEC_PARTITION_REF: u32 = 0xc638;
pub const CLASS_AMPERE_SMC_CONFIG_SESSION: u32 = 0xc639;
pub const CLASS_AMPERE_SMC_MONITOR_SESSION: u32 = 0xc640;
pub const CLASS_KEPLER_DEVICE_VGPU: u32 = 0xa080;
pub const CLASS_HOST_VGPU_DEVICE: u32 = 0xa082;
pub const CLASS_GRID_DISPLAYLESS: u32 = 0xa083;
pub const CLASS_HOST_VGPU_DEVICE_KERNEL: u32 = 0xa084;
pub const CLASS_AMP_OFA: u32 = 0xc6fa;
pub const CLASS_ADA_OFA: u32 = 0xc7fa;
pub const CLASS_HOPPER_OFA: u32 = 0xc9fa;
pub const CLASS_AMP_NVJPG: u32 = 0xc4d1;
pub const CLASS_HOPPER_NVJPG: u32 = 0xc9d1;
pub const CLASS_MEMORY_MULTICAST_FABRIC: u32 = 0x00fd;
pub const CLASS_SEMAPHORE_SURFACE: u32 = 0x00da;
pub const CLASS_CONFIDENTIAL_COMPUTE: u32 = 0xcb33;
pub const CLASS_MPS_COMPUTE: u32 = 0x900e;
pub const CMD_DEBUG_SET_EXCEPTION_MASK: u32 = 0x83de_0309;
pub const CMD_DEBUG_READ_ALL_SM_ERROR_STATES: u32 = 0x83de_030c;

pub const CMD_NUM_SUBDEVICES: u32 = 0x80_0280;
pub const CMD_GPU_GET_SUBDEVICE_MASKS: u32 = 0x80_0281;
pub const CMD_GPU_SET_DISPLAY_OWNER: u32 = 0x80_0282;
pub const CMD_GPU_GET_DISPLAY_OWNER: u32 = 0x80_0283;
pub const CMD_GPU_SET_VIDLINK: u32 = 0x80_0285;
pub const CMD_VIRTUALIZATION_MODE: u32 = 0x80_0289;
pub const CMD_GPU_GET_BYTE_541D: u32 = 0x80_028e;
pub const CMD_GPU_SYNC_DISPLAY_OWNER: u32 = 0x80_0290;
pub const CMD_GPU_GET_BYTE_96A: u32 = 0x80_0298;
pub const CMD_SIMULATION_INFO: u32 = 0x2080_0119;
pub const CMD_SET_COMPUTE_MODE_RULES: u32 = 0x2080_0130;
pub const CMD_QUERY_COMPUTE_MODE_RULES: u32 = 0x2080_0131;
pub const CMD_GPU_QUERY_GCX_PRESENT: u32 = 0x2080_013c;
pub const CMD_GPU_SET_FB_422: u32 = 0x2080_014c;
pub const CMD_ACQUIRE_COMPUTE_MODE_RESERVATION: u32 = 0x2080_0145;
pub const CMD_RELEASE_COMPUTE_MODE_RESERVATION: u32 = 0x2080_0146;
pub const CMD_ARCH_INFO: u32 = 0x2080_1701;
pub const CMD_MC_SERVICE_INTERRUPTS: u32 = 0x2080_1702;
pub const CMD_CLK_GET_DOMAINS: u32 = 0x2080_9001;
pub const CMD_CLK_GET_INFO_V2: u32 = 0x2080_9004;
pub const CMD_CLK_GET_PUBLIC_DOMAINS: u32 = 0x2080_9009;
pub const CMD_CLK_GET_PUBLIC_DOMAIN_INFO: u32 = 0x2080_9064;
pub const CMD_PERF_GET_PSTATES_INFO: u32 = 0x2080_a001;
pub const CMD_PERF_GET_ACTIVE_CLOCKING: u32 = 0x2080_a005;
pub const CMD_PERF_SET_ACTIVE_CLOCKING: u32 = 0x2080_a006;
pub const CMD_PERF_GET_CURRENT_PSTATE_INDEX: u32 = 0x2080_a009;
pub const CMD_PERF_SET_AUX_POWER_STATE: u32 = 0x2080_a00e;
pub const CMD_PERF_GET_AUX_POWER_STATE: u32 = 0x2080_a00f;
pub const CMD_PERF_GET_POWERSTATE_CAPS: u32 = 0x2080_a020;
pub const CMD_PERF_GET_VIRTUAL_PSTATE_INFO: u32 = 0x2080_a026;
pub const CMD_PERF_GET_CAPS: u32 = 0x2080_a084;
pub const CMD_PERF_GET_CURRENT_PSTATE: u32 = 0x2080_2068;
pub const CMD_PERF_GET_UTILIZATION: u32 = 0x2080_2069;
pub const CMD_PERF_GET_PERF_DECREASE_INFO: u32 = 0x2080_206e;
pub const CMD_MC_GET_MANUFACTURER: u32 = 0x2080_1703;
pub const CMD_PCI_INFO: u32 = 0x2080_1801;
/// `NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2` (28 bytes), added after 580.178.04 (580.196.07 NVML
/// asks for it when it reports `pci.bus_id`).
pub const CMD_PCI_INFO_V2: u32 = 0x2080_183c;
pub const CMD_C2C_INFO: u32 = 0x2080_182b;
pub const CMD_GSP_FEATURES: u32 = 0x2080_3601;
pub const CMD_BYTE_TABLE: u32 = 0x2080_8159;
pub const CMD_PREDICATE: u32 = 0x2080_8162;
pub const CMD_GPU_ACQUIRE_RESOURCE_LOCK: u32 = 0x2080_8163;
pub const CMD_GPU_RELEASE_RESOURCE_LOCK: u32 = 0x2080_8164;
pub const CMD_GPU_GET_BYTE_6D65: u32 = 0x2080_8165;
pub const CMD_GPU_GET_VIRT_BAREMETAL_MODE: u32 = 0x2080_81ea;
pub const CMD_GPU_NOOP_0167: u32 = 0x2080_0167;
pub const CMD_GPU_QUERY_STATE_01B2: u32 = 0x2080_01b2;
pub const CMD_GPU_UNSUPPORTED_01E4: u32 = 0x2080_01e4;
pub const CMD_BUS_GET_BIF_CHIPSET_FLAGS: u32 = 0x2080_1817;
pub const CMD_NVLINK_SET_MIG_FABRIC: u32 = 0x2080_3086;
pub const CMD_NVLINK_GET_BYTE_1660: u32 = 0x2080_3087;
pub const CMD_PERF_GET_BYTE_88221: u32 = 0x2080_a02a;
pub const CMD_PERF_GET_BYTE_88222: u32 = 0x2080_a02b;
pub const CMD_PERF_GET_BYTE_353: u32 = 0x2080_a02f;
pub const CMD_PERF_GET_FLAG_337: u32 = 0x2080_a030;
pub const CMD_PERF_SET_BYTE_88223: u32 = 0x2080_a03a;
pub const CMD_PERF_GET_BYTE_8DA2C: u32 = 0x2080_a06c;
pub const CMD_CLK_SET_PUBLIC_DOMAIN_65: u32 = 0x2080_9065;
pub const CMD_RC_GET_CLEAN_ERROR_HISTORY: u32 = 0x2080_2212;
pub const CMD_NVLINK_SET_BYTE_30678: u32 = 0x2080_3092;
pub const CMD_CLK_GET_FLAG_7F6: u32 = 0x2080_9038;
pub const CMD_CLK_SET_FLAG_7F6: u32 = 0x2080_9039;
pub const CMD_PERF_SET_FLAG_340: u32 = 0x2080_a053;
pub const CMD_PERF_GET_FLAG_33B: u32 = 0x2080_a054;
pub const CMD_PERF_GET_COUNTERS_88210: u32 = 0x2080_a05e;
pub const CMD_PERF_GET_WORD_1B70: u32 = 0x2080_a063;
pub const CMD_PERF_GET_BYTE_378: u32 = 0x2080_a06e;
pub const CMD_PERF_GET_FLAG_378: u32 = 0x2080_a06f;
pub const CMD_PERF_SET_FLAG_881F0: u32 = 0x2080_a074;
pub const CMD_PERF_SET_BYTE_8F208: u32 = 0x2080_a085;
pub const CMD_PERF_QUERY_357: u32 = 0x2080_a08c;
pub const CMD_PERF_SET_FLAG_337: u32 = 0x2080_a031;
pub const CMD_NVLINK_GET_BYTE_30540: u32 = 0x2080_3041;
pub const CMD_PERF_SET_357: u32 = 0x2080_a08d;
pub const CMD_PERF_GET_357_BYTE: u32 = 0x2080_a08e;
pub const CMD_PERF_GET_WORDS_1B98: u32 = 0x2080_a0a0;
pub const CMD_PERF_NOOP_A0BA: u32 = 0x2080_a0ba;
pub const CMD_PERF_GET_CLK_BYTE_179: u32 = 0x2080_a0bb;
pub const CMD_PERF_GET_BYTE_88226: u32 = 0x2080_a0f4;
pub const CMD_VGPU_UNSUPPORTED_4002: u32 = 0x2080_4002;
pub const CMD_VGPU_UNSUPPORTED_4008: u32 = 0x2080_4008;
pub const CMD_BINARY_API_108: u32 = 0x2081_0108;
pub const CMD_CC_CAPABILITIES: u32 = 0xcb33_0101;
pub const CMD_CLASS_LIST: u32 = 0x80_0292;
pub const CMD_HOST_CAPS: u32 = 0x80_1402;
pub const CMD_PCIE_GPU_ATOMICS: u32 = 0x2080_182a;
pub const CMD_RC_GET_WATCHDOG_INFO: u32 = 0x2080_2209;
pub const CMD_RC_GET_ERROR_COUNT: u32 = 0x2080_2205;
pub const CMD_RC_GET_ERROR_V2: u32 = 0x2080_2213;
pub const CMD_RC_RESET_COUNTER: u32 = 0x2080_2207;
pub const CMD_RC_DISABLE_WATCHDOG: u32 = 0x2080_220a;
pub const CMD_RC_ENABLE_WATCHDOG: u32 = 0x2080_220b;
pub const CMD_GPU_GET_SUBDEVICE_MASK: u32 = 0x2080_0118;
pub const CMD_GPU_GET_COMPUTE_MODE_RESERVATION_STATE: u32 = 0x2080_0128;
pub const CMD_GPU_GET_FERMI_GPC_INFO: u32 = 0x2080_0137;
pub const CMD_GPU_GET_FERMI_TPC_INFO: u32 = 0x2080_0138;
pub const CMD_GPU_GET_FERMI_ZCULL_INFO: u32 = 0x2080_0139;
pub const CMD_GPU_GET_ID: u32 = 0x2080_0142;
pub const CMD_GPU_SET_COMPUTE_PROHIBITED: u32 = 0x2080_0143;
pub const CMD_GPU_GET_COMPUTE_PROHIBITED: u32 = 0x2080_0144;
pub const CMD_GPU_MODIFY_SW_STATE_PERSISTENCE: u32 = 0x80_0287;
pub const CMD_GPU_QUERY_SW_STATE_PERSISTENCE: u32 = 0x80_0288;
pub const CMD_ECC_GET_REPAIR_STATUS: u32 = 0x2080_3404;
pub const CMD_RC_RELEASE_WATCHDOG_REQUESTS: u32 = 0x2080_220c;
pub const CMD_RC_SOFT_DISABLE_WATCHDOG: u32 = 0x2080_2210;
pub const CMD_RC_SET_CLEAN_ERROR_HISTORY: u32 = 0x2080_2211;
pub const CMD_ENGINES: u32 = 0x2080_0170;
pub const CMD_FB_CAPS_V2: u32 = 0x80_1307;
pub const CMD_FB_SET_DEFAULT_VIDMEM_PHYSICALITY: u32 = 0x80_1308;
pub const CMD_PERF_SET_CUDA_LIMIT: u32 = 0x80_1909;
pub const CMD_GPU_INFO_V2: u32 = 0x2080_0102;
pub const CMD_GPU_NAME_STRING: u32 = 0x2080_0110;
pub const CMD_GPU_SHORT_NAME_STRING: u32 = 0x2080_0111;
pub const CMD_GPU_ECC_STATUS: u32 = 0x2080_012f;
pub const CMD_GPU_GID_INFO: u32 = 0x2080_014a;
pub const CMD_GPU_SET_MIG_MODE: u32 = 0x2080_0183;
pub const CMD_GPU_GET_FABRIC_STATE: u32 = 0x2080_0189;
pub const CMD_GPU_SET_VGPU_BAR1_P2P: u32 = 0x2080_0190;
pub const CMD_GPU_SET_VGPU_BAR1_MODE: u32 = 0x2080_0192;
pub const CMD_GPU_COMPUTE_POLICY: u32 = 0x2080_0195;
pub const CMD_GR_INFO: u32 = 0x2080_1201;
pub const CMD_GR_SET_CTXSW_PREEMPTION_MODE: u32 = 0x2080_1210;
pub const CMD_GR_GLOBAL_SM_ORDER: u32 = 0x2080_121b;
pub const CMD_GR_CAPS_V2: u32 = 0x2080_1227;
pub const CMD_GR_GPC_MASK: u32 = 0x2080_122a;
pub const CMD_GR_TPC_MASK: u32 = 0x2080_122b;
pub const CMD_GR_NUM_TPCS_FOR_GPC: u32 = 0x2080_1234;
pub const CMD_GR_PES_MASK: u32 = 0x2080_1237;
pub const CMD_FB_INFO_V1: u32 = 0x2080_1301;
pub const CMD_FB_INFO_V2: u32 = 0x2080_1303;
pub const CMD_FB_GET_GPU_CACHE_INFO: u32 = 0x2080_1315;
pub const CMD_FB_SET_MEMSYS_8C49: u32 = 0x2080_1341;
pub const CMD_MC_QUERY_POWERGATING_PARAMETER: u32 = 0x2080_1706;
pub const CMD_MC_SET_POWERGATING_PARAMETER: u32 = 0x2080_1707;
pub const CMD_MC_SET_GMMU_200: u32 = 0x2080_170c;
pub const CMD_PCI_BAR_INFO: u32 = 0x2080_1803;
pub const CMD_BUS_INFO: u32 = 0x2080_1802;
pub const CMD_BUS_INFO_V2: u32 = 0x2080_1823;
pub const CMD_BIOS_INFO: u32 = 0x2080_0802;
/// `NV2080_CTRL_BIOS_INFO_MAX_SIZE` (580.178.04 & 620.73.04 `ctrl2080bios.h:42`).
pub const BIOS_INFO_MAX_SIZE: usize = 0x0f;
/// `NV2080_CTRL_BUS_INFO_MAX_LIST_SIZE` (580.178.04 `ctrl2080bus.h:341`, 620.73.04 `:390`).
pub const BUS_INFO_MAX_LIST_SIZE: usize = 0x34;
/// `NV2080_CTRL_FB_INFO_MAX_LIST_SIZE` (580.178.04 `ctrl2080fb.h:372`, 620.73.04 `:397`).
pub const FB_INFO_MAX_LIST_SIZE: usize = 0x80;
pub const CMD_GPU_QUERY_ECC_CONFIGURATION: u32 = 0x2080_0133;
pub const CMD_GPU_GET_OEM_BOARD_INFO: u32 = 0x2080_013f;
pub const CMD_GPU_GET_INFOROM_OBJECT_VERSION: u32 = 0x2080_014b;
pub const CMD_GPU_GET_INFOROM_IMAGE_VERSION: u32 = 0x2080_0156;
pub const CMD_GPU_QUERY_INFOROM_ECC_SUPPORT: u32 = 0x2080_0157;
pub const CMD_GPU_GET_FABRIC_PROBE_STATE: u32 = 0x2080_01a3;
pub const CMD_GPU_GET_PART_NUMBER: u32 = 0x2080_01a4;
pub const CMD_FB_GET_OFFLINED_PAGES: u32 = 0x2080_1322;
pub const CMD_NVLINK_GET_PLATFORM_INFO: u32 = 0x2080_3083;
pub const CMD_THERMAL_POLICY_GET_INFO: u32 = 0x2080_852a;
pub const CMD_THERMAL_POLICY_GET_STATUS: u32 = 0x2080_852b;
pub const CMD_THERMAL_POLICY_GET_CONTROL: u32 = 0x2080_852c;
pub const CMD_THERMAL_DEVICE_GET_INFO: u32 = 0x2080_8536;
pub const CMD_THERMAL_CHANNEL_GET_INFO: u32 = 0x2080_853a;
pub const CMD_THERMAL_CHANNEL_GET_STATUS: u32 = 0x2080_853b;
pub const CMD_THERMAL_EVENT_STATS: u32 = 0x2080_8542;
pub const CMD_THERMAL_EVENT_TEMP: u32 = 0x2080_8546;
pub const CMD_CLK_DOMAINS_GET_INFO: u32 = 0x2080_9019;
pub const CMD_PERF_GET_PERF_DECREASE_INFO_A014: u32 = 0x2080_a014;
pub const CMD_PERF_GET_PSTATES20_BOOST: u32 = 0x2080_a060;
pub const CMD_PERF_GET_CLOCKS_THROTTLE_REASONS_COUNTERS: u32 = 0x2080_a081;
pub const CMD_PERF_VPSTATES_GET_INFO: u32 = 0x2080_a0a4;
pub const CMD_PERF_VPSTATES_GET_CONTROL: u32 = 0x2080_a0a6;
pub const CMD_PERF_PSTATES_GET_INFO: u32 = 0x2080_a0a7;
pub const CMD_PERF_PSTATES_GET_STATUS: u32 = 0x2080_a0a8;
pub const CMD_PMGR_PWR_MONITOR_GET_INFO: u32 = 0x2080_a612;
pub const CMD_PMGR_PWR_MONITOR_GET_STATUS: u32 = 0x2080_a613;
pub const CMD_PMGR_PWR_POLICY_GET_INFO: u32 = 0x2080_a618;
pub const CMD_PMGR_PWR_POLICY_GET_CONTROL: u32 = 0x2080_a61a;
pub const CMD_PMGR_PWR_POLICY_IDX_INFO_GET: u32 = ctrl_ext4::CMD_PMGR_A61C;
pub const CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET_CLIENT: u32 = 0x2080_a61d;
pub const CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET: u32 = 0x2080_a61f;
pub const CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_INPUT_GET: u32 = ctrl_ext4::CMD_PMGR_A629;
pub const CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_OUTPUT_GET: u32 = ctrl_ext4::CMD_PMGR_A62B;
pub const CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET: u32 = 0x2080_e61e;
pub const CMD_PERF_LIMITS_SET_STATUS_V2: u32 = ctrl_ext4::CMD_PERF_E0_E0AF;
pub const CMD_ECC_GET_AGGREGATE_ERROR_COUNTS: u32 = 0x2080_b400;
pub const CMD_ECC_GET_DETAILED_ERROR_COUNTS: u32 = 0x2080_b402;
pub const CMD_INFOROM_BBX_GET_FLUSH_INFO: u32 = 0x90e7_0113;
pub const CMD_GR_ECC_GET_ERRORS: u32 = 0xc3e0_0101;
pub const CMD_FB_ECC_GET_ERRORS: u32 = 0xc3e1_0101;
pub const CMD_BUS_SET_KBIF_PCIE_GEN: u32 = 0x2080_182c;
pub const CMD_PERF_BOOST: u32 = 0x2080_200a;
pub const CMD_CE_ALL_CAPS: u32 = 0x2080_2a0a;
pub const CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO: u32 = 0x2080_0406;
pub const CMD_GPU_GET_ENCODER_STATS: u32 = 0x2080_016d;
pub const CMD_GPU_GET_FBC_STATS: u32 = 0x2080_017b;
pub const CMD_THERMAL_SYSTEM_EXECUTE_V2: u32 = 0x2080_0513;
pub const CMD_BUS_GET_PCIE_ERROR_COUNTERS: u32 = 0x2080_1813;
pub const CMD_BUS_GET_PEX_UTIL_COUNTERS: u32 = 0x2080_1819;
pub const CMD_PERF_GET_ENGINE_UTILIZATION: u32 = 0x2080_2087;
pub const CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS: u32 = 0x2080_a080;
pub const CMD_PERF_GET_UTILIZATION_V2: u32 = 0x2080_a097;
pub const CMD_NVLINK_CAPS: u32 = 0x2080_3001;
pub const CMD_NVLINK_STATUS: u32 = 0x2080_3002;
pub const CMD_NVLINK_SET_LINK_POWER: u32 = 0x2080_300c;
pub const CMD_NVLINK_GET_LINK_POWER: u32 = 0x2080_300e;
pub const CMD_NVLINK_SET_POWER_STATE: u32 = 0x2080_3023;
pub const CMD_NVLINK_SYNC_LINKS: u32 = 0x2080_303a;
pub const CMD_GRMGR_FS_INFO: u32 = 0x2080_3801;

/// Commands on GPU-bound objects that have a body here.
pub const IMPLEMENTED: [u32; 2075] = [
    CMD_DEBUG_SET_EXCEPTION_MASK,
    CMD_DEBUG_READ_ALL_SM_ERROR_STATES,
    CMD_NUM_SUBDEVICES,
    CMD_GPU_GET_SUBDEVICE_MASKS,
    CMD_GPU_SET_DISPLAY_OWNER,
    CMD_GPU_GET_DISPLAY_OWNER,
    CMD_GPU_SET_VIDLINK,
    CMD_VIRTUALIZATION_MODE,
    CMD_GPU_GET_BYTE_541D,
    CMD_GPU_SYNC_DISPLAY_OWNER,
    CMD_GPU_GET_BYTE_96A,
    CMD_FB_SET_DEFAULT_VIDMEM_PHYSICALITY,
    CMD_FB_SET_MEMSYS_8C49,
    CMD_MC_QUERY_POWERGATING_PARAMETER,
    CMD_MC_SET_POWERGATING_PARAMETER,
    CMD_MC_SET_GMMU_200,
    CMD_BUS_SET_KBIF_PCIE_GEN,
    CMD_SIMULATION_INFO,
    CMD_SET_COMPUTE_MODE_RULES,
    CMD_QUERY_COMPUTE_MODE_RULES,
    CMD_GPU_QUERY_GCX_PRESENT,
    CMD_GPU_SET_FB_422,
    CMD_GPU_GET_FERMI_GPC_INFO,
    CMD_GPU_GET_FERMI_TPC_INFO,
    CMD_GPU_GET_FERMI_ZCULL_INFO,
    CMD_GPU_SET_COMPUTE_PROHIBITED,
    CMD_GPU_GET_COMPUTE_PROHIBITED,
    CMD_ACQUIRE_COMPUTE_MODE_RESERVATION,
    CMD_RELEASE_COMPUTE_MODE_RESERVATION,
    CMD_ARCH_INFO,
    CMD_MC_SERVICE_INTERRUPTS,
    CMD_CLK_GET_DOMAINS,
    CMD_CLK_GET_INFO_V2,
    CMD_CLK_GET_PUBLIC_DOMAINS,
    CMD_CLK_GET_PUBLIC_DOMAIN_INFO,
    CMD_PERF_GET_PSTATES_INFO,
    CMD_PERF_GET_ACTIVE_CLOCKING,
    CMD_PERF_SET_ACTIVE_CLOCKING,
    CMD_PERF_GET_CURRENT_PSTATE_INDEX,
    CMD_PERF_SET_AUX_POWER_STATE,
    CMD_PERF_GET_AUX_POWER_STATE,
    CMD_PERF_GET_POWERSTATE_CAPS,
    CMD_PERF_GET_VIRTUAL_PSTATE_INFO,
    CMD_PERF_GET_CAPS,
    CMD_PERF_GET_CURRENT_PSTATE,
    CMD_PERF_GET_UTILIZATION,
    CMD_PERF_GET_PERF_DECREASE_INFO,
    CMD_MC_GET_MANUFACTURER,
    CMD_PCI_INFO,
    CMD_C2C_INFO,
    CMD_GSP_FEATURES,
    CMD_BYTE_TABLE,
    CMD_PREDICATE,
    CMD_GPU_ACQUIRE_RESOURCE_LOCK,
    CMD_GPU_RELEASE_RESOURCE_LOCK,
    CMD_GPU_GET_BYTE_6D65,
    CMD_GPU_GET_VIRT_BAREMETAL_MODE,
    CMD_GPU_NOOP_0167,
    CMD_GPU_QUERY_STATE_01B2,
    CMD_GPU_UNSUPPORTED_01E4,
    CMD_BUS_GET_BIF_CHIPSET_FLAGS,
    CMD_NVLINK_SET_MIG_FABRIC,
    CMD_NVLINK_GET_BYTE_1660,
    CMD_PERF_GET_BYTE_88221,
    CMD_PERF_GET_BYTE_88222,
    CMD_PERF_GET_BYTE_353,
    CMD_PERF_GET_FLAG_337,
    CMD_PERF_SET_BYTE_88223,
    CMD_PERF_GET_BYTE_8DA2C,
    CMD_CLK_SET_PUBLIC_DOMAIN_65,
    CMD_RC_GET_CLEAN_ERROR_HISTORY,
    CMD_NVLINK_SET_BYTE_30678,
    CMD_CLK_GET_FLAG_7F6,
    CMD_CLK_SET_FLAG_7F6,
    CMD_PERF_SET_FLAG_340,
    CMD_PERF_GET_FLAG_33B,
    CMD_PERF_GET_COUNTERS_88210,
    CMD_PERF_GET_WORD_1B70,
    CMD_PERF_GET_BYTE_378,
    CMD_PERF_GET_FLAG_378,
    CMD_PERF_SET_FLAG_881F0,
    CMD_PERF_SET_BYTE_8F208,
    CMD_PERF_QUERY_357,
    CMD_PERF_SET_FLAG_337,
    CMD_NVLINK_GET_BYTE_30540,
    CMD_PERF_SET_357,
    CMD_PERF_GET_357_BYTE,
    CMD_PERF_GET_WORDS_1B98,
    CMD_PERF_NOOP_A0BA,
    CMD_PERF_GET_CLK_BYTE_179,
    CMD_PERF_GET_BYTE_88226,
    CMD_VGPU_UNSUPPORTED_4002,
    CMD_VGPU_UNSUPPORTED_4008,
    CMD_BINARY_API_108,
    CMD_CC_CAPABILITIES,
    CMD_CLASS_LIST,
    CMD_HOST_CAPS,
    CMD_PCIE_GPU_ATOMICS,
    CMD_RC_GET_WATCHDOG_INFO,
    CMD_RC_GET_ERROR_COUNT,
    CMD_RC_GET_ERROR_V2,
    CMD_RC_RESET_COUNTER,
    CMD_RC_DISABLE_WATCHDOG,
    CMD_RC_ENABLE_WATCHDOG,
    CMD_GPU_GET_SUBDEVICE_MASK,
    CMD_GPU_GET_COMPUTE_MODE_RESERVATION_STATE,
    CMD_GPU_GET_ID,
    CMD_GPU_MODIFY_SW_STATE_PERSISTENCE,
    CMD_GPU_QUERY_SW_STATE_PERSISTENCE,
    CMD_ECC_GET_REPAIR_STATUS,
    CMD_RC_RELEASE_WATCHDOG_REQUESTS,
    CMD_RC_SOFT_DISABLE_WATCHDOG,
    CMD_RC_SET_CLEAN_ERROR_HISTORY,
    CMD_ENGINES,
    CMD_FB_CAPS_V2,
    CMD_PERF_SET_CUDA_LIMIT,
    CMD_GPU_INFO_V2,
    CMD_GPU_NAME_STRING,
    CMD_GPU_SHORT_NAME_STRING,
    CMD_GPU_ECC_STATUS,
    CMD_GPU_GID_INFO,
    CMD_GPU_SET_MIG_MODE,
    CMD_GPU_GET_FABRIC_STATE,
    CMD_GPU_SET_VGPU_BAR1_P2P,
    CMD_GPU_SET_VGPU_BAR1_MODE,
    CMD_GPU_COMPUTE_POLICY,
    CMD_GR_INFO,
    CMD_GR_SET_CTXSW_PREEMPTION_MODE,
    CMD_GR_GLOBAL_SM_ORDER,
    CMD_GR_CAPS_V2,
    CMD_GR_GPC_MASK,
    CMD_GR_TPC_MASK,
    CMD_GR_NUM_TPCS_FOR_GPC,
    CMD_GR_PES_MASK,
    CMD_FB_INFO_V2,
    CMD_FB_GET_GPU_CACHE_INFO,
    CMD_PCI_BAR_INFO,
    CMD_BUS_INFO_V2,
    CMD_GPU_QUERY_ECC_CONFIGURATION,
    CMD_GPU_GET_OEM_BOARD_INFO,
    CMD_GPU_GET_INFOROM_OBJECT_VERSION,
    CMD_GPU_GET_INFOROM_IMAGE_VERSION,
    CMD_GPU_QUERY_INFOROM_ECC_SUPPORT,
    crate::rmapi::pid_info::CMD_GET_PIDS,
    CMD_GPU_GET_FABRIC_PROBE_STATE,
    CMD_GPU_GET_PART_NUMBER,
    CMD_FB_GET_OFFLINED_PAGES,
    CMD_NVLINK_GET_PLATFORM_INFO,
    CMD_THERMAL_POLICY_GET_INFO,
    CMD_THERMAL_POLICY_GET_STATUS,
    CMD_THERMAL_POLICY_GET_CONTROL,
    CMD_THERMAL_DEVICE_GET_INFO,
    CMD_THERMAL_CHANNEL_GET_INFO,
    CMD_THERMAL_CHANNEL_GET_STATUS,
    CMD_THERMAL_EVENT_STATS,
    CMD_THERMAL_EVENT_TEMP,
    CMD_CLK_DOMAINS_GET_INFO,
    CMD_PERF_GET_PERF_DECREASE_INFO_A014,
    CMD_PERF_GET_PSTATES20_BOOST,
    CMD_PERF_GET_CLOCKS_THROTTLE_REASONS_COUNTERS,
    CMD_PERF_VPSTATES_GET_INFO,
    CMD_PERF_VPSTATES_GET_CONTROL,
    CMD_PERF_PSTATES_GET_INFO,
    CMD_PERF_PSTATES_GET_STATUS,
    CMD_PMGR_PWR_MONITOR_GET_INFO,
    CMD_PMGR_PWR_MONITOR_GET_STATUS,
    CMD_PMGR_PWR_POLICY_GET_INFO,
    CMD_PMGR_PWR_POLICY_GET_CONTROL,
    CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET_CLIENT,
    CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET,
    CMD_ECC_GET_AGGREGATE_ERROR_COUNTS,
    CMD_ECC_GET_DETAILED_ERROR_COUNTS,
    CMD_INFOROM_BBX_GET_FLUSH_INFO,
    CMD_GR_ECC_GET_ERRORS,
    CMD_FB_ECC_GET_ERRORS,
    CMD_PERF_BOOST,
    CMD_CE_ALL_CAPS,
    CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO,
    CMD_GPU_GET_ENCODER_STATS,
    CMD_GPU_GET_FBC_STATS,
    CMD_THERMAL_SYSTEM_EXECUTE_V2,
    CMD_BUS_GET_PCIE_ERROR_COUNTERS,
    CMD_BUS_GET_PEX_UTIL_COUNTERS,
    CMD_PERF_GET_ENGINE_UTILIZATION,
    CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS,
    CMD_PERF_GET_UTILIZATION_V2,
    CMD_NVLINK_CAPS,
    CMD_NVLINK_STATUS,
    CMD_NVLINK_SET_LINK_POWER,
    CMD_NVLINK_GET_LINK_POWER,
    CMD_NVLINK_SET_POWER_STATE,
    CMD_NVLINK_SYNC_LINKS,
    CMD_GRMGR_FS_INFO,
    vaspace::CMD_VA_CAPS,
    vaspace::CMD_P2P_REGISTER_VA_SPACE,
    vaspace::CMD_P2P_UNREGISTER_VA_SPACE,
    memory::CMD_ADDR_SPACE_TYPE,
    memory::CMD_P2P_REGISTER_VIDMEM,
    memory::CMD_P2P_UNREGISTER_VIDMEM,
    channel::CMD_SCHEDULE,
    channel::CMD_SET_TIMESLICE,
    channel::CMD_PREEMPT,
    channel::CMD_CHANNEL_LIST,
    channel::CMD_CLASS_ENGINE_ID,
    channel::CMD_WORK_SUBMIT_TOKEN,
    channel::CMD_CTX_BUFFER_SIZE,
    channel::CMD_PROMOTE_CTX,
    channel::CMD_EVICT_CTX,
    ctrl_ext::CMD_DEV_BIF_GET_PCIE_POWER_CONTROL_MASK,
    ctrl_ext::CMD_DEV_GPU_GET_VIRTUALIZATION_SWITCH,
    ctrl_ext::CMD_DEV_CIPHER_AES_ENCRYPT,
    ctrl_ext::CMD_DEV_CIPHER_SESSION_KEY,
    ctrl_ext::CMD_DEV_CIPHER_SESSION_KEY_STATUS,
    ctrl_ext::CMD_DEV_DMA_GET_CAPS,
    ctrl_ext::CMD_DEV_DMA_SET_DEFAULT_VASPACE,
    ctrl_ext::CMD_GPU_GET_ENGINE_PARTNER_LIST_2360,
    ctrl_ext::CMD_GPU_GET_COMPUTE_SWIZZLE_ID,
    ctrl_ext::CMD_GPU_UNSUPPORTED_01B1,
    ctrl_ext::CMD_GPU_UNSUPPORTED_01E3,
    ctrl_ext::CMD_GPU_SET_POWER_FEATURE_543E,
    ctrl_ext::CMD_GPU_GET_STATE_9B8_F4,
    ctrl_ext::CMD_GPU_EXEC_9B8_F6,
    ctrl_ext::CMD_GPU_EXEC_9B8_F7,
    ctrl_ext::CMD_GPU_SET_9B8_F8,
    ctrl_ext::CMD_GPU_RESET_9B8_F9,
    ctrl_ext::CMD_TIMER_CANCEL,
    ctrl_ext::CMD_CIPHER_AES_ENCRYPT,
    ctrl_ext::CMD_CIPHER_SESSION_KEY,
    ctrl_ext::CMD_CIPHER_SESSION_KEY_STATUS,
    ctrl_ext::CMD_INTERNAL_DISP_0A01,
    ctrl_ext::CMD_INTERNAL_NVLINK_GET_306D0,
    ctrl_ext::CMD_INTERNAL_PERF_CHECK_1FF8,
    ctrl_ext::CMD_INTERNAL_DISP_0A4B,
    ctrl_ext::CMD_INTERNAL_LOOKUP_DEVID_0A55,
    ctrl_ext::CMD_INTERNAL_2360_0A57,
    ctrl_ext::CMD_INTERNAL_ZERO_UNSUP_0A5C,
    ctrl_ext::CMD_INTERNAL_NVLINK_SET_30558,
    ctrl_ext::CMD_INTERNAL_PERF_GET_8F1F0,
    ctrl_ext::CMD_INTERNAL_NVLINK_GET_830,
    ctrl_ext::CMD_INTERNAL_NVLINK_SET_809,
    ctrl_ext::CMD_INTERNAL_PERF_CLEAR_8AA2C,
    ctrl_ext::CMD_INTERNAL_BIF_GET_95C,
    ctrl_ext::CMD_INTERNAL_GSP_GET_LOG_0ADA,
    ctrl_ext::CMD_INTERNAL_NOOP_0AE4,
    ctrl_ext::CMD_INTERNAL_NOOP_0AE9,
    ctrl_ext::CMD_INTERNAL_DISP_0AF0,
    ctrl_ext::CMD_INTERNAL_UNSUP_0AFA,
    ctrl_ext::CMD_FIFO_UNSUP_1103,
    ctrl_ext::CMD_GR_NOOP_123A,
    ctrl_ext::CMD_FB_GET_COMPRESSION_CAPS_1352,
    ctrl_ext::CMD_FB_UNSUP_1361,
    ctrl_ext::CMD_MC_GET_PRIV_INFO_170F,
    ctrl_ext::CMD_BUS_GET_PEX_UTIL_LIST_1821,
    ctrl_ext::CMD_VOLT_GET_RAIL_INFO_2605,
    ctrl_ext::CMD_VOLT_GET_DEVICE_INFO_2620,
    ctrl_ext::CMD_LPWR_GET_STATE_2806,
    ctrl_ext::CMD_NVLINK_UNSUP_3047,
    ctrl_ext::CMD_NVLINK_UNSUP_3053,
    ctrl_ext::CMD_NVLINK_UNSUP_3054,
    ctrl_ext::CMD_NVLINK_UNSUP_3055,
    ctrl_ext::CMD_NVLINK_UNSUP_3056,
    ctrl_ext::CMD_NVLINK_UNSUP_305C,
    ctrl_ext::CMD_NVLINK_UNSUP_305E,
    ctrl_ext::CMD_NVLINK_UNSUP_305F,
    ctrl_ext::CMD_NVLINK_UNSUP_3061,
    ctrl_ext::CMD_NVLINK_UNSUP_3062,
    ctrl_ext::CMD_NVLINK_UNSUP_3064,
    ctrl_ext::CMD_NVLINK_UNSUP_3065,
    ctrl_ext::CMD_NVLINK_UNSUP_3066,
    ctrl_ext::CMD_NVLINK_UNSUP_3068,
    ctrl_ext::CMD_NVLINK_UNSUP_3069,
    ctrl_ext::CMD_NVLINK_UNSUP_306A,
    ctrl_ext::CMD_NVLINK_UNSUP_306B,
    ctrl_ext::CMD_NVLINK_UNSUP_306C,
    ctrl_ext::CMD_NVLINK_UNSUP_306D,
    ctrl_ext::CMD_NVLINK_UNSUP_306E,
    ctrl_ext::CMD_NVLINK_UNSUP_306F,
    ctrl_ext::CMD_NVLINK_UNSUP_3070,
    ctrl_ext::CMD_NVLINK_UNSUP_3071,
    ctrl_ext::CMD_NVLINK_UNSUP_3072,
    ctrl_ext::CMD_NVLINK_UNSUP_3073,
    ctrl_ext::CMD_NVLINK_UNSUP_3075,
    ctrl_ext::CMD_NVLINK_UNSUP_3076,
    ctrl_ext::CMD_NVLINK_UNSUP_3077,
    ctrl_ext::CMD_NVLINK_UNSUP_3078,
    ctrl_ext::CMD_NVLINK_UNSUP_3079,
    ctrl_ext::CMD_NVLINK_UNSUP_307A,
    ctrl_ext::CMD_NVLINK_UNSUP_307B,
    ctrl_ext::CMD_NVLINK_UNSUP_307C,
    ctrl_ext::CMD_NVLINK_UNSUP_307D,
    ctrl_ext::CMD_NVLINK_UNSUP_307E,
    ctrl_ext::CMD_NVLINK_UNSUP_307F,
    ctrl_ext::CMD_NVLINK_UNSUP_3080,
    ctrl_ext::CMD_NVLINK_UNSUP_3085,
    ctrl_ext::CMD_NVLINK_UNSUP_3090,
    ctrl_ext::CMD_NVLINK_UNSUP_3093,
    ctrl_ext::CMD_NVLINK_UNSUP_3094,
    ctrl_ext::CMD_NVLINK_UNSUP_3096,
    ctrl_ext::CMD_ECC_UNSUP_3403,
    ctrl_ext::CMD_GSP_UNSUP_3602,
    ctrl_ext::CMD_GSP_UNSUP_3603,
    ctrl_ext::CMD_GSP_UNSUP_3604,
    ctrl_ext::CMD_VGPU_UNSUP_4001,
    ctrl_ext::CMD_VGPU_SET_FLAG_400B,
    ctrl_ext::CMD_THERM_GET_ZERO_8524,
    ctrl_ext::CMD_BIOS_GET_TABLE_880A,
    ctrl_ext::CMD_BIOS_GET_BOARD_880F,
    ctrl_ext::CMD_PERF_GET_MON_A029,
    ctrl_ext::CMD_PERF_GET_CAPS_A02E,
    ctrl_ext::CMD_PERF_GET_INFO_A034,
    ctrl_ext::CMD_PERF_GET_INFO_A06D,
    ctrl_ext::CMD_PERF_GET_LIMITS_A088,
    ctrl_ext::CMD_PERF_GENERIC_A0B2,
    ctrl_ext::CMD_PERF_SET_LIMIT_E0D0,
    ctrl_ext::CMD_PMGR_QUERY_A635,
    ctrl_ext::CMD_LPWR_GET_FEATURE_A709,
    ctrl_ext::CMD_LPWR_GET_COUNTERS_A70C,
    ctrl_ext::CMD_MISC_UNSUP_C602,
    ctrl_ext::CMD_MISC_UNSUP_C603,
    ctrl_ext::CMD_MISC_UNSUP_C722,
    ctrl_ext::CMD_MISC_UNSUP_E636,
    ctrl_ext::CMD_MISC_GET_STATS_E805,
    ctrl_ext2::CMD_DEV_CIPHER_1207,
    ctrl_ext2::CMD_DEV_CIPHER_1208,
    ctrl_ext2::CMD_GPU_0160,
    ctrl_ext2::CMD_GPU_0165,
    ctrl_ext2::CMD_GPU_0169,
    ctrl_ext2::CMD_GPU_0173,
    ctrl_ext2::CMD_GPU_01AA,
    ctrl_ext2::CMD_GPU_01AB,
    ctrl_ext2::CMD_GPU_01AC,
    ctrl_ext2::CMD_GPU_01AD,
    ctrl_ext2::CMD_EVENT_0302,
    ctrl_ext2::CMD_BIOS_0807,
    ctrl_ext2::CMD_BIOS_080B,
    ctrl_ext2::CMD_CIPHER_0907,
    ctrl_ext2::CMD_CIPHER_0908,
    ctrl_ext2::CMD_INTERNAL_0A4C,
    ctrl_ext2::CMD_INTERNAL_0A7E,
    ctrl_ext2::CMD_INTERNAL_0AAE,
    ctrl_ext2::CMD_INTERNAL_0AB4,
    ctrl_ext2::CMD_INTERNAL_0ABD,
    ctrl_ext2::CMD_INTERNAL_0AC7,
    ctrl_ext2::CMD_INTERNAL_0AC8,
    ctrl_ext2::CMD_INTERNAL_0AD4,
    ctrl_ext2::CMD_INTERNAL_0AD5,
    ctrl_ext2::CMD_INTERNAL_0AD6,
    ctrl_ext2::CMD_INTERNAL_0ADE,
    ctrl_ext2::CMD_INTERNAL_0AE7,
    ctrl_ext2::CMD_INTERNAL_B_0B01,
    ctrl_ext2::CMD_INTERNAL_B_0B08,
    ctrl_ext2::CMD_FB_1353,
    ctrl_ext2::CMD_FLA_270E,
    ctrl_ext2::CMD_LPWR_2802,
    ctrl_ext2::CMD_CE_2A06,
    ctrl_ext2::CMD_CE_2A11,
    ctrl_ext2::CMD_NVLINK_3038,
    ctrl_ext2::CMD_NVLINK_3040,
    ctrl_ext2::CMD_NVLINK_3074,
    ctrl_ext2::CMD_NVLINK_3089,
    ctrl_ext2::CMD_NVLINK_308A,
    ctrl_ext2::CMD_NVLINK_308C,
    ctrl_ext2::CMD_NVLINK_308D,
    ctrl_ext2::CMD_NVLINK_308E,
    ctrl_ext2::CMD_NVLINK_308F,
    ctrl_ext2::CMD_NVLINK_3091,
    ctrl_ext2::CMD_NVLINK_3095,
    ctrl_ext2::CMD_NVLINK_309A,
    ctrl_ext2::CMD_NVLINK_309B,
    ctrl_ext2::CMD_ECC_3400,
    ctrl_ext2::CMD_HSHUB_3D08,
    ctrl_ext2::CMD_GPU_81_8161,
    ctrl_ext2::CMD_THERM_852F,
    ctrl_ext2::CMD_THERM_8533,
    ctrl_ext2::CMD_THERM_853C,
    ctrl_ext2::CMD_THERM_8540,
    ctrl_ext2::CMD_THERM_8547,
    ctrl_ext2::CMD_THERM_8548,
    ctrl_ext2::CMD_THERM_8549,
    ctrl_ext2::CMD_CLK_901B,
    ctrl_ext2::CMD_CLK_901C,
    ctrl_ext2::CMD_CLK_9021,
    ctrl_ext2::CMD_CLK_9022,
    ctrl_ext2::CMD_CLK_902E,
    ctrl_ext2::CMD_CLK_9033,
    ctrl_ext2::CMD_CLK_9034,
    ctrl_ext2::CMD_CLK_9035,
    ctrl_ext2::CMD_CLK_9044,
    ctrl_ext2::CMD_CLK_9046,
    ctrl_ext2::CMD_CLK_9061,
    ctrl_ext2::CMD_CLK_9070,
    ctrl_ext2::CMD_CLK_9071,
    ctrl_ext2::CMD_CLK_9072,
    ctrl_ext2::CMD_CLK_9074,
    ctrl_ext2::CMD_CLK_9079,
    ctrl_ext2::CMD_CLK_907B,
    ctrl_ext2::CMD_CLK_907D,
    ctrl_ext2::CMD_CLK_907E,
    ctrl_ext2::CMD_CLK_907F,
    ctrl_ext2::CMD_CLK_9081,
    ctrl_ext2::CMD_CLK_9083,
    ctrl_ext2::CMD_CLK_9085,
    ctrl_ext2::CMD_CLK_9087,
    ctrl_ext2::CMD_PERF_A00D,
    ctrl_ext2::CMD_PERF_A022,
    ctrl_ext2::CMD_PERF_A024,
    ctrl_ext2::CMD_PERF_A028,
    ctrl_ext2::CMD_PERF_A033,
    ctrl_ext2::CMD_PERF_A039,
    ctrl_ext2::CMD_PERF_A03B,
    ctrl_ext2::CMD_PERF_A066,
    ctrl_ext2::CMD_PERF_A090,
    ctrl_ext2::CMD_PERF_A09F,
    ctrl_ext2::CMD_PERF_A0B1,
    ctrl_ext2::CMD_PERF_A0B5,
    ctrl_ext2::CMD_PERF_A0C0,
    ctrl_ext2::CMD_PERF_A0C2,
    ctrl_ext2::CMD_PERF_A0C6,
    ctrl_ext2::CMD_PERF_A0C8,
    ctrl_ext2::CMD_PERF_A0CC,
    ctrl_ext2::CMD_PERF_A0CE,
    ctrl_ext2::CMD_PERF_A0D0,
    ctrl_ext2::CMD_PERF_A0D3,
    ctrl_ext2::CMD_PERF_A0D4,
    ctrl_ext2::CMD_PERF_A0E0,
    ctrl_ext2::CMD_PERF_A0E2,
    ctrl_ext2::CMD_PERF_A0E5,
    ctrl_ext2::CMD_PERF_A0E7,
    ctrl_ext2::CMD_PMGR_A639,
    ctrl_ext2::CMD_PMGR_A63A,
    ctrl_ext2::CMD_PMGR_A63B,
    ctrl_ext2::CMD_PMGR_A640,
    ctrl_ext2::CMD_PMGR_A641,
    ctrl_ext2::CMD_LPWR_A7_A704,
    ctrl_ext2::CMD_LPWR_A7_A708,
    ctrl_ext2::CMD_LPWR_A7_A70F,
    ctrl_ext2::CMD_VOLT_B2_B201,
    ctrl_ext2::CMD_VOLT_B2_B205,
    ctrl_ext2::CMD_VOLT_B2_B207,
    ctrl_ext2::CMD_VOLT_B2_B209,
    ctrl_ext2::CMD_VOLT_B2_B211,
    ctrl_ext2::CMD_VOLT_B2_B212,
    ctrl_ext2::CMD_VOLT_B2_B213,
    ctrl_ext2::CMD_VOLT_B2_B214,
    ctrl_ext2::CMD_PMGR_B7_B700,
    ctrl_ext2::CMD_PMGR_B7_B701,
    ctrl_ext2::CMD_PMGR_B7_B702,
    ctrl_ext2::CMD_THERM_C5_C53D,
    ctrl_ext2::CMD_CLK_D0_D01C,
    ctrl_ext2::CMD_CLK_D0_D036,
    ctrl_ext2::CMD_CLK_D0_D067,
    ctrl_ext2::CMD_CLK_D0_D07C,
    ctrl_ext2::CMD_CLK_D0_D080,
    ctrl_ext2::CMD_CLK_D0_D084,
    ctrl_ext2::CMD_CLK_D0_D088,
    ctrl_ext2::CMD_PERF_E0_E025,
    ctrl_ext2::CMD_PERF_E0_E02C,
    ctrl_ext2::CMD_PERF_E0_E038,
    ctrl_ext2::CMD_PERF_E0_E06F,
    ctrl_ext2::CMD_PERF_E0_E073,
    ctrl_ext2::CMD_PERF_E0_E086,
    ctrl_ext2::CMD_PERF_E0_E0A6,
    ctrl_ext2::CMD_PERF_E0_E0B0,
    ctrl_ext2::CMD_PERF_E0_E0C3,
    ctrl_ext2::CMD_PERF_E0_E0C7,
    ctrl_ext2::CMD_PERF_E0_E0C9,
    ctrl_ext2::CMD_PERF_E0_E0CA,
    ctrl_ext2::CMD_PERF_E0_E0CB,
    ctrl_ext2::CMD_PERF_E0_E0CF,
    ctrl_ext2::CMD_PERF_E0_E0E3,
    ctrl_ext2::CMD_PMGR_E6_E63A,
    ctrl_ext2::CMD_VOLT_F2_F208,
    ctrl_ext3::CMD_DEV_BIF_0102,
    ctrl_ext3::CMD_DEV_GR_1102,
    ctrl_ext3::CMD_DEV_GR_1110,
    ctrl_ext3::CMD_DEV_CIPHER_1204,
    ctrl_ext3::CMD_DEV_FB_1301,
    ctrl_ext3::CMD_DEV_HOST_1401,
    ctrl_ext3::CMD_DEV_FIFO_1701,
    ctrl_ext3::CMD_DEV_DMA_1815,
    ctrl_ext3::CMD_DEV_OS_1E01,
    ctrl_ext3::CMD_GPU_0112,
    ctrl_ext3::CMD_GPU_0123,
    ctrl_ext3::CMD_GPU_0124,
    ctrl_ext3::CMD_GPU_013B,
    ctrl_ext3::CMD_GPU_013D,
    ctrl_ext3::CMD_GPU_0147,
    ctrl_ext3::CMD_GPU_0149,
    ctrl_ext3::CMD_GPU_014D,
    ctrl_ext3::CMD_GPU_015B,
    ctrl_ext3::CMD_GPU_0162,
    ctrl_ext3::CMD_GPU_0164,
    ctrl_ext3::CMD_GPU_016E,
    ctrl_ext3::CMD_GPU_017C,
    ctrl_ext3::CMD_GPU_0182,
    ctrl_ext3::CMD_GPU_0185,
    ctrl_ext3::CMD_GPU_0186,
    ctrl_ext3::CMD_GPU_0187,
    ctrl_ext3::CMD_GPU_018C,
    ctrl_ext3::CMD_GPU_018E,
    ctrl_ext3::CMD_GPU_0191,
    ctrl_ext3::CMD_GPU_0194,
    ctrl_ext3::CMD_GPU_0197,
    ctrl_ext3::CMD_GPU_019B,
    ctrl_ext3::CMD_GPU_01AF,
    ctrl_ext3::CMD_GPU_01B0,
    ctrl_ext3::CMD_I2C_0522,
    ctrl_ext3::CMD_GPIO_0610,
    ctrl_ext3::CMD_GPIO_0620,
    ctrl_ext3::CMD_CIPHER_0906,
    ctrl_ext3::CMD_INTERNAL_0A1B,
    ctrl_ext3::CMD_INTERNAL_0A1D,
    ctrl_ext3::CMD_INTERNAL_0A42,
    ctrl_ext3::CMD_INTERNAL_0A4E,
    ctrl_ext3::CMD_INTERNAL_0A64,
    ctrl_ext3::CMD_INTERNAL_0A76,
    ctrl_ext3::CMD_INTERNAL_0A77,
    ctrl_ext3::CMD_INTERNAL_0A79,
    ctrl_ext3::CMD_INTERNAL_0A7F,
    ctrl_ext3::CMD_INTERNAL_0A88,
    ctrl_ext3::CMD_INTERNAL_0A8A,
    ctrl_ext3::CMD_INTERNAL_0A8B,
    ctrl_ext3::CMD_INTERNAL_0A8C,
    ctrl_ext3::CMD_INTERNAL_0A8D,
    ctrl_ext3::CMD_INTERNAL_0A91,
    ctrl_ext3::CMD_INTERNAL_0AA3,
    ctrl_ext3::CMD_INTERNAL_0AA5,
    ctrl_ext3::CMD_INTERNAL_0AA8,
    ctrl_ext3::CMD_INTERNAL_0AAA,
    ctrl_ext3::CMD_INTERNAL_0AAF,
    ctrl_ext3::CMD_INTERNAL_0AB1,
    ctrl_ext3::CMD_INTERNAL_0AB3,
    ctrl_ext3::CMD_INTERNAL_0ACD,
    ctrl_ext3::CMD_INTERNAL_0ACE,
    ctrl_ext3::CMD_INTERNAL_0ACF,
    ctrl_ext3::CMD_INTERNAL_0AD9,
    ctrl_ext3::CMD_INTERNAL_0ADC,
    ctrl_ext3::CMD_INTERNAL_0AE1,
    ctrl_ext3::CMD_INTERNAL_0AE2,
    ctrl_ext3::CMD_INTERNAL_0AED,
    ctrl_ext3::CMD_INTERNAL_0AFE,
    ctrl_ext3::CMD_INTERNAL_0AFF,
    ctrl_ext3::CMD_GR_1118,
    ctrl_ext3::CMD_GR_1123,
    ctrl_ext3::CMD_GR_1124,
    ctrl_ext3::CMD_GR12_1206,
    ctrl_ext3::CMD_GR12_1213,
    ctrl_ext3::CMD_GR12_121E,
    ctrl_ext3::CMD_GR12_122D,
    ctrl_ext3::CMD_GR12_1230,
    ctrl_ext3::CMD_GR12_1239,
    ctrl_ext3::CMD_GR12_123C,
    ctrl_ext3::CMD_GR12_123D,
    ctrl_ext3::CMD_FB_1320,
    ctrl_ext3::CMD_FB_1336,
    ctrl_ext3::CMD_FB_133B,
    ctrl_ext3::CMD_FB_1357,
    ctrl_ext3::CMD_BUS_1825,
    ctrl_ext3::CMD_RC_2204,
    ctrl_ext3::CMD_NVD_2300,
    ctrl_ext3::CMD_NVD_2301,
    ctrl_ext3::CMD_NVD_2302,
    ctrl_ext3::CMD_NVD_2303,
    ctrl_ext3::CMD_NVD24_240B,
    ctrl_ext3::CMD_DMA_2503,
    ctrl_ext3::CMD_PMGR26_2609,
    ctrl_ext3::CMD_FLA_270C,
    ctrl_ext3::CMD_LPWR_2801,
    ctrl_ext3::CMD_CE_2A02,
    ctrl_ext3::CMD_CE_2A07,
    ctrl_ext3::CMD_CE_2A08,
    ctrl_ext3::CMD_CE_2A09,
    ctrl_ext3::CMD_CE_2A0B,
    ctrl_ext3::CMD_CE_2A0C,
    ctrl_ext3::CMD_CE_2A0E,
    ctrl_ext3::CMD_CE_2A0F,
    ctrl_ext3::CMD_CE_2A12,
    ctrl_ext3::CMD_NVLINK_3003,
    ctrl_ext3::CMD_NVLINK_3004,
    ctrl_ext3::CMD_NVLINK_3005,
    ctrl_ext3::CMD_NVLINK_3009,
    ctrl_ext3::CMD_NVLINK_3010,
    ctrl_ext3::CMD_NVLINK_3011,
    ctrl_ext3::CMD_NVLINK_3015,
    ctrl_ext3::CMD_NVLINK_3018,
    ctrl_ext3::CMD_NVLINK_3039,
    ctrl_ext3::CMD_NVLINK_303C,
    ctrl_ext3::CMD_NVLINK_303D,
    ctrl_ext3::CMD_NVLINK_303E,
    ctrl_ext3::CMD_NVLINK_303F,
    ctrl_ext3::CMD_NVLINK_3050,
    ctrl_ext3::CMD_NVLINK_3051,
    ctrl_ext3::CMD_NVLINK_3052,
    ctrl_ext3::CMD_NVLINK_3081,
    ctrl_ext3::CMD_NVLINK_3082,
    ctrl_ext3::CMD_FIFO_3101,
    ctrl_ext3::CMD_FIFO_3118,
    ctrl_ext3::CMD_FIFO_3120,
    ctrl_ext3::CMD_FIFO_3122,
    ctrl_ext3::CMD_FIFO_3123,
    ctrl_ext3::CMD_FIFO_3126,
    ctrl_ext3::CMD_FIFO_3127,
    ctrl_ext3::CMD_FIFO_3128,
    ctrl_ext3::CMD_FIFO_3129,
    ctrl_ext3::CMD_FIFO_3130,
    ctrl_ext3::CMD_ECC_3402,
    ctrl_ext3::CMD_ECC_3406,
    ctrl_ext3::CMD_NVJPG_3504,
    ctrl_ext3::CMD_BIF3B_3B01,
    ctrl_ext3::CMD_BIF3B_3B02,
    ctrl_ext3::CMD_HSHUB_3D01,
    ctrl_ext3::CMD_HSHUB_3D02,
    ctrl_ext4::CMD_VGPU_4003,
    ctrl_ext4::CMD_VGPU_400A,
    ctrl_ext4::CMD_HSHUB41_4101,
    ctrl_ext4::CMD_HSHUB41_4102,
    ctrl_ext4::CMD_SMC_4201,
    ctrl_ext4::CMD_THERM_8501,
    ctrl_ext4::CMD_THERM_8513,
    ctrl_ext4::CMD_THERM_852E,
    ctrl_ext4::CMD_THERM_8530,
    ctrl_ext4::CMD_THERM_8532,
    ctrl_ext4::CMD_THERM_8534,
    ctrl_ext4::CMD_THERM_8537,
    ctrl_ext4::CMD_THERM_8539,
    ctrl_ext4::CMD_THERM_853E,
    ctrl_ext4::CMD_THERM_8543,
    ctrl_ext4::CMD_THERM_8544,
    ctrl_ext4::CMD_THERM_8545,
    ctrl_ext4::CMD_CLK_9005,
    ctrl_ext4::CMD_CLK_9006,
    ctrl_ext4::CMD_CLK_9014,
    ctrl_ext4::CMD_CLK_9018,
    ctrl_ext4::CMD_CLK_901D,
    ctrl_ext4::CMD_CLK_901E,
    ctrl_ext4::CMD_CLK_901F,
    ctrl_ext4::CMD_CLK_9023,
    ctrl_ext4::CMD_CLK_9025,
    ctrl_ext4::CMD_CLK_9026,
    ctrl_ext4::CMD_CLK_9027,
    ctrl_ext4::CMD_CLK_9029,
    ctrl_ext4::CMD_CLK_9030,
    ctrl_ext4::CMD_CLK_9037,
    ctrl_ext4::CMD_CLK_9042,
    ctrl_ext4::CMD_CLK_9045,
    ctrl_ext4::CMD_CLK_9062,
    ctrl_ext4::CMD_CLK_9063,
    ctrl_ext4::CMD_CLK_90A0,
    ctrl_ext4::CMD_CLK_90A1,
    ctrl_ext4::CMD_CLK_90A2,
    ctrl_ext4::CMD_CLK_90B0,
    ctrl_ext4::CMD_CLK_90B1,
    ctrl_ext4::CMD_CLK_90B2,
    ctrl_ext4::CMD_PERF_A00C,
    ctrl_ext4::CMD_PERF_A010,
    ctrl_ext4::CMD_PERF_A021,
    ctrl_ext4::CMD_PERF_A023,
    ctrl_ext4::CMD_PERF_A027,
    ctrl_ext4::CMD_PERF_A02D,
    ctrl_ext4::CMD_PERF_A035,
    ctrl_ext4::CMD_PERF_A036,
    ctrl_ext4::CMD_PERF_A037,
    ctrl_ext4::CMD_PERF_A03C,
    ctrl_ext4::CMD_PERF_A03D,
    ctrl_ext4::CMD_PERF_A03E,
    ctrl_ext4::CMD_PERF_A03F,
    ctrl_ext4::CMD_PERF_A064,
    ctrl_ext4::CMD_PERF_A06B,
    ctrl_ext4::CMD_PERF_A070,
    ctrl_ext4::CMD_PERF_A071,
    ctrl_ext4::CMD_PERF_A072,
    ctrl_ext4::CMD_PERF_A075,
    ctrl_ext4::CMD_PERF_A077,
    ctrl_ext4::CMD_PERF_A079,
    ctrl_ext4::CMD_PERF_A07F,
    ctrl_ext4::CMD_PERF_A082,
    ctrl_ext4::CMD_PERF_A08B,
    ctrl_ext4::CMD_PERF_A095,
    ctrl_ext4::CMD_PERF_A0A9,
    ctrl_ext4::CMD_PERF_A0B3,
    ctrl_ext4::CMD_PERF_A0B6,
    ctrl_ext4::CMD_PERF_A0BE,
    ctrl_ext4::CMD_PERF_A0BF,
    ctrl_ext4::CMD_PERF_A0C1,
    ctrl_ext4::CMD_PERF_A0C4,
    ctrl_ext4::CMD_PERF_A0D1,
    ctrl_ext4::CMD_PERF_A0D5,
    ctrl_ext4::CMD_PERF_A0D7,
    ctrl_ext4::CMD_PERF_A0E9,
    ctrl_ext4::CMD_PERF_A0F1,
    ctrl_ext4::CMD_PERF_A0F2,
    ctrl_ext4::CMD_PERF_A0F3,
    ctrl_ext4::CMD_PMGR_A3_A30C,
    ctrl_ext4::CMD_PMGR_A601,
    ctrl_ext4::CMD_PMGR_A602,
    ctrl_ext4::CMD_PMGR_A60B,
    ctrl_ext4::CMD_PMGR_A610,
    ctrl_ext4::CMD_PMGR_A611,
    ctrl_ext4::CMD_PMGR_A616,
    ctrl_ext4::CMD_PMGR_A619,
    ctrl_ext4::CMD_PMGR_A61C,
    ctrl_ext4::CMD_PMGR_A620,
    ctrl_ext4::CMD_PMGR_A621,
    ctrl_ext4::CMD_PMGR_A624,
    ctrl_ext4::CMD_PMGR_A629,
    ctrl_ext4::CMD_PMGR_A62B,
    ctrl_ext4::CMD_PMGR_A630,
    ctrl_ext4::CMD_PMGR_A631,
    ctrl_ext4::CMD_PMGR_A632,
    ctrl_ext4::CMD_PMGR_A637,
    ctrl_ext4::CMD_PMGR_A638,
    ctrl_ext4::CMD_PMGR_A63C,
    ctrl_ext4::CMD_PMGR_A63D,
    ctrl_ext4::CMD_PMGR_A63E,
    ctrl_ext4::CMD_LPWR_A7_A702,
    ctrl_ext4::CMD_LPWR_A7_A703,
    ctrl_ext4::CMD_LPWR_A7_A707,
    ctrl_ext4::CMD_LPWR_A7_A70A,
    ctrl_ext4::CMD_LPWR_A8_A801,
    ctrl_ext4::CMD_VOLT_B2_B202,
    ctrl_ext4::CMD_VOLT_B2_B210,
    ctrl_ext4::CMD_VOLT_B2_B216,
    ctrl_ext4::CMD_VOLT_B2_B217,
    ctrl_ext4::CMD_VOLT_B2_B218,
    ctrl_ext4::CMD_ECC_B4_B401,
    ctrl_ext4::CMD_ECC_B4_B407,
    ctrl_ext4::CMD_THERM_C5_C52D,
    ctrl_ext4::CMD_THERM_C5_C531,
    ctrl_ext4::CMD_THERM_C5_C535,
    ctrl_ext4::CMD_THERM_C5_C541,
    ctrl_ext4::CMD_CLK_D0_D020,
    ctrl_ext4::CMD_CLK_D0_D024,
    ctrl_ext4::CMD_CLK_D0_D028,
    ctrl_ext4::CMD_CLK_D0_D031,
    ctrl_ext4::CMD_CLK_D0_D041,
    ctrl_ext4::CMD_CLK_D0_D047,
    ctrl_ext4::CMD_CLK_D0_D073,
    ctrl_ext4::CMD_CLK_D0_D0A3,
    ctrl_ext4::CMD_CLK_D0_D0B3,
    ctrl_ext4::CMD_PERF_E0_E06C,
    ctrl_ext4::CMD_PERF_E0_E0AA,
    ctrl_ext4::CMD_PERF_E0_E0AB,
    ctrl_ext4::CMD_PERF_E0_E0AE,
    ctrl_ext4::CMD_PERF_E0_E0AF,
    ctrl_ext4::CMD_PERF_E0_E0B4,
    ctrl_ext4::CMD_PERF_E0_E0B7,
    ctrl_ext4::CMD_PERF_E0_E0D6,
    ctrl_ext4::CMD_PERF_E0_E0E4,
    ctrl_ext4::CMD_PERF_E0_E0E5,
    ctrl_ext4::CMD_PERF_E0_E0F4,
    ctrl_ext4::CMD_PMGR_E6_E61B,
    ctrl_ext4::CMD_PMGR_E6_E61E,
    ctrl_ext4::CMD_PMGR_E6_E62A,
    ctrl_ext4::CMD_PMGR_E6_E63B,
    ctrl_ext4::CMD_LPWR_E8_E802,
    ctrl_ext4::CMD_VOLT_F2_F212,
    ctrl_ext4::CMD_VOLT_F2_F214,
    ctrl_ext4::CMD_VOLT_F2_F219,
    ctrl_ext5::CMD_DEV_GPU_028D,
    ctrl_ext5::CMD_DEV_GPU_0294,
    ctrl_ext5::CMD_DEV_GPU_0297,
    ctrl_ext5::CMD_DEV_FIFO_1107,
    ctrl_ext5::CMD_DEV_FIFO_1108,
    ctrl_ext5::CMD_DEV_GR_CAPS_V2,
    ctrl_ext5::CMD_DEV_FB_1303,
    ctrl_ext5::CMD_DEV_FIFO17_1707,
    ctrl_ext5::CMD_DEV_FIFO17_170E,
    ctrl_ext5::CMD_DEV_FIFO17_1713,
    ctrl_ext5::CMD_DEV_FIFO17_1714,
    ctrl_ext5::CMD_DEV_DMA_1805,
    ctrl_ext5::CMD_DEV_DMA_1813,
    ctrl_ext5::CMD_DEV_DMA_1814,
    ctrl_ext5::CMD_DEV_GR1B_1B02,
    ctrl_ext5::CMD_DEV_BSP_1C02,
    ctrl_ext5::CMD_DEV_MSENC_1F02,
    ctrl_ext5::CMD_DEV_INTERNAL_2002,
    ctrl_ext5::CMD_DEV_INTERNAL_2003,
    ctrl_ext5::CMD_DEV_INTERNAL_2004,
    ctrl_ext5::CMD_DEV_INTERNAL_2005,
    ctrl_ext5::CMD_DEV_INTERNAL_2007,
    ctrl_ext5::CMD_DEV_INTERNAL_2008,
    ctrl_ext5::CMD_DEV_INTERNAL_2009,
    ctrl_ext5::CMD_DEV_INTERNAL_2045,
    ctrl_ext5::CMD_DEV_INTERNAL_2046,
    ctrl_ext5::CMD_DEV_PERF99_9904,
    ctrl_ext5::CMD_DEV_PERF99_9905,
    ctrl_ext5::CMD_DEV_PERF99_9906,
    ctrl_ext5::CMD_DEV_PERF99_9908,
    ctrl_ext5::CMD_DEV_PERF99_9910,
    ctrl_ext5::CMD_GPU_012D,
    ctrl_ext5::CMD_GPU_0134,
    ctrl_ext5::CMD_GPU_0136,
    ctrl_ext5::CMD_GPU_0140,
    ctrl_ext5::CMD_GPU_0153,
    ctrl_ext5::CMD_GPU_0154,
    ctrl_ext5::CMD_GPU_015F,
    ctrl_ext5::CMD_GPU_0168,
    ctrl_ext5::CMD_GPU_016B,
    ctrl_ext5::CMD_GPU_016C,
    ctrl_ext5::CMD_GPU_016F,
    ctrl_ext5::CMD_GPU_0179,
    ctrl_ext5::CMD_GPU_017A,
    ctrl_ext5::CMD_GPU_0181,
    ctrl_ext5::CMD_GPU_0188,
    ctrl_ext5::CMD_GPU_018B,
    ctrl_ext5::CMD_GPU_019F,
    ctrl_ext5::CMD_GPU_01A0,
    ctrl_ext5::CMD_GPU_01A2,
    ctrl_ext5::CMD_GPU_01E5,
    ctrl_ext5::CMD_GPU_01F5,
    ctrl_ext5::CMD_I2C_0601,
    ctrl_ext5::CMD_I2C_0602,
    ctrl_ext5::CMD_I2C_0603,
    ctrl_ext5::CMD_I2C_0604,
    ctrl_ext5::CMD_MC_0808,
    ctrl_ext5::CMD_MC_0809,
    ctrl_ext5::CMD_MC_0810,
    ctrl_ext5::CMD_INTERNAL_0A02,
    ctrl_ext5::CMD_INTERNAL_0A03,
    ctrl_ext5::CMD_INTERNAL_0A04,
    ctrl_ext5::CMD_INTERNAL_0A05,
    ctrl_ext5::CMD_INTERNAL_0A06,
    ctrl_ext5::CMD_INTERNAL_0A07,
    ctrl_ext5::CMD_INTERNAL_0A08,
    ctrl_ext5::CMD_INTERNAL_0A09,
    ctrl_ext5::CMD_INTERNAL_0A0A,
    ctrl_ext5::CMD_INTERNAL_0A0C,
    ctrl_ext5::CMD_INTERNAL_0A0E,
    ctrl_ext5::CMD_INTERNAL_0A0F,
    ctrl_ext5::CMD_INTERNAL_0A10,
    ctrl_ext5::CMD_INTERNAL_0A11,
    ctrl_ext5::CMD_INTERNAL_0A12,
    ctrl_ext5::CMD_INTERNAL_0A13,
    ctrl_ext5::CMD_INTERNAL_0A14,
    ctrl_ext5::CMD_INTERNAL_0A17,
    ctrl_ext5::CMD_INTERNAL_0A1C,
    ctrl_ext5::CMD_INTERNAL_0A1E,
    ctrl_ext5::CMD_INTERNAL_0A1F,
    ctrl_ext5::CMD_INTERNAL_0A20,
    ctrl_ext5::CMD_INTERNAL_0A21,
    ctrl_ext5::CMD_INTERNAL_0A22,
    ctrl_ext5::CMD_INTERNAL_0A23,
    ctrl_ext5::CMD_INTERNAL_0A24,
    ctrl_ext5::CMD_INTERNAL_0A25,
    ctrl_ext5::CMD_INTERNAL_0A26,
    ctrl_ext5::CMD_INTERNAL_0A27,
    ctrl_ext5::CMD_INTERNAL_0A2A,
    ctrl_ext5::CMD_INTERNAL_0A2B,
    ctrl_ext5::CMD_INTERNAL_0A2C,
    ctrl_ext5::CMD_INTERNAL_0A2D,
    ctrl_ext5::CMD_INTERNAL_0A2E,
    ctrl_ext5::CMD_INTERNAL_0A2F,
    ctrl_ext5::CMD_INTERNAL_0A30,
    ctrl_ext5::CMD_INTERNAL_0A31,
    ctrl_ext5::CMD_INTERNAL_0A32,
    ctrl_ext5::CMD_INTERNAL_0A33,
    ctrl_ext5::CMD_INTERNAL_0A34,
    ctrl_ext5::CMD_INTERNAL_0A35,
    ctrl_ext5::CMD_INTERNAL_0A36,
    ctrl_ext5::CMD_INTERNAL_0A37,
    ctrl_ext5::CMD_INTERNAL_0A38,
    ctrl_ext5::CMD_INTERNAL_0A39,
    ctrl_ext5::CMD_INTERNAL_0A3A,
    ctrl_ext5::CMD_INTERNAL_0A3B,
    ctrl_ext5::CMD_INTERNAL_0A3C,
    ctrl_ext5::CMD_INTERNAL_0A3D,
    ctrl_ext5::CMD_INTERNAL_0A3F,
    ctrl_ext5::CMD_INTERNAL_0A40,
    ctrl_ext5::CMD_INTERNAL_0A41,
    ctrl_ext5::CMD_INTERNAL_0A43,
    ctrl_ext5::CMD_INTERNAL_0A44,
    ctrl_ext5::CMD_INTERNAL_0A46,
    ctrl_ext5::CMD_INTERNAL_0A47,
    ctrl_ext5::CMD_INTERNAL_0A48,
    ctrl_ext5::CMD_INTERNAL_0A49,
    ctrl_ext5::CMD_INTERNAL_0A4A,
    ctrl_ext5::CMD_INTERNAL_0A4D,
    ctrl_ext5::CMD_INTERNAL_0A4F,
    ctrl_ext5::CMD_INTERNAL_0A50,
    ctrl_ext5::CMD_INTERNAL_0A51,
    ctrl_ext5::CMD_INTERNAL_0A52,
    ctrl_ext5::CMD_INTERNAL_0A53,
    ctrl_ext5::CMD_INTERNAL_0A54,
    ctrl_ext5::CMD_INTERNAL_0A56,
    ctrl_ext5::CMD_INTERNAL_0A58,
    ctrl_ext5::CMD_INTERNAL_0A59,
    ctrl_ext5::CMD_INTERNAL_0A5A,
    ctrl_ext5::CMD_INTERNAL_0A5B,
    ctrl_ext5::CMD_INTERNAL_0A5D,
    ctrl_ext5::CMD_INTERNAL_0A5E,
    ctrl_ext5::CMD_INTERNAL_0A5F,
    ctrl_ext5::CMD_INTERNAL_0A60,
    ctrl_ext5::CMD_INTERNAL_0A61,
    ctrl_ext5::CMD_INTERNAL_0A62,
    ctrl_ext5::CMD_INTERNAL_0A63,
    ctrl_ext5::CMD_INTERNAL_0A65,
    ctrl_ext5::CMD_INTERNAL_0A66,
    ctrl_ext5::CMD_INTERNAL_0A67,
    ctrl_ext5::CMD_INTERNAL_0A68,
    ctrl_ext5::CMD_INTERNAL_0A6A,
    ctrl_ext5::CMD_INTERNAL_0A6B,
    ctrl_ext5::CMD_INTERNAL_0A6C,
    ctrl_ext5::CMD_INTERNAL_0A6D,
    ctrl_ext5::CMD_INTERNAL_0A6E,
    ctrl_ext5::CMD_INTERNAL_0A6F,
    ctrl_ext5::CMD_INTERNAL_0A70,
    ctrl_ext5::CMD_INTERNAL_0A71,
    ctrl_ext5::CMD_INTERNAL_0A72,
    ctrl_ext5::CMD_INTERNAL_0A73,
    ctrl_ext5::CMD_INTERNAL_0A74,
    ctrl_ext5::CMD_INTERNAL_0A75,
    ctrl_ext5::CMD_INTERNAL_0A78,
    ctrl_ext5::CMD_INTERNAL_0A7A,
    ctrl_ext5::CMD_INTERNAL_0A7B,
    ctrl_ext5::CMD_INTERNAL_0A81,
    ctrl_ext5::CMD_INTERNAL_0A82,
    ctrl_ext5::CMD_INTERNAL_0A83,
    ctrl_ext5::CMD_INTERNAL_0A84,
    ctrl_ext5::CMD_INTERNAL_0A85,
    ctrl_ext5::CMD_INTERNAL_0A86,
    ctrl_ext5::CMD_INTERNAL_0A87,
    ctrl_ext5::CMD_INTERNAL_0A89,
    ctrl_ext5::CMD_INTERNAL_0A8F,
    ctrl_ext5::CMD_INTERNAL_0A90,
    ctrl_ext5::CMD_INTERNAL_0A92,
    ctrl_ext5::CMD_INTERNAL_0A93,
    ctrl_ext5::CMD_INTERNAL_0A94,
    ctrl_ext5::CMD_INTERNAL_0A95,
    ctrl_ext5::CMD_INTERNAL_0A97,
    ctrl_ext5::CMD_INTERNAL_0A98,
    ctrl_ext5::CMD_INTERNAL_0A99,
    ctrl_ext5::CMD_INTERNAL_0A9A,
    ctrl_ext5::CMD_INTERNAL_0A9B,
    ctrl_ext5::CMD_INTERNAL_0A9C,
    ctrl_ext5::CMD_INTERNAL_0A9D,
    ctrl_ext5::CMD_INTERNAL_0A9E,
    ctrl_ext5::CMD_INTERNAL_0A9F,
    ctrl_ext5::CMD_INTERNAL_0AA0,
    ctrl_ext5::CMD_INTERNAL_0AA2,
    ctrl_ext5::CMD_INTERNAL_0AA6,
    ctrl_ext5::CMD_INTERNAL_0AA7,
    ctrl_ext5::CMD_INTERNAL_0AA9,
    ctrl_ext5::CMD_INTERNAL_0AAB,
    ctrl_ext5::CMD_INTERNAL_0AAC,
    ctrl_ext5::CMD_INTERNAL_0AAD,
    ctrl_ext5::CMD_INTERNAL_0AB2,
    ctrl_ext5::CMD_INTERNAL_0AB5,
    ctrl_ext5::CMD_INTERNAL_0AB6,
    ctrl_ext5::CMD_INTERNAL_0AB7,
    ctrl_ext5::CMD_INTERNAL_0AB8,
    ctrl_ext5::CMD_INTERNAL_0AB9,
    ctrl_ext5::CMD_INTERNAL_0ABA,
    ctrl_ext5::CMD_INTERNAL_0ABB,
    ctrl_ext5::CMD_INTERNAL_0ABE,
    ctrl_ext5::CMD_INTERNAL_0ABF,
    ctrl_ext5::CMD_INTERNAL_0AC0,
    ctrl_ext5::CMD_INTERNAL_0AC1,
    ctrl_ext5::CMD_INTERNAL_0AC2,
    ctrl_ext5::CMD_INTERNAL_0AC3,
    ctrl_ext5::CMD_INTERNAL_0AC4,
    ctrl_ext5::CMD_INTERNAL_0AC5,
    ctrl_ext5::CMD_INTERNAL_0AC6,
    ctrl_ext5::CMD_INTERNAL_0AC9,
    ctrl_ext5::CMD_INTERNAL_0ACA,
    ctrl_ext5::CMD_INTERNAL_0ACB,
    ctrl_ext5::CMD_INTERNAL_0ACC,
    ctrl_ext5::CMD_INTERNAL_0AD0,
    ctrl_ext5::CMD_INTERNAL_0AD1,
    ctrl_ext5::CMD_INTERNAL_0AD2,
    ctrl_ext5::CMD_INTERNAL_0AD3,
    ctrl_ext5::CMD_INTERNAL_0AD8,
    ctrl_ext5::CMD_INTERNAL_0ADB,
    ctrl_ext5::CMD_INTERNAL_0ADD,
    ctrl_ext5::CMD_INTERNAL_0ADF,
    ctrl_ext5::CMD_INTERNAL_0AE5,
    ctrl_ext5::CMD_INTERNAL_0AE6,
    ctrl_ext5::CMD_INTERNAL_0AE8,
    ctrl_ext5::CMD_INTERNAL_0AEA,
    ctrl_ext5::CMD_INTERNAL_0AEB,
    ctrl_ext5::CMD_INTERNAL_0AEC,
    ctrl_ext5::CMD_INTERNAL_0AEE,
    ctrl_ext5::CMD_INTERNAL_0AEF,
    ctrl_ext5::CMD_INTERNAL_0AF1,
    ctrl_ext5::CMD_INTERNAL_0AF2,
    ctrl_ext5::CMD_INTERNAL_0AF3,
    ctrl_ext5::CMD_INTERNAL_0AFB,
    ctrl_ext5::CMD_INTERNAL_0AFC,
    ctrl_ext5::CMD_INTERNAL_0AFD,
    ctrl_ext5::CMD_INTERNAL_0B_0B02,
    ctrl_ext5::CMD_INTERNAL_0B_0B03,
    ctrl_ext5::CMD_INTERNAL_0B_0B04,
    ctrl_ext5::CMD_INTERNAL_0B_0B05,
    ctrl_ext6::CMD_FIFO_1104,
    ctrl_ext6::CMD_FIFO_1109,
    ctrl_ext6::CMD_FIFO_110E,
    ctrl_ext6::CMD_FIFO_1110,
    ctrl_ext6::CMD_FIFO_1112,
    ctrl_ext6::CMD_FIFO_1116,
    ctrl_ext6::CMD_FIFO_111A,
    ctrl_ext6::CMD_FIFO_111B,
    ctrl_ext6::CMD_FIFO_1121,
    ctrl_ext6::CMD_FIFO_1122,
    ctrl_ext6::CMD_GR_1205,
    ctrl_ext6::CMD_GR_1207,
    ctrl_ext6::CMD_GR_1208,
    ctrl_ext6::CMD_GR_1209,
    ctrl_ext6::CMD_GR_120A,
    ctrl_ext6::CMD_GR_120E,
    ctrl_ext6::CMD_GR_120F,
    ctrl_ext6::CMD_GR_1211,
    ctrl_ext6::CMD_GR_1212,
    ctrl_ext6::CMD_GR_1215,
    ctrl_ext6::CMD_GR_121C,
    ctrl_ext6::CMD_GR_121D,
    ctrl_ext6::CMD_GR_121F,
    ctrl_ext6::CMD_GR_1220,
    ctrl_ext6::CMD_GR_1221,
    ctrl_ext6::CMD_GR_1222,
    ctrl_ext6::CMD_GR_1228,
    ctrl_ext6::CMD_GR_122C,
    ctrl_ext6::CMD_GR_1231,
    ctrl_ext6::CMD_GR_1232,
    ctrl_ext6::CMD_GR_1233,
    ctrl_ext6::CMD_GR_1235,
    ctrl_ext6::CMD_GR_1236,
    ctrl_ext6::CMD_GR_123B,
    ctrl_ext6::CMD_FB_1328,
    ctrl_ext6::CMD_FB_1338,
    ctrl_ext6::CMD_FB_133C,
    ctrl_ext6::CMD_FB_1344,
    ctrl_ext6::CMD_FB_1346,
    ctrl_ext6::CMD_FB_1347,
    ctrl_ext6::CMD_FB_1348,
    ctrl_ext6::CMD_FB_1351,
    ctrl_ext6::CMD_FB_1356,
    ctrl_ext6::CMD_FB_1358,
    ctrl_ext6::CMD_FB_1362,
    ctrl_ext6::CMD_MC17_170D,
    ctrl_ext6::CMD_BUS_1804,
    ctrl_ext6::CMD_BUS_1805,
    ctrl_ext6::CMD_BUS_1812,
    ctrl_ext6::CMD_BUS_1815,
    ctrl_ext6::CMD_BUS_1816,
    ctrl_ext6::CMD_BUS_1818,
    ctrl_ext6::CMD_BUS_1820,
    ctrl_ext6::CMD_BUS_1824,
    ctrl_ext6::CMD_BUS_1826,
    ctrl_ext6::CMD_BUS_1827,
    ctrl_ext6::CMD_BUS_1828,
    ctrl_ext6::CMD_BUS_182E,
    ctrl_ext6::CMD_BUS_182F,
    ctrl_ext6::CMD_BUS_1830,
    ctrl_ext6::CMD_BUS_1831,
    ctrl_ext6::CMD_BUS_1832,
    ctrl_ext6::CMD_PERF20_200B,
    ctrl_ext6::CMD_PERF20_205A,
    ctrl_ext6::CMD_PERF20_205B,
    ctrl_ext6::CMD_PERF20_205D,
    ctrl_ext6::CMD_PERF20_206F,
    ctrl_ext6::CMD_PERF20_2092,
    ctrl_ext6::CMD_PERF20_2093,
    ctrl_ext6::CMD_PERF20_2096,
    ctrl_ext6::CMD_RC_220D,
    ctrl_ext6::CMD_RC_220E,
    ctrl_ext6::CMD_NVD_2409,
    ctrl_ext6::CMD_PMGR26_2608,
    ctrl_ext6::CMD_PMGR26_2621,
    ctrl_ext6::CMD_CE_2A01,
    ctrl_ext6::CMD_CE_2A03,
    ctrl_ext6::CMD_NVLINK_3014,
    ctrl_ext6::CMD_NVLINK_3028,
    ctrl_ext6::CMD_NVLINK_3029,
    ctrl_ext6::CMD_NVLINK_303B,
    ctrl_ext6::CMD_NVLINK_3042,
    ctrl_ext6::CMD_NVLINK_3043,
    ctrl_ext6::CMD_NVLINK_3044,
    ctrl_ext6::CMD_NVLINK_3046,
    ctrl_ext6::CMD_NVLINK_3088,
    ctrl_ext6::CMD_NVLINK_308B,
    ctrl_ext6::CMD_LPWR31_3124,
    ctrl_ext6::CMD_LPWR31_3125,
    ctrl_ext6::CMD_ECC34_3405,
    ctrl_ext6::CMD_FLA_3501,
    ctrl_ext6::CMD_FLA_3503,
    ctrl_ext6::CMD_BIF3B_3B03,
    ctrl_ext6::CMD_HSHUB3D_3D03,
    ctrl_ext6::CMD_VGPU_4004,
    ctrl_ext6::CMD_VGPU_4005,
    ctrl_ext6::CMD_VGPU_4006,
    ctrl_ext6::CMD_VGPU_4007,
    ctrl_ext6::CMD_VGPU_4009,
    ctrl_ext6::CMD_VGPU_400C,
    ctrl_ext6::CMD_VGPU_400D,
    ctrl_ext6::CMD_VGPU_400E,
    ctrl_ext6::CMD_VGPU_400F,
    ctrl_ext6::CMD_HSHUB82_8203,
    ctrl_ext6::CMD_PERF_A042,
    ctrl_ext6::CMD_PERF_A043,
    ctrl_ext6::CMD_PERF_A0AB,
    ctrl_ext6::CMD_PERF_A0BC,
    ctrl_ext6::CMD_PERF_A0C5,
    ctrl_ext6::CMD_PERF_A0CD,
    ctrl_ext6::CMD_PERF_A0E6,
    ctrl_ext6::CMD_PERF_A0E8,
    ctrl_ext6::CMD_PERF_A0F5,
    ctrl_ext6::CMD_PMGR_A622,
    ctrl_ext6::CMD_PMGR_A643,
    ctrl_ext6::CMD_PMGR_A644,
    ctrl_ext6::CMD_PMGR_A645,
    ctrl_ext6::CMD_CTRL_2080A7_A7D7,
    ctrl_ext6::CMD_ECC_B4_B406,
    ctrl_ext6::CMD_CTRL_2080B7_B703,
    ctrl_ext6::CMD_CTRL_2080C6_C601,
    ctrl_ext6::CMD_CTRL_2080C7_C701,
    ctrl_ext6::CMD_PERF_E0_E019,
    ctrl_ext6::CMD_PERF_E0_E08A,
    ctrl_ext6::CMD_PERF_E0_E0E1,
    ctrl_ext6::CMD_PMGR_E6_E623,
    ctrl_ext6::CMD_PMGR_E6_E633,
    ctrl_ext6::CMD_PMGR_E6_E634,
    ctrl_ext6::CMD_PMGR_E6_E635,
    ctrl_ext6::CMD_PMGR_E6_E639,
    ctrl_ext7::CMD_ROOT_0102,
    ctrl_ext7::CMD_ROOT_0104,
    ctrl_ext7::CMD_ROOT_0106,
    ctrl_ext7::CMD_ROOT_0107,
    ctrl_ext7::CMD_ROOT_0108,
    ctrl_ext7::CMD_ROOT_0109,
    ctrl_ext7::CMD_ROOT_0110,
    ctrl_ext7::CMD_ROOT_0111,
    ctrl_ext7::CMD_ROOT_011A,
    ctrl_ext7::CMD_ROOT_011B,
    ctrl_ext7::CMD_ROOT_011F,
    ctrl_ext7::CMD_ROOT_0121,
    ctrl_ext7::CMD_ROOT_0122,
    ctrl_ext7::CMD_ROOT_0123,
    ctrl_ext7::CMD_ROOT_0124,
    ctrl_ext7::CMD_ROOT_012A,
    ctrl_ext7::CMD_ROOT_012B,
    ctrl_ext7::CMD_ROOT_012C,
    ctrl_ext7::CMD_ROOT_012D,
    ctrl_ext7::CMD_ROOT_012E,
    ctrl_ext7::CMD_ROOT_012F,
    ctrl_ext7::CMD_ROOT_0130,
    ctrl_ext7::CMD_ROOT_0132,
    ctrl_ext7::CMD_ROOT_0133,
    ctrl_ext7::CMD_ROOT_0134,
    ctrl_ext7::CMD_ROOT_0135,
    ctrl_ext7::CMD_ROOT_0137,
    ctrl_ext7::CMD_ROOT_0138,
    ctrl_ext7::CMD_ROOT_0139,
    ctrl_ext7::CMD_ROOT_013B,
    ctrl_ext7::CMD_ROOT_013C,
    ctrl_ext7::CMD_ROOT_013D,
    ctrl_ext7::CMD_ROOT_013F,
    ctrl_ext7::CMD_ROOT_0140,
    ctrl_ext7::CMD_ROOT_0141,
    ctrl_ext7::CMD_ROOT_0142,
    ctrl_ext7::CMD_ROOT_0143,
    ctrl_ext7::CMD_ROOT_0144,
    ctrl_ext7::CMD_ROOT_0145,
    ctrl_ext7::CMD_ROOT_0146,
    ctrl_ext7::CMD_ROOT_0147,
    ctrl_ext7::CMD_ROOT_0203,
    ctrl_ext7::CMD_ROOT_0204,
    ctrl_ext7::CMD_ROOT_0206,
    ctrl_ext7::CMD_ROOT_0210,
    ctrl_ext7::CMD_ROOT_0211,
    ctrl_ext7::CMD_ROOT_0212,
    ctrl_ext7::CMD_ROOT_0213,
    ctrl_ext7::CMD_ROOT_0217,
    ctrl_ext7::CMD_ROOT_0218,
    ctrl_ext7::CMD_ROOT_0219,
    ctrl_ext7::CMD_ROOT_021A,
    ctrl_ext7::CMD_ROOT_021C,
    ctrl_ext7::CMD_ROOT_021D,
    ctrl_ext7::CMD_ROOT_0230,
    ctrl_ext7::CMD_ROOT_0240,
    ctrl_ext7::CMD_ROOT_0250,
    ctrl_ext7::CMD_ROOT_0273,
    ctrl_ext7::CMD_ROOT_0274,
    ctrl_ext7::CMD_ROOT_0275,
    ctrl_ext7::CMD_ROOT_0276,
    ctrl_ext7::CMD_ROOT_0277,
    ctrl_ext7::CMD_ROOT_0278,
    ctrl_ext7::CMD_ROOT_0281,
    ctrl_ext7::CMD_ROOT_0282,
    ctrl_ext7::CMD_ROOT_0283,
    ctrl_ext7::CMD_ROOT_0285,
    ctrl_ext7::CMD_ROOT_0286,
    ctrl_ext7::CMD_ROOT_0287,
    ctrl_ext7::CMD_ROOT_0290,
    ctrl_ext7::CMD_ROOT_0301,
    ctrl_ext7::CMD_ROOT_0302,
    ctrl_ext7::CMD_ROOT_0488,
    ctrl_ext7::CMD_ROOT_0489,
    ctrl_ext7::CMD_ROOT_0501,
    ctrl_ext7::CMD_ROOT_0502,
    ctrl_ext7::CMD_ROOT_0601,
    ctrl_ext7::CMD_ROOT_0602,
    ctrl_ext7::CMD_ROOT_0603,
    ctrl_ext7::CMD_ROOT_0604,
    ctrl_ext7::CMD_ROOT_0605,
    ctrl_ext7::CMD_ROOT_0606,
    ctrl_ext7::CMD_ROOT_0607,
    ctrl_ext7::CMD_ROOT_0901,
    ctrl_ext7::CMD_ROOT_0902,
    ctrl_ext7::CMD_ROOT_0A01,
    ctrl_ext7::CMD_ROOT_0A02,
    ctrl_ext7::CMD_ROOT_0A03,
    ctrl_ext7::CMD_ROOT_0B01,
    ctrl_ext7::CMD_ROOT_0B05,
    ctrl_ext7::CMD_ROOT_0C02,
    ctrl_ext7::CMD_ROOT_0C03,
    ctrl_ext7::CMD_ROOT_0C04,
    ctrl_ext7::CMD_ROOT_0C05,
    ctrl_ext7::CMD_ROOT_0D02,
    ctrl_ext7::CMD_ROOT_0D03,
    ctrl_ext7::CMD_ROOT_0D05,
    ctrl_ext7::CMD_ROOT_0D06,
    ctrl_ext7::CMD_ROOT_0D07,
    ctrl_ext7::CMD_ROOT_0D08,
    ctrl_ext7::CMD_ROOT_3D02,
    ctrl_ext7::CMD_ROOT_3D05,
    ctrl_ext7::CMD_ROOT_3D06,
    ctrl_ext7::CMD_ROOT_3D08,
    ctrl_ext7::CMD_ROOT_3D0A,
    ctrl_ext7::CMD_ROOT_3D0B,
    ctrl_ext7::CMD_ROOT_3D0C,
    ctrl_ext7::CMD_DEV_0104,
    ctrl_ext7::CMD_DEV_0105,
    ctrl_ext7::CMD_DEV_0201,
    ctrl_ext7::CMD_DEV_0291,
    ctrl_ext7::CMD_DEV_0293,
    ctrl_ext7::CMD_DEV_0296,
    ctrl_ext7::CMD_DEV_1104,
    ctrl_ext7::CMD_DEV_1304,
    ctrl_ext7::CMD_DEV_1306,
    channel::CMD_SET_CHANNEL_PROPERTIES,
    ctrl_ext7::CMD_DEV_1711,
    ctrl_ext7::CMD_DEV_1712,
    ctrl_ext7::CMD_DEV_1801,
    ctrl_ext7::CMD_DEV_1802,
    ctrl_ext7::CMD_DEV_1809,
    ctrl_ext7::CMD_DEV_180C,
    ctrl_ext7::CMD_DEV_180E,
    ctrl_ext7::CMD_DEV_180F,
    ctrl_ext7::CMD_DEV_1812,
    ctrl_ext7::CMD_DEV_1816,
    ctrl_ext7::CMD_DEV_1E02,
    ctrl_ext7::CMD_DEV_200A,
    ctrl_ext7::CMD_DEV_9907,
    ctrl_ext7::CMD_SUBDEV_0122,
    ctrl_ext7::CMD_SUBDEV_0125,
    ctrl_ext7::CMD_SUBDEV_0155,
    ctrl_ext7::CMD_SUBDEV_015A,
    ctrl_ext7::CMD_SUBDEV_0174,
    ctrl_ext7::CMD_SUBDEV_0175,
    ctrl_ext7::CMD_SUBDEV_0177,
    ctrl_ext7::CMD_SUBDEV_0198,
    ctrl_ext7::CMD_SUBDEV_01A6,
    ctrl_ext7::CMD_SUBDEV_01A9,
    ctrl_ext7::CMD_SUBDEV_01AE,
    ctrl_ext7::CMD_SUBDEV_01E6,
    ctrl_ext7::CMD_SUBDEV_01E8,
    ctrl_ext7::CMD_SUBDEV_01E9,
    ctrl_ext7::CMD_SUBDEV_0301,
    ctrl_ext7::CMD_SUBDEV_0303,
    ctrl_ext7::CMD_SUBDEV_0304,
    ctrl_ext7::CMD_SUBDEV_0305,
    ctrl_ext7::CMD_SUBDEV_0306,
    ctrl_ext7::CMD_SUBDEV_0308,
    ctrl_ext7::CMD_SUBDEV_0309,
    ctrl_ext7::CMD_SUBDEV_030A,
    ctrl_ext7::CMD_SUBDEV_0401,
    ctrl_ext7::CMD_SUBDEV_0403,
    ctrl_ext7::CMD_SUBDEV_0404,
    ctrl_ext7::CMD_SUBDEV_0407,
    ctrl_ext7::CMD_SUBDEV_0803,
    ctrl_ext7::CMD_SUBDEV_0806,
    ctrl_ext7::CMD_SUBDEV_080E,
    ctrl_ext7::CMD_SUBDEV_0A28,
    ctrl_ext7::CMD_SUBDEV_0A3E,
    ctrl_ext7::CMD_SUBDEV_0A69,
    ctrl_ext7::CMD_SUBDEV_1102,
    ctrl_ext7::CMD_SUBDEV_1108,
    ctrl_ext7::CMD_SUBDEV_110B,
    ctrl_ext7::CMD_SUBDEV_110C,
    ctrl_ext7::CMD_SUBDEV_110D,
    ctrl_ext7::CMD_SUBDEV_1111,
    ctrl_ext7::CMD_SUBDEV_1113,
    ctrl_ext7::CMD_SUBDEV_1115,
    ctrl_ext7::CMD_SUBDEV_1117,
    ctrl_ext7::CMD_SUBDEV_1119,
    ctrl_ext7::CMD_SUBDEV_1120,
    ctrl_ext7::CMD_SUBDEV_1219,
    ctrl_ext7::CMD_SUBDEV_1238,
    ctrl_ext7::CMD_SUBDEV_130C,
    ctrl_ext7::CMD_SUBDEV_130E,
    ctrl_ext7::CMD_SUBDEV_1310,
    ctrl_ext7::CMD_SUBDEV_1313,
    ctrl_ext7::CMD_SUBDEV_1337,
    ctrl_ext7::CMD_SUBDEV_133D,
    ctrl_ext7::CMD_SUBDEV_133E,
    ctrl_ext7::CMD_SUBDEV_133F,
    ctrl_ext7::CMD_SUBDEV_1340,
    ctrl_ext7::CMD_SUBDEV_1342,
    ctrl_ext7::CMD_SUBDEV_1350,
    ctrl_ext7::CMD_SUBDEV_1354,
    ctrl_ext7::CMD_SUBDEV_1355,
    ctrl_ext7::CMD_SUBDEV_1360,
    ctrl_ext7::CMD_SUBDEV_170E,
    ctrl_ext7::CMD_SUBDEV_1814,
    ctrl_ext7::CMD_SUBDEV_1822,
    ctrl_ext7::CMD_SUBDEV_1829,
    ctrl_ext7::CMD_SUBDEV_182D,
    ctrl_ext7::CMD_SUBDEV_2401,
    ctrl_ext7::CMD_SUBDEV_2402,
    ctrl_ext7::CMD_SUBDEV_240C,
    ctrl_ext7::CMD_SUBDEV_2502,
    ctrl_ext7::CMD_SUBDEV_2606,
    ctrl_ext7::CMD_SUBDEV_2607,
    ctrl_ext7::CMD_SUBDEV_270D,
    ctrl_ext7::CMD_SUBDEV_2A05,
    ctrl_ext7::CMD_SUBDEV_2A0D,
    ctrl_ext7::CMD_SUBDEV_3401,
    ctrl_ext7::CMD_SUBDEV_3502,
    ctrl_ext7::CMD_SUBDEV_3D07,
    ctrl_ext7::CMD_SUBDEV_900B,
    ctrl_ext7::CMD_SUBDEV_900F,
    ctrl_ext7::CMD_SUBDEV_9011,
    ctrl_ext7::CMD_SUBDEV_901A,
    ctrl_ext7::CMD_SUBDEV_902A,
    ctrl_ext7::CMD_SUBDEV_902B,
    ctrl_ext7::CMD_SUBDEV_902C,
    ctrl_ext7::CMD_SUBDEV_9032,
    ctrl_ext7::CMD_SUBDEV_9040,
    ctrl_ext7::CMD_SUBDEV_9067,
    ctrl_ext7::CMD_SUBDEV_A015,
    ctrl_ext7::CMD_SUBDEV_A091,
    ctrl_ext7::CMD_SUBDEV_A098,
    ctrl_ext7::CMD_SUBDEV_A099,
    ctrl_ext7::CMD_SUBDEV_A0AC,
    ctrl_ext7::CMD_SUBDEV_A0AD,
    ctrl_ext7::CMD_SUBDEV_A0B9,
    ctrl_ext7::CMD_SUBDEV_A0D2,
    ctrl_ext7::CMD_SUBDEV_A304,
    ctrl_ext7::CMD_SUBDEV_A305,
    ctrl_ext7::CMD_SUBDEV_A306,
    ctrl_ext7::CMD_SUBDEV_A625,
    ctrl_ext7::CMD_SUBDEV_A626,
    ctrl_ext7::CMD_SUBDEV_A642,
    ctrl_ext7::CMD_SUBDEV_D02D,
    ctrl_ext7::CMD_SUBDEV_E09A,
    ctrl_ext7::CMD_SUBDEV_E627,
    ctrl_ext8::CMD_GRCTX_0101,
    ctrl_ext8::CMD_GRCTX_0102,
    ctrl_ext8::CMD_GRCTX_0103,
    ctrl_ext8::CMD_GRCTX_0104,
    ctrl_ext8::CMD_GRCTX_0105,
    ctrl_ext8::CMD_GRCTX_0106,
    ctrl_ext8::CMD_GRCTX_0107,
    ctrl_ext8::CMD_GRCTX_0108,
    ctrl_ext8::CMD_GRCTX_010B,
    ctrl_ext8::CMD_GRCTX_010C,
    ctrl_ext8::CMD_SUBBIN_0101,
    ctrl_ext8::CMD_SUBBIN_0102,
    ctrl_ext8::CMD_SUBBIN_0103,
    ctrl_ext8::CMD_SUBBIN_0105,
    ctrl_ext8::CMD_SUBBIN_0106,
    ctrl_ext8::CMD_SUBBIN_0107,
    ctrl_ext8::CMD_SUBBIN_0109,
    ctrl_ext8::CMD_SUBBIN_010A,
    ctrl_ext8::CMD_SUBBIN_010B,
    ctrl_ext8::CMD_SUBBIN_010C,
    ctrl_ext8::CMD_SUBBIN_010D,
    ctrl_ext8::CMD_SUBBIN_010E,
    ctrl_ext8::CMD_SUBBIN_010F,
    ctrl_ext8::CMD_SUBBIN_0110,
    ctrl_ext8::CMD_SUBBIN_0111,
    ctrl_ext8::CMD_SUBBIN_0112,
    ctrl_ext8::CMD_SUBBIN_0113,
    ctrl_ext8::CMD_SUBBIN_0114,
    ctrl_ext8::CMD_DIAG_0401,
    ctrl_ext8::CMD_DIAG_0403,
    ctrl_ext8::CMD_DIAG_0506,
    ctrl_ext8::CMD_DIAG_050E,
    ctrl_ext8::CMD_DIAG_0510,
    ctrl_ext8::CMD_DIAG_0511,
    ctrl_ext8::CMD_DIAG_0515,
    ctrl_ext8::CMD_DIAG_0701,
    ctrl_ext8::CMD_DIAG_0702,
    ctrl_ext8::CMD_DIAG_0703,
    ctrl_ext8::CMD_DIAG_0704,
    ctrl_ext8::CMD_DIAG_1101,
    ctrl_ext8::CMD_DIAG_1102,
    ctrl_ext8::CMD_DIAG_1105,
    ctrl_ext8::CMD_DIAG_1206,
    ctrl_ext8::CMD_DIAG_1700,
    ctrl_ext8::CMD_DIAG_1702,
    ctrl_ext8::CMD_DIAG_1901,
    ctrl_ext8::CMD_DIAG_1902,
    ctrl_ext8::CMD_DIAG_1903,
    ctrl_ext8::CMD_GSYNC_0101,
    ctrl_ext8::CMD_GSYNC_0102,
    ctrl_ext8::CMD_GSYNC_0103,
    ctrl_ext8::CMD_GSYNC_0104,
    ctrl_ext8::CMD_GSYNC_0105,
    ctrl_ext8::CMD_GSYNC_0106,
    ctrl_ext8::CMD_GSYNC_0110,
    ctrl_ext8::CMD_GSYNC_0111,
    ctrl_ext8::CMD_GSYNC_0112,
    ctrl_ext8::CMD_GSYNC_0113,
    ctrl_ext8::CMD_GSYNC_0114,
    ctrl_ext8::CMD_GSYNC_0120,
    ctrl_ext8::CMD_GSYNC_0121,
    ctrl_ext8::CMD_GSYNC_0130,
    ctrl_ext8::CMD_GSYNC_0140,
    ctrl_ext8::CMD_GSYNC_0141,
    ctrl_ext8::CMD_GSYNC_0150,
    ctrl_ext8::CMD_GSYNC_0151,
    ctrl_ext8::CMD_GSYNC_0153,
    ctrl_ext8::CMD_GSYNC_0160,
    ctrl_ext8::CMD_GSYNC_0170,
    ctrl_ext8::CMD_GSYNC_0172,
    ctrl_ext8::CMD_GSYNC_0173,
    ctrl_ext8::CMD_GSYNC_0180,
    ctrl_ext8::CMD_GSYNC_0181,
    ctrl_ext8::CMD_GSYNC_0185,
    ctrl_ext8::CMD_GSYNC_0186,
    ctrl_ext8::CMD_GSYNC_0187,
    ctrl_ext8::CMD_GSYNC_0188,
    ctrl_ext8::CMD_DISP50_0101,
    ctrl_ext8::CMD_DISP50_0102,
    ctrl_ext8::CMD_DISP50_0105,
    ctrl_ext8::CMD_DISP50_0109,
    ctrl_ext8::CMD_DISP50_010B,
    ctrl_ext8::CMD_DISP50_010C,
    ctrl_ext8::CMD_DISP50_010D,
    ctrl_ext8::CMD_DISP50_010E,
    ctrl_ext8::CMD_DISP50_0120,
    ctrl_ext8::CMD_DISP50_020F,
    ctrl_ext8::CMD_DISP50_0404,
    ctrl_ext8::CMD_DISP50_0458,
    ctrl_ext8::CMD_DISP50_0620,
    ctrl_ext8::CMD_DBG_0301,
    ctrl_ext8::CMD_DBG_0302,
    ctrl_ext8::CMD_DBG_0307,
    ctrl_ext8::CMD_DBG_0308,
    ctrl_ext8::CMD_DBG_030B,
    ctrl_ext8::CMD_DBG_030F,
    ctrl_ext8::CMD_DBG_0310,
    ctrl_ext8::CMD_DBG_0313,
    ctrl_ext8::CMD_DBG_0314,
    ctrl_ext8::CMD_DBG_0315,
    ctrl_ext8::CMD_DBG_0316,
    ctrl_ext8::CMD_DBG_0317,
    ctrl_ext8::CMD_DBG_0318,
    ctrl_ext8::CMD_DBG_031A,
    ctrl_ext8::CMD_DBG_031B,
    ctrl_ext8::CMD_DBG_031C,
    ctrl_ext8::CMD_DBG_031D,
    ctrl_ext8::CMD_DBG_031F,
    ctrl_ext8::CMD_DBG_0320,
    ctrl_ext8::CMD_DBG_0321,
    ctrl_ext8::CMD_DBG_0322,
    ctrl_ext8::CMD_DBG_0323,
    ctrl_ext8::CMD_DBG_0324,
    ctrl_ext8::CMD_DBG_0325,
    ctrl_ext8::CMD_DBG_0326,
    ctrl_ext8::CMD_DBG_0327,
    ctrl_ext8::CMD_DBG_0328,
    ctrl_ext8::CMD_DBG_032A,
    ctrl_ext8::CMD_DBG_032B,
    ctrl_ext8::CMD_DBG_0401,
    ctrl_ext8::CMD_DBG_0402,
    ctrl_ext8::CMD_DBG_0403,
    ctrl_ext8::CMD_DBG_0404,
    ctrl_ext8::CMD_DBG_0405,
    ctrl_ext8::CMD_DBG_0407,
    ctrl_ext8::CMD_DBG_0408,
    ctrl_ext8::CMD_DBG_0409,
    ctrl_ext8::CMD_DBG_040A,
    ctrl_ext8::CMD_DBG_040B,
    ctrl_ext8::CMD_DBG_040C,
    ctrl_ext8::CMD_DBG_040D,
    ctrl_ext8::CMD_DBG_040E,
    ctrl_ext8::CMD_DBG_040F,
    ctrl_ext8::CMD_DBG_0410,
    ctrl_ext8::CMD_DBG_0411,
    ctrl_ext8::CMD_DBG_0412,
    ctrl_ext8::CMD_DBG_0413,
    ctrl_ext8::CMD_DBG_0414,
    ctrl_ext8::CMD_DBG_0415,
    ctrl_ext8::CMD_DBG_0416,
    ctrl_ext8::CMD_DBG_0418,
    ctrl_ext8::CMD_DBG_0419,
    ctrl_ext8::CMD_PROF_0101,
    ctrl_ext8::CMD_PROF_0102,
    ctrl_ext8::CMD_PROF_0103,
    ctrl_ext8::CMD_PROF_0104,
    ctrl_ext8::CMD_PROF_0201,
    ctrl_ext8::CMD_PROF_0202,
    ctrl_ext8::CMD_PROF_0203,
    ctrl_ext8::CMD_PROF_0204,
    ctrl_ext8::CMD_PROF_0205,
    ctrl_ext8::CMD_PROF_0206,
    ctrl_ext8::CMD_PROF_0207,
    ctrl_ext8::CMD_PROF_0208,
    ctrl_ext8::CMD_PROF_0209,
    ctrl_ext8::CMD_PROF_0301,
    ctrl_ext8::CMD_PROF_0302,
    ctrl_ext8::CMD_TSG_0102,
    ctrl_ext8::CMD_TSG_0104,
    ctrl_ext8::CMD_TSG_0106,
    ctrl_ext8::CMD_TSG_0107,
    ctrl_ext8::CMD_TSG_0109,
    ctrl_ext8::CMD_TSG_010A,
    ctrl_ext8::CMD_TSG_0110,
    ctrl_ext8::CMD_TSG_0111,
    ctrl_ext8::CMD_TSG_0201,
    ctrl_ext8::CMD_TSG_0202,
    ctrl_ext8::CMD_VGPUCFG_0101,
    ctrl_ext8::CMD_VGPUCFG_0102,
    ctrl_ext8::CMD_VGPUCFG_0103,
    ctrl_ext8::CMD_VGPUCFG_0104,
    ctrl_ext8::CMD_VGPUCFG_0105,
    ctrl_ext8::CMD_VGPUCFG_0106,
    ctrl_ext8::CMD_VGPUCFG_0109,
    ctrl_ext8::CMD_VGPUCFG_0110,
    ctrl_ext8::CMD_VGPUCFG_0111,
    ctrl_ext8::CMD_VGPUCFG_0112,
    ctrl_ext8::CMD_VGPUCFG_0113,
    ctrl_ext8::CMD_VGPUCFG_0114,
    ctrl_ext8::CMD_VGPUCFG_0115,
    ctrl_ext8::CMD_VGPUCFG_0116,
    ctrl_ext8::CMD_VGPUCFG_0117,
    ctrl_ext8::CMD_VGPUCFG_0118,
    ctrl_ext8::CMD_VGPUCFG_0119,
    ctrl_ext8::CMD_VGPUCFG_011A,
    ctrl_ext8::CMD_VGPUCFG_011B,
    ctrl_ext8::CMD_VGPUCFG_011C,
    ctrl_ext8::CMD_VGPUCFG_011D,
    ctrl_ext8::CMD_VGPUCFG_011E,
    ctrl_ext8::CMD_VGPUCFG_011F,
    ctrl_ext8::CMD_VGPUCFG_0120,
    ctrl_ext8::CMD_VGPUCFG_0121,
    ctrl_ext8::CMD_VGPUCFG_0122,
    ctrl_ext8::CMD_VGPUCFG_0124,
    ctrl_ext8::CMD_VGPUHOST_0102,
    ctrl_ext8::CMD_VGPUHOST_0103,
    ctrl_ext8::CMD_VGPUHOST_0104,
    ctrl_ext8::CMD_VGPUHOST_010D,
    ctrl_ext8::CMD_VGPUHOST_0110,
    ctrl_ext8::CMD_VGPUHOST_0111,
    ctrl_ext8::CMD_VGPUHOST_0118,
    ctrl_ext8::CMD_VGPUHOST_0119,
    ctrl_ext8::CMD_VGPUHOST_011A,
    ctrl_ext8::CMD_VGPUHOST_011B,
    ctrl_ext8::CMD_VGPUHOST_011C,
    ctrl_ext8::CMD_VGPUHOST_011F,
    ctrl_ext8::CMD_VGPUHOST_0123,
    ctrl_ext8::CMD_VGPUHOST_0124,
    ctrl_ext8::CMD_VGPUHOST_0126,
    ctrl_ext8::CMD_VGPUHOST_0127,
    ctrl_ext8::CMD_VGPUHOST_0129,
    ctrl_ext8::CMD_VGPUHOST_012A,
    ctrl_ext8::CMD_VGPUHOST_012B,
    ctrl_ext8::CMD_VGPUHOST_012C,
    ctrl_ext8::CMD_VGPUHOST_012D,
    ctrl_ext8::CMD_VGPUHOST_012E,
    ctrl_ext8::CMD_VGPUHOST_012F,
    ctrl_ext8::CMD_VGPUHOST_0130,
    ctrl_ext8::CMD_VGPUHOST_0131,
    ctrl_ext8::CMD_VGPUHOST_0132,
    ctrl_ext8::CMD_VGPUHOST_0133,
    ctrl_ext8::CMD_VGPUHOST_0136,
    ctrl_ext8::CMD_HOSTVGPU_0101,
    ctrl_ext8::CMD_HOSTVGPU_0102,
    ctrl_ext8::CMD_HOSTVGPU_0103,
    ctrl_ext8::CMD_HOSTVGPU_0104,
    ctrl_ext8::CMD_HOSTVGPU_0105,
    ctrl_ext8::CMD_HOSTVGPU_0106,
    ctrl_ext8::CMD_HOSTVGPU_0107,
    ctrl_ext8::CMD_HOSTVGPU_010A,
    ctrl_ext8::CMD_HOSTVGPU_010B,
    ctrl_ext8::CMD_HOSTVGPU_010C,
    ctrl_ext8::CMD_HOSTVGPU_010D,
    ctrl_ext8::CMD_HOSTVGPU_010E,
    memory::CMD_MASTER_ERROR_INTR,
    memory::CMD_MEM_SURFACE_INFO,
    memory::CMD_MEM_PAGE_SIZE,
    ctrl_ext9::CMD_DISP73_0101,
    ctrl_ext9::CMD_DISP73_0102,
    ctrl_ext9::CMD_DISP73_0103,
    ctrl_ext9::CMD_DISP73_0104,
    ctrl_ext9::CMD_DISP73_0105,
    ctrl_ext9::CMD_DISP73_0106,
    ctrl_ext9::CMD_DISP73_0107,
    ctrl_ext9::CMD_DISP73_0108,
    ctrl_ext9::CMD_DISP73_0109,
    ctrl_ext9::CMD_DISP73_010A,
    ctrl_ext9::CMD_DISP73_010B,
    ctrl_ext9::CMD_DISP73_010C,
    ctrl_ext9::CMD_DISP73_010D,
    ctrl_ext9::CMD_DISP73_010F,
    ctrl_ext9::CMD_DISP73_0111,
    ctrl_ext9::CMD_DISP73_0115,
    ctrl_ext9::CMD_DISP73_0116,
    ctrl_ext9::CMD_DISP73_0117,
    ctrl_ext9::CMD_DISP73_0118,
    ctrl_ext9::CMD_DISP73_0119,
    ctrl_ext9::CMD_DISP73_011A,
    ctrl_ext9::CMD_DISP73_011B,
    ctrl_ext9::CMD_DISP73_011C,
    ctrl_ext9::CMD_DISP73_011D,
    ctrl_ext9::CMD_DISP73_011E,
    ctrl_ext9::CMD_DISP73_0120,
    ctrl_ext9::CMD_DISP73_0121,
    ctrl_ext9::CMD_DISP73_0122,
    ctrl_ext9::CMD_DISP73_0125,
    ctrl_ext9::CMD_DISP73_0126,
    ctrl_ext9::CMD_DISP73_0127,
    ctrl_ext9::CMD_DISP73_0128,
    ctrl_ext9::CMD_DISP73_0129,
    ctrl_ext9::CMD_DISP73_012A,
    ctrl_ext9::CMD_DISP73_012B,
    ctrl_ext9::CMD_DISP73_012C,
    ctrl_ext9::CMD_DISP73_012D,
    ctrl_ext9::CMD_DISP73_012E,
    ctrl_ext9::CMD_DISP73_012F,
    ctrl_ext9::CMD_DISP73_0130,
    ctrl_ext9::CMD_DISP73_0131,
    ctrl_ext9::CMD_DISP73_0132,
    ctrl_ext9::CMD_DISP73_0134,
    ctrl_ext9::CMD_DISP73_0135,
    ctrl_ext9::CMD_DISP73_0137,
    ctrl_ext9::CMD_DISP73_0138,
    ctrl_ext9::CMD_DISP73_0139,
    ctrl_ext9::CMD_DISP73_013B,
    ctrl_ext9::CMD_DISP73_013C,
    ctrl_ext9::CMD_DISP73_013D,
    ctrl_ext9::CMD_DISP73_013E,
    ctrl_ext9::CMD_DISP73_013F,
    ctrl_ext9::CMD_DISP73_0140,
    ctrl_ext9::CMD_DISP73_0141,
    ctrl_ext9::CMD_DISP73_0142,
    ctrl_ext9::CMD_DISP73_0143,
    ctrl_ext9::CMD_DISP73_0144,
    ctrl_ext9::CMD_DISP73_0145,
    ctrl_ext9::CMD_DISP73_0146,
    ctrl_ext9::CMD_DISP73_0147,
    ctrl_ext9::CMD_DISP73_0148,
    ctrl_ext9::CMD_DISP73_0149,
    ctrl_ext9::CMD_DISP73_014A,
    ctrl_ext9::CMD_DISP73_014B,
    ctrl_ext9::CMD_DISP73_014C,
    ctrl_ext9::CMD_DISP73_014D,
    ctrl_ext9::CMD_DISP73_0151,
    ctrl_ext9::CMD_DISP73_0152,
    ctrl_ext9::CMD_DISP73_0153,
    ctrl_ext9::CMD_DISP73_0154,
    ctrl_ext9::CMD_DISP73_0155,
    ctrl_ext9::CMD_DISP73_0156,
    ctrl_ext9::CMD_DISP73_0157,
    ctrl_ext9::CMD_DISP73_0159,
    ctrl_ext9::CMD_DISP73_0160,
    ctrl_ext9::CMD_DISP73_0161,
    ctrl_ext9::CMD_DISP73_0211,
    ctrl_ext9::CMD_DISP73_0240,
    ctrl_ext9::CMD_DISP73_0243,
    ctrl_ext9::CMD_DISP73_0245,
    ctrl_ext9::CMD_DISP73_0246,
    ctrl_ext9::CMD_DISP73_0250,
    ctrl_ext9::CMD_DISP73_0260,
    ctrl_ext9::CMD_DISP73_0273,
    ctrl_ext9::CMD_DISP73_0274,
    ctrl_ext9::CMD_DISP73_0275,
    ctrl_ext9::CMD_DISP73_0278,
    ctrl_ext9::CMD_DISP73_0280,
    ctrl_ext9::CMD_DISP73_0281,
    ctrl_ext9::CMD_DISP73_0282,
    ctrl_ext9::CMD_DISP73_0284,
    ctrl_ext9::CMD_DISP73_0285,
    ctrl_ext9::CMD_DISP73_0287,
    ctrl_ext9::CMD_DISP73_0288,
    ctrl_ext9::CMD_DISP73_0289,
    ctrl_ext9::CMD_DISP73_028A,
    ctrl_ext9::CMD_DISP73_028B,
    ctrl_ext9::CMD_DISP73_028D,
    ctrl_ext9::CMD_DISP73_028E,
    ctrl_ext9::CMD_DISP73_028F,
    ctrl_ext9::CMD_DISP73_0290,
    ctrl_ext9::CMD_DISP73_0291,
    ctrl_ext9::CMD_DISP73_0292,
    ctrl_ext9::CMD_DISP73_0293,
    ctrl_ext9::CMD_DISP73_0295,
    ctrl_ext9::CMD_DISP73_0296,
    ctrl_ext9::CMD_DISP73_0297,
    ctrl_ext9::CMD_DISP73_0299,
    ctrl_ext9::CMD_DISP73_029A,
    ctrl_ext9::CMD_DISP73_029B,
    ctrl_ext9::CMD_DISP73_029C,
    ctrl_ext9::CMD_DISP73_029D,
    ctrl_ext9::CMD_DISP73_029E,
    ctrl_ext9::CMD_DISP73_029F,
    ctrl_ext9::CMD_DISP73_02A1,
    ctrl_ext9::CMD_DISP73_02A2,
    ctrl_ext9::CMD_DISP73_02A3,
    ctrl_ext9::CMD_DISP73_02A4,
    ctrl_ext9::CMD_DISP73_02A5,
    ctrl_ext9::CMD_DISP73_02A6,
    ctrl_ext9::CMD_DISP73_02A7,
    ctrl_ext9::CMD_DISP73_02A8,
    ctrl_ext9::CMD_DISP73_02A9,
    ctrl_ext9::CMD_DISP73_02AA,
    ctrl_ext9::CMD_DISP73_02AB,
    ctrl_ext9::CMD_DISP73_02AC,
    ctrl_ext9::CMD_DISP73_02AD,
    ctrl_ext9::CMD_DISP73_02AE,
    ctrl_ext9::CMD_DISP73_02B0,
    ctrl_ext9::CMD_DISP73_02B1,
    ctrl_ext9::CMD_DISP73_0301,
    ctrl_ext9::CMD_DISP73_0401,
    ctrl_ext9::CMD_DISP73_0402,
    ctrl_ext9::CMD_DISP73_0404,
    ctrl_ext9::CMD_DISP73_0460,
    ctrl_ext9::CMD_DISP73_0502,
    ctrl_ext9::CMD_DISP73_1140,
    ctrl_ext9::CMD_DISP73_1141,
    ctrl_ext9::CMD_DISP73_1142,
    ctrl_ext9::CMD_DISP73_1144,
    ctrl_ext9::CMD_DISP73_1146,
    ctrl_ext9::CMD_DISP73_1148,
    ctrl_ext9::CMD_DISP73_114A,
    ctrl_ext9::CMD_DISP73_114B,
    ctrl_ext9::CMD_DISP73_114C,
    ctrl_ext9::CMD_DISP73_114E,
    ctrl_ext9::CMD_DISP73_1150,
    ctrl_ext9::CMD_DISP73_1152,
    ctrl_ext9::CMD_DISP73_1153,
    ctrl_ext9::CMD_DISP73_1154,
    ctrl_ext9::CMD_DISP73_1155,
    ctrl_ext9::CMD_DISP73_1156,
    ctrl_ext9::CMD_DISP73_1157,
    ctrl_ext9::CMD_DISP73_1158,
    ctrl_ext9::CMD_DISP73_1159,
    ctrl_ext9::CMD_DISP73_1160,
    ctrl_ext9::CMD_DISP73_1161,
    ctrl_ext9::CMD_DISP73_1162,
    ctrl_ext9::CMD_DISP73_1163,
    ctrl_ext9::CMD_DISP73_1164,
    ctrl_ext9::CMD_DISP73_1165,
    ctrl_ext9::CMD_DISP73_1166,
    ctrl_ext9::CMD_DISP73_1167,
    ctrl_ext9::CMD_DISP73_1168,
    ctrl_ext9::CMD_DISP73_1169,
    ctrl_ext9::CMD_DISP73_1170,
    ctrl_ext9::CMD_DISP73_1171,
    ctrl_ext9::CMD_DISP73_1172,
    ctrl_ext9::CMD_DISP73_1173,
    ctrl_ext9::CMD_DISP73_1174,
    ctrl_ext9::CMD_DISP73_1175,
    ctrl_ext9::CMD_DISP73_1176,
    ctrl_ext9::CMD_DISP73_1177,
    ctrl_ext9::CMD_DISP73_1178,
    ctrl_ext9::CMD_DISP73_1179,
    ctrl_ext9::CMD_DISP73_117A,
    ctrl_ext9::CMD_DISP73_1180,
    ctrl_ext9::CMD_DISP73_1341,
    ctrl_ext9::CMD_DISP73_1343,
    ctrl_ext9::CMD_DISP73_1345,
    ctrl_ext9::CMD_DISP73_1346,
    ctrl_ext9::CMD_DISP73_1347,
    ctrl_ext9::CMD_DISP73_1348,
    ctrl_ext9::CMD_DISP73_1351,
    ctrl_ext9::CMD_DISP73_1352,
    ctrl_ext9::CMD_DISP73_1354,
    ctrl_ext9::CMD_DISP73_1355,
    ctrl_ext9::CMD_DISP73_1356,
    ctrl_ext9::CMD_DISP73_1359,
    ctrl_ext9::CMD_DISP73_135A,
    ctrl_ext9::CMD_DISP73_135B,
    ctrl_ext9::CMD_DISP73_135C,
    ctrl_ext9::CMD_DISP73_1360,
    ctrl_ext9::CMD_DISP73_1361,
    ctrl_ext9::CMD_DISP73_1362,
    ctrl_ext9::CMD_DISP73_1363,
    ctrl_ext9::CMD_DISP73_1365,
    ctrl_ext9::CMD_DISP73_1366,
    ctrl_ext9::CMD_DISP73_1367,
    ctrl_ext9::CMD_DISP73_1368,
    ctrl_ext9::CMD_DISP73_1369,
    ctrl_ext9::CMD_DISP73_136B,
    ctrl_ext9::CMD_DISP73_136C,
    ctrl_ext9::CMD_DISP73_136D,
    ctrl_ext9::CMD_DISP73_136E,
    ctrl_ext9::CMD_DISP73_136F,
    ctrl_ext9::CMD_DISP73_1370,
    ctrl_ext9::CMD_DISP73_1371,
    ctrl_ext9::CMD_DISP73_1372,
    ctrl_ext9::CMD_DISP73_1373,
    ctrl_ext9::CMD_DISP73_1375,
    ctrl_ext9::CMD_DISP73_1376,
    ctrl_ext9::CMD_DISP73_1377,
    ctrl_ext9::CMD_DISP73_1378,
    ctrl_ext9::CMD_DISP73_1379,
    ctrl_ext9::CMD_DISP73_137A,
    ctrl_ext9::CMD_DISP73_137B,
    ctrl_ext9::CMD_DISP73_137C,
    ctrl_ext9::CMD_DISP73_137D,
    ctrl_ext9::CMD_DISP73_137E,
    ctrl_ext9::CMD_DISP73_137F,
    ctrl_ext9::CMD_DISP73_1380,
    ctrl_ext9::CMD_DISP73_1381,
    ctrl_ext9::CMD_DISP73_1383,
    ctrl_ext9::CMD_DISP73_1384,
    ctrl_ext9::CMD_DISP73_1385,
    ctrl_ext9::CMD_DISP73_1386,
    ctrl_ext9::CMD_DISP73_1387,
    ctrl_ext9::CMD_DISP73_1388,
    ctrl_ext9::CMD_DISP73_1389,
    ctrl_ext9::CMD_DISP73_138A,
    ctrl_ext9::CMD_DISP73_138B,
    ctrl_ext9::CMD_DISP73_138C,
    ctrl_ext9::CMD_DISP73_138D,
    ctrl_ext9::CMD_DISP73_138E,
    ctrl_ext9::CMD_DISP73_1602,
    ctrl_ext9::CMD_DISP73_1606,
    ctrl_ext9::CMD_DISP73_1701,
    ctrl_ext9::CMD_DISP73_1702,
    ctrl_ext9::CMD_DISP73_1703,
    ctrl_ext9::CMD_DISP73_1704,
    ctrl_ext9::CMD_DISP73_1705,
    ctrl_ext9::CMD_DISP73_1707,
    ctrl_ext9::CMD_DISP73_1708,
    ctrl_ext9::CMD_DISP73_1709,
    ctrl_ext9::CMD_DISP73_170A,
    ctrl_ext9::CMD_DISP73_170B,
    ctrl_ext9::CMD_DISP73_170C,
    ctrl_ext10::CMD_CLS_0002_0101,
    ctrl_ext10::CMD_CLS_0002_0102,
    ctrl_ext10::CMD_CLS_0002_0103,
    ctrl_ext10::CMD_CLS_0004_0110,
    ctrl_ext10::CMD_CLS_000F_0101,
    ctrl_ext10::CMD_CLS_000F_0102,
    ctrl_ext10::CMD_CLS_0020_0101,
    ctrl_ext10::CMD_CLS_003E_0102,
    ctrl_ext10::CMD_CLS_003E_0103,
    ctrl_ext10::CMD_CLS_0076_0101,
    ctrl_ext10::CMD_CLS_00DA_0001,
    ctrl_ext10::CMD_CLS_00DA_0002,
    ctrl_ext10::CMD_CLS_00DA_0003,
    ctrl_ext10::CMD_CLS_00DA_0004,
    ctrl_ext10::CMD_CLS_00DA_0005,
    ctrl_ext10::CMD_CLS_00DA_0006,
    ctrl_ext10::CMD_CLS_00DE_0001,
    ctrl_ext10::CMD_CLS_00E0_0101,
    ctrl_ext10::CMD_CLS_00E0_0102,
    ctrl_ext10::CMD_CLS_00E0_0103,
    ctrl_ext10::CMD_CLS_00F1_0001,
    ctrl_ext10::CMD_CLS_00F1_0002,
    ctrl_ext10::CMD_CLS_00F1_0003,
    ctrl_ext10::CMD_CLS_00F8_0101,
    ctrl_ext10::CMD_CLS_00F8_0102,
    ctrl_ext10::CMD_CLS_00F8_0103,
    ctrl_ext10::CMD_CLS_00F8_0104,
    ctrl_ext10::CMD_CLS_00F8_0105,
    ctrl_ext10::CMD_CLS_00F8_0107,
    ctrl_ext10::CMD_CLS_00F9_0101,
    ctrl_ext10::CMD_CLS_00FB_0101,
    ctrl_ext10::CMD_CLS_00FD_0101,
    ctrl_ext10::CMD_CLS_00FD_0102,
    ctrl_ext10::CMD_CLS_00FD_0103,
    ctrl_ext10::CMD_CLS_00FD_0104,
    ctrl_ext10::CMD_CLS_00FD_0105,
    ctrl_ext10::CMD_CLS_00FD_0106,
    ctrl_ext10::CMD_CLS_00FD_0107,
    ctrl_ext10::CMD_CLS_00FE_0101,
    ctrl_ext10::CMD_CLS_00FE_0102,
    ctrl_ext10::CMD_CLS_0100_0101,
    ctrl_ext10::CMD_CLS_0100_0102,
    ctrl_ext10::CMD_CLS_0100_0103,
    ctrl_ext10::CMD_CLS_0100_0104,
    ctrl_ext10::CMD_CLS_0100_0105,
    ctrl_ext10::CMD_CLS_0100_0106,
    ctrl_ext10::CMD_CLS_0100_0107,
    ctrl_ext10::CMD_CLS_0100_0108,
    ctrl_ext10::CMD_CLS_0100_0109,
    ctrl_ext10::CMD_CLS_0100_010A,
    ctrl_ext10::CMD_CLS_2082_0003,
    ctrl_ext10::CMD_CLS_2082_0101,
    ctrl_ext10::CMD_CLS_2082_0102,
    ctrl_ext10::CMD_CLS_402C_0101,
    ctrl_ext10::CMD_CLS_402C_0102,
    ctrl_ext10::CMD_CLS_402C_0103,
    ctrl_ext10::CMD_CLS_402C_0104,
    ctrl_ext10::CMD_CLS_402C_0105,
    ctrl_ext10::CMD_CLS_503C_0106,
    ctrl_ext10::CMD_CLS_506F_0105,
    ctrl_ext10::CMD_CLS_506F_0106,
    ctrl_ext10::CMD_CLS_5080_0101,
    ctrl_ext10::CMD_CLS_5080_0102,
    ctrl_ext10::CMD_CLS_5080_0103,
    ctrl_ext10::CMD_CLS_5080_0104,
    ctrl_ext10::CMD_CLS_85B6_0110,
    ctrl_ext10::CMD_CLS_9010_0101,
    ctrl_ext10::CMD_CLS_9067_0102,
    ctrl_ext10::CMD_CLS_9067_0201,
    ctrl_ext10::CMD_CLS_9067_0202,
    ctrl_ext10::CMD_CLS_906F_0102,
    ctrl_ext10::CMD_CLS_906F_0105,
    ctrl_ext10::CMD_CLS_906F_0106,
    ctrl_ext10::CMD_CLS_9072_0101,
    ctrl_ext10::CMD_CLS_9074_0101,
    ctrl_ext10::CMD_CLS_9074_0102,
    ctrl_ext10::CMD_CLS_9074_0103,
    ctrl_ext10::CMD_CLS_907F_0101,
    ctrl_ext10::CMD_CLS_907F_0102,
    ctrl_ext10::CMD_CLS_907F_0104,
    ctrl_ext10::CMD_CLS_907F_0105,
    ctrl_ext10::CMD_CLS_9096_0101,
    ctrl_ext10::CMD_CLS_9096_0102,
    ctrl_ext10::CMD_CLS_9096_0103,
    ctrl_ext10::CMD_CLS_9096_0104,
    ctrl_ext10::CMD_CLS_9096_0105,
    ctrl_ext10::CMD_CLS_9096_0106,
    ctrl_ext10::CMD_CLS_9096_0107,
    ctrl_ext10::CMD_CLS_90CD_0101,
    ctrl_ext10::CMD_CLS_90CD_0102,
    ctrl_ext10::CMD_CLS_90CD_0104,
    ctrl_ext10::CMD_CLS_90CD_0105,
    ctrl_ext10::CMD_CLS_90E0_0101,
    ctrl_ext10::CMD_CLS_90E0_0102,
    ctrl_ext10::CMD_CLS_90E0_0103,
    ctrl_ext10::CMD_CLS_90E1_0101,
    ctrl_ext10::CMD_CLS_90E1_0102,
    ctrl_ext10::CMD_CLS_90E1_0105,
    ctrl_ext10::CMD_CLS_90E1_0106,
    ctrl_ext10::CMD_CLS_90E1_0107,
    ctrl_ext10::CMD_CLS_90E1_0108,
    ctrl_ext10::CMD_CLS_90E6_0102,
    ctrl_ext10::CMD_CLS_90E7_0119,
    ctrl_ext10::CMD_CLS_90E7_C119,
    ctrl_ext10::CMD_CLS_90E8_0102,
    ctrl_ext10::CMD_CLS_90E8_0103,
    ctrl_ext10::CMD_CLS_90EC_0101,
    ctrl_ext10::CMD_CLS_90EC_0102,
    ctrl_ext10::CMD_CLS_90F1_0101,
    ctrl_ext10::CMD_CLS_90F1_0102,
    ctrl_ext10::CMD_CLS_90F1_0103,
    ctrl_ext10::CMD_CLS_90F1_0104,
    ctrl_ext10::CMD_CLS_90F1_0106,
    ctrl_ext10::CMD_CLS_90F1_0107,
    ctrl_ext10::CMD_CLS_A06F_0103,
    ctrl_ext10::CMD_CLS_A06F_0104,
    ctrl_ext10::CMD_CLS_A06F_0108,
    ctrl_ext10::CMD_CLS_A06F_0109,
    ctrl_ext10::CMD_CLS_A06F_0111,
    ctrl_ext10::CMD_CLS_A06F_0112,
    ctrl_ext10::CMD_CLS_A06F_0113,
    ctrl_ext10::CMD_CLS_A06F_0301,
    ctrl_ext10::CMD_CLS_A06F_0303,
    ctrl_ext10::CMD_CLS_A080_0103,
    ctrl_ext10::CMD_CLS_A080_0104,
    ctrl_ext10::CMD_CLS_A080_0301,
    ctrl_ext10::CMD_CLS_A080_0302,
    ctrl_ext10::CMD_CLS_A083_0101,
    ctrl_ext10::CMD_CLS_A083_0102,
    ctrl_ext10::CMD_CLS_A083_0103,
    ctrl_ext10::CMD_CLS_A083_0104,
    ctrl_ext10::CMD_CLS_A083_0105,
    ctrl_ext10::CMD_CLS_A083_0106,
    ctrl_ext10::CMD_CLS_A0BC_0101,
    ctrl_ext10::CMD_CLS_A0BC_0102,
    ctrl_ext10::CMD_CLS_A0BD_0101,
    ctrl_ext10::CMD_CLS_A0E0_0102,
    ctrl_ext10::CMD_CLS_A0E0_0105,
    ctrl_ext10::CMD_CLS_A0E0_0106,
    ctrl_ext10::CMD_CLS_A0E0_0107,
    ctrl_ext10::CMD_CLS_A0E0_0108,
    ctrl_ext10::CMD_CLS_A0E0_0109,
    ctrl_ext10::CMD_CLS_A0E1_0101,
    ctrl_ext10::CMD_CLS_A0E1_0103,
    ctrl_ext10::CMD_CLS_A0E1_0104,
    ctrl_ext10::CMD_CLS_A0E1_0105,
    ctrl_ext10::CMD_CLS_A0E1_0106,
    ctrl_ext10::CMD_CLS_A0E1_0108,
    ctrl_ext10::CMD_CLS_A0E1_0109,
    ctrl_ext10::CMD_CLS_A0E1_010A,
    ctrl_ext10::CMD_CLS_A0E1_010B,
    ctrl_ext10::CMD_CLS_A0E1_010C,
    ctrl_ext10::CMD_CLS_A0E1_0110,
    ctrl_ext10::CMD_CLS_B069_0105,
    ctrl_ext10::CMD_CLS_B069_0106,
    ctrl_ext10::CMD_CLS_B06F_010B,
    ctrl_ext10::CMD_CLS_B06F_010C,
    ctrl_ext10::CMD_CLS_B06F_010D,
    ctrl_ext10::CMD_CLS_B06F_010E,
    ctrl_ext10::CMD_CLS_B06F_010F,
    ctrl_ext10::CMD_CLS_B06F_0110,
    ctrl_ext10::CMD_CLS_B06F_0111,
    ctrl_ext10::CMD_CLS_B06F_0112,
    ctrl_ext10::CMD_CLS_C0E0_0101,
    ctrl_ext10::CMD_CLS_C0E0_0102,
    ctrl_ext10::CMD_CLS_C0E0_0103,
    ctrl_ext10::CMD_CLS_C0E1_0101,
    ctrl_ext10::CMD_CLS_C0E1_0103,
    ctrl_ext10::CMD_CLS_C0E1_0104,
    ctrl_ext10::CMD_CLS_C0E1_0105,
    ctrl_ext10::CMD_CLS_C0E1_0106,
    ctrl_ext10::CMD_CLS_C0E1_0108,
    ctrl_ext10::CMD_CLS_C0E1_0109,
    ctrl_ext10::CMD_CLS_C0E1_010A,
    ctrl_ext10::CMD_CLS_C0E1_010B,
    ctrl_ext10::CMD_CLS_C0E1_010C,
    ctrl_ext10::CMD_CLS_C365_0101,
    ctrl_ext10::CMD_CLS_C365_0102,
    ctrl_ext10::CMD_CLS_C365_0103,
    ctrl_ext10::CMD_CLS_C365_0104,
    ctrl_ext10::CMD_CLS_C365_0105,
    ctrl_ext10::CMD_CLS_C365_0106,
    ctrl_ext10::CMD_CLS_C365_0107,
    ctrl_ext10::CMD_CLS_C365_0108,
    ctrl_ext10::CMD_CLS_C365_0109,
    ctrl_ext10::CMD_CLS_C365_010B,
    ctrl_ext10::CMD_CLS_C369_0101,
    ctrl_ext10::CMD_CLS_C369_0102,
    ctrl_ext10::CMD_CLS_C369_0103,
    ctrl_ext10::CMD_CLS_C369_0104,
    ctrl_ext10::CMD_CLS_C36F_0109,
    ctrl_ext10::CMD_CLS_C36F_010A,
    ctrl_ext10::CMD_CLS_C36F_0301,
    ctrl_ext10::CMD_CLS_C370_0101,
    ctrl_ext10::CMD_CLS_C370_0102,
    ctrl_ext10::CMD_CLS_C370_0103,
    ctrl_ext10::CMD_CLS_C370_0104,
    ctrl_ext10::CMD_CLS_C370_0105,
    ctrl_ext10::CMD_CLS_C370_0201,
    ctrl_ext10::CMD_CLS_C370_0202,
    ctrl_ext10::CMD_CLS_C370_0602,
    ctrl_ext10::CMD_CLS_C370_0901,
    ctrl_ext10::CMD_CLS_C372_0101,
    ctrl_ext10::CMD_CLS_C372_0102,
    ctrl_ext10::CMD_CLS_C372_0103,
    ctrl_ext10::CMD_CLS_C372_0104,
    ctrl_ext10::CMD_CLS_C3E1_0106,
    ctrl_ext10::CMD_CLS_C56F_010B,
    ctrl_ext10::CMD_CLS_C56F_010C,
    ctrl_ext10::CMD_CLS_C56F_010D,
    ctrl_ext10::CMD_CLS_C56F_010E,
    ctrl_ext10::CMD_CLS_C637_0101,
    ctrl_ext10::CMD_CLS_C637_0102,
    ctrl_ext10::CMD_CLS_C637_0103,
    ctrl_ext10::CMD_CLS_C637_0104,
    ctrl_ext10::CMD_CLS_C637_0105,
    ctrl_ext10::CMD_CLS_C637_0106,
    ctrl_ext10::CMD_CLS_C637_01A9,
    ctrl_ext10::CMD_CLS_C637_01AA,
    ctrl_ext10::CMD_CLS_C638_0101,
    ctrl_ext10::CMD_CLS_C763_0103,
    ctrl_ext10::CMD_CLS_CB33_0104,
    ctrl_ext10::CMD_CLS_CB33_0105,
    ctrl_ext10::CMD_CLS_CB33_0106,
    ctrl_ext10::CMD_CLS_CB33_0107,
    ctrl_ext10::CMD_CLS_CB33_0109,
    ctrl_ext10::CMD_CLS_CB33_010A,
    ctrl_ext10::CMD_CLS_CB33_010B,
    ctrl_ext10::CMD_CLS_CB33_010C,
    ctrl_ext10::CMD_CLS_CBCA_0101,
    ctrl_ext10::CMD_CLS_CBCA_0102,
    ctrl_ext10::CMD_CLS_CBCA_0103,
    ctrl_ext10::CMD_CLS_CBCA_0104,
    ctrl_ext10::CMD_CLS_CBCB_0101,
    ctrl_ext10::CMD_CLS_CBCB_0102,
];

/// Workload commands on client, device, subdevice and BinaryApi objects without a body.
/// All 22 previously unavailable workload commands are now implemented.
pub static UNAVAILABLE: [(u32, u32, &str); 0] = [];

/// Number of byte entries behind 0x20808159 (GPU+0x6d66..=GPU+0x6d8e).
pub const BYTE_TABLE_ENTRIES: usize = 0x29;
/// `NV2080_MAX_SUBDEVICES`: the subdevice constructor refuses larger instance numbers.
pub const MAX_SUBDEVICES: u32 = 8;
pub const MAX_DEVICE_INSTANCE: u32 = 0x1f;

const DEVICE_FLAG_RETRY_PTE_ALLOC_IN_SYS: u32 = 0x4;
const DEVICE_FLAG_VASPACE_SIZE: u32 = 0x8;
const DEVICE_FLAG_RESTRICT_RANGE: u32 = 0x800;
/// `NV_DEVICE_ALLOCATION_FLAGS_MAP_PTE_AS_NEEDED` / `0x1000` (Stock 580.178.04 `_nv022268rm`
/// at `0x5d2175`: sets internal VA flag `0x4000` when the chip supports it; does not change
/// the 192-byte `0x0080_1806` VA caps reply, verified live on GM206GLM).
const DEVICE_FLAG_1000: u32 = 0x1000;
const DEVICE_FLAG_2000: u32 = 0x2000;
const DEVICE_FLAG_4000: u32 = 0x4000;

/// PCI BAR physical bases and sizes captured at probe time for `0x20801803`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciBars {
    pub bar0: u64,
    pub bar0_size: u64,
    pub bar1: u64,
    pub bar1_size: u64,
    pub bar2: u64,
    pub bar2_size: u64,
}

/// Active GPC and per-GPC TPC masks derived from GV100 PTOP (`0x22430`, `0x22434`) and
/// FUSE (`0x21c1c`, `0x21c38 + 4*gpc`) registers read at device open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrFloorsweeping {
    pub gpc_mask: u32,
    pub tpc_masks: [u32; 8],
}

impl GrFloorsweeping {
    /// The active GPCs, from the GPC count (`0x22430`) and the GPC fuses (`0x21c1c`).
    fn gpc_mask_from(count: u32, fuses: u32) -> u32 {
        ((1 << (count & 0x1f).min(6)) - 1) & !fuses
    }

    /// The active GPCs, from the same two words read from the GPU: `None` when one is a failed read.
    pub fn read_gpc_mask(count: u32, fuses: u32) -> Option<u32> {
        let failed = crate::gpu::bar0_poll::is_pri_fault_word;
        (!failed(count) && !failed(fuses)).then(|| Self::gpc_mask_from(count, fuses))
    }

    pub fn from_registers(words: &[u32; 9]) -> Self {
        let num_gpcs = (words[0] & 0x1f).min(6);
        let tpcs_per_gpc = (words[1] & 0x1f).min(31);
        let gpc_mask = Self::gpc_mask_from(words[0], words[2]);
        let full_tpc = if tpcs_per_gpc == 0 {
            0
        } else {
            (1u32 << tpcs_per_gpc) - 1
        };
        let mut tpc_masks = [0u32; 8];
        let mut logical = 0usize;
        for phys in 0..(num_gpcs as usize) {
            if gpc_mask & (1u32 << phys) != 0 {
                tpc_masks[logical] = full_tpc & !words[3 + phys];
                logical += 1;
            }
        }
        Self {
            gpc_mask,
            tpc_masks,
        }
    }

    /// [`Self::from_registers`] for words read from the GPU: `None` when a word that it uses is a failed
    /// read. The TPC words of GPCs that the chip does not have or that are fused off are not used
    /// (stock divergence SD-179).
    pub fn from_read(words: &[u32; 9]) -> Option<Self> {
        let failed = |index: usize| crate::gpu::bar0_poll::is_pri_fault_word(words[index]);
        let gpcs = (words[0] & 0x1f).min(6) as usize;
        let tpc_word_failed = |gpc: usize| words[2] >> gpc & 1 == 0 && failed(3 + gpc);
        if (0..3).any(failed) || (0..gpcs).any(tpc_word_failed) {
            return None;
        }
        Some(Self::from_registers(words))
    }

    /// TPC mask for a PHYSICAL GPC id, as the stock non-MIG path (`_nv041177rm`) reads it.
    /// `tpc_masks` is packed by logical index, so count the active GPCs below `phys`.
    /// A fused or out-of-range GPC gives 0.
    pub fn tpc_mask_of_physical_gpc(&self, phys: u32) -> u32 {
        if phys >= 32 || self.gpc_mask & (1u32 << phys) == 0 {
            return 0;
        }
        let logical = (self.gpc_mask & ((1u32 << phys) - 1)).count_ones() as usize;
        self.tpc_masks.get(logical).copied().unwrap_or(0)
    }
}

/// Board-specific framebuffer topology populated from GSP-RM or hardware discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbTopology {
    pub bus_width: u32,
    pub ram_type: u32,
    pub fbp_count: u32,
    pub fbp_mask: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_PARTITION_MASK` (`0x14`), the present-FBPA mask.
    /// `NV2080_CTRL_FB_INFO_INDEX_PARTITION_COUNT` (`0x4`) is its popcount.
    pub partition_mask: u32,
    pub ltc_count: u32,
    pub ltc_mask: u32,
    pub lts_count: u32,
    pub l2_size: u32,
    pub bank_swizzle_alignment: Option<u32>,
}

/// Hardware framebuffer, L2 cache, and DRAM bus geometry for pre-GSP GPUs
/// (`NV2080_CTRL_CMD_FB_GET_INFO_V2` indices `0xb`, `0xd`, `0x19`, `0x1a`, `0x1b`, `0x22`, `0x23`),
/// matching 580.178.04 (`_nv044749rm`, `_nv044750rm`, `_nv044759rm`, `_nv044799rm`, `_nv044800rm`,
/// `_nv044940rm`, `_nv044942rm`, `_nv044963rm`, `_nv044964rm`, `_nv045280rm`, `_nv045286rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbGeometry {
    /// `NV2080_CTRL_FB_INFO_INDEX_BUS_WIDTH` (`0xb`), in bits.
    pub bus_width: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_RAM_TYPE` (`0xd`, `NV2080_CTRL_FB_INFO_RAM_TYPE_*`).
    pub ram_type: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_FBP_COUNT` (`0x19`).
    pub fbp_count: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_FBP_MASK` (`0x1a`).
    pub fbp_mask: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_PARTITION_MASK` (`0x14`), the present-FBPA mask: what
    /// `_nv030402rm` returns, the complement of fuse `0xff000033` masked to
    /// `NV_PTOP_SCAL_NUM_FBPAS` bits. `NV2080_CTRL_FB_INFO_INDEX_PARTITION_COUNT`
    /// (`0x4`) is its popcount (`_nv045244rm`).
    pub partition_mask: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_L2CACHE_SIZE` (`0x1b`), in bytes.
    pub l2_cache_bytes: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_LTC_COUNT` (`0x22`).
    pub ltc_count: u32,
    /// `NV2080_CTRL_FB_INFO_INDEX_LTS_COUNT` (`0x23`).
    pub lts_count: u32,
    /// Active FBPA subpartition bitmask (`i * 2 + s` for non-floorswept FBPA `i`, excluding
    /// disabled second subpartitions from `NV_FUSE_STATUS_OPT_HALF_FBPA`).
    pub active_subp_mask: u32,
}

impl FbGeometry {
    /// BAR0 registers required by [`Self::from_registers`].
    pub const REGISTERS: [u32; 11] = [
        0x0002_2438, // [0] NV_PTOP_SCAL_NUM_FBPS
        0x0002_243c, // [1] NV_PTOP_SCAL_NUM_FBPAS
        0x0002_1d38, // [2] NV_FUSE_STATUS_OPT_FBP
        0x0002_1c14, // [3] NV_FUSE_STATUS_OPT_FBIO
        0x0002_1c00, // [4] NV_FUSE_STATUS_OPT_HALF_FBPA
        0x0012_006c, // [5] NV_PPRIV_MASTER_RING_ENUMERATE_RESULTS_L2 (active LTC count)
        0x0017_e480, // [6] NV_PLTCG_LTCS_LTSS_CBC_PARAM (slices/LTC in [31:28])
        0x0014_058c, // [7] NV_PLTCG_LTC0_LTS0_TSTG_INFO_1 (Pascal/Volta unicast)
        0x0017_e58c, // [8] NV_PLTCG_LTCS_LTSS_TSTG_INFO_1 (Pascal/Volta broadcast fallback)
        0x009a_0590, // [9] NV_PFB_FBPA_FBIO_BROADCAST (Pascal/Volta, _nv045584rm)
        0x0010_f590, // [10] NV_PFB_FBPA_FBIO_BROADCAST (Maxwell, _nv045583rm)
    ];

    /// Fallback GV100 (Tesla V100 HBM2) geometry used when hardware registers have not been read.
    pub const fn gv100_default() -> Self {
        Self {
            bus_width: 0x1000,
            ram_type: 0x0f,
            fbp_count: 8,
            fbp_mask: 0xff,
            partition_mask: 0xffff,
            l2_cache_bytes: 0x60_0000,
            ltc_count: 0x10,
            lts_count: 0x40,
            active_subp_mask: 0xffff_ffff,
        }
    }

    #[inline]
    const fn is_valid_fb_pri(v: u32) -> bool {
        (v >> 20) != 0xbad && v != u32::MAX
    }

    #[inline]
    fn pre_gsp_fb_arch(boot0: u32) -> Option<u32> {
        let arch = (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4;
        matches!(arch, 0x110 | 0x120 | 0x130 | 0x140).then_some(arch)
    }

    /// Decodes active FBPA subpartition mask (`i * 2 + s`), subpartition count, and FBIO partition
    /// mask (`NV_FUSE_STATUS_OPT_FBIO`) from `NV_PTOP_SCAL_NUM_FBPAS`, `NV_FUSE_STATUS_OPT_FBIO`,
    /// and `NV_FUSE_STATUS_OPT_HALF_FBPA`.
    fn decode_active_fbpa_subps(
        boot0: u32,
        num_fbpas_reg: u32,
        opt_fbio: u32,
        opt_half_fbpa: u32,
    ) -> Option<(u32, u32, u32)> {
        Self::pre_gsp_fb_arch(boot0)?;
        if !Self::is_valid_fb_pri(num_fbpas_reg)
            || !Self::is_valid_fb_pri(opt_fbio)
            || !Self::is_valid_fb_pri(opt_half_fbpa)
        {
            return None;
        }
        let num_fbpas = num_fbpas_reg & 0x1f;
        if num_fbpas == 0 || num_fbpas > 31 {
            return None;
        }
        let fbio_mask = (!opt_fbio) & ((1u32 << num_fbpas) - 1);
        if fbio_mask == 0 {
            return None;
        }
        let mut active_subpartitions = 0u32;
        let mut active_subp_mask = 0u32;
        for i in 0..num_fbpas {
            if (fbio_mask & (1u32 << i)) != 0 {
                if i >= 16 {
                    // Active FBPA indices >= 16 cannot be represented in the 32-bit
                    // subpartition completeness mask (`i * 2 + s`); fail closed.
                    return None;
                }
                let is_half = ((opt_half_fbpa >> i) & 1) != 0;
                active_subpartitions += if is_half { 1 } else { 2 };
                active_subp_mask |= 1u32 << (i * 2);
                if !is_half {
                    active_subp_mask |= 1u32 << (i * 2 + 1);
                }
            }
        }
        (active_subp_mask != 0).then_some((active_subp_mask, active_subpartitions, fbio_mask))
    }

    /// Decodes the active FBPA subpartition bitmask (`i * 2 + s`) directly from PTOP/FUSE
    /// registers, independent of full DRAM/L2 `FbGeometry` decoding.
    pub fn active_fbpa_subp_mask_from_fuses(
        boot0: u32,
        num_fbpas_reg: u32,
        opt_fbio: u32,
        opt_half_fbpa: u32,
    ) -> Option<u32> {
        Self::decode_active_fbpa_subps(boot0, num_fbpas_reg, opt_fbio, opt_half_fbpa)
            .map(|(mask, _, _)| mask)
    }

    /// Decodes live pre-GSP framebuffer, L2, and bus-width geometry from [`Self::REGISTERS`].
    /// Returns `None` if any required register reads as a PRI error (`0xbadxxxxx` / `0xffffffff`)
    /// or zero (e.g. before cold-POST Devinit completes).
    pub fn from_registers(boot0: u32, words: &[u32; Self::REGISTERS.len()]) -> Option<Self> {
        Self::decode(boot0, words).map(|(geometry, _)| geometry)
    }

    /// [`Self::from_registers`], and the words the result rests on (bit i for word i). The unicast L2 word
    /// (7) also counts as the broadcast word (8) that it goes before.
    pub fn decode(boot0: u32, words: &[u32; Self::REGISTERS.len()]) -> Option<(Self, u16)> {
        let arch = Self::pre_gsp_fb_arch(boot0)?;
        if !Self::is_valid_fb_pri(words[0]) || !Self::is_valid_fb_pri(words[2]) {
            return None;
        }
        let num_fbps = words[0] & 0x1f;
        if num_fbps == 0 || num_fbps > 16 {
            return None;
        }
        let fbp_mask = (!words[2]) & ((1u32 << num_fbps) - 1);
        let fbp_count = fbp_mask.count_ones();
        if fbp_count == 0 {
            return None;
        }
        let (active_subp_mask, active_subpartitions, fbio_mask) =
            Self::decode_active_fbpa_subps(boot0, words[1], words[3], words[4])?;
        let fbio_bc = if matches!(arch, 0x110 | 0x120) {
            words[10]
        } else {
            words[9]
        };
        if !Self::is_valid_fb_pri(fbio_bc) {
            return None;
        }
        let ram_type =
            crate::gpu::gddr5x_timings::DramType::from_fbio_ddr_mode((fbio_bc & 0x0f) as u8)
                .nv2080_ram_type();
        // A zero or unknown DDR_MODE (e.g. before cold-POST Devinit completes) is rejected
        // first, on every chip.
        if ram_type == 0 {
            return None;
        }
        // GP100 (arch 0x130, impl 0) is HBM2 on every board, but its FBIO broadcast reads
        // DDR_MODE 0xb (0x9a0590 = 0xd0b on two Tesla P100 PCIe 16 GB), which the table above
        // maps to HBM1; 580.178.04 answers NV2080_CTRL_FB_INFO_RAM_TYPE_HBM2 (0xf) there.
        let ram_type = if arch == 0x130 && ((boot0 >> 20) & 0xf) == 0 {
            0x0f
        } else {
            ram_type
        };
        // `_nv044799rm` / `_nv044800rm`: HBM1 (0xe) / HBM2 (0xf) = 128 bits per subpartition;
        // GDDR5 / GDDR5X / SDDR3 / etc. = 32 bits per subpartition.
        let bus_width = if ram_type == 0x0e || ram_type == 0x0f {
            active_subpartitions.saturating_mul(128)
        } else {
            active_subpartitions.saturating_mul(32)
        };
        if !Self::is_valid_fb_pri(words[5]) {
            return None;
        }
        let ltc_count = words[5] & 0x1f;
        if ltc_count == 0 {
            return None;
        }
        let fbio_word = if matches!(arch, 0x110 | 0x120) { 10 } else { 9 };
        let mut rests_on = 0x3f | 1u16 << fbio_word;
        if matches!(arch, 0x110 | 0x120) && Self::is_valid_fb_pri(words[6]) && (words[6] >> 28) != 0
        {
            rests_on |= 1 << 6;
        }
        let (lts_count, l2_cache_bytes) = if arch == 0x110 {
            // GM10x Maxwell 1 (`_nv044940rm` + `_nv044963rm`): 16 ways * 128 sets * 128 B = 256 KiB/slice.
            let slices_per_ltc = if Self::is_valid_fb_pri(words[6]) && (words[6] >> 28) != 0 {
                words[6] >> 28
            } else {
                4
            };
            let lts = ltc_count.saturating_mul(slices_per_ltc);
            (lts, lts.saturating_mul(256 * 1024))
        } else if arch == 0x120 {
            // GM20x Maxwell 2 (`_nv044940rm` + `_nv044964rm`): 16 ways * 64 sets * 128 B = 128 KiB/slice.
            let slices_per_ltc = if Self::is_valid_fb_pri(words[6]) && (words[6] >> 28) != 0 {
                words[6] >> 28
            } else {
                4
            };
            let lts = ltc_count.saturating_mul(slices_per_ltc);
            (lts, lts.saturating_mul(128 * 1024))
        } else {
            // Pascal / Volta (`_nv044942rm`): `TSTG_INFO_1` [20:16] = slices/LTC, [15:0] = KiB/slice.
            let tstg1_ok =
                |v: u32| Self::is_valid_fb_pri(v) && (v & 0xffff) != 0 && ((v >> 16) & 0x1f) != 0;
            let tstg1 = if tstg1_ok(words[7]) {
                rests_on |= 1 << 7 | 1 << 8;
                words[7]
            } else if tstg1_ok(words[8]) {
                rests_on |= 1 << 8;
                words[8]
            } else {
                return None;
            };
            let slices_per_ltc = (tstg1 >> 16) & 0x1f;
            let slice_size_kb = tstg1 & 0xffff;
            let lts = ltc_count.saturating_mul(slices_per_ltc);
            (lts, lts.saturating_mul(slice_size_kb).saturating_mul(1024))
        };
        if lts_count == 0 || l2_cache_bytes == 0 {
            return None;
        }
        let geometry = Self {
            bus_width,
            ram_type,
            fbp_count,
            fbp_mask,
            partition_mask: fbio_mask,
            l2_cache_bytes,
            ltc_count,
            lts_count,
            active_subp_mask,
        };
        Some((geometry, rests_on))
    }
}

/// Session-volatile BAR0 FBPA DRAM ECC counters and per-subpartition baselines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveEccState {
    pub dram_sbe: u64,
    pub dram_dbe: u64,
    pub per_fbpa_sbe: [u64; 16],
    pub per_fbpa_dbe: [u64; 16],
    pub per_subp_sbe: [[u64; 2]; 16],
    pub per_subp_dbe: [[u64; 2]; 16],
    pub base_subp_sbe: [[u64; 2]; 16],
    pub base_subp_dbe: [[u64; 2]; 16],
    pub established_subp_mask: u32,
    pub valid_subp_mask: u32,
    pub valid: bool,
}

impl Default for LiveEccState {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveEccState {
    pub const EMPTY: Self = Self {
        dram_sbe: 0,
        dram_dbe: 0,
        per_fbpa_sbe: [0; 16],
        per_fbpa_dbe: [0; 16],
        per_subp_sbe: [[0; 2]; 16],
        per_subp_dbe: [[0; 2]; 16],
        base_subp_sbe: [[0; 2]; 16],
        base_subp_dbe: [[0; 2]; 16],
        established_subp_mask: 0,
        valid_subp_mask: 0,
        valid: false,
    };

    pub fn new() -> Self {
        Self {
            dram_sbe: 0,
            dram_dbe: 0,
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            per_fbpa_sbe: [core::hint::black_box(0); 16],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            per_fbpa_dbe: [core::hint::black_box(0); 16],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            per_subp_sbe: [[core::hint::black_box(0); 2]; 16],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            per_subp_dbe: [[core::hint::black_box(0); 2]; 16],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            base_subp_sbe: [[core::hint::black_box(0); 2]; 16],
            // hygiene-allow: black_box (prevent LLVM memset/memcpy lowering in forbid(unsafe_code) core)
            base_subp_dbe: [[core::hint::black_box(0); 2]; 16],
            established_subp_mask: 0,
            valid_subp_mask: 0,
            valid: false,
        }
    }
}

struct LiveEccOutputs<'a> {
    per_subp_sbe: &'a mut [[u64; 2]; 16],
    per_subp_dbe: &'a mut [[u64; 2]; 16],
    per_fbpa_sbe: &'a mut [u64; 16],
    per_fbpa_dbe: &'a mut [u64; 16],
    dram_sbe: &'a mut u64,
    dram_dbe: &'a mut u64,
    valid_subp_mask: &'a mut u32,
}

impl LiveEccState {
    #[inline(never)]
    fn publish_subpartition_outputs(
        out: LiveEccOutputs<'_>,
        effective_valid: u32,
        mut read_subp: impl FnMut(usize, usize, u32, u64, u64) -> (u64, u64),
    ) -> (u64, u64) {
        let mut total_sbe = 0u64;
        let mut total_dbe = 0u64;
        let mut i = 0usize;
        while i < 16 {
            let mut part_sbe = 0u64;
            let mut part_dbe = 0u64;
            let mut s = 0usize;
            while s < 2 {
                let bit = 1u32 << (i * 2 + s);
                if (effective_valid & bit) != 0 {
                    let prev_s = out.per_subp_sbe[i][s];
                    let prev_d = out.per_subp_dbe[i][s];
                    let (subp_s, subp_d) = read_subp(i, s, bit, prev_s, prev_d);
                    out.per_subp_sbe[i][s] = subp_s;
                    out.per_subp_dbe[i][s] = subp_d;
                }
                // While a subpartition cannot be read, keep its last published counts so
                // partition and device totals do not drop transiently (matching #2567/#2575).
                part_sbe = part_sbe.saturating_add(out.per_subp_sbe[i][s]);
                part_dbe = part_dbe.saturating_add(out.per_subp_dbe[i][s]);
                s += 1;
            }
            out.per_fbpa_sbe[i] = part_sbe;
            out.per_fbpa_dbe[i] = part_dbe;
            total_sbe = total_sbe.saturating_add(part_sbe);
            total_dbe = total_dbe.saturating_add(part_dbe);
            i += 1;
        }
        *out.dram_sbe = total_sbe;
        *out.dram_dbe = total_dbe;
        *out.valid_subp_mask = effective_valid;
        (total_sbe, total_dbe)
    }

    fn normalize_expected_subp_mask(expected_subp_mask: u32) -> u32 {
        if expected_subp_mask == 0 {
            u32::MAX
        } else {
            expected_subp_mask
        }
    }

    fn has_all_expected_subps(expected_subp_mask: u32, effective_valid: u32) -> bool {
        effective_valid != 0
            && (expected_subp_mask == 0 || (expected_subp_mask & !effective_valid) == 0)
    }

    /// Updates volatile per-subpartition and aggregate ECC deltas from a BAR0 snapshot.
    /// Known-inactive (`expected_subp_mask` bit `0`) and unreadable (`snap.valid_subp_mask` bit `0`)
    /// subpartitions never initialize/reset baselines; unreadable established subpartitions keep
    /// their last published counts so totals do not drop transiently. If no active subpartition is
    /// valid, any expected active subpartition is missing, or any previously established active
    /// subpartition failed in this poll, `self.valid` becomes `false`.
    pub fn update_from_snapshot(
        &mut self,
        snap: &crate::gpu::hbm_clock::FbpaEccSnapshot,
        expected_subp_mask: u32,
    ) {
        let active_subps = Self::normalize_expected_subp_mask(expected_subp_mask);
        self.reconcile_expected_mask(expected_subp_mask);
        let effective_valid = snap.valid_subp_mask & active_subps;
        let out = LiveEccOutputs {
            per_subp_sbe: &mut self.per_subp_sbe,
            per_subp_dbe: &mut self.per_subp_dbe,
            per_fbpa_sbe: &mut self.per_fbpa_sbe,
            per_fbpa_dbe: &mut self.per_fbpa_dbe,
            dram_sbe: &mut self.dram_sbe,
            dram_dbe: &mut self.dram_dbe,
            valid_subp_mask: &mut self.valid_subp_mask,
        };
        let established = &mut self.established_subp_mask;
        let base_sbe = &mut self.base_subp_sbe;
        let base_dbe = &mut self.base_subp_dbe;
        let _ = Self::publish_subpartition_outputs(
            out,
            effective_valid,
            |i, s, bit, prev_s, prev_d| {
                let raw_s = snap.per_subp_sbe[i][s];
                let raw_d = snap.per_subp_dbe[i][s];
                if (*established & bit) == 0 {
                    base_sbe[i][s] = raw_s;
                    base_dbe[i][s] = raw_d;
                    *established |= bit;
                    (0, 0)
                } else {
                    // When the hardware count falls (external clear or second 32-bit overflow,
                    // SD-120), keep the published count or drop to `raw` if smaller so old
                    // pre-start errors are never published.
                    if raw_s < base_sbe[i][s].saturating_add(prev_s) {
                        base_sbe[i][s] = raw_s.saturating_sub(prev_s);
                    }
                    if raw_d < base_dbe[i][s].saturating_add(prev_d) {
                        base_dbe[i][s] = raw_d.saturating_sub(prev_d);
                    }
                    (raw_s - base_sbe[i][s], raw_d - base_dbe[i][s])
                }
            },
        );
        self.established_subp_mask &= active_subps;
        self.valid = Self::has_all_expected_subps(expected_subp_mask, effective_valid)
            && ((self.established_subp_mask & active_subps) & !effective_valid) == 0;
    }

    /// Prunes established subpartition bits and baselines outside `expected_subp_mask` when a
    /// previously unknown mask narrows after initial snapshots, and recomputes `per_fbpa_*` and
    /// `dram_*` totals from the remaining subpartitions.
    #[inline(never)]
    pub fn reconcile_expected_mask(&mut self, expected_subp_mask: u32) {
        if expected_subp_mask == 0 {
            return;
        }
        self.established_subp_mask &= expected_subp_mask;
        self.valid_subp_mask &= expected_subp_mask;
        let mut dram_sbe = 0u64;
        let mut dram_dbe = 0u64;
        let mut i = 0usize;
        while i < 16 {
            let mut s = 0usize;
            while s < 2 {
                let bit = 1u32 << (i * 2 + s);
                if (expected_subp_mask & bit) == 0 {
                    self.per_subp_sbe[i][s] = 0;
                    self.per_subp_dbe[i][s] = 0;
                    self.base_subp_sbe[i][s] = 0;
                    self.base_subp_dbe[i][s] = 0;
                }
                s += 1;
            }
            let part_sbe = self.per_subp_sbe[i][0].saturating_add(self.per_subp_sbe[i][1]);
            let part_dbe = self.per_subp_dbe[i][0].saturating_add(self.per_subp_dbe[i][1]);
            self.per_fbpa_sbe[i] = part_sbe;
            self.per_fbpa_dbe[i] = part_dbe;
            dram_sbe = dram_sbe.saturating_add(part_sbe);
            dram_dbe = dram_dbe.saturating_add(part_dbe);
            i += 1;
        }
        self.dram_sbe = dram_sbe;
        self.dram_dbe = dram_dbe;
        self.valid = Self::has_all_expected_subps(expected_subp_mask, self.valid_subp_mask);
    }

    /// Clears live BAR0 FBPA DRAM ECC telemetry and baselines on teardown.
    #[inline(never)]
    pub fn clear(&mut self) {
        let mut i = 0usize;
        while i < 16 {
            self.per_fbpa_sbe[i] = 0;
            self.per_fbpa_dbe[i] = 0;
            let mut s = 0usize;
            while s < 2 {
                self.per_subp_sbe[i][s] = 0;
                self.per_subp_dbe[i][s] = 0;
                self.base_subp_sbe[i][s] = 0;
                self.base_subp_dbe[i][s] = 0;
                s += 1;
            }
            i += 1;
        }
        self.dram_sbe = 0;
        self.dram_dbe = 0;
        self.established_subp_mask = 0;
        self.valid_subp_mask = 0;
        self.valid = false;
    }

    /// Copies the published volatile outputs from `src` without `memcpy`, filtering to active
    /// `expected_subp_mask` bits and enforcing completeness against floorswept partitions.
    #[inline(never)]
    pub fn copy_outputs_from(&mut self, src: &Self, expected_subp_mask: u32) {
        let active_subps = Self::normalize_expected_subp_mask(expected_subp_mask);
        self.reconcile_expected_mask(expected_subp_mask);
        let effective_valid = src.valid_subp_mask & active_subps;
        let copy_mask = (src.valid_subp_mask | src.established_subp_mask) & active_subps;
        let out = LiveEccOutputs {
            per_subp_sbe: &mut self.per_subp_sbe,
            per_subp_dbe: &mut self.per_subp_dbe,
            per_fbpa_sbe: &mut self.per_fbpa_sbe,
            per_fbpa_dbe: &mut self.per_fbpa_dbe,
            dram_sbe: &mut self.dram_sbe,
            dram_dbe: &mut self.dram_dbe,
            valid_subp_mask: &mut self.valid_subp_mask,
        };
        let _ = Self::publish_subpartition_outputs(out, copy_mask, |i, s, _, _, _| {
            (src.per_subp_sbe[i][s], src.per_subp_dbe[i][s])
        });
        self.valid_subp_mask = effective_valid;
        self.valid = src.valid && Self::has_all_expected_subps(expected_subp_mask, effective_valid);
    }
}

/// What the original's probe and attach leave in the GPU object for the commands above.
/// The register-derived fields are named with the routine that fills them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuFacts {
    /// GPU+0xde0: PMC_BOOT_0 (BAR0 0x0), read by the attach.
    pub boot0: u32,
    /// GPU+0xcec: PCI device and vendor id, `_nv030601rm` from BAR0 0x88000.
    pub pci_device_id: u32,
    /// GPU+0xcf4: PCI subsystem and subsystem vendor id, from BAR0 0x8802c.
    pub pci_subsystem_id: u32,
    /// GPU+0xcf8: PCI revision, low byte of BAR0 0x88008.
    pub pci_revision: u32,
    /// BAR0 0x21510 bit 0, the VGX branding fuse of Maxwell, Pascal and GV100 (`_nv030821rm`,
    /// fuse id `0xff000021`): GPU+0x541d. Unknown or unreadable is false.
    pub is_vgx: bool,
    /// The attach has read the VGX branding fuse, so a false `is_vgx` is a clear fuse.
    pub vgx_fuse_read: bool,
    /// `gpu_attach_registers` has been called at least once (even if some fuse reads faulted).
    pub attach_regs_attempted: bool,
    /// BAR0 0x21610 (fuse id `0xff000026`) and 0x22408 as the attach of a pre-GSP GPU with NVENC read them.
    pub nvenc_caps_words: Option<[u32; 2]>,
    /// The BIT `'B'` v2 video capability flags (`+0x0c`) of a pre-GSP GPU with NVENC or NVDEC
    /// (`nvml_ctrl::read_prom_nvenc_flags`, `_nv037435rm`).
    pub vbios_nvenc_flags: Option<u32>,
    /// A PROM read of those bits failed and none has given them since: the next open reads again.
    pub vbios_nvenc_flags_failed: bool,
    /// Bit i: attach register i came unread the last time that it was asked for, and the chip takes a value
    /// from it. The next open reads it again (`lacks_attach_register`).
    pub attach_unread: u64,
    /// The words that the `Loaded` copy-engine map was made from (`CeMapping::words_read`).
    pub ce_words: u32,
    /// The words that `fb_geo` rests on (`FbGeometry::decode`).
    pub fb_words: u16,
    /// The answer of `0x00800294`, from the branding registers (`brand_caps::from_attach`).
    pub brand_caps: u32,
    /// PCI class code (base class, sub class, programming interface; config dword 8 >> 8) as the
    /// PCI probe saw it. 0 until the probe supplies it.
    pub pci_class: u32,
    /// BAR0 0x1373a0 and 0x21c04 as the attach-time fuse query of the display engines read
    /// them; `None` while the driver has not read them from the GPU.
    pub display_fuse: Option<DisplayFuse>,
    /// Whether the missing-engine sweep of PreInit has been applied to the class database.
    pub swept: bool,
    /// The copy-engine topology (`providers::kernel_ce`).
    pub ce: CeState,
    /// GP104 copy engines discovered from the live P4 FIFO table.
    pub gp104_topology: Option<kernel_ce::Gp104Topology>,
    /// GR0's partner copy engine of each runqueue, from a GV100's live FIFO table
    /// (`mmu::engine_discovery::gr_copy_partners`).
    pub gv100_gr_partners: Option<[u32; 2]>,
    /// The framebuffer range the physical memory allocator manages, once the memory
    /// manager's heap exists (`rmapi::memory`); `None` leaves video memory unavailable.
    pub video: Option<VideoRegion>,
    /// Effective total framebuffer size in bytes after any `vram_limit_mb` / `vram_limit_mb_map`
    /// clamp (0 if not explicitly supplied, falling back to `video` + 512 MiB).
    pub vram_total_bytes: u64,
    /// PCI BAR bases and sizes from probe (`0x20801803`).
    pub bars: Option<PciBars>,
    /// Board-specific FB topology from GSP-RM or hardware registers (`0x20801303`).
    pub fb_topology: Option<FbTopology>,
    /// GV100 GPC/TPC floorsweeping masks read at attach (`0x2080122a`, `0x2080122b`, `0x20803801`).
    pub gr_fs: Option<GrFloorsweeping>,
    /// The active GPCs, from the last good read of `0x22430` and `0x21c1c`. Unlike `gr_fs` it does not need
    /// the TPC words: the clock tables of the Tesla P40 and P4 use only this mask.
    pub gpc_mask: Option<u32>,
    /// Pascal: the PES masks the SMs are numbered from (`gpu::pascal_sm_order`); `0x2080120f` and
    /// `0x2080121b` answer that order. The runtime of a GP100 reads them at activation. `None`
    /// without a runtime, and on every other chip.
    pub gr_pes: Option<crate::gpu::pascal_sm_order::PesMasks>,
    /// The loaded GV100 runtime has published KernelGraphics static information.
    pub gv100_gr_static_info_loaded: bool,
    /// Pending node finalization after runtime-recovery engine retirement (`check_pci_runtime_recovery`).
    pub pending_runtime_node_finalize: bool,
    /// Pre-GSP framebuffer, L2 cache, and DRAM bus geometry read from BAR0 (`0x20801301`/`0x20801303`).
    pub fb_geo: Option<FbGeometry>,
    /// L2 layout of each partition, read at activation (`0x20801328`).
    pub l2_layout: Option<super::l2_layout::L2Layout>,
    /// Hardware FBPA/L2 ECC enabled state from `ecc_control_register()` bit 0
    /// (`0x9a_0470` on GP102 per `_nv044321rm`, `0x9a_050c` on other chips),
    /// as reported to RMAPI/NVML (the `disable_ecc=1` override clears this reported bit).
    pub ecc_enabled: bool,
    /// Whether `ecc_enabled` has received a valid non-PRI reading of `ecc_control_register()`
    /// (stock divergence SD-237).
    pub ecc_enabled_known: bool,
    /// Unmodified hardware reading of `ecc_control_register()` bit 0 before any `disable_ecc=1`
    /// reporting override; `None` while unknown. Only `Some(false)` lets the `0xc0e1`
    /// fault-address controls skip live ECC count checks.
    pub ecc_raw_enabled: Option<bool>,
    /// Set when the module was loaded with `disable_ecc=1`: suppresses RMAPI `CMD_GPU_ECC_STATUS`
    /// reporting without altering hardware `ecc_enabled` used by retired-page selection and UVM.
    pub ecc_report_disabled: bool,
    /// GV100 / GP102: ECC on or off for all units, read at activation
    /// (`nvml_ctrl::read_gv100_ecc_units` or `nvml_ctrl::read_gp102_ecc_units`);
    /// `None` when unknown, mixed or with `disable_ecc=1`. Only `ecc_units_enabled` uses it.
    pub gv100_ecc_units: Option<bool>,
    /// The answer to `0x20800133` from `nvml_ctrl::read_ecc_modes`; `None` when not read, then `ecc_enabled` answers.
    /// `0x20800157` takes its status from here too.
    pub ecc_modes: Option<crate::rmapi::nvml_ctrl::EccModes>,
    /// Active GV100 NVLink link bitmask from `NV_PNVL_LINK_STATE` (`0xa10000 + 0x8000 * i`,
    /// bits `[7:0] == 3` ACTIVE). 0 on single-GPU VFIO / PCIe; 0x3f on 8-GPU SXM2 NVLink.
    pub active_nvlink_mask: u32,
    /// Per-link live GV100 NVLink 2.0 topology (`active`, `remote_gpu_id`, `remote_link`).
    pub nvlink_links: [crate::gpu::nvlink::NvlinkLiveLinkInfo; 6],
    /// GPU core temperature in whole degrees Celsius, 0 when unknown
    /// (`thermal_power::die_temperature_celsius`).
    pub temp_celsius: i32,
    /// True once [`Self::set_temp_celsius`] recorded a valid reading (disambiguates live 0 °C
    /// from unknown 0).
    pub temp_celsius_known: bool,
    /// Temperature of the hottest HBM2 stack of a GV100, `None` when unknown (`hbm_temperature`).
    pub hbm_celsius: Option<u8>,
    pub gv100_hotspot: Option<crate::gpu::thermal_power::NvTemp>,
    /// `gpu+0x915` (GPU initialized / attached on hardware, used by `0x208001b2` `_nv057839rm`).
    pub gpu_initialized: bool,
    /// Hardware SHA-1 GPU UUID computed from `0x2125c..0x21274` + `0x0` + `0xa00` (`_nv048788rm`)
    /// or populated from GSP-RM static config.
    pub uuid: [u8; 16],
    /// Marketing GPU name populated from GSP-RM static config (NUL-terminated ASCII).
    pub gpu_name: [u8; 64],
    /// The InfoROM that activation read out of the board's flash file system
    /// (`gpu::gp100_inforom`): a Pascal board whose VBIOS `RI` record locates it, the Tesla P100
    /// PCIe 16 GB and GV100, where a scan finds it. `None` elsewhere or when no file system was
    /// found, which keeps the other InfoROM answers. The object lives in a per-GPU static of the
    /// kernel crate; the facts only hold the reference.
    pub gp100_inforom: Option<&'static crate::gpu::gp100_inforom::Gp100InfoRom>,
    /// Live VBIOS revision from PROM BIT `'B'` (`BIOSDATA`) token (e.g. `0x8800_8000` + `0x01`).
    pub bios_version: u32,
    pub bios_oem_version: u8,
    /// Activation has tried the PROM read of `bios_version` (whatever its result). Until then
    /// the two fields above hold the registration seed, not this board's values.
    pub bios_version_read: bool,
    /// Per-board P0 / Boost clock ratings parsed from PROM VBIOS (`BIT 'C'` + `BIT 'P'`).
    pub vbios_clocks: Option<crate::rmapi::nvml_ctrl::VbiosP0Clocks>,
    pub gv100_nvlink_caps: Option<crate::gpu::nvlink_gv100::Gv100NvlinkCaps>,
    /// Cached Tesla P40/P4 clocks or GV100 P-state rows.
    pub vbios_tesla_clocks: Option<&'static crate::rmapi::nvml_ctrl::VbiosTeslaClocks>,
    /// Live `NV_THERM` threshold registers (`0x20054`, `0x204a0`, `0x2070c`, `0x20714`, `0x20718`)
    /// read after Devinit on Pascal/Volta (`0x20808540`/`0x20808546`); `None` falls back to board
    /// constants on `0x20808546` and `NOT_SUPPORTED` on `0x20808540`.
    pub thermal_event_regs: Option<crate::rmapi::nvml_ctrl::ThermalEventRegs>,
    /// Verified Pascal `(temp1_max_mc, temp1_crit_mc)` hwmon limits retained across early
    /// first-open / hwmon-slot registration races, cleared on runtime deactivation.
    pub pascal_hwmon_limits: Option<(i32, i32)>,
    /// The same on Maxwell. `None`: not read, or no engine; `0x20808540`/`0x20808546` then have no
    /// answer.
    pub maxwell_thermal_limits: Option<super::maxwell_therm::MaxwellThermalLimits>,
    /// The VBIOS PERF TEST SPEC record (`nvml_ctrl::read_prom_perf_test_spec`) that
    /// `0x2080a034` returns; `None` keeps the zero fields.
    pub perf_test_spec: Option<crate::rmapi::nvml_ctrl::PerfTestSpec>,
    /// The final VBIOS load record (OBJVBIOS+0xfdc..+0x124c) that `0x2080880a` returns, kept when
    /// this GPU's acquisition ran stock's source sequence (`rom_acquire`). `None`: no such
    /// acquisition ran, and the control keeps its zero reply (stock divergence SD-167).
    pub vbios_load_record: Option<crate::gpu::rom_acquire::LoadRecord>,
    /// The VBIOS ECC gate (OBJVBIOS+0x2c2 / +0x53c bit 0 in 580.178.04): `Some(bit)` from
    /// PROM BIT `'i'` v2 data byte `0x43` (`nvml_ctrl::read_prom_vbios_ecc_capable`), `None`
    /// where stock leaves the gate unset or it was not read. `Some(false)` makes
    /// `0x2080012f` answer `NV_ERR_NOT_SUPPORTED`, and `0x20800157` when `ecc_modes` is `None`.
    /// Every activation reads it: GV100, Maxwell and Pascal (`read_vbios_facts`), and boards with
    /// GSP-RM (`apply_ga10x_vbios_facts`).
    pub vbios_ecc_capable: Option<bool>,
    /// VBIOS Thermal Device Table 1.0 (`BIT 'P'` v2 slot `0x14`) used to serve `0x20808536`
    /// on non-GP100/non-GV100 boards; `None` falls back to the GV100 thermal device table.
    pub vbios_thermal_device: Option<&'static crate::rmapi::nvml_ctrl::VbiosThermalDevice>,
    pub vbios_thermal_policy:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosThermalPolicy>>,
    /// Decoded VBIOS Thermal Channel Table (`BIT 'P'` v2 slot `0x48`), `None` when not read or
    /// unsupported so GV100 keeps its prior reply.
    pub vbios_thermal_channel: Option<
        crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosThermalChannel>,
    >,
    /// VBIOS Voltage Device Table 1.0 (`BIT 'P'` slot `0x6c`) for `0x2080b205`.
    pub vbios_volt_devices:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosVoltDevices>>,
    /// Decoded VBIOS Power Topology Table 2.0 (`BIT 'P'` v2 slot `0x3c`), `None` when not read or
    /// unsupported so GV100 keeps its prior reply.
    pub vbios_pwr_topology:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosPowerTopology>>,
    /// Decoded VBIOS Power Policy Table (`BIT 'P'` slot `0x2c`), `None` when not read or refused.
    pub vbios_pwr_policy: Option<
        crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosPwrPolicyTable>,
    >,
    /// Decoded VBIOS Voltage Policy Table 1.0 (`BIT 'P'` v2 slot `0x70`) for `0x2080b209`;
    /// `None` keeps `NOT_SUPPORTED`.
    pub vbios_volt_policies:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosVoltPolicies>>,
    /// Decoded VBIOS Voltage Rail Table 1.0 (`BIT 'P'` v2 slot `0x68`) for `0x2080b201`;
    /// `None` keeps `NOT_SUPPORTED`.
    pub vbios_volt_rails:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosVoltRails>>,
    /// Tesla P100 PCIe 16 GB (10de:15f8), GP102 and GP104 (the name is historical): the GPU
    /// PDI from the fuse words at
    /// `pdi_fuse_offsets` (`gp100_pdi_from_fuses`), read by the Maxwell/Pascal activation.
    /// `None` elsewhere or when not read: `0x20800102` then answers `NOT_SUPPORTED` for the PDI.
    pub gp100_pdi: Option<u64>,
    /// Tesla P100 PCIe 16 GB (10de:15f8) only: the chip SKU from the VBIOS (BIT `'i'` data +
    /// 0x30, `nvml_ctrl::read_prom_chip_sku`), NUL-terminated; all zero while unknown.
    pub vbios_chip_sku: [u8; 4],
    /// Maxwell to GV100: the answer of `0x2080a084` (`nvml_ctrl::read_prom_boost_caps`). `None`
    /// elsewhere or when not read (stock divergence SD-137).
    pub vbios_boost_caps: Option<u32>,
    /// GM107: the maximum clocks (`nvml_ctrl::read_prom_max_clocks`), for the replies only. `None`
    /// elsewhere or when not read: the replies then keep the boost clock and a constant.
    pub vbios_max_clocks: Option<crate::rmapi::nvml_ctrl::MaxClocks>,
    /// GM107: the clock tables of the VBIOS (`nvml_ctrl::read_prom_gm107_clocks`). With them all the
    /// clock table controls answer in stock's form; `None` elsewhere or when a table was not read, and
    /// all of them then keep the older form (stock divergence SD-157).
    pub vbios_gm107_clocks:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::gm107_clocks::Gm107Clocks>>,
    /// GM107 and GP102..GP108: the VBIOS names no virtual P-state for NVML's "Max Customer Boost"
    /// (`nvml_ctrl::read_prom_no_customer_boost`). `false` elsewhere or when not read.
    pub vbios_no_customer_boost: bool,
    /// GM107: word `+0x0c` of `0x2080a080` (`nvml_ctrl::read_prom_perf_points`). `None`
    /// elsewhere or when not read: the reply then keeps the GV100 word.
    pub vbios_perf_points: Option<u32>,
    /// Pascal and GV100: whether the VBIOS gives Perf a virtual P-state
    /// (`nvml_ctrl::read_prom_has_vpstates`), which decides `0x20800a45`. `None` elsewhere or when not
    /// read: the control then keeps its fixed reply (stock divergence SD-246).
    pub vbios_has_vpstates: Option<bool>,
    /// Maxwell/Pascal/GV100: the event mask of `0x20808542` (`nvml_ctrl::pre_gsp_thermal_events`),
    /// with fallback to `PASCAL_THERMAL_EVENTS` on Pascal and the GV100 mask elsewhere.
    pub thermal_events: Option<u32>,
    /// GM107: stock's public video clock is SYS2CLK (`maxwell_clock::gm107_video_is_sys2clk`),
    /// read when the GPU is activated. `0x20809004` then answers NVDCLK with the SYS clock
    /// (stock divergence SD-140).
    pub gm107_video_is_sys2clk: bool,
    /// Live clock frequencies (kHz), GPU utilization (%), and board power (mW) refreshed at 1 Hz.
    pub live_gpc_khz: u32,
    pub live_xbar_khz: u32,
    pub live_sys_khz: u32,
    pub live_nvd_khz: u32,
    pub live_mclk_khz: u32,
    /// Validity of the live memory-clock read, kept with the facts for this GPU.
    pub mclk_state: crate::gpu::telemetry_validity::State,
    /// True once `live_mclk_khz` has been populated from a successful live hardware sample.
    pub live_mclk_observed: bool,
    /// True while the idle P-state governor is holding a P8 low-power state (`<= 555 MHz`).
    pub live_pstate_low_power: bool,
    /// Why the runtime worker holds the GPC clock below its target
    /// (`thermal_power::CLOCK_REASON_*`); 0 without a worker.
    pub clock_reasons: u32,
    /// Time for which the power limit held the GPC clock below the rated clock, in ns, since the
    /// runtime worker started.
    pub power_cap_time_ns: u64,
    /// Cumulative board energy in millijoules integrated from the runtime worker's power readings
    /// since the current worker started (`stock divergence SD-3278`).
    pub live_energy_mj: u64,
    pub live_power_mw: u32,
    /// The sensor inputs that `live_power_mw` was made from, when the CPU read them.
    pub live_power_inputs: Option<crate::rmapi::nvml_ctrl::PowerInputs>,
    pub power_limit_mw: u32,
    /// Accepted operator power-limit request in mW; 0 means no override (including RMAPI
    /// reset-to-default). Kept separate from `power_limit_mw` (effective, envelope-clamped)
    /// so a temporary fallback envelope can constrain the cap without erasing the request.
    pub power_limit_request_mw: u32,
    /// User-configured GV100 GPC locked clock range (`0x2080e0af`, `nvidia-smi -lgc` / `-rgc`).
    pub locked_gpc_range: crate::gpu::gv100_p0_boost::LockedGpcRange,
    /// Board power policy envelope `(min, default, max)` parsed from VBIOS `PWR_POLICY`
    /// (BIT `'P'` slot `0x2c`, `tgpPolicyIdx`), when available; overrides the static
    /// PCI-ID fallback in `nvml_ctrl::pwr_limits_for_board`.
    pub vbios_pwr_limits: Option<crate::rmapi::nvml_ctrl::PwrLimits>,
    /// The VBIOS has no total GPU power policy (its index is 0xff) and `vbios_pwr_limits` comes
    /// from the next one that NVML reads.
    pub vbios_pwr_limits_not_tgp: bool,
    /// The VBIOS of a Maxwell or Pascal GPU was read and names no board power limit. `false`
    /// when a read failed: [`Self::pwr_limits`] then gives the fallback limits.
    pub vbios_no_pwr_limit: bool,
    /// VBIOS-discovered TI INA3221 board power monitor coordinates (`BIT 'P'` `+0x28` + DCB),
    /// used for live pre-GSP board power telemetry.
    pub vbios_ina3221: Option<crate::rmapi::nvml_ctrl::VbiosIna3221>,
    /// VBIOS Power Sensors Table 2.0 (`BIT 'P'` `+0x28`) decoded for `0x2080a610`.
    pub vbios_pwr_devices:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosPwrDevices>>,
    /// VBIOS Power Equation Table 1.0/2.0 (`BIT 'P'` `+0x40`) decoded for `0x2080a616`.
    pub vbios_pwr_equations:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosPwrEquations>>,
    pub live_gpu_util_pct: u32,
    pub live_mem_util_pct: u32,
    /// Encoder and decoder utilisation of the GV100 idle counters.
    pub live_video_util: crate::gpu::pmu_pmgr::VideoUtil,
    /// Core voltage in uV for hwmon; 0 = no reading.
    pub live_volt_uv: u32,
    /// VBIOS Voltage Device Table 5.0 PWM regulator parameters (`BIT 'P'` slot `0x0c`),
    /// used on pre-GSP GPUs to compute live core voltage from `NV_THERM_VID0_PWM`/`VID1_PWM`.
    pub vbios_volt_pwm: Option<crate::rmapi::nvml_ctrl::VbiosVoltPwmV50>,
    /// [`crate::rmapi::nvml_ctrl::try_read_prom_gm107_gpc_volt_flag`]; `None` on other chips too.
    pub vbios_gm107_gpc_volt: Option<bool>,
    /// Whether stock 580.178.04 builds its VOLT 3.x rail, device and policy groups from this
    /// VBIOS ([`crate::rmapi::nvml_ctrl::read_prom_vbios_volt3x_built`]); `None` when not
    /// read or not modelled. Decides the `0x20802605` reply.
    pub vbios_volt3x_built: Option<bool>,
    /// Active VOLT 3.x Voltage Rail Table 1.0 mask (`BIT 'P'` v2 slot `0x68`,
    /// [`crate::rmapi::nvml_ctrl::try_read_prom_vbios_volt_rail_mask`]) for `0x2080b213`.
    pub vbios_volt_rail_mask: Option<u32>,
    /// The `0x20802605` reply of the legacy volt load
    /// ([`crate::rmapi::nvml_ctrl::read_prom_volt_legacy_block`]), read only when
    /// `vbios_volt3x_built` is `Some(false)`.
    pub volt_legacy_block: Option<[u8; 20]>,
    /// Whether the VBIOS Fan Cooler Table (`BIT 'P'` slot `0x58`) constructs at least one
    /// active Fan Cooler (`type == 1 || type == 2`); `Some(false)` suppresses PWM polling on
    /// passive/headless cards so `0x2080852e`/`0x2080852f` report no cooler (`Fan Speed : N/A`).
    pub vbios_fan_cooler_built: Option<bool>,
    /// VBIOS Fan Policy Table 1.0 (`BIT 'P'` `+0x5c`) decoded for `0x20808532`.
    pub vbios_fan_policies:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosFanPolicies>>,
    /// Decoded VBIOS Fan Test Table 1.0 (`BIT 'P'` v2 slot `0x64`) for `0x2080853e`.
    pub vbios_fan_tests:
        Option<crate::rmapi::nvml_ctrl::VbiosTableRef<crate::rmapi::nvml_ctrl::VbiosFanTests>>,
    /// Primary active cooler PWM polarity from VBIOS DCB 4.1 GPIO (`true` = active-low).
    pub vbios_fan_pwm_inverted: bool,
    /// Live fan PWM duty, encoded as `UFXP16_16` in `0..=0x10000`, or `None` when inactive/headless.
    /// Polled from the `NV_THERM_PWM0`/`PWM1` pair, but not on GV100: there only the runtime worker may
    /// publish it (`NV_PGC6_SCI_FAN` / PMU `FAN_COOLER`).
    pub live_fan_pwm_fxp16: Option<u32>,
    /// Active GV100 cooler slot and host type, retained across transient PMU `GET_STATUS`
    /// fallbacks (`None` on legacy Maxwell/Pascal BAR0 path).
    pub live_fan_cooler_identity: Option<crate::gpu::fan_cooler::LiveFanCoolerIdentity>,
    /// Live PMU `FAN_COOLER` `GET_STATUS` extended fields (`rpmCurr`, `pwmRequested`,
    /// `bMaxFanActive`, type-2 tach-corr `pwmActual`/`rpmTarget`/`rpmLast`, and bounds);
    /// `None` on legacy Maxwell/Pascal BAR0 `THERM_PWM` readout.
    pub live_fan_pmu_status: Option<crate::gpu::fan_cooler::LivePmuFanStatus>,
    /// Why there is no `live_fan_pmu_status`: the status that the status control returns instead.
    pub live_fan_query_error: Option<NvStatus>,
    /// Non-zero activation generation binding this GPU's RM fan fields to its active runtime
    /// publication slot (`0` when stopped/retired so stale samples are never applied).
    pub live_fan_gen: u32,
    /// Live BAR0 GV100/Pascal FBPA DRAM ECC counters refreshed at 1 Hz (volatile deltas since
    /// module load, baselined on first snapshot so sticky hardware latches clear on reload).
    pub live_ecc: LiveEccState,
    /// Active FBPA subpartition bitmask (`i * 2 + s`) decoded from PTOP/FUSE registers even when
    /// full DRAM/L2 `fb_geo` decode is unavailable.
    pub ecc_active_subp_mask: Option<u32>,
    /// Live PCIe Link Capabilities & Link Control/Status read from PCIe config space
    /// for pre-GSP GPUs (`0x2080_1802` / `0x2080_1823`). `None` falls back to static defaults.
    pub pcie_link_caps: Option<crate::gpu::cpu_rm_info::LinkCaps>,
    pub props: GpuProps,
    /// `PDB_PROP_GPU_PRIMARY_DEVICE` (the BOOT_MASTER bit of `NV0000_CTRL_GPU_ID_INFO`): the boot VGA device or
    /// the GPU of a firmware framebuffer console, as the PCI adapter found it.
    pub primary_device: bool,
    /// `PDB_PROP_GPU_IS_MOBILE` (GPU+0x94c, the MOBILE bit of `NV0000_CTRL_GPU_ID_INFO`): `bIsMobile` of the GSP-RM
    /// static config (`kgspInitRm`).
    pub mobile: bool,
    /// ZERO_FB SoC, with the SDM display present (true) or iGPU alone (false).
    /// None until confirmed by GSP, and for discrete GPUs.
    pub zero_fb_display: Option<bool>,
}

/// What is known of the copy-engine class update of KernelCE StateLoad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CeState {
    /// The load has not run: every constructed copy engine still owns its classes.
    NotLoaded,
    /// The load is taken as done but the PCE-LCE registers could not be read.
    Unknown,
    /// The PCE-LCE words the registers held.
    Loaded(CeMapping),
    /// A live CE topology refresh failed to read back a confirmed mapping; blocks copy-class
    /// admission and topology-dependent CE queries (`GET_CE_PCE_MASK`, `GET_ALL_CAPS`) until
    /// a subsequent refresh publishes a verified `Loaded` mapping.
    Invalidated,
}

/// Bytes and words of the GPU object that no routine of this driver produces. The values a
/// GV100 has after the original's constructors are the defaults (all zero); the oracle
/// varies each to pin the handler logic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuProps {
    /// GPU+0xe00 (IS_VIRTUAL).
    pub is_virtual: bool,
    /// Memory manager (GPU+0x1ed0) +0xd04, bUseVirtualCopyOnSuspend.
    pub use_virtual_copy_on_suspend: bool,
    /// GPU+0x4de6 (passthrough).
    pub passthru: bool,
    /// GPU+0x4de3, +0x4de4, +0x4de5, +0x90e, +0x4de2: simulation and emulation properties.
    /// On hardware `_nv030643rm` derives them from BAR0 0x1070 during the attach.
    pub simulation: [bool; 5],
    /// GPU+0xd38, the fourth field of 0x20801701. No attach routine writes it.
    pub subrevision: u8,
    /// GPU+0x52fc, reported by _nv057667rm for FB_INFO index 0x24.
    pub cache_only_mode: bool,
    /// GPU+0x541f, the reply of 0x20808162 on GV100.
    pub byte_541f: u8,
    /// GPU+0x6d66.., the replies of 0x20808159.
    pub byte_table: [u8; BYTE_TABLE_ENTRIES],
    /// GPU+0x1e2c: compute mode rules (0 default, 1 exclusive thread, 2 prohibited,
    /// 3 exclusive process). Set by 0x20800130, which has no body here.
    pub compute_mode_rules: u32,
    /// GPU+0x1e34: client that holds the compute-mode reservation, or 0.
    pub compute_reservation: u32,
    /// GPU+0x93f, an input of the host capabilities (0x801402).
    pub byte_93f: bool,
    /// OBJBIF+0xbf0..: the PCIe atomics records (0x2080182a). Zero after the constructors.
    pub atomics: Atomics,
    /// KernelRc watchdog request counts and flags (0x2080220c, 0x20802210).
    pub watchdog: Watchdog,
    /// GPU+0x91b: SW state persistence enabled flag (`0x800287` `_nv022214rm`, `0x800288` `_nv022215rm`).
    pub sw_state_persistence: bool,
    /// GPU+0x1e38: compute-prohibited / drain-and-reset toggle (`0x20800143` `_nv057903rm`, `0x20800144` `_nv057811rm`).
    pub byte_1e38: bool,
    /// Per-device CUDA limit refcount (`0x801909` `_nv022243rm` `device+0x198`).
    pub cuda_limit_refs: u32,
    /// The last `powerState` a client set (`0x2080205b`) was battery. AC until then: stock divergence SD-129.
    pub on_battery: bool,
    /// `perf+0x881c8`: active clocking / power-mizer boost refcount (`0x2080a005`/`0x2080a006`).
    pub perf_boost_count: u32,
    /// `_nv029075rm+0x16c[0..3]`: resource lock counts (`0x20808163`/`0x20808164`).
    pub resource_locks: [u32; 3],
    /// Remove artificial 8-session concurrent NVENC limit (`0x20808163`, kind 0) on Pre-GSP GPUs
    /// when `unlock_nvenc_sessions=1` (matching GSP-RM `gsp_route::try_unlock_nvenc_acquire`).
    pub unlock_nvenc_sessions: bool,
    /// `rc+0x128`/`+0x129`: clean error history flags (`0x20802211`/`0x20802212`).
    pub rc_clean_err_hist: [u8; 2],
    /// `perf+0x337`: stateful perf flag (`0x2080a030` `_nv058385rm` / `0x2080a031` `_nv058522rm`).
    pub perf_flag_337: bool,
    /// Per-GPU HWPM & SM debugger (`0x83de`/`0x83df`/`0xb0cc`) state.
    pub hwpm: crate::gpu::hwpm::HwpmState,
    /// Compact live InfoROM cache populated from SPI/PROM (`inforom_spi`).
    pub inforom_valid: bool,
    pub inforom_obd_valid: bool,
    pub inforom_build_date: u32,
    pub inforom_img_version: [u8; 16],
    pub inforom_marketing: [u8; 24],
    pub inforom_serial: [u8; 16],
    pub inforom_part: [u8; 20],
    /// Generation-checked InfoROM `ECC` v4.1 per-partition aggregate counters (`16 × 8 u32`)
    /// when present; uses `VbiosTableRef` rather than `&'static` so `Copy` `GpuProps` values
    /// never alias cleared/rebound static storage.
    pub inforom_ecc_v41: Option<crate::rmapi::nvml_ctrl::VbiosTableRef<[[u32; 8]; 16]>>,
    /// Per-GPU L2 persisting way reservation (`l2_cache`), CILP/GFXP preemption (`cilp_preempt`),
    /// Fan 2.0/3.0 PWM cooler (`fan_cooler`), and PCIe BIF/ASPM (`pcie_bif`).
    pub l2_cache: crate::gpu::l2_cache::L2CachePartition,
    pub preempt: crate::gpu::cilp_preempt::PreemptController,
    pub fan: crate::gpu::fan_cooler::FanCoolerState,
    pub pcie_bif: crate::gpu::pcie_bif::PcieBifState,
    /// Per-GPU RC watchdog (`rc_watchdog`) and eDP panel power sequencer (`edp_power`).
    pub rc_watchdog: crate::gpu::rc_watchdog::RcWatchdog,
    pub edp_power: crate::gpu::edp_power::EdpPowerSequencer,
}

impl GpuProps {
    pub const fn new() -> Self {
        Self {
            is_virtual: false,
            use_virtual_copy_on_suspend: false,
            passthru: false,
            simulation: [false; 5],
            subrevision: 0,
            cache_only_mode: false,
            byte_541f: 0,
            byte_table: [0; BYTE_TABLE_ENTRIES],
            compute_mode_rules: 0,
            compute_reservation: 0,
            byte_93f: false,
            atomics: Atomics::new(),
            watchdog: Watchdog::new(),
            sw_state_persistence: false,
            byte_1e38: false,
            cuda_limit_refs: 0,
            on_battery: false,
            perf_boost_count: 0,
            resource_locks: [0; 3],
            unlock_nvenc_sessions: true,
            rc_clean_err_hist: [0; 2],
            perf_flag_337: false,
            hwpm: crate::gpu::hwpm::HwpmState::new(),
            inforom_valid: false,
            inforom_obd_valid: false,
            inforom_build_date: 0,
            inforom_img_version: [0; 16],
            inforom_marketing: [0; 24],
            inforom_serial: [0; 16],
            inforom_part: [0; 20],
            inforom_ecc_v41: None,
            l2_cache: crate::gpu::l2_cache::L2CachePartition::gv100(),
            preempt: crate::gpu::cilp_preempt::PreemptController::gv100(),
            fan: crate::gpu::fan_cooler::FanCoolerState::new(),
            pcie_bif: crate::gpu::pcie_bif::PcieBifState::new(
                crate::gpu::pcie_bif::PcieSpeed::Gen3,
            ),
            rc_watchdog: crate::gpu::rc_watchdog::RcWatchdog::new(),
            edp_power: crate::gpu::edp_power::EdpPowerSequencer::new(),
        }
    }

    /// Native `0x0080_1909` (`CMD_PERF_SET_CUDA_LIMIT`) refcount transition (`_nv022243rm`).
    pub fn apply_cuda_limit(&mut self, enable: u8) -> NvStatus {
        if enable == 0 {
            if self.cuda_limit_refs == 0 {
                return status::INVALID_REQUEST;
            }
            self.cuda_limit_refs -= 1;
        } else {
            self.cuda_limit_refs = self.cuda_limit_refs.saturating_add(1);
        }
        status::OK
    }

    /// Derives GPU+0x4de6 (`passthru`) following `_nv031028rm`:
    /// `true` on physical PCI GPUs (`!is_virtual && !simulation[4]`) when the
    /// host hypervisor exposes `is_hvm && is_passthru_capable`.
    pub const fn derive_passthru(&self, passthru_capable_hypervisor: bool) -> bool {
        passthru_capable_hypervisor && !self.is_virtual && !self.simulation[4]
    }

    /// Applies a live SPI/PROM InfoROM snapshot into this GPU's compact RM cache,
    /// clearing any previous scan first so stale InfoROM / OBD fields never survive a rescan.
    pub fn apply_inforom(&mut self, ir: &crate::gpu::inforom_spi::LiveInfoRom) {
        self.inforom_valid = false;
        self.inforom_obd_valid = false;
        self.inforom_build_date = 0;
        clear(&mut self.inforom_img_version);
        clear(&mut self.inforom_marketing);
        clear(&mut self.inforom_serial);
        clear(&mut self.inforom_part);
        self.inforom_ecc_v41 = None;
        if !ir.valid {
            return;
        }
        self.inforom_valid = true;
        let _ = ir.format_image_version(&mut self.inforom_img_version);
        if let Some(obd) = ir.obd {
            self.inforom_obd_valid = true;
            self.inforom_build_date = obd.build_date;
            self.inforom_marketing = obd.marketing_name;
            self.inforom_serial = obd.serial_number;
            self.inforom_part = obd.part_number;
        }
    }

    /// Scans live BAR0 `NV_PROM_DATA` (`0x300000..0x3fffff`) into caller-supplied
    /// scratch storage (keeping kernel stack frames bounded) and applies any valid
    /// InfoROM / `OBD` metadata to this GPU's RM property cache before controls dispatch.
    #[inline(never)]
    pub fn populate_inforom_from_prom<R: crate::gpu::registers::RegisterIo>(
        &mut self,
        regs: &mut R,
        scratch: &mut crate::gpu::inforom_spi::InfoRomScanScratch,
    ) {
        crate::gpu::inforom_spi::scan_inforom_from_prom_with_scratch(regs, scratch);
        self.apply_inforom(&scratch.info);
    }
}

impl Default for GpuProps {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuFacts {
    /// Architecture-appropriate baseline `(base_gpc_khz, boost_gpc_khz, mclk_khz)` defaults
    /// for Pre-GSP families when no live PMU/PLL reading has overridden them (#141).
    /// A zero `mclk_khz` means the memory clock is unknown until a live reading arrives.
    pub fn arch_clock_defaults(boot0: u32) -> (u32, u32, u32) {
        let arch = (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4;
        let imp = (boot0 >> 20) & 0xf;
        match (arch, imp) {
            (0x150, 0xb) => Self::gv11b_clock_defaults(),
            // GP100 (Tesla P100 / CMP 100-100): 1189.5 MHz base, 1328 MHz boost, 715.5 MHz HBM2.
            (0x130, 0x0) => (1_189_500, 1_328_000, 715_500),
            // GP102..GP108 (Pascal GDDR5/GDDR5X): 1480.5 MHz base, 1582 MHz boost, 1251 MHz MCLK.
            (0x130, _) => (1_480_500, 1_582_000, 1_251_000),
            // GM10x / GM20x (Maxwell): 1126.5 MHz base, 1215 MHz boost, 1752 MHz MCLK.
            (0x110 | 0x120, _) => (1_126_500, 1_215_000, 1_752_000),
            // GV100 (Tesla V100) and default: 1290 MHz base, 1530 MHz boost, 877.5 MHz HBM2.
            _ => (1_290_000, 1_530_000, 877_500),
        }
    }

    /// MCLK value shared by RM and hwmon. Failed live reads suppress stale/default values;
    /// unread preserves the architecture-seeded value, and zero is never reported.
    pub fn reported_mclk_khz(&self) -> Option<u32> {
        (self.mclk_state != crate::gpu::telemetry_validity::State::Failed
            && self.live_mclk_khz != 0)
            .then_some(self.live_mclk_khz)
    }

    /// GV11B (Xavier) has no VBIOS P-state table: BPMP owns GPCCLK and EMC.
    /// Base and boost are the BPMP OPP ceilings of the default and maximum
    /// nvpmodel power envelopes. EMC is SoC DRAM, not a GPU MCLK, so it is
    /// left unknown (0) rather than borrowed from another board.
    fn gv11b_clock_defaults() -> (u32, u32, u32) {
        use crate::gpu::gv11b_dvfs::max_gpcclk_for_power_mw;
        use crate::rmapi::nvml_ctrl::GV11B_PWR_LIMITS;

        let base_khz = max_gpcclk_for_power_mw(GV11B_PWR_LIMITS.default_mw);
        let boost_khz = max_gpcclk_for_power_mw(GV11B_PWR_LIMITS.max_mw);
        (base_khz, boost_khz, 0)
    }

    pub fn new(boot0: u32, device_id: u32, subsystem_id: u32, revision: u8) -> Self {
        let arch = (((boot0 >> 3) & 0x20) | ((boot0 >> 24) & 0x1f)) << 4;
        let imp = (boot0 >> 20) & 0xf;
        let (base_gpc_khz, _, default_mclk_khz) = Self::arch_clock_defaults(boot0);
        let default_pwr_mw =
            crate::rmapi::nvml_ctrl::pwr_limits_for_board([arch, imp, 0], device_id).default_mw;
        Self {
            primary_device: false,
            mobile: false,
            zero_fb_display: None,
            boot0,
            pci_device_id: device_id,
            pci_subsystem_id: subsystem_id,
            pci_revision: revision as u32,
            is_vgx: false,
            vgx_fuse_read: false,
            attach_regs_attempted: false,
            nvenc_caps_words: None,
            vbios_nvenc_flags: None,
            vbios_nvenc_flags_failed: false,
            attach_unread: 0,
            ce_words: 0,
            fb_words: 0,
            brand_caps: 0,
            pci_class: 0,
            display_fuse: None,
            swept: false,
            ce: CeState::NotLoaded,
            gp104_topology: None,
            gv100_gr_partners: None,
            video: None,
            vram_total_bytes: 0,
            bars: None,
            fb_topology: None,
            gr_fs: None,
            gpc_mask: None,
            gr_pes: None,
            gv100_gr_static_info_loaded: false,
            pending_runtime_node_finalize: false,
            fb_geo: None,
            l2_layout: None,
            ecc_enabled: false,
            ecc_enabled_known: false,
            ecc_raw_enabled: None,
            ecc_report_disabled: false,
            gv100_ecc_units: None,
            ecc_modes: None,
            active_nvlink_mask: 0,
            nvlink_links: [crate::gpu::nvlink::NvlinkLiveLinkInfo {
                active: false,
                remote_gpu_id: 0,
                remote_link: 0,
            }; 6],
            // 0 = unknown until a valid live hardware thermal reading arrives (#141 fail-safe:
            // never report a synthetic healthy temperature to chassis fan daemons).
            temp_celsius: 0,
            temp_celsius_known: false,
            hbm_celsius: None,
            gv100_hotspot: None,
            gpu_initialized: false,
            uuid: [0; 16],
            gpu_name: [0; 64],
            gp100_inforom: None,
            bios_version: 0x8800_4300,
            bios_oem_version: 0x03,
            bios_version_read: false,
            gv100_nvlink_caps: None,
            vbios_clocks: None,
            vbios_tesla_clocks: None,
            thermal_event_regs: None,
            pascal_hwmon_limits: None,
            maxwell_thermal_limits: None,
            perf_test_spec: None,
            vbios_load_record: None,
            vbios_ecc_capable: None,
            vbios_thermal_device: None,
            vbios_thermal_policy: None,
            vbios_thermal_channel: None,
            vbios_volt_devices: None,
            vbios_pwr_topology: None,
            vbios_pwr_policy: None,
            vbios_volt_policies: None,
            vbios_volt_rails: None,
            gp100_pdi: None,
            vbios_chip_sku: [0; 4],
            vbios_boost_caps: None,
            vbios_max_clocks: None,
            vbios_gm107_clocks: None,
            vbios_no_customer_boost: false,
            vbios_perf_points: None,
            vbios_has_vpstates: None,
            thermal_events: None,
            gm107_video_is_sys2clk: false,
            live_gpc_khz: base_gpc_khz,
            live_xbar_khz: 0x0012_c4b0, // 1230 MHz
            live_sys_khz: if Self::video_clock_is_sys(boot0, device_id) {
                0 // unknown until the first read of the board
            } else {
                0x0012_4f80 // 1200 MHz
            },
            live_nvd_khz: 0x0011_bb10, // 1162 MHz
            live_mclk_khz: default_mclk_khz,
            mclk_state: crate::gpu::telemetry_validity::State::Unread,
            live_mclk_observed: false,
            live_pstate_low_power: false,
            clock_reasons: 0,
            power_cap_time_ns: 0,
            live_energy_mj: 0,
            live_power_mw: 0, // 0 = no live PMGR/INA3221 telemetry yet
            live_power_inputs: None,
            power_limit_mw: default_pwr_mw,
            power_limit_request_mw: 0,
            locked_gpc_range: crate::gpu::gv100_p0_boost::LockedGpcRange::UNLOCKED,
            vbios_pwr_limits: None,
            vbios_pwr_limits_not_tgp: false,
            vbios_no_pwr_limit: false,
            vbios_ina3221: None,
            vbios_pwr_devices: None,
            vbios_pwr_equations: None,
            live_gpu_util_pct: 0,
            live_mem_util_pct: 0,
            live_video_util: Default::default(),
            // 0.83 V is GV100's VBIOS boot voltage. GP100 has no voltage reading on this path, so
            // it starts at 0 = unknown and hwmon offers no `in0_input` (`with_volt_uv`).
            live_volt_uv: if (arch, imp) == (0x130, 0) {
                0
            } else {
                830_000
            },
            vbios_volt_pwm: None,
            vbios_gm107_gpc_volt: None,
            vbios_volt3x_built: None,
            vbios_volt_rail_mask: None,
            volt_legacy_block: None,
            vbios_fan_cooler_built: None,
            vbios_fan_policies: None,
            vbios_fan_tests: None,
            vbios_fan_pwm_inverted: false,
            live_fan_pwm_fxp16: None,
            live_fan_cooler_identity: None,
            live_fan_pmu_status: None,
            live_fan_query_error: None,
            live_fan_gen: 0,
            live_ecc: LiveEccState::new(),
            ecc_active_subp_mask: None,
            pcie_link_caps: None,
            props: GpuProps::new(),
        }
    }
    /// Whether `0xc0e1` has verified hardware FB geometry (`is_gp100()` or decoded `fb_geo`).
    pub fn has_verified_c0e1_geometry(&self) -> bool {
        self.is_gp100() || self.fb_geo.is_some()
    }
    /// Collapses a 32-bit active FBPA subpartition mask (`i * 2 + s`) into a 16-bit active
    /// physical FBPA partition mask. Shared across `subp_mask_ecc_layout` and kernel polling
    /// (`rmapi_node::gpu_ecc_partition_mask`).
    pub fn subp_mask_to_fbpa_mask(active_subp_mask: u32) -> u16 {
        let mut active_fbpa_mask = 0u16;
        let mut p = 0usize;
        while p < 16 {
            if (active_subp_mask & (0b11u32 << (p * 2))) != 0 {
                active_fbpa_mask |= 1u16 << p;
            }
            p += 1;
        }
        active_fbpa_mask
    }
    /// Derives `(partition_count, subpartition_count)` from a non-zero active FBPA subpartition
    /// mask (`i * 2 + s`). Shared across `fb_geo_ecc_layout` and `c0e1_ecc_geometry`.
    fn subp_mask_ecc_layout(active_subp_mask: u32) -> (u32, u32) {
        let parts = u32::from(Self::subp_mask_to_fbpa_mask(active_subp_mask))
            .count_ones()
            .clamp(1, 16);
        let subp = if (active_subp_mask & 0xaaaa_aaaa) != 0 {
            2
        } else {
            1
        };
        (parts, subp)
    }
    /// Centralizes `(partition_count, subpartition_count, active_subp_mask)` derivation from
    /// `FbGeometry` for both `c0e1_ecc_geometry` and `expected_live_ecc_subp_mask`.
    ///
    /// When `active_subp_mask == 0`, requires a valid 64-bit-aligned full-partition bus width
    /// (`64..=1024` bits, `1..=16` 2-subpartition FBPAs) so asymmetric widths (e.g. 224-bit)
    /// fail closed (`None`) instead of silently truncating a trailing 32-bit subpartition.
    fn fb_geo_ecc_layout(geo: FbGeometry) -> Option<(u32, u32, u32)> {
        if geo.active_subp_mask != 0 {
            let (parts, subp) = Self::subp_mask_ecc_layout(geo.active_subp_mask);
            return Some((parts, subp, geo.active_subp_mask));
        }
        if geo.bus_width == 0 || !geo.bus_width.is_multiple_of(64) {
            return None;
        }
        let parts = geo.bus_width / 64;
        if !(1..=16).contains(&parts) {
            return None;
        }
        let mask = if parts == 16 {
            u32::MAX
        } else {
            (1u32 << (parts * 2)) - 1
        };
        Some((parts, 2, mask))
    }
    /// Known active FBPA subpartition mask (`i * 2 + s`) derived from `fb_geo` or PTOP/FUSE, or
    /// `None` when geometry has not yet been decoded. Note that `Some(u32::MAX)` is a valid
    /// known mask (e.g. an un-floorswept 16-partition GV100/GP100 with 32 active subpartitions).
    pub fn known_live_ecc_subp_mask(&self) -> Option<u32> {
        if let Some(fb) = self.fb_geo {
            if let Some((_, _, mask)) = Self::fb_geo_ecc_layout(fb) {
                return Some(mask);
            }
        }
        self.ecc_active_subp_mask.filter(|&m| m != 0)
    }
    /// Expected active FBPA subpartition mask (`i * 2 + s`), excluding floorswept partitions.
    /// When non-GP100 geometry (`fb_geo`) is unavailable or ambiguous, returns all 32
    /// subpartitions (`u32::MAX`) rather than guessing a subset so incomplete polls cannot be
    /// marked valid.
    pub fn expected_live_ecc_subp_mask(&self) -> u32 {
        self.known_live_ecc_subp_mask().unwrap_or(u32::MAX)
    }
    /// Updates session-volatile BAR0 FBPA DRAM ECC counts from a raw hardware register
    /// snapshot (`per_fbpa_*` mapped onto subpartition 0 with all partitions valid).
    pub fn update_live_ecc_snapshot(&mut self, raw_sbe: &[u64; 16], raw_dbe: &[u64; 16]) {
        let mut snap = crate::gpu::hbm_clock::FbpaEccSnapshot::zero();
        let mut i = 0usize;
        while i < 16 {
            snap.per_subp_sbe[i][0] = raw_sbe[i];
            snap.per_subp_dbe[i][0] = raw_dbe[i];
            snap.valid_subp_mask |= 1u32 << (i * 2);
            i += 1;
        }
        self.live_ecc.update_from_snapshot(&snap, 0);
    }
    /// Updates session-volatile BAR0 FBPA DRAM ECC counts from a full `FbpaEccSnapshot`,
    /// requiring all expected active subpartitions (excluding floorswept FBPAs) to succeed.
    pub fn update_live_ecc_from_snapshot(&mut self, snap: &crate::gpu::hbm_clock::FbpaEccSnapshot) {
        let expected = self.expected_live_ecc_subp_mask();
        self.live_ecc.update_from_snapshot(snap, expected);
    }
    /// Clears live BAR0 FBPA DRAM ECC telemetry when the producer runtime retires so no
    /// stale counts or prior baseline leak into a subsequent session.
    pub fn clear_live_ecc(&mut self) {
        self.live_ecc.clear();
    }
    /// State of the class database, when its inputs are known. After the sweep the display
    /// fuse decides which records are left; without a read of it the list is unavailable.
    pub fn class_stage(&self) -> Option<Stage> {
        if !self.swept {
            return Some(Stage::Constructed);
        }
        let fuse = self
            .display_fuse
            .or_else(|| self.is_gv11b().then_some(DisplayFuse { jtag: 0, fuse: 1 }))?;
        if let Some(topology) = self.gp104_topology {
            return Some(Stage::Loaded(fuse, !u32::from(topology.present)));
        }
        Some(match self.ce {
            CeState::Loaded(mapping) => kernel_ce::stage(fuse, &mapping),
            // On GV100 there is no arch default for an unknown CE map: CE caps return
            // NOT_SUPPORTED and `engine_stage` returns None, so stub all 9 copy engines
            // here as well until a live read publishes a verified mapping (#735).
            CeState::Unknown if self.is_gv100() => Stage::Loaded(fuse, 0x1ff),
            // With the mapping unknown on non-GV100 (or not yet loaded) the class list
            // is taken as unaffected, which holds unless every copy engine is stubbed.
            CeState::NotLoaded | CeState::Unknown => Stage::Swept(fuse),
            // Failed post-switch snapshot: stub all 9 copy engines so copy-class admission is
            // blocked until a subsequent refresh reads back a verified CE mapping.
            CeState::Invalidated => Stage::Loaded(fuse, 0x1ff),
        })
    }
    /// Whether this GPU's copy-engine map needs an on-demand BAR0 refresh: `Invalidated` on any
    /// GPU, or `Unknown` on a GV100 (which has no arch default and stays blocked until a live
    /// register read succeeds; #735).
    pub fn ce_needs_refresh(&self) -> bool {
        self.ce == CeState::Invalidated || (self.ce == CeState::Unknown && self.is_gv100())
    }
    /// The class database the engine table is built from; unknown on GV100 when the copy-engine
    /// registers were not read. Maxwell/Pascal fall back to `Stage::Swept(fuse)`.
    pub fn engine_stage(&self) -> Option<Stage> {
        if self.swept
            && matches!(self.ce, CeState::Unknown | CeState::Invalidated)
            && self.is_gv100()
        {
            return None;
        }
        self.class_stage()
    }
    /// `_nv030823rm`: architecture, implementation and revision from PMC_BOOT_0.
    pub fn arch(&self) -> [u32; 3] {
        let boot0 = self.boot0;
        let architecture = (boot0 >> 3 & 0x20 | boot0 >> 24 & 0x1f) << 4;
        let implementation = boot0 >> 20 & 0xf;
        let revision = (boot0 >> 4 & 0xf) << 4 | boot0 & 0xf;
        [architecture, implementation, revision]
    }
    /// Revision in the GPU part number (`0x208001a4`): major in bits 7:4, minor in bits 3:0.
    /// Stock 580.178.04 `_nv030823rm` takes it from PMC_BOOT_42 (bits 19:16 and 15:12) when the
    /// adapter is initialised; here it is PMC_BOOT_0 bits 7:0 (stock divergence SD-133). A GSP-RM GPU
    /// keeps A1.
    pub fn part_revision(&self) -> u32 {
        if self.uses_gsp_rm() {
            0xa1
        } else {
            self.arch()[2]
        }
    }
    /// GMMU format of the chip's architecture; an architecture `chip_arch` does not list
    /// answers as version 2, which is what this module assumed for every chip before.
    pub fn mmu_format(&self) -> MmuFormat {
        ArchFamily::from_boot42_arch(self.arch()[0] >> 4)
            .map_or(MmuFormat::Ver2, ArchFamily::mmu_format)
    }
    /// Big page size of a space that names none on this chip (`vaspace::default_big_page`).
    /// GM10x (arch 0x11: GM107, GM108) has no per-space big page bit
    /// (`ChipProfile::supports_per_vas_big_page`). On GM206 (`0x126`), bare-metal stock
    /// 580.178.04 `0x801806` also returns 128 KiB by default (device default and `bigPageSize` 0)
    /// while accepting explicit 64 KiB requests.
    pub fn default_big_page(&self) -> u32 {
        let family = ArchFamily::from_boot42_arch(self.arch()[0] >> 4);
        let use_64k_default =
            !matches!(family, Some(ArchFamily::Maxwell1)) && !matches!(self.arch(), [0x120, 6, _]);
        vaspace::default_big_page(self.mmu_format(), use_64k_default)
    }
    /// Total usable framebuffer size, including the driver's existing 512 MiB fallback
    /// above the managed video region when the explicit total is not known.
    pub fn usable_vram_bytes(&self) -> u64 {
        if self.vram_total_bytes != 0 {
            self.vram_total_bytes
        } else {
            self.video
                .map_or(0, |v| v.last.saturating_add(1).saturating_add(0x2000_0000))
        }
    }
    /// Stock `_nv057824rm`'s `0x20800188` answer for chips whose GMMU page properties
    /// are modeled here. Stock's `_nv040816rm` fallback returns 128 KiB when KernelGmmu
    /// `+0x4e8` is set (GM200/GM204/GM206, from `_nv054326rm`), otherwise KernelGmmu `+0x498`.
    /// On GM107/GM108, `_nv040636rm` computes `+0x498` from the same framebuffer threshold as
    /// `gpu+0x92c`, so the handler reuses `sparse_texture_compute_default` there.
    /// `_nv040666rm` is the KernelGmmu `ConstructEngine` body; when existing
    /// `gpu+0x52fc` (`cache_only_mode`)
    /// is set it clears the `+0x6728/+0x6729` tiers. This runs after GPU construction and
    /// before GMMU InitLocked/Load. The dormant confidential-compute 2 MiB override,
    /// registry `RMFermiBigPageSize` (`+0x4e0`) and
    /// `RmDisableBigPagePerAddressSpace` (clears `+0x4e8`), and the `gpu+0x965` bypass value,
    /// are not modeled. [E] GV100 returns 2 MiB in all three
    /// stock UVM input states (the recorded GV100 stock UVM replies).
    pub fn max_supported_page_size(&self) -> u64 {
        let [architecture, implementation, _] = self.arch();
        match (architecture, implementation) {
            (0x120, 0 | 4 | 6) => 0x2_0000,
            (0x110, 7 | 8) => {
                if ctrl_ext::sparse_texture_compute_default(
                    architecture,
                    implementation,
                    self.usable_vram_bytes(),
                ) {
                    0x2_0000
                } else {
                    0x1_0000
                }
            }
            (0x130, 0 | 2 | 4 | 6 | 7 | 8) | (0x140, 0) if !self.props.cache_only_mode => 0x20_0000,
            (0x130, 0 | 2 | 4 | 6 | 7 | 8) | (0x140, 0) => u64::from(self.default_big_page()),
            _ => 0,
        }
    }
    /// The space a device of VA mode 0 or 1 is constructed with on this chip.
    pub fn default_space(&self) -> VaSpace {
        VaSpace::device_default(self.mmu_format(), self.default_big_page())
    }
    /// RM memory-allocation page geometry for this chip (`memmgrDeterminePageSize_IMPL`,
    /// `memmgrAllocDetermineAlignment_GM107`, `kgmmuIsHugePageSupported`).
    ///
    /// MMU version 1 chips (Kepler/Maxwell) have no 2 MiB huge pages and use the chip's
    /// big page size ([`Self::default_big_page`]: 128 KiB on GM10x and GM206, 64 KiB on
    /// GM200/GM204).
    /// MMU version 2/3 chips (Pascal+) use 64 KiB big pages and 2 MiB huge pages.
    pub fn page_geometry(&self) -> memory::PageGeometry {
        if self.mmu_format() == MmuFormat::Ver1 {
            memory::PageGeometry {
                big_page: u64::from(self.default_big_page()),
                huge_page: false,
            }
        } else {
            memory::PageGeometry::V2_DEFAULT
        }
    }
    /// The stock chip index (`_nv005860rm` and the other property initializers) of a Maxwell or
    /// Pascal GPU, from its PMC_BOOT_0 architecture and implementation through the chip profiles.
    /// `None` for every other GPU, Tegra parts and GV100 included.
    pub fn maxwell_pascal_chip_index(&self) -> Option<u32> {
        self.maxwell_pascal_chip().map(|profile| profile.hal_index)
    }
    /// The chip profile of a Maxwell or Pascal GPU (see `maxwell_pascal_chip_index`).
    /// Kepler profiles share this lookup but are not Maxwell/Pascal: their 470 RM
    /// caps, clocks and DMA tables have not been ported, so exclude them here.
    pub fn maxwell_pascal_chip(
        &self,
    ) -> Option<&'static crate::gpu::legacy_hal::chip::ChipProfile> {
        let [architecture, implementation, _] = self.arch();
        let architecture = u8::try_from(architecture >> 4).ok()?;
        let profile = crate::gpu::legacy_hal::chip::profile_for_arch_impl(
            architecture,
            implementation as u8,
        )?;
        (!profile.id.is_kepler()).then_some(profile)
    }
    /// Stores the rail voltage: the one the PMU confirmed, else what the rail PWM is set to.
    /// GV100 images have no table for `vbios_volt_pwm`, and its PWM needs none. A chip without a
    /// PWM to read keeps its value.
    ///
    /// Without a settled PWM it stores 0, unknown, which leaves the voltage out of the hwmon
    /// sample. Returns whether the PWM gave no valid setting at all; hwmon then has to drop its
    /// older reading at once. While a new setting is only pending, the rail is still at the older
    /// one, which may stay readable until it expires.
    #[must_use]
    pub fn update_live_volt_uv(&mut self, confirmed: Option<u32>, rd: impl Fn(u64) -> u32) -> bool {
        use crate::gpu::pmu_volt::{PwmVoltScale, VidPwmSample};
        let uv = if let Some(uv) = confirmed.filter(|uv| (500_000..=1_500_000).contains(uv)) {
            Some(uv)
        } else if let Some(vp) = self.vbios_volt_pwm {
            vp.live_volt_uv(rd)
        } else if self.is_gv100() {
            match PwmVoltScale::STANDARD.decode_sample(rd(0x2_0340), rd(0x2_0344)) {
                VidPwmSample::Settled(pwm) => Some(pwm.rail_uv),
                VidPwmSample::Pending(_) => Some(0),
                VidPwmSample::Invalid => None,
            }
        } else {
            return false;
        };
        self.live_volt_uv = uv.unwrap_or(0);
        uv.is_none()
    }
    /// `NV0080_CTRL_GR_INFO_INDEX_MAXCLIPS` (`0x00`): stock `_nv033663rm` sets `0x1604` to 8 when
    /// `OBJGPU+0x541b` (`brand_caps::QUADRO`, `_nv030821rm`) is set and 1 otherwise.
    /// Synthetic GV100 nodes before any attach-register attempt (`!attach_regs_attempted`) keep 8.
    /// After attach, PRI-faulting brand/fuse reads intentionally leave `QUADRO` clear (stock
    /// divergence SD-165), matching `0x00800294` and `gpuFlags` bit 4 until a later open succeeds.
    pub(super) fn gr_max_clips(&self) -> u32 {
        if self.has_quadro_graphics() {
            8
        } else {
            1
        }
    }

    /// `OBJGPU+0x541b` as `_nv033663rm` reads it for `MAXCLIPS` and the GR caps.
    fn has_quadro_graphics(&self) -> bool {
        self.brand_caps & super::brand_caps::QUADRO != 0
            || (self.is_gv100() && !self.attach_regs_attempted)
    }

    /// The status of `0x90e70113`, the last flush of the InfoROM's BBX object. Stock 580.196.07 answers `NOT_SUPPORTED`
    /// on a Tesla M10 (8 dies). `NOT_READY` is the answer of the GV100, kept for every other board.
    fn bbx_flush_status(&self) -> NvStatus {
        match (self.pci_device_id >> 16, self.pci_subsystem_id >> 16) {
            (0x13bd, 0x1160) => status::NOT_SUPPORTED,
            _ => status::NOT_READY,
        }
    }

    /// Whether this is a GM107 (`0x110:7`).
    pub fn is_gm107(&self) -> bool {
        matches!(self.arch(), [0x110, 7, _])
    }

    /// The voltage part of the GPC PLL for [`crate::gpu::maxwell_clock::live_core_clocks_khz`].
    pub fn gpc_voltage_part(&self) -> crate::gpu::maxwell_clock::GpcVoltagePart {
        use crate::gpu::maxwell_clock::GpcVoltagePart;
        if !self.is_gm107() || self.vbios_gm107_gpc_volt == Some(false) {
            GpcVoltagePart::Off
        } else if self.vbios_gm107_gpc_volt == Some(true) {
            self.vbios_volt_pwm
                .map_or(GpcVoltagePart::Unknown, GpcVoltagePart::On)
        } else {
            GpcVoltagePart::Unknown
        }
    }
    /// The chip the commands of this module were established for (`GV100`, `0x140:0`).
    pub fn is_gv100(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation) == (0x140, 0)
    }
    /// Does this driver hold the GPU to the power limit of `nvidia-smi -pl`? Only the runtime
    /// engine of GV100 does (`PowerCapGovernor`), so not with `runtime_engines=0`. A chip that
    /// gets a governor is added here. GPUs with GSP-RM do not come here.
    pub fn has_power_governor(&self) -> bool {
        self.is_gv100() && self.gv100_gr_static_info_loaded
    }
    /// The framebuffer region that `0x20801320` reports: the client heap, whose size `HEAP_SIZE` of
    /// `0x20801303` also gives, and the number of L2 partitions. `None` while no engine runs, or if
    /// the framebuffer registers were not readable. Also `None` on GM108, GM200, GM204, and GP100:
    /// their answer in stock was not executed. GM206 (`0x126`) was verified on bare-metal stock
    /// 580.178.04 (`numFBRegions=1`, `base=0`, `performance=ltc_count=4`, `supportCompressed=1`,
    /// `supportISO=1`, `bProtected=0`, `regionTag=0`).
    fn fb_region(&self) -> Option<(VideoRegion, u32)> {
        match self.arch() {
            [0x110, 7, _] | [0x120, 6, _] | [0x130, 2 | 4 | 6 | 7 | 8, _] | [0x140, 0, _] => {
                Some((self.video?, self.fb_geo?.ltc_count))
            }
            _ => None,
        }
    }
    /// BAR0 offset holding bit 0 = DRAM/FBPA ECC enable for this chip (attach slot 22 and
    /// `refresh_ecc_enabled`). On GP102, stock 580.178.04 `_nv044321rm` (`0x493050..0x49309c`)
    /// reads `0x9a_0470` bit 0 while `0x9a_050c` reads `0x1011` even with ECC disabled [O][D].
    pub fn ecc_control_register(&self) -> u32 {
        if self.is_gp102() {
            0x9a_0470
        } else {
            0x9a_050c
        }
    }
    /// Updates the reported `ecc_enabled` from `ecc_control_register()` (attach slot 22),
    /// which may carry the `disable_ecc=1` reporting override. A PRI-fault word leaves the
    /// previously known state unchanged. The unmodified hardware reading is tracked separately
    /// by [`Self::update_raw_ecc_enabled`].
    pub fn update_ecc_enabled(&mut self, ecc_ctl: u32) {
        if !crate::gpu::bar0_poll::is_pri_fault_word(ecc_ctl) {
            self.ecc_enabled = (ecc_ctl & 1) != 0;
            self.ecc_enabled_known = true;
        }
    }
    /// Updates [`Self::ecc_raw_enabled`] from the unmodified hardware reading of
    /// `ecc_control_register()`. A PRI-fault word leaves the previously known raw state unchanged.
    pub fn update_raw_ecc_enabled(&mut self, raw_ecc_ctl: u32) {
        if !crate::gpu::bar0_poll::is_pri_fault_word(raw_ecc_ctl) {
            self.ecc_raw_enabled = Some((raw_ecc_ctl & 1) != 0);
        }
    }
    /// Returns `Some(ecc_enabled)` once `ecc_control_register()` has been read validly, or `None`
    /// while the ECC mode is still unknown (stock divergence SD-237).
    pub fn known_ecc_enabled(&self) -> Option<bool> {
        self.ecc_enabled_known.then_some(self.ecc_enabled)
    }
    /// Applies an authoritative GP102 ECC probe (`read_gp102_ecc_units`), honoring any VBIOS gate
    /// already resolved by VBIOS acquisition (e.g., ACPI when PROM had no BIOS version) over a
    /// conflicting PROM gate, and adopting an explicit PROM gate (`Some(Some(b))`) when
    /// `vbios_ecc_capable` is not yet resolved.
    pub fn apply_gp102_ecc_state(&mut self, state: crate::rmapi::nvml_ctrl::Gp102EccState) {
        if self.vbios_ecc_capable.is_none()
            && let Some(Some(gate)) = state.vbios_ecc_capable
        {
            self.vbios_ecc_capable = Some(gate);
        }
        self.gv100_ecc_units = match self.vbios_ecc_capable {
            Some(false) => None,
            Some(true) if state.units.is_none() && !self.ecc_enabled => Some(false),
            _ => state.units,
        };
    }
    /// Whether the ECC units are on: `None` where `0x2080012f` answers NOT_SUPPORTED.
    fn ecc_units_enabled(&self) -> Option<bool> {
        if self.is_gp102() && self.ecc_report_disabled {
            return None;
        }
        let physical = self.is_physical();
        // On GV100 `ecc_enabled` decides when the unit states are unknown, mixed, or off without
        // a valid `EEN` (stock divergence SD-113). On GP102, `units == Some(false)` is
        // authoritative (including when `0x9a_050c` bit 4 is clear per `_nv044317rm`/`_nv044618rm`,
        // which leaves all units disabled), so it returns `Some(false)` iff the VBIOS gate is not
        // closed and `EEN` is valid, and `None` (`NOT_SUPPORTED`) otherwise [D].
        let units = self
            .gv100_ecc_units
            .filter(|_| physical && (self.is_gv100() || self.is_gp102()));
        if units == Some(false) {
            if self.is_gp102() {
                return (self.vbios_ecc_capable != Some(false)
                    && self.flash_inforom().is_some_and(|ir| ir.een_valid))
                .then_some(false);
            }
            if self.flash_inforom().is_some_and(|ir| ir.een_valid) {
                return Some(false);
            }
        }
        let on = self.ecc_enabled || units == Some(true);
        (!physical || (on && self.vbios_ecc_capable != Some(false))).then_some(on)
    }
    /// Neither a virtual nor a simulated GPU.
    pub fn is_physical(&self) -> bool {
        !self.props.is_virtual && !self.props.simulation[3] && !self.props.simulation[4]
    }
    /// 0x20801109 `NV2080_CTRL_CMD_FIFO_GET_INFO` (`_nv057711rm`) on a chip without GSP-RM.
    /// `channels` is the number of channel ids of the GPU. The indices without a proven
    /// value (0, 4, 6 to 9) give 0, as before.
    fn fifo_info_value(&self, index: u32, channels: u32) -> u32 {
        let gv100 = self.is_gv100();
        match index {
            1 => channels,
            // Channels in one group: `_nv040313rm`, `_nv040314rm`.
            2 if gv100 => channel::MAX_GROUP_CHANNELS as u32,
            2 => 32,
            // Subcontexts in one group (`_nv040325rm` GM10x = 1, `_nv040327rm` GM200–GP108 = 2,
            // `_nv040326rm` GV100 = 64 via KernelFifo+0x44d / 0x404030 bits 11:0).
            3 | 10 => match self.maxwell_pascal_chip() {
                Some(profile) => channel::max_subcontexts_for_chip(Some(profile.id)),
                // Not Maxwell or Pascal (Kepler, Turing and later): the values this reported before.
                None if gv100 => channel::MAX_SUBCONTEXTS,
                None if self.arch()[0] == 0x110 => 1,
                None => 2,
            },
            // Default time slice in microseconds: `_nv040210rm`, `_nv040211rm`.
            5 => channel::DEFAULT_TIMESLICE_US as u32,
            _ => 0,
        }
    }
    /// MCLK (kHz) reported for a virtual P-state (`0x2080a026`): the VBIOS P0 rating until a
    /// live sample arrives, then that rating (or the architecture default), unless the live
    /// clock is above it in whole MHz. Stock answers the clock of the VBIOS P-state table
    /// (`_nv050425rm`), in whole MHz: 877 MHz on a V100, whose PLL runs at 877.5 MHz. On Maxwell
    /// (`GM10x` / `GM20x`) the rating comes from P-state Table 4.0 clock domain 3
    /// (`_nv058431rm` -> `_nv050458rm` -> `_nv050425rm`; #1251, #1314).
    ///
    /// Kept out of line so the control handler's stack frame stays within the kernel object's
    /// 1,024-byte limit (`tools/check_kernel_module.py`).
    #[inline(never)]
    pub fn vp_mclk_khz(&self) -> u32 {
        let rating = self.vbios_clocks.map_or(0, |c| c.p0_mclk_khz);
        if !self.live_mclk_observed && rating != 0 {
            return rating;
        }
        let (_, _, default) = Self::arch_clock_defaults(self.boot0);
        let p0 = if rating != 0 { rating } else { default };
        if self.live_mclk_khz / 1000 > p0 / 1000 {
            self.live_mclk_khz
        } else {
            p0
        }
    }

    /// Tesla P4 (`GP104`, `10de:1bb3`).
    pub fn is_tesla_p4(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation, self.pci_device_id >> 16) == (0x130, 4, 0x1bb3)
    }

    /// The clock-reporting scope beyond GP100: the Tesla P40 (`10de:1b38`) and the Tesla P4
    /// (`10de:1bb3`), whose whole reply set is known (`docs/gp102-p40-clock-controls.md`). A
    /// GTX 1060 capture has an unexplained +152 MHz in `0x2080a0a8`.
    pub fn has_tesla_clocks(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation, self.pci_device_id >> 16) == (0x130, 2, 0x1b38)
            || self.is_tesla_p4()
    }

    /// GP102 to GP108, where `0x20809004` answers the domain of the public video clock (NVDCLK in
    /// `0x20809064`) with the SYS clock. Stock names SYS2CLK at 50 % for it, which is the same
    /// clock [O]. No NVD clock is read on these chips. The Tesla P40 answers in stock's domains.
    fn video_clock_is_sys(boot0: u32, pci_device_id: u32) -> bool {
        crate::gpu::chip_arch::BootId::decode(boot0, 0).is_gp10x() && pci_device_id >> 16 != 0x1b38
    }

    /// Activation: reads the VBIOS tables [`GpuFacts::tesla_clocks`] needs into `slot`, the
    /// record kept for this GPU, or clears the reference on another board.
    #[inline(never)]
    pub fn refresh_tesla_clocks(
        &mut self,
        try_rd32: impl FnMut(u64) -> Option<u32>,
        slot: &'static mut crate::rmapi::nvml_ctrl::VbiosTeslaClocks,
    ) {
        self.vbios_tesla_clocks = None;
        if self.has_tesla_clocks() {
            crate::rmapi::nvml_ctrl::read_prom_vbios_tesla_clocks(try_rd32, slot);
        } else if self.is_gv100() {
            crate::rmapi::nvml_ctrl::read_prom_gv100_pstates(try_rd32, slot);
        } else {
            return;
        }
        self.vbios_tesla_clocks = Some(slot);
    }

    /// Whether this board answers `0x20809001`, `0x20809004`, `0x20809019`, `0x20809064`,
    /// `0x2080a026`, `0x2080a060` and `0x2080a0a4`/`a6`/`a7`/`a8`/`a9` in stock's 2x domains. NVML
    /// joins these by domain and row position, so all of them ask this one question. `0x2080a026`
    /// answers from `vbios_clocks`, so that record must agree with the virtual P-states of the
    /// others. `0x20809019` holds the GPC mask, so that must have been read. `0x2080a097` follows
    /// too: it answers for the graphics domain that `0x20809064` names.
    #[inline(never)]
    pub fn tesla_clocks(&self) -> Option<&crate::rmapi::nvml_ctrl::VbiosTeslaClocks> {
        let tables = self.vbios_tesla_clocks?;
        if !self.has_tesla_clocks() || !tables.read || self.tesla_gpc_mask() == 0 {
            return None;
        }
        let clocks = self.vbios_clocks?;
        // GPC2CLK MHz of the selected entry, as GPCCLK kHz. The reader bounded the selectors.
        let gpc_khz = |selector: usize| {
            let index = usize::from(tables.vpstate_selectors[selector]);
            tables
                .vpstates
                .get(index)
                .map_or(0, |v| u32::from(v[0]) * 500)
        };
        (clocks.base_gpc_khz == gpc_khz(0)
            && clocks.boost_gpc_khz == gpc_khz(1)
            && clocks.cuda_max_gpc_khz == gpc_khz(5)
            // 0x2080a026 gives the P0 memory clock with each of the three; an entry with 0 names none.
            && [0, 1, 5].into_iter().all(|selector| {
                let index = usize::from(tables.vpstate_selectors[selector]);
                let mclk = tables.vpstates.get(index).map_or(0, |v| u32::from(v[2]) * 1000);
                mclk == 0 || mclk == clocks.p0_mclk_khz
            }))
        .then_some(tables)
    }

    /// Graphics clock domain ID for `0x20809029`/`0x20809030` on physical pre-GSP boards whose
    /// static-zero client clock domains are verified against stock 580.178.04.
    pub fn pre_gsp_clk_domains_gpc(&self) -> Option<u32> {
        if !self.is_physical() {
            return None;
        }
        if self.is_gv100() {
            Some(crate::gpu::gsp_clk_offset::CLK_DOMAIN_GPCCLK)
        } else if self.tesla_clocks().is_some() {
            Some(crate::gpu::gsp_clk_offset::CLK_DOMAIN_GPC2CLK)
        } else {
            None
        }
    }

    /// The active GPCs, 0 when they are not known.
    fn tesla_gpc_mask(&self) -> u32 {
        self.gpc_mask.unwrap_or(0)
    }

    /// Whether an activation reads the list of retired pages from the flash file system: Pascal and
    /// GV100 (whose own activation path always does). Stock's reader `_nv037253rm` has no chip test
    /// (stock divergence SD-128).
    pub fn has_flash_page_list(&self) -> bool {
        self.arch()[0] == 0x130 || self.is_gv100()
    }
    /// Pascal family (`GP100`..`GP108`, `0x130`).
    pub fn is_pascal(&self) -> bool {
        self.arch()[0] == 0x130
    }
    /// ECC is on, and only the DRAM error counters are read: on Pascal nothing reads the counters of the graphics
    /// memories and of L2, so their counts are not known (stock divergence SD-148).
    fn counts_dram_ecc_only(&self) -> bool {
        self.is_pascal() && self.ecc_enabled
    }
    /// Records a live temperature reading (`None` clears back to unknown).
    pub fn set_temp_celsius(&mut self, reading: Option<i32>) {
        self.temp_celsius = reading.unwrap_or(0);
        self.temp_celsius_known = reading.is_some();
    }

    /// Returns the last valid temperature recorded via [`Self::set_temp_celsius`], preserving
    /// `Some(0)` and negative readings while failing closed (`None`) when unknown or cleared.
    pub const fn known_temp_celsius(&self) -> Option<i32> {
        if self.temp_celsius_known {
            Some(self.temp_celsius)
        } else {
            None
        }
    }

    /// Tesla P100 (`GP100`, `0x130:0`).
    pub fn is_gp100(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation) == (0x130, 0)
    }
    /// GP102 (`0x130:2`, e.g. GTX 1080 Ti / Tesla P40).
    pub fn is_gp102(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation) == (0x130, 2)
    }
    /// Shortest TSG timeslice in microseconds that 0xa06c0103 takes: 60 on GP102..GP108, no minimum
    /// elsewhere. KernelFifo slot 0x130 of 580.178.04, which `_nv040216rm` compares the request
    /// with (`_nv040409rm` returns 60, `_nv040408rm` 0).
    pub fn min_timeslice_us(&self) -> u64 {
        match self.arch() {
            [0x130, 2 | 4 | 6 | 7 | 8, _] => 60,
            _ => 0,
        }
    }
    /// Hardware partition/subpartition/LTC geometry for Pascal `0xc0e1` (`GP100_SUBDEVICE_FB`)
    /// controls (`_nv005807rm`, `_nv044860rm`, `_nv045244rm`, `_nv044867rm`..`_nv044869rm`).
    pub fn c0e1_ecc_geometry(&self) -> crate::rmapi::nvml_ctrl::C0e1EccGeometry {
        let (partition_count, subpartition_count, ltc_slice_count, geometry_valid) = match self
            .fb_geo
            .and_then(|geo| Self::fb_geo_ecc_layout(geo).map(|(parts, subp, _)| (geo, parts, subp)))
        {
            Some((geo, parts, subp)) => {
                let slices = geo
                    .lts_count
                    .checked_div(geo.ltc_count)
                    .map_or(2, |s| s.clamp(1, 2));
                (parts, subp, slices, true)
            }
            None => match self.ecc_active_subp_mask.filter(|&m| m != 0) {
                Some(mask) => {
                    let (parts, subp) = Self::subp_mask_ecc_layout(mask);
                    (parts, subp, 2, true)
                }
                None if self.is_gp100() => (16, 2, 2, true),
                None => (0, 0, 0, false),
            },
        };
        let is_gp100 = self.is_gp100();
        crate::rmapi::nvml_ctrl::C0e1EccGeometry {
            partition_count,
            subpartition_count,
            ltc_slice_count,
            dram_ecc_enabled: self.ecc_enabled,
            // `_nv005807rm` sets OBJFB+0x1332 (LTC ECC) only on GP100 (chip index 0x1d);
            // GP102/GP104+ clear OBJFB+0x1332.
            ltc_ecc_enabled: is_gp100 && self.ecc_enabled,
            is_gp100,
            geometry_valid,
            ecc_disabled_known: self.ecc_raw_enabled == Some(false),
        }
    }
    /// Active FBPA subpartition mask used to map logical `0xc0e1` partition indices onto
    /// physical FBPA BAR0 indices (or `0` when 1:1 physical == logical applies).
    /// Shares `known_live_ecc_subp_mask` with `c0e1_ecc_geometry` so `partition_count` and
    /// logical-to-physical mapping always derive from the same authoritative geometry source.
    pub fn c0e1_active_subp_mask(&self) -> u32 {
        self.known_live_ecc_subp_mask().unwrap_or(0)
    }
    /// The InfoROM read from the flash file system, which answers the board-info, image and
    /// object-version queries on Maxwell, Pascal and GV100; `None` on other architectures, or when
    /// it was not found. Stock 580.178.04 runs these handlers on GM107 through GV100 (chip HAL
    /// 0x18 through 0x23).
    pub fn flash_inforom(&self) -> Option<&'static crate::gpu::gp100_inforom::Gp100InfoRom> {
        let architecture = self.arch()[0];
        self.gp100_inforom.filter(|ir| {
            ir.found
                && (crate::gpu::inforom_locate::mounts_ri_inforom(architecture) || self.is_gv100())
        })
    }
    /// Whether `0x2080012f` shows units 0 (FBPA) and 1 (L2) enabled, for a physical GV100 only.
    fn gv100_fb_ecc_on(&self) -> Option<bool> {
        (self.is_physical() && self.is_gv100()).then(|| self.ecc_units_enabled() == Some(true))
    }
    /// What stock answers to `0x2080b402` on a GV100 for a unit, a location and a sublocation [D], for units 0 to 39 also
    /// [O]. `_nv057610rm` picks the handler by the unit. The two ECC tests come before the test of the place. Without an
    /// Nvlink object stock faults for units 0x20 to 0x23 (stock divergence SD-159).
    fn gv100_ecc_place(&self, fb_ecc_on: bool, unit: u32, loc: u32, subloc: u32) -> NvStatus {
        let exists = match unit {
            // `_nv044862rm`: the L2 slices of each LTC, and the two halves of each enabled FBPA. Past the last FBPA
            // stock answers OK without a count and does not look at the sublocation.
            8 | 9 if !fb_ecc_on => return status::NOT_SUPPORTED,
            8 | 9 => fb_topology_for_gpu(self, self.fb_geo).is_some_and(|fb| match unit {
                8 => loc < fb.ltc_count && subloc < fb.lts_count / fb.ltc_count,
                _ => loc >= fb.partition_mask.count_ones() || subloc < 2,
            }),
            // `_nv031952rm`: the location is a logical GPC, and the sublocation a TPC (`_nv033002rm`), or for unit 0xb
            // one unit in each GPC (`_nv033568rm`). For three units stock ignores it. Without the GPC table both of
            // stock's counts are 0, so no place exists.
            0 | 1 | 3 | 4 | 7 | 0xa | 0xb | 0xf | 0x10 | 0x12 => self.gr_fs.is_some_and(|fs| {
                loc < fs.gpc_mask.count_ones()
                    && match unit {
                        0xa | 0xf | 0x10 => true,
                        0xb => subloc == 0,
                        _ => fs
                            .tpc_masks
                            .get(loc as usize)
                            .is_some_and(|tpcs| subloc < tpcs.count_ones()),
                    }
            }),
            2 | 5 | 6 | 0x1c | 0x1d | 0x24.. => false,
            // The GV100 handlers of the other units only return this status, and `_nv044862rm` finds 0x19 and 0x1a off [O].
            // The handler of 0x11 was not found; its answer is [O] only.
            _ => return status::NOT_SUPPORTED,
        };
        if exists {
            status::OK
        } else {
            status::INVALID_ARGUMENT
        }
    }
    /// The value of `0x20800102` index `0x11`: whether the board's product name is a Tesla-branded SKU. The index
    /// (`TESLA_GRID_VWS_CAPABILITY`) is non-zero only on those boards, which is what lets
    /// unmodified `libnvidia-ml` report `Product Brand: Tesla` on V100/P100 and `GeForce`
    /// on a P106-090 (`10de:1c09`) instead of branding every GPU as Tesla. Stock 580.196.07 answers 0 on a Tesla M10
    /// (8 dies) and NVML then takes the brand from `0x00800294`, which is Quadro there (`brand_caps`).
    pub fn is_tesla_brand(&self) -> bool {
        use crate::le::idx::eq;
        let device = (self.pci_device_id >> 16) as u16;
        let subvendor = (self.pci_subsystem_id & 0xffff) as u16;
        let subdevice = (self.pci_subsystem_id >> 16) as u16;
        if (device, subdevice) == (0x13bd, 0x1160) {
            return false;
        }
        let Some(product) = crate::hardware::product(device, subvendor, subdevice) else {
            return false;
        };
        let name = product.name.as_bytes();
        let name = match name.get(..7) {
            Some(prefix) if eq(prefix, b"NVIDIA ") => &name[7..],
            _ => name,
        };
        match name.get(..5) {
            Some(prefix) => eq(prefix, b"Tesla"),
            None => false,
        }
    }
    /// The board's power policy envelope: VBIOS `PWR_POLICY` limits when captured,
    /// falling back to `nvml_ctrl::pwr_limits_for_board`.
    pub fn pwr_limits(&self) -> crate::rmapi::nvml_ctrl::PwrLimits {
        self.vbios_pwr_limits.unwrap_or_else(|| {
            crate::rmapi::nvml_ctrl::pwr_limits_for_board(self.arch(), self.pci_device_id)
        })
    }
    /// [`Self::pwr_limits`] when they are limits of this board: the common fallback is a V100's.
    fn own_pwr_limits(&self) -> Option<crate::rmapi::nvml_ctrl::PwrLimits> {
        let limits = self.pwr_limits();
        let a_v100s = self.vbios_pwr_limits.is_none()
            && !self.is_gv100()
            && limits == crate::rmapi::nvml_ctrl::GV100_PWR_LIMITS;
        (!a_v100s).then_some(limits)
    }
    /// What the power policy controls answer from.
    fn with_pwr_policies<R>(
        &self,
        answer: impl FnOnce(crate::rmapi::nvml_ctrl::PwrPolicies<'_>) -> R,
    ) -> R {
        use crate::rmapi::nvml_ctrl::PwrPolicies;
        let limits = self.own_pwr_limits();
        match self.vbios_pwr_policy {
            Some(table) => table.with_table(|table| answer(PwrPolicies { table, limits })),
            None => answer(PwrPolicies {
                table: None,
                limits,
            }),
        }
    }
    fn pwr_limit_in_force(&self) -> Option<u32> {
        self.with_pwr_policies(|policies| policies.limit_in_force(self.power_limit_mw))
    }
    /// Applies VBIOS `PWR_POLICY` limits discovered during bring-up. With no explicit
    /// operator request (`power_limit_request_mw == 0`) the effective cap follows
    /// `limits.default_mw`; otherwise the preserved request is clamped into
    /// `[limits.min_mw, limits.max_mw]`. Ignores malformed bounds.
    pub fn set_vbios_pwr_limits(&mut self, limits: crate::rmapi::nvml_ctrl::PwrLimits) {
        if !limits.is_ordered() {
            return;
        }
        self.vbios_pwr_limits = Some(limits);
        self.power_limit_mw = if self.power_limit_request_mw != 0 {
            limits.retarget(self.power_limit_request_mw, false)
        } else {
            limits.default_mw
        };
    }
    /// Clears any cached VBIOS `PWR_POLICY` limits so the board falls back to
    /// `nvml_ctrl::pwr_limits_for_board`. A preserved explicit operator request stays
    /// stored and is clamped into the fallback envelope; without one the effective cap
    /// follows the fallback default. A reset (`request == 0`) therefore does not turn
    /// into an override on a later envelope change.
    pub fn clear_vbios_pwr_limits(&mut self) {
        self.vbios_pwr_limits = None;
        let fallback = self.pwr_limits();
        self.power_limit_mw = if self.power_limit_request_mw != 0 {
            fallback.retarget(self.power_limit_request_mw, false)
        } else {
            fallback.default_mw
        };
    }
    /// The floorsweeping for the per-GPC controls `0x20801234`, `0x20801237` and `0x20800139`. Before
    /// GSP-RM it is what the fuses say, or nothing. A GSP-RM GPU has no fuse words here and keeps the
    /// fixed layout that it always answered.
    fn gr_fs_or_gsp_layout(&self) -> Option<GrFloorsweeping> {
        let layout = GrFloorsweeping {
            gpc_mask: 0x3f,
            tpc_masks: [0x7f, 0x7f, 0x7f, 0x7f, 0x3f, 0x3f, 0, 0],
        };
        self.gr_fs.or(self.uses_gsp_rm().then_some(layout))
    }
    /// Any pre-GSP GPU (Maxwell GM10x/GM20x, Pascal GP100..GP108, Volta GV100, Xavier GV11B).
    pub fn is_pre_gsp(&self) -> bool {
        matches!(self.arch()[0], 0x0e0 | 0x110 | 0x120 | 0x130 | 0x140) || self.is_gv11b()
    }
    /// An Ampere GA10x GPU (GA102..GA107), driven through GSP-RM.
    pub fn is_ga10x(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        architecture == 0x170 && implementation >= 2
    }
    /// Any Turing through Rubin GPU (`arch >= 0x160`) driven through GSP-RM.
    pub fn uses_gsp_rm(&self) -> bool {
        let [architecture, _, _] = self.arch();
        architecture >= 0x160
    }
    /// Whether the display fuse was read, and not with a word of a failed read.
    pub fn display_fuse_read(&self) -> bool {
        let failed = crate::gpu::bar0_poll::is_pri_fault_word;
        self.display_fuse.is_some_and(|fuse| !failed(fuse.fuse))
    }
    /// Publishes the copy-engine map that `words` gave.
    pub fn publish_ce(&mut self, mapping: CeMapping, words: &[u32; kernel_ce::REGISTERS.len()]) {
        self.ce_words = CeMapping::words_read(self.arch(), words);
        self.ce = CeState::Loaded(mapping);
    }
    /// Publishes a geometry of [`FbGeometry::decode`].
    pub fn publish_fb_geo(&mut self, geometry: FbGeometry, rests_on: u16) {
        self.fb_words = rests_on;
        self.fb_geo = Some(geometry);
        self.props.l2_cache.total_l2_bytes = geometry.l2_cache_bytes;
    }
    /// Publishes GP104 framebuffer geometry decoded from [`crate::gpu::rom_bit::gp104_ram_type`]
    /// and [`crate::gpu::gp104_framebuffer::Gp104FramebufferGeometry::read`], preserving any
    /// `partition_mask` and `active_subp_mask` already decoded by [`Self::publish_fb_geo`] or
    /// verified fuse-only ECC state (`ecc_active_subp_mask`).
    pub fn publish_gp104_fb_geometry(
        &mut self,
        ram_type: u32,
        geometry: crate::gpu::gp104_framebuffer::Gp104FramebufferGeometry,
    ) {
        let active_subp_mask = self
            .fb_geo
            .map(|geo| geo.active_subp_mask)
            .filter(|&m| m != 0)
            .or_else(|| self.ecc_active_subp_mask.filter(|&m| m != 0))
            .unwrap_or(0);
        let partition_mask = self
            .fb_geo
            .map(|geo| geo.partition_mask)
            .filter(|&m| m != 0)
            .or_else(|| {
                (active_subp_mask != 0)
                    .then(|| u32::from(Self::subp_mask_to_fbpa_mask(active_subp_mask)))
            })
            .unwrap_or(0);
        self.publish_fb_geo(
            FbGeometry {
                bus_width: geometry.bus_width_bits,
                ram_type,
                fbp_count: geometry.fbp_count,
                fbp_mask: geometry.fbp_mask,
                partition_mask,
                l2_cache_bytes: geometry.l2_bytes,
                ltc_count: geometry.ltc_count,
                lts_count: geometry.lts_count,
                active_subp_mask,
            },
            self.fb_words,
        );
    }
    /// Reads `vbios_nvenc_flags` from the PROM. A failed read keeps what an earlier one gave.
    #[inline(never)]
    pub fn read_vbios_nvenc_flags(&mut self, rd32: impl FnMut(u64) -> Option<u32>) {
        match crate::rmapi::nvml_ctrl::read_prom_nvenc_flags(rd32) {
            Some(flags) => {
                self.vbios_nvenc_flags = flags.or(self.vbios_nvenc_flags);
                self.vbios_nvenc_flags_failed = false;
            }
            None => self.vbios_nvenc_flags_failed = self.vbios_nvenc_flags.is_none(),
        }
    }
    /// Whether this pre-GSP GPU has at least one MSENC/NVENC engine (`_nv022247rm`).
    /// `GM108` and `GP108` have none and return `NOT_SUPPORTED`.
    pub fn has_nvenc_engine(&self) -> bool {
        use crate::gpu::legacy_hal::chip::ChipId;
        self.is_gv100()
            || matches!(
                self.maxwell_pascal_chip().map(|profile| profile.id),
                Some(
                    ChipId::Gm107
                        | ChipId::Gm200
                        | ChipId::Gm204
                        | ChipId::Gm206
                        | ChipId::Gp100
                        | ChipId::Gp102
                        | ChipId::Gp104
                        | ChipId::Gp106
                        | ChipId::Gp107
                )
            )
    }
    /// Whether this pre-GSP GPU has an OBJBSP/NVDEC engine (`_nv018405rm`).
    /// `GM107`, `GM200..GM206`, `GP100..GP108`, and `GV100` have one; `GM108` has none.
    pub fn has_nvdec_engine(&self) -> bool {
        use crate::gpu::legacy_hal::chip::ChipId;
        self.has_nvenc_engine()
            || self
                .maxwell_pascal_chip()
                .is_some_and(|profile| profile.id == ChipId::Gp108)
    }
    /// Whether stock's `gpu+0x608` strap HAL reads `0x22408` video-capability bits:
    /// Pascal (`_nv031120rm`, `GP100..GP108`) and Volta (`_nv031121rm`, `GV100`) do;
    /// Maxwell (`_nv031119rm`) returns 0.
    pub fn has_video_strap_bits(&self) -> bool {
        use crate::gpu::legacy_hal::chip::ChipId;
        self.is_gv100()
            || matches!(
                self.maxwell_pascal_chip().map(|profile| profile.id),
                Some(
                    ChipId::Gp100
                        | ChipId::Gp102
                        | ChipId::Gp104
                        | ChipId::Gp106
                        | ChipId::Gp107
                        | ChipId::Gp108
                )
            )
    }
    /// Whether stock's `gpu+0x608` strap HAL reads `0x22408` bits 29 and 31 for NVENC caps:
    /// Pascal (`_nv031120rm`, excluding `GP108` which has no NVENC) and Volta (`_nv031121rm`) do;
    /// Maxwell (`_nv031119rm`) returns 0.
    pub fn has_nvenc_strap_bits(&self) -> bool {
        self.has_nvenc_engine() && self.has_video_strap_bits()
    }
    /// Whether this chip has attach register `index` (`node::ATTACH_REGISTERS`): Maxwell, Pascal and GV100 have the
    /// branding registers, only GV100 the Titan fuse, pre-GSP NVENC chips the `0x21610` fuse, and Pascal/GV100 the
    /// `0x22408` strap word.
    pub(super) fn has_attach_register(&self, index: usize) -> bool {
        use super::node::{ATTACH_NVENC, ATTACH_VGX_FUSE};
        match index {
            0..ATTACH_VGX_FUSE => true,
            ATTACH_VGX_FUSE..=43 => self.is_gv100() || self.maxwell_pascal_chip().is_some(),
            44 => self.is_gv100(),
            ATTACH_NVENC => self.has_nvenc_engine(),
            46 => self.has_nvenc_strap_bits(),
            _ => false,
        }
    }
    /// Whether the next open reads attach register `index`: what it gives is not there, or it came unread. A
    /// value that needs more than one register reads all of them again. The registers without a fact of their own
    /// that shows a good read are also read with the first read of the display fuse, the copy engines and the
    /// floorsweeping words.
    pub(super) fn lacks_attach_register(&self, index: usize) -> bool {
        use super::node::{ATTACH_FB, ATTACH_NVENC, ATTACH_VGX_FUSE};
        let display = !self.display_fuse_read();
        let ce = self.ce == CeState::Unknown;
        let floorsweeping = self.gr_fs.is_none();
        let bits = |from: usize, to: usize| (1u64 << to) - (1u64 << from);
        let group = match index {
            0..2 => bits(0, 2),
            2..13 => bits(2, 13),
            ATTACH_FB..ATTACH_VGX_FUSE => bits(ATTACH_FB, ATTACH_VGX_FUSE),
            ATTACH_VGX_FUSE..ATTACH_NVENC => bits(ATTACH_VGX_FUSE, ATTACH_NVENC),
            _ => 1 << index,
        };
        let unread = self.attach_unread & group != 0;
        match index {
            0..2 => display,
            2..13 => ce || unread,
            13..22 => floorsweeping,
            ATTACH_VGX_FUSE..ATTACH_NVENC => {
                (!self.vgx_fuse_read || unread) && self.has_attach_register(index)
            }
            ATTACH_NVENC..47 => self.nvenc_caps_words.is_none() && self.has_attach_register(index),
            _ => display || ce || floorsweeping || unread,
        }
    }
    /// Whether an unread attach register `index` leaves a value of this chip missing that no fact of its own
    /// shows. The others: nothing reads the JTAG word 0; the display fuse, the floorsweeping words and the NVENC
    /// words have their own facts; a chip does not take the copy-engine map from words outside its window, the
    /// NVLink state from a chip without NVLink, or the geometry from the words of the other generation.
    pub(super) fn attach_word_decides(&self, index: usize) -> bool {
        use super::node::{ATTACH_FB, ATTACH_NVENC, ATTACH_VGX_FUSE};
        let arch = self.arch();
        let maxwell = matches!(arch[0], 0x110 | 0x120);
        match index {
            0..=1 | 13..=21 => false,
            2..13 => CeMapping::words_used(arch) >> (index - 2) & 1 != 0,
            23..=28 => arch[0] == 0x140 || arch[..2] == [0x130, 0],
            ATTACH_FB..ATTACH_VGX_FUSE => match index - ATTACH_FB {
                6 | 10 => maxwell,
                7..=9 => !maxwell,
                _ => true,
            },
            ATTACH_NVENC..47 => false,
            _ => self.has_attach_register(index),
        }
    }
    /// Whether the display engine is known to be unusable: fused off, or its fuse gave a failed read. A
    /// fuse that was not read yet says nothing.
    pub fn display_ruled_out(&self) -> bool {
        self.display_fuse
            .is_some_and(|fuse| !fuse.display_present())
    }
    /// Whether this GPU admits display RM objects (`0x0073`, `0xc370`, `0xc372`,
    /// NvDisplay channels) and display ContextDMA binding: true for GSP-RM GPUs and
    /// for pre-GSP GPUs whose `DisplayFuse` confirmed display hardware is present.
    pub fn allows_display_rm_objects(&self) -> bool {
        self.uses_gsp_rm() || self.display_fuse.is_some_and(|fuse| fuse.display_present())
    }
    /// Whether stock gives this board virtual heads in place of a display engine (`_nv030928rm`). It decides by a list of
    /// PCI ids (`_nv030279rm`), here the GV100 and GM107 part: Tesla V100 boards and the Tesla M10, but no TITAN V and no
    /// Quadro GV100. The display fuse must say that there is no display engine; one that was not read, or reads as a fault,
    /// says nothing. A Tesla M10 has the fuse set (`0x21c04` = 1 on 8 dies), and stock 580.196.07 answers as for a V100.
    fn has_virtual_heads(&self) -> bool {
        let device = self.pci_device_id >> 16;
        let subsystem = self.pci_subsystem_id >> 16;
        let listed = (self.is_gv100()
            && (matches!(device, 0x1db1 | 0x1db3..=0x1db6)
                || (device, subsystem) == (0x1df6, 0x13d6)))
            || (self.is_gm107() && (device, subsystem) == (0x13bd, 0x1160));
        listed
            && self.display_fuse.is_some_and(|fuse| {
                !crate::gpu::bar0_poll::is_pri_fault_word(fuse.fuse) && fuse.fuse & 1 != 0
            })
    }
    /// Whether the class list has `NVA083_GRID_DISPLAYLESS`. Stock's PreInit deletes the class unless the board has
    /// virtual heads (`_nv030928rm`). Still listed on the chips that this rule was not read for.
    fn lists_displayless_class(&self) -> bool {
        !self.swept
            || !matches!(self.arch()[0], 0x110 | 0x120 | 0x130 | 0x140)
            || self.has_virtual_heads()
    }
    /// R580 keeps GR0 and SW on AD10x. Indexed CE and media rows additionally
    /// require the live FIFO and capability reports of the target GPU.
    fn ada_engine_classes(
        &self,
        gpu: u32,
        live: &mut dyn Engine,
        engine: u32,
    ) -> Option<impl Iterator<Item = (u32, u32)> + use<>> {
        use crate::gpu::class_list_gmc::{ad10x_db_580, Eng};
        use crate::rmapi::abi::{self, Abi};
        let [0x190, implementation, _] = self.arch() else {
            return None;
        };
        if self.props.is_virtual || abi::current() != Abi::R580 {
            return None;
        }
        let db = ad10x_db_580(implementation)?;
        let descriptor = kernel_ce::engine_descriptor(engine)?;
        let selected = match engine {
            channel::ENGINE_GR0 => Eng::Gr(channel::ENGINE_GR0),
            0x22 => Eng::Sw,
            _ => {
                let &(_, row) = db
                    .iter()
                    .find(|(_, tag)| tag.r580_class_query_instance() == Some(engine))?;
                live.r580_class_engine_kept(gpu, row).then_some(row)?
            }
        };
        Some(
            db.iter()
                .filter_map(move |&(class, tag)| (tag == selected).then_some((class, descriptor))),
        )
    }

    /// Limit the observed R580 class order to the captured Quadro RTX 6000 identity.
    /// The live topology decides which indexed engines survived bring-up.
    pub(super) fn tu102_class_engine(
        &self,
        engine: u32,
        kept: impl FnOnce(crate::gpu::class_list_gmc::Eng) -> bool,
    ) -> bool {
        use crate::gpu::class_list_gmc::Eng;
        use crate::rmapi::abi::{self, Abi};
        if self.boot0 != 0x1620_00a1
            || self.pci_device_id != 0x1e30_10de
            || self.pci_subsystem_id != 0x12ba_10de
            || self.props.is_virtual
            || abi::current() != Abi::R580
        {
            return false;
        }
        match engine {
            channel::ENGINE_GR0 | 0x22 => true,
            channel::ENGINE_COPY0..=0x0d => kept(Eng::Ce(engine)),
            channel::ENGINE_NVDEC0 => kept(Eng::Nvdec(engine)),
            channel::ENGINE_NVENC0 => kept(Eng::Nvenc(engine)),
            _ => false,
        }
    }

    /// `gpuGetClassList` of this board: [`class_db::write_class_list`] without the classes that stock deletes for it.
    fn write_classes(
        &self,
        stage: Stage,
        capacity: u32,
        list: Option<&mut [u8]>,
    ) -> Result<u32, NvStatus> {
        let displayless = self.lists_displayless_class();
        let records = class_db::records_for_arch(self.arch(), stage)
            .filter(|&(class, _)| displayless || class != CLASS_GRID_DISPLAYLESS);
        class_db::write_class_list(records, capacity, list)
    }
    /// Architecture `DisplayProfile` for this GPU, when `boot0` resolves to a known family.
    pub fn display_profile(&self) -> Option<crate::gpu::display::DisplayProfile> {
        let [architecture, implementation, _] = self.arch();
        let boot42_arch = architecture >> 4;
        let family = crate::gpu::chip_arch::ArchFamily::from_boot42_arch(boot42_arch)?;
        Some(crate::gpu::display::DisplayProfile::for_chip(
            family,
            boot42_arch,
            implementation,
        ))
    }
    /// Whether this GPU admits a specific display RM class `rm_class`: GSP-RM GPUs preserve
    /// existing GSP routing, while pre-GSP GPUs require both a confirmed unfused `DisplayFuse`
    /// and that `rm_class` is supported by this GPU's architecture `DisplayProfile`.
    pub fn allows_display_rm_class(&self, rm_class: u32) -> bool {
        if self.uses_gsp_rm() {
            return true;
        }
        if !self.display_fuse.is_some_and(|fuse| fuse.display_present()) {
            return false;
        }
        self.display_profile()
            .is_some_and(|p| p.supports_rm_class(rm_class))
    }
    /// Any Turing–Blackwell GPU driven through GSP-RM (`TU10x`/`TU11x`, `GA100`/`GA10x`,
    /// `AD10x`, `GH100`, `GB10x`/`GB20x`).
    pub fn is_gsp_rm(&self) -> bool {
        matches!(
            self.arch()[0],
            0x160 | 0x170 | 0x180 | 0x190 | 0x1a0 | 0x1b0
        )
    }
    /// `NV2080_CTRL_CMD_FB_GET_SEMAPHORE_SURFACE_LAYOUT` (`0x2080_1352`,
    /// `subdeviceCtrlCmdGbGetSemaphoreSurfaceLayout_IMPL` `0x257160`) caps:
    /// bit 0 = `isMonitoredFenceSupported`, bit 1 = `is64BitSemaphores`.
    /// Volta (`0x140`) / Turing (`0x160`) -> `0`; Ampere (`0x170`) and newer -> `0x3`.
    pub fn semsurf_caps(&self) -> u32 {
        let [architecture, _, _] = self.arch();
        if architecture >= 0x170 {
            0x3
        } else {
            0x0
        }
    }
    /// Tegra194 Xavier integrated Volta GPU (`GV11B`, `0x150:0xb` / `0x15b`).
    pub fn is_gv11b(&self) -> bool {
        let [architecture, implementation, _] = self.arch();
        (architecture, implementation) == (0x150, 0xb)
    }
    /// Discrete (`GV100`) or integrated Xavier (`GV11B`) Volta GPU.
    pub fn is_volta(&self) -> bool {
        self.is_gv100() || self.is_gv11b()
    }
    /// P8/P0 cutoff on the live GPC clock (kHz); a clock below it is reported as P8.
    ///
    /// This is an approximation of this driver. Stock does not use a clock here: `_nv058389rm`
    /// (0x20802068) returns the P-state of the performance level that is stored as current [D].
    ///
    /// - GP100: 0, so never P8. This is shown for the Tesla P100 only: one VBIOS image
    ///   (86.00.41.00.06) has one performance level, P0 [D], and stock shows four boards with
    ///   86.00.4D.00.01 in P0 at 405 MHz [O]. The levels of a Quadro GP100 are not known.
    /// - GP10x: NDIV 74 at its step of `405 MHz / 32`. An idle desktop GP107 in P8 can request
    ///   NDIV 48 (`607.5 MHz`), which a fixed 555 MHz cutoff misclassifies as P0.
    /// - Others: `555_000`, GV100's NDIV 74 at 7.5 MHz.
    pub fn p8_ceiling_khz(boot0: u32) -> u32 {
        let boot_id = crate::gpu::chip_arch::BootId::decode(boot0, 0);
        match (boot_id.boot0_arch, boot_id.boot0_impl) {
            (0x130, 0) => 0,
            (0x130, _) => 74 * 405_000 / 32,
            _ => 555_000,
        }
    }
    /// Current performance state index (`0` for `P0`, `8` for `P8`) derived from the
    /// idle P-state governor flag and live GPC clock (kHz). `boot0` selects the
    /// NAFLL step whose NDIV-74 ceiling bounds P8; a chip with a zero ceiling
    /// (`GP100`, P0-only) is always `P0`, even when the low-power flag is set.
    pub fn pstate_index_for(low_power: bool, live_gpc_khz: u32, boot0: u32) -> u32 {
        let ceiling_khz = Self::p8_ceiling_khz(boot0);
        if ceiling_khz == 0 {
            return 0;
        }
        if low_power || (live_gpc_khz > 0 && live_gpc_khz < ceiling_khz) {
            8
        } else {
            0
        }
    }
    /// Current performance state index (`0` for `P0`, `8` for `P8`) for this GPU.
    pub fn current_pstate_index(&self) -> u32 {
        self.pstate_index_at(self.live_pstate_low_power, self.live_gpc_khz)
    }

    /// [`Self::pstate_index_for`] for this board at the live GPC clock `live_gpc_khz`. On a Tesla
    /// P4 whose VBIOS P-state table was read ([`Self::tesla_clocks`]) the clocks are compared with
    /// that table's P8 level instead ([`Self::tesla_p4_pstate_index`]).
    pub fn pstate_index_at(&self, low_power: bool, live_gpc_khz: u32) -> u32 {
        if low_power {
            return Self::pstate_index_for(true, live_gpc_khz, self.boot0);
        }
        self.tesla_p4_pstate_index(live_gpc_khz)
            .unwrap_or_else(|| Self::pstate_index_for(false, live_gpc_khz, self.boot0))
    }

    /// Tesla P4: P8 while the live clocks are those of the VBIOS P8 level, else P0 (stock divergence
    /// SD-5487). `None` without the P-state table or a GPC reading.
    ///
    /// The P4's P0 level starts at the P8 graphics clock (P-state table 5.0: GPC2CLK 911 MHz in P8,
    /// 911..3062 MHz in P0 [D], equal to stock's `0x2080a0a7` [O]), so the GPC clock alone cannot
    /// tell the two apart, and the NDIV-74 cutoff of [`Self::p8_ceiling_khz`] (936 MHz) called a P0
    /// at the 885 MHz base clock P8. The memory clock is the one that differs: 405 MHz in P8,
    /// 3003 MHz in P0 [D][O]. So the board is in P8 only when its graphics clock is at most the P8
    /// maximum and its memory clock, when one was read, is nearer the P8 than the P0 memory clock.
    /// The graphics clock is the NAFLL request word, which can read one NDIV step above the clock
    /// stock shows ([`crate::gpu::nafll_clock`]); two steps of margin allow for that.
    fn tesla_p4_pstate_index(&self, live_gpc_khz: u32) -> Option<u32> {
        /// Two NDIV steps of the GP10x NAFLL (`405 MHz / 32` each), in kHz.
        const GPC_MARGIN_KHZ: u32 = 2 * 405_000 / 32;
        const GPC2CLK: usize = 0;
        const MCLK: usize = 2;
        if !self.is_tesla_p4() || live_gpc_khz == 0 {
            return None;
        }
        let [p8, p0] = &self.tesla_clocks()?.pstates;
        // GPC2CLK MHz is twice the GPC clock: MHz * 1000 / 2 kHz.
        let p8_gpc_max_khz = u32::from(p8[GPC2CLK][1]) * 500;
        let (p8_mclk_max, p0_mclk_min) = (u32::from(p8[MCLK][1]), u32::from(p0[MCLK][0]));
        if p8_gpc_max_khz == 0 || p8_mclk_max == 0 || p0_mclk_min <= p8_mclk_max {
            return None;
        }
        let mclk_split_khz = (p8_mclk_max + p0_mclk_min) * 500;
        let gpc_is_p8 = live_gpc_khz <= p8_gpc_max_khz + GPC_MARGIN_KHZ;
        let mclk_is_p8 = self
            .live_mclk_sample_khz()
            .is_none_or(|khz| khz <= mclk_split_khz);
        Some(if gpc_is_p8 && mclk_is_p8 { 8 } else { 0 })
    }

    /// The memory clock of the last successful live reading (kHz); `None` before one, or when the
    /// last reading failed. The architecture seed is never one.
    pub fn live_mclk_sample_khz(&self) -> Option<u32> {
        (self.live_mclk_observed && self.mclk_state == crate::gpu::telemetry_validity::State::Valid)
            .then_some(self.live_mclk_khz)
            .filter(|&khz| khz != 0)
    }
}

/// System-wide inputs of the commands above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemProps {
    /// System object +0x67 (0x27b).
    pub memop: bool,
    /// System object +0x6c, +0x6d, +0x6e (0x136).
    pub fabric: [bool; 3],
    /// System object +0xa4, +0xa5, +0xa7, +0xa8: confidential-computing state of the CPU
    /// side, which the original takes from the `os_cc_*` probes at construction.
    pub cc: [bool; 4],
    /// `os_is_grid_supported()`.
    pub grid_supported: bool,
    /// The chipset object (system+0x208): inputs of the host capabilities (0x801402).
    pub chipset: Chipset,
    /// Whether `cpu_info` has been populated from the host OS.
    pub cpu_info_valid: bool,
    /// Host CPU facts reported by `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO` (0x102).
    pub cpu_info: crate::rmapi::client::HostCpuInfo,
    /// Enable the GV100-only 0x20801210 compute-mode context-image write.
    pub v100_cilp: bool,
    /// Opt-in `v100_bar1_p2p`: PCIe peer video memory of a GV100 pair maps through the owner's BAR1
    /// identity window instead of the P2P mailbox (stock divergence SD-5488).
    pub v100_bar1_p2p: bool,
    /// `OBJSYS::rmInstanceId`: the wall-clock time of the module load in microseconds, reported by 0x139.
    pub rm_instance_id: u64,
}

impl SystemProps {
    pub const fn new() -> Self {
        Self {
            memop: false,
            fabric: [false; 3],
            cc: [false; 4],
            grid_supported: false,
            chipset: Chipset::new(),
            cpu_info_valid: false,
            cpu_info: crate::rmapi::client::HostCpuInfo::new(),
            v100_cilp: false,
            v100_bar1_p2p: false,
            rm_instance_id: 0,
        }
    }
}

impl Default for SystemProps {
    fn default() -> Self {
        Self::new()
    }
}

fn put(params: &mut [u8], offset: usize, value: u32) {
    crate::le::idx::put_u32(params, offset, value);
}

/// Serializes the InfoROM `PBL` entries as stock `_nv057676rm` answers
/// `NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES` (`0x2080_1322`) into the 0x808-byte
/// `NV2080_CTRL_FB_GET_OFFLINED_PAGES_PARAMS`: the buffer is zeroed first, then each
/// `offlined[]` entry gets its ECC-on page number (`+0`), ECC-off page number (`+8`), RBC
/// address (`+16`), source (`+20`) and v3.00 timestamp (`+28`), and `validEntries` goes to
/// `+0x800`. Stock writes `bRetirementPending` (`+0x804`) and `retirementPending` (`+0x805`)
/// from its live retirement state; nvdriver keeps none, so they stay zero (as does the
/// `+0x806` padding stock never writes).
fn fb_get_offlined_pages(
    entries: &crate::gpu::vbios_devinit::PblEntries,
    params: &mut [u8],
) -> NvStatus {
    clear(params);
    if params.len() < 0x808 {
        return status::OK;
    }
    let count = entries
        .count
        .min(crate::gpu::vbios_devinit::INFOROM_PBL_MAX_ENTRIES);
    let mut i = 0usize;
    while i < count {
        let base = i * 32;
        put(params, base, entries.ecc_on[i]);
        put(params, base + 8, entries.ecc_off[i]);
        put(params, base + 16, entries.rbc[i]);
        put(params, base + 20, u32::from(entries.sources[i]));
        put(params, base + 28, entries.timestamps[i]);
        i += 1;
    }
    put(params, 0x800, count as u32);
    status::OK
}
/// Bytes of one `parameterList` entry of `0x20801706` / `0x20801707` (`parameter`, `parameterExtended`,
/// `parameterValue`): the size stock's list copy multiplies `listSize` by (`_nv026822rm`).
const POWERGATING_PARAMETER_BYTES: u32 = 12;

/// `NV2080_CTRL_CMD_MC_QUERY_POWERGATING_PARAMETER` (`0x20801706`, `_nv058223rm`, 16 bytes) and
/// `..._SET_POWERGATING_PARAMETER` (`0x20801707`, `_nv058225rm`, 24 bytes): `listSize` at +0, the `parameterList`
/// pointer at +8, SET's flags at +0x10. Both are `ROUTE_TO_PHYSICAL` (flags `0x48`) [A].
///
/// - Turing and later: GSP-RM has no such method (`gsp_tu10x.bin`, `gsp_ga10x.bin` of 580.178.04 and 620.85.02), and
///   neither has the kernel-open RM, so stock answers NOT_SUPPORTED; GSP-RM's own NOT_SUPPORTED falls back to here.
/// - Maxwell, Pascal and GV100 (580.178.04 only; 620 has no ChipHal before Turing): the user list is copied first
///   (`_nv026822rm` -> `rmapiParamsAcquire`, [`abi::embedded_entries_refused`], skipped for a kernel or serialized
///   caller), then the handler needs the Lpwr object (`GPU+0x22c8`, present on all of them) with byte `+0x275` set.
///   The Lpwr property initializer `_nv005803rm` sets it on every one of these ChipHals (GM107 0x18 .. GV100 0x23,
///   `0xf1f0ffef` at `0xc71b78` for GP106..GV100, an unconditional 1 at `0xc71cd7` for the others) [A, E].
///   A NULL list or a zero count is then INVALID_ARGUMENT (`0x1f`).
/// - A list that passes reaches `_nv043115rm` / `_nv043147rm` (Lpwr slots `+0x1b8` / `+0x1c0`, monolithic RM only),
///   which answer from the power-gating controller at `Lpwr+0x11c0`: stock divergence SD-166.
fn powergating_parameter_list(architecture: u32, params: &[u8], kernel: bool) -> NvStatus {
    if !matches!(architecture, 0x110 | 0x120 | 0x130 | 0x140) {
        return status::NOT_SUPPORTED;
    }
    let count = get(params, 0);
    let list = quad(params, 8);
    // The handler requires both fields; only the userspace copy limits the list size.
    if count == 0
        || list == 0
        || (!kernel
            && crate::rmapi::abi::embedded_entries_refused(
                count,
                list,
                POWERGATING_PARAMETER_BYTES,
            ))
    {
        return status::INVALID_ARGUMENT;
    }
    // stock divergence SD-166: the power-gating controller's state is not modelled.
    status::NOT_SUPPORTED
}
fn get(params: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(params[offset..offset + 4].try_into().unwrap())
}
fn quad(params: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(params[offset..offset + 8].try_into().unwrap())
}
/// A byte copy the compiler does not lower to a `memcpy` call: the kernel build of this
/// crate cannot link one.
fn copy_block(target: &mut [u8], source: &[u8]) {
    for (to, from) in target.iter_mut().zip(source) {
        *to = core::hint::black_box(*from);
    }
}

/// 0x2080200a `NV2080_CTRL_CMD_PERF_BOOST` (`_nv058209rm` -> `_nv042113rm` -> `_nv058095rm`, 8 B).
///
/// `_nv042113rm` packs `flags & 0xff` and `duration` into `0x20800a9a` (`_nv058095rm`), which
/// dispatches on `cmd = flags & 3`:
/// - `0` (`CLEAR`): stock clears any active boost via `_nv000124rm` before checking `duration`.
/// - `2` (`BOOST_TO_MAX`): rejects `duration > 3600 && duration != u32::MAX` with
///   `INVALID_ARGUMENT` (`0x1f`).
/// - `1` (`BOOST_1LEVEL_UP`) or `3`: returns `INVALID_ARGUMENT` (`0x1f`).
///
/// This only validates: it neither sets nor clears a boost here (stock divergence SD-3265).
/// GSP-RM GPUs take the control in `kernel/gsp_route.rs` instead.
pub(super) fn perf_boost(params: &[u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let flags = get(params, 0) & 0xff;
    let duration = get(params, 4);
    match flags & 0x3 {
        0 => status::OK,
        2 => {
            if duration != crate::gpu::ga10x_gsp::PERF_BOOST_DURATION_INFINITE
                && duration > crate::gpu::ga10x_gsp::PERF_BOOST_DURATION_MAX
            {
                status::INVALID_ARGUMENT
            } else {
                status::OK
            }
        }
        _ => status::INVALID_ARGUMENT,
    }
}

/// 0x20800195 `NV2080_CTRL_CMD_GPU_GET_COMPUTE_POLICY_CONFIG` (`_nv057789rm` [D], 260 B: `numConfigs`, then 32
/// `{type, data}` entries) for a caller whose userspace is release `userspace_major`, on a GPU run by GSP-RM (`gsp_rm`)
/// or not.
///
/// `subdeviceCtrlCmdGpuGetComputePolicyConfig_IMPL` (flags 0x10b, CPU-RM) lists every policy below its release's
/// `NV2080_CTRL_GPU_COMPUTE_POLICY_MAX` with the GPU's `gpudb` setting (`gpudbGetGpuComputePolicyConfigs`), which is
/// DEFAULT (0) from `gpudbRegisterGpu` on (620.85.02 `gpu_db.c:135-136`) since nvdriver refuses
/// `SET_COMPUTE_POLICY_CONFIG` (0x20800194):
/// - 580.178.04 (`subdevice_ctrl_gpu_kernel.c:2786-2833`, MAX 1): TIMESLICE (0) only.
/// - 620.85.02 (`subdevice_ctrl_gpu_kernel.c:2848-2909`, MAX 2): TIMESLICE, then SCHEDULING_PRIORITY (1) where
///   `kfifoIsComputePolicySchedulingPrioritySupported` (`g_kernel_fifo_nvoc.c:1404-1417`): TU102 and every later
///   discrete chip, i.e. every GPU run by GSP-RM. Stock 620 does not run the others.
///
/// Entries past `numConfigs` keep the caller's bytes: stock copies the whole block in and back out. A release between
/// 580 and 620, or an unknown one, gets 580's list.
pub fn compute_policy_config(
    params: &mut [u8],
    userspace_major: Option<u32>,
    gsp_rm: bool,
) -> NvStatus {
    const TIMESLICE: u32 = 0;
    const SCHEDULING_PRIORITY: u32 = 1;
    const DEFAULT: u32 = 0;
    let policies: &[u32] = if gsp_rm && userspace_major.is_some_and(|major| major >= 620) {
        &[TIMESLICE, SCHEDULING_PRIORITY]
    } else {
        &[TIMESLICE]
    };
    put(params, 0, policies.len() as u32);
    for (i, &policy) in policies.iter().enumerate() {
        put(params, 4 + 8 * i, policy);
        put(params, 8 + 8 * i, DEFAULT);
    }
    status::OK
}

fn clear(params: &mut [u8]) {
    for byte in params.iter_mut() {
        *byte = core::hint::black_box(0);
    }
}
/// A physical (not virtual, GPU+0xe00 clear) pre-GSP GPU for which the original builds no
/// KernelNvlink child. Virtual GPUs, GSP-RM GPUs and chips the original's chip HAL does not
/// map keep the GV100-shaped replies this module answered before.
fn physical_pre_gsp_without_kernel_nvlink(gpu: &GpuFacts) -> bool {
    let [architecture, implementation, _] = gpu.arch();
    gpu.is_pre_gsp()
        && !gpu.props.is_virtual
        && crate::gpu::nvlink::pre_gsp_kernel_nvlink_present(architecture, implementation)
            == Some(false)
}

/// A physical TU102 (Turing implementation 2), the Turing chip whose NVLink replies are recorded.
fn is_tu102(gpu: &GpuFacts) -> bool {
    let [architecture, implementation, _] = gpu.arch();
    !gpu.props.is_virtual && architecture == 0x160 && implementation == 2
}

/// Completes GSP-RM's reply to `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS` on a TU102. GSP-RM says OK and names no
/// link (Quadro RTX 6000, 580.178.04); stock's CPU-RM reports links 0 and 1. A reply that names a link is kept.
pub fn complete_nvlink_status(gpu: &GpuFacts, gpu_id: u32, params: &mut [u8]) {
    if is_tu102(gpu)
        && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580
        && get(params, 0) == 0
    {
        crate::gpu::nvlink::encode_status_tu102(gpu_id, gpu.pci_device_id, params);
    }
}

/// A physical (not virtual) GPU whose stock chip HAL index is between `first` and `last`
/// inclusive, as `maxwell_pascal_chip_index` derives it (GM107 0x18 .. GP108 0x22). A
/// virtual GPU takes stock's VF path and keeps its reply.
fn physical_chip_index_between(gpu: &GpuFacts, first: u32, last: u32) -> bool {
    !gpu.props.is_virtual
        && gpu
            .maxwell_pascal_chip_index()
            .is_some_and(|index| (first..=last).contains(&index))
}

/// The PEX counter register reader is established only for the subdevice method on
/// Maxwell1, Maxwell2, Pascal and Volta (GM107..GV100), without GSP-RM. Kepler and
/// unknown chips have no established register layout, and a GSP-RM GPU gets GSP-RM's
/// reply. Shared by `NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS` (`0x20801813`),
/// `NV2080_CTRL_CMD_BUS_GET_PEX_LANE_COUNTERS` (`0x20801816`) and
/// `NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS` (`0x20801819`).
fn pex_counter_reader_established(kind: Kind, gpu: &GpuFacts) -> bool {
    kind == Kind::Subdevice
        && !gpu.uses_gsp_rm()
        && matches!(
            ArchFamily::from_boot42_arch(gpu.arch()[0] >> 4),
            Some(
                ArchFamily::Maxwell1
                    | ArchFamily::Maxwell2
                    | ArchFamily::Pascal
                    | ArchFamily::Volta
            )
        )
}

/// The Tesla P100 PCIe 16 GB board (GP100, 10de:15f8), the board NVIDIA's driver was recorded
/// on: the clock answers taken from those recordings (`gp100_clock_domains`: the P-state
/// table, `0x2080a060`, `0x208090b0`, `0x2080a026`'s vpstate index, memory clock and GPC2
/// rating, the XBAR2CLK doubling and the N/A of a single unmeasured clock) are given on it
/// only. Other GP100 boards (the 12 GB PCIe board 10de:15f7, the SXM2 module 10de:15f9) keep
/// the merge-base doubled-domain answers (`uses_2x_clock_domains`) but none of the recorded
/// overrides. The same board is the one where stock 580.178.04 enables no NVLink link [O].
pub(crate) fn is_gp100_recorded_board(gpu: &GpuFacts) -> bool {
    gpu.is_gp100() && gpu.pci_device_id >> 16 == 0x15f8
}

/// `0x2080a097` on GP100 and GP102: the two words stock puts after a domain's percentage on a
/// Tesla P100 (580.178.04, recorded under a compute load, the same on two boards) and on a GeForce
/// GTX 1080 Ti (580.196.07, idle). No public header names them.
const fn gp100_utilization_v2_extra(domain: u32) -> Option<(u32, u32)> {
    match domain {
        0x1000 => Some((40, 20)),
        0x10 => Some((58, 29)),
        _ => None,
    }
}

/// GP100's doubled ("2x") clock domains (`NV2080_CTRL_CLK_DOMAIN_*` legacy bits, as in
/// nvgpu's public `include/nvgpu/pmu/clk/clk.h`). Stock 580.178.04 maps a Tesla P100's public
/// graphics clock to GPC2CLK at 50 % and video to SYS2CLK at 50 %, and NVML scales by that
/// map: nvidia-smi shows half of every GPC2CLK / SYS2CLK value it reads [O]. The domain
/// constants and the answers live in [`crate::gpu::gp100_clock_domains`].
const GP100_GPC2CLK: u32 = crate::gpu::gp100_clock_domains::GPC2CLK;
const GP100_SYS2CLK: u32 = crate::gpu::gp100_clock_domains::SYS2CLK;

/// GP100, and the Tesla P40 and P4 when [`GpuFacts::tesla_clocks`] holds: the same public map
/// and doubled rates.
fn uses_2x_clock_domains(gpu: &GpuFacts) -> bool {
    gpu.is_gp100() || gpu.tesla_clocks().is_some()
}

/// The boards whose public clocks are the doubled domains: those, and a GM107 whose clock tables
/// were read. GM107 does not have the other words of GP100's replies.
fn names_2x_clock_domains(gpu: &GpuFacts) -> bool {
    uses_2x_clock_domains(gpu) || gpu.vbios_gm107_clocks.is_some()
}

/// `0x20809001` on a Tesla P40 as stock answers [O], and on a Tesla P4 (stock run offline).
const fn tesla_clock_domains(dom_type: u32) -> u32 {
    match dom_type {
        0 => crate::rmapi::nvml_ctrl::TESLA_CLK_DOMAINS_ALL,
        1 => crate::rmapi::nvml_ctrl::TESLA_CLK_DOMAINS_PROGRAMMABLE,
        _ => 0,
    }
}

/// The clock table controls of a board in [`GpuFacts::tesla_clocks`]; `None` for another command.
#[inline(never)]
fn tesla_clock_table(gpu: &GpuFacts, cmd: u32, params: &mut [u8]) -> Option<NvStatus> {
    use crate::rmapi::nvml_ctrl as nvml;
    let clocks = gpu.tesla_clocks()?;
    Some(match cmd {
        CMD_CLK_DOMAINS_GET_INFO => {
            nvml::clk_domains_info_tesla(clocks, gpu.tesla_gpc_mask(), params)
        }
        CMD_PERF_VPSTATES_GET_INFO => nvml::perf_vpstates_info_tesla(clocks, params),
        CMD_PERF_VPSTATES_GET_CONTROL => nvml::perf_vpstates_control_tesla(clocks, params),
        CMD_PERF_PSTATES_GET_INFO => nvml::perf_pstates_info_tesla(clocks, params),
        CMD_PERF_PSTATES_GET_STATUS => nvml::perf_pstates_status_tesla(clocks, params),
        ctrl_ext4::CMD_PERF_A0A9 => nvml::perf_pstates_control_tesla(clocks, params),
        CMD_PERF_GET_PSTATES20_BOOST => nvml::perf_pstates20_boost_tesla(params),
        _ => return None,
    })
}

/// The clock table controls of a GM107 board whose clock tables were read. `None`: the GPU went away.
#[inline(never)]
fn gm107_clock_table(
    clocks: Option<&crate::rmapi::gm107_clocks::Gm107Clocks>,
    cmd: u32,
    params: &mut [u8],
) -> NvStatus {
    use crate::rmapi::gm107_clocks as gm107;
    let Some(clocks) = clocks else {
        return status::INVALID_STATE;
    };
    match cmd {
        CMD_PERF_PSTATES_GET_INFO => gm107::pstates_info(clocks, params),
        CMD_PERF_GET_PSTATES20_BOOST => gm107::pstates_summary(clocks, params),
        CMD_PERF_GET_VIRTUAL_PSTATE_INFO => gm107::virtual_pstate_info(clocks, params),
        CMD_PERF_GET_WORDS_1B98 => gm107::step_counts(clocks, params),
        ctrl_ext4::CMD_PERF_A06B => gm107::pstate_clocks(clocks, params),
        ctrl_ext4::CMD_PERF_A0BE => gm107::clock_steps(clocks, params),
        ctrl_ext4::CMD_CLK_9029 => gm107::clock_offsets(params),
        _ => status::NOT_SUPPORTED,
    }
}

/// `0x20809064` on the recorded GP100 board: (clock domain, flags, percent) for a public
/// domain, as stock answers on a Tesla P100 [O].
const fn gp100_public_clock_domain(public: u32) -> Option<(u32, u32, u32)> {
    crate::gpu::gp100_clock_domains::public_domain(public)
}

/// `0x20809001` on the recorded GP100 board ([`crate::gpu::gp100_clock_domains::domains`]); 0
/// for a domain type NVIDIA does not name.
const fn gp100_clock_domains(dom_type: u32) -> u32 {
    match crate::gpu::gp100_clock_domains::domains(dom_type) {
        Some(mask) => mask,
        None => 0,
    }
}

/// `0x20809004` on GP100: GPC2CLK and SYS2CLK, the 2x domains nvidia-smi reads for the
/// graphics and video clocks [O], are twice the live 1x clock (kHz), so that the shown value
/// is the live clock. On the recorded board XBAR2CLK follows too
/// ([`crate::gpu::gp100_clock_domains::XBAR2CLK`]); the other 2x domains are answered 0 like
/// any domain nothing measures.
fn gp100_doubled_clock_khz(gpu: &GpuFacts, domain: u32) -> Option<u32> {
    let live_khz = match domain {
        GP100_GPC2CLK => gpu.live_gpc_khz,
        GP100_SYS2CLK => gpu.live_sys_khz,
        crate::gpu::gp100_clock_domains::XBAR2CLK if is_gp100_recorded_board(gpu) => {
            gpu.live_xbar_khz
        }
        _ => return None,
    };
    Some(crate::gpu::gp100_clock_domains::doubled(live_khz))
}

/// The two fields `deviceCtrlCmdGpuGetVirtualizationMode_IMPL` stores (620.85.02 `device_ctrl.c:220-280`): `isGridBuild`
/// (+4, `os_is_grid_supported()`) and `virtualizationMode` (+0). The padding at +5..+8 keeps the caller's bytes: stock
/// copies the whole block in and back out.
pub fn put_virtualization_mode(params: &mut [u8], mode: u32, grid_supported: bool) {
    params[4] = u8::from(grid_supported);
    put(params, 0, mode);
}

/// 0x800289 `NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE` (8 bytes): mode word and the GRID
/// byte; the three bytes after it are not written. Modes 3 and 4 need a vGPU hypervisor
/// host, which Linux bare metal is not (`os_is_vgx_hyper` is false).
pub fn virtualization_mode(system: &SystemProps, gpu: &GpuProps, params: &mut [u8]) -> NvStatus {
    let mode = if gpu.is_virtual {
        2
    } else if gpu.passthru {
        1
    } else {
        0
    };
    put_virtualization_mode(params, mode, system.grid_supported);
    status::OK
}

/// 0x208001a3 `NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO` (56 B in 580, 320 B in 615/620/621, `NvU8 state` at +0
/// in both): `subdeviceCtrlCmdGetGpuFabricProbeInfo_IMPL` (flags 0x118, CPU-RM) stores only `state` =
/// UNSUPPORTED (0) on a GPU without fabric probe (580.178.04 `subdevice_ctrl_gpu_kernel.c:3312-3316`, 620.85.02
/// `subdevice_ctrl_gpu_kernel.c:3291-3295`); every other byte keeps the caller's, as stock copies the whole block in
/// and back out. nvdriver runs no fabric probe on any GPU.
pub fn fabric_probe_info(params: &mut [u8]) -> NvStatus {
    const STATE_UNSUPPORTED: u8 = 0;
    params[0] = STATE_UNSUPPORTED;
    status::OK
}

/// 0x20800119 `NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO` (4 bytes) for a chip that is not
/// one of the two the closed handler special-cases (`_nv054300rm`; GV100 is neither).
pub fn simulation_info(gpu: &GpuProps, params: &mut [u8]) -> NvStatus {
    let [p4de3, p4de4, p4de5, p90e, p4de2] = gpu.simulation;
    let kind = if p4de3 {
        1
    } else if p4de4 {
        3
    } else if p4de5 {
        4
    } else if p90e {
        5
    } else if p4de2 {
        0xffff_ffff
    } else {
        0
    };
    put(params, 0, kind);
    status::OK
}

/// 0x20801701 `NV2080_CTRL_CMD_MC_GET_ARCH_INFO` (16 bytes).
pub fn arch_info(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    let [architecture, implementation, revision] = gpu.arch();
    clear(params);
    put(params, 0, architecture);
    put(params, 4, implementation);
    put(params, 8, revision);
    params[12] = gpu.props.subrevision;
    status::OK
}

/// 0x20801801 `NV2080_CTRL_CMD_BUS_GET_PCI_INFO` (16 bytes) of a PCI GPU.
pub fn pci_info(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    put(params, 0, gpu.pci_device_id);
    put(params, 4, gpu.pci_subsystem_id);
    put(params, 8, gpu.pci_revision);
    put(params, 12, gpu.pci_device_id >> 16);
    status::OK
}

/// 0x2080183c `NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2` (28 bytes): the four words of
/// `pci_info`, then `pciProgrammingInterface`, `pciSubClass` and `pciBaseClass` (u32 each).
pub fn pci_info_v2(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    if params.len() != 28 {
        return status::INVALID_PARAM_STRUCT;
    }
    pci_info(gpu, params);
    put(params, 16, gpu.pci_class & 0xff);
    put(params, 20, (gpu.pci_class >> 8) & 0xff);
    put(params, 24, (gpu.pci_class >> 16) & 0xff);
    status::OK
}

/// 0x20801803 `NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO` (`_nv057434rm` [A], 200 bytes):
/// `params[0..4] = pciBarCount` (4 on GV100: BAR0, BAR1, BAR2, plus zero BAR3), entries at
/// `8 + 24*i` = `{ flags: 0, barSize_MiB: size >> 20, barSizeBytes: u64, barOffset: u64 }`,
/// remaining entries up to 8 zeroed.
pub fn pci_bar_info(bars: &PciBars, params: &mut [u8]) -> NvStatus {
    clear(params);
    put(params, 0, 4);
    let entries = [
        (bars.bar0, bars.bar0_size),
        (bars.bar1, bars.bar1_size),
        (bars.bar2, bars.bar2_size),
        (0, 0),
    ];
    for (index, &(offset, size)) in entries.iter().enumerate() {
        let base = 8 + 24 * index;
        put(params, base, 0);
        put(params, base + 4, (size >> 20) as u32);
        put(params, base + 8, size as u32);
        put(params, base + 12, (size >> 32) as u32);
        put(params, base + 16, offset as u32);
        put(params, base + 20, (offset >> 32) as u32);
    }
    status::OK
}

/// 0x20800110 `NV2080_CTRL_CMD_GPU_GET_NAME_STRING` (`_nv057825rm` [A], 132 bytes in 580,
/// 68 bytes in R620 `620.73.04`).
pub fn gpu_name_string(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    if params.len() < 8 {
        return status::INVALID_PARAM_STRUCT;
    }
    let flags = get(params, 0);
    let gsp_name_len = gpu
        .gpu_name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(gpu.gpu_name.len());
    let vendor = (gpu.pci_device_id & 0xffff) as u16;
    let device = (gpu.pci_device_id >> 16) as u16;
    let subvendor = (gpu.pci_subsystem_id & 0xffff) as u16;
    let subdevice = (gpu.pci_subsystem_id >> 16) as u16;
    let product_name = if device != 0 && (vendor == 0x10de || vendor == 0) {
        crate::hardware::product(device, subvendor, subdevice).map(|p| p.name.as_bytes())
    } else {
        None
    };
    let name: &[u8] = if gsp_name_len > 0 {
        &gpu.gpu_name[..gsp_name_len]
    } else if let Some(name) = product_name {
        name
    } else {
        let arch = (gpu.boot0 >> 20) & 0x1ff;
        match arch {
            0x110..=0x11f => b"NVIDIA Maxwell GM10x",
            0x120..=0x12f => b"NVIDIA Maxwell GM20x",
            0x130 => b"Tesla P100",
            0x131..=0x13f => b"NVIDIA Pascal GP10x",
            0x140..=0x14f => b"Tesla V100",
            0x15b => b"NVIDIA Jetson AGX Xavier (GV11B)",
            0x150..=0x15f => b"NVIDIA Volta Integrated GPU",
            0x160..=0x16f => b"NVIDIA Turing GPU",
            0x170 => b"NVIDIA A100",
            0x171..=0x17f => b"NVIDIA Ampere GA10x",
            0x190..=0x19f => b"NVIDIA Ada Lovelace AD10x",
            0x180..=0x18f => b"NVIDIA H100",
            0x1a0..=0x1bf => b"NVIDIA Blackwell GPU",
            _ => b"Tesla V100",
        }
    };
    let str_bytes = params.len() - 4;
    for byte in &mut params[4..] {
        *byte = core::hint::black_box(0);
    }
    match flags {
        0 => {
            let max_chars = str_bytes.saturating_sub(1);
            for (index, &byte) in name.iter().take(max_chars).enumerate() {
                params[4 + index] = byte;
            }
            status::OK
        }
        1 => {
            let max_chars = (str_bytes / 2).saturating_sub(1);
            for (index, &byte) in name.iter().take(max_chars).enumerate() {
                params[4 + 2 * index] = byte;
                params[4 + 2 * index + 1] = 0;
            }
            status::OK
        }
        _ => status::INVALID_ARGUMENT,
    }
}

/// 0x20800111 `NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING` (`_nv057842rm` -> `_nv030699rm` [A], 64 bytes).
///
/// Tesla M60 (`10de:13f2`, GM204GL): "GM204GL-A", as stock 580.178.04 answers [O].
/// Tesla P100 PCIe 16 GB (`10de:15f8`): "GP100GL-A", as stock 580.178.04 answers [O]. Other
/// GP100 boards keep "GP100" (not observed).
/// GTX 850M (`10de:1391`, GM107): "GM107-A", as stock 580.196.11 answers [O]. GTX 750 Ti
/// (`10de:1380`, GM107): the same, stock 580.178.04 [O]. Other GM107 boards keep "GM10x"
/// (not observed).
pub fn gpu_short_name_string(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    clear(params);
    let arch = (gpu.boot0 >> 20) & 0x1ff;
    let short: &[u8] = match arch {
        0x117 if matches!(gpu.pci_device_id >> 16, 0x1380 | 0x1391) => b"GM107-A",
        0x110..=0x11f => b"GM10x",
        0x124 if gpu.pci_device_id >> 16 == 0x13f2 => b"GM204GL-A",
        0x120..=0x12f => b"GM20x",
        0x130 if gpu.pci_device_id >> 16 == 0x15f8 => b"GP100GL-A",
        0x130 => b"GP100",
        0x132 if gpu.pci_device_id >> 16 == 0x1b38 => b"GP102GL-A",
        0x132 if gpu.pci_device_id >> 16 == 0x1b06 => b"GP102-A",
        0x131..=0x13f => b"GP10x",
        0x140..=0x14f => b"GV100GL-A",
        0x15b => b"GV11B",
        0x150..=0x15f => b"GV11x",
        0x160..=0x16f => b"TU10x",
        0x170 => b"GA100",
        0x171..=0x17f => b"GA10x",
        0x180..=0x18f => b"GH100",
        0x190..=0x19f => b"AD10x",
        0x1a0..=0x1bf => b"GB10x",
        _ => b"NVIDIA",
    };
    for (index, &byte) in short.iter().enumerate() {
        if index < params.len() {
            params[index] = byte;
        }
    }
    status::OK
}

/// Architecture- and GSP-aware `0x20800111` `NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING` handler.
pub fn gpu_short_name_string_for_gpu(
    gpu: &GpuFacts,
    gsp_short_name: &[u8; 64],
    params: &mut [u8],
) -> NvStatus {
    if params.len() < 64 {
        return status::INVALID_ARGUMENT;
    }
    let gsp_len = gsp_short_name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(gsp_short_name.len());
    if gsp_len > 0 {
        clear(params);
        for (index, &byte) in gsp_short_name[..gsp_len]
            .iter()
            .take(params.len().min(63))
            .enumerate()
        {
            params[index] = byte;
        }
        return status::OK;
    }
    if gpu.is_ga10x() && gpu.arch()[1] == 6 {
        clear(params);
        for (index, &byte) in b"GA106".iter().enumerate() {
            params[index] = byte;
        }
        return status::OK;
    }
    gpu_short_name_string(gpu, params)
}

/// 0x20803801 `NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO` (`_nv057954rm` [D], 1928 bytes).
///
/// Answers `GPC_COUNT` (1), `CHIPLET_GPC_MAP` (2, logical to physical GPC), `TPC_MASK` (3, of a
/// logical GPC) and `CHIPLET_SYSPIPE_MASK` (6, one GR engine without MIG). Other types are refused.
pub fn grmgr_fs_info(fs: &GrFloorsweeping, params: &mut [u8]) -> NvStatus {
    let num_queries = u16::from_le_bytes([params[0], params[1]]) as usize;
    if num_queries > 0x60 {
        return status::INVALID_ARGUMENT;
    }
    if num_queries == 0 {
        return NvStatus(0x10006);
    }
    for index in 0..num_queries {
        let base = 8 + 20 * index;
        let query_type = u16::from_le_bytes([params[base], params[base + 1]]);
        let query_status = match query_type {
            1 => {
                put(params, base + 8, fs.gpc_mask.count_ones());
                status::OK.0
            }
            2 | 3 => {
                let logical = get(params, base + 8) as usize;
                let physical = (0..32u32)
                    .filter(|&gpc| fs.gpc_mask & (1 << gpc) != 0)
                    .nth(logical);
                let answer = if query_type == 2 {
                    physical
                } else {
                    physical.and(fs.tpc_masks.get(logical).copied())
                };
                match answer {
                    Some(value) => {
                        put(params, base + 12, value);
                        status::OK.0
                    }
                    None => status::INVALID_ARGUMENT.0,
                }
            }
            6 => {
                put(params, base + 8, 1);
                status::OK.0
            }
            _ => status::INVALID_ARGUMENT.0,
        };
        put(params, base + 4, query_status);
    }
    status::OK
}

/// `_nv030300rm` (`st=0x82660`, closed 580.178.04 `nv-kernel.o_binary`): checks `multiGpuBoards[]`
/// at `.rodata+0x4c3d360..0x4c3d390` to report `NV2080_CTRL_GPU_INFO_INDEX_GEMINI_BOARD` (`0x22`).
/// Entry 0 (`[0x1789, 0x13bd, 0x13f2]` with `subVen = subDev = 0`) matches regardless of
/// subsystem IDs; entry 1 (`0x25b6`, sub `0x10de:0x14a9`) requires exact subsystem IDs.
pub const fn is_multi_gpu_board(pci_device_id: u32, pci_subsystem_id: u32) -> bool {
    let dev_id = (pci_device_id >> 16) as u16;
    let sub_ven = (pci_subsystem_id & 0xffff) as u16;
    let sub_dev = (pci_subsystem_id >> 16) as u16;
    matches!(dev_id, 0x1789 | 0x13bd | 0x13f2)
        || (dev_id == 0x25b6 && sub_ven == 0x10de && sub_dev == 0x14a9)
}

/// A PCIe port above a GPU, as the PCI probe saw it; all zero when there is none.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PciePort {
    pub vendor: u16,
    pub device: u16,
    /// PCI segment and requester ID: `domain << 16 | bus << 8 | devfn`.
    pub bdf: u32,
}

impl PciePort {
    pub const ABSENT: Self = Self {
        vendor: 0,
        device: 0,
        bdf: 0,
    };

    /// The Intel root-port device IDs checked by stock 580.178.04 `_nv049874rm`.
    const fn has_cross_root_p2p_erratum(self) -> bool {
        self.vendor == 0x8086
            && matches!(
                self.device,
                0x0e02..=0x0e0b
                    | 0x2f01..=0x2f0b
                    | 0x3408..=0x3411
                    | 0x3420..=0x3421
                    | 0x3c02..=0x3c0b
                    | 0x6f01..=0x6f0b
            )
    }

    /// A shared switch is below a single root port and does not exercise this path.
    pub(super) const fn blocks_cross_root_p2p(self, peer: Self) -> bool {
        // Stock divergence SD-5181: compare full BDFs and guard either affected endpoint.
        let same_root_port = self.vendor != 0 && peer.vendor != 0 && self.bdf == peer.bdf;
        !same_root_port && (self.has_cross_root_p2p_erratum() || peer.has_cross_root_p2p_erratum())
    }

    /// `IS_SUPPORTED_PCIE_SWITCH` (`pcie_switch_ref.h`, 580.95.05).
    const fn is_supported_switch(self) -> bool {
        match self.vendor {
            // BR04 and BR03
            0x10de => self.device >> 4 == 0x05b || self.device == 0x01b3,
            // PLX 87xx and 97xx
            0x10b5 => matches!(self.device >> 8, 0x87 | 0x97),
            // PMC-Sierra 85xx and 40xx
            0x11f8 => matches!(self.device >> 8, 0x85 | 0x40),
            // The Mellanox bridge of the A16
            0x15b3 => self.device == 0x1976,
            _ => false,
        }
    }
}

/// Board id of a GPU: its GPU id, or on a multi-GPU board the address of the upstream port of
/// the board's PCIe switch, which all GPUs of the board share (`gpumgrUpdateBoardId_IMPL`,
/// `gpu_mgr.c:2817`, called for multi-GPU boards only at `chipset_pcie.c:1010`, 580.95.05).
/// `ports` are the port above the GPU and the port above that one; stock needs both to belong
/// to a supported switch (`clFindBrdgUpstreamPort_IMPL`).
pub const fn board_id(gpu_id: u32, multi_gpu_board: bool, ports: [PciePort; 2]) -> u32 {
    if multi_gpu_board && ports[0].is_supported_switch() && ports[1].is_supported_switch() {
        let bdf = ports[1].bdf;
        // Board IDs use the GPU ID encoding, which omits the PCI function.
        (bdf & !0xff) | ((bdf & 0xff) >> 3)
    } else {
        gpu_id
    }
}

/// 0x20800102 `NV2080_CTRL_CMD_GPU_GET_INFO_V2` (`_nv057817rm` -> `_nv029324rm`, 564 bytes).
pub fn gpu_info_v2(params: &mut [u8]) -> NvStatus {
    gpu_info_v2_with_pdi_and_gemini(0x0000_d2c3_d23f_25ce, false, params)
}

/// BAR0 offsets of the GPU PDI fuse words `(low, high)`, where nvdriver reads them.
///
/// Stock 580.178.04 reads fuse ids `0xff00008e` (low) and `0xff00008f` (high) through the
/// per-chip `OBJFUSE+0x118` table (`fuseGetStateByCommonOption_HAL`), bound in `_nv005974rm`,
/// with `OBJFUSE+0x168` (`_nv029047rm`) mapping offsets on top of the `0x21000` fuse block for
/// ChipHal `0x18..=0x23`:
/// - `GM107`, `GM108` (`ChipHal 0x18..=0x19`, `_nv029001rm`) and `GM200`, `GM204`, `GM206`
///   (`ChipHal 0x1a..=0x1c`, `_nv029002rm`): neither fuse id is present (`0x56`), so Maxwell
///   returns `None` and has no PDI.
/// - `GP100` (`ChipHal 0x1d`, `_nv029003rm`): `0x344` and `0x358`; the Tesla P100 PCIe 16 GB
///   mmiotrace shows `0x21344`/`0x21358` [O], with no PCI device ID filter in `_nv029324rm`.
/// - `GP102`, `GP104`, `GP106` (`ChipHal 0x1e..=0x20`, `_nv029004rm` via `0xc0000000` /
///   `%r8w == 0` at `0xbe767e` and `0xbe7c30`): `0x344` (`0x58fb68`) and `0x348` (`0x5901d0`).
/// - `GP107`, `GP108` (`ChipHal 0x21..=0x22`, `_nv029005rm` via `bt $0x6` at `0xbe7bd0`):
///   `0x344` (`0x590518`) and `0x348` (`0x590b80`).
/// - `GV100` (`ChipHal 0x23`, `_nv029006rm` via `cmp $0x3` at `0xbe67af`): `0x344` (`0x591218`)
///   and `0x348` (`0x5917c0`).
pub fn pdi_fuse_offsets(facts: &GpuFacts) -> Option<(u32, u32)> {
    let [architecture, implementation, _] = facts.arch();
    match (architecture, implementation) {
        (0x130, 0) => Some((0x2_1344, 0x2_1358)),
        (0x130, 2 | 4 | 6 | 7 | 8) | (0x140, 0) => Some((0x2_1344, 0x2_1348)),
        _ => None,
    }
}

/// GPU PDI from the two fuse words at [`pdi_fuse_offsets`]: `(high << 32) | low`. Stock reads
/// both words unmasked (shift 0, mask `0xffffffff` in `_nv029003rm` and `_nv029004rm`) and
/// returns them as entries 0x23/0x24, so no width limit is applied to the high word. `None`
/// on a priv error or a lost device.
pub fn gp100_pdi_from_fuses(low: u32, high: u32) -> Option<u64> {
    let bad = |w: u32| (w >> 20) == 0xbad || w == u32::MAX;
    if bad(low) || bad(high) {
        return None;
    }
    Some((u64::from(high) << 32) | u64::from(low))
}

/// 0x20800102 `NV2080_CTRL_CMD_GPU_GET_INFO_V2` with explicit 48-bit GPU PDI
/// (564 bytes = 70 entries in 580; 588 bytes = 73 entries in R620).
pub fn gpu_info_v2_with_pdi(pdi: u64, params: &mut [u8]) -> NvStatus {
    gpu_info_v2_with_pdi_and_gemini(pdi, false, params)
}

/// 0x20800102 `NV2080_CTRL_CMD_GPU_GET_INFO_V2` with explicit 48-bit GPU PDI and
/// `NV2080_CTRL_GPU_INFO_INDEX_GEMINI_BOARD` (`0x22`) flag from [`is_multi_gpu_board`].
pub fn gpu_info_v2_with_pdi_and_gemini(
    pdi: u64,
    gemini_board: bool,
    params: &mut [u8],
) -> NvStatus {
    gpu_info_v2_for_gpu(Some(pdi), gemini_board, None, true, params)
}

pub(super) fn gpu_info_v2_for_gpu(
    pdi: Option<u64>,
    gemini_board: bool,
    props: Option<&GpuProps>,
    tesla_brand: bool,
    params: &mut [u8],
) -> NvStatus {
    let max_count = params.len().saturating_sub(4) / 8;
    let count = crate::le::get::u32(params, 0).unwrap_or(0) as usize;
    if count == 0 || count > max_count {
        return status::INVALID_ARGUMENT;
    }
    for i in 0..count {
        let idx = get(params, 4 + 8 * i) & 0x7fff_ffff;
        let val = match idx {
            // 0x3d DMABUF_CAPABILITY: nvdriver exports dma-bufs (NV_ESC_EXPORT_TO_DMABUF_FD),
            // as the kernel-side RM answers when the OS supports them.
            // 0x11 TESLA_GRID_VWS_CAPABILITY follows the board's Tesla brand flag;
            // unconditionally answering 1 made libnvidia-ml report GeForce boards as Tesla.
            0x11 => u32::from(tesla_brand),
            0x31 | 0x37 | 0x3d => 1,
            0x22 => u32::from(gemini_board),
            // `_nv029324rm` ends the list with 0x56 when the chip has no PDI fuse words.
            0x23 | 0x24 => match pdi {
                Some(pdi) if idx == 0x23 => pdi as u32,
                Some(pdi) => (pdi >> 32) as u32,
                None => return status::NOT_SUPPORTED,
            },
            0x27 | 0x2a | 0x2d | 0x3a | 0x3b | 0x3c | 0x3e | 0x44 => 0,
            // _nv029324rm [D/E], COMPR_BIT_BACKING_COPY_TYPE. A virtual GPU
            // always uses a virtual copy, otherwise the memory manager decides.
            0x45 => {
                let Some(props) = props else {
                    return status::INVALID_ARGUMENT;
                };
                u32::from(props.is_virtual || props.use_virtual_copy_on_suspend)
            }
            // 0x48 GPU_CXL_DEVICE: added in R620 (588-byte / 73-entry layout); keep rejected on
            // 564-byte (580) and 580-byte (615) layouts while supporting R620-on-R580 588-byte blocks.
            0x48 if max_count >= 73 => 0,
            _ => return status::INVALID_ARGUMENT,
        };
        put(params, 8 + 8 * i, val);
    }
    status::OK
}

/// Validates the `{ NvU32 listSize; NvP64 listPtr; }` header (16 bytes) and `nested` buffer of
/// a deprecated v1 `{ index, data }` info-list control matching stock `CONVERT_TO_V2_EX` /
/// `ctrlparamAcquire` (`rmapi_deprecated_control.c:236-265` in 580.178.04 & 620.73.04) and
/// `rmapiParamsCopyIn` (`param_copy.c:207-216`):
/// - `params.len() < 16` -> `INVALID_PARAM_STRUCT`;
/// - `count == 0` -> `Ok(0)` without inspecting `listPtr` (passes on to V2's zero-count rule);
/// - `count > max` -> `OUT_OF_RANGE` (`0x5b`, checked before `listPtr`);
/// - `listPtr == 0` or `nested.len() < 8 * count` -> `INVALID_ARGUMENT` (`0x1f`).
pub fn v1_info_list_count(params: &[u8], nested: &[u8], max: usize) -> Result<usize, NvStatus> {
    if params.len() < 16 {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    let count = get(params, 0) as usize;
    if count == 0 {
        return Ok(0);
    }
    if count > max {
        return Err(status::OUT_OF_RANGE);
    }
    let list_ptr = u64::from(get(params, 8)) | (u64::from(get(params, 12)) << 32);
    let needed = count.checked_mul(8);
    if list_ptr == 0 || needed.is_none_or(|n| nested.len() < n) {
        return Err(status::INVALID_ARGUMENT);
    }
    Ok(count)
}

/// Like [`v1_info_list_count`], but rejects `count == 0` with `NV_ERR_INVALID_ARGUMENT`
/// for info-list controls whose V2 path requires a non-empty list.
pub fn v1_info_list_nonzero_count(
    params: &[u8],
    nested: &[u8],
    max: usize,
) -> Result<usize, NvStatus> {
    match v1_info_list_count(params, nested, max)? {
        0 => Err(status::INVALID_ARGUMENT),
        n => Ok(n),
    }
}

/// Encodes `NV2080_CTRL_BUS_INFO_INDEX_PCIE_GEN_INFO` (`0x2d`) matching 580.178.04
/// `_nv017456rm`: bits `[23:20]` = GPU max gen - 1, `[19:16]` = current gen - 1,
/// `[15:12]` = configured gen - 1 (each nibble `0 = Gen1 .. 5 = Gen6`). Stock limits the current gen to the
/// configured one. Without [`cpu_rm_info::PcieGenRegs`] both max nibbles are the Link Capabilities speed.
fn pcie_gen_info_from_caps(caps: cpu_rm_info::LinkCaps) -> Option<u32> {
    let gpu_max = caps.gpu & 0xf;
    let cur = (caps.gpu_ctrl_status >> 16) & 0xf;
    if !(1..=6).contains(&gpu_max) || !(1..=6).contains(&cur) {
        return None;
    }
    let (mut gpu_code, mut gen_code, mut cur_code) = (gpu_max - 1, gpu_max - 1, cur - 1);
    if let Some((gpu_gen, configured)) = caps.gen_regs.and_then(cpu_rm_info::PcieGenRegs::stock_gen)
    {
        gpu_code = gpu_gen;
        // Never above the Link Capabilities speed: an input not read here may have lowered it.
        gen_code = gen_code.min(configured);
        cur_code = cur_code.min(gen_code);
    }
    Some((gpu_code << 20) | (cur_code << 16) | (gen_code << 12))
}

fn bus_info_lookup(
    gpu_id: u32,
    family: Option<ArchFamily>,
    link_caps: Option<cpu_rm_info::LinkCaps>,
    irq: Option<u32>,
    idx: u32,
) -> Option<u32> {
    // Stock _nv029319rm (0x144ec0) copies its stored IntLine, including zero. Without an
    // active engine there is no live number to give (stock divergence SD-283).
    if idx == cpu_rm_info::BUS_INFO_INDEX_INTLINE {
        return irq;
    }
    let domain = gpu_id >> 16;
    let bus = (gpu_id >> 8) & 0xff;
    let slot = gpu_id & 0xff;
    if let Some(caps) = link_caps {
        if cpu_rm_info::bus_info_needs_link_caps(idx) {
            return cpu_rm_info::bus_info(idx, caps);
        }
    }
    Some(match idx {
        0x0 => 3,           // PCIe
        0x2 => 0,           // CAPS
        0x3 => 0x0445_4103, // PCIE_GPU_LINK_CAPS
        0x6 => 0x057a_3903, // PCIE_DOWNSTREAM_LINK_CAPS
        0x7 => 0x1103_0100, // PCIE_GPU_LINK_CTRL_STATUS
        cpu_rm_info::BUS_INFO_INDEX_COHERENT_DMA_FLAGS
        | cpu_rm_info::BUS_INFO_INDEX_NONCOHERENT_DMA_FLAGS => {
            return cpu_rm_info::bus_info(idx, cpu_rm_info::LinkCaps::default());
        }
        0xf => bus,     // BUS_NUMBER
        0x10 => slot,   // DEVICE_NUMBER
        0x2c => domain, // DOMAIN_NUMBER
        // Stock 580.178.04 `_nv039105rm` (`0x123660 -> 0x123521`) routes index `0x14`
        // (`PCIE_GEN2_INFO`, queried by Xorg `nvidia_drv.so`) to `_nv017456rm`, the same
        // handler as `0x2d` (`PCIE_GEN_INFO`).
        0x14 | 0x2d => link_caps
            .and_then(pcie_gen_info_from_caps)
            .unwrap_or(0x0022_2000), // PCIE_GEN2_INFO / PCIE_GEN_INFO
        _ => return cpu_rm_info::bus_gart_info(idx, family),
    })
}

/// 0x20801823 `NV2080_CTRL_CMD_BUS_GET_INFO_V2` (`_nv057427rm` -> `_nv029319rm` [D], 420 bytes).
pub fn bus_info_v2(gpu_id: u32, params: &mut [u8]) -> NvStatus {
    bus_info_v2_for_family(gpu_id, None, None, None, params)
}

fn bus_info_v2_for_family(
    gpu_id: u32,
    family: Option<ArchFamily>,
    link_caps: Option<cpu_rm_info::LinkCaps>,
    irq: Option<u32>,
    params: &mut [u8],
) -> NvStatus {
    let count = crate::le::get::u32(params, 0).unwrap_or(0) as usize;
    if count == 0 || count > BUS_INFO_MAX_LIST_SIZE || params.len() < 4 + 8 * count {
        return status::INVALID_ARGUMENT;
    }
    bus_info_list(
        gpu_id,
        family,
        link_caps,
        irq,
        &mut params[4..4 + 8 * count],
        false,
    )
}

fn bus_info_list(
    gpu_id: u32,
    family: Option<ArchFamily>,
    link_caps: Option<cpu_rm_info::LinkCaps>,
    irq: Option<u32>,
    entries: &mut [u8],
    legacy: bool,
) -> NvStatus {
    for entry in entries.as_chunks_mut::<8>().0 {
        let idx = get(entry, 0);
        let Some(val) = bus_info_lookup(gpu_id, family, link_caps, irq, idx) else {
            // Stock divergence SD-283: stock knows 0..=0x33 (0x144aa0–0x144ee0). Where we
            // have no data, V1 says "not supported" and NVML shows N/A.
            return if legacy && idx <= 0x33 {
                status::NOT_SUPPORTED
            } else {
                status::INVALID_ARGUMENT
            };
        };
        put(entry, 4, val);
    }
    status::OK
}

/// Extract the checked nested output for a legacy NV0080 capability table.
fn legacy_caps_table<'a>(params: &[u8], nested: &'a mut [u8], size: usize) -> Option<&'a mut [u8]> {
    if params.len() != 16 || get(params, 0) != size as u32 || quad(params, 8) == 0 {
        return None;
    }
    nested.get_mut(..size)
}

/// NVDEC_GET_CAPS has the legacy table header followed by the instance ID.
/// R580 TU102 and AD102 reject a table larger than V2's inline field before
/// checking its pointer or decoder. Only the staged eight bytes are writable.
pub fn nvdec_caps_v1_table<'a>(
    params: &[u8],
    nested: &'a mut [u8],
    r580_gsp_user: bool,
) -> Result<&'a mut [u8], NvStatus> {
    use crate::rmapi::providers::nvdec_caps::TABLE_BYTES;
    if params.len() != 24 {
        return Err(status::INVALID_ARGUMENT);
    }
    if r580_gsp_user && get(params, 0) as usize > TABLE_BYTES {
        return Err(status::OUT_OF_RANGE);
    }
    legacy_caps_table(&params[..16], nested, TABLE_BYTES).ok_or(status::INVALID_ARGUMENT)
}

/// 0x20801802 `NV2080_CTRL_CMD_BUS_GET_INFO` (v1 converter, 16-byte top params +
/// `count * 8` nested list of `(index, data)` pairs).
#[inline(never)]
pub fn bus_info_v1(gpu_id: u32, params: &[u8], nested: &mut [u8]) -> NvStatus {
    bus_info_v1_for_family(gpu_id, None, None, None, params, nested)
}

#[inline(never)]
fn bus_info_v1_for_family(
    gpu_id: u32,
    family: Option<ArchFamily>,
    link_caps: Option<cpu_rm_info::LinkCaps>,
    irq: Option<u32>,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    let count = match v1_info_list_nonzero_count(params, nested, BUS_INFO_MAX_LIST_SIZE) {
        Ok(n) => n,
        Err(st) => return st,
    };
    // The node copies the nested list back only on success, as _nv012976rm does at 0xf3f88.
    bus_info_list(
        gpu_id,
        family,
        link_caps,
        irq,
        &mut nested[..8 * count],
        true,
    )
}

/// 0x20801303 `NV2080_CTRL_CMD_FB_GET_INFO_V2` (`_nv057667rm`, 1028 bytes).
pub fn fb_info_v2(bars: &PciBars, allocated_vram_bytes: u64, params: &mut [u8]) -> NvStatus {
    fb_info_v2_with_usable(bars, 0, allocated_vram_bytes, params)
}

/// 0x20801303 `NV2080_CTRL_CMD_FB_GET_INFO_V2` with explicit hardware-detected VRAM size
/// (for cards where BAR1 is smaller than total framebuffer size, e.g. PCIe V100-16GB).
/// Evaluates a single `NV2080_CTRL_FB_INFO` index entry shared by v1 (`0x2080_1301`) and
/// v2 (`0x2080_1303`) so both controls return identical values and statuses for every index.
#[allow(clippy::too_many_arguments)]
fn fb_info_index_val(
    ram_kib: u32,
    heap_kib: u32,
    free_kib: u32,
    heap_base_kib: u32,
    largest_free_kib: u32,
    largest_base_kib: u32,
    bar1_kib: u32,
    bar1_avail_kib: u32,
    bar1_max_contig_kib: u32,
    topology: Option<FbTopology>,
    cache_only_mode: Option<bool>,
    idx: u32,
) -> Result<u32, NvStatus> {
    let val = match idx {
        0x10 | 0x17 | 0x18 | 0x30 | 0x32 | 0x33 | 0x34 | 0x36 | 0x3a => 0,
        0x4 => match topology {
            Some(t) => t.partition_mask.count_ones(),
            None => return Err(status::NOT_SUPPORTED),
        },
        0x19 => match topology {
            Some(t) => t.fbp_count,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x5 => bar1_kib,
        0x6 => match topology.and_then(|t| t.bank_swizzle_alignment) {
            Some(align) => align,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x1d => bar1_avail_kib,
        0x1f => bar1_max_contig_kib,
        0x7 | 0x8 | 0x20 => ram_kib,
        0x9 => heap_kib,
        0xa => heap_kib.min(bar1_kib),
        0xb => match topology {
            Some(t) => t.bus_width,
            None => return Err(status::NOT_SUPPORTED),
        },
        0xd => match topology {
            Some(t) => t.ram_type,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x11 => heap_base_kib,
        0x12 => largest_free_kib,
        0x13 => largest_base_kib,
        0x14 => match topology {
            Some(t) => t.partition_mask,
            None => return Err(status::NOT_SUPPORTED),
        },
        // PARTITION_MASK_1, the high 32 bits of the same FBPA mask: no chip has more than
        // 32 FBPAs, so stock answers 0 wherever 0x14 is answered. LTC_MASK_1 (0x38) is the
        // high half of LTC_MASK (0x2b) in the same way.
        0x37 | 0x38 => match topology {
            Some(_) => 0,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x1a => match topology {
            Some(t) => t.fbp_mask,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x16 => free_kib,
        0x1b => match topology {
            Some(t) => t.l2_size,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x22 => match topology {
            Some(t) => t.ltc_count,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x23 => match topology {
            Some(t) => t.lts_count,
            None => return Err(status::NOT_SUPPORTED),
        },
        // The geometry-only helpers have no OBJGPU to query.
        0x24 => u32::from(cache_only_mode.ok_or(status::INVALID_ARGUMENT)?),
        0x2b => match topology {
            Some(t) => t.ltc_mask,
            None => return Err(status::NOT_SUPPORTED),
        },
        0x3b => 0xffff_ffff,
        _ => return Err(status::INVALID_ARGUMENT),
    };
    Ok(val)
}

fn fb_topology_for_gpu(gpu: &GpuFacts, fb_geo: Option<FbGeometry>) -> Option<FbTopology> {
    if let Some(topo) = gpu.fb_topology {
        Some(topo)
    } else if gpu.uses_gsp_rm() {
        // Without board-specific GPU/GSP topology (`gpu.fb_topology`), return `None`
        // (so topology queries return `NOT_SUPPORTED`) rather than guessing full-die defaults
        // for cut-down GA102/GA103/GA104/GA106/GA107 boards or GV100 HBM2 geometry for
        // Turing and newer GSP-RM GPUs (whose live framebuffer geometry is GDDR6/other).
        None
    } else {
        let geo = fb_geo.unwrap_or_else(FbGeometry::gv100_default);
        Some(fb_topology_from_geometry(geo))
    }
}

pub fn fb_info_v2_with_usable(
    bars: &PciBars,
    usable_vram_bytes: u64,
    allocated_vram_bytes: u64,
    params: &mut [u8],
) -> NvStatus {
    fb_info_v2_with_heap(bars, usable_vram_bytes, None, allocated_vram_bytes, params)
}

/// `(usable_vram_bytes, explicit_heap_bytes)` for `FB_GET_INFO_V2`: when the total VRAM is
/// known and a video region is published, the client heap is exactly that published region
/// (`last - base + 1`), which is what the memory allocator hands out.
pub fn fb_info_usable_and_heap(gpu: &GpuFacts) -> (u64, Option<u64>) {
    let usable = gpu.usable_vram_bytes();
    let heap = if gpu.vram_total_bytes != 0 {
        gpu.video
            .map(|v| v.last.saturating_sub(v.base).saturating_add(1))
    } else {
        None
    };
    (usable, heap)
}

fn fb_topology_from_geometry(geo: FbGeometry) -> FbTopology {
    let ltc_mask = if geo.ltc_count < 32 {
        (1u32 << geo.ltc_count) - 1
    } else {
        u32::MAX
    };
    FbTopology {
        bus_width: geo.bus_width,
        ram_type: geo.ram_type,
        fbp_count: geo.fbp_count,
        fbp_mask: geo.fbp_mask,
        partition_mask: geo.partition_mask,
        ltc_count: geo.ltc_count,
        ltc_mask,
        lts_count: geo.lts_count,
        l2_size: geo.l2_cache_bytes,
        bank_swizzle_alignment: None,
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn dispatch_fb_info<A: RmAlloc>(
    gpu: &GpuFacts,
    memory_table: &mut memory::Table<A>,
    os: &dyn OsMemory,
    engine: &mut dyn Engine,
    gpu_id: u32,
    method_id: u32,
    params: &mut [u8],
    nested: &mut [u8],
) -> NvStatus {
    let Some(bars) = &gpu.bars else {
        return status::NOT_SUPPORTED;
    };
    let (usable_vram, explicit_heap) = fb_info_usable_and_heap(gpu);
    let stats = match gpu.video {
        Some(v) => memory_table
            .video_heap_stats_with_base_and_engine(
                engine,
                gpu_id,
                memory::Extent {
                    base: v.base,
                    last: v.last,
                },
            )
            .map(|(used, largest_sz, largest_base)| {
                (used, Some((v.base, largest_sz, largest_base)))
            }),
        None => memory_table
            .video_allocated_bytes_with_engine(engine, gpu_id)
            .map(|used| (used, None)),
    };
    match stats {
        Ok((used, heap_stats)) => {
            let bar1_stats = os.bar1_aperture_stats(gpu_id);
            if method_id == CMD_FB_INFO_V1 {
                fb_info_v1_with_stats(
                    bars,
                    fb_topology_for_gpu(gpu, gpu.fb_geo),
                    Some(gpu.props.cache_only_mode),
                    usable_vram,
                    explicit_heap,
                    used,
                    heap_stats,
                    bar1_stats,
                    params,
                    nested,
                )
            } else {
                fb_info_v2_for_gpu_with_explicit_heap_and_stats(
                    gpu,
                    bars,
                    gpu.fb_geo,
                    usable_vram,
                    explicit_heap,
                    used,
                    heap_stats,
                    bar1_stats,
                    params,
                )
            }
        }
        Err(st) => st,
    }
}

fn fb_info_bar1_kib(bars: &PciBars, bar1_stats: Option<(u64, u64)>) -> (u32, u32, u32) {
    let bar1_kib = if bars.bar1_size >= (1u64 << 20) {
        (bars.bar1_size >> 10) as u32
    } else {
        0x200_0000
    };
    let (avail_kib, max_contig_kib) = match bar1_stats {
        Some((avail_bytes, max_contig_bytes)) => (
            (avail_bytes >> 10).min(u64::from(bar1_kib)) as u32,
            (max_contig_bytes >> 10).min(u64::from(bar1_kib)) as u32,
        ),
        None => {
            let avail = bar1_kib.saturating_sub(2048);
            (avail, avail)
        }
    };
    (bar1_kib, avail_kib, max_contig_kib)
}

/// 0x20801303 `NV2080_CTRL_CMD_FB_GET_INFO_V2` with explicit effective total VRAM size and
/// optional client heap size (supporting sub-1 GiB `vram_limit_mb` caps where the reserved
/// top window scales below 512 MiB).
pub fn fb_info_v2_with_heap(
    bars: &PciBars,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    params: &mut [u8],
) -> NvStatus {
    fb_info_v2_with_arch_heap_opt(
        bars,
        usable_vram_bytes,
        explicit_heap_bytes,
        allocated_vram_bytes,
        None,
        None,
        Some(fb_topology_from_geometry(FbGeometry::gv100_default())),
        None,
        params,
    )
}

/// Architecture-aware `0x20801303` handler using [`GpuFacts`] (GV100 HBM2 vs GA10x GDDR6).
pub fn fb_info_v2_for_gpu(
    gpu: &GpuFacts,
    bars: &PciBars,
    usable_vram_bytes: u64,
    allocated_vram_bytes: u64,
    params: &mut [u8],
) -> NvStatus {
    fb_info_v2_for_gpu_with_heap(
        gpu,
        bars,
        usable_vram_bytes,
        allocated_vram_bytes,
        None,
        params,
    )
}

/// Architecture-aware `0x20801303` handler with optional live heap scan `(heap_base, largest_free_bytes, largest_free_base)`.
pub fn fb_info_v2_for_gpu_with_heap(
    gpu: &GpuFacts,
    bars: &PciBars,
    usable_vram_bytes: u64,
    allocated_vram_bytes: u64,
    heap_stats: Option<(u64, u64, u64)>,
    params: &mut [u8],
) -> NvStatus {
    fb_info_v2_for_gpu_with_explicit_heap_and_stats(
        gpu,
        bars,
        gpu.fb_geo,
        usable_vram_bytes,
        None,
        allocated_vram_bytes,
        heap_stats,
        None,
        params,
    )
}

/// Architecture-aware `0x20801303` handler with an explicit client heap size, for callers
/// that already know the published video region and need `HEAP_SIZE` to agree with it.
pub fn fb_info_v2_for_gpu_with_explicit_heap(
    gpu: &GpuFacts,
    bars: &PciBars,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    params: &mut [u8],
) -> NvStatus {
    fb_info_v2_for_gpu_with_explicit_heap_and_stats(
        gpu,
        bars,
        gpu.fb_geo,
        usable_vram_bytes,
        explicit_heap_bytes,
        allocated_vram_bytes,
        None,
        None,
        params,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fb_info_v2_for_gpu_with_explicit_heap_and_stats(
    gpu: &GpuFacts,
    bars: &PciBars,
    fb_geo: Option<FbGeometry>,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    heap_stats: Option<(u64, u64, u64)>,
    bar1_stats: Option<(u64, u64)>,
    params: &mut [u8],
) -> NvStatus {
    let topology = fb_topology_for_gpu(gpu, fb_geo);
    fb_info_v2_with_arch_heap_opt(
        bars,
        usable_vram_bytes,
        explicit_heap_bytes,
        allocated_vram_bytes,
        heap_stats,
        bar1_stats,
        topology,
        Some(gpu.props.cache_only_mode),
        params,
    )
}

struct FbInfoKib {
    ram_kib: u32,
    heap_kib: u32,
    free_kib: u32,
    heap_base_kib: u32,
    largest_free_kib: u32,
    largest_base_kib: u32,
    bar1_kib: u32,
    bar1_avail_kib: u32,
    bar1_max_contig_kib: u32,
}

/// KiB fields shared by the v1 and deprecated v2 `FB_GET_INFO` replies. Keeping
/// one computation is what makes `vram_clamp_single_source_agrees_across_fb_info_v2_and_vid_heap_info`
/// meaningful: both replies clamp and subtract the same numbers.
fn fb_info_kib(
    bars: &PciBars,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    heap_stats: Option<(u64, u64, u64)>,
    bar1_stats: Option<(u64, u64)>,
) -> FbInfoKib {
    let ram_kib = if usable_vram_bytes >= (1u64 << 20) {
        (usable_vram_bytes >> 10).min(u64::from(u32::MAX)) as u32
    } else if bars.bar1_size >= (1u64 << 30) {
        (bars.bar1_size >> 10) as u32
    } else {
        0x200_0000 // 32 GiB in KiB
    };
    let heap_kib = match explicit_heap_bytes {
        Some(heap_bytes) => (heap_bytes >> 10).min(u64::from(ram_kib)) as u32,
        None => ram_kib.saturating_sub(0x4_4780),
    };
    let free_kib = heap_kib.saturating_sub((allocated_vram_bytes >> 10) as u32);
    let (heap_base_kib, largest_free_kib, largest_base_kib) = match heap_stats {
        Some((heap_base, largest_sz, largest_base)) => (
            (heap_base >> 10) as u32,
            (largest_sz >> 10).min(u64::from(free_kib)) as u32,
            (largest_base >> 10) as u32,
        ),
        None => (0, free_kib, 0),
    };
    let (bar1_kib, bar1_avail_kib, bar1_max_contig_kib) = fb_info_bar1_kib(bars, bar1_stats);
    FbInfoKib {
        ram_kib,
        heap_kib,
        free_kib,
        heap_base_kib,
        largest_free_kib,
        largest_base_kib,
        bar1_kib,
        bar1_avail_kib,
        bar1_max_contig_kib,
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fb_info_v2_with_arch_heap_opt(
    bars: &PciBars,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    heap_stats: Option<(u64, u64, u64)>,
    bar1_stats: Option<(u64, u64)>,
    topology: Option<FbTopology>,
    cache_only_mode: Option<bool>,
    params: &mut [u8],
) -> NvStatus {
    let count = get(params, 0) as usize;
    if count == 0 || count > 128 {
        return status::INVALID_ARGUMENT;
    }
    let info = fb_info_kib(
        bars,
        usable_vram_bytes,
        explicit_heap_bytes,
        allocated_vram_bytes,
        heap_stats,
        bar1_stats,
    );
    let mut first_err: Option<NvStatus> = None;
    for i in 0..count {
        let idx = get(params, 4 + 8 * i);
        match fb_info_index_val(
            info.ram_kib,
            info.heap_kib,
            info.free_kib,
            info.heap_base_kib,
            info.largest_free_kib,
            info.largest_base_kib,
            info.bar1_kib,
            info.bar1_avail_kib,
            info.bar1_max_contig_kib,
            topology,
            cache_only_mode,
            idx,
        ) {
            Ok(val) => put(params, 8 + 8 * i, val),
            Err(st) => {
                if first_err.is_none() {
                    first_err = Some(st);
                }
            }
        }
    }
    first_err.unwrap_or(status::OK)
}

/// Deprecated v1 `NV2080_CTRL_CMD_FB_GET_INFO` (`0x2080_1301`, 16-byte params with
/// nested `NV2080_CTRL_FB_INFO` `{ index, data }` array).
pub fn fb_info_v1_with_usable(
    bars: &PciBars,
    usable_vram_bytes: u64,
    allocated_vram_bytes: u64,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    fb_info_v1_with_stats(
        bars,
        Some(fb_topology_from_geometry(FbGeometry::gv100_default())),
        None,
        usable_vram_bytes,
        None,
        allocated_vram_bytes,
        None,
        None,
        params,
        nested,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fb_info_v1_with_stats(
    bars: &PciBars,
    topology: Option<FbTopology>,
    cache_only_mode: Option<bool>,
    usable_vram_bytes: u64,
    explicit_heap_bytes: Option<u64>,
    allocated_vram_bytes: u64,
    heap_stats: Option<(u64, u64, u64)>,
    bar1_stats: Option<(u64, u64)>,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    let count = match v1_info_list_nonzero_count(params, nested, FB_INFO_MAX_LIST_SIZE) {
        Ok(n) => n,
        Err(st) => return st,
    };
    let info = fb_info_kib(
        bars,
        usable_vram_bytes,
        explicit_heap_bytes,
        allocated_vram_bytes,
        heap_stats,
        bar1_stats,
    );
    let mut first_err: Option<NvStatus> = None;
    for i in 0..count {
        let idx = get(nested, 8 * i);
        match fb_info_index_val(
            info.ram_kib,
            info.heap_kib,
            info.free_kib,
            info.heap_base_kib,
            info.largest_free_kib,
            info.largest_base_kib,
            info.bar1_kib,
            info.bar1_avail_kib,
            info.bar1_max_contig_kib,
            topology,
            cache_only_mode,
            idx,
        ) {
            Ok(val) => put(nested, 4 + 8 * i, val),
            Err(st) => {
                if first_err.is_none() {
                    first_err = Some(st);
                }
            }
        }
    }
    first_err.unwrap_or(status::OK)
}

/// Patches `0x2080_1303` (`NV2080_CTRL_CMD_FB_GET_INFO_V2`) replies returned by GSP-RM so
/// `RAM_SIZE` (`0x07`) and `TOTAL_RAM_SIZE` (`0x08`) (clamped to `ram_cap_bytes` when
/// non-zero), `HEAP_SIZE` (`0x09`), `LARGEST_FREE_REGION_SIZE_KB` (`0x12`), and
/// `HEAP_FREE` (`0x16`) agree with the kernel-side capped client heap (`#174`, `#817`).
pub fn patch_fb_info_v2_gsp_reply(
    params: &mut [u8],
    ram_cap_bytes: u64,
    heap_total_bytes: u64,
    heap_free_bytes: u64,
    largest_free_bytes: u64,
) {
    patch_fb_info_v2_gsp_reply_with_bar1(
        params,
        ram_cap_bytes,
        heap_total_bytes,
        heap_free_bytes,
        largest_free_bytes,
        None,
    );
}

/// Stock 580.178.04 `FB_GET_INFO_V2` BAR1 availability for a `bar1_size_bytes` aperture, as
/// `(avail_bytes, max_contiguous_bytes)` for [`patch_fb_info_v2_gsp_reply_with_bar1`]: [`bar1_stats`] with
/// nothing mapped.
pub fn turing_580_bar1_avail_stats(bar1_size_bytes: u64) -> (u64, u64) {
    bar1_stats(bar1_size_bytes, 0, 0).bytes()
}

/// What stock's BAR1 VA heap reports (`memmgrGetBAR1InfoForDevice` for `FB_GET_INFO` `BAR1_SIZE` `0x05`,
/// `BAR1_AVAIL_SIZE` `0x1d` and `BAR1_MAX_CONTIGUOUS_AVAIL_SIZE` `0x1f`, and `kbusUpdateRusdStatistics_IMPL` for
/// RUSD's `bar1MemoryInfo`, both from the same `eheapInfoForRange`), in KiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar1Stats {
    pub size_kib: u32,
    pub avail_kib: u32,
    pub max_contig_kib: u32,
}

impl Bar1Stats {
    /// `(avail_bytes, max_contiguous_bytes)`.
    pub fn bytes(self) -> (u64, u64) {
        (
            u64::from(self.avail_kib) << 10,
            u64::from(self.max_contig_kib) << 10,
        )
    }
}

/// [`Bar1Stats`] of a `bar1_size_bytes` aperture of which `mapped_bytes` are mapped through nvdriver's dynamic
/// BAR1 window and `fragmented_bytes` of the window's free space lie outside its largest free block.
///
/// Stock on a 256 MiB BAR1 board (`10de:1e30`) answers `BAR1_AVAIL_SIZE` 259,456 KiB and
/// `BAR1_MAX_CONTIGUOUS_AVAIL_SIZE` 259,392 KiB with nothing mapped: 2,688 KiB (its own mappings) and 2,752 KiB
/// below the aperture, keeping the 64 KiB gap between them. What is mapped comes off both, the fragmentation off
/// the largest block. nvdriver's 1:1 static BAR1 prefix (`plan_gsp_dynamic_bar1`) is not counted: stock has no
/// such mapping (stock divergence SD-161). Below a 1 MiB aperture this uses the same 32 GiB fallback aperture as
/// `fb_info_bar1_kib`.
pub fn bar1_stats(bar1_size_bytes: u64, mapped_bytes: u64, fragmented_bytes: u64) -> Bar1Stats {
    const STOCK_BAR1_AVAIL_DEDUCTION_KIB: u32 = 2_688;
    const STOCK_BAR1_MAX_CONTIG_GAP_KIB: u32 = 64;
    let kib = |bytes: u64| (bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let size_kib = if bar1_size_bytes >= (1u64 << 20) {
        kib(bar1_size_bytes)
    } else {
        0x200_0000
    };
    let avail_kib = size_kib
        .saturating_sub(STOCK_BAR1_AVAIL_DEDUCTION_KIB)
        .saturating_sub(kib(mapped_bytes));
    let max_contig_kib = avail_kib
        .saturating_sub(STOCK_BAR1_MAX_CONTIG_GAP_KIB)
        .saturating_sub(kib(fragmented_bytes));
    Bar1Stats {
        size_kib,
        avail_kib,
        max_contig_kib,
    }
}

/// [`Bar1Stats`] of a `bar1_size_bytes` aperture that shows all client video memory through a static 1:1 mapping of
/// `static_bytes`, with `fb_in_use_bytes` of the client heap in use (`HEAP_SIZE` less `HEAP_FREE`).
///
/// Every client mapping is already there, so stock counts the video memory in use as the BAR1 use:
/// `freeSize + staticBar1.size - fbInUse` (`kbusUpdateRusdStatistics_IMPL`, `memmgrGetBAR1InfoForDevice_GM107`; the
/// same in 580.178.04, 615.71.09, 620.70.06 and 621.73.03). The largest block is the one outside the static mapping,
/// as nothing else is mapped here (stock divergence SD-161).
pub fn static_bar1_stats(
    bar1_size_bytes: u64,
    static_bytes: u64,
    fb_in_use_bytes: u64,
) -> Bar1Stats {
    let kib = |bytes: u64| (bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let free = bar1_size_bytes.saturating_sub(static_bytes);
    Bar1Stats {
        size_kib: kib(bar1_size_bytes),
        avail_kib: kib(bar1_size_bytes.saturating_sub(fb_in_use_bytes)),
        max_contig_kib: kib(free),
    }
}

/// Same as [`patch_fb_info_v2_gsp_reply`], plus BAR1 availability indices
/// (`BAR1_AVAIL_SIZE` `0x1d` and `BAR1_MAX_CONTIGUOUS_AVAIL_SIZE` `0x1f`, in KiB) when
/// `bar1_stats` is `Some((avail_bytes, max_contiguous_bytes))`.
pub fn patch_fb_info_v2_gsp_reply_with_bar1(
    params: &mut [u8],
    ram_cap_bytes: u64,
    heap_total_bytes: u64,
    heap_free_bytes: u64,
    largest_free_bytes: u64,
    bar1_stats: Option<(u64, u64)>,
) {
    if params.len() < 4 {
        return;
    }
    let count = (get(params, 0) as usize).min(128);
    if params.len() < 4 + count * 8 {
        return;
    }
    let ram_cap_kib = (ram_cap_bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let total_kib = (heap_total_bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let free_kib = (heap_free_bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let largest_free_kib = (largest_free_bytes >> 10).min(u64::from(u32::MAX)) as u32;
    let bar1_kib = bar1_stats.map(|(avail, max_contig)| {
        (
            (avail >> 10).min(u64::from(u32::MAX)) as u32,
            (max_contig >> 10).min(u64::from(u32::MAX)) as u32,
        )
    });
    for i in 0..count {
        let idx = get(params, 4 + i * 8);
        match idx {
            0x07 | 0x08 if ram_cap_kib != 0 => {
                let gsp_ram_kib = get(params, 8 + i * 8);
                if gsp_ram_kib == 0 || gsp_ram_kib > ram_cap_kib {
                    put(params, 8 + i * 8, ram_cap_kib);
                }
            }
            0x09 => put(params, 8 + i * 8, total_kib),
            0x12 => put(params, 8 + i * 8, largest_free_kib),
            0x16 => put(params, 8 + i * 8, free_kib),
            0x1d => {
                if let Some((avail_kib, _)) = bar1_kib {
                    put(params, 8 + i * 8, avail_kib);
                }
            }
            0x1f => {
                if let Some((_, max_contig_kib)) = bar1_kib {
                    put(params, 8 + i * 8, max_contig_kib);
                }
            }
            _ => {}
        }
    }
}

/// Exact 580.178.04 `_nv048788rm` SHA-1 hardware GPU UUID from silicon fuses
/// (`0x2125c..0x21274`) + `PMC_BOOT_0 (0x0)` + `PMC_BOOT_42 (0xa00)`.
#[allow(clippy::too_many_arguments)]
pub fn compute_gpu_uuid_from_fuses(
    vendor: u32,
    fab: u32,
    lot0: u32,
    lot1: u32,
    wafer: u32,
    x: u32,
    y: u32,
    boot0: u32,
    boot42: u32,
) -> [u8; 16] {
    let lo = u64::from(vendor) | (u64::from(lot1) << 36) | (u64::from(lot0) << 4);
    let hi = (u64::from(wafer) << 6) | (u64::from(x) << 12) | u64::from(fab) | (u64::from(y) << 21);

    // 24-byte message packed into a single 64-byte SHA-1 block (big-endian words),
    // using a 16-word rolling schedule so LLVM emits zero memset/stack bloat.
    let z = core::hint::black_box(0u32);
    let mut w = [
        (lo as u32).swap_bytes(),
        ((lo >> 32) as u32).swap_bytes(),
        (hi as u32).swap_bytes(),
        ((hi >> 32) as u32).swap_bytes(),
        boot0.swap_bytes(),
        boot42.swap_bytes(),
        0x8000_0000,
        z,
        z,
        z,
        z,
        z,
        z,
        z,
        z,
        24 * 8,
    ];

    let mut a: u32 = 0x6745_2301;
    let mut b: u32 = 0xefcd_ab89;
    let mut c: u32 = 0x98ba_dcfe;
    let mut d: u32 = 0x1032_5476;
    let mut e: u32 = 0xc3d2_e1f0;
    let mut r = 0usize;
    while r < 80 {
        let wr = if r < 16 {
            w[r]
        } else {
            let v =
                (w[(r - 3) & 15] ^ w[(r - 8) & 15] ^ w[(r - 14) & 15] ^ w[r & 15]).rotate_left(1);
            w[r & 15] = v;
            v
        };
        let (f, k) = if r < 20 {
            ((b & c) | ((!b) & d), 0x5a82_7999u32)
        } else if r < 40 {
            (b ^ c ^ d, 0x6ed9_eba1u32)
        } else if r < 60 {
            ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32)
        } else {
            (b ^ c ^ d, 0xca62_c1d6u32)
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wr);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
        r += 1;
    }
    let h0 = 0x6745_2301u32.wrapping_add(a).to_be_bytes();
    let h1 = 0xefcd_ab89u32.wrapping_add(b).to_be_bytes();
    let h2 = 0x98ba_dcfeu32.wrapping_add(c).to_be_bytes();
    let h3 = 0x1032_5476u32.wrapping_add(d).to_be_bytes();
    [
        h0[0], h0[1], h0[2], h0[3], h1[0], h1[1], h1[2], h1[3], h2[0], h2[1], h2[2], h2[3], h3[0],
        h3[1], h3[2], h3[3],
    ]
}

/// Reads the 9 silicon fuse + PMC boot registers through `read_word` and computes
/// the hardware GPU UUID only if every read succeeds and returns neither a PRI
/// `0xbad` error sentinel nor `u32::MAX` (bus loss).
///
/// Returning `None` leaves `GpuFacts::uuid` zeroed so `gpu_gid_info` and
/// `gpu_uuid_from_gpu_id` fall back to their per-`gpu_id` deterministic UUID instead
/// of publishing a colliding hash shared across GPUs with failed fuse reads.
pub fn try_compute_gpu_uuid_from_fuses<F>(mut read_word: F) -> Option<[u8; 16]>
where
    F: FnMut(u64) -> Option<u32>,
{
    const REGS: [u64; 9] = [
        0x2_125c, 0x2_1260, 0x2_1264, 0x2_1268, 0x2_126c, 0x2_1270, 0x2_1274, 0x0, 0xa00,
    ];
    let mut words = [core::hint::black_box(0u32); 9];
    let mut i = 0usize;
    while i < REGS.len() {
        let v = read_word(REGS[i])?;
        if (v >> 20) == 0xbad || v == u32::MAX {
            return None;
        }
        words[i] = v;
        i += 1;
    }
    Some(compute_gpu_uuid_from_fuses(
        words[0], words[1], words[2], words[3], words[4], words[5], words[6], words[7], words[8],
    ))
}

impl GpuFacts {
    /// The 16 GID bytes the GID controls report for GPU `gpu_id`: the UUID read at probe or from GSP-RM, or while
    /// there is none a value made from the PCI ids, `PMC_BOOT_0` and the GPU id.
    pub fn gid_uuid(&self, gpu_id: u32) -> [u8; 16] {
        if self.uuid != [0u8; 16] {
            return self.uuid;
        }
        let mut fallback = [0u8; 16];
        crate::le::idx::put_u32(&mut fallback, 0, self.pci_device_id ^ 0x5631_3030);
        crate::le::idx::put_u32(&mut fallback, 4, self.pci_subsystem_id ^ self.boot0);
        crate::le::idx::put_u32(&mut fallback, 8, gpu_id ^ 0x4e56_5253);
        crate::le::idx::put_u32(
            &mut fallback,
            12,
            self.boot0.rotate_left(13) ^ gpu_id.rotate_right(5),
        );
        fallback
    }
}

/// 0x2080014a `NV2080_CTRL_CMD_GPU_GET_GID_INFO` (`_nv057810rm` [D], 268 bytes).
pub fn gpu_gid_info(gpu_id: u32, gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    let flags = get(params, 4);
    let uuid = gpu.gid_uuid(gpu_id);
    for byte in &mut params[12..268] {
        *byte = core::hint::black_box(0);
    }
    if flags & 2 != 0 {
        put(params, 8, 16);
        for (i, &b) in uuid.iter().enumerate() {
            params[12 + i] = b;
        }
    } else {
        let pos = 12 + write_uuid_text(&mut params[12..], b"GPU-", &uuid);
        params[pos] = 0;
        put(params, 8, (pos - 12 + 1) as u32);
    }
    status::OK
}

/// Writes `prefix` and the 36-character text form of `uuid` to the start of `out`, without
/// a terminating NUL: lower-case hex digits with a dash before bytes 4, 6, 8 and 10. This is
/// RM's `GPU-` string of `NV2080_CTRL_CMD_GPU_GET_GID_INFO` and UVM's `uvm_uuid_string`
/// (`uvm_common.c`). Returns the bytes written; output stops at `out.len()`.
pub fn write_uuid_text(out: &mut [u8], prefix: &[u8], uuid: &[u8; 16]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    fn push(out: &mut [u8], pos: &mut usize, b: u8) {
        if let Some(slot) = out.get_mut(*pos) {
            *slot = b;
            *pos += 1;
        }
    }
    let mut pos = 0usize;
    for &b in prefix {
        push(out, &mut pos, b);
    }
    for (i, &b) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            push(out, &mut pos, b'-');
        }
        push(out, &mut pos, HEX[(b >> 4) as usize]);
        push(out, &mut pos, HEX[(b & 0xf) as usize]);
    }
    pos
}

/// 0x20801201 `NV2080_CTRL_CMD_GR_GET_INFO` (`_nv058173rm` [D] -> `_nv013957rm` [D],
/// 58 GV100 entries observed [O] on Tesla V100-SXM2-32GB, derived from `GrFloorsweeping`).
/// Returns `(sms_per_tpc, sm_version)` for pre-GSP architectures (Maxwell/Pascal/Volta).
pub const fn gr_arch_sm_params(arch: [u32; 3]) -> (u32, u32) {
    match (arch[0], arch[1]) {
        (0x0e0, _) => (1, 0x300),   // GK10x (SM 3.0)
        (0x110, _) => (1, 0x500),   // GM10x (SM 5.0)
        (0x120, _) => (1, 0x502),   // GM20x (SM 5.2)
        (0x130, 0) => (1, 0x600),   // GP100 (SM 6.0)
        (0x130, _) => (1, 0x601),   // GP102..GP108 (SM 6.1)
        (0x150, 0xb) => (2, 0x702), // GV11B (Xavier, SM 7.2)
        _ => (2, 0x700),            // GV100 (SM 7.0)
    }
}

/// The number of SMs, on the chips whose SM errors the interrupt keeps (`gpu::sm_errors`).
fn debugger_sm_count(gpu: &GpuFacts) -> Option<u32> {
    let arch = gpu.arch();
    if !matches!((arch[0], arch[1]), (0x140, 0) | (0x130, 1..)) {
        return None;
    }
    let fs = gpu.gr_fs.as_ref()?;
    let gpcs = fs.tpc_masks.iter().take(fs.gpc_mask.count_ones() as usize);
    let tpcs: u32 = gpcs.map(|mask| mask.count_ones()).sum();
    Some(tpcs * gr_arch_sm_params(arch).0)
}

pub fn gr_info(fs: &GrFloorsweeping, params: &[u8], nested: &mut [u8]) -> NvStatus {
    gr_info_for_arch([0x140, 0, 0], fs, params, nested)
}

pub fn gr_info_for_arch(
    arch: [u32; 3],
    fs: &GrFloorsweeping,
    params: &[u8],
    nested: &mut [u8],
) -> NvStatus {
    let Some(entries) = gr_info_list(params, nested) else {
        return status::INVALID_ARGUMENT;
    };
    let max_clips = if matches!(arch[0], 0x110 | 0x120 | 0x130) {
        1
    } else {
        8
    };
    fill_gr_info(arch, fs, max_clips, entries)
}

fn gr_info_list<'a>(params: &[u8], nested: &'a mut [u8]) -> Option<&'a mut [[u8; 8]]> {
    let count = get(params, 0) as usize;
    let list_ptr = quad(params, 8);
    // Under R580 (`gr_info_max_size() == 0x3a`), keep the native handler limited to 58 entries
    // (`0x00..=0x39`); R620-only indices (`0x3a..=0x3e`) are answered in `gsp_route` via
    // `r620::gr_info_fill_r620_only`. Under GMC/615, `gr_info_max_size()` is 0x3f.
    if list_ptr == 0 || count == 0 || count > crate::rmapi::abi::gr_info_max_size() {
        return None;
    }
    nested.as_chunks_mut::<8>().0.get_mut(..count)
}

/// The list of the second forms of GR_GET_INFO, 0x20801228 and 0x00801110. It is in the parameters, behind the count.
fn gr_info_v2_list(params: &mut [u8]) -> Option<&mut [[u8; 8]]> {
    let count = get(params, 0) as usize;
    if count == 0 || count > crate::rmapi::abi::gr_info_max_size() {
        return None;
    }
    let (entries, _) = params.get_mut(4..)?.as_chunks_mut::<8>();
    entries.get_mut(..count)
}

/// GR info entries where GM107 differs from the GV100 values in `fill_gr_info`,
/// as stock 580.178.04 returns them on a GTX 850M (`10de:1391`).
const fn gm107_gr_info(idx: u32, sm_count: u32) -> Option<u32> {
    Some(match idx {
        0x14 | 0x1f | 0x20 | 0x2c..=0x2e => 1,
        0x15 | 0x1b | 0x1c | 0x25 => 2,
        0x17 => 5,
        0x19 => 4,
        0x1d => sm_count * 128,
        0x23 | 0x28 | 0x2b => 0,
        _ => return None,
    })
}

/// GR info entries where Pascal differs from, or has its own rule beside, the GV100 values in `fill_gr_info`.
/// Each row is `NV0080_CTRL_GR_INFO_INDEX_*` (`ctrl0080gr.h`) for [GP100; GP102, GP104, GP106; GP107, GP108].
/// Stock 580.178.04: the unit tables of `_nv030621rm`, `_nv030622rm` and `_nv030623rm` (0 past index 0x2a),
/// `_nv033076rm` for index 0x20 and `_nv040327rm` for 0x2c and 0x2e. Index 0x0d: a Tesla P100 (`10de:15f8`)
/// answers 128, the other chips keep the 64 they had. Index 0 (`MAXCLIPS`) is selected per board in
/// `fill_gr_info` from `GpuFacts::gr_max_clips` (`_nv033663rm` / `brand_caps::QUADRO`).
const fn pascal_gr_info(chip: u32, idx: u32) -> Option<u32> {
    let row = match idx {
        // MAX_WARPS_PER_SM
        0x0d => [128, 64, 64],
        0x14 => [6, 6, 2],   // LITTER_NUM_GPCS
        0x15 => [8, 6, 2],   // LITTER_NUM_FBPS
        0x17 => [5, 5, 3],   // LITTER_NUM_TPC_PER_GPC
        0x19 => [4, 4, 4],   // LITTER_NUM_MXBAR_FBP_PORTS
        0x1b => [16, 6, 2],  // LITTER_NUM_FBPAS
        0x1c => [2, 3, 1],   // LITTER_NUM_PES_PER_GPC
        0x1e => [3, 2, 3],   // LITTER_NUM_TPCS_PER_PES
        0x1f => [8, 2, 2],   // LITTER_NUM_MXBAR_HUB_PORTS
        0x20 => [1, 1, 1],   // LITTER_NUM_SM_PER_TPC
        0x25 => [16, 12, 4], // LITTER_NUM_LTCS
        0x28 => [0, 0, 0],   // LITTER_NUM_LTC_PER_FBP
        0x2b => [0, 0, 0],   // LITTER_NUM_FBPA_PER_FBP
        0x2c => [2, 2, 2],   // MAX_SUBCONTEXT_COUNT
        0x2e => [2, 2, 2],   // MAX_PER_ENGINE_SUBCONTEXT_COUNT
        _ => return None,
    };
    let group = match chip {
        0 => 0,
        2 | 4 | 6 => 1,
        7 | 8 => 2,
        _ => return None,
    };
    Some(row[group])
}

fn fill_gr_info(
    arch: [u32; 3],
    fs: &GrFloorsweeping,
    max_clips: u32,
    entries: &mut [[u8; 8]],
) -> NvStatus {
    // Only GK104 (impl 4) has a verified GR info table; do not fall back to generic
    // GV100 topology limits on GK106/GK107.
    if arch[0] == 0x0e0 && arch[1] != 4 {
        return status::NOT_SUPPORTED;
    }
    // Both pointer-based controls copy their temporary list back only after every index succeeds.
    if entries.iter().any(|entry| get(entry, 0) > 0x39) {
        return status::INVALID_ARGUMENT;
    }
    let gpc_count = fs.gpc_mask.count_ones();
    let mut tpc_count = 0u32;
    for &mask in fs.tpc_masks.iter().take(gpc_count as usize) {
        tpc_count += mask.count_ones();
    }
    let (sms_per_tpc, sm_version) = gr_arch_sm_params(arch);
    let sm_count = tpc_count * sms_per_tpc;
    for entry in entries {
        let idx = get(entry, 0);
        let val: u32 = match idx {
            0x00 => max_clips,
            0x03 => 0x200,
            0x05 => 0x10,
            0x07 => gpc_count,
            0x08 => sm_count,
            0x09 => tpc_count,
            0x0c => sm_version,
            0x0d => 0x40,
            0x0e => 0x20,
            0x0f | 0x10 => 0xa0,
            0x11 | 0x12 => 0x20,
            0x14 => 0x6,
            0x15 | 0x19 | 0x1f | 0x2a => 0x8,
            0x16 => 0x4,
            0x17 => 0x7,
            0x18 | 0x1a | 0x35 => 0x1,
            0x1b | 0x25 => 0x10,
            0x1c | 0x1e => 0x3,
            // GPU_CORE_COUNT: Kepler SMX has 192 CUDA cores/SM; later chips use 128/TPC.
            0x1d if arch[0] == 0x0e0 => sm_count * 192,
            0x1d => tpc_count * 128,
            0x20 | 0x28 | 0x2b | 0x2d => 0x2,
            // TENSOR_CORE_COUNT, `_nv033141rm`: none on Kepler, Maxwell, and Pascal.
            0x23 if matches!(arch[0], 0x0e0 | 0x110 | 0x120 | 0x130) => 0,
            0x23 => sm_count * 8,
            0x2c | 0x2e => 0x40,
            0x34 => 0xf,
            _ => 0,
        };
        let val = match (arch, gm107_gr_info(idx, sm_count)) {
            // Implementation 4 is GK104; the GK104 table does not describe GK106 or GK107.
            ([0x0e0, 4, _], _) => super::r470_compat::gk104_gr_info(idx, sm_count).unwrap_or(val),
            ([0x110, 7, _], Some(gm107)) => gm107,
            ([0x130, chip, _], _) => pascal_gr_info(chip, idx).unwrap_or(val),
            _ => val,
        };
        put(entry, 4, val);
    }
    status::OK
}

/// `NV0080_CTRL_GR_CAPS_TBL_SIZE`.
pub const GR_CAPS_TBL_SIZE: usize = 23;

/// Bits every pre-GSP chip gets from the stock 580.196.07 caps builder `_nv032912rm` [A] (reached
/// through the physical `0x20800a20`, `_nv057941rm`): the unconditional bits plus the two
/// properties every Maxwell, Pascal and Volta chip has (Graphics `0x159b`: byte 21 bit 7; the GR
/// engine's `0x1b1`, set by `_nv005794rm` for every ChipHal index 24..35: byte 20 bit 2).
const GR_CAPS_PRE_GSP: [u8; GR_CAPS_TBL_SIZE] = [
    0xb0, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x08, 0x00, 0x10,
    0x10, 0x00, 0x00, 0x00, 0x04, 0x80, 0x00,
];

/// Pre-GSP GR caps table (`0x801102`, `0x801109`, `0x20801227`) of a Maxwell or Pascal chip
/// (`Some` profile) or of GV100 (`None`). On top of `GR_CAPS_PRE_GSP`:
/// - chip bits [A]: Graphics properties that the NVOC initializer `_nv005781rm` sets per ChipHal
///   index (`0x158f`: byte 12 bit 0; `0x15a1`/`0x15aa`/`0x15a9`/`0x15b7`/`0x15be`/`0x15bf`: byte
///   20; `0x15b8`/`0x15b9`: byte 21), read by emulating the initializer for every index;
/// - platform bits: 580.178.04 `_nv033663rm` sets `0x158b` (byte 1 bit 6) when `OBJGPU+0x541b`
///   (`brand_caps::QUADRO`) is clear, else `0x1589`/`0x158a` (byte 1 bits 2, 3; one 16-bit store) [D].
///   The `0x542b` and
///   `0x542d` branding offsets below are from 580.196.07; they are not the 580.178.04 fields.
///   In 580.178.04, `_nv032908rm`
///   sets byte 18 bit 7 from `OBJGPU.bIsVgx` at +0x541d; `_nv030821rm` sets that field from
///   fuse id `0xff000021`, whose Maxwell/Pascal getter reads BAR0 0x21510 bit 0.
///
/// [O] Stock tables match on a GTX 850M (GM107, 580.196.11) and a GTX 1060 3GB (GP106, 580.196.07;
/// both with the later-version platform properties clear), and on GV100, whose bytes 1 and 18 are
/// what that later-version builder gives with its `0x542b`/`0x542d` branding properties set
/// (reports/native-hello-original-580/rea-ioctl-nested-single-gpu.json). A Tesla M10 (GM107, 580.196.11), which has
/// the Quadro bit and the VGX fuse, matches too [O].
/// The other chips are derived only; runtime writers of `0x15a0` (`_nv041978rm`) and `0x18e0`
/// (`_nv031721rm`) were not traced.
fn pre_gsp_gr_caps(
    chip: Option<&crate::gpu::legacy_hal::chip::ChipProfile>,
    is_vgx: bool,
    quadro: bool,
) -> [u8; GR_CAPS_TBL_SIZE] {
    use crate::gpu::legacy_hal::chip::ChipId;
    // (byte, bits) pairs.
    let bits: &[(usize, u8)] = match chip.map(|profile| profile.id) {
        Some(ChipId::Gm107 | ChipId::Gm108) => &[(20, 0x18)],
        Some(ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206) => &[(12, 0x01), (20, 0x01)],
        Some(ChipId::Gp100) => &[(12, 0x01), (20, 0xe0)],
        Some(ChipId::Gp102 | ChipId::Gp104 | ChipId::Gp106) => &[(12, 0x01), (21, 0x03)],
        Some(ChipId::Gp107 | ChipId::Gp108) => &[(12, 0x01), (21, 0x02)],
        // Kepler caps are 470-derived and not ported; never borrow Maxwell/Pascal bits.
        Some(ChipId::Gk104 | ChipId::Gk106 | ChipId::Gk107) => &[],
        None => &[(12, 0x01), (18, 0x80)],
    };
    let mut caps = GR_CAPS_PRE_GSP;
    // Kepler keeps its empty set, see above.
    if !matches!(
        chip.map(|p| p.id),
        Some(ChipId::Gk104 | ChipId::Gk106 | ChipId::Gk107)
    ) {
        caps[1] |= if quadro { 0x0c } else { 0x40 };
    }
    for &(byte, mask) in bits {
        caps[byte] |= mask;
    }
    // `_nv032908rm` reads OBJGPU+0x541d and sets byte 18 bit 7 for bIsVgx.
    // `_nv030821rm` derives it from fuse id 0xff000021 (BAR0 0x21510 bit 0). The GV100
    // table above keeps the bit as stock's answer of the recorded V100 has it.
    if chip.is_some() && is_vgx {
        caps[18] |= 0x80;
    }
    caps
}

/// `NV0080_CTRL_CMD_MSENC_GET_CAPS` and `NV0080_CTRL_MSENC_CAPS_TBL_SIZE`
/// (580.178.04 `ctrl0080msenc.h:59-87`).
pub const CMD_MSENC_GET_CAPS: u32 = 0x0080_1b01;
pub const MSENC_CAPS_TBL_SIZE: usize = 5;

/// `ctrlparamAcquire` rejects a list larger than V2's inline array before the pointer
/// copy. The MSENC converter then requires exactly five bytes (580.178.04
/// `rmapi_deprecated_control.c:243-264,361-376,757-789`).
pub fn msenc_caps_v1_table<'a>(
    params: &[u8],
    nested: &'a mut [u8],
) -> Result<&'a mut [u8], NvStatus> {
    if params.len() != 16 {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    if get(params, 0) as usize > MSENC_CAPS_TBL_SIZE {
        return Err(status::OUT_OF_RANGE);
    }
    legacy_caps_table(params, nested, MSENC_CAPS_TBL_SIZE).ok_or(status::INVALID_ARGUMENT)
}

/// The NVENC capability table `_nv046437rm` builds on Maxwell, Pascal and GV100, byte 0 to 4.
/// Bit 0 of byte 1 is fuse id `0xff000026` (`0x21610` bit 0 in `_nv029002rm`..`_nv029006rm`);
/// of byte 2, VBIOS flag 3 or (on Pascal `_nv031120rm` / GV100 `_nv031121rm`) bit 31 of `0x22408`;
/// of byte 3, VBIOS flag 1 or (on Pascal / GV100) bit 29 of `0x22408`; of byte 4, VBIOS flag 14.
/// Maxwell's `_nv031119rm` returns 0 for `0x22408` bits 29/31 (`use_strap = false`). Fuse id
/// `0xff000091`, one more source of byte 2, exists only on Turing and later.
#[inline(never)]
fn msenc_get_caps_v2(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    if !(gpu.is_gv100() || gpu.maxwell_pascal_chip().is_some()) {
        return status::NOT_SUPPORTED;
    }
    if !gpu.has_nvenc_engine() {
        return status::NOT_SUPPORTED;
    }
    let (Some([fuse, strap]), Some(flags)) = (gpu.nvenc_caps_words, gpu.vbios_nvenc_flags) else {
        return status::NOT_SUPPORTED;
    };
    let bit = |word: u32, at: u32| (word >> at & 1) as u8;
    let caps = [
        0,
        bit(fuse, 0),
        bit(flags, 3) | bit(strap, 31),
        bit(flags, 1) | bit(strap, 29),
        bit(flags, 14),
    ];
    crate::le::idx::copy(params, &caps);
    status::OK
}

/// Per-bit rule of the stock merge `_nv013959rm` [A] (580.196.07): the GET_CAPS handlers merge a
/// GPU's table into one already populated (V2 `bCapsPopulated`, or the next GPU of a V1 loop).
/// A bit in `GR_CAPS_MERGE_AND` stays set only if the GPU has it, a bit in `GR_CAPS_MERGE_OR` is
/// set if the GPU has it, every other bit is kept. Read by emulating the merge with all-zero and
/// all-one inputs; [O] it reproduces stock's GTX 1060 answers for four populated input patterns.
const GR_CAPS_MERGE_AND: [u8; GR_CAPS_TBL_SIZE] = [
    0xb4, 0x6e, 0x00, 0x00, 0x00, 0x00, 0x40, 0x41, 0x00, 0x00, 0x00, 0x00, 0x01, 0x80, 0x00, 0x10,
    0x00, 0x00, 0x01, 0x10, 0x04, 0x08, 0x00,
];
const GR_CAPS_MERGE_OR: [u8; GR_CAPS_TBL_SIZE] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00,
    0x10, 0x46, 0x7e, 0xe7, 0xfb, 0x57, 0x07,
];

fn gr_caps_merge(table: &mut [u8], caps: &[u8; GR_CAPS_TBL_SIZE]) {
    for (i, byte) in table.iter_mut().take(GR_CAPS_TBL_SIZE).enumerate() {
        *byte = *byte & (!GR_CAPS_MERGE_AND[i] | caps[i]) | caps[i] & GR_CAPS_MERGE_OR[i];
    }
}

/// 0x801102 `NV0080_CTRL_CMD_GR_GET_CAPS` (16 bytes, table behind `capsTbl`): a null table or a
/// `capsTblSize` other than 23 is INVALID_ARGUMENT before anything else (580.196.07 `_nv022239rm`
/// [A][O]); then `ready` (OK, or the status of a GPU without graphics static info); then the copy.
fn gr_caps_v1(
    params: &[u8],
    nested: &mut [u8],
    ready: NvStatus,
    caps: &[u8; GR_CAPS_TBL_SIZE],
) -> NvStatus {
    let Some(table) = legacy_caps_table(params, nested, GR_CAPS_TBL_SIZE) else {
        return status::INVALID_ARGUMENT;
    };
    if ready != status::OK {
        return ready;
    }
    crate::le::idx::copy(table, caps);
    status::OK
}

/// 0x20801227 `NV2080_CTRL_CMD_GR_GET_CAPS_V2` (`_nv058160rm` [D], 48 bytes).
pub fn gr_caps_v2(table: &[u8; GR_CAPS_TBL_SIZE], params: &mut [u8]) -> NvStatus {
    crate::le::idx::copy(params, table);
    params[0x28] = 1;
    status::OK
}

/// Maxwell/Pascal `0x801109` / `0x20801227` (580.196.07 `_nv022238rm` / `_nv058167rm` [A][O]):
/// copies the table, or merges it into a table the caller marked populated (`params[0x28]`).
fn gr_caps_v2_pre_gsp(table: &[u8; GR_CAPS_TBL_SIZE], params: &mut [u8]) -> NvStatus {
    if params[0x28] == 0 {
        return gr_caps_v2(table, params);
    }
    gr_caps_merge(params, table);
    status::OK
}

/// 0x2080121b `NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER` (`_nv058169rm` [D], 9240 bytes):
/// round-robin across active GPCs and their active TPCs, `sms_per_tpc` SMs per TPC, 9 x u16 per SM.
/// Not for GV100 (`gr_global_sm_order_gv100`).
pub fn gr_global_sm_order_for_arch(
    arch: [u32; 3],
    fs: &GrFloorsweeping,
    params: &mut [u8],
) -> NvStatus {
    // 580.178.04: 9,240 bytes = 512 * 18 B (`0x2400`) + `numSmCount`/`numTpc` at `0x2400`.
    // R620 620.73.04: 10,264 bytes = 512 * 20 B (`0x2800`) + `numSmCount`/`numTpc` at `0x2800`.
    if params.len() < 9240 {
        return status::INVALID_PARAM_STRUCT;
    }
    clear(params);
    let (entry_stride, tail_offset) = if params.len() >= 10_264 {
        (20usize, 0x2800usize)
    } else {
        (18usize, 0x2400usize)
    };
    let (sms_per_tpc, _) = gr_arch_sm_params(arch);
    let gpc_count = (fs.gpc_mask.count_ones() as usize).min(fs.tpc_masks.len());
    let mut num_tpc = 0u16;
    let mut num_sm = 0u16;
    let mut tpc_round = 0u32;
    loop {
        let mut any = false;
        for (gpc, &mask) in fs.tpc_masks.iter().enumerate().take(gpc_count) {
            let mut seen = 0u32;
            let mut found_tpc = None;
            for bit in 0..32u32 {
                if mask & (1u32 << bit) != 0 {
                    if seen == tpc_round {
                        found_tpc = Some(bit as u16);
                        break;
                    }
                    seen += 1;
                }
            }
            if let Some(bit) = found_tpc {
                any = true;
                // GM107 and GM108: the TPC's register index, as stock with a TPC disabled (`_nv033218rm`).
                let tpc_id = if arch[0] == 0x110 {
                    tpc_round as u16
                } else {
                    bit
                };
                for sm_in_tpc in 0..(sms_per_tpc as u16) {
                    if num_sm >= 0x200 {
                        break;
                    }
                    let base = usize::from(num_sm) * entry_stride;
                    let words: [u16; 9] = [gpc as u16, tpc_id, sm_in_tpc, num_tpc, 0, 0, 0, 0, 0];
                    for (w_idx, &w) in words.iter().enumerate() {
                        let lo = (w & 0xff) as u8;
                        let hi = (w >> 8) as u8;
                        params[base + 2 * w_idx] = lo;
                        params[base + 2 * w_idx + 1] = hi;
                    }
                    num_sm += 1;
                }
                num_tpc += 1;
            }
        }
        if !any {
            break;
        }
        tpc_round += 1;
    }
    params[tail_offset] = (num_sm & 0xff) as u8;
    params[tail_offset + 1] = (num_sm >> 8) as u8;
    params[tail_offset + 2] = (num_tpc & 0xff) as u8;
    params[tail_offset + 3] = (num_tpc >> 8) as u8;
    status::OK
}

/// GPC and TPC register index of each TPC of a GV100, in the order of the SM ids it writes.
fn gv100_tpcs(fs: &GrFloorsweeping) -> impl Iterator<Item = (usize, u32)> + '_ {
    let gpcs = fs.gpc_mask.count_ones() as usize;
    let tpc_counts = fs.tpc_masks.iter().take(gpcs).map(|mask| mask.count_ones());
    crate::gpu::gr_golden::cwd_sm_order(tpc_counts)
}

/// 0x2080121b on GV100: the SM ids as `program_cwd_floorsweep` writes them to the TPCs, two SMs per
/// TPC. `localTpcId` is the TPC's register index, `0..n-1` in its GPC. Stock divergence SD-178: stock
/// numbers the SMs in another order, and gives a `virtualTpcId`, which is 0 here.
#[inline(never)]
pub fn gr_global_sm_order_gv100(fs: &GrFloorsweeping, params: &mut [u8]) -> NvStatus {
    // 580, or R620, which has one more word in each entry.
    let (stride, counts) = match params.len() {
        10_264.. => (20, 0x2800),
        9240.. => (18, 0x2400),
        _ => return status::INVALID_PARAM_STRUCT,
    };
    // No TPC in the fuse words, for example after failed reads: stock has no SM order then either.
    if gv100_tpcs(fs).next().is_none() {
        return status::INVALID_STATE;
    }
    clear(params);
    let (mut sms, mut tpcs) = (0u16, 0u16);
    // 0x100 TPCs fill the 0x200 entries; a GV100 has at most 42.
    for (gpc, tpc) in gv100_tpcs(fs).take(0x100) {
        for local_sm in 0..crate::gpu::gr_init::SMS_PER_TPC as u16 {
            let entry = usize::from(sms) * stride;
            crate::le::idx::put_u16(params, entry, gpc as u16);
            crate::le::idx::put_u16(params, entry + 2, tpc as u16);
            crate::le::idx::put_u16(params, entry + 4, local_sm);
            crate::le::idx::put_u16(params, entry + 6, tpcs);
            sms += 1;
        }
        tpcs += 1;
    }
    crate::le::idx::put_u16(params, counts, sms);
    crate::le::idx::put_u16(params, counts + 2, tpcs);
    status::OK
}

/// `gpcId`, `localTpcId` and `virtualTpcId` of SM `sm` in the Pascal order.
fn pascal_sm(
    pes: &crate::gpu::pascal_sm_order::PesMasks,
    order: &crate::gpu::pascal_sm_order::SmOrder,
    sm: usize,
) -> Option<(u16, u16, u16)> {
    let slot = order.get(sm)?;
    let tpc = pes.logical_tpc(usize::from(slot.gpc), u32::from(slot.pes_tpc))?;
    Some((u16::from(slot.gpc), tpc as u16, u16::from(slot.pes_tpc)))
}

/// 0x2080121b on Pascal: the SM order the graphics bring-up programmed (`pascal_sm_order`), as
/// NVIDIA's 580.178.04 answers it on Pascal: `gpcId`, `localTpcId` (the TPC's register index,
/// `0..n-1` in its GPC), `localSmId` 0, `globalTpcId` = the SM id, `virtualTpcId` (the
/// PES-aware TPC bit number); `virtualGpcId`, `migratableTpcId`, `ugpuId` and `physicalCpcId`
/// stay 0 as in NVIDIA's answer. Returns `None` without modifying `params` when the masks give
/// no valid order, so the caller can fall back to `gr_global_sm_order_for_arch`.
/// Out of line so the control dispatcher's kernel stack frame does not grow by it.
#[inline(never)]
pub fn gr_global_sm_order_pascal(
    pes: &crate::gpu::pascal_sm_order::PesMasks,
    params: &mut [u8],
) -> Option<NvStatus> {
    if params.len() < 9240 {
        return Some(status::INVALID_PARAM_STRUCT);
    }
    let order = pes.sm_order()?;
    // R620 inserts virtualDpcId after virtualGpcId: virtualTpcId shifts from word 8 to word 9.
    let (entry_stride, tail_offset, virtual_tpc_word) = if params.len() >= 10_264 {
        (20usize, 0x2800usize, 9usize)
    } else {
        (18usize, 0x2400usize, 8usize)
    };
    let slot_of = |sm: usize| pascal_sm(pes, &order, sm);
    // Validate every entry before touching `params`, so a `None` leaves it for the fallback.
    if (0..order.len()).any(|sm| slot_of(sm).is_none()) {
        return None;
    }
    clear(params);
    let mut put16 = |at: usize, value: u16| {
        params[at] = value as u8;
        params[at + 1] = (value >> 8) as u8;
    };
    for sm in 0..order.len() {
        let (gpc, tpc, virtual_tpc) = slot_of(sm)?;
        let base = sm * entry_stride;
        put16(base, gpc);
        put16(base + 2, tpc);
        put16(base + 6, sm as u16);
        put16(base + 2 * virtual_tpc_word, virtual_tpc);
    }
    let count = order.len() as u16;
    put16(tail_offset, count);
    put16(tail_offset + 2, count);
    Some(status::OK)
}

/// 0x2080120f `NV2080_CTRL_CMD_GR_GET_SM_TO_GPC_TPC_MAPPINGS` (`_nv058181rm`): GPC and TPC of each SM,
/// the first two words of each entry of 0x2080121b. The reply has 240 pairs of words, then
/// the SM count and the route. Stock leaves the pairs after the last SM, and answers INVALID_STATE while the
/// order is not known. So does this, also for GM20x and for a Pascal without PES masks, where 0x2080121b still
/// answers a round-robin order. GV100 has this driver's own order (stock divergence SD-178).
#[inline(never)]
pub fn gr_sm_to_gpc_tpc(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    const PAIRS: usize = 240;
    if params.len() != 8 * PAIRS + 24 {
        return status::INVALID_PARAM_STRUCT;
    }
    // Every check comes before the first write.
    let fits = |sms: usize| match sms {
        0 => status::INVALID_STATE,
        n if n > PAIRS => status::INVALID_LIMIT,
        _ => status::OK,
    };
    let mut count = 0;
    let mut put = |gpc: u32, tpc: u32| {
        crate::le::idx::put_u32(params, 8 * count, gpc);
        crate::le::idx::put_u32(params, 8 * count + 4, tpc);
        count += 1;
    };
    match (gpu.arch()[0], &gpu.gr_fs, &gpu.gr_pes) {
        // GM107 and GM108 have one GPC: `_nv033218rm` numbers its TPCs in the order of their registers.
        (0x110, Some(fs), _) if fs.gpc_mask.count_ones() == 1 => {
            let tpcs = fs.tpc_masks[0].count_ones();
            let status = fits(tpcs as usize);
            if status != status::OK {
                return status;
            }
            for tpc in 0..tpcs {
                put(0, tpc);
            }
        }
        (0x130, _, Some(pes)) => {
            let Some(order) = pes.sm_order() else {
                return status::INVALID_STATE;
            };
            if (0..order.len()).any(|sm| pascal_sm(pes, &order, sm).is_none()) {
                return status::INVALID_STATE;
            }
            let status = fits(order.len());
            if status != status::OK {
                return status;
            }
            for (gpc, tpc, _) in (0..order.len()).filter_map(|sm| pascal_sm(pes, &order, sm)) {
                put(u32::from(gpc), u32::from(tpc));
            }
        }
        (0x140, Some(fs), _) => {
            let sms_per_tpc = crate::gpu::gr_init::SMS_PER_TPC as usize;
            let status = fits(gv100_tpcs(fs).count() * sms_per_tpc);
            if status != status::OK {
                return status;
            }
            for (gpc, tpc) in gv100_tpcs(fs) {
                for _ in 0..sms_per_tpc {
                    put(gpc as u32, tpc);
                }
            }
        }
        _ => return status::INVALID_STATE,
    }
    crate::le::idx::put_u32(params, 8 * PAIRS, count as u32);
    status::OK
}

/// 0x20802a0a `NV2080_CTRL_CMD_CE_GET_ALL_CAPS` (`_nv057478rm`, 136 bytes).
///
/// Matches GV100 PCE-LCE auto-config table (`DAT_00f8f4a0` in `_nv039739rm`):
/// - 0 active NVLink links (`active_nvlink_mask == 0`, e.g. single-GPU VFIO / PCIe):
///   `presentMask = 0x0f` (CE0..CE3 -> 2 GRCE + 2 async CE -> `async_engine_count = 2`).
/// - Active NVLink links (`active_nvlink_mask != 0`, e.g. 8-GPU SXM2):
///   `presentMask = 0xff` (CE0..CE7 -> 2 GRCE + 6 async CE -> `async_engine_count = 6`).
pub fn ce_all_caps(active_nvlink_mask: u32, params: &mut [u8]) -> NvStatus {
    clear(params);
    const GV100_CE_CAPS: [u16; 8] = [
        0x01e3, 0x01e3, 0x03e4, 0x03e8, 0x01f2, 0x01f2, 0x03f0, 0x03f0,
    ];
    let (ce_count, present_mask): (usize, u8) = if active_nvlink_mask != 0 {
        (8, 0xff)
    } else {
        (4, 0x0f)
    };
    for (i, &cap) in GV100_CE_CAPS[..ce_count].iter().enumerate() {
        if 2 * i + 1 < params.len() {
            params[2 * i] = (cap & 0xff) as u8;
            params[2 * i + 1] = (cap >> 8) as u8;
        }
    }
    if params.len() >= 0x84 {
        params[0x80] = present_mask;
    }
    status::OK
}

/// Architecture-aware `0x20802a0a` (`NV2080_CTRL_CMD_CE_GET_ALL_CAPS`, 136 bytes):
/// - Maxwell (`0x110`/`0x120`): matches stock 580.178.04 `NV2080_CTRL_CE_CAPS` (no
///   `BL_SIZE_GT_64K`): async CE = `0x0360` (`SYSMEM | P2P | NONPIPELINED_BL | PIPELINED_BL`),
///   GRCE (CE2) = `0x0361` (`GRCE | 0x0360`), `present` from `mapping` (`0x05` on GM10x/GM206,
///   `0x07` on GM200/GM204; verified against bare-metal Tesla M10 recording in #245).
/// - Pascal GP102..GP108 (`0x130`, implementation != 0), the same rule on every board:
///   GRCE0/1 = `0x03e3` (shared) or `0x03e1`, every async CE = `0x03e0`, `present` from
///   `mapping`. Stock 580.178.04 [D]/[E]: the control (`_nv057478rm` -> `_nv057479rm`) takes the
///   physical caps from `0x20802a0b` (`_nv057481rm` -> `_nv018962rm` per CE): `GRCE` (`0x01`,
///   `_nv018998rm`), `SHARED` (`0x02`, CE slot `+0x2a0` = `_nv019004rm`), `0x60`, and
///   `BL_SIZE_GT_64K` (`0x80`, CE property `+0x45b`, 1 on GP10x except GP100); CE slot `+0x278`
///   is `_nv018881rm` on GM10x..GP108, which sets both `0x0100` and `0x0200` unconditionally
///   (`_nv018882rm`, the variant that reads `+0x45e`, is bound only on GV100). The KernelCE slot
///   `+0x160` that adds `SYSMEM_READ`/`SYSMEM_WRITE`/`NVLINK_P2P` (`_nv039699rm` ->
///   `_nv039741rm`) is bound only on GP100 and GV100; GP102..GP108 get the empty `_nv039700rm`.
///   [O] Tesla P40 (`10de:1b38`) and GTX 1080 Ti (`10de:1b06`, #371): `e303 e303 e003 e003`.
/// - Pascal GP100: PCIe (no NVLink) as recorded on the Tesla P100 PCIe (#286); with active
///   NVLink GRCE0/1 = `0x01e3` (shared) or `0x01e1`, CE2 = `0x03e4` (`SYSMEM_READ`),
///   CE3 = `0x03e8` (`SYSMEM_WRITE`), NVLink CEs 4..5 = `0x03f0`, `present` from `mapping` (#177).
/// - Volta (`0x140`, GV100) and default: delegates verbatim to [`ce_all_caps`].
pub fn ce_all_caps_for_arch(
    arch: [u32; 3],
    active_nvlink_mask: u32,
    mapping: &CeMapping,
    params: &mut [u8],
) -> NvStatus {
    match arch[0] {
        0x0e0 | 0x110 | 0x120 => {
            clear(params);
            let mut present = (!mapping.stubbed()) & 0x07;
            if present == 0 {
                present = if arch[0] == 0x110 || arch[1] == 6 {
                    0x05
                } else {
                    0x07
                };
            }
            // Maxwell: CE0 (and CE1 on GM200/GM204) are async CEs; CE2 is GRCE.
            for lce in 0..3usize {
                if (present >> lce) & 1 == 0 {
                    continue;
                }
                let cap: u16 = if lce == 2 { 0x0361 } else { 0x0360 };
                if 2 * lce + 1 < params.len() {
                    params[2 * lce] = (cap & 0xff) as u8;
                    params[2 * lce + 1] = (cap >> 8) as u8;
                }
            }
            if params.len() >= 0x84 {
                params[0x80] = present as u8;
            }
            status::OK
        }
        0x130 => {
            clear(params);
            let max_lce: usize = if arch[1] == 0 {
                6
            } else if arch[1] <= 6 {
                4
            } else {
                3
            };
            let max_mask: u32 = (1u32 << max_lce) - 1;
            let mut present = (!mapping.stubbed()) & max_mask;
            if present == 0 {
                present = if arch[1] >= 7 { 0x05 } else { 0x0f };
            }
            for lce in 0..max_lce {
                if (present >> lce) & 1 == 0 {
                    continue;
                }
                let cap: u16 = if arch[1] == 0 && active_nvlink_mask == 0 {
                    // GP100 PCIe (verified on 2x Tesla P100-PCIE-16GB stock 580.178.04, #286):
                    // CE0=0x0364 (SYSMEM_READ), CE1=0x0368 (SYSMEM_WRITE), CE2=0x0361 (GRCE),
                    // no BL_SIZE_GT_64K (0x80) bit.
                    match lce {
                        0 => 0x0364,
                        1 => 0x0368,
                        2 => {
                            if mapping.grce_shared(2) {
                                0x0363
                            } else {
                                0x0361
                            }
                        }
                        _ => 0x0360,
                    }
                } else if arch[1] != 0 {
                    // GP102..GP108: `_nv018881rm` sets 0x0100|0x0200 and no KernelCE
                    // SYSMEM_READ/WRITE bits are added (see the doc comment).
                    match lce {
                        0 | 1 => {
                            if mapping.grce_shared(lce) {
                                0x03e3
                            } else {
                                0x03e1
                            }
                        }
                        _ => 0x03e0,
                    }
                } else {
                    match lce {
                        0 | 1 => {
                            if mapping.grce_shared(lce) {
                                0x01e3
                            } else {
                                0x01e1
                            }
                        }
                        2 => 0x03e4,
                        3 => 0x03e8,
                        _ => {
                            if active_nvlink_mask != 0 {
                                0x03f0
                            } else {
                                0x03e0
                            }
                        }
                    }
                };
                if 2 * lce + 1 < params.len() {
                    params[2 * lce] = (cap & 0xff) as u8;
                    params[2 * lce + 1] = (cap >> 8) as u8;
                }
            }
            if params.len() >= 0x84 {
                params[0x80] = present as u8;
            }
            status::OK
        }
        0x150 => {
            clear(params);
            let mut present = (!mapping.stubbed()) & 0x0f;
            if present == 0 {
                present = 0x0f;
            }
            for lce in 0..4usize {
                if (present >> lce) & 1 == 0 {
                    continue;
                }
                let cap: u16 = match lce {
                    0 | 1 => {
                        if mapping.grce_shared(lce) {
                            0x01e3
                        } else {
                            0x01e1
                        }
                    }
                    2 => 0x03e4,
                    _ => 0x03e8,
                };
                if 2 * lce + 1 < params.len() {
                    params[2 * lce] = (cap & 0xff) as u8;
                    params[2 * lce + 1] = (cap >> 8) as u8;
                }
            }
            if params.len() >= 0x84 {
                params[0x80] = present as u8;
            }
            status::OK
        }
        0x140 => {
            clear(params);
            let (present, words) = gv100_ce_caps(active_nvlink_mask, mapping);
            for (lce, &cap) in words.iter().enumerate() {
                if (present >> lce) & 1 != 0 && 2 * lce + 1 < params.len() {
                    params[2 * lce] = (cap & 0xff) as u8;
                    params[2 * lce + 1] = (cap >> 8) as u8;
                }
            }
            if params.len() >= 0x84 {
                params[0x80] = present;
            }
            status::OK
        }
        _ => ce_all_caps(active_nvlink_mask, params),
    }
}

/// [`ce_all_caps_for_arch`] for the copy-engine state of this GPU.
fn ce_all_caps_loaded(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    let mapping = match gpu.ce {
        CeState::Loaded(mapping) => Some(mapping),
        CeState::Unknown => CeMapping::default_for_arch(gpu.arch()),
        CeState::NotLoaded => None,
        CeState::Invalidated => return status::INVALID_STATE,
    };
    match mapping {
        Some(mapping) => ce_all_caps_for_arch(gpu.arch(), gpu.active_nvlink_mask, &mapping, params),
        None => status::NOT_SUPPORTED,
    }
}

/// The R580 COPY0..9 and COMP_DECOMP_COPY0..9 names of the ten slots
/// retained by [`crate::gpu::gsp_split_turing::filter_ce_caps`].
pub fn ce_caps_v2_index(engine: u32) -> Option<usize> {
    let rm = crate::gpu::ga10x_gsp::nv2080_to_rm_engine_type(engine)?;
    let slot = crate::gpu::kchan::copy_engine_index_from_rm(rm as u32)?;
    (slot < 10).then_some(slot as usize)
}

/// `NV2080_CTRL_CMD_CE_GET_CAPS_V2` (0x20802a03): `ceEngineType` at 0, `capsTbl[2]` at 4, taken
/// from `all`, the `GET_ALL_CAPS` reply. Stock 580.178.04 leaves bytes 6 and 7 alone
/// on both COPY and COMP_DECOMP_COPY queries. A refusal writes nothing.
pub fn ce_caps_v2(all: &[u8], params: &mut [u8]) -> NvStatus {
    if params.len() < 8 || all.len() < 0x88 {
        return status::INVALID_PARAM_STRUCT;
    }
    let Some(lce) = ce_caps_v2_index(get(params, 0)) else {
        return status::NOT_SUPPORTED;
    };
    if quad(all, 0x80) & (1 << lce) == 0 {
        return status::NOT_SUPPORTED;
    }
    params[4] = all[2 * lce];
    params[5] = all[2 * lce + 1];
    status::OK
}

/// GV100 `NV2080_CTRL_CMD_CE_GET_ALL_CAPS` facts: the present mask and the cap word of each
/// LCE `0..8` (zero for an LCE not present), derived from the programmed `CeMapping`
/// (`_nv018882rm` + `_nv039741rm`) so topologies with fewer than 8 LCEs (4-GPU NV2 `0x7f`,
/// dual-V100 NV6 `0x3f`, dual-V100 NV2 `0x1f`, PCIe `0x0f`) never advertise stubbed 0-PCE
/// LCEs (#486) and unshared 2-PCE P2P LCEs report `0x03f0` instead of `SHARED` `0x01f2`.
/// [`ce_all_caps_for_arch`] writes these as the control's bytes; the UVM copy-engine caps
/// reply (`query_copy_engines_caps_with_rm_into`) reads the same words.
pub fn gv100_ce_caps(active_nvlink_mask: u32, mapping: &CeMapping) -> (u8, [u16; 8]) {
    let max_mask: u32 = if active_nvlink_mask != 0 { 0xff } else { 0x0f };
    let mut present = (!mapping.stubbed()) & max_mask;
    if present == 0 {
        present = max_mask;
    }
    let mut words = [0u16; 8];
    for (lce, word) in words.iter_mut().enumerate() {
        if (present >> lce) & 1 == 0 {
            continue;
        }
        let shared = mapping.is_lce_shared(lce);
        let pce_count = mapping.pce_mask_for_lce(lce).count_ones();
        let bl_bits: u16 = if !shared {
            0x0300
        } else {
            let pipelined = if pce_count <= 2 { 0x0100 } else { 0 };
            let nonpipelined = if pce_count == 1 { 0x0200 } else { 0 };
            pipelined | nonpipelined
        };
        let role_bits: u16 = match lce {
            0 | 1 => 0x0001,
            2 => 0x0004,
            3 => 0x0008,
            _ => {
                if active_nvlink_mask != 0 {
                    0x0010
                } else {
                    0
                }
            }
        };
        *word = 0x00e0 | bl_bits | role_bits | if shared { 0x0002 } else { 0 };
    }
    (present as u8, words)
}

/// 0x20808159 (332 bytes, closed-only): a count of 1..=41 followed by (index, value)
/// pairs; each value becomes the byte GPU+0x6d66+index. A count outside the range, or any
/// index of 41 or more, is INVALID_ARGUMENT and nothing reaches the caller.
pub fn byte_table(gpu: &GpuProps, params: &mut [u8]) -> NvStatus {
    let count = get(params, 0) as usize;
    if count == 0 || count > BYTE_TABLE_ENTRIES {
        return status::INVALID_ARGUMENT;
    }
    if (0..count).any(|entry| get(params, 4 + 8 * entry) as usize >= BYTE_TABLE_ENTRIES) {
        return status::INVALID_ARGUMENT;
    }
    for entry in 0..count {
        let index = get(params, 4 + 8 * entry) as usize;
        put(params, 8 + 8 * entry, u32::from(gpu.byte_table[index]));
    }
    status::OK
}

/// 0xcb330101 `NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES` (6 bytes). Byte 0 is the
/// CPU capability; bytes 1..=5 come from the GPU manager's confidential-computing
/// capabilities, which stay clear without a ConfidentialCompute engine (a GV100 has none).
pub fn cc_capabilities(system: &SystemProps, params: &mut [u8]) -> NvStatus {
    let [enabled, a5, a7, a8] = system.cc;
    clear(params);
    params[0] = match (enabled, a5, a7, a8) {
        (false, ..) => 0,
        (true, true, ..) => 3,
        (true, false, true, _) => 4,
        (true, false, false, true) => 2,
        (true, false, false, false) => 1,
    };
    status::OK
}

/// The two system-wide confidential-computing queries, on a system whose GPUs have the feature off (nvidia_rs never
/// turns it on): 0xcb330104 `NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_GPUS_STATE` (1 byte, `bAcceptClientRequest`) is 0, and
/// 0xc56f010e `NV_CONF_COMPUTE_CTRL_GET_SECURITY_POLICY` (8 bytes, `attackerAdvantage`) is the default. As stock
/// 580.178.04 answers on a Quadro RTX 6000 [O]. The GV100 emulation recorded `INVALID_LOCK_STATE` for them
/// (`ctrl_ext10`), because it called the handlers without the locks they check.
pub fn cc_system_query(cmd: u32, params: &mut [u8]) -> Option<NvStatus> {
    /// `SECURITY_POLICY_ATTACKER_ADVANTAGE_DEFAULT` (ctrlc56f.h)
    const ATTACKER_ADVANTAGE_DEFAULT: u32 = 60;
    match cmd {
        ctrl_ext10::CMD_CLS_CB33_0104 => clear(params),
        ctrl_ext10::CMD_CLS_C56F_010E => {
            clear(params);
            put(params, 0, ATTACKER_ADVANTAGE_DEFAULT);
        }
        _ => return None,
    }
    Some(status::OK)
}

/// 0x20800145: the client takes the compute-mode reservation of the GPU.
pub fn acquire_reservation(gpu: &mut GpuProps, client: u32) -> NvStatus {
    match gpu.compute_mode_rules {
        0 => {}
        2 => return status::STATE_IN_USE,
        _ if gpu.compute_reservation != 0 => return status::STATE_IN_USE,
        _ => {}
    }
    gpu.compute_reservation = client;
    status::OK
}

/// 0x20800146: only the holder can release.
pub fn release_reservation(gpu: &mut GpuProps, client: u32) -> NvStatus {
    if gpu.compute_reservation == client {
        gpu.compute_reservation = 0;
        status::OK
    } else {
        status::STATE_IN_USE
    }
}

/// 0x800292 `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (804 bytes): the handler stores the
/// capacity 200 in the count word, then `gpuGetClassList` writes the classes and the count.
/// With more classes than the capacity the status is 0x3a and the count word keeps 200.
pub fn class_list(gpu: &GpuFacts, stage: Stage, params: &mut [u8]) -> NvStatus {
    put(params, 0, class_db::CLASS_LIST_CAPACITY);
    let (head, list) = params.split_at_mut(4);
    match gpu.write_classes(stage, class_db::CLASS_LIST_CAPACITY, Some(list)) {
        Ok(count) => {
            put(head, 0, count);
            status::OK
        }
        Err(status) => status,
    }
}

/// 0x801402 `NV0080_CTRL_CMD_HOST_GET_CAPS_V2` (3 bytes) of a one-GPU device.
pub fn host_caps(system: &SystemProps, gpu: &GpuProps, params: &mut [u8]) -> NvStatus {
    crate::le::idx::copy(
        &mut params[..kernel_bus::HOST_CAPS_BYTES],
        &kernel_bus::host_caps(&system.chipset, gpu.byte_93f),
    );
    status::OK
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `instance` is the device instance.
    Device,
    /// `instance` is the subdevice instance.
    Subdevice,
    BinaryApi,
    /// 0x2 (`NV01_CONTEXT_DMA`); `instance` holds the backing `hMemory` handle.
    ContextDma,
    /// 0x00da (`NV_SEMAPHORE_SURFACE`); `instance` holds the `SemSurfEntry::id` (0 if unbound).
    SemaphoreSurface,
    ConfidentialCompute,
    MpsCompute,
    /// `0xc639` (`AMPERE_SMC_CONFIG_SESSION`) or `0xc640` (`AMPERE_SMC_MONITOR_SESSION`);
    /// its retained `/dev/nvidia-caps` descriptor token lives in `cap_sessions`.
    SmcSession,
    /// 0x90f1; its state is in the space table.
    VaSpace,
    /// 0x503c; its registrations are in the P2P table.
    ThirdPartyP2p,
    /// 0x503b (`NV50_P2P`); its GPU pair is in the P2P link table.
    P2p,
    /// 0x40, 0x3e, 0x50a0 or 0x71; its state is in the memory table.
    Memory,
    /// 0xa06c, 0x9067, 0xc36f, 0xc3c0 and 0xc3b5; their state is in the channel table.
    ChannelGroup,
    ContextShare,
    Channel,
    EngineObject,
    /// 0x79; its registration is in the event table.
    Event,
}

/// A memory object's identity (`memory::Table::object_id`) as `Entry::ctxdma_memory_id` keeps it:
/// the low 32 bits, never 0 for an object (0 means "no memory object").
pub(crate) fn memory_id32(id: Option<u64>) -> u32 {
    id.map_or(0, |id| (id as u32).max(1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub client: u32,
    pub handle: u32,
    pub parent: u32,
    pub kind: Kind,
    /// GPU id of the GPU the object is bound to; 0 for objects without one.
    pub gpu_id: u32,
    pub instance: u32,
    /// GPU instance the control cache files this object's replies under: the original
    /// records it when a device or a subdevice is allocated and drops it at their release.
    pub cache_instance: Option<u8>,
    /// RC watchdog requests of a subdevice (Subdevice +0x689..+0x68b).
    pub watchdog: Requests,
    /// Per-subdevice held counts for `0x20808163`/`0x20808164` resource locks (reclaimed on destruct).
    pub resource_locks: [u32; 3],
    /// VA mode of a device (`NV_DEVICE_ALLOCATION_VAMODE_*`).
    pub va_mode: u32,
    /// A device made without VA flags and sizes: its default address space is the plain one.
    pub va_plain: bool,
    /// The selected default VA space has the geometry of `VaSpace::DEVICE_DEFAULT`.
    /// Retrying page-table allocations in system memory changes placement only.
    pub default_va_geometry: bool,
    /// `0x2` (`NV01_CONTEXT_DMA`) byte offset and limit within the backing memory object. A debugger
    /// session (0x83de) keeps the `channel::Object::serial` of its target in `dma_offset`, 0 for none.
    pub dma_offset: u64,
    pub dma_limit: u64,
    /// Device default VA space root page directory (for split-VAS GSP-RM `hVASpace == 0`).
    pub default_pdb: Option<PageDir>,
    /// Unique VA-space identity for this Device's default VA space.
    pub default_space_id: u64,
    /// Device default for new non-EGM vidmem requests with DEFAULT physicality (0x801308).
    pub vidmem_physicality: u32,
    /// Byte offset, limit and flags for `0x0002` (`NV01_CONTEXT_DMA`,
    /// `NV_CONTEXT_DMA_ALLOCATION_PARAMS` +0x04/+0x10/+0x18); 0 for all other object kinds.
    pub ctxdma_flags: u32,
    pub ctxdma_offset: u64,
    pub ctxdma_limit: u64,
    /// For a `ContextDma`: the identity (`memory::Table::object_id`, low 32 bits) of the memory
    /// object `instance` named when the context DMA was constructed, or 0 when it named no memory
    /// object. The alias resolves to that object only, never to a later object that reuses the
    /// handle. 32 bits keep `Entry` within the stack budget; a false match would need two objects
    /// under the same client and handle exactly 2^32 memory allocations apart.
    pub ctxdma_memory_id: u32,
    /// True for BAR0 register-window objects that also implement `INotifier` (e.g. NvDisplay
    /// Core/Window/WindowImm/CursorImm channels `0xc*7d`/`0xc*7e`/`0xc*7b`/`0xc*7a`), allowing
    /// `NV01_EVENT_KERNEL_CALLBACK_EX` (`0x7e`) flip/awaken callbacks to bind to them.
    pub is_notifier: bool,
}

/// Address spaces and ThirdPartyP2P objects a node can hold; a full table answers
/// INSUFFICIENT_RESOURCES where the original would allocate.
pub const VA_SPACES: usize = 256;
pub const P2P_OBJECTS: usize = 8;
pub const P2P_LINKS: usize = 32;

/// What a clean scrub grant does with a compressible PTE kind.
/// Physical CE memset does not clear the compression bit cache. Until a virtual `0x09`
/// scrub exists, `COMPR_REQUIRED` fails closed and `COMPR_ANY` downgrades without a VRAM write.
/// Stock divergence SD-109.
enum ComprPolicy {
    Reject,
    Downgrade,
    Keep,
}

fn clean_grant_compr(pte_kind: u8, compr_req: u32) -> ComprPolicy {
    if !matches!(pte_kind, 0x08..=0x0e) {
        return ComprPolicy::Keep;
    }
    if compr_req == 1 {
        ComprPolicy::Reject
    } else {
        ComprPolicy::Downgrade
    }
}

/// Rewrites `reply` to the uncompressed kind. Does not touch VRAM.
fn downgrade_compressible(reply: &mut [u8]) -> u8 {
    let alloc_kind = get(reply, 4);
    let out_attr = get(reply, 24) & !(3 << 12);
    let pte_kind = choose_turing_vram_kind(alloc_kind, out_attr);
    put(reply, 24, out_attr);
    put(reply, 32, u32::from(pte_kind));
    let out_attr2 = get(reply, 28);
    if out_attr2 & 0x2_0000 == 0 {
        put(reply, 28, (out_attr2 & !3) | 1);
    }
    pte_kind
}

#[cfg(test)]
mod compr_policy {
    use super::{clean_grant_compr, ComprPolicy};

    #[test]
    fn required_compressible_kind_fails_closed() {
        assert!(matches!(clean_grant_compr(0x08, 1), ComprPolicy::Reject));
        assert!(matches!(clean_grant_compr(0x0e, 1), ComprPolicy::Reject));
    }

    #[test]
    fn optional_compressible_kind_downgrades() {
        assert!(matches!(clean_grant_compr(0x09, 0), ComprPolicy::Downgrade));
        assert!(matches!(clean_grant_compr(0x09, 2), ComprPolicy::Downgrade));
    }

    #[test]
    fn uncompressed_kind_is_left_alone() {
        assert!(matches!(clean_grant_compr(0x06, 1), ComprPolicy::Keep));
        assert!(matches!(clean_grant_compr(0x00, 0), ComprPolicy::Keep));
    }
}

/// Selects the uncompressed Turing+ MMU v2 PTE kind matching 580.196.07
/// `memmgrChooseKind_TU102` (`0x23d030`) / `memmgrChooseKindZ_TU102` (`0x23cf50`):
/// depth/stencil (`alloc_kind` 1 | 16) uses the Z-kind table; all non-depth VRAM uses
/// `0x06` (`NV_MMU_PTE_KIND_GENERIC_MEMORY`).
pub(crate) fn choose_turing_vram_kind(alloc_kind: u32, attr: u32) -> u8 {
    if matches!(alloc_kind, 1 | 16) {
        let depth = attr & 0x7;
        let zs_packing = ((attr >> 19) & 0x7) as usize;
        let z_float = (attr & 0x4_0000) != 0;
        let zk = if depth == 1 && zs_packing == 0 {
            0x02u8 // NV_MMU_PTE_KIND_S8
        } else if z_float {
            match zs_packing {
                2 => 0x06, // NV_MMU_PTE_KIND_GENERIC_MEMORY (ZF32)
                5 => 0x04, // NV_MMU_PTE_KIND_ZF32_X24S8
                _ => 0x07, // NV_MMU_PTE_KIND_INVALID
            }
        } else {
            const Z_KIND_FIXED: [u8; 8] = [0x05, 0x03, 0x07, 0x05, 0x03, 0x07, 0x07, 0x01];
            Z_KIND_FIXED[zs_packing]
        };
        if zk == 0x07 {
            0x06
        } else {
            zk
        }
    } else {
        0x06
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct P2pLinkEntry {
    client: u32,
    handle: u32,
    gpu_a: u32,
    gpu_b: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpaceEntry {
    client: u32,
    handle: u32,
    /// Shared identity across original and `NV_ESC_RM_DUP_OBJECT` handles to the same VA space.
    space_id: u64,
    space: Constructed,
    /// The page directory the owner of an externally owned space registered.
    directory: Option<PageDir>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct P2pEntry {
    client: u32,
    handle: u32,
    state: P2p,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemaphoreSurfaceEntry {
    pub client: u32,
    pub handle: u32,
    pub semsurf_id: u32,
    pub sem_gpu: u32,
    pub sem_size: u64,
    pub sem_backing: Backing,
    pub max_gpu: u32,
    pub max_size: u64,
    pub max_backing: Option<Backing>,
    pub same_as_sem: bool,
    pub is_64bit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CapSession {
    client: u32,
    handle: u32,
    class: u32,
    token: u64,
}

/// Collects the native root directory of the last removed alias of a VA space, keeping a
/// recorded directory if an earlier alias of the same `space_id` already carried one.
fn incoming_space_root(old: SpaceEntry, removed: &mut Option<(u64, Option<PageDir>)>) {
    match removed {
        Some((sid, directory)) if *sid == old.space_id => {
            if directory.is_none() {
                *directory = old.directory;
            }
        }
        _ => *removed = Some((old.space_id, old.directory)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaMapRecord {
    pub client: u32,
    pub dma: u32,
    pub memory: u32,
    pub resolved_mem: u32,
    pub gpu: u32,
    pub space_pdb: u64,
    /// Monotonic owning VA-space identity (`SpaceEntry::space_id` or `Entry::default_space_id`,
    /// `0` when untracked) so a `pending_cleanup` record can never unmap a recycled root page
    /// belonging to another client.
    pub space_id: u64,
    pub va: u64,
    pub size: u64,
    pub phys_gpu: u32,
    pub phys_size: u64,
    pub phys_backing: Option<Backing>,
    pub pending_cleanup: bool,
    pub hw_mapped: bool,
    /// Made by a memory mapper: a bind, or with `pending_cleanup` a reservation or recovery record, whose `hw_mapped`
    /// marks the pin handoff.
    pub mem_mapper: bool,
    /// True when `dma` is a `FLAG_SPARSE` virtual allocation (so freeing backing memory while
    /// `dma` remains live restores sparse PTEs).
    pub dma_sparse: bool,
    /// How to write its page table entries again; `None`: only the call that made the mapping knew. Few bytes: past 128
    /// for the whole record, copies of it become calls to `memcpy`.
    pub made: Option<DmaMapMade>,
}

/// The memory of a bind that a memory mapper made.
#[derive(Clone, Copy, Debug)]
pub struct BoundMemory {
    pub memory: u32,
    pub resolved_mem: u32,
    pub made: Option<DmaMapMade>,
}

/// A bind that [`GpuClasses::split_bind`] made two records of.
pub(super) struct SplitBind {
    left: usize,
    right: usize,
    whole: DmaMapRecord,
}

/// What a mapping's page table entries were made from, next to the backing ([`DmaMapRecord::made`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaMapMade {
    /// The first 4 KiB page of the backing.
    pub page: u32,
    /// `NVOS46_FLAGS`.
    pub flags: u32,
    /// The page kind with `PTE_KIND_OVERRIDE`, else 0.
    pub kind: u8,
}

impl DmaMapMade {
    /// `kind`: the one that `NVOS46_FLAGS_PTE_KIND_OVERRIDE` asks for. A compressible one does no harm in a move: the
    /// memory that moves has an uncompressed kind, and [`memory::resolve_mapping_pte_kind`] then uses that of `kind`.
    pub fn new(offset: u64, flags: u32, kind: u32) -> Option<Self> {
        let kind = if flags & 0x0008_0000 != 0 { kind } else { 0 };
        Some(Self {
            page: u32::try_from(offset >> 12).ok()?,
            flags,
            kind: u8::try_from(kind).ok()?,
        })
    }

    /// Of the part that begins `bytes` further on.
    fn skip(self, bytes: u64) -> Option<Self> {
        let page = u64::from(self.page).checked_add(bytes >> 12)?;
        Some(Self {
            page: u32::try_from(page).ok()?,
            ..self
        })
    }
}

/// The DMA-map records a new map is checked against ([`GpuClasses::dma_maps_meeting`]).
#[derive(Clone, Copy)]
enum DmaMapCandidates {
    All,
    /// Those of the map's own `(client, dma)`.
    OfHandle,
}

/// Returns `true` if `rec` belongs to the same hardware address space as `(gpu, space_pdb, space_id)`.
/// On GV100's shared default root (`space_pdb == 0`), all clients on the same GPU share one
/// physical page directory; for explicit/SplitVAS roots (`space_pdb != 0`), distinct nonzero
/// `space_id`s cannot refer to the same address space even if the root page was recycled.
fn dma_record_matches_space(rec: &DmaMapRecord, gpu: u32, space_pdb: u64, space_id: u64) -> bool {
    if rec.gpu != gpu || rec.space_pdb != space_pdb {
        return false;
    }
    if space_pdb != 0 && space_id != 0 && rec.space_id != 0 {
        rec.space_id == space_id
    } else {
        true
    }
}

/// The lowest slot of `entries` holding `(client, handle)` matching `pred`, found through an
/// active `index`. The index chains newest first; taking the lowest slot keeps the
/// inactive-index scan's answer when a key is held twice (a native FD import over a forwarded
/// Device mirror's handle).
fn lowest_indexed_slot_where<const N: usize, A: RmAlloc>(
    entries: &Slab<Entry, N, A>,
    index: &HandleIndex<A>,
    client: u32,
    handle: u32,
    mut pred: impl FnMut(&Entry) -> bool,
) -> Option<usize> {
    index.lowest(client, handle, |slot| {
        entries
            .get(slot)
            .is_some_and(|e| e.client == client && e.handle == handle && pred(&e))
    })
}

fn lowest_indexed_slot<const N: usize, A: RmAlloc>(
    entries: &Slab<Entry, N, A>,
    index: &HandleIndex<A>,
    client: u32,
    handle: u32,
) -> Option<usize> {
    lowest_indexed_slot_where(entries, index, client, handle, |_| true)
}

/// Pushes occupied extents of `dma_maps` matching `(gpu, space_pdb, space_id)` (when `match_space`
/// is true) and/or `(client, dma)` (when `client_dma` is `Some`) using O(1) hash indices instead
/// of scanning all cross-process DMA mappings.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn push_matching_dma_maps_in<A: RmAlloc>(
    dma_maps: &Slab<DmaMapRecord, 0, A>,
    dma_maps_live: usize,
    dma_maps_by_sid: &HandleIndex<A>,
    dma_maps_sid_live: usize,
    dma_maps_by_pdb: &HandleIndex<A>,
    dma_maps_pdb_live: usize,
    dma_maps_by_dma: &HandleIndex<A>,
    dma_maps_dma_live: usize,
    dma_maps_nosid_pdb_live: usize,
    match_space: bool,
    gpu: u32,
    space_pdb: u64,
    space_id: u64,
    client_dma: Option<(u32, u32)>,
    push: &mut dyn FnMut(memory::Extent) -> bool,
) -> bool {
    if dma_maps_live == 0 {
        return true;
    }
    let indices_ready = (dma_maps_sid_live == 0 || dma_maps_by_sid.is_active())
        && (dma_maps_pdb_live == 0 || dma_maps_by_pdb.is_active())
        && (dma_maps_dma_live == 0 || dma_maps_by_dma.is_active());
    if !indices_ready {
        for rec in dma_maps.iter().flatten() {
            if rec.size == 0 {
                continue;
            }
            let hit = (match_space && dma_record_matches_space(rec, gpu, space_pdb, space_id))
                || client_dma.is_some_and(|(c, d)| rec.client == c && rec.dma == d);
            if hit
                && !push(memory::Extent {
                    base: rec.va,
                    last: rec.va.saturating_add(rec.size - 1),
                })
            {
                return false;
            }
        }
        return true;
    }
    if match_space {
        if space_pdb != 0 && space_id != 0 {
            if dma_maps_sid_live > 0 {
                let (sk0, sk1) = memory::space_sid_key(gpu, space_id);
                if dma_maps_by_sid
                    .find(sk0, sk1, |idx| {
                        if let Some(rec) = dma_maps[idx] {
                            if rec.size != 0
                                && dma_record_matches_space(&rec, gpu, space_pdb, space_id)
                            {
                                return !push(memory::Extent {
                                    base: rec.va,
                                    last: rec.va.saturating_add(rec.size - 1),
                                });
                            }
                        }
                        false
                    })
                    .is_some()
                {
                    return false;
                }
            }
            if dma_maps_nosid_pdb_live > 0 && dma_maps_pdb_live > 0 {
                let (pk0, pk1) = memory::space_pdb_key(gpu, space_pdb);
                if dma_maps_by_pdb
                    .find(pk0, pk1, |idx| {
                        if let Some(rec) = dma_maps[idx] {
                            if rec.size != 0
                                && rec.space_id == 0
                                && dma_record_matches_space(&rec, gpu, space_pdb, space_id)
                            {
                                return !push(memory::Extent {
                                    base: rec.va,
                                    last: rec.va.saturating_add(rec.size - 1),
                                });
                            }
                        }
                        false
                    })
                    .is_some()
                {
                    return false;
                }
            }
        } else if dma_maps_pdb_live > 0 {
            let (pk0, pk1) = memory::space_pdb_key(gpu, space_pdb);
            if dma_maps_by_pdb
                .find(pk0, pk1, |idx| {
                    if let Some(rec) = dma_maps[idx] {
                        if rec.size != 0 && dma_record_matches_space(&rec, gpu, space_pdb, space_id)
                        {
                            return !push(memory::Extent {
                                base: rec.va,
                                last: rec.va.saturating_add(rec.size - 1),
                            });
                        }
                    }
                    false
                })
                .is_some()
            {
                return false;
            }
        }
    }
    if let Some((client, dma)) = client_dma {
        if dma_maps_dma_live > 0 {
            if dma_maps_by_dma
                .find(client, dma, |idx| {
                    if let Some(rec) = dma_maps[idx] {
                        if rec.size != 0
                            && rec.client == client
                            && rec.dma == dma
                            && !(match_space
                                && dma_record_matches_space(&rec, gpu, space_pdb, space_id))
                        {
                            return !push(memory::Extent {
                                base: rec.va,
                                last: rec.va.saturating_add(rec.size - 1),
                            });
                        }
                    }
                    false
                })
                .is_some()
            {
                return false;
            }
        }
    }
    true
}

/// Resolves `(gpu, is_explicit_new, space_pdb, space_id)` for a virtual object or DMA mapping
/// `(obj_client, obj_handle, obj_gpu, owner)` using O(1) hash indices over `spaces` and `entries`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn resolve_hw_root_in<const N: usize, A: RmAlloc>(
    spaces: &Slab<SpaceEntry, 0, A>,
    space_index: &HandleIndex<A>,
    spaces_live: usize,
    entries: &Slab<Entry, N, A>,
    entry_index: &HandleIndex<A>,
    device_by_client_index: &HandleIndex<A>,
    devices_live: usize,
    obj_client: u32,
    obj_handle: u32,
    obj_gpu: u32,
    owner: u32,
    fallback_client_device: Option<(u32, Entry)>,
) -> Option<(u32, bool, u64, u64)> {
    if obj_client == 0 {
        return None;
    }
    // Called once per live VA range by the VA allocators: look up through the hash index, as
    // `entry_slot` does, and scan only while it is inactive.
    let entry = |h: u32| -> Option<Entry> {
        if h == 0 {
            return None;
        }
        if entry_index.is_active() {
            return entries.get(lowest_indexed_slot(entries, entry_index, obj_client, h)?);
        }
        entries
            .iter()
            .flatten()
            .find(|e| e.client == obj_client && e.handle == h)
            .copied()
    };
    let find_ancestor_device = |h: u32| -> Option<Entry> {
        if h == 0 {
            return None;
        }
        let mut cur_h = h;
        for _ in 0..8 {
            let e = entry(cur_h)?;
            if e.kind == Kind::Device {
                return Some(e);
            }
            cur_h = e.parent;
        }
        None
    };
    if owner != 0 {
        if spaces_live == 0 {
            return None;
        }
        let space_entry = if space_index.is_active() {
            let slot = space_index.find(obj_client, owner, |slot| {
                spaces[slot].is_some_and(|e| e.client == obj_client && e.handle == owner)
            })?;
            spaces[slot]?
        } else {
            *spaces
                .iter()
                .flatten()
                .find(|e| e.client == obj_client && e.handle == owner)?
        };
        let dev = find_ancestor_device(owner).or_else(|| find_ancestor_device(obj_handle));
        let gpu = if obj_gpu != 0 {
            obj_gpu
        } else {
            entry(owner)
                .filter(|e| e.gpu_id != 0)
                .map(|e| e.gpu_id)
                .or_else(|| dev.map(|d| d.gpu_id))
                .unwrap_or(0)
        };
        let is_explicit_new = matches!(space_entry.space, Constructed::New(_));
        let pdb = if let Some(dir) = space_entry.directory {
            dir.address
        } else if !is_explicit_new {
            dev.and_then(|d| d.default_pdb).map_or(0, |d| d.address)
        } else {
            0
        };
        return Some((gpu, is_explicit_new, pdb, space_entry.space_id));
    }
    let dev = find_ancestor_device(obj_handle).or_else(|| {
        if let Some((fc, fdev)) = fallback_client_device {
            if obj_client == fc && (obj_gpu == 0 || fdev.gpu_id == obj_gpu) {
                return Some(fdev);
            }
        }
        if devices_live == 0 {
            return None;
        }
        if device_by_client_index.is_active() {
            let mut lowest: Option<usize> = None;
            device_by_client_index.find(obj_client, 0, |slot| {
                if entries.get(slot).is_some_and(|e| {
                    e.client == obj_client
                        && e.kind == Kind::Device
                        && (obj_gpu == 0 || e.gpu_id == obj_gpu)
                        && e.default_space_id != 0
                }) {
                    lowest = Some(lowest.map_or(slot, |l| l.min(slot)));
                }
                false
            });
            entries.get(lowest?)
        } else {
            entries
                .iter()
                .flatten()
                .find(|e| {
                    e.client == obj_client
                        && e.kind == Kind::Device
                        && (obj_gpu == 0 || e.gpu_id == obj_gpu)
                        && e.default_space_id != 0
                })
                .copied()
        }
    });
    let gpu = if obj_gpu != 0 {
        obj_gpu
    } else {
        dev.map_or(0, |d| d.gpu_id)
    };
    let pdb = dev.and_then(|d| d.default_pdb).map_or(0, |d| d.address);
    let sid = dev.map_or(0, |d| d.default_space_id);
    Some((gpu, false, pdb, sid))
}

/// Returns `true` when two resolved address-space descriptors share the same hardware page-table
/// root on the same GPU:
/// - Matching nonzero `space_id`s always share a root.
/// - Unbound explicit `Constructed::New` SplitVASes (`pdb == 0`) are independent address spaces
///   and never collide with the shared native default root (`pdb == 0`) or with each other.
/// - Otherwise delegates to [`memory::hw_space_matches`], so all Devices using the shared native
///   default root (`pdb == 0`) share one root while independent SplitVAS roots (`pdb != 0`)
///   remain isolated.
#[allow(clippy::too_many_arguments)]
fn hw_root_matches(
    a_gpu: u32,
    a_explicit_new: bool,
    a_pdb: u64,
    a_sid: u64,
    b_gpu: u32,
    b_explicit_new: bool,
    b_pdb: u64,
    b_sid: u64,
) -> bool {
    memory::virt_root_matches(
        a_gpu,
        a_explicit_new,
        a_pdb,
        a_sid,
        b_gpu,
        b_explicit_new,
        b_pdb,
        b_sid,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserSharedDataPoll {
    pub client: u32,
    pub handle: u32,
    pub gpu_id: u32,
    pub polled_data_mask: u64,
}

/// Per-client, total, and kernel-reserved waiter capacity limits for `NV_SEMAPHORE_SURFACE`.
pub const SEMSURF_WAITERS_PER_CLIENT: usize = 128;
pub const MAX_SEMSURF_WAITERS: usize = 512;
pub const SEMSURF_KERNEL_WAITER_RESERVE: usize = 128;

/// `NV_SEMAPHORE_SURFACE` (`0x00da`) slot layout matching
/// `subdeviceCtrlCmdGbGetSemaphoreSurfaceLayout_IMPL` (`0x2080_1352`):
/// stride `0x20`, monitored fence threshold at `+0x10`, maxSubmitted at `+0x18`.
pub const SEMSURF_STRIDE: u64 = 0x20;
pub const SEMSURF_MONITORED_FENCE_OFF: u64 = 0x10;
pub const SEMSURF_MAX_SUBMITTED_OFF: u64 = 0x18;

/// Maximum monitored-fence slots processed per poll pass by the allocation-free unbuffered
/// threshold rescan fallback so large surfaces make bounded progress without holding RM locks.
pub const MAX_BUFFERED_RESCAN_SLOTS: usize = 128;
const UNBUFFERED_THRESHOLD_COST: usize = 2;
pub const MAX_UNBUFFERED_RESCAN_SLOTS: usize =
    MAX_BUFFERED_RESCAN_SLOTS / UNBUFFERED_THRESHOLD_COST;
pub const MAX_UNBUFFERED_RESCAN_SLOTS_ON_FAILURE: u64 = 8;
pub const MAX_SPLIT_ROLLBACK_SCAN_SLOTS: usize = 16;

/// Returns `true` when a semaphore surface stores a single 64-bit counter at slot `+0x00`
/// rather than a split 32-bit counter at `+0x00` + 64-bit `maxSubmitted` at `+0x18`,
/// matching 580.178.04 `_semsurfGetValue` (`0x269700`) / `_semsurfSetValue` (`0x2697e0`).
#[inline]
pub const fn semsurf_uses_64bit_slot(
    is_64bit: bool,
    same_as_sem: bool,
    has_separate_max: bool,
) -> bool {
    is_64bit || (!same_as_sem && !has_separate_max)
}

/// Reconstructs the 64-bit counter value from split 32-bit `lo` and 64-bit `max_val`
/// (stock divergence SD-4961: uses `saturating_sub` instead of stock `_semsurfGetValue` wrapping).
#[inline]
pub fn reconstruct_split_64(max_val: u64, lo: u32) -> u64 {
    let mut adj = max_val;
    if (adj & 0xffff_ffff) < u64::from(lo) {
        adj = adj.saturating_sub(0x1_0000_0000);
    }
    (adj & 0xffff_ffff_0000_0000) | u64::from(lo)
}

/// Transient statuses (`BUSY_RETRY`, `NO_MEMORY`) that may succeed on retry.
#[inline]
pub fn is_transient_semsurf_status(st: NvStatus) -> bool {
    st == status::BUSY_RETRY || st == status::NO_MEMORY
}

/// Returns `true` when a monitored-fence threshold write must remain queued for retry.
#[inline]
pub fn semsurf_threshold_needs_retry(st: NvStatus, min_wait: u64) -> bool {
    is_transient_semsurf_status(st) || (st != status::OK && min_wait != u64::MAX)
}

/// Writes a 64-bit monitored-fence threshold to `pages + offset`, retrying transient
/// `BUSY_RETRY` up to 4 times when the OS backing does not perform its own busy retry.
pub fn write_semsurf_threshold(
    os: &mut dyn OsMemory,
    gpu: u32,
    pages: memory::OsToken,
    offset: u64,
    value: u64,
) -> NvStatus {
    let mut bytes = [0u8; 8];
    crate::le::idx::put_u64(&mut bytes, 0, value);
    let attempts = if os.kernel_write_retries_busy() { 1 } else { 4 };
    let mut st = status::BUSY_RETRY;
    for _ in 0..attempts {
        st = os.kernel_write(gpu, pages, offset, &bytes);
        if st != status::BUSY_RETRY {
            break;
        }
    }
    st
}

pub type SemSurfWaiterMask = [u64; MAX_SEMSURF_WAITERS.div_ceil(64)];

#[inline]
pub fn waiter_mask_contains(mask: &SemSurfWaiterMask, slot: usize) -> bool {
    mask.get(slot / 64)
        .is_some_and(|&word| word & (1u64 << (slot % 64)) != 0)
}

#[inline]
pub fn waiter_mask_insert(mask: &mut SemSurfWaiterMask, slot: usize) {
    if let Some(word) = mask.get_mut(slot / 64) {
        *word |= 1u64 << (slot % 64);
    }
}

#[inline]
pub fn waiter_mask_remove(mask: &mut SemSurfWaiterMask, slot: usize) {
    if let Some(word) = mask.get_mut(slot / 64) {
        *word &= !(1u64 << (slot % 64));
    }
}

/// Pops the next ready waiter slot from `ready_mask` ordered by `(wait_val, order, slot_idx)`.
#[inline(never)]
pub fn pop_next_ready_semsurf_waiter(
    waiters: &[Option<SemSurfWaiter>],
    ready_mask: &mut SemSurfWaiterMask,
) -> Option<usize> {
    let mut best: Option<(u64, u64, usize)> = None;
    for (word_idx, word) in ready_mask.iter_mut().enumerate() {
        let mut bits = *word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let slot_idx = word_idx * 64 + bit;
            if let Some(w) = waiters.get(slot_idx).and_then(|s| *s) {
                let key = (w.wait_val, w.order, slot_idx);
                if best.is_none_or(|cur| key < cur) {
                    best = Some(key);
                }
            } else {
                *word &= !(1u64 << bit);
            }
        }
    }
    let (_, _, slot_idx) = best?;
    waiter_mask_remove(ready_mask, slot_idx);
    Some(slot_idx)
}

/// Confirmed permanent semaphore-surface errors that retire a waiter; transient errors return `false`.
#[inline]
pub fn is_permanent_semsurf_waiter_error(st: NvStatus) -> bool {
    matches!(
        st,
        status::INVALID_STATE
            | status::NOT_SUPPORTED
            | status::INSUFFICIENT_RESOURCES
            | status::OBJECT_NOT_FOUND
            | status::INVALID_OBJECT_HANDLE
            | status::INVALID_ARGUMENT
            | status::OUT_OF_RANGE
            | status::INVALID_INDEX
    )
}

#[inline]
pub fn os_read_u32_mut(os: &mut dyn OsMemory, g: u32, p: u64, o: u64) -> Result<u32, NvStatus> {
    os.kernel_read_u32_status(g, p, o)
}
fn os_write_le(os: &mut dyn OsMemory, g: u32, p: u64, o: u64, v: u64, wide: bool) -> NvStatus {
    let mut b = [0u8; 8];
    crate::le::idx::put_u64(&mut b, 0, v);
    os.kernel_write(g, p, o, &b[..if wide { 8 } else { 4 }])
}
/// Addressing coordinates for a split 32-bit semaphore slot (`payload` + `maxSubmitted`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SplitSlot {
    pub sem_gpu: u32,
    pub sem_pages: memory::OsToken,
    pub max_gpu: u32,
    pub max_pages: memory::OsToken,
    pub slot_off: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitReadResult {
    Consistent(u64, u32),
    InFlightPrior(u64),
    Retry,
    Poisoned,
    Error(NvStatus),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitMaxRollback {
    pub orig_max: u64,
    pub provisional_max: u64,
    pub bounced: bool,
}
impl SplitMaxRollback {
    pub const fn atomic(orig: u64, prov: u64) -> Self {
        Self {
            orig_max: orig,
            provisional_max: prov,
            bounced: false,
        }
    }
    /// Restores `maxSubmitted` to `orig_max` on rollback. Callers must serialize bounced
    /// (`read`-then-`write`) rollbacks under the RM node lock; atomic CAS tolerates concurrent writers.
    pub fn restore(self, os: &mut dyn OsMemory, g: u32, p: u64, o: u64) -> Result<(), NvStatus> {
        let obs = match (!self.bounced)
            .then(|| os.kernel_cmpxchg_u64(g, p, o, self.provisional_max, self.orig_max))
        {
            Some(res) if res != Err(status::NOT_SUPPORTED) => res?,
            _ => {
                let cur = os.kernel_read_u64_status(g, p, o)?;
                if cur == self.provisional_max {
                    match os_write_le(os, g, p, o, self.orig_max, true) {
                        status::OK => {}
                        st => return Err(st),
                    }
                }
                cur
            }
        };
        (obs >= self.provisional_max || obs <= self.orig_max)
            .then_some(())
            .ok_or(status::INVALID_STATE)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitSlotFailureKind {
    Reserved,
    PendingRollback(SplitMaxRollback),
    Poisoned,
}

/// Seqlock guard coordinating writers (serialized via `writing`) with concurrent lockless `&self`
/// readers. Words: `[0]=seq, [1..5]=[sem, max, off, prior]`.
#[derive(Default)]
pub struct InFlightSplitGuard {
    words: [core::sync::atomic::AtomicU64; 5],
    writing: core::sync::atomic::AtomicBool,
}
impl InFlightSplitGuard {
    pub const fn new() -> Self {
        Self {
            words: [const { core::sync::atomic::AtomicU64::new(0) }; 5],
            writing: core::sync::atomic::AtomicBool::new(false),
        }
    }
    #[inline]
    pub fn seq_load(&self) -> u64 {
        self.words[0].load(core::sync::atomic::Ordering::Acquire)
    }
    /// Advances the seqlock sequence by 2 (preserving parity) after clearing or poisoning a
    /// `PendingRollback` entry so concurrent lockless readers re-check failure state.
    #[inline]
    pub fn advance_seq(&self) {
        self.words[0].fetch_add(2, core::sync::atomic::Ordering::SeqCst);
    }
    pub fn try_lock_writer(&self) -> Option<SplitWriterGuard<'_>> {
        use core::sync::atomic::Ordering::Acquire;
        (!self.writing.swap(true, Acquire)).then(|| SplitWriterGuard(self))
    }
    pub fn lock_writer(&self) -> SplitWriterGuard<'_> {
        while self
            .writing
            .swap(true, core::sync::atomic::Ordering::Acquire)
        {
            core::hint::spin_loop();
        }
        SplitWriterGuard(self)
    }
    fn matching_at_seq(&self, seq1: u64, s: SplitSlot) -> Option<u64> {
        use core::sync::atomic::{fence, Ordering::*};
        let v = [1, 2, 3, 4].map(|i| self.words[i].load(Relaxed));
        fence(SeqCst);
        let same = v[0] == s.sem_pages && v[1] == s.max_pages && v[2] == s.slot_off;
        (self.seq_load() == seq1 && same).then_some(v[3])
    }
}
pub struct SplitWriterGuard<'a>(&'a InFlightSplitGuard);
impl SplitWriterGuard<'_> {
    pub fn publish(&mut self, s: SplitSlot, prior: u64) -> SplitPublishGuard<'_> {
        use core::sync::atomic::Ordering::{Relaxed, SeqCst};
        let vals = [s.sem_pages, s.max_pages, s.slot_off, prior];
        for (a, x) in self.0.words[1..].iter().zip(vals) {
            a.store(x, Relaxed);
        }
        self.0.words[0].fetch_add(1, SeqCst);
        SplitPublishGuard(self.0)
    }
}
impl Drop for SplitWriterGuard<'_> {
    fn drop(&mut self) {
        self.0
            .writing
            .store(false, core::sync::atomic::Ordering::Release);
    }
}
pub struct SplitPublishGuard<'a>(&'a InFlightSplitGuard);
impl Drop for SplitPublishGuard<'_> {
    fn drop(&mut self) {
        self.0.words[0].fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }
}

#[inline(never)]
fn read_split_consistent_with(
    g: &InFlightSplitGuard,
    f: impl Fn(memory::OsToken, u64) -> Option<SplitSlotFailureKind>,
    s: SplitSlot,
    mut read_bracket: impl FnMut(u64) -> Result<(u64, u32, u64), SplitReadResult>,
) -> SplitReadResult {
    use SplitReadResult as SR;
    use SplitSlotFailureKind as FK;
    let mo = s.slot_off + SEMSURF_MAX_SUBMITTED_OFF;
    let check_fail = || match f(s.max_pages, s.slot_off) {
        Some(FK::Poisoned) => Some(SR::Poisoned),
        Some(FK::PendingRollback(_)) => Some(SR::Retry),
        Some(FK::Reserved) | None => None,
    };
    for _ in 0..64 {
        let seq1 = g.seq_load();
        if let Some(res) = check_fail() {
            return res;
        }
        if (seq1 & 1) != 0 {
            if let Some(prior) = g.matching_at_seq(seq1, s) {
                return SR::InFlightPrior(prior);
            }
            continue;
        }
        let (m1, lo, m2) = match read_bracket(mo) {
            Ok(v) => v,
            Err(res) => return res,
        };
        if m1 != m2 {
            continue;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if g.seq_load() == seq1 {
            return check_fail().unwrap_or(SR::Consistent(m1, lo));
        }
    }
    SR::Retry
}

/// Reads an epoch-consistent `(maxSubmitted, payload_lo)` pair for a split 32-bit slot.
#[inline(never)]
pub fn read_split_consistent(
    g: &InFlightSplitGuard,
    f: impl Fn(memory::OsToken, u64) -> Option<SplitSlotFailureKind>,
    os: &mut dyn OsMemory,
    s: SplitSlot,
) -> SplitReadResult {
    let e = SplitReadResult::Error;
    let r = |os: &mut dyn OsMemory, mo| {
        os.kernel_read_u64_status(s.max_gpu, s.max_pages, mo)
            .map_err(e)
    };
    read_split_consistent_with(g, f, s, |mo| {
        let m1 = r(os, mo)?;
        let lo = os_read_u32_mut(os, s.sem_gpu, s.sem_pages, s.slot_off).map_err(e)?;
        Ok((m1, lo, r(os, mo)?))
    })
}
/// Immutable-OS variant of [`read_split_consistent`].
#[inline(never)]
pub fn read_split_consistent_ref(
    g: &InFlightSplitGuard,
    f: impl Fn(memory::OsToken, u64) -> Option<SplitSlotFailureKind>,
    os: &dyn OsMemory,
    s: SplitSlot,
) -> SplitReadResult {
    let p = SplitReadResult::Poisoned;
    read_split_consistent_with(g, f, s, |mo| {
        Ok((
            os.kernel_read_u64(s.max_pages, mo).ok_or(p)?,
            os.kernel_read_u64(s.sem_pages, s.slot_off).ok_or(p)? as u32,
            os.kernel_read_u64(s.max_pages, mo).ok_or(p)?,
        ))
    })
}
fn semsurf_set_err(st: NvStatus) -> NvStatus {
    if st == status::OK || st == status::NOT_SUPPORTED || is_transient_semsurf_status(st) {
        st
    } else {
        status::INVALID_STATE
    }
}
fn check_bounced(
    c: &mut Option<bool>,
    os: &mut dyn OsMemory,
    a: (u32, u64, u64, u64),
) -> Result<bool, NvStatus> {
    if let Some(b) = *c {
        return Ok(b);
    }
    let b = match os.check_atomic_backing(a.0, a.1, a.2, a.3) {
        Ok(()) => false,
        Err(st) if st == status::NOT_SUPPORTED => true,
        Err(st) => return Err(semsurf_set_err(st)),
    };
    *c = Some(b);
    Ok(b)
}

/// Writes the 64-bit semaphore payload through host atomic CAS on coherent backings, falling back
/// to `kernel_write` when `check_atomic_backing` or `kernel_cmpxchg_u64` returns `NOT_SUPPORTED`.
#[inline(never)]
pub fn atomic_set_u64(os: &mut dyn OsMemory, g: u32, p: u64, o: u64, desired: u64) -> NvStatus {
    let wr = |os: &mut dyn OsMemory| semsurf_set_err(os_write_le(os, g, p, o, desired, true));
    match check_bounced(&mut None, os, (g, p, o, 8)) {
        Ok(true) => return wr(os),
        Ok(false) => {}
        Err(st) => return st,
    }
    let mut cur = match os.kernel_read_u64_status(g, p, o) {
        Ok(v) => v,
        Err(st) => return semsurf_set_err(st),
    };
    for _ in 0..64 {
        match os.kernel_cmpxchg_u64(g, p, o, cur, desired) {
            Ok(prev) if prev == cur => return status::OK,
            Ok(prev) => cur = prev,
            Err(st) if st == status::NOT_SUPPORTED => return wr(os),
            Err(st) => return semsurf_set_err(st),
        }
    }
    status::BUSY_RETRY
}

/// Raises `maxSubmitted` as needed before atomically writing the low 32-bit payload, keeping
/// `payload_bounced` and `max_bounced` independent and rolling back provisional raises on failure.
#[inline(never)]
pub fn atomic_set_split_32(
    os: &mut dyn OsMemory,
    in_flight: &InFlightSplitGuard,
    lookup: impl Fn(memory::OsToken, u64) -> Option<SplitSlotFailureKind>,
    mut on_rollback_failure: impl FnMut(SplitSlotFailureKind),
    s: SplitSlot,
    desired: u64,
) -> Result<u64, NvStatus> {
    use SplitReadResult as SR;
    use SplitSlotFailureKind as FK;
    let (sg, sp, mg, mp, o) = (s.sem_gpu, s.sem_pages, s.max_gpu, s.max_pages, s.slot_off);
    let (mo, desired_lo) = (o + SEMSURF_MAX_SUBMITTED_OFF, desired as u32);
    let (mut payload_bounced, mut max_bounced) = (None, None);
    let mut writer = in_flight.lock_writer();
    'outer: for _ in 0..64 {
        let (cur_max, mut exp_lo) = match read_split_consistent(in_flight, &lookup, os, s) {
            SR::Consistent(m, lo) => (m, lo),
            SR::Retry | SR::InFlightPrior(_) => return Err(status::BUSY_RETRY),
            SR::Poisoned => return Err(status::INVALID_STATE),
            SR::Error(st) => return Err(semsurf_set_err(st)),
        };
        let sem_b = check_bounced(&mut payload_bounced, os, (sg, sp, o, 4))?;
        let max_b = check_bounced(&mut max_bounced, os, (mg, mp, mo, 8))?;
        let needs_bump = desired > cur_max;
        let mut live_max = cur_max.max(desired);
        let _pub = writer.publish(s, reconstruct_split_64(cur_max, exp_lo));
        if needs_bump {
            let st = if max_b {
                os_write_le(os, mg, mp, mo, desired, true)
            } else {
                match os.kernel_cmpxchg_u64(mg, mp, mo, cur_max, desired) {
                    Ok(obs) if obs == cur_max => status::OK,
                    Ok(_) => continue,
                    Err(st) if st == status::NOT_SUPPORTED => {
                        max_bounced = Some(true);
                        continue;
                    }
                    Err(st) => st,
                }
            };
            if st != status::OK {
                return Err(semsurf_set_err(st));
            }
        }
        let mut fail = status::BUSY_RETRY;
        let mut write_lo = sem_b;
        if !write_lo {
            for _ in 0..64 {
                match os.kernel_cmpxchg_u32(sg, sp, o, exp_lo, desired_lo) {
                    Ok(obs) if obs == exp_lo => {
                        return Ok(reconstruct_split_64(live_max, desired_lo))
                    }
                    Ok(_) if !needs_bump => continue 'outer,
                    Ok(obs) => match os.kernel_read_u64_status(mg, mp, mo) {
                        Ok(m) => (live_max, exp_lo) = (live_max.max(m), obs),
                        Err(st) => {
                            fail = semsurf_set_err(st);
                            break;
                        }
                    },
                    Err(st) => {
                        if st == status::NOT_SUPPORTED {
                            write_lo = true;
                        } else {
                            fail = semsurf_set_err(st);
                        }
                        break;
                    }
                }
            }
        }
        if write_lo {
            fail = semsurf_set_err(os_write_le(os, sg, sp, o, u64::from(desired_lo), false));
            if fail == status::OK {
                return Ok(reconstruct_split_64(live_max, desired_lo));
            }
        }
        if needs_bump {
            let rb = SplitMaxRollback {
                orig_max: cur_max,
                provisional_max: desired,
                bounced: max_b,
            };
            match rb.restore(os, mg, mp, mo) {
                Ok(()) => {}
                Err(st) if is_transient_semsurf_status(st) => {
                    on_rollback_failure(FK::PendingRollback(rb));
                    os.schedule_semsurf_work();
                }
                Err(_) => {
                    on_rollback_failure(FK::Poisoned);
                    if is_transient_semsurf_status(fail) {
                        return Err(status::INVALID_STATE);
                    }
                }
            }
        }
        return Err(fail);
    }
    Err(status::BUSY_RETRY)
}

pub const MAX_SPLIT_FAILURES_PER_BACKING: usize = 8;

/// Per-slot split-counter recovery/poison record keyed solely to the `maxSubmitted` backing
/// (`max_pages`) and `slot_off` (`max_off = slot_off + SEMSURF_MAX_SUBMITTED_OFF`), so releasing
/// only a payload backing cannot clear poison while `maxSubmitted` is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitSlotFailure {
    pub max_gpu: u32,
    pub max_pages: memory::OsToken,
    pub slot_off: u64,
    pub kind: SplitSlotFailureKind,
}

/// Per-slot split-counter reservations, deferred `PendingRollback` records, and permanent
/// `Poisoned` records, paired with the round-robin cursor for bounded rollback draining.
pub struct SplitSlotFailures<A: RmAlloc = DefaultAlloc> {
    slots: Slab<SplitSlotFailure, 0, A>,
    cursor: usize,
}
impl<A: RmAlloc> Default for SplitSlotFailures<A> {
    fn default() -> Self {
        Self::new()
    }
}
impl<A: RmAlloc> SplitSlotFailures<A> {
    pub const fn new() -> Self {
        Self {
            slots: Slab::new(),
            cursor: 0,
        }
    }
    #[inline]
    pub fn as_slice(&self) -> &[Option<SplitSlotFailure>] {
        self.slots.as_slice()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.iter().flatten().next().is_none()
    }
    #[inline]
    pub fn has_pending_rollback(&self) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|e| matches!(e.kind, SplitSlotFailureKind::PendingRollback(_)))
    }
    pub fn insert(&mut self, entry: SplitSlotFailure) -> Option<usize> {
        self.slots.insert(entry)
    }
}

/// RAII guard for a `Reserved` entry in [`SplitSlotFailures`]; clears the slot on drop unless
/// committed to `PendingRollback` or `Poisoned`. When paired with [`SplitPublishGuard`], drop
/// this reservation before dropping the publish guard so failure state is visible before the
/// seqlock advances odd -> even.
pub struct SplitFailureReservation<'a, A: RmAlloc = DefaultAlloc> {
    failures: &'a mut SplitSlotFailures<A>,
    slot: Option<usize>,
}
impl<'a, A: RmAlloc> SplitFailureReservation<'a, A> {
    pub fn new(failures: &'a mut SplitSlotFailures<A>, slot: usize) -> Option<Self> {
        let reserved = matches!(
            failures.slots.get(slot),
            Some(entry) if entry.kind == SplitSlotFailureKind::Reserved
        );
        reserved.then(|| Self {
            failures,
            slot: Some(slot),
        })
    }
    fn entry_coords(&self) -> Option<(u32, memory::OsToken, u64)> {
        let entry = self.failures.slots.get(self.slot?)?;
        (entry.kind == SplitSlotFailureKind::Reserved).then_some((
            entry.max_gpu,
            entry.max_pages,
            entry.slot_off,
        ))
    }
    pub fn commit_pending_rollback(&mut self, rollback: SplitMaxRollback) {
        self.commit_kind(SplitSlotFailureKind::PendingRollback(rollback));
    }
    pub fn commit_poison(&mut self) {
        self.commit_kind(SplitSlotFailureKind::Poisoned);
    }
    fn commit_kind(&mut self, kind: SplitSlotFailureKind) {
        debug_assert!(!matches!(kind, SplitSlotFailureKind::Reserved));
        if let Some(idx) = self.slot.take()
            && let Some(Some(entry)) = self.failures.slots.get_mut(idx)
        {
            entry.kind = kind;
        }
    }
}
impl<A: RmAlloc> Drop for SplitFailureReservation<'_, A> {
    fn drop(&mut self) {
        if let Some(idx) = self.slot.take() {
            if let Some(slot) = self.failures.slots.get_mut(idx) {
                *slot = None;
            }
        }
    }
}

fn find_split_failure_index(
    failures: &[Option<SplitSlotFailure>],
    max_pages: memory::OsToken,
    slot_off: u64,
) -> Option<(usize, SplitSlotFailureKind)> {
    failures.iter().enumerate().find_map(|(idx, slot)| {
        let entry = (*slot)?;
        (entry.max_pages == max_pages && entry.slot_off == slot_off).then_some((idx, entry.kind))
    })
}

/// Looks up the failure state for `(max_pages, slot_off)` in a split-failure slice.
pub fn find_split_failure(
    failures: &[Option<SplitSlotFailure>],
    max_pages: memory::OsToken,
    slot_off: u64,
) -> Option<SplitSlotFailureKind> {
    find_split_failure_index(failures, max_pages, slot_off).map(|(_, kind)| kind)
}

/// Completes a `PendingRollback` entry at `idx`: clears on success, keeps `PendingRollback` on
/// transient `BUSY_RETRY`/`NO_MEMORY`, or promotes to permanent `Poisoned` (`INVALID_STATE`).
/// Advances `in_flight`'s seqlock sequence by 2 on clear or poison.
#[inline(never)]
pub fn try_complete_pending_split_rollback<A: RmAlloc>(
    failures: &mut SplitSlotFailures<A>,
    idx: usize,
    in_flight: &InFlightSplitGuard,
    os: &mut dyn OsMemory,
) -> Result<(), NvStatus> {
    let Some(SplitSlotFailure {
        max_gpu,
        max_pages,
        slot_off,
        kind: SplitSlotFailureKind::PendingRollback(rollback),
    }) = failures.slots.get(idx)
    else {
        return Ok(());
    };
    let _writer = in_flight.lock_writer();
    let max_off = slot_off + SEMSURF_MAX_SUBMITTED_OFF;
    match rollback.restore(os, max_gpu, max_pages, max_off) {
        Ok(()) => {
            failures.slots[idx] = None;
            in_flight.advance_seq();
            Ok(())
        }
        Err(st) if is_transient_semsurf_status(st) => Err(st),
        Err(_) => {
            failures.slots[idx] = Some(SplitSlotFailure {
                max_gpu,
                max_pages,
                slot_off,
                kind: SplitSlotFailureKind::Poisoned,
            });
            in_flight.advance_seq();
            Err(status::INVALID_STATE)
        }
    }
}

/// Reserves a `Reserved` tracking slot for `(max_pages, slot_off)` before a provisional
/// `maxSubmitted` raise, actively reclaiming `PendingRollback` entries on the same backing if
/// `MAX_SPLIT_FAILURES_PER_BACKING` is reached.
#[inline(never)]
pub fn try_reserve_split_failure<A: RmAlloc>(
    failures: &mut SplitSlotFailures<A>,
    in_flight: &InFlightSplitGuard,
    os: &mut dyn OsMemory,
    max_gpu: u32,
    max_pages: memory::OsToken,
    slot_off: u64,
) -> Result<usize, NvStatus> {
    let (mut backing_count, mut has_pending) = (0usize, false);
    for entry in failures.slots.iter().flatten() {
        if entry.max_pages != max_pages {
            continue;
        }
        if entry.slot_off == slot_off {
            return match entry.kind {
                SplitSlotFailureKind::PendingRollback(_) => Err(status::BUSY_RETRY),
                SplitSlotFailureKind::Poisoned | SplitSlotFailureKind::Reserved => {
                    Err(status::INVALID_STATE)
                }
            };
        }
        backing_count += 1;
        has_pending |= matches!(entry.kind, SplitSlotFailureKind::PendingRollback(_));
    }
    if backing_count >= MAX_SPLIT_FAILURES_PER_BACKING {
        if !has_pending {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        let (mut reclaimed, mut still_pending, mut transient) = (0usize, false, status::BUSY_RETRY);
        for idx in 0..failures.slots.len() {
            let Some(e) = failures.slots[idx] else {
                continue;
            };
            if e.max_pages != max_pages
                || !matches!(e.kind, SplitSlotFailureKind::PendingRollback(_))
            {
                continue;
            }
            match try_complete_pending_split_rollback(failures, idx, in_flight, os) {
                Ok(()) => reclaimed += 1,
                Err(st) if is_transient_semsurf_status(st) => {
                    still_pending = true;
                    transient = st;
                }
                Err(_) => {}
            }
        }
        if backing_count - reclaimed >= MAX_SPLIT_FAILURES_PER_BACKING {
            return Err(if still_pending {
                transient
            } else {
                status::INSUFFICIENT_RESOURCES
            });
        }
    }
    failures
        .slots
        .insert(SplitSlotFailure {
            max_gpu,
            max_pages,
            slot_off,
            kind: SplitSlotFailureKind::Reserved,
        })
        .ok_or(status::NO_MEMORY)
}

/// Checks `(max_pages, slot_off)` for `Poisoned` or `PendingRollback`, retrying restoration via
/// [`try_complete_pending_split_rollback`].
#[inline(never)]
pub fn recover_pending_split_rollback<A: RmAlloc>(
    failures: &mut SplitSlotFailures<A>,
    in_flight: &InFlightSplitGuard,
    os: &mut dyn OsMemory,
    max_pages: memory::OsToken,
    slot_off: u64,
) -> Result<(), NvStatus> {
    match find_split_failure_index(failures.as_slice(), max_pages, slot_off) {
        None | Some((_, SplitSlotFailureKind::Reserved)) => Ok(()),
        Some((_, SplitSlotFailureKind::Poisoned)) => Err(status::INVALID_STATE),
        Some((idx, SplitSlotFailureKind::PendingRollback(_))) => {
            try_complete_pending_split_rollback(failures, idx, in_flight, os)
        }
    }
}

/// Rolls back a provisional `maxSubmitted` raise for `reservation`'s reserved slot after a failed
/// split payload write. Transient failures commit `PendingRollback` and schedule deferred work;
/// permanent failures commit `Poisoned` and return `INVALID_STATE`. Callers must hold
/// `InFlightSplitGuard::lock_writer()`.
#[inline(never)]
pub fn rollback_split_max<A: RmAlloc>(
    os: &mut dyn OsMemory,
    reservation: &mut SplitFailureReservation<'_, A>,
    rollback: SplitMaxRollback,
) -> Result<(), NvStatus> {
    let Some((max_gpu, max_pages, slot_off)) = reservation.entry_coords() else {
        return Err(status::INVALID_STATE);
    };
    let max_off = slot_off + SEMSURF_MAX_SUBMITTED_OFF;
    match rollback.restore(os, max_gpu, max_pages, max_off) {
        Ok(()) => Ok(()),
        Err(st) if is_transient_semsurf_status(st) => {
            reservation.commit_pending_rollback(rollback);
            os.schedule_semsurf_work();
            Err(st)
        }
        Err(_) => {
            reservation.commit_poison();
            Err(status::INVALID_STATE)
        }
    }
}

/// Drains up to [`MAX_SPLIT_ROLLBACK_SCAN_SLOTS`] entries per pass using a round-robin resume
/// cursor so a transiently blocked batch does not starve later slots.
#[inline(never)]
pub fn drain_pending_split_rollbacks<A: RmAlloc>(
    failures: &mut SplitSlotFailures<A>,
    in_flight: &InFlightSplitGuard,
    os: &mut dyn OsMemory,
) {
    let slots = failures.slots.len();
    if slots == 0 {
        return;
    }
    for _ in 0..slots.min(MAX_SPLIT_ROLLBACK_SCAN_SLOTS) {
        let idx = failures.cursor % slots;
        failures.cursor = (idx + 1) % slots;
        let _ = try_complete_pending_split_rollback(failures, idx, in_flight, os);
    }
}

/// Clears non-`Reserved` split-failure entries keyed to `max_pages` on backing release.
pub fn remove_split_failures_for_backing<A: RmAlloc>(
    failures: &mut SplitSlotFailures<A>,
    max_pages: memory::OsToken,
) {
    for slot in failures.slots.iter_mut() {
        if let Some(entry) = *slot {
            if entry.max_pages == max_pages && !matches!(entry.kind, SplitSlotFailureKind::Reserved)
            {
                *slot = None;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SemSurfEntry {
    pub id: u32,
    /// The same in all surfaces over one semaphore memory: the id of the first of them.
    memory_id: u32,
    pub refcount: u32,
    pub export_refs: u32,
    pub gpu: u32,
    pub sem_pin: u32,
    pub max_pin: u32,
    pub same_as_sem: bool,
    pub is_64bit: bool,
    pub monitored_fence: bool,
}

/// Registered waiter on an `NV_SEMAPHORE_SURFACE` (`0x00da`) slot
/// (`NV_SEMAPHORE_SURFACE_CTRL_CMD_REGISTER_WAITER` `0x00da_0003` /
/// `NV_SEMAPHORE_SURFACE_CTRL_CMD_UNREGISTER_WAITER` `0x00da_0005`, matching
/// 580.178.04 `semsurfCtrlCmd{Register,Unregister}Waiter_IMPL`).
#[derive(Clone, Copy, Debug)]
pub struct SemSurfWaiter {
    pub semsurf_id: u32,
    pub gpu: u32,
    pub client: u32,
    pub handle: u32,
    pub index: u64,
    pub wait_val: u64,
    pub new_val: u64,
    pub notify_handle: u64,
    pub callback_fn: u64,
    pub callback_arg: u64,
    pub os_record: u64,
    /// Set by [`GpuClasses::add_semsurf_waiter`]: higher in a waiter that was registered later.
    pub order: u64,
    pub threshold_pending: bool,
}

impl SemSurfWaiter {
    fn fired(&self, os_file: u64) -> FiredSemWaiter {
        FiredSemWaiter {
            gpu: self.gpu,
            client: self.client,
            handle: self.handle,
            callback_fn: self.callback_fn,
            callback_arg: self.callback_arg,
            os_file,
        }
    }
}

/// Notification emitted when a [`SemSurfWaiter`] is satisfied (`cur >= wait_val`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FiredSemWaiter {
    pub gpu: u32,
    pub client: u32,
    pub handle: u32,
    pub callback_fn: u64,
    pub callback_arg: u64,
    pub os_file: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingSemSurfThreshold {
    pub pages: memory::OsToken,
    pub slot_index: u64,
}

struct QueuedSemSurfThreshold {
    threshold: PendingSemSurfThreshold,
    next: usize,
}

/// Intrusive circular FIFO queue of monitored-fence threshold slots awaiting retry.
pub struct PendingSemSurfThresholds<A: RmAlloc = DefaultAlloc> {
    slots: Slab<QueuedSemSurfThreshold, 0, A>,
    tail: Option<usize>,
    len: usize,
}

impl<A: RmAlloc> Default for PendingSemSurfThresholds<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: RmAlloc> PendingSemSurfThresholds<A> {
    pub const fn new() -> Self {
        Self {
            slots: Slab::new(),
            tail: None,
            len: 0,
        }
    }
    pub const fn len(&self) -> usize {
        self.len
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn reserve_extra(&mut self, extra: usize) -> bool {
        self.slots.reserve_extra(extra)
    }
    fn front_index(&self) -> Option<usize> {
        self.tail
            .map(|tail| self.slots[tail].as_ref().unwrap().next)
    }
    pub fn front(&self) -> Option<PendingSemSurfThreshold> {
        self.front_index()
            .map(|idx| self.slots[idx].as_ref().unwrap().threshold)
    }
    pub fn contains(&self, threshold: PendingSemSurfThreshold) -> bool {
        core::iter::successors(self.front_index(), |&idx| {
            Some(self.slots[idx].as_ref().unwrap().next)
        })
        .take(self.len)
        .any(|idx| self.slots[idx].as_ref().unwrap().threshold == threshold)
    }
    pub fn push(&mut self, threshold: PendingSemSurfThreshold) -> bool {
        let Some(idx) = self.slots.alloc_slot() else {
            return false;
        };
        let next = self.front_index().unwrap_or(idx);
        self.slots[idx] = Some(QueuedSemSurfThreshold { threshold, next });
        if let Some(tail) = self.tail {
            self.slots[tail].as_mut().unwrap().next = idx;
        }
        self.tail = Some(idx);
        self.len += 1;
        true
    }

    pub fn finish_front(&mut self, retry: bool) {
        let Some(idx) = self.front_index() else {
            return;
        };
        if retry {
            self.tail = Some(idx);
            return;
        }
        let next = self.slots.clear_slot(idx).unwrap().next;
        if let Some(tail) = self.tail.filter(|&tail| tail != idx) {
            self.slots[tail].as_mut().unwrap().next = next;
        } else {
            self.tail = None;
        }
        self.len -= 1;
    }

    pub fn remove_backing(&mut self, pages: memory::OsToken) {
        for _ in 0..self.len {
            let Some(front) = self.front() else {
                break;
            };
            self.finish_front(front.pages != pages);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThresholdRescanResult {
    Complete,
    Paused(u64),
}

/// Hash buckets tracking active (`!pending_cleanup`) `dma_maps` references per `(client, handle)`
/// so `Bound::destruct` skips scanning `dma_maps` in O(1) for unrelated handles even when other
/// clients hold live DMA mappings.
const DMA_MAP_REF_BUCKETS: usize = 1024;

static SEMSURF_WAITER_ORDER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Allocates the next globally monotonic semaphore-surface waiter registration order.
/// Shared between RM's `GpuClasses::semsurf_waiters` and the kernel lock-decoupled fast
/// waiter table so duplicate-key `UNREGISTER_WAITER` removes the oldest waiter across both.
#[inline]
pub fn next_semsurf_waiter_order() -> u64 {
    SEMSURF_WAITER_ORDER.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// Whether the driver itself has the memory, or `others` ([`GpuClasses::memory_in_other_use`]).
fn held_elsewhere<A: RmAlloc>(
    others: &super::slab::DynVec<(u32, u32), A>,
    source: &memory::Object,
) -> bool {
    super::server::is_reserved_internal_client(source.client)
        || others
            .as_slice()
            .binary_search(&(source.client, source.handle))
            .is_ok()
}

impl DmaMapRecord {
    /// The mapping without its first `bytes`.
    fn skip(self, bytes: u64) -> Self {
        Self {
            va: self.va.saturating_add(bytes),
            size: self.size.saturating_sub(bytes),
            made: self.made.and_then(|made| made.skip(bytes)),
            ..self
        }
    }

    /// Whether it lies, in part, in `[va, end)`.
    fn overlaps(&self, va: u64, end: u64) -> bool {
        self.size != 0 && self.va < end && self.va.saturating_add(self.size) > va
    }

    /// Whether it is a bind of a memory mapper.
    fn is_bind(&self) -> bool {
        self.mem_mapper && !self.pending_cleanup
    }

    /// Whether the driver can write the page table entries of this live mapping again, for another backing.
    fn rewritable(&self) -> bool {
        self.made.is_some()
            && self.hw_mapped
            && !self.pending_cleanup
            && self.size != 0
            && self.space_id != 0
            && self.space_pdb != 0
            && self.gpu == self.phys_gpu
            && self.memory == self.resolved_mem
    }

    fn maps(&self, object: &memory::Object) -> bool {
        (self.client, self.resolved_mem) == (object.client, object.handle)
    }
}

/// `GpuClasses::dma_maps` with its index by `(client, resolved_mem)`.
type DmaMaps<'a, A> = (&'a Slab<DmaMapRecord, 0, A>, &'a HandleIndex<A>);

/// The number of mappings that the RM API made of `source`, and their space when all are [`DmaMapRecord::rewritable`] in
/// one. Asked for every object of the table under the driver's lock: no scan of all records.
fn maps_and_space<A: RmAlloc>(
    (dma_maps, by_memory): DmaMaps<'_, A>,
    source: &memory::Object,
) -> (usize, Option<u64>) {
    let (mut count, mut space) = (0, None);
    let mut add = |rec: &DmaMapRecord| {
        if rec.maps(source) {
            let here = rec.rewritable().then_some(rec.space_id);
            space = if count == 0 || space == here {
                here
            } else {
                None
            };
            count += 1;
        }
    };
    // Handle 0 is not in the index.
    if by_memory.is_active() && source.handle != 0 {
        by_memory.find(source.client, source.handle, |slot| {
            if let Some(rec) = &dma_maps[slot] {
                add(rec);
            }
            false
        });
    } else {
        dma_maps.iter().flatten().for_each(add);
    }
    (count, space)
}

/// The RM VA space with all mappings of `source`, or `None` to leave the memory. `locate` judges the program, and knows
/// the space of UVM's mappings, `pins`. Without `pins` the RM API made the mappings, and `dma_maps` tells the space.
fn space_of_mappings<A: RmAlloc>(
    dma_maps: DmaMaps<'_, A>,
    locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    source: &memory::Object,
    pins: &[u32],
) -> Result<u64, Stay> {
    if !pins.is_empty() {
        return locate(source, pins);
    }
    let space = maps_and_space(dma_maps, source).1.ok_or(Stay::Mapping)?;
    locate(source, pins).map(|_| space)
}

/// Whether [`GpuClasses::begin_move`] or [`GpuClasses::begin_return`] leaves the mapped `source` where it is.
/// `engine`: for memory that is in video memory now, says whether the hardware uses it.
fn stays<const N: usize, A: RmAlloc>(
    (engine, others): (
        Option<&dyn EvictionEngine>,
        &super::slab::DynVec<(u32, u32), A>,
    ),
    stopped: &Slab<(u32, u64, u32), 0, A>,
    (entries, spaces): (&Slab<Entry, N, A>, &Slab<SpaceEntry, 0, A>),
    dma_maps: DmaMaps<'_, A>,
    locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    source: &memory::Object,
    (pins, rm_maps): memory::MapUsers<'_>,
) -> Option<Stay> {
    if engine.is_some_and(|engine| engine.hardware_pinned(source)) {
        return Some(Stay::Driver);
    }
    // Not while a start is owed: it would come even if this move ended with uncertain entries.
    let start_owed = |space| {
        stopped
            .iter()
            .flatten()
            .any(|&(g, s, _)| (g, s) == (source.gpu, space))
    };
    // A move stops every channel in the space, and `locate` has judged only the program that owns the memory. Vulkan and
    // OpenGL hold their space in several clients: without UVM's `pins` it judges the program of each.
    let judged =
        |client| pins.is_empty() && locate(&memory::Object { client, ..*source }, pins).is_ok();
    let shared = |space| {
        let handles = spaces.iter().flatten().map(|e| (e.client, e.space_id));
        // A device made with `hClientShare` has no handle to the default space that it shares.
        let devices = entries.iter().flatten();
        let mut holders = handles.chain(devices.map(|e| (e.client, e.default_space_id)));
        holders.any(|(client, id)| id == space && client != source.client && !judged(client))
    };
    if held_elsewhere(others, source) {
        return Some(Stay::Driver);
    }
    // A mapping without a record, such as one of no bytes, has no export pin: the pin of a dma-buf would pass for it.
    if maps_and_space(dma_maps, source).0 != rm_maps as usize {
        return Some(Stay::Mapping);
    }
    match space_of_mappings(dma_maps, locate, source, pins) {
        Ok(space) => (start_owed(space) || shared(space)).then_some(Stay::SpaceShared),
        Err(why) => Some(why),
    }
}

/// In [`GpuClasses::stopped_spaces`] for the seconds: [`GpuClasses::keep_space_stopped`].
const NEVER_START: u32 = u32::MAX;

/// A video memory request that found no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortfall {
    pub gpu: u32,
    pub client: u32,
    pub parent: u32,
    pub bytes: u64,
}

impl Shortfall {
    /// The process of the request, 0 for the kernel. `None`: its client or the parent of the memory has been freed, so it
    /// can no longer succeed.
    pub fn requester<const C: usize, const R: usize, A: RmAlloc>(
        &self,
        server: &super::server::Server<C, R, A>,
    ) -> Option<u32> {
        server.object(self.client, self.parent)?;
        server.client_pid(self.client)
    }

    /// How many bytes have to move: what the request asks for beyond `free`, at least one object's, since free memory
    /// can lie in the wrong pieces. `None`: more than `movable`, so nothing should move. An unknown `movable` stops nothing.
    pub fn bytes_to_move(&self, free: u64, movable: Option<u64>) -> Option<u64> {
        let missing = self.bytes.saturating_sub(free).max(1);
        movable
            .is_none_or(|movable| movable >= missing)
            .then_some(missing)
    }

    /// Whether another object should move after `moves` of them, with `missing` from [`Self::bytes_to_move`]. `fits`:
    /// one free range could take the whole request. `at_first`: whether that was so before any object moved, `None`
    /// when asked for the first time; the request failed with it then, so it proves nothing.
    pub fn move_next(missing: u64, fits: bool, moves: u32, at_first: &mut Option<bool>) -> bool {
        let fitted = *at_first.get_or_insert(fits);
        (moves == 0 || missing > 1) && (!fits || fitted)
    }
}

/// How a request for video memory waits for a scrub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrubWait {
    /// Before it returns.
    #[default]
    Inside,
    /// Not at all: it fails and leaves `Owed`. The caller waits, then sends the request again.
    Outside,
    /// The scrub that such a request needs.
    Owed { gpu: u32, seq: u32 },
}

/// How a control sent to GSP-RM waits for its reply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlWait {
    /// Before it returns.
    #[default]
    Inside,
    /// It may leave `Owed` instead. The caller waits, then runs the request again to take the reply.
    Outside,
    /// The parked request whose reply such a control needs.
    Owed { gpu: u32, ticket: u32 },
}

/// Memory between [`GpuClasses::commit_move`] and [`GpuClasses::finish_mapped`].
#[derive(Clone, Copy, Debug)]
pub struct MappedMove {
    /// The object as it was before.
    pub source: memory::Object,
    pub target: Backing,
    /// The RM VA space with all its mappings ([`GpuClasses::space_id_of`]).
    pub space: u64,
}

/// The pages that one [`GpuClasses::copy_part`] copies: 32 MiB took 3 to 10 ms on an RTX 2080, by the speed of its PCIe
/// link at the time, and the caller holds the RM API node's lock for as long.
pub(super) const PART_PAGES: usize = 32 << 8;

/// A move from its begin to its commit. The source stays the memory's backing, and valid, until then.
struct Moving<A: RmAlloc> {
    moved: MappedMove,
    /// The DMA addresses of the system pages, whichever way the memory moves.
    pages: DynVec<u64, A>,
    /// How many of `pages` are copied.
    done: usize,
    /// [`GpuClasses::note_start`] or [`GpuClasses::note_call`].
    disturbed: core::sync::atomic::AtomicBool,
}

fn copy_error(outcome: ScrubCeOutcome) -> NvStatus {
    match outcome {
        ScrubCeOutcome::RetirePending { .. } => status::BUSY_RETRY,
        _ => status::NOT_SUPPORTED,
    }
}

/// Implement only for a quiesced GPU with coherent DMA and complete external pin tracking.
pub trait EvictionEngine: Engine {
    fn hardware_pinned(&self, source: &memory::Object) -> bool;
    fn copy_eviction(
        &mut self,
        gpu: u32,
        path: CopyPath<'_>,
        runlists: &dyn channel::RunlistOwner,
    ) -> ScrubCeOutcome;
    fn eviction_retired(&mut self, gpu: u32, runlists: &dyn channel::RunlistOwner) -> bool;
    /// Whether [`Self::copy_eviction`] can start a copy now. Without it a copy that has ended can still be retired.
    fn copy_ready(&self, gpu: u32) -> bool;
    /// Takes every channel in the RM VA space `space` off the hardware (`run` false), or lets them run again. `space_of`
    /// answers the space of `(client, VA space handle, channel)`, or 0. After `false` for a stop some may be stopped:
    /// start them again.
    fn set_space_running(
        &mut self,
        _gpu: u32,
        _space: u64,
        _run: bool,
        _space_of: &dyn Fn(u32, u32, u32) -> u64,
    ) -> bool {
        false
    }
}

/// State of the GPU-bound objects, beside the resource server's handle database.
pub struct GpuClasses<const N: usize, A: RmAlloc = DefaultAlloc> {
    // Owns the unpublished GTT allocation and an export pin on the source.
    pending_evictions: Slab<(memory::Object, Backing), 0, A>,
    /// GPU, RM VA space and seconds since: channels that should run but could not be started ([`Self::start_stopped_spaces`]).
    stopped_spaces: Slab<(u32, u64, u32), 0, A>,
    /// Deferred native per-space root releases `(gpu, space_id)` blocked by a live channel or
    /// DMA mapping at alias-removal time; retried after channel retirement and DMA unmap.
    pending_native_root_releases: DynVec<(u32, u64), A>,
    /// A video memory request that does not fit fails and is noted in `shortfall`, instead of getting system memory.
    pub hold_spill: bool,
    /// One for the whole driver.
    moving: Option<Moving<A>>,
    /// For the next [`Self::begin_move`], got before the caller took the lock. The caller frees what is left.
    pub move_pages: Option<memory::MovePages<A>>,
    pub shortfall: Option<Shortfall>,
    /// For class 0x40. The driver's own grants always wait inside.
    pub scrub_wait: ScrubWait,
    pub control_wait: ControlWait,
    entries: Slab<Entry, N, A>,
    /// O(1) chained hash index over `entries` keyed by `(client, handle)`.
    entry_index: HandleIndex<A>,
    /// O(1) chained hash index over `Kind::Device` entries keyed by `(client, 0)`.
    device_by_client_index: HandleIndex<A>,
    devices_live: usize,
    /// Live `Kind::ContextDma` entries: with none, a free need not look for one naming its memory.
    ctxdmas_live: usize,
    entry_ids: ObjectIdentities<A>,
    spaces: Slab<SpaceEntry, 0, A>,
    /// O(1) chained hash index over `spaces` keyed by `(client, handle)`.
    space_index: HandleIndex<A>,
    spaces_live: usize,
    next_space_id: u64,
    p2p: Slab<P2pEntry, 0, A>,
    p2p_live: usize,
    p2p_links: Slab<P2pLinkEntry, 0, A>,
    p2p_links_live: usize,
    dma_maps: Slab<DmaMapRecord, 0, A>,
    dma_maps_live: usize,
    dma_maps_pending: usize,
    dma_map_ref_buckets: DynVec<u32, A>,
    dma_map_refs_disabled: bool,
    /// O(1) chained hash index over `dma_maps` with `space_id != 0`, keyed by `(gpu, space_id)`.
    dma_maps_by_sid: HandleIndex<A>,
    dma_maps_sid_live: usize,
    /// O(1) chained hash index over `dma_maps` keyed by `(gpu, space_pdb)`.
    dma_maps_by_pdb: HandleIndex<A>,
    dma_maps_pdb_live: usize,
    /// O(1) chained hash index over `dma_maps` with `client != 0 && dma != 0`, keyed by `(client, dma)`.
    dma_maps_by_dma: HandleIndex<A>,
    dma_maps_dma_live: usize,
    /// O(1) chained hash indexes over `dma_maps` keyed by `(client, memory)` and `(client, resolved_mem)`: with
    /// `dma_maps_by_dma` they answer [`Self::dma_maps_active_may_ref`] exactly.
    dma_maps_by_memory: HandleIndex<A>,
    dma_maps_by_resolved: HandleIndex<A>,
    /// Count of live `dma_maps` with `space_pdb != 0 && space_id == 0`.
    dma_maps_nosid_pdb_live: usize,
    user_shared_data_polls: Slab<UserSharedDataPoll, 0, A>,
    user_shared_data_polls_live: usize,
    sem_surfs: Slab<SemaphoreSurfaceEntry, 0, A>,
    cap_sessions: Slab<CapSession, 0, A>,
    semsurfs: Slab<SemSurfEntry, 0, A>,
    /// A GPU teardown dropped entries of surfaces: [`Self::reap_semsurfs`] has to look for those nothing names any more.
    pub(super) semsurfs_orphaned: bool,
    semsurf_waiters: Slab<SemSurfWaiter, MAX_SEMSURF_WAITERS, A>,
    pending_semsurf_thresholds: PendingSemSurfThresholds<A>,
    semsurf_rescan: Option<PendingSemSurfThreshold>,
    semsurf_rescan_revisit: Option<PendingSemSurfThreshold>,
    semsurf_rescan_revisit_next: Option<PendingSemSurfThreshold>,
    semsurf_rescan_retrying_backing: Option<memory::OsToken>,
    next_semsurf_id: u32,
    /// Memory objects and their CPU mappings (`rmapi::memory`).
    pub memory: memory::Table<A>,
    /// Channel groups, context shares, channels and engine objects (`rmapi::channel`).
    pub channels: channel::Table<A>,
    /// OS event records and registered events (`rmapi::event`).
    pub events: event::Table<A>,
    /// RM User Shared Data buffers of GPUs run by GSP-RM 615 and the `0xde` objects mapping them (`rmapi::rusd`).
    pub rusd: rusd::Table<A>,
    /// Caller release for version-sensitive controls. [`compute_policy_config`] falls back to
    /// the advertised release. [`nvdec_caps_v1_table`] treats a missing file version as legacy.
    pub control_userspace_major: Option<u32>,
    /// Handles in the order the server destroyed them (the oracle comparison reads it).
    #[cfg(test)]
    pub destroyed: std::vec::Vec<u32>,
    /// Test-only fault injector simulating `dma_maps.ensure_slot()` OOM in `record_dma_map`.
    #[cfg(test)]
    pub fail_dma_map_record: bool,
    /// Test-only fault injector: [`Self::insert`] fails with `INSUFFICIENT_RESOURCES`.
    #[cfg(test)]
    pub fail_entry_insert: bool,
    /// Test-only fault injector: [`Self::insert_sem_surf_copy_for`] fails with `INSUFFICIENT_RESOURCES`.
    #[cfg(test)]
    pub fail_sem_surf_copy: bool,
    /// Test-only fault injector: [`Self::pin_semsurf_backings`] fails, so the pin is refused.
    #[cfg(test)]
    pub fail_sem_surf_pin: bool,
    /// Test-only counter incremented at entry to [`Self::alloc_dma_va`].
    #[cfg(test)]
    pub alloc_dma_va_calls: usize,
}

impl<const N: usize, A: RmAlloc> Default for GpuClasses<N, A> {
    fn default() -> Self {
        Self::new()
    }
}

// The pre-Turing scrub fixtures pass the region without an architecture flag.
#[cfg(test)]
impl<'a> From<&'a VideoRegion> for (&'a VideoRegion, bool) {
    fn from(region: &'a VideoRegion) -> Self {
        (region, false)
    }
}

impl<const N: usize, A: RmAlloc> GpuClasses<N, A> {
    /// Allocates video memory and zeroes every extent before anyone can map it: class 0x40
    /// and the modeset scanout fallback (which user space maps through a DRM GEM object).
    /// A failed scrub drops the grant; nothing was recorded yet.
    pub fn alloc_scrubbed_video<'a>(
        &mut self,
        engine: &mut dyn Engine,
        gpu: u32,
        reply: &mut [u8],
        target: impl Into<(&'a VideoRegion, bool)>,
    ) -> Result<memory::Video, NvStatus> {
        let (region, turing_plus) = target.into();
        let compr_req = (get(reply, 24) >> 12) & 3;
        let mut granted = self.memory.video_alloc_for_arch_with_engine(
            engine,
            gpu,
            reply,
            region,
            turing_plus,
        )?;
        let mut pte_kind = granted.pte_kind;
        let channels = &self.channels;
        let mut scrub_res = self.memory.visit_video_extents(
            granted.offset,
            granted.size,
            granted.scatter_id,
            |ext| {
                let len = ext.last.saturating_sub(ext.base).saturating_add(1);
                let st = engine.scrub_video_memory_for_kind(gpu, ext.base, len, pte_kind, channels);
                if st == status::OK {
                    Ok(())
                } else {
                    Err(st)
                }
            },
        );
        // Optional compression (`COMPR_ANY` / `DISABLE_PLC_ANY`, i.e. `compr_req != 1`):
        // when the engine cannot perform compression-aware scrubbing (`NOT_SUPPORTED`),
        // fall back to the matching uncompressed Turing+ kind, clear the granted compression
        // and ZBC flags in `reply`, and scrub with the uncompressed kind.
        // `COMPR_REQUIRED` (`compr_req == 1`) continues to fail closed.
        if scrub_res == Err(status::NOT_SUPPORTED)
            && matches!(pte_kind, 0x08..=0x0e)
            && compr_req != 1
        {
            let alloc_kind = get(reply, 4);
            let out_attr = get(reply, 24) & !(3 << 12);
            pte_kind = choose_turing_vram_kind(alloc_kind, out_attr);
            put(reply, 24, out_attr);
            put(reply, 32, u32::from(pte_kind));
            let out_attr2 = get(reply, 28);
            if out_attr2 & 0x2_0000 == 0 {
                let updated_attr2 = (out_attr2 & !3) | 1; // NVOS32_ATTR2_ZBC_PREFER_NO_ZBC
                put(reply, 28, updated_attr2);
            }
            scrub_res = self.memory.visit_video_extents(
                granted.offset,
                granted.size,
                granted.scatter_id,
                |ext| {
                    let len = ext.last.saturating_sub(ext.base).saturating_add(1);
                    let st =
                        engine.scrub_video_memory_for_kind(gpu, ext.base, len, pte_kind, channels);
                    if st == status::OK {
                        Ok(())
                    } else {
                        Err(st)
                    }
                },
            );
        }
        if let Err(scrub_status) = scrub_res {
            self.memory.free_scatter_id(granted.scatter_id);
            return Err(scrub_status);
        }
        granted.pte_kind = pte_kind;
        Ok(granted)
    }

    pub const fn new() -> Self {
        Self {
            pending_evictions: Slab::new(),
            stopped_spaces: Slab::new(),
            pending_native_root_releases: DynVec::new(),
            hold_spill: false,
            moving: None,
            move_pages: None,
            shortfall: None,
            scrub_wait: ScrubWait::Inside,
            control_wait: ControlWait::Inside,
            entries: Slab::new(),
            entry_index: HandleIndex::new(),
            device_by_client_index: HandleIndex::new(),
            devices_live: 0,
            ctxdmas_live: 0,
            entry_ids: ObjectIdentities::new(),
            spaces: Slab::new(),
            space_index: HandleIndex::new(),
            spaces_live: 0,
            next_space_id: 1,
            p2p: Slab::new(),
            p2p_live: 0,
            p2p_links: Slab::new(),
            p2p_links_live: 0,
            dma_maps: Slab::new(),
            dma_maps_live: 0,
            dma_maps_pending: 0,
            dma_map_ref_buckets: DynVec::new(),
            dma_map_refs_disabled: false,
            dma_maps_by_sid: HandleIndex::new(),
            dma_maps_sid_live: 0,
            dma_maps_by_pdb: HandleIndex::new(),
            dma_maps_pdb_live: 0,
            dma_maps_by_dma: HandleIndex::new(),
            dma_maps_by_memory: HandleIndex::new(),
            dma_maps_by_resolved: HandleIndex::new(),
            dma_maps_dma_live: 0,
            dma_maps_nosid_pdb_live: 0,
            user_shared_data_polls: Slab::new(),
            user_shared_data_polls_live: 0,
            sem_surfs: Slab::new(),
            cap_sessions: Slab::new(),
            semsurfs: Slab::new(),
            semsurfs_orphaned: false,
            semsurf_waiters: Slab::new(),
            pending_semsurf_thresholds: PendingSemSurfThresholds::new(),
            semsurf_rescan: None,
            semsurf_rescan_revisit: None,
            semsurf_rescan_revisit_next: None,
            semsurf_rescan_retrying_backing: None,
            next_semsurf_id: 1,
            memory: memory::Table::new(),
            channels: channel::Table::new_in(),
            events: event::Table::new(),
            rusd: rusd::Table::new(),
            control_userspace_major: None,
            #[cfg(test)]
            destroyed: std::vec::Vec::new(),
            #[cfg(test)]
            fail_dma_map_record: false,
            #[cfg(test)]
            fail_entry_insert: false,
            #[cfg(test)]
            fail_sem_surf_copy: false,
            #[cfg(test)]
            fail_sem_surf_pin: false,
            #[cfg(test)]
            alloc_dma_va_calls: 0,
        }
    }
    pub fn alloc_space_id(&mut self) -> u64 {
        let id = self.next_space_id;
        self.next_space_id = self.next_space_id.wrapping_add(1).max(1);
        id
    }
    pub fn find_semsurf(&self, id: u32) -> Option<SemSurfEntry> {
        if id == 0 {
            return None;
        }
        self.semsurfs.iter().flatten().find(|s| s.id == id).copied()
    }
    pub fn inc_semsurf_ref(&mut self, id: u32) {
        if id == 0 {
            return;
        }
        if let Some(s) = self.semsurfs.iter_mut().flatten().find(|s| s.id == id) {
            s.refcount = s.refcount.saturating_add(1);
        }
    }
    /// Called under RM serialization. A timed-out copy is never published.
    #[inline(never)]
    pub fn retire_eviction(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
    ) -> Result<(), NvStatus> {
        if self.pending_eviction(gpu).is_none() {
            return Ok(());
        }
        if !engine.eviction_retired(gpu, &self.channels) {
            return Err(status::BUSY_RETRY);
        }
        self.release_stopped_evictions(os, engine, gpu);
        Ok(())
    }

    fn pending_eviction(&self, gpu: u32) -> Option<usize> {
        self.pending_evictions
            .iter()
            .position(|entry| entry.is_some_and(|(source, _)| source.gpu == gpu))
    }

    /// Frees what unfinished copies on `gpu` held. The caller knows that its copy engine has stopped.
    pub fn release_stopped_evictions(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
        gpu: u32,
    ) {
        while let Some(slot) = self.pending_eviction(gpu)
            && let Some((source, target)) = self.pending_evictions.clear_slot(slot)
        {
            self.unpin_and_release_backing(os, engine, gpu, source.size, target);
            self.unpin_and_release_backing(os, engine, gpu, source.size, source.backing);
        }
    }

    /// [`Self::retire_eviction`], then whether a new copy can start.
    fn ready_to_copy(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
    ) -> Result<(), NvStatus> {
        self.retire_eviction(os, engine, gpu)?;
        if engine.copy_ready(gpu) {
            Ok(())
        } else {
            Err(status::NOT_SUPPORTED)
        }
    }

    /// Drain before engine shutdown can discard CE retirement state.
    pub fn retire_all_evictions(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
    ) -> Result<(), NvStatus> {
        for slot in 0..self.pending_evictions.len() {
            if let Some((source, _)) = self.pending_evictions[slot] {
                self.retire_eviction(os, engine, source.gpu)?;
            }
        }
        Ok(())
    }

    /// Migrate one unmapped grant without changing the RM handle or its generation.
    #[inline(never)]
    pub fn evict_one(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
    ) -> Result<bool, NvStatus> {
        self.ready_to_copy(os, engine, gpu)?;
        let Some(source) =
            self.eviction_candidate(engine, gpu, |source| engine.hardware_pinned(source))?
        else {
            return Ok(false);
        };
        let Backing::Video { pte_kind, .. } = source.backing else {
            return Err(status::INVALID_STATE);
        };
        let slot = self
            .pending_evictions
            .alloc_slot()
            .ok_or(status::INSUFFICIENT_RESOURCES)?;
        let pages = memory::MovePages::<A>::get(os, gpu, source.size)?;
        let (target, dma) = pages.into_target(pte_kind);
        self.migrate(os, engine, slot, source, target, dma.as_slice())
    }

    /// The size of the memory that [`Self::begin_move`] would move now.
    #[inline(never)]
    pub fn next_to_move(
        &mut self,
        engine: &dyn EvictionEngine,
        gpu: u32,
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<Option<u64>, NvStatus> {
        let mut pins = super::slab::DynVec::new();
        let victim = self.mapped_victim(engine, gpu, &mut pins, locate)?;
        Ok(victim.map(|source| source.size))
    }

    fn mapped_victim(
        &mut self,
        engine: &dyn EvictionEngine,
        gpu: u32,
        pins: &mut super::slab::DynVec<u32, A>,
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<Option<memory::Object>, NvStatus> {
        let others = self.memory_in_other_use(false)?;
        self.memory
            .select_mapped_victim(engine, gpu, pins, |source, pins| {
                stays(
                    (Some(engine), &others),
                    &self.stopped_spaces,
                    (&self.entries, &self.spaces),
                    (&self.dma_maps, &self.dma_maps_by_resolved),
                    locate,
                    source,
                    pins,
                )
            })
    }

    /// Begins to move the oldest memory that only UVM or only the RM API has mapped to system pages; `pins` are then UVM's
    /// mappings of it. `locate` answers the RM VA space with all of UVM's mappings, or an error to leave the memory; without
    /// `pins` only whether it answers counts.
    ///
    /// After `Some` the channels of that space are stopped: the caller calls [`Self::copy_part`] until the last part, then
    /// [`Self::commit_move`]. One move at a time.
    #[inline(never)]
    pub fn begin_move(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
        pins: &mut super::slab::DynVec<u32, A>,
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<Option<memory::Object>, NvStatus> {
        if self.is_moving() {
            return Err(status::BUSY_RETRY);
        }
        self.ready_to_copy(os, engine, gpu)?;
        let Some(source) = self.mapped_victim(engine, gpu, pins, locate)? else {
            return Ok(None);
        };
        let (Backing::Video { pte_kind, .. }, Ok(space)) = (
            source.backing,
            space_of_mappings(
                (&self.dma_maps, &self.dma_maps_by_resolved),
                locate,
                &source,
                pins.as_slice(),
            ),
        ) else {
            return Err(status::INVALID_STATE);
        };
        // Of another size when a program has worked meanwhile.
        let ready = self
            .move_pages
            .take_if(|pages| (pages.gpu, pages.size) == (gpu, source.size));
        let pages = match ready {
            Some(pages) => pages,
            // The caller gets others without the locks.
            None if self.move_pages.is_some() => return Err(status::BUSY_RETRY),
            None => memory::MovePages::get(os, gpu, source.size)?,
        };
        let (target, dma) = pages.into_target(pte_kind);
        self.begin(os, engine, source, target, space, dma).map(Some)
    }

    /// The way back of [`Self::begin_move`], under the same rules for the caller: for memory that it moved, or
    /// [`Self::evict_one`] before it was mapped, to free video memory. After a failure it stays in system pages for good.
    #[inline(never)]
    pub fn begin_return(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
        heap: memory::VideoRegion,
        pins: &mut super::slab::DynVec<u32, A>,
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<Option<memory::Object>, NvStatus> {
        if self.is_moving() {
            return Err(status::BUSY_RETRY);
        }
        if !self.memory.has_displaced() {
            return Ok(None);
        }
        self.ready_to_copy(os, engine, gpu)?;
        if !channel::collect_ended_scrubs(&mut self.memory, engine, gpu) {
            return Ok(None);
        }
        let others = self.memory_in_other_use(false)?;
        let mut next = 0;
        // The smallest memory that found no place in this call: more is tried only at its old place.
        let mut full = u64::MAX;
        let (source, target) = loop {
            let found = self
                .memory
                .select_return(&mut next, gpu, pins, |source, pins| {
                    stays(
                        (None, &others),
                        &self.stopped_spaces,
                        (&self.entries, &self.spaces),
                        (&self.dma_maps, &self.dma_maps_by_resolved),
                        locate,
                        source,
                        pins,
                    )
                })?;
            let Some((source, old)) = found else {
                return Ok(None);
            };
            let anywhere = source.size < full;
            if let Some(target) = self.place_return(engine, source, old, heap, anywhere) {
                break (source, target);
            }
            full = full.min(source.size);
        };
        let space = space_of_mappings(
            (&self.dma_maps, &self.dma_maps_by_resolved),
            locate,
            &source,
            pins.as_slice(),
        );
        let ready = match (source.backing, space) {
            (Backing::System { pages, .. }, Ok(space)) => {
                memory::System::migration_dma::<A>(os, gpu, pages, source.size)
                    .map(|dma| (space, dma))
            }
            _ => Err(status::INVALID_STATE),
        };
        let begun = match ready {
            Ok((space, dma)) => self.begin(os, engine, source, target, space, dma),
            Err(st) => {
                self.memory.release_video_scatter(target);
                Err(st)
            }
        };
        if begun.is_err() {
            // No second try: it would keep the memory after it from returning.
            self.memory.touch_object(source.client, source.handle);
        }
        begun.map(Some)
    }

    /// Free video memory for `source`, which had `old` before: that place, or `anywhere` with the same page size. Nothing
    /// holds it yet; the caller gives the pieces of one that it does not use back.
    #[inline(never)]
    fn place_return(
        &mut self,
        engine: &mut dyn EvictionEngine,
        source: memory::Object,
        old: Backing,
        heap: memory::VideoRegion,
        anywhere: bool,
    ) -> Option<Backing> {
        let gpu = source.gpu;
        let there = |backing| memory::Object { backing, ..source };
        let same = self.memory.free_place(engine, gpu, old, heap);
        if let Some(place) = same.filter(|&place| !engine.hardware_pinned(&there(place))) {
            return Some(place);
        }
        if !anywhere {
            return None;
        }
        let mut request = memory::request_like(old)?;
        // Turing: on no other GPU does the driver see that a program works.
        let geom = memory::PageGeometry::V2_DEFAULT;
        // Nobody waits for a scrub here: the next call finds its memory free.
        let wait = &mut ScrubWait::Outside;
        let memory = &mut self.memory;
        let grant = grant_video(memory, engine, gpu, &mut request, &heap, true, geom, wait).ok()?;
        let (memory::ScrubGrant::Clean(grant) | memory::ScrubGrant::Fallback(grant)) = grant;
        let place = memory::placed_like(old, grant)?;
        let used = |piece: &memory::Object| engine.hardware_pinned(piece);
        if self.memory.any_piece(&there(place), used) {
            self.memory.release_video_scatter(place);
            return None;
        }
        Some(place)
    }

    /// The bytes that [`Self::begin_move`] calls with the same `locate` could move, one object after the other, and why
    /// the rest of the programs' video memory stays.
    pub fn video_by_stay(
        &mut self,
        engine: &dyn EvictionEngine,
        gpu: u32,
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
        out: &mut memory::StayBytes,
    ) -> Result<(), NvStatus> {
        if !engine.copy_ready(gpu) {
            return Err(status::NOT_SUPPORTED);
        }
        if self.pending_eviction(gpu).is_some() {
            return Err(status::BUSY_RETRY);
        }
        let others = self.memory_in_other_use(false)?;
        self.memory.video_by_stay(
            engine,
            gpu,
            |source, pins| {
                stays(
                    (Some(engine), &others),
                    &self.stopped_spaces,
                    (&self.entries, &self.spaces),
                    (&self.dma_maps, &self.dma_maps_by_resolved),
                    locate,
                    source,
                    pins,
                )
            },
            out,
        )
    }

    fn set_space_running(
        &self,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
        space: u64,
        run: bool,
    ) -> bool {
        engine.set_space_running(gpu, space, run, &|client, vas, channel| {
            self.resolve_space_id(client, vas, vas, channel)
        })
    }

    /// Lets the channels run, or notes them for [`Self::start_stopped_spaces`]. `begin` made room for the note.
    fn start_space(&mut self, engine: &mut dyn EvictionEngine, gpu: u32, space: u64) {
        if !self.set_space_running(engine, gpu, space, true)
            && let Some(slot) = self.stopped_spaces.alloc_slot_in_place()
        {
            self.stopped_spaces[slot] = Some((gpu, space, 0));
        }
    }

    /// Instead of [`Self::finish_mapped`], when an entry may still point to either backing: the channels of the space stay
    /// stopped, and no later move in it starts them. `begin` made room for the note.
    pub fn keep_space_stopped(&mut self, moved: &MappedMove) {
        if let Some(slot) = self.stopped_spaces.alloc_slot_in_place() {
            self.stopped_spaces[slot] = Some((moved.source.gpu, moved.space, NEVER_START));
        }
    }

    /// [`Self::keep_space_stopped`] was called for `space`, or for any on `gpu` when `space` is not known (0).
    pub fn must_stay_stopped(&self, gpu: u32, space: u64) -> bool {
        self.stopped_spaces
            .iter()
            .flatten()
            .any(|&(on, stopped, seconds)| {
                on == gpu && seconds == NEVER_START && (space == 0 || space == stopped)
            })
    }

    /// The channels on `gpu` have ended with its session: none is left to start. What [`Self::keep_space_stopped`] noted
    /// stays: the entries of such a space do not get better.
    pub fn forget_stopped_spaces(&mut self, gpu: u32) {
        for slot in 0..self.stopped_spaces.len() {
            if self.stopped_spaces[slot]
                .is_some_and(|(on, _, seconds)| on == gpu && seconds != NEVER_START)
            {
                self.stopped_spaces.clear_slot(slot);
            }
        }
    }

    /// Tries again to start the channels on `gpu` that did not start after a move. Called once a second; tries after 1,
    /// 2, 4 to 64 s and then every 64 s, since a firmware that does not answer holds the caller's lock for long.
    pub fn start_stopped_spaces(&mut self, engine: &mut dyn EvictionEngine, gpu: u32) {
        for slot in 0..self.stopped_spaces.len() {
            let Some((on, space, seconds)) = self.stopped_spaces[slot] else {
                continue;
            };
            if on != gpu || seconds == NEVER_START {
                continue;
            }
            let seconds = seconds.saturating_add(1).min(NEVER_START - 1);
            self.stopped_spaces[slot] = Some((on, space, seconds));
            let due = seconds.is_power_of_two() || seconds % 64 == 0;
            if due && self.set_space_running(engine, gpu, space, true) {
                self.stopped_spaces.clear_slot(slot);
            }
        }
    }

    /// The page table entries could not be written: the memory is again where it was, whose copy is still valid.
    pub fn undo_mapped(&mut self, moved: &MappedMove, pins: &[u32]) -> Result<(), NvStatus> {
        let source = memory::Object {
            backing: moved.target,
            ..moved.source
        };
        self.retarget_mapped(source, moved.source.backing, pins)?;
        // As after a failed copy: not the first choice again, and no second try to return.
        self.memory
            .touch_object(moved.source.client, moved.source.handle);
        Ok(())
    }

    /// [`memory::Table::retarget_mapped`], also for the RM API's mappings of the memory and the export pin that each of
    /// them holds. Changes nothing after an error.
    #[inline(never)]
    fn retarget_mapped(
        &mut self,
        source: memory::Object,
        target: Backing,
        pins: &[u32],
    ) -> Result<(), NvStatus> {
        let of_source = |rec: &Option<DmaMapRecord>| rec.is_some_and(|rec| rec.maps(&source));
        let maps = self.dma_maps.iter().filter(|rec| of_source(rec)).count();
        // First the pins: they end a note of the way back, which the table then makes.
        let pinned = (0..maps)
            .take_while(|_| self.memory.pin_export(source.gpu, target))
            .count();
        let result = if pinned == maps {
            self.memory.retarget_mapped(source, target, pins)
        } else {
            Err(status::INSUFFICIENT_RESOURCES)
        };
        let unpin = if result.is_ok() {
            source.backing
        } else {
            target
        };
        for _ in 0..pinned {
            self.memory.unpin_export(source.gpu, unpin);
        }
        if result.is_ok() {
            for idx in 0..self.dma_maps.len() {
                if let Some(rec) = self.dma_maps[idx].as_mut().filter(|rec| rec.maps(&source)) {
                    rec.phys_backing = Some(target);
                }
            }
        }
        result
    }

    /// [`maps_and_space`] of `object` through the index, which must be in use, and by scan.
    #[cfg(test)]
    pub(crate) fn mappings_by_index_and_scan(
        &self,
        object: &memory::Object,
    ) -> [(usize, Option<u64>); 2] {
        assert!(self.dma_maps_by_resolved.is_active());
        [&self.dma_maps_by_resolved, &HandleIndex::new()]
            .map(|index| maps_and_space((&self.dma_maps, index), object))
    }

    /// The mappings that the RM API made of `object`.
    pub fn dma_maps_of(&self, object: &memory::Object) -> impl Iterator<Item = &DmaMapRecord> {
        let object = *object;
        let maps = self.dma_maps.iter().flatten();
        maps.filter(move |rec| rec.maps(&object))
    }

    /// The page table entries point to the memory's current backing: lets the channels run and frees the other one.
    /// Without this call, when an entry may still point to either, both stay allocated.
    pub fn finish_mapped(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        moved: &MappedMove,
    ) {
        let (gpu, size) = (moved.source.gpu, moved.source.size);
        self.start_space(engine, gpu, moved.space);
        self.unpin_and_release_backing(os, engine, gpu, size, moved.target);
        self.unpin_and_release_backing(os, engine, gpu, size, moved.source.backing);
    }

    #[inline(never)]
    pub(super) fn promote_before_map(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        source: memory::Object,
        heap: memory::VideoRegion,
    ) -> Option<Backing> {
        let Backing::System { pages, .. } = source.backing else {
            return None;
        };
        // The table's count can miss a mapping: a map of no bytes at its address takes its place there.
        if self.dma_maps_of(&source).next().is_some() {
            return None;
        }
        self.ready_to_copy(os, engine, source.gpu).ok()?;
        if !channel::collect_ended_scrubs(&mut self.memory, engine, source.gpu) {
            return None;
        }
        let target = self.memory.promotion_target(engine, source, heap)?;
        if engine.hardware_pinned(&memory::Object {
            backing: target,
            ..source
        }) {
            return None;
        }
        // One slot is for the move that is running, if there is one: `abandon_move` needs it.
        if !self
            .pending_evictions
            .reserve_extra(1 + usize::from(self.is_moving()))
        {
            return None;
        }
        let slot = self.pending_evictions.alloc_slot()?;
        let dma = memory::System::migration_dma::<A>(os, source.gpu, pages, source.size).ok()?;
        self.migrate(os, engine, slot, source, target, dma.as_slice())
            .ok()?;
        Some(target)
    }

    /// Copies `part` of `from` to `to`, one of them video memory, in its pieces, and the other one `pages`. Ends with the
    /// first piece that fails: until then nothing uses `to`.
    pub(super) fn copy(
        &self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        gpu: u32,
        (from, to): (Backing, Backing),
        pages: &[u64],
        part: core::ops::Range<usize>,
    ) -> ScrubCeOutcome {
        let evicts = matches!(from, Backing::Video { .. });
        let Backing::Video {
            offset,
            bytes,
            scatter_id,
            ..
        } = (if evicts { from } else { to })
        else {
            return ScrubCeOutcome::Unavailable;
        };
        if !evicts && part.start == 0 {
            // The GPU may have written to these pages through its L2, which the copy goes past.
            let written = os.flush_gpu_cache(gpu);
            if written.and(engine.evict_sysmem_from_l2(gpu)).is_err() {
                return ScrubCeOutcome::Unavailable;
            }
        }
        let (mut seen, mut outcome) = (0, ScrubCeOutcome::Unavailable);
        let walked = self
            .memory
            .visit_video_extents(offset, bytes, scatter_id, |piece| {
                let start = seen;
                seen += ((piece.last - piece.base + 1) >> 12) as usize;
                let (first, end) = (start.max(part.start), seen.min(part.end));
                if first >= end {
                    return Ok(());
                }
                let pages = pages.get(first..end).ok_or(status::INVALID_STATE)?;
                let vram = piece.base + (((first - start) as u64) << 12);
                let path = if evicts {
                    CopyPath::Evict { vram, pages }
                } else {
                    CopyPath::Promote { vram, pages }
                };
                outcome = engine.copy_eviction(gpu, path, &self.channels);
                if outcome == ScrubCeOutcome::Done {
                    Ok(())
                } else {
                    Err(status::BUSY_RETRY)
                }
            });
        if outcome == ScrubCeOutcome::Done && (walked.is_err() || seen != pages.len()) {
            return ScrubCeOutcome::Unavailable;
        }
        outcome
    }

    /// Export pins on both, so that neither is given to anybody else. After an error `target` is free.
    fn hold_both(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        source: &memory::Object,
        target: Backing,
    ) -> Result<(), NvStatus> {
        let gpu = source.gpu;
        let held = self.memory.pin_export(gpu, source.backing);
        if held && self.memory.pin_export(gpu, target) {
            return Ok(());
        }
        if held {
            self.memory.unpin_export(gpu, source.backing);
        }
        self.release_backing_if_unreferenced(os, engine, gpu, source.size, target);
        Err(status::INSUFFICIENT_RESOURCES)
    }

    /// Moves memory that nothing has mapped, in one go.
    #[inline(never)]
    fn migrate(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        slot: usize,
        source: memory::Object,
        target: Backing,
        pages: &[u64],
    ) -> Result<bool, NvStatus> {
        let gpu = source.gpu;
        self.hold_both(os, engine, &source, target)?;
        let backings = (source.backing, target);
        let outcome = self.copy(os, engine, gpu, backings, pages, 0..pages.len());
        let result = match outcome {
            ScrubCeOutcome::Done => self.memory.commit_eviction(source, target).map(|()| true),
            failed => Err(copy_error(failed)),
        };
        if matches!(outcome, ScrubCeOutcome::RetirePending { submitted: true }) {
            self.pending_evictions[slot] = Some((source, target));
            return result;
        }
        self.unpin_and_release_backing(os, engine, gpu, source.size, target);
        self.unpin_and_release_backing(os, engine, gpu, source.size, source.backing);
        result
    }

    /// Stops the channels of `space` and holds both backings for [`Self::copy_part`].
    fn begin(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        source: memory::Object,
        target: Backing,
        space: u64,
        pages: super::slab::DynVec<u64, A>,
    ) -> Result<memory::Object, NvStatus> {
        self.hold_both(os, engine, &source, target)?;
        self.memory.watch(Some((source.gpu, source.backing)));
        self.moving = Some(Moving {
            moved: MappedMove {
                source,
                target,
                space,
            },
            pages,
            done: 0,
            disturbed: core::sync::atomic::AtomicBool::new(false),
        });
        // Room for the notes of `start_space` and `abandon_move`.
        if self.stopped_spaces.alloc_slot().is_some()
            && self.pending_evictions.reserve_extra(1)
            && self.set_space_running(engine, source.gpu, space, false)
        {
            return Ok(source);
        }
        self.cancel_move(os, engine);
        Err(status::BUSY_RETRY)
    }

    /// Whether [`Self::begin_move`] or [`Self::begin_return`] began a move that has not ended.
    pub fn is_moving(&self) -> bool {
        self.moving.is_some()
    }

    /// Copies the next part of the memory that moves; whether it was the last one. After an error the move has ended and
    /// the memory is where it was.
    ///
    /// Between two parts the caller may give the RM API node's lock to others, but not to the process that owns the memory.
    #[inline(never)]
    pub fn copy_part(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
    ) -> Result<bool, NvStatus> {
        let Some(moving) = self.moving.take() else {
            return Err(status::INVALID_STATE);
        };
        let (MappedMove { source, target, .. }, total) = (moving.moved, moving.pages.len());
        let part = moving.done..total.min(moving.done + PART_PAGES);
        let end = part.end;
        let outcome = if moving.disturbed.load(core::sync::atomic::Ordering::Relaxed)
            || self.memory.watched_users(&source).is_none()
        {
            ScrubCeOutcome::RetirePending { submitted: false }
        } else {
            let (backings, pages) = ((source.backing, target), moving.pages.as_slice());
            self.copy(os, engine, source.gpu, backings, pages, part)
        };
        self.moving = Some(Moving {
            done: end,
            ..moving
        });
        match outcome {
            ScrubCeOutcome::Done => return Ok(end == total),
            ScrubCeOutcome::RetirePending { submitted: true } => self.abandon_move(Some(engine)),
            _ => self.cancel_move(os, engine),
        }
        Err(copy_error(outcome))
    }

    /// Gives the memory's handle, its mappings' records and `pins`, as [`Self::begin_move`] left them, the new backing,
    /// unless anything about them has changed since. `locate` as there; nobody asks again whether the program is idle.
    ///
    /// After `Ok` the channels are still stopped and both backings held: the caller writes the page table entries again,
    /// then calls [`Self::finish_mapped`]. After an error the move has ended and the memory is where it was.
    #[inline(never)]
    pub fn commit_move(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn EvictionEngine,
        pins: &[u32],
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<MappedMove, NvStatus> {
        let result = self.check_moved(engine, pins, locate).and_then(|moved| {
            self.retarget_mapped(moved.source, moved.target, pins)
                .map(|()| moved)
        });
        if result.is_ok() {
            self.end_move();
        } else {
            self.cancel_move(os, engine);
        }
        result
    }

    fn check_moved(
        &self,
        engine: &dyn EvictionEngine,
        pins: &[u32],
        locate: &dyn Fn(&memory::Object, &[u32]) -> Result<u64, Stay>,
    ) -> Result<MappedMove, NvStatus> {
        let copied = |moving: &&Moving<A>| {
            moving.done == moving.pages.len()
                && !moving.disturbed.load(core::sync::atomic::Ordering::Relaxed)
        };
        let moved = self
            .moving
            .as_ref()
            .filter(copied)
            .map(|moving| moving.moved);
        let moved = moved.ok_or(status::INVALID_STATE)?;
        let source = &moved.source;
        let rm_maps = self
            .memory
            .watched_users(source)
            .ok_or(status::STATE_IN_USE)?;
        let others = self.memory_in_other_use(false)?;
        let dma_maps = (&self.dma_maps, &self.dma_maps_by_resolved);
        let video = match source.backing {
            Backing::Video { .. } => source.backing,
            _ => moved.target,
        };
        let stay = stays(
            (Some(engine), &others),
            &self.stopped_spaces,
            (&self.entries, &self.spaces),
            dma_maps,
            locate,
            &memory::Object {
                backing: video,
                ..*source
            },
            (pins, rm_maps),
        );
        let space = space_of_mappings(dma_maps, locate, source, pins);
        if stay.is_none() && space.is_ok_and(|space| space == moved.space) {
            Ok(moved)
        } else {
            Err(status::STATE_IN_USE)
        }
    }

    fn end_move(&mut self) -> Option<MappedMove> {
        self.memory.watch(None);
        self.moving.take().map(|moving| moving.moved)
    }

    /// Ends a move whose copy nothing uses yet. No copy is running.
    pub fn cancel_move(&mut self, os: &mut dyn OsMemory, engine: &mut dyn EvictionEngine) {
        if let Some(moved) = self.end_move() {
            // Not the first choice again: it could keep every younger one in video memory.
            self.memory
                .touch_object(moved.source.client, moved.source.handle);
            self.finish_mapped(os, engine, &moved);
        }
    }

    /// As [`Self::cancel_move`] while the copy engine may still write: both backings stay until it has stopped. Without
    /// `engine` the session has ended and nobody could confirm that: there are no channels to start.
    pub fn abandon_move(&mut self, engine: Option<&mut dyn EvictionEngine>) {
        if let Some(MappedMove {
            source,
            target,
            space,
        }) = self.end_move()
        {
            if let Some(engine) = engine {
                self.start_space(engine, source.gpu, space);
            }
            self.memory.touch_object(source.client, source.handle);
            // `begin` has made the room.
            if let Some(slot) = self.pending_evictions.alloc_slot() {
                self.pending_evictions[slot] = Some((source, target));
            }
        }
    }

    /// The session of `gpu` has ended, its copy engine and channels with it: ends a move there. Its caller finds none.
    pub fn end_move_on(&mut self, os: &mut dyn OsMemory, engine: &mut dyn Engine, gpu: u32) {
        if self
            .moving
            .as_ref()
            .is_some_and(|moving| moving.moved.source.gpu == gpu)
            && let Some(MappedMove { source, target, .. }) = self.end_move()
        {
            self.unpin_and_release_backing(os, engine, gpu, source.size, target);
            self.unpin_and_release_backing(os, engine, gpu, source.size, source.backing);
        }
    }

    /// A control is about to start a channel in `space`. If a move has stopped it, the channel may write to memory that is
    /// already copied: the move is given up. Also when `space` is not known (0).
    pub fn note_start(&self, gpu: u32, space: u64) {
        self.disturb(|moved| moved.source.gpu == gpu && (space == 0 || space == moved.space));
    }

    /// A driver call for `client` is about to run. The process that owns moving memory waits, but another one can have the
    /// client's file too: a move of the client's memory is given up.
    pub fn note_call(&self, client: u32) {
        self.disturb(|moved| moved.source.client == client);
    }

    fn disturb(&self, by: impl FnOnce(&MappedMove) -> bool) {
        if let Some(moving) = self.moving.as_ref().filter(|moving| by(&moving.moved)) {
            moving
                .disturbed
                .store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Include references outside the memory table, even DMA reservations and pending cleanup.
    #[inline(never)]
    pub fn eviction_candidate(
        &mut self,
        engine: &dyn Engine,
        gpu: u32,
        hardware_pinned: impl Fn(&memory::Object) -> bool,
    ) -> Result<Option<memory::Object>, NvStatus> {
        let others = self.memory_in_other_use(true)?;
        self.memory.select_eviction_victim(engine, gpu, |source| {
            held_elsewhere(&others, source) || hardware_pinned(source)
        })
    }

    /// The memory objects that something other than the memory table refers to, sorted. The mappings that a move can
    /// write again count only with `mappings`.
    fn memory_in_other_use(
        &self,
        mappings: bool,
    ) -> Result<super::slab::DynVec<(u32, u32), A>, NvStatus> {
        let mut pins = super::slab::DynVec::<(u32, u32), A>::new();
        let mut pin = |client, handle| {
            if handle != 0 && !pins.try_push((client, handle)) {
                return Err(status::INSUFFICIENT_RESOURCES);
            }
            Ok(())
        };
        for ch in self.channels.channels.iter().flatten() {
            pin(ch.client, ch.userd_memory)?;
            if let Some(notifier) = ch.notifier {
                pin(ch.client, notifier.memory)?;
            }
        }
        for group in self.channels.groups.iter().flatten() {
            pin(group.client, group.error_notifier)?;
        }
        for entry in self.entries.iter().flatten() {
            if entry.kind == Kind::ContextDma {
                pin(entry.client, entry.instance)?;
            }
        }
        for rec in self.dma_maps.iter().flatten() {
            pin(rec.client, rec.dma)?;
            if mappings || !rec.rewritable() {
                pin(rec.client, rec.memory)?;
                pin(rec.client, rec.resolved_mem)?;
            }
        }
        memory::heapsort_by_key(pins.as_mut_slice(), |&key| key);
        Ok(pins)
    }

    /// Scrubs a video backing (`channel::release_video_final`), frees any scatter chain, and releases OS
    /// resources once no live memory handle or export pin still references `(gpu, backing)`.
    ///
    /// A GPU's RUSD system buffer (`rusd::Table::is_buffer`) is skipped because only
    /// [`crate::rmapi::node`]'s `rusd_release` may free it.
    #[inline(never)]
    pub fn release_backing_if_unreferenced(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
        gpu: u32,
        size: u64,
        backing: Backing,
    ) {
        if matches!(
            backing,
            Backing::Virtual { .. } | Backing::QuarantinedVirtual { .. } | Backing::Register { .. }
        ) {
            return;
        }
        if let Backing::System { pages, .. } = backing {
            if self.rusd.is_buffer(gpu, pages) {
                return;
            }
        }
        if !channel::release_video_if_unreferenced(&mut self.memory, engine, gpu, backing) {
            return;
        }
        let tmp = memory::Object {
            client: 0,
            handle: 0,
            gpu,
            size,
            backing,
            p2p: 0,
            device_read_only: false,
            duped: false,
        };
        memory::release(&tmp, os, engine);
    }

    /// Drops one export pin for `(gpu, backing)` and releases the backing if no live memory
    /// handle or remaining export pin still references it.
    #[inline(never)]
    pub fn unpin_and_release_backing(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
        gpu: u32,
        size: u64,
        backing: Backing,
    ) {
        self.memory.unpin_export(gpu, backing);
        self.release_backing_if_unreferenced(os, engine, gpu, size, backing);
    }

    pub fn add_semsurf_export_ref(&mut self, id: u32) {
        if let Some(s) = self.semsurfs.iter_mut().flatten().find(|s| s.id == id) {
            s.refcount = s.refcount.saturating_add(1);
            s.export_refs = s.export_refs.saturating_add(1);
        }
    }

    pub fn release_semsurf_export_ref(
        &mut self,
        id: u32,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
    ) {
        let Some(s) = self.semsurfs.iter_mut().flatten().find(|s| s.id == id) else {
            return;
        };
        if s.export_refs == 0 {
            return;
        }
        s.export_refs -= 1;
        self.release_semsurf_ref(id, os, engine);
    }

    pub fn release_semsurf_ref(&mut self, id: u32, os: &mut dyn OsMemory, engine: &mut dyn Engine) {
        let Some(s) = self.semsurfs.iter_mut().flatten().find(|s| s.id == id) else {
            return;
        };
        s.refcount = s.refcount.saturating_sub(1);
        if s.refcount == 0 {
            self.drop_semsurf(id, os, engine);
        }
    }

    /// Pins a semaphore surface's semaphore and optional max-submitted backings, rolling back
    /// the semaphore pin if the max backing pin fails.
    pub fn pin_semsurf_backings(
        &mut self,
        sem_gpu: u32,
        sem_backing: Backing,
        max_gpu: u32,
        max_backing: Option<Backing>,
    ) -> bool {
        #[cfg(test)]
        if self.fail_sem_surf_pin {
            return false;
        }
        if !self.memory.pin_export(sem_gpu, sem_backing) {
            return false;
        }
        if let Some(max_b) = max_backing {
            if !self.memory.pin_export(max_gpu, max_b) {
                self.memory.unpin_export(sem_gpu, sem_backing);
                return false;
            }
        }
        true
    }

    /// Clears `sem_surfs[idx]` in place and unpins/releases its semaphore and optional max backings.
    #[inline(never)]
    fn release_semsurf_slot(&mut self, idx: usize, os: &mut dyn OsMemory, engine: &mut dyn Engine) {
        let Some(surface) = self.sem_surfs[idx].as_ref() else {
            return;
        };
        let (sem_gpu, sem_size, sem_backing) =
            (surface.sem_gpu, surface.sem_size, surface.sem_backing);
        let (max_gpu, max_size, max_backing) =
            (surface.max_gpu, surface.max_size, surface.max_backing);
        self.sem_surfs[idx] = None;
        self.unpin_and_release_backing(os, engine, sem_gpu, sem_size, sem_backing);
        if let Some(max_b) = max_backing {
            self.unpin_and_release_backing(os, engine, max_gpu, max_size, max_b);
        }
    }

    /// Frees the surfaces and orphaned aliases that [`Self::remove_gpu_except`] left without an entry.
    pub fn reap_semsurfs(&mut self, os: &mut dyn OsMemory, engine: &mut dyn Engine) {
        if !self.semsurfs_orphaned {
            return;
        }
        self.semsurfs_orphaned = false;
        // Release orphaned `sem_surfs` aliases whose class entries GPU teardown already removed
        // (including when the same handle was later reused for another object or surface instance).
        for idx in 0..self.sem_surfs.len() {
            let Some(alias) = self.sem_surfs[idx].as_ref() else {
                continue;
            };
            let (client, handle, semsurf_id) = (alias.client, alias.handle, alias.semsurf_id);
            if self
                .find(client, handle)
                .is_none_or(|e| e.kind != Kind::SemaphoreSurface || e.instance != semsurf_id)
            {
                self.release_semsurf_slot(idx, os, engine);
            }
        }
        // Remove non-callback waiters whose owning SemaphoreSurface handle was dropped by GPU
        // teardown (or reused for a different surface instance), even if an export FD keeps the
        // SemSurfEntry alive. Kernel callback waiters (`callback_fn != 0`) are intentionally
        // preserved across GPU teardown until they fire or `drop_semsurf_callback_waiters` drops
        // them (see `semsurf_poll_tests::a_close_frees_the_surfaces_that_a_gpu_teardown_left`).
        let mut orphaned = [(0u32, 0u32, 0u32); 8];
        loop {
            let mut count = 0usize;
            for w in self.semsurf_waiters.iter().flatten() {
                let key = (w.client, w.handle, w.semsurf_id);
                if w.callback_fn == 0
                    && w.handle != 0
                    && self.find(w.client, w.handle).is_none_or(|e| {
                        e.kind != Kind::SemaphoreSurface || e.instance != w.semsurf_id
                    })
                    && !orphaned[..count].contains(&key)
                {
                    if count == orphaned.len() {
                        break;
                    }
                    orphaned[count] = key;
                    count += 1;
                }
            }
            if count == 0 {
                break;
            }
            for &(c, h, sid) in &orphaned[..count] {
                let detached = |w: &SemSurfWaiter| {
                    w.callback_fn == 0 && w.client == c && w.handle == h && w.semsurf_id == sid
                };
                self.remove_semsurf_waiters(&detached, os);
            }
        }
        for idx in 0..self.semsurfs.len() {
            let Some(surface) = &mut self.semsurfs[idx] else {
                continue;
            };
            let id = surface.id;
            let export_refs = surface.export_refs;
            let names = |e: &Entry| e.kind == Kind::SemaphoreSurface && e.instance == id;
            // Preserve FD-held export references alongside remaining live class entries.
            let left = (self.entries.iter().flatten().filter(|e| names(e)).count() as u32)
                .saturating_add(export_refs);
            if left > 0 {
                surface.refcount = left;
            } else {
                self.drop_semsurf(id, os, engine);
            }
        }
    }

    /// Frees a surface without references. One that a kernel callback still waits on, of a client whose entry a GPU
    /// teardown dropped, stays for the poll and for the next [`Self::reap_semsurfs`].
    fn drop_semsurf(&mut self, id: u32, os: &mut dyn OsMemory, engine: &mut dyn Engine) {
        let calls = |w: &SemSurfWaiter| w.callback_fn != 0 && w.semsurf_id == id;
        if self.semsurf_waiters.iter().flatten().any(calls) {
            self.semsurfs_orphaned = true;
            return;
        }
        for slot in self.semsurfs.iter_mut() {
            if slot.is_some_and(|s| s.id == id) {
                *slot = None;
            }
        }
        for wslot in self.semsurf_waiters.iter_mut() {
            if wslot.is_some_and(|w| w.semsurf_id == id) {
                *wslot = None;
            }
        }
        for pin_handle in [0x8000_0000 | id, 0x9000_0000 | id] {
            if let Some(mem) = self.memory.remove(0, pin_handle) {
                self.release_backing_if_unreferenced(os, engine, mem.gpu, mem.size, mem.backing);
            }
        }
    }

    fn monitored_semsurf_backing(&self, rec: &SemSurfEntry) -> Option<(u64, memory::Object)> {
        let mem = rec
            .monitored_fence
            .then(|| self.memory.find(0, rec.sem_pin))??;
        match mem.backing {
            Backing::System { pages, .. } if pages != 0 => Some((pages, mem)),
            _ => None,
        }
    }
    fn find_monitored_semsurf_for_pages(&self, pages: u64) -> Option<SemSurfEntry> {
        self.semsurfs
            .iter()
            .flatten()
            .filter_map(|s| {
                self.monitored_semsurf_backing(s)
                    .filter(|&(p, _)| p == pages)
                    .map(|(_, mem)| (*s, mem.size))
            })
            .max_by_key(|&(_, size)| size)
            .map(|(s, _)| s)
    }
    fn monitored_threshold_surface(&self, surface: &SemSurfEntry) -> Option<SemSurfEntry> {
        match self.memory.find(0, surface.sem_pin)?.backing {
            Backing::System { pages: 0, .. } => surface.monitored_fence.then_some(*surface),
            Backing::System { pages, .. } => self.find_monitored_semsurf_for_pages(pages),
            _ => None,
        }
    }
    pub fn has_pending_semsurf_thresholds(&self) -> bool {
        self.semsurf_rescan.is_some() || !self.pending_semsurf_thresholds.is_empty()
    }
    #[cfg(test)]
    pub fn pending_semsurf_threshold_rescan_armed(&self) -> bool {
        self.semsurf_rescan.is_some()
    }
    #[cfg(test)]
    pub fn has_pending_semsurf_threshold_entry(&self, pages: u64, slot_index: u64) -> bool {
        self.pending_semsurf_thresholds
            .contains(PendingSemSurfThreshold { pages, slot_index })
    }
    #[cfg(test)]
    pub fn pending_semsurf_threshold_count(&self) -> usize {
        self.pending_semsurf_thresholds.len()
    }
    #[cfg(test)]
    pub(super) fn insert_test_monitored_semsurf(
        &mut self,
        id: u32,
        pages: u64,
        slots: u64,
    ) -> SemSurfEntry {
        let sem_pin = 0x8000_0000 | id;
        let backing = Backing::System {
            pages,
            contiguous: true,
            cache: 0,
            gpu_cacheable: true,
            kernel_mapped: true,
            shared: false,
            pte_kind: 0,
            spilled: false,
        };
        let _ = self.memory.insert(memory::Object {
            client: 0,
            handle: sem_pin,
            gpu: 1,
            size: slots * SEMSURF_STRIDE,
            backing,
            p2p: 0,
            device_read_only: false,
            duped: false,
        });
        let rec = SemSurfEntry {
            id,
            memory_id: id,
            refcount: 1,
            export_refs: 0,
            gpu: 1,
            sem_pin,
            max_pin: 0,
            same_as_sem: true,
            is_64bit: true,
            monitored_fence: true,
        };
        self.semsurfs.insert(rec).unwrap();
        rec
    }
    pub fn arm_semsurf_threshold_rescan_from(&mut self, pages: u64, slot_index: u64) {
        let start = PendingSemSurfThreshold { pages, slot_index };
        if self.semsurf_rescan.is_some_and(|c| c != start) {
            self.defer_semsurf_rescan(start);
        } else {
            self.semsurf_rescan = Some(start);
        }
    }
    fn defer_semsurf_rescan(&mut self, start: PendingSemSurfThreshold) {
        let earlier =
            |o: PendingSemSurfThreshold| (start.pages, start.slot_index) < (o.pages, o.slot_index);
        if self.semsurf_rescan_revisit.is_none_or(earlier) {
            self.semsurf_rescan_revisit = Some(start);
        }
        if self
            .semsurf_rescan_retrying_backing
            .is_some_and(|a| start.pages > a)
            && self.semsurf_rescan_revisit_next.is_none_or(earlier)
        {
            self.semsurf_rescan_revisit_next = Some(start);
        }
    }
    pub fn clear_semsurf_threshold_rescan(&mut self) {
        self.semsurf_rescan = None;
        self.semsurf_rescan_revisit = None;
        self.semsurf_rescan_revisit_next = None;
        self.semsurf_rescan_retrying_backing = None;
    }
    pub fn record_pending_semsurf_threshold(&mut self, semsurf_id: u32, slot_index: u64) {
        let Some((pages, _)) = self
            .find_semsurf(semsurf_id)
            .and_then(|rec| self.monitored_semsurf_backing(&rec))
        else {
            return;
        };
        let key = PendingSemSurfThreshold { pages, slot_index };
        if !self.pending_semsurf_thresholds.contains(key)
            && !self.pending_semsurf_thresholds.push(key)
        {
            self.arm_semsurf_threshold_rescan_from(pages, slot_index);
        }
    }
    fn monitored_semsurf_backings(&self) -> impl Iterator<Item = (u64, memory::Object)> {
        self.semsurfs
            .iter()
            .flatten()
            .filter_map(|r| self.monitored_semsurf_backing(r))
    }

    #[inline(never)]
    fn collect_monitored_semsurf_backings(&self) -> Option<DynVec<(u64, u64), A>> {
        let mut backings = DynVec::new();
        for (pages, mem) in self.monitored_semsurf_backings() {
            if !backings.try_push((pages, u64::from(mem.handle))) {
                return None;
            }
        }
        memory::heapsort_by_key(backings.as_mut_slice(), |&pair| pair);
        Some(backings)
    }
    fn next_monitored_semsurf_backing(
        &self,
        from: u64,
        ordered: Option<&[(u64, u64)]>,
    ) -> Option<(u64, memory::Object)> {
        if let Some(backings) = ordered {
            let start = backings.partition_point(|&(p, _)| p < from);
            let pages = backings.get(start)?.0;
            let best = backings[start..]
                .iter()
                .take_while(|&&(key, _)| key == pages)
                .filter_map(|&(_, h)| self.memory.find(0, h as u32))
                .max_by_key(|m| m.size)?;
            return Some((pages, best));
        }
        self.monitored_semsurf_backings()
            .filter(|&(p, _)| p >= from)
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.size.cmp(&a.1.size)))
    }
    #[inline(never)]
    fn rescan_semsurf_backing_thresholds(
        &mut self,
        mem: memory::Object,
        pages: u64,
        start_slot: u64,
        os: &mut dyn OsMemory,
        budget: &mut usize,
        ordered: bool,
    ) -> ThresholdRescanResult {
        let slots = mem.size / SEMSURF_STRIDE;
        let min_waits = ordered
            .then(|| self.collect_backing_min_waits(mem.gpu, mem.backing, slots))
            .flatten();
        let cost = if min_waits.is_some() {
            1
        } else {
            UNBUFFERED_THRESHOLD_COST
        };
        let mut mins = min_waits
            .as_ref()
            .map(|p| p.as_slice().iter().copied().peekable());
        let (mut needs_revisit, mut backing_end) = (false, slots);
        for slot_index in start_slot..slots {
            if slot_index == backing_end {
                return ThresholdRescanResult::Complete;
            }
            if *budget < cost {
                return ThresholdRescanResult::Paused(slot_index);
            }
            *budget -= cost;
            let min_wait = if let Some(pairs) = mins.as_mut() {
                while pairs.next_if(|&(idx, _)| idx < slot_index).is_some() {}
                pairs
                    .next_if(|&(idx, _)| idx == slot_index)
                    .map_or(u64::MAX, |(_, w)| w)
            } else {
                self.min_wait_val_for_backing(mem.gpu, mem.backing, slot_index)
            };
            let off = slot_index * SEMSURF_STRIDE + SEMSURF_MONITORED_FENCE_OFF;
            let st = write_semsurf_threshold(os, mem.gpu, pages, off, min_wait);
            if !needs_revisit && semsurf_threshold_needs_retry(st, min_wait) {
                needs_revisit = true;
                self.defer_semsurf_rescan(PendingSemSurfThreshold { pages, slot_index });
                if min_waits.is_none() && self.semsurf_rescan_retrying_backing != Some(pages) {
                    backing_end = slots.min(slot_index + MAX_UNBUFFERED_RESCAN_SLOTS_ON_FAILURE);
                }
            }
        }
        ThresholdRescanResult::Complete
    }
    #[inline(never)]
    fn flush_semsurf_threshold_rescan(&mut self, os: &mut dyn OsMemory, budget: &mut usize) {
        let Some(mut cursor) = self.semsurf_rescan else {
            return;
        };
        let ord = self.collect_monitored_semsurf_backings();
        while let Some((pages, mem)) =
            self.next_monitored_semsurf_backing(cursor.pages, ord.as_ref().map(|v| v.as_slice()))
        {
            let start = if pages == cursor.pages {
                cursor.slot_index
            } else {
                0
            };
            let r = self.rescan_semsurf_backing_thresholds(
                mem,
                pages,
                start,
                os,
                budget,
                ord.is_some(),
            );
            if let ThresholdRescanResult::Paused(slot_index) = r {
                self.semsurf_rescan = Some(PendingSemSurfThreshold { pages, slot_index });
                if slot_index == 0 && self.semsurf_rescan_retrying_backing.is_some() {
                    self.semsurf_rescan_retrying_backing = Some(pages);
                }
                return;
            }
            let Some(next) = pages.checked_add(1) else {
                break;
            };
            cursor = PendingSemSurfThreshold {
                pages: next,
                slot_index: 0,
            };
        }
        let next_rev = self.semsurf_rescan_revisit_next.take();
        let low_rev = self.semsurf_rescan_revisit.take();
        self.semsurf_rescan = next_rev.or(low_rev);
        self.semsurf_rescan_retrying_backing = self
            .semsurf_rescan
            .filter(|c| c.pages != 0)
            .map(|c| c.pages);
        if self.semsurf_rescan.is_some() && low_rev.is_some() && self.semsurf_rescan != low_rev {
            self.semsurf_rescan_revisit = low_rev;
        }
    }
    #[inline(never)]
    pub fn flush_pending_semsurf_thresholds(&mut self, os: &mut dyn OsMemory) {
        let mut budget = MAX_BUFFERED_RESCAN_SLOTS;
        let limit = if self.semsurf_rescan.is_some() {
            MAX_UNBUFFERED_RESCAN_SLOTS / 2
        } else {
            MAX_UNBUFFERED_RESCAN_SLOTS
        };
        self.flush_recorded_semsurf_thresholds(os, limit, &mut budget);
        self.flush_semsurf_threshold_rescan(os, &mut budget);
    }
    #[inline(never)]
    fn flush_recorded_semsurf_thresholds(
        &mut self,
        os: &mut dyn OsMemory,
        lim: usize,
        b: &mut usize,
    ) {
        for _ in 0..self.pending_semsurf_thresholds.len().min(lim) {
            let e = self.pending_semsurf_thresholds.front().unwrap();
            *b -= UNBUFFERED_THRESHOLD_COST;
            let r = self
                .find_monitored_semsurf_for_pages(e.pages)
                .map_or(Ok(()), |rec| {
                    self.update_semsurf_threshold_status(&rec, e.slot_index, os)
                });
            let retry = matches!(r, Err((st, min)) if semsurf_threshold_needs_retry(st, min));
            self.pending_semsurf_thresholds.finish_front(retry);
        }
    }
    /// Updates the threshold, scheduling transient failures and returning permanent failures.
    #[inline(never)]
    pub fn update_semsurf_threshold_or_defer(
        &mut self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> Result<(), NvStatus> {
        self.update_semsurf_threshold_or_defer_status(rec, index, os)
            .map(|_| ())
    }
    fn update_semsurf_threshold_or_defer_status(
        &mut self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> Result<bool, NvStatus> {
        let Some(target) = self.monitored_threshold_surface(rec) else {
            return Ok(false);
        };
        match self.update_semsurf_threshold_status(&target, index, os) {
            Err((st, _)) if is_transient_semsurf_status(st) => {
                self.defer_semsurf_threshold(target.id, index, os);
                Ok(true)
            }
            Err((st, _)) => Err(st),
            Ok(()) => Ok(false),
        }
    }
    #[inline(never)]
    pub fn refresh_semsurf_threshold_after_removal(
        &mut self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) {
        if let Some(target) = self.monitored_threshold_surface(rec)
            && let Err((st, min_wait)) = self.update_semsurf_threshold_status(&target, index, os)
            && semsurf_threshold_needs_retry(st, min_wait)
        {
            self.defer_semsurf_threshold(target.id, index, os);
        }
    }
    fn defer_semsurf_threshold(&mut self, semsurf_id: u32, index: u64, os: &mut dyn OsMemory) {
        self.record_pending_semsurf_threshold(semsurf_id, index);
        os.schedule_semsurf_work();
    }

    pub fn add_semsurf_waiter(&mut self, mut waiter: SemSurfWaiter) -> Result<usize, NvStatus> {
        let mut live = 0;
        let mut client_waiters = 0;
        for current in self.semsurf_waiters.iter().flatten() {
            live += 1;
            client_waiters += usize::from(current.client == waiter.client);
        }
        if client_waiters >= SEMSURF_WAITERS_PER_CLIENT {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        if waiter.callback_fn == 0 && live >= MAX_SEMSURF_WAITERS - SEMSURF_KERNEL_WAITER_RESERVE {
            return Err(status::NO_MEMORY);
        }
        let has_threshold = self
            .find_semsurf(waiter.semsurf_id)
            .is_some_and(|surface| self.monitored_threshold_surface(&surface).is_some());
        if has_threshold
            && !self
                .pending_semsurf_thresholds
                .reserve_extra(live.saturating_add(1))
        {
            return Err(status::NO_MEMORY);
        }
        waiter.order = next_semsurf_waiter_order();
        self.semsurf_waiters.insert(waiter).ok_or(status::NO_MEMORY)
    }

    pub fn register_semsurf_waiter(
        &mut self,
        rec: &SemSurfEntry,
        waiter: SemSurfWaiter,
        os: &mut dyn OsMemory,
    ) -> NvStatus {
        let slot = match self.add_semsurf_waiter(waiter) {
            Ok(slot) => slot,
            Err(st) => return st,
        };
        match self.update_semsurf_threshold_or_defer_status(rec, waiter.index, os) {
            Ok(deferred) => {
                if deferred {
                    self.semsurf_waiters[slot]
                        .as_mut()
                        .unwrap()
                        .threshold_pending = true;
                }
                status::OK
            }
            Err(st) => {
                self.semsurf_waiters[slot] = None;
                st
            }
        }
    }

    fn find_oldest_semsurf_waiter(
        &self,
        client: u32,
        semsurf_id: u32,
        index: u64,
        wait_val: u64,
        notify_handle: u64,
    ) -> Option<(u64, usize)> {
        let mut first: Option<(u64, usize)> = None;
        for (idx, slot) in self.semsurf_waiters.iter().enumerate() {
            if let Some(w) = slot {
                if w.client == client
                    && w.semsurf_id == semsurf_id
                    && w.index == index
                    && w.wait_val == wait_val
                    && w.notify_handle == notify_handle
                    && first.is_none_or(|(order, _)| w.order < order)
                {
                    first = Some((w.order, idx));
                }
            }
        }
        first
    }

    /// Returns the lowest registration `order` of a matching waiter, if any.
    pub fn oldest_semsurf_waiter_order(
        &self,
        client: u32,
        semsurf_id: u32,
        index: u64,
        wait_val: u64,
        notify_handle: u64,
    ) -> Option<u64> {
        self.find_oldest_semsurf_waiter(client, semsurf_id, index, wait_val, notify_handle)
            .map(|(order, _)| order)
    }

    /// Removes the waiter at `idx` and refreshes (or defers) its monitored-fence threshold.
    pub fn remove_semsurf_waiter_at(&mut self, idx: usize, os: &mut dyn OsMemory) {
        let Some(waiter) = self.semsurf_waiters[idx].take() else {
            return;
        };
        if let Some(rec) = self.find_semsurf(waiter.semsurf_id) {
            self.refresh_semsurf_threshold_after_removal(&rec, waiter.index, os);
        }
    }

    /// Removes the earliest waiter for the current event, or for a freed event with the same fd.
    #[inline(never)]
    pub fn remove_semsurf_waiter_for_event(
        &mut self,
        client: u32,
        handle: u32,
        index: u64,
        wait_val: u64,
        notification: (u64, Option<u64>),
        os: &mut dyn OsMemory,
    ) -> bool {
        let (notify_handle, os_record) = notification;
        let mut first = None;
        for (idx, slot) in self.semsurf_waiters.iter().enumerate() {
            let Some(w) = slot else { continue };
            if (w.client, w.handle, w.index, w.wait_val, w.notify_handle)
                != (client, handle, index, wait_val, notify_handle)
            {
                continue;
            }
            let stale = Some(w.os_record) != os_record;
            if stale
                && (os_record == Some(0)
                    || w.os_record == 0
                    || self.events.record_by_serial(client, w.os_record).is_some())
            {
                continue;
            }
            let candidate = (stale, w.order, idx);
            if first.is_none_or(|old| candidate < old) {
                first = Some(candidate);
            }
        }
        if let Some((_, _, idx)) = first {
            self.remove_semsurf_waiter_at(idx, os);
        }
        first.is_some()
    }

    /// Removes the waiter. Of several that match, the one registered first.
    pub fn remove_semsurf_waiter(
        &mut self,
        client: u32,
        semsurf_id: u32,
        index: u64,
        wait_val: u64,
        notify_handle: u64,
    ) -> bool {
        let first =
            self.find_oldest_semsurf_waiter(client, semsurf_id, index, wait_val, notify_handle);
        if let Some((_, idx)) = first {
            self.semsurf_waiters[idx] = None;
        }
        first.is_some()
    }

    /// `gpu` goes away, and nothing raises a semaphore on it any more. Performs the advances (`new_val`) of its waiters
    /// whose value was reached, also of those that only another advance reaches. Takes the waiters with a kernel callback
    /// off the table, each if `room` is true, and gives them to `queue` with whether their value was reached. If a slot
    /// cannot be read or written now (`BUSY_RETRY`), its waiters stay for the normal poll.
    ///
    /// An advance raises the value of its own slot only. So one walk over the waiters in the order of the values finds
    /// all that a chain reaches, however many waiters and surfaces there are and in whatever order they came.
    #[inline(never)]
    pub fn end_semsurf_callbacks(
        &mut self,
        gpu: u32,
        room: &dyn Fn() -> bool,
        queue: &mut dyn FnMut(FiredSemWaiter, bool),
        os: &mut dyn OsMemory,
    ) {
        fn id(surface: &Option<SemSurfEntry>) -> u32 {
            surface.map_or(u32::MAX, |s| s.id)
        }
        fn surface_of(sorted: &[Option<SemSurfEntry>], w: &SemSurfWaiter) -> Option<SemSurfEntry> {
            let at = sorted.binary_search_by_key(&w.semsurf_id, id).ok()?;
            sorted[at]
        }
        fn slot_of(sorted: &[Option<SemSurfEntry>], w: &SemSurfWaiter) -> (u32, u64) {
            let memory = surface_of(sorted, w).map_or(w.semsurf_id, |s| s.memory_id);
            (memory, w.index)
        }
        memory::heapsort_by_key(self.semsurfs.as_mut_slice(), id);
        let surfaces = self.semsurfs.as_slice();
        let slot_and_value = |w: &Option<SemSurfWaiter>| match w {
            Some(w) => (slot_of(surfaces, w), w.wait_val),
            None => ((u32::MAX, u64::MAX), u64::MAX),
        };
        memory::heapsort_large_by_key(self.semsurf_waiters.as_mut_slice(), slot_and_value);
        let mut at = 0;
        while let Some(first) = self.semsurf_waiters.get(at) {
            let slot = slot_of(self.semsurfs.as_slice(), &first);
            // the monitored threshold target for this slot (if any) and whether a waiter was taken
            let (mut monitored, mut taken) = (None, false);
            let mut busy = false;
            while let Some(w) = self.semsurf_waiters.get(at) {
                if slot_of(self.semsurfs.as_slice(), &w) != slot {
                    break;
                }
                let rec = surface_of(self.semsurfs.as_slice(), &w);
                let ended = w.gpu == gpu;
                let reached = match rec {
                    Some(rec) if ended && !busy => self.advance_semsurf_waiter(&rec, &w, os),
                    _ => Ok(false),
                };
                busy |= reached.is_err();
                if reached == Ok(true)
                    && let Some(w) = &mut self.semsurf_waiters[at]
                {
                    // done: the normal poll must not do it again if the value is lowered
                    w.new_val = 0;
                }
                let target = rec.and_then(|rec| self.monitored_threshold_surface(&rec));
                monitored = monitored.or(target);
                if ended && !busy && w.callback_fn != 0 && room() {
                    self.semsurf_waiters[at] = None;
                    taken = true;
                    queue(w.fired(0), reached == Ok(true));
                }
                at += 1;
            }
            if let Some(rec) = monitored.filter(|_| taken) {
                self.refresh_semsurf_threshold_after_removal(&rec, first.index, os);
            }
        }
    }

    /// Whether the value of `w`, a waiter on `rec`, was reached. Then performs its advance. `BUSY_RETRY` if the slot
    /// cannot be read or written now.
    fn advance_semsurf_waiter(
        &self,
        rec: &SemSurfEntry,
        w: &SemSurfWaiter,
        os: &mut dyn OsMemory,
    ) -> Result<bool, NvStatus> {
        let busy = |st: &NvStatus| *st == status::BUSY_RETRY;
        let value = match self.read_semsurf_value(rec, w.index, os) {
            Ok(value) if value >= w.wait_val => value,
            Err(st) if busy(&st) => return Err(st),
            _ => return Ok(false),
        };
        if w.new_val > value {
            let written = self.write_semsurf_value(rec, w.index, w.new_val, os);
            if let Some(st) = written.err().filter(busy) {
                return Err(st);
            }
        }
        Ok(true)
    }

    /// Drops the waiters with a kernel callback that `client` registered through its surface `handle`, or through any
    /// surface if `handle` is the client itself. A surface that is still there gets its threshold set again.
    pub fn drop_semsurf_callback_waiters(
        &mut self,
        client: u32,
        handle: u32,
        os: &mut dyn OsMemory,
    ) {
        let of_handle = |w: &SemSurfWaiter| {
            w.callback_fn != 0 && w.client == client && (w.handle == handle || handle == client)
        };
        self.remove_semsurf_waiters(&of_handle, os);
    }

    /// Takes every waiter that `gone` names off the table and cancels its callback. Then sets the threshold of each
    /// slot that lost one, once: a round takes all waiters of its 16 slots, and leaves those of others to the next.
    /// A surface without thresholds needs no second round.
    #[inline(never)]
    fn remove_semsurf_waiters(
        &mut self,
        gone: &dyn Fn(&SemSurfWaiter) -> bool,
        os: &mut dyn OsMemory,
    ) {
        loop {
            let mut dirty = [(0u32, 0u64); 16];
            let mut dirty_count = 0usize;
            let mut more = false;
            // the surface of the last waiter, and its monitored threshold target (if any)
            let mut surface = (0u32, None);
            for slot_idx in 0..self.semsurf_waiters.len() {
                let Some(w) = self.semsurf_waiters[slot_idx].filter(gone) else {
                    continue;
                };
                if w.semsurf_id != surface.0 {
                    let target = self
                        .find_semsurf(w.semsurf_id)
                        .and_then(|s| self.monitored_threshold_surface(&s))
                        .map(|t| t.id);
                    surface = (w.semsurf_id, target);
                }
                if let Some(target_id) = surface.1 {
                    let key = (target_id, w.index);
                    if !dirty[..dirty_count].contains(&key) {
                        if dirty_count == dirty.len() {
                            more = true;
                            continue;
                        }
                        dirty[dirty_count] = key;
                        dirty_count += 1;
                    }
                }
                self.semsurf_waiters[slot_idx] = None;
                if w.callback_fn != 0 && w.handle != 0 {
                    os.cancel_kernel_event(w.gpu, w.client, w.handle);
                }
            }
            for &(id, index) in &dirty[..dirty_count] {
                if let Some(rec) = self.find_semsurf(id) {
                    self.refresh_semsurf_threshold_after_removal(&rec, index, os);
                }
            }
            if !more {
                break;
            }
        }
    }

    pub fn has_semsurf_waiters(&self) -> bool {
        self.semsurf_waiters.iter().any(Option::is_some)
    }

    pub fn has_pending_semsurf_work(&self) -> bool {
        self.has_semsurf_waiters() || self.has_pending_semsurf_thresholds()
    }

    #[inline(never)]
    fn remove_semsurf_handle_waiters(
        &mut self,
        client: u32,
        handle: u32,
        semsurf_id: u32,
        os: &mut dyn OsMemory,
    ) {
        let of_handle = |w: &SemSurfWaiter| {
            w.client == client && w.handle == handle && w.semsurf_id == semsurf_id
        };
        self.remove_semsurf_waiters(&of_handle, os);
    }

    pub fn has_client_semsurf_handle(&self, client: u32, semsurf_id: u32) -> bool {
        if semsurf_id == 0 {
            return false;
        }
        self.entries.iter().flatten().any(|e| {
            e.client == client && e.kind == Kind::SemaphoreSurface && e.instance == semsurf_id
        })
    }

    #[inline(never)]
    pub fn remove_client_semsurf_waiters(
        &mut self,
        client: u32,
        semsurf_id: u32,
        os: &mut dyn OsMemory,
    ) {
        if semsurf_id == 0 {
            return;
        }
        let of_client = |w: &SemSurfWaiter| w.client == client && w.semsurf_id == semsurf_id;
        self.remove_semsurf_waiters(&of_client, os);
    }

    /// Removes one deferred native-root release identity from the retry list.
    fn clear_pending_native_root_release(&mut self, gpu: u32, space_id: u64) {
        let len = self.pending_native_root_releases.len();
        let Some(pos) = self
            .pending_native_root_releases
            .as_slice()
            .iter()
            .position(|&(g, s)| g == gpu && s == space_id)
        else {
            return;
        };
        let last = len - 1;
        if pos != last {
            let tail = self.pending_native_root_releases.as_slice()[last];
            self.pending_native_root_releases.as_mut_slice()[pos] = tail;
        }
        let _ = self.pending_native_root_releases.pop();
    }

    /// Records `(gpu, space_id)` for a later release retry (idempotent; a failed push only
    /// loses the retry, keeping the root owned until engine deactivation).
    fn defer_native_root_release(&mut self, gpu: u32, space_id: u64) {
        if space_id == 0
            || self
                .pending_native_root_releases
                .as_slice()
                .contains(&(gpu, space_id))
        {
            return;
        }
        let _ = self.pending_native_root_releases.try_push((gpu, space_id));
    }

    /// Releases the cached native root of a removed VA space once its last alias is gone and
    /// no live channel or DMA mapping still uses the root. When a channel or DMA record still
    /// references the root the identity is kept in `pending_native_root_releases` and retried
    /// after channel retirement or DMA record removal.
    #[inline(always)]
    fn release_native_space_root(
        &mut self,
        space_id: u64,
        directory: Option<PageDir>,
        gpu: u32,
        engine: &mut dyn Engine,
    ) {
        self.try_release_native_space_root(space_id, directory, gpu, engine);
    }

    #[inline(never)]
    fn try_release_native_space_root(
        &mut self,
        space_id: u64,
        directory: Option<PageDir>,
        gpu: u32,
        engine: &mut dyn Engine,
    ) {
        if space_id == 0 {
            return;
        }
        if self.space_handle_with(space_id, |_, _| true).is_some() {
            // A live alias still (or again) names this space; its own removal retries.
            self.clear_pending_native_root_release(gpu, space_id);
            return;
        }
        if let Some(dir) = directory {
            if dir.sysmem {
                self.clear_pending_native_root_release(gpu, space_id);
                return;
            }
        }
        let root = directory
            .map(|dir| dir.address)
            .or_else(|| engine.native_space_pdb_cached(gpu, space_id));
        let Some(root) = root else {
            // No cached root for this identity (never mapped, or already released). An
            // engine without a native root cache (for example a quiesced teardown) cannot
            // prove the root is gone, so the retry entry is kept for a real engine.
            if engine.has_engine() {
                self.clear_pending_native_root_release(gpu, space_id);
            }
            return;
        };
        if self.channels.root_in_use(gpu, root, false) {
            self.defer_native_root_release(gpu, space_id);
            return;
        }
        // Any live DMA record in this address space (live map, pending cleanup, or
        // mem-mapper recovery) still passes the saved root to the page-table walker on
        // unmap, so the root must stay cached until every matching record retires.
        if self
            .dma_maps
            .iter()
            .flatten()
            .any(|rec| dma_record_matches_space(rec, gpu, root, space_id))
        {
            self.defer_native_root_release(gpu, space_id);
            return;
        }
        engine.release_native_space_pdb(gpu, space_id);
        if engine.native_space_pdb_cached(gpu, space_id).is_some() {
            // The engine kept the root (for example an unconfirmed page-table tree
            // retirement); retry again after the next retire event.
            self.defer_native_root_release(gpu, space_id);
        } else {
            self.clear_pending_native_root_release(gpu, space_id);
        }
    }

    /// Retries deferred native-root releases after a channel retirement or DMA record
    /// removal. Entries that are still referenced stay queued; entries whose root is gone
    /// are dropped without calling the engine.
    #[inline(never)]
    pub fn retry_pending_native_root_releases(&mut self, engine: &mut dyn Engine) {
        if self.pending_native_root_releases.is_empty() {
            return;
        }
        let mut idx = 0usize;
        while idx < self.pending_native_root_releases.len() {
            let before = self.pending_native_root_releases.len();
            let Some(&(gpu, space_id)) = self.pending_native_root_releases.as_slice().get(idx)
            else {
                break;
            };
            self.try_release_native_space_root(space_id, None, gpu, engine);
            if self.pending_native_root_releases.len() == before {
                idx += 1;
            }
            // A removal swap-moves the tail entry into `idx`; revisit it instead of
            // skipping it.
        }
    }

    fn space_slot(&self, client: u32, handle: u32) -> Option<usize> {
        if handle == 0 || self.spaces_live == 0 {
            return None;
        }
        if self.space_index.is_active() {
            return self.space_index.find(client, handle, |slot| {
                self.spaces[slot]
                    .is_some_and(|entry| entry.client == client && entry.handle == handle)
            });
        }
        self.spaces.iter().position(|slot| {
            slot.is_some_and(|entry| entry.client == client && entry.handle == handle)
        })
    }

    fn find_space_entry(&self, client: u32, handle: u32) -> Option<SpaceEntry> {
        let slot = self.space_slot(client, handle)?;
        self.spaces[slot]
    }

    fn insert_space_entry(&mut self, entry: SpaceEntry) -> Result<(), NvStatus> {
        let slot = self
            .spaces
            .alloc_slot()
            .ok_or(status::INSUFFICIENT_RESOURCES)?;
        self.spaces[slot] = Some(entry);
        self.space_index.insert(entry.client, entry.handle, slot);
        self.spaces_live += 1;
        Ok(())
    }

    fn clear_space_slot(&mut self, slot: usize) -> Option<SpaceEntry> {
        let removed = self.spaces.clear_slot(slot)?;
        self.space_index
            .remove(removed.client, removed.handle, slot);
        self.spaces_live = self.spaces_live.saturating_sub(1);
        Some(removed)
    }

    fn flush_unstamped_virtual_roots(&mut self, fallback_client_device: Option<(u32, Entry)>) {
        if !self.memory.has_unstamped_virtuals() {
            return;
        }
        let Self {
            memory,
            spaces,
            space_index,
            spaces_live,
            entries,
            entry_index,
            device_by_client_index,
            devices_live,
            ..
        } = self;
        memory.drain_unstamped_virtual_roots(|c, h, g, s| {
            resolve_hw_root_in(
                spaces,
                space_index,
                *spaces_live,
                entries,
                entry_index,
                device_by_client_index,
                *devices_live,
                c,
                h,
                g,
                s,
                fallback_client_device,
            )
        });
    }

    fn refresh_virtual_roots_for_space(&mut self, gpu: u32, space_id: u64) {
        if space_id == 0 {
            return;
        }
        let Self {
            memory,
            spaces,
            space_index,
            spaces_live,
            entries,
            entry_index,
            device_by_client_index,
            devices_live,
            ..
        } = self;
        if gpu != 0 {
            memory.refresh_virtual_roots_for_space(gpu, space_id, |c, h, g, s| {
                resolve_hw_root_in(
                    spaces,
                    space_index,
                    *spaces_live,
                    entries,
                    entry_index,
                    device_by_client_index,
                    *devices_live,
                    c,
                    h,
                    g,
                    s,
                    None,
                )
            });
        } else {
            memory.refresh_virtual_roots_for_space_any_gpu(space_id, |c, h, g, s| {
                resolve_hw_root_in(
                    spaces,
                    space_index,
                    *spaces_live,
                    entries,
                    entry_index,
                    device_by_client_index,
                    *devices_live,
                    c,
                    h,
                    g,
                    s,
                    None,
                )
            });
        }
    }

    fn refresh_virtual_roots_for_client(&mut self, client: u32) {
        if client == 0 {
            return;
        }
        let Self {
            memory,
            spaces,
            space_index,
            spaces_live,
            entries,
            entry_index,
            device_by_client_index,
            devices_live,
            ..
        } = self;
        memory.refresh_virtual_roots_for_client(client, |c, h, g, s| {
            resolve_hw_root_in(
                spaces,
                space_index,
                *spaces_live,
                entries,
                entry_index,
                device_by_client_index,
                *devices_live,
                c,
                h,
                g,
                s,
                None,
            )
        });
    }

    /// Allocates a dynamic DMA VA range checking reservations across all handles sharing the
    /// same hardware root / `space_id` as well as all live and pending-cleanup `dma_maps` records
    /// on the same `(gpu, space_pdb, space_id)` root (aligning with [`Self::reserve_dma_map`]).
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn alloc_dma_va(
        &mut self,
        client: u32,
        space: u32,
        dma: u32,
        memory: u32,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        size: u64,
        mapped_size: u64,
        shared_gpu: Option<(u32, u64)>,
    ) -> Option<(u64, usize)> {
        #[cfg(test)]
        {
            self.alloc_dma_va_calls += 1;
        }
        let space_entry = self.find_space_entry(client, space);
        let target_explicit_new =
            space_entry.is_some_and(|e| matches!(e.space, Constructed::New(_)));
        let target_space_id = if space_id != 0 {
            Some(space_id)
        } else if let Some(e) = space_entry {
            Some(e.space_id)
        } else {
            self.ancestor_device(client, dma)
                .and_then(|e| {
                    (e.gpu_id == gpu && e.default_space_id != 0).then_some(e.default_space_id)
                })
                .or_else(|| {
                    self.shared_device_with_default_space(client, gpu)
                        .map(|e| e.default_space_id)
                })
        };
        let t_sid = target_space_id.unwrap_or(0);
        let hw_space = if target_explicit_new && space_pdb == 0 {
            None
        } else {
            Some((gpu, space_pdb, t_sid))
        };
        self.flush_unstamped_virtual_roots(None);
        if shared_gpu.is_none()
            && target_space_id.is_some()
            && self.memory.can_use_virt_root_index()
        {
            let Self {
                memory: mem_table,
                dma_maps,
                dma_maps_live,
                dma_maps_by_sid,
                dma_maps_sid_live,
                dma_maps_by_pdb,
                dma_maps_pdb_live,
                dma_maps_by_dma,
                dma_maps_dma_live,
                dma_maps_nosid_pdb_live,
                ..
            } = self;
            return mem_table.alloc_dma_va_indexed(
                client,
                space,
                dma,
                memory,
                size,
                mapped_size,
                gpu,
                target_explicit_new,
                space_pdb,
                t_sid,
                |push| {
                    push_matching_dma_maps_in(
                        dma_maps,
                        *dma_maps_live,
                        dma_maps_by_sid,
                        *dma_maps_sid_live,
                        dma_maps_by_pdb,
                        *dma_maps_pdb_live,
                        dma_maps_by_dma,
                        *dma_maps_dma_live,
                        *dma_maps_nosid_pdb_live,
                        hw_space.is_some(),
                        gpu,
                        space_pdb,
                        t_sid,
                        Some((client, dma)),
                        push,
                    )
                },
            );
        }
        self.alloc_dma_va_fallback(
            client,
            space,
            dma,
            memory,
            gpu,
            target_explicit_new,
            space_pdb,
            target_space_id,
            t_sid,
            shared_gpu,
            hw_space,
            size,
            mapped_size,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn alloc_dma_va_fallback(
        &mut self,
        client: u32,
        space: u32,
        dma: u32,
        memory: u32,
        gpu: u32,
        target_explicit_new: bool,
        space_pdb: u64,
        target_space_id: Option<u64>,
        t_sid: u64,
        shared_gpu: Option<(u32, u64)>,
        hw_space: Option<(u32, u64, u64)>,
        size: u64,
        mapped_size: u64,
    ) -> Option<(u64, usize)> {
        let Self {
            memory: mem_table,
            spaces,
            space_index,
            spaces_live,
            entries,
            entry_index,
            device_by_client_index,
            devices_live,
            dma_maps,
            dma_maps_live,
            dma_maps_by_sid,
            dma_maps_sid_live,
            dma_maps_by_pdb,
            dma_maps_pdb_live,
            dma_maps_by_dma,
            dma_maps_dma_live,
            dma_maps_nosid_pdb_live,
            ..
        } = self;
        mem_table.alloc_dma_va_in_space_with_extra(
            client,
            space,
            dma,
            memory,
            size,
            mapped_size,
            shared_gpu,
            hw_space,
            |c, h, obj_gpu, s| {
                if c == 0 {
                    return false;
                }
                if target_space_id.is_none() && s == 0 {
                    return c == client && (obj_gpu == 0 || obj_gpu == gpu);
                }
                if let Some((o_gpu, o_explicit_new, o_pdb, o_sid)) = resolve_hw_root_in(
                    spaces,
                    space_index,
                    *spaces_live,
                    entries,
                    entry_index,
                    device_by_client_index,
                    *devices_live,
                    c,
                    h,
                    obj_gpu,
                    s,
                    None,
                ) {
                    hw_root_matches(
                        o_gpu,
                        o_explicit_new,
                        o_pdb,
                        o_sid,
                        gpu,
                        target_explicit_new,
                        space_pdb,
                        t_sid,
                    )
                } else {
                    false
                }
            },
            |push| {
                push_matching_dma_maps_in(
                    dma_maps,
                    *dma_maps_live,
                    dma_maps_by_sid,
                    *dma_maps_sid_live,
                    dma_maps_by_pdb,
                    *dma_maps_pdb_live,
                    dma_maps_by_dma,
                    *dma_maps_dma_live,
                    *dma_maps_nosid_pdb_live,
                    hw_space.is_some(),
                    gpu,
                    space_pdb,
                    t_sid,
                    Some((client, dma)),
                    push,
                )
            },
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn virtual_alloc_indexed(
        &mut self,
        reply: &mut [u8],
        heap: &memory::Heap,
        gsp_reserved: Option<memory::Extent>,
        kernel_ctx_reserved: Option<memory::Extent>,
        turing_plus: bool,
        geom: memory::PageGeometry,
        gpu_id: u32,
        target_explicit_new: bool,
        target_space_pdb: u64,
        target_space_id: u64,
        include_dma_maps: bool,
    ) -> Result<Option<memory::Extent>, NvStatus> {
        let Self {
            memory,
            dma_maps,
            dma_maps_live,
            dma_maps_by_sid,
            dma_maps_sid_live,
            dma_maps_by_pdb,
            dma_maps_pdb_live,
            dma_maps_by_dma,
            dma_maps_dma_live,
            dma_maps_nosid_pdb_live,
            ..
        } = self;
        memory.virtual_alloc_reserved_indexed_for_geom(
            reply,
            heap,
            gsp_reserved,
            kernel_ctx_reserved,
            turing_plus,
            geom,
            gpu_id,
            target_explicit_new,
            target_space_pdb,
            target_space_id,
            Some(include_dma_maps),
            |push| {
                if !include_dma_maps {
                    return true;
                }
                push_matching_dma_maps_in(
                    dma_maps,
                    *dma_maps_live,
                    dma_maps_by_sid,
                    *dma_maps_sid_live,
                    dma_maps_by_pdb,
                    *dma_maps_pdb_live,
                    dma_maps_by_dma,
                    *dma_maps_dma_live,
                    *dma_maps_nosid_pdb_live,
                    true,
                    gpu_id,
                    target_space_pdb,
                    target_space_id,
                    None,
                    push,
                )
            },
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn virtual_alloc_fallback(
        &mut self,
        client: u32,
        device: Entry,
        reply: &mut [u8],
        heap: &memory::Heap,
        gsp_reserved: Option<memory::Extent>,
        kernel_ctx_reserved: Option<memory::Extent>,
        turing_plus: bool,
        geom: memory::PageGeometry,
        target_explicit_new: bool,
        target_space_pdb: u64,
        target_space_id: u64,
        target_hw_space: Option<(u32, u64, u64)>,
    ) -> Result<Option<memory::Extent>, NvStatus> {
        let Self {
            memory,
            spaces,
            space_index,
            spaces_live,
            entries,
            entry_index,
            device_by_client_index,
            devices_live,
            dma_maps,
            dma_maps_live,
            dma_maps_by_sid,
            dma_maps_sid_live,
            dma_maps_by_pdb,
            dma_maps_pdb_live,
            dma_maps_by_dma,
            dma_maps_dma_live,
            dma_maps_nosid_pdb_live,
            ..
        } = self;
        memory.virtual_alloc_reserved_matching_with_pending_for_geom(
            reply,
            heap,
            gsp_reserved,
            kernel_ctx_reserved,
            turing_plus,
            geom,
            target_hw_space,
            |obj_client, obj_handle, obj_gpu, owner| {
                if obj_client == 0 || (obj_gpu != 0 && obj_gpu != device.gpu_id) {
                    return false;
                }
                let Some((o_gpu, o_explicit_new, o_pdb, o_sid)) = resolve_hw_root_in(
                    spaces,
                    space_index,
                    *spaces_live,
                    entries,
                    entry_index,
                    device_by_client_index,
                    *devices_live,
                    obj_client,
                    obj_handle,
                    obj_gpu,
                    owner,
                    Some((client, device)),
                ) else {
                    return false;
                };
                hw_root_matches(
                    o_gpu,
                    o_explicit_new,
                    o_pdb,
                    o_sid,
                    device.gpu_id,
                    target_explicit_new,
                    target_space_pdb,
                    target_space_id,
                )
            },
            |push| {
                // Unbound explicit VA spaces (`target_explicit_new && target_space_pdb == 0`) do
                // not share the native default root (`space_pdb == 0`); skip native `dma_maps`
                // records so occupancy agrees with `hw_root_matches`.
                if target_hw_space.is_none() {
                    return true;
                }
                push_matching_dma_maps_in(
                    dma_maps,
                    *dma_maps_live,
                    dma_maps_by_sid,
                    *dma_maps_sid_live,
                    dma_maps_by_pdb,
                    *dma_maps_pdb_live,
                    dma_maps_by_dma,
                    *dma_maps_dma_live,
                    *dma_maps_nosid_pdb_live,
                    true,
                    device.gpu_id,
                    target_space_pdb,
                    target_space_id,
                    None,
                    push,
                )
            },
        )
    }

    /// Returns the number of `SEMSURF_STRIDE`-byte (32 B) slots in `rec`, matching
    /// `semsurfConstruct_IMPL` (`0x26a587` / `0x26a643`).
    pub fn semsurf_slot_count(&self, rec: &SemSurfEntry) -> Option<u64> {
        let sem_mem = self.memory.find(0, rec.sem_pin)?;
        let mut slots = sem_mem.size / SEMSURF_STRIDE;
        if !rec.is_64bit && !rec.same_as_sem && rec.max_pin != 0 {
            let max_mem = self.memory.find(0, rec.max_pin)?;
            slots = slots.min(max_mem.size / SEMSURF_STRIDE);
        }
        Some(slots)
    }

    /// Reads slot `index` of `rec` using the exact 580.178.04 `_semsurfGetValue` (`0x269700`)
    /// algorithm: 64-bit load in 64-bit mode (`is_64bit || no maxSubmitted`), or 32-bit semaphore
    /// combined with 64-bit `maxSubmitted` at `+0x18` in 32-bit mode. Preserves `BUSY_RETRY` on
    /// transient pending-DMA-unmap refusal and maps invalid backing/other read failures to
    /// `INVALID_STATE`.
    #[inline(never)]
    pub fn read_semsurf_value(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> Result<u64, NvStatus> {
        Self::read_semsurf_value_in(&self.memory, rec, index, os)
    }

    #[inline]
    fn map_semsurf_io_err(st: NvStatus) -> NvStatus {
        if is_transient_semsurf_status(st) {
            st
        } else {
            status::INVALID_STATE
        }
    }

    #[inline(never)]
    fn read_semsurf_value_in(
        memory: &memory::Table<A>,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> Result<u64, NvStatus> {
        let off = index
            .checked_mul(SEMSURF_STRIDE)
            .ok_or(status::INVALID_STATE)?;
        let sem_mem = memory.find(0, rec.sem_pin).ok_or(status::INVALID_STATE)?;
        let memory::Backing::System {
            pages: sem_pages, ..
        } = sem_mem.backing
        else {
            return Err(status::INVALID_STATE);
        };
        if off
            .checked_add(SEMSURF_STRIDE)
            .is_none_or(|end| end > sem_mem.size)
        {
            return Err(status::INVALID_STATE);
        }
        if semsurf_uses_64bit_slot(rec.is_64bit, rec.same_as_sem, rec.max_pin != 0) {
            return os
                .kernel_read_u64_status(sem_mem.gpu, sem_pages, off)
                .map_err(Self::map_semsurf_io_err);
        }
        let sem32 = os
            .kernel_read_u32_status(sem_mem.gpu, sem_pages, off)
            .map_err(Self::map_semsurf_io_err)?;
        let (max_gpu, max_pages) = if rec.same_as_sem {
            (sem_mem.gpu, sem_pages)
        } else {
            let max_mem = memory.find(0, rec.max_pin).ok_or(status::INVALID_STATE)?;
            let memory::Backing::System { pages, .. } = max_mem.backing else {
                return Err(status::INVALID_STATE);
            };
            if off
                .checked_add(SEMSURF_STRIDE)
                .is_none_or(|end| end > max_mem.size)
            {
                return Err(status::INVALID_STATE);
            }
            (max_mem.gpu, pages)
        };
        let max_sub = os
            .kernel_read_u64_status(max_gpu, max_pages, off + SEMSURF_MAX_SUBMITTED_OFF)
            .map_err(Self::map_semsurf_io_err)?;
        Ok(reconstruct_split_64(max_sub, sem32))
    }

    /// Writes `val` to slot `index` of `rec` using the exact 580.178.04 `_semsurfSetValue`
    /// (`0x2697e0`) algorithm: 64-bit store in 64-bit mode, or updating `maxSubmitted` at `+0x18`
    /// (`if val > max_sub`) before writing the 32-bit payload at `+0x00` in 32-bit mode.
    /// Preserves `BUSY_RETRY` on transient pending-DMA-unmap refusal and maps invalid backing or
    /// permanent I/O errors to `INVALID_STATE`.
    #[inline(never)]
    pub fn write_semsurf_value(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        val: u64,
        os: &mut dyn OsMemory,
    ) -> Result<(), NvStatus> {
        Self::write_semsurf_value_in(&self.memory, rec, index, val, os)
    }

    #[inline(never)]
    fn write_semsurf_value_in(
        memory: &memory::Table<A>,
        rec: &SemSurfEntry,
        index: u64,
        val: u64,
        os: &mut dyn OsMemory,
    ) -> Result<(), NvStatus> {
        let off = index
            .checked_mul(SEMSURF_STRIDE)
            .ok_or(status::INVALID_STATE)?;
        let sem_mem = memory.find(0, rec.sem_pin).ok_or(status::INVALID_STATE)?;
        let memory::Backing::System {
            pages: sem_pages, ..
        } = sem_mem.backing
        else {
            return Err(status::INVALID_STATE);
        };
        if off
            .checked_add(SEMSURF_STRIDE)
            .is_none_or(|end| end > sem_mem.size)
        {
            return Err(status::INVALID_STATE);
        }
        if semsurf_uses_64bit_slot(rec.is_64bit, rec.same_as_sem, rec.max_pin != 0) {
            let st = os.kernel_write(sem_mem.gpu, sem_pages, off, &val.to_le_bytes());
            return if st == status::OK {
                Ok(())
            } else {
                Err(Self::map_semsurf_io_err(st))
            };
        }
        let (max_gpu, max_pages) = if rec.same_as_sem {
            (sem_mem.gpu, sem_pages)
        } else {
            let max_mem = memory.find(0, rec.max_pin).ok_or(status::INVALID_STATE)?;
            let memory::Backing::System { pages, .. } = max_mem.backing else {
                return Err(status::INVALID_STATE);
            };
            if off
                .checked_add(SEMSURF_STRIDE)
                .is_none_or(|end| end > max_mem.size)
            {
                return Err(status::INVALID_STATE);
            }
            (max_mem.gpu, pages)
        };
        let max_sub = os
            .kernel_read_u64_status(max_gpu, max_pages, off + SEMSURF_MAX_SUBMITTED_OFF)
            .map_err(Self::map_semsurf_io_err)?;
        let updated_max = val > max_sub;
        if updated_max {
            let st = os.kernel_write(
                max_gpu,
                max_pages,
                off + SEMSURF_MAX_SUBMITTED_OFF,
                &val.to_le_bytes(),
            );
            if st != status::OK {
                return Err(Self::map_semsurf_io_err(st));
            }
        }
        let st = os.kernel_write(sem_mem.gpu, sem_pages, off, &(val as u32).to_le_bytes());
        if st != status::OK {
            if updated_max {
                let _ = os.kernel_write(
                    max_gpu,
                    max_pages,
                    off + SEMSURF_MAX_SUBMITTED_OFF,
                    &max_sub.to_le_bytes(),
                );
            }
            return Err(Self::map_semsurf_io_err(st));
        }
        Ok(())
    }

    fn semsurf_threshold_backing(
        mem: &memory::Table<A>,
        rec: &SemSurfEntry,
        index: u64,
    ) -> Option<(u32, memory::OsToken, u64)> {
        let off = index
            .checked_mul(SEMSURF_STRIDE)?
            .checked_add(SEMSURF_MONITORED_FENCE_OFF)?;
        let sem_mem = mem.find(0, rec.sem_pin)?;
        let memory::Backing::System { pages, .. } = sem_mem.backing else {
            return None;
        };
        if off.checked_add(8)? > sem_mem.size {
            return None;
        }
        Some((sem_mem.gpu, pages, off))
    }

    fn waiter_shares_backing(&self, w: &SemSurfWaiter, gpu: u32, backing: Backing) -> bool {
        self.find_semsurf(w.semsurf_id)
            .and_then(|rec| self.memory.find(0, rec.sem_pin))
            .is_some_and(|mem| memory::backing_shares_resource(mem.gpu, mem.backing, gpu, backing))
    }
    /// Collects `(slot_index, wait_val)` pairs for live waiters sharing `(gpu, backing)`, sorted ascending.
    #[inline(never)]
    pub fn collect_backing_min_waits(
        &self,
        gpu: u32,
        backing: Backing,
        slots: u64,
    ) -> Option<DynVec<(u64, u64), A>> {
        let mut pairs: DynVec<(u64, u64), A> = DynVec::new();
        for w in self.semsurf_waiters.iter().flatten() {
            if w.index < slots
                && self.waiter_shares_backing(w, gpu, backing)
                && !pairs.try_push((w.index, w.wait_val))
            {
                return None;
            }
        }
        memory::heapsort_by_key(pairs.as_mut_slice(), |&pair| pair);
        Some(pairs)
    }
    /// Minimum pending `wait_val` across live waiters at `index` sharing `(gpu, backing)`, or `u64::MAX`.
    #[inline(never)]
    pub fn min_wait_val_for_backing(&self, gpu: u32, backing: Backing, index: u64) -> u64 {
        self.semsurf_waiters
            .iter()
            .flatten()
            .filter(|w| w.index == index && self.waiter_shares_backing(w, gpu, backing))
            .map(|w| w.wait_val)
            .min()
            .unwrap_or(u64::MAX)
    }
    #[inline(never)]
    fn update_semsurf_threshold_status(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> Result<(), (NvStatus, u64)> {
        let Some((gpu, pages, off)) = Self::semsurf_threshold_backing(&self.memory, rec, index)
        else {
            return Ok(());
        };
        let Some(sem_mem) = self.memory.find(0, rec.sem_pin) else {
            return Ok(());
        };
        let min_wait = if pages == 0 {
            self.semsurf_waiters
                .iter()
                .flatten()
                .filter(|w| w.semsurf_id == rec.id && w.index == index)
                .map(|w| w.wait_val)
                .min()
                .unwrap_or(u64::MAX)
        } else {
            self.min_wait_val_for_backing(gpu, sem_mem.backing, index)
        };
        let st = write_semsurf_threshold(os, gpu, pages, off, min_wait);
        if st == status::OK {
            Ok(())
        } else {
            Err((st, min_wait))
        }
    }

    /// Updates `monitoredFenceThreshold` to the minimum pending wait for the slot.
    #[inline(never)]
    pub fn update_semsurf_threshold(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        os: &mut dyn OsMemory,
    ) -> NvStatus {
        let Some(target) = self.monitored_threshold_surface(rec) else {
            return status::OK;
        };
        match self.update_semsurf_threshold_status(&target, index, os) {
            Ok(()) => status::OK,
            Err((st, _)) => st,
        }
    }

    /// Arms the non-stall interrupt for a monitored-fence wait on Ampere+.
    #[inline(never)]
    pub fn lower_semsurf_threshold(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        wait_val: u64,
        os: &mut dyn OsMemory,
    ) -> NvStatus {
        Self::lower_semsurf_threshold_in(&self.memory, rec, index, wait_val, os)
    }

    fn lower_semsurf_threshold_in(
        mem: &memory::Table<A>,
        rec: &SemSurfEntry,
        index: u64,
        wait_val: u64,
        os: &mut dyn OsMemory,
    ) -> NvStatus {
        if !rec.monitored_fence {
            return status::OK;
        }
        let Some((gpu, pages, off)) = Self::semsurf_threshold_backing(mem, rec, index) else {
            return status::INVALID_STATE;
        };
        match os.kernel_read_u64_status(gpu, pages, off) {
            Ok(cur) if wait_val < cur => os.kernel_write(gpu, pages, off, &wait_val.to_le_bytes()),
            Ok(_) => status::OK,
            Err(st) => st,
        }
    }

    /// Resolves the monitored threshold target for `(rec, index)` if not already recorded in
    /// `dirty_slots[..dirty_count]`. Returns `Err(())` when `dirty_slots` is full.
    fn prepare_dirty_semsurf_threshold(
        &self,
        rec: &SemSurfEntry,
        index: u64,
        dirty_slots: &[(u32, u64)],
        dirty_count: usize,
    ) -> Result<Option<(u32, u64)>, ()> {
        let dirty = self
            .monitored_threshold_surface(rec)
            .map(|target| (target.id, index))
            .filter(|key| !dirty_slots[..dirty_count].contains(key));
        if dirty.is_some() && dirty_count == dirty_slots.len() {
            Err(())
        } else {
            Ok(dirty)
        }
    }

    fn flush_dirty_semsurf_thresholds(
        &mut self,
        dirty_slots: &[(u32, u64)],
        os: &mut dyn OsMemory,
    ) {
        for &(sid, idx) in dirty_slots {
            if let Some(rec) = self.find_semsurf(sid) {
                self.refresh_semsurf_threshold_after_removal(&rec, idx, os);
            }
        }
    }

    /// Polls registered `NV_SEMAPHORE_SURFACE` waiters whose backing slot value has reached
    /// `wait_val`, matching 580.178.04 `_semsurfEventCallback` + `_semsurfNotifyCompleted`.
    /// For each satisfied waiter: removes the waiter, writes `new_val` when non-zero (`> cur`),
    /// updates monitored-fence threshold, and emits up to `out.len()` notification records.
    /// Returns `(emitted, wrote_new)` where `wrote_new` is `true` if any RM waiter wrote
    /// `new_val` to backing memory (even silently without a notification).
    /// Loops up to 4 chained passes so an auto-update can immediately satisfy another waiter
    /// on the same slot. Waiters that hit transient `BUSY_RETRY` on read/write remain pending
    /// for a subsequent retry pass.
    #[inline(never)]
    pub fn poll_semsurf_waiters_with_writes(
        &mut self,
        gpu_filter: Option<u32>,
        os: &mut dyn OsMemory,
        out: &mut [FiredSemWaiter],
    ) -> (usize, bool) {
        let mut emitted = 0usize;
        let mut any_wrote_new = false;
        let mut chain_passes = 0u32;
        loop {
            let mut wrote_new = false;
            let mut dirty_overflow = false;
            let mut dirty_slots = [(0u32, 0u64); 16];
            let mut dirty_count = 0usize;
            for slot_idx in 0..self.semsurf_waiters.len() {
                if emitted >= out.len() {
                    break;
                }
                let Some(w) = self.semsurf_waiters[slot_idx] else {
                    continue;
                };
                if gpu_filter.is_some_and(|g| g != w.gpu) {
                    continue;
                }
                let Some(rec) = self
                    .semsurfs
                    .iter()
                    .flatten()
                    .find(|s| s.id == w.semsurf_id)
                    .copied()
                else {
                    self.semsurf_waiters[slot_idx] = None;
                    continue;
                };
                let Ok(cur) = Self::read_semsurf_value_in(&self.memory, &rec, w.index, os) else {
                    continue;
                };
                if cur < w.wait_val {
                    if w.threshold_pending
                        && Self::lower_semsurf_threshold_in(
                            &self.memory,
                            &rec,
                            w.index,
                            w.wait_val,
                            os,
                        ) == status::OK
                    {
                        self.semsurf_waiters[slot_idx]
                            .as_mut()
                            .unwrap()
                            .threshold_pending = false;
                    }
                    continue;
                }
                let Ok(dirty) =
                    self.prepare_dirty_semsurf_threshold(&rec, w.index, &dirty_slots, dirty_count)
                else {
                    dirty_overflow = true;
                    break;
                };
                if w.new_val != 0 && w.new_val > cur {
                    if Self::write_semsurf_value_in(&self.memory, &rec, w.index, w.new_val, os)
                        .is_err()
                    {
                        continue;
                    }
                    wrote_new = true;
                    any_wrote_new = true;
                }
                self.semsurf_waiters[slot_idx] = None;
                if let Some(key) = dirty {
                    dirty_slots[dirty_count] = key;
                    dirty_count += 1;
                }
                let os_file = if w.os_record != 0 {
                    self.events
                        .os
                        .iter()
                        .flatten()
                        .find(|o| o.serial == w.os_record)
                        .map_or(0, |o| o.file)
                } else {
                    0
                };
                if w.callback_fn != 0 || os_file != 0 {
                    out[emitted] = w.fired(os_file);
                    emitted += 1;
                }
            }
            self.flush_dirty_semsurf_thresholds(&dirty_slots[..dirty_count], os);
            if emitted >= out.len() {
                break;
            }
            if dirty_overflow {
                continue;
            }
            chain_passes += 1;
            if !wrote_new || chain_passes >= 4 {
                break;
            }
        }
        (emitted, any_wrote_new)
    }

    pub fn poll_semsurf_waiters(
        &mut self,
        gpu_filter: Option<u32>,
        os: &mut dyn OsMemory,
        out: &mut [FiredSemWaiter],
    ) -> usize {
        self.poll_semsurf_waiters_with_writes(gpu_filter, os, out).0
    }

    fn semsurf_shares_backing(&self, a: &SemSurfEntry, b: &SemSurfEntry) -> bool {
        a.id == b.id
            || self
                .memory
                .find(0, a.sem_pin)
                .zip(self.memory.find(0, b.sem_pin))
                .is_some_and(|(ma, mb)| {
                    memory::backing_shares_resource(ma.gpu, ma.backing, mb.gpu, mb.backing)
                })
    }

    fn semsurf_shares_value_interpretation(&self, a: &SemSurfEntry, b: &SemSurfEntry) -> bool {
        if !self.semsurf_shares_backing(a, b) {
            return false;
        }
        let wide_a = semsurf_uses_64bit_slot(a.is_64bit, a.same_as_sem, a.max_pin != 0);
        let wide_b = semsurf_uses_64bit_slot(b.is_64bit, b.same_as_sem, b.max_pin != 0);
        if wide_a != wide_b {
            return false;
        }
        if wide_a {
            return true;
        }
        let pin_a = if a.same_as_sem { a.sem_pin } else { a.max_pin };
        let pin_b = if b.same_as_sem { b.sem_pin } else { b.max_pin };
        self.memory
            .find(0, pin_a)
            .zip(self.memory.find(0, pin_b))
            .is_some_and(|(ma, mb)| {
                memory::backing_shares_resource(ma.gpu, ma.backing, mb.gpu, mb.backing)
            })
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn poll_semsurf_group_at_anchor<R>(
        &mut self,
        anchor_idx: usize,
        gpu_filter: Option<u32>,
        os: &mut dyn OsMemory,
        capacity: usize,
        emitted: &mut usize,
        wrote_new: &mut bool,
        dirty_overflow: &mut bool,
        dirty_slots: &mut [(u32, u64); 16],
        dirty_count: &mut usize,
        visited_mask: &mut SemSurfWaiterMask,
        reserve_callback: &mut impl FnMut(u32) -> Option<R>,
        emit: &mut impl FnMut(usize, FiredSemWaiter, Option<R>),
    ) {
        let total = self.semsurf_waiters.len();
        let Some((anchor_semsurf_id, anchor_index, anchor_gpu)) = self.semsurf_waiters[anchor_idx]
            .as_ref()
            .map(|w| (w.semsurf_id, w.index, w.gpu))
        else {
            return;
        };
        if gpu_filter.is_some_and(|gpu| gpu != anchor_gpu) {
            return;
        }
        let Some(anchor_rec) = self.find_semsurf(anchor_semsurf_id) else {
            self.semsurf_waiters[anchor_idx] = None;
            return;
        };
        let mut group_mask: SemSurfWaiterMask = [0; MAX_SEMSURF_WAITERS.div_ceil(64)];
        waiter_mask_insert(&mut group_mask, anchor_idx);
        for slot_idx in (anchor_idx + 1)..total {
            if waiter_mask_contains(visited_mask, slot_idx) {
                continue;
            }
            let Some((w_index, w_semsurf_id, w_gpu)) = self.semsurf_waiters[slot_idx]
                .as_ref()
                .map(|w| (w.index, w.semsurf_id, w.gpu))
            else {
                continue;
            };
            if w_index != anchor_index || gpu_filter.is_some_and(|gpu| gpu != w_gpu) {
                continue;
            }
            let Some(rec) = self.find_semsurf(w_semsurf_id) else {
                self.semsurf_waiters[slot_idx] = None;
                waiter_mask_insert(visited_mask, slot_idx);
                continue;
            };
            if !self.semsurf_shares_value_interpretation(&rec, &anchor_rec) {
                continue;
            }
            waiter_mask_insert(visited_mask, slot_idx);
            waiter_mask_insert(&mut group_mask, slot_idx);
        }
        // Try the anchor first; if its mapping returns an error (e.g. BUSY_RETRY on one GPU's
        // alias while another GPU's alias of the same backing is readable), fall back to other
        // eligible aliases in the group before giving up.
        let mut cur = match Self::read_semsurf_value_in(&self.memory, &anchor_rec, anchor_index, os)
        {
            Ok(v) => v,
            Err(_) => {
                let mut found = None;
                for slot_idx in (anchor_idx + 1)..total {
                    if !waiter_mask_contains(&group_mask, slot_idx) {
                        continue;
                    }
                    let Some(w) = self.semsurf_waiters[slot_idx] else {
                        continue;
                    };
                    if w.semsurf_id == anchor_semsurf_id {
                        continue;
                    }
                    if let Some(rec) = self.find_semsurf(w.semsurf_id)
                        && let Ok(v) =
                            Self::read_semsurf_value_in(&self.memory, &rec, anchor_index, os)
                    {
                        found = Some(v);
                        break;
                    }
                }
                let Some(v) = found else {
                    return;
                };
                v
            }
        };
        let mut ready_mask: SemSurfWaiterMask = [0; MAX_SEMSURF_WAITERS.div_ceil(64)];
        for slot_idx in anchor_idx..total {
            if !waiter_mask_contains(&group_mask, slot_idx) {
                continue;
            }
            let Some(w) = self.semsurf_waiters[slot_idx] else {
                continue;
            };
            if cur >= w.wait_val {
                waiter_mask_insert(&mut ready_mask, slot_idx);
            } else if w.threshold_pending
                && self
                    .find_semsurf(w.semsurf_id)
                    .and_then(|rec| self.monitored_threshold_surface(&rec))
                    .is_some_and(|target| {
                        Self::lower_semsurf_threshold_in(
                            &self.memory,
                            &target,
                            w.index,
                            w.wait_val,
                            os,
                        ) == status::OK
                    })
            {
                self.semsurf_waiters[slot_idx]
                    .as_mut()
                    .unwrap()
                    .threshold_pending = false;
            }
        }
        let mut callback_blocked = false;
        while let Some(slot_idx) =
            pop_next_ready_semsurf_waiter(&self.semsurf_waiters, &mut ready_mask)
        {
            if *emitted >= capacity {
                break;
            }
            let Some(w) = self.semsurf_waiters[slot_idx] else {
                continue;
            };
            let Some(rec) = self.find_semsurf(w.semsurf_id) else {
                self.semsurf_waiters[slot_idx] = None;
                continue;
            };
            let Ok(dirty) =
                self.prepare_dirty_semsurf_threshold(&rec, w.index, dirty_slots, *dirty_count)
            else {
                *dirty_overflow = true;
                break;
            };
            let reservation = if w.callback_fn != 0 {
                if callback_blocked {
                    continue;
                }
                let Some(slot) = reserve_callback(w.gpu) else {
                    callback_blocked = true;
                    continue;
                };
                Some(slot)
            } else {
                if callback_blocked && w.new_val != 0 && w.new_val > cur {
                    continue;
                }
                None
            };
            if w.new_val != 0 && w.new_val > cur {
                if Self::write_semsurf_value_in(&self.memory, &rec, w.index, w.new_val, os).is_err()
                {
                    break;
                }
                cur = w.new_val;
                *wrote_new = true;
                for next_idx in anchor_idx..total {
                    if waiter_mask_contains(&group_mask, next_idx)
                        && next_idx != slot_idx
                        && self.semsurf_waiters[next_idx].is_some_and(|nw| cur >= nw.wait_val)
                    {
                        waiter_mask_insert(&mut ready_mask, next_idx);
                    }
                }
            }
            self.semsurf_waiters[slot_idx] = None;
            if let Some(key) = dirty {
                dirty_slots[*dirty_count] = key;
                *dirty_count += 1;
            }
            let os_file = self
                .events
                .record_by_serial(w.client, w.os_record)
                .map_or(0, |o| o.file);
            if w.callback_fn != 0 || os_file != 0 {
                emit(*emitted, w.fired(os_file), reservation);
                *emitted += 1;
            }
        }
    }

    /// Reserves delivery for a completing callback waiter before applying its update.
    /// A reservation is retained through any terminal outcome and dropped on a transient failure.
    #[inline(never)]
    pub fn poll_ready_semsurf_waiters_with_callback_reservations<R>(
        &mut self,
        gpu_filter: Option<u32>,
        os: &mut dyn OsMemory,
        capacity: usize,
        mut reserve_callback: impl FnMut(u32) -> Option<R>,
        mut emit: impl FnMut(usize, FiredSemWaiter, Option<R>),
    ) -> (usize, bool) {
        self.flush_pending_semsurf_thresholds(os);
        let mut emitted = 0usize;
        let mut any_wrote_new = false;
        let mut chain_passes = 0u32;
        loop {
            let mut wrote_new = false;
            let mut dirty_overflow = false;
            let mut dirty_slots = [(0u32, 0u64); 16];
            let mut dirty_count = 0usize;
            let mut visited_mask: SemSurfWaiterMask = [0; MAX_SEMSURF_WAITERS.div_ceil(64)];
            let total = self.semsurf_waiters.len();
            for anchor_idx in 0..total {
                if emitted >= capacity || dirty_overflow {
                    break;
                }
                if waiter_mask_contains(&visited_mask, anchor_idx) {
                    continue;
                }
                waiter_mask_insert(&mut visited_mask, anchor_idx);
                self.poll_semsurf_group_at_anchor(
                    anchor_idx,
                    gpu_filter,
                    os,
                    capacity,
                    &mut emitted,
                    &mut wrote_new,
                    &mut dirty_overflow,
                    &mut dirty_slots,
                    &mut dirty_count,
                    &mut visited_mask,
                    &mut reserve_callback,
                    &mut emit,
                );
            }
            any_wrote_new |= wrote_new;
            self.flush_dirty_semsurf_thresholds(&dirty_slots[..dirty_count], os);
            if emitted >= capacity {
                break;
            }
            if dirty_overflow {
                continue;
            }
            chain_passes += 1;
            if !wrote_new || chain_passes >= 4 {
                break;
            }
        }
        (emitted, any_wrote_new)
    }
    fn entry_slot(&self, client: u32, handle: u32) -> Option<usize> {
        if self.entry_index.is_active() {
            return self.entry_index.find(client, handle, |slot| {
                self.entries[slot]
                    .is_some_and(|entry| entry.client == client && entry.handle == handle)
            });
        }
        self.entries.iter().position(|slot| {
            slot.is_some_and(|entry| entry.client == client && entry.handle == handle)
        })
    }
    pub fn find(&self, client: u32, handle: u32) -> Option<Entry> {
        let slot = self.entry_slot(client, handle)?;
        self.entries[slot]
    }
    fn device_slot(&self, client: u32, handle: u32) -> Option<usize> {
        if handle == 0 {
            return None;
        }
        let is_device = |e: &Entry| e.kind == Kind::Device;
        if self.entry_index.is_active() {
            return lowest_indexed_slot_where(
                &self.entries,
                &self.entry_index,
                client,
                handle,
                is_device,
            );
        }
        self.entries.iter().position(|e| {
            e.is_some_and(|e| e.client == client && e.handle == handle && is_device(&e))
        })
    }
    fn find_device(&self, client: u32, handle: u32) -> Option<Entry> {
        self.entries[self.device_slot(client, handle)?]
    }
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().flatten()
    }
    /// Resolves a `Kind::ContextDma` handle to its underlying `hMemory` handle and byte offset,
    /// returning `(handle, 0)` unchanged for all other handles.
    pub fn resolve_memory_with_offset(&self, client: u32, handle: u32) -> (u32, u64) {
        match self.find(client, handle) {
            Some(entry) if entry.kind == Kind::ContextDma && entry.instance != 0 => {
                let off = if entry.ctxdma_offset != 0 {
                    entry.ctxdma_offset
                } else {
                    entry.dma_offset
                };
                (entry.instance, off)
            }
            _ => (handle, 0),
        }
    }
    /// Resolves a `Kind::ContextDma` handle to its underlying `hMemory` handle,
    /// returning `handle` unchanged for all other handles.
    pub fn resolve_memory_handle(&self, client: u32, handle: u32) -> u32 {
        self.resolve_memory_with_offset(client, handle).0
    }
    /// Returns the first `Subdevice` handle belonging to `(client, gpu_id)`,
    /// matching `Some(gpu_id)` exactly (including `0`) or any GPU when `None`.
    pub fn first_subdevice_for_gpu(&self, client: u32, gpu_id: Option<u32>) -> Option<u32> {
        self.entries
            .iter()
            .flatten()
            .find(|e| {
                e.client == client
                    && e.kind == Kind::Subdevice
                    && gpu_id.is_none_or(|id| e.gpu_id == id)
            })
            .map(|e| e.handle)
    }
    fn mem_mapper_context_dma(&self, client: u32, handle: u32) -> Option<(u32, u64)> {
        let slot = self.entry_slot(client, handle)?;
        let entry = self.entries[slot].as_ref()?;
        (entry.kind == Kind::ContextDma && entry.instance != 0)
            .then(|| (entry.instance, self.entry_ids.get(slot)))
    }

    /// The memory handle a `Kind::ContextDma` is bound to: its `instance`, while that still names
    /// the memory object it named at construction (`ctxdma_memory_id`); `None` for anything else.
    pub fn context_dma_memory(&self, client: u32, handle: u32) -> Option<u32> {
        let entry = self.find(client, handle)?;
        (entry.kind == Kind::ContextDma
            && entry.instance != 0
            && entry.ctxdma_memory_id != 0
            && memory_id32(self.memory.object_id(client, entry.instance)) == entry.ctxdma_memory_id)
            .then_some(entry.instance)
    }

    /// A copied (`dup`, import) `Kind::ContextDma` entry of `client`: binds it to the memory object
    /// its `instance` names in `client`, or to none. The source's binding is to a memory object of
    /// the source client, which a resolution in `client` never reaches, and a cross-client binding
    /// would outlive that object (only the owning client's dependency walk frees the channels that
    /// use it). Stock's copy keeps the source's Memory; here a copy resolves only to memory its own
    /// client has under that handle, and freeing that memory takes the copy with it (stock divergence
    /// SD-66, docs/STOCK_DIVERGENCES.md).
    ///
    /// A copy of an unbound context DMA (`ctxdma_memory_id == 0`) stays unbound. While the copy's
    /// client has no memory object under the handle (an import batch inserts it later), the copy
    /// keeps the source's identity, which no object of this client carries: it resolves to nothing
    /// until a later call (the batch's) finds the memory.
    pub fn rebind_copied_context_dma(&mut self, client: u32, handle: u32) {
        let Some((instance, source_id)) = self
            .find(client, handle)
            .filter(|entry| entry.kind == Kind::ContextDma)
            .map(|entry| (entry.instance, entry.ctxdma_memory_id))
        else {
            return;
        };
        if instance == 0 || source_id == 0 {
            return;
        }
        let id = memory_id32(self.memory.object_id(client, instance));
        if id == 0 {
            return;
        }
        if let Some(entry) = self.find_mut(client, handle) {
            entry.ctxdma_memory_id = id;
        }
    }

    /// Returns the monotonic instance identity of a live `Kind::ContextDma` entry.
    pub fn context_dma_object_id(&self, client: u32, handle: u32) -> Option<u64> {
        let slot = self.entry_slot(client, handle)?;
        let entry = self.entries[slot].as_ref()?;
        (entry.kind == Kind::ContextDma).then(|| self.entry_ids.get(slot))
    }

    fn mem_mapper_semsurf_id(&self, client: u32, handle: u32) -> Option<u64> {
        let slot = self.entry_slot(client, handle)?;
        let entry = self.entries[slot].as_ref()?;
        (entry.kind == Kind::SemaphoreSurface && self.find_semsurf(entry.instance).is_some())
            .then(|| self.entry_ids.get(slot))
    }

    /// Captures the identities of the handles referenced by a Memory Mapper operation.
    pub fn stamp_mem_mapper_op(&self, client: u32, h_semsurf: u32, op: &mut MemMapperNode) {
        op.virt_obj_id = 0;
        op.phys_obj_id = 0;
        op.ctxdma_obj_id = 0;
        op.semsurf_obj_id = 0;
        if matches!(op.op_type, 1 | 2) {
            op.virt_obj_id = self
                .memory
                .object_id(client, op.h_virt)
                .unwrap_or(MM_OBJ_ID_MISSING);
        }
        if op.op_type == 1 {
            let (h_phys, ctxdma_id) = self
                .mem_mapper_context_dma(client, op.h_phys)
                .unwrap_or((op.h_phys, 0));
            op.phys_obj_id = self
                .memory
                .object_id(client, h_phys)
                .unwrap_or(MM_OBJ_ID_MISSING);
            op.ctxdma_obj_id = ctxdma_id;
        }
        if matches!(op.op_type, 3 | 4) {
            op.semsurf_obj_id = self
                .mem_mapper_semsurf_id(client, h_semsurf)
                .unwrap_or(MM_OBJ_ID_MISSING);
        }
    }

    /// Rejects a queued operation whose handles were freed or reused since submission.
    pub fn verify_mem_mapper_op(
        &self,
        client: u32,
        h_semsurf: u32,
        op: &MemMapperNode,
    ) -> Result<(), NvStatus> {
        let virt_id = if matches!(op.op_type, 1 | 2) {
            self.memory.object_id(client, op.h_virt)
        } else {
            None
        };
        let (phys_id, ctxdma_id) = if op.op_type == 1 {
            let (h_phys, ctxdma_id) = self
                .mem_mapper_context_dma(client, op.h_phys)
                .unwrap_or((op.h_phys, 0));
            (
                self.memory.object_id(client, h_phys),
                (ctxdma_id != 0).then_some(ctxdma_id),
            )
        } else {
            (None, None)
        };
        let semsurf_id = if matches!(op.op_type, 3 | 4) {
            self.mem_mapper_semsurf_id(client, h_semsurf)
        } else {
            None
        };
        super::mem_mapper::verify_mm_op_identities(op, virt_id, phys_id, ctxdma_id, semsurf_id)
            .map_err(NvStatus)
    }

    pub fn insert_entry(&mut self, entry: Entry) -> Result<(), NvStatus> {
        let slot = self
            .entries
            .alloc_slot()
            .ok_or(status::INSUFFICIENT_RESOURCES)?;
        self.entry_ids.assign(slot)?;
        self.entries[slot] = Some(entry);
        self.entry_index.insert(entry.client, entry.handle, slot);
        if entry.kind == Kind::ContextDma {
            self.ctxdmas_live += 1;
        }
        if entry.kind == Kind::Device {
            self.device_by_client_index.insert(entry.client, 0, slot);
            self.devices_live += 1;
            if self.memory.has_zero_sid_virtuals() {
                self.refresh_virtual_roots_for_client(entry.client);
            }
        }
        Ok(())
    }
    /// The first device bound to `gpu_id`, in table order.
    pub fn device_on(&self, gpu_id: u32) -> Option<Entry> {
        self.device_on_matching(gpu_id, |_| true)
    }
    /// The first device bound to `gpu_id` whose client matches `pred`, in table order.
    pub fn device_on_matching(
        &self,
        gpu_id: u32,
        mut pred: impl FnMut(u32) -> bool,
    ) -> Option<Entry> {
        self.entries
            .iter()
            .flatten()
            .find(|entry| {
                entry.kind == Kind::Device && entry.gpu_id == gpu_id && pred(entry.client)
            })
            .copied()
    }
    /// Whether a device bound to `gpu_id` belongs to a client `counts` accepts.
    pub fn any_device_on(&self, gpu_id: u32, mut counts: impl FnMut(u32) -> bool) -> bool {
        self.entries.iter().flatten().any(|entry| {
            entry.kind == Kind::Device && entry.gpu_id == gpu_id && counts(entry.client)
        })
    }
    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn insert(&mut self, entry: Entry) -> NvStatus {
        #[cfg(test)]
        if self.fail_entry_insert {
            return status::INSUFFICIENT_RESOURCES;
        }
        self.insert_entry(entry)
            .map_or_else(|st| st, |()| status::OK)
    }
    fn find_mut(&mut self, client: u32, handle: u32) -> Option<&mut Entry> {
        let slot = self.entry_slot(client, handle)?;
        self.entries[slot].as_mut()
    }
    /// The group (client, handle) that a debugger session was opened on, and the one whose SM errors
    /// its request is about: that of the channel `target` of the same client, or with 0 its own.
    /// `None` once the session's compute object is freed. `_nv000099rm` accepts only a channel.
    fn debug_groups(
        &self,
        session: &Entry,
        target: u32,
    ) -> Result<Option<[(u32, u32); 2]>, NvStatus> {
        let Some(own) = self.channels.group_of_object(session.dma_offset) else {
            return Ok(None);
        };
        let own = (own.client, own.handle);
        if target == 0 {
            return Ok(Some([own; 2]));
        }
        match self.channels.channel_ref(own.0, target) {
            Some(channel) => Ok(Some([own, (own.0, channel.group)])),
            None if self.find(own.0, target).is_some() => Err(status::INVALID_CHANNEL),
            None => Err(status::OBJECT_NOT_FOUND),
        }
    }
    /// The control cache's GPU attribute of an object.
    pub fn cache_instance(&self, client: u32, handle: u32) -> Option<u8> {
        self.find(client, handle)?.cache_instance
    }
    /// The space 0x801806 on `device` describes and the GPU id of that space: the device's own for `handle` 0, else
    /// the VA space `handle` names (`vaspaceGetByHandleOrDeviceDefault`).
    pub fn va_caps_space(
        &self,
        gpus: &GpuTable,
        device: &Entry,
        handle: u32,
    ) -> Result<(VaSpace, u32), NvStatus> {
        if handle == 0 {
            if device.va_mode == 2 {
                return Err(status::INVALID_STATE);
            }
            if !device.default_va_geometry {
                return Err(status::NOT_SUPPORTED);
            }
            return Ok((device_default_space(gpus, device), device.gpu_id));
        }
        match self.find(device.client, handle) {
            None => Err(status::OBJECT_NOT_FOUND),
            Some(entry) if entry.kind != Kind::VaSpace => Err(status::INVALID_OBJECT_HANDLE),
            Some(entry) => self
                .space(device.client, handle)
                .map(|space| (space, entry.gpu_id))
                .ok_or(status::INVALID_STATE),
        }
    }
    /// The address space behind a 0x90f1 object.
    pub fn space(&self, client: u32, handle: u32) -> Option<VaSpace> {
        self.find_space_entry(client, handle)
            .map(|entry| match entry.space {
                Constructed::New(space) | Constructed::DeviceDefault(space) => space,
            })
    }
    /// Whether the entries slab can accept another object entry.
    pub fn has_entry_room(&self) -> bool {
        self.entries.has_room()
    }
    /// Whether the VA-space slab can accept another `SpaceEntry`.
    pub fn has_space_room(&self) -> bool {
        self.spaces.has_room()
    }
    /// Whether the RUSD poll slab can accept another `UserSharedDataPoll` entry.
    pub fn has_user_shared_data_poll_room(&self) -> bool {
        self.user_shared_data_polls.has_room()
    }
    /// `MPS_COMPUTE` hangs from the root client. For `GET_PIDS`, the caller checks the
    /// device's GPU separately (`gpuGetProcWithObject_IMPL`, R580 `gpu_rmapi.c:699`).
    pub fn client_has_mps_compute(&self, client: u32) -> bool {
        self.entries()
            .any(|e| e.client == client && e.kind == Kind::MpsCompute)
    }
    /// Whether `client` holds a live `AMPERE_SMC_CONFIG_SESSION` (`0xc639`) object
    /// (`_rmclientIsCapable(..., NV_RM_CAP_SYS_SMC_CONFIG)`, `client.c:857-891`).
    pub fn client_has_smc_config(&self, client: u32) -> bool {
        self.cap_sessions
            .iter()
            .flatten()
            .any(|s| s.client == client && s.class == CLASS_AMPERE_SMC_CONFIG_SESSION)
    }
    /// Whether `client` holds a live `AMPERE_SMC_MONITOR_SESSION` (`0xc640`) object
    /// (`_rmclientIsCapable(..., NV_RM_CAP_SYS_SMC_MONITOR)`, `client.c:872-891`).
    pub fn client_has_smc_monitor(&self, client: u32) -> bool {
        self.cap_sessions
            .iter()
            .flatten()
            .any(|s| s.client == client && s.class == CLASS_AMPERE_SMC_MONITOR_SESSION)
    }
    fn remove_cap_session(&mut self, client: u32, handle: u32) -> Option<u64> {
        for slot in self.cap_sessions.iter_mut() {
            if let Some(session) = *slot {
                if session.client == client && session.handle == handle {
                    *slot = None;
                    return Some(session.token);
                }
            }
        }
        None
    }
    /// Looks up the registered `(gpu_id, polled_data_mask)` for a `CLASS_USER_SHARED_DATA` handle.
    pub fn find_user_shared_data_poll(&self, client: u32, handle: u32) -> Option<(u32, u64)> {
        if self.user_shared_data_polls_live == 0 {
            return None;
        }
        self.user_shared_data_polls
            .iter()
            .flatten()
            .find(|e| e.client == client && e.handle == handle)
            .map(|e| (e.gpu_id, e.polled_data_mask))
    }
    /// Registers a `UserSharedDataPoll` entry for a duplicated `CLASS_USER_SHARED_DATA` handle.
    pub fn insert_user_shared_data_poll(
        &mut self,
        client: u32,
        handle: u32,
        gpu_id: u32,
        polled_data_mask: u64,
    ) -> Result<(), NvStatus> {
        let Some(slot) = self.user_shared_data_polls.ensure_slot() else {
            return Err(status::INSUFFICIENT_RESOURCES);
        };
        *slot = Some(UserSharedDataPoll {
            client,
            handle,
            gpu_id,
            polled_data_mask,
        });
        self.user_shared_data_polls_live += 1;
        Ok(())
    }
    /// Whether `(client, handle)` is a channel object (native Volta `Kind::Channel` or
    /// GSP-RM GPFIFO placeholder `Kind::BinaryApi` with a GPFIFO class).
    pub fn is_channel(&self, client: u32, handle: u32) -> bool {
        self.find(client, handle).is_some_and(|e| {
            e.kind == Kind::Channel
                || (e.kind == Kind::BinaryApi
                    && matches!(
                        e.instance,
                        0xc36f | 0xc46f | 0xc56f | 0xc76f | 0xc86f | 0xc96f | 0xca6f | 0xcb6f
                    ))
        })
    }
    /// Inserts a lightweight `Kind::BinaryApi` mirror entry for an object already
    /// allocated in GSP-RM (channel group, context share, or GPFIFO channel).
    pub fn insert_gsp_placeholder(
        &mut self,
        client: u32,
        handle: u32,
        parent: u32,
        class: u32,
    ) -> NvStatus {
        let gpu_id = self.find(client, parent).map_or(0, |p| p.gpu_id);
        self.insert(Entry {
            client,
            handle,
            parent,
            kind: Kind::BinaryApi,
            gpu_id,
            instance: class,
            cache_instance: None,
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        })
    }
    /// Duplicates a 0x90f1 `SpaceEntry` from `(src_client, src_handle)` into
    /// `(dst_client, dst_handle)` so `NV_ESC_RM_DUP_OBJECT` preserves VA space metadata.
    pub fn dup_space(
        &mut self,
        src_client: u32,
        src_handle: u32,
        dst_client: u32,
        dst_handle: u32,
    ) -> NvStatus {
        let Some(src) = self.find_space_entry(src_client, src_handle) else {
            return status::OK;
        };
        match self.insert_space_entry(SpaceEntry {
            client: dst_client,
            handle: dst_handle,
            space_id: src.space_id,
            space: src.space,
            directory: src.directory,
        }) {
            Ok(()) => status::OK,
            Err(st) => st,
        }
    }
    /// Removes a `SpaceEntry` for `(client, handle)` (used on `NV_ESC_RM_DUP_OBJECT` rollback).
    pub fn remove_space(&mut self, client: u32, handle: u32) {
        let gpu = self
            .find(client, handle)
            .map(|e| e.gpu_id)
            .or_else(|| self.ancestor_device(client, handle).map(|d| d.gpu_id))
            .unwrap_or(0);
        let mut removed_sid = 0u64;
        while let Some(slot) = self.space_slot(client, handle) {
            if let Some(old) = self.clear_space_slot(slot) {
                removed_sid = old.space_id;
            }
        }
        if removed_sid != 0 {
            self.refresh_virtual_roots_for_space(gpu, removed_sid);
        }
    }
    /// Returns the page directory recorded for `(client, handle)`, if any.
    pub fn space_directory(&self, client: u32, handle: u32) -> Option<PageDir> {
        self.find_space_entry(client, handle)
            .and_then(|entry| entry.directory)
    }

    /// True when `(client, handle)` selects the device-default VA space (`handle == 0`
    /// or an index-3 `Constructed::DeviceDefault` alias).
    pub fn is_device_default_space(&self, client: u32, handle: u32) -> bool {
        handle == 0
            || matches!(
                self.find_space_entry(client, handle).map(|e| e.space),
                Some(Constructed::DeviceDefault(_))
            )
    }

    /// True when the target hardware page directory (`space_pdb == 0` for the shared
    /// device-default directory or `DeviceDefault` aliases; `space_pdb != 0` for an
    /// explicit SplitVAS directory) currently hosts a live RM-managed GR object or a
    /// retained per-TSG GR context in `engine`.
    /// Retries pending release of quarantined RM-managed TSG GR contexts when the
    /// target page directory currently reports one, then returns whether the global
    /// GR circular-buffer VA range remains active in that directory.
    #[inline(never)]
    pub fn retry_and_check_rm_gr_global_va(
        &self,
        engine: &mut dyn Engine,
        client: u32,
        va_space_handle: u32,
        gpu: u32,
        space_pdb: u64,
    ) -> bool {
        let target_is_default =
            space_pdb == 0 && self.is_device_default_space(client, va_space_handle);
        if (space_pdb != 0 || target_is_default)
            && engine.has_retained_rm_gr_ctx_in_pdb(gpu, space_pdb)
        {
            engine.retry_retained_rm_gr_ctxs(gpu, &self.channels);
        }
        self.has_active_rm_gr_global_va(engine, client, va_space_handle, gpu, space_pdb)
    }

    #[inline(never)]
    pub fn has_active_rm_gr_global_va(
        &self,
        engine: &dyn Engine,
        client: u32,
        va_space_handle: u32,
        gpu: u32,
        space_pdb: u64,
    ) -> bool {
        let target_is_default =
            space_pdb == 0 && self.is_device_default_space(client, va_space_handle);
        if (space_pdb != 0 || target_is_default)
            && engine.has_retained_rm_gr_ctx_in_pdb(gpu, space_pdb)
        {
            return true;
        }
        self.channels
            .has_rm_gr_object_matching(gpu, |obj_client, ch_space| {
                if self
                    .space(obj_client, ch_space)
                    .is_some_and(|s| s.externally_owned)
                {
                    return false;
                }
                if obj_client == client && ch_space == va_space_handle {
                    return true;
                }
                if target_is_default && self.is_device_default_space(obj_client, ch_space) {
                    return true;
                }
                space_pdb != 0
                    && self
                        .space_directory(obj_client, ch_space)
                        .is_some_and(|dir| !dir.sysmem && dir.address == space_pdb)
            })
    }
    /// Resolves the SplitVAS/default page directory and owning GPU for `(client, va_space_handle)`,
    /// preserving `PageDir::sysmem` so callers never pass a sysmem root to VRAM walkers.
    ///
    /// Returns `Err(status::OBJECT_NOT_FOUND)` if `va_space_handle != 0` names an explicit VA space
    /// (not `Constructed::DeviceDefault`) with no recorded page directory, so callers never fall
    /// back to the device default space (`space_pdb == 0`) for an explicit VA space.
    pub fn resolve_space_page_dir_checked_with_gpu(
        &self,
        client: u32,
        va_space_handle: u32,
        device_handle: u32,
        virt_or_dma_handle: u32,
    ) -> Result<Option<(u32, PageDir)>, NvStatus> {
        let device_default = self
            .find_device(client, device_handle)
            .or_else(|| self.ancestor_device(client, virt_or_dma_handle))
            .or_else(|| self.ancestor_device(client, va_space_handle));
        if va_space_handle != 0 {
            if let Some(dir) = self.space_directory(client, va_space_handle) {
                let dir_gpu = self
                    .find(client, va_space_handle)
                    .map(|e| e.gpu_id)
                    .or_else(|| {
                        self.ancestor_device(client, va_space_handle)
                            .map(|d| d.gpu_id)
                    })
                    .unwrap_or(0);
                return Ok(Some((dir_gpu, dir)));
            }
            let space_entry = self.find_space_entry(client, va_space_handle);
            match space_entry.map(|entry| (entry.space_id, entry.space)) {
                Some((space_id, Constructed::DeviceDefault(_))) => {
                    let alias_dev = self.ancestor_device(client, va_space_handle);
                    if let Some(caller_dev) = device_default {
                        if space_id != caller_dev.default_space_id
                            || alias_dev.is_some_and(|a| a.gpu_id != caller_dev.gpu_id)
                        {
                            return Err(status::INVALID_ARGUMENT);
                        }
                    } else if alias_dev.is_some() {
                        return Err(status::INVALID_ARGUMENT);
                    }
                }
                Some((_, Constructed::New(space))) => {
                    // Pre-GSP bare-metal RM manages one native page directory per VA space
                    // (`LiveEngine::ensure_native_space_pdb`, P0-3). libEGL_nvidia allocates
                    // an internally owned GPU_NEW FERMI_VASPACE_A (0x90f1) and binds
                    // 0x70/0x50a0 handles to it without a SplitVAS PDB; `Bound::va_space`
                    // marks it `native_default_root` so first use allocates and records that
                    // per-space root instead of sharing the GPU default root. GSP-RM
                    // (Turing+) spaces keep the flag false and still require a registered
                    // directory.
                    if !space.native_default_root {
                        return Err(status::OBJECT_NOT_FOUND);
                    }
                }
                None => return Err(status::OBJECT_NOT_FOUND),
            }
        } else if device_handle != 0 && virt_or_dma_handle != 0 {
            if let (Some(caller_dev), Some(virt_dev)) = (
                device_default,
                self.ancestor_device(client, virt_or_dma_handle),
            ) {
                if virt_dev.gpu_id != caller_dev.gpu_id
                    || virt_dev.default_space_id != caller_dev.default_space_id
                {
                    return Err(status::INVALID_ARGUMENT);
                }
            }
        }
        Ok(device_default.and_then(|d| d.default_pdb.map(|pdb| (d.gpu_id, pdb))))
    }
    /// Resolves the SplitVAS/default page directory and owning GPU for `(client, va_space_handle)`,
    /// preserving `PageDir::sysmem` so callers never pass a sysmem root to VRAM walkers.
    pub fn resolve_space_page_dir_with_gpu(
        &self,
        client: u32,
        va_space_handle: u32,
        device_handle: u32,
        virt_or_dma_handle: u32,
    ) -> Option<(u32, PageDir)> {
        self.resolve_space_page_dir_checked_with_gpu(
            client,
            va_space_handle,
            device_handle,
            virt_or_dma_handle,
        )
        .ok()
        .flatten()
    }
    /// Resolves the SplitVAS/default page directory for `(client, va_space_handle)`,
    /// preserving `PageDir::sysmem` so callers never pass a sysmem root to VRAM walkers.
    pub fn resolve_space_page_dir(
        &self,
        client: u32,
        va_space_handle: u32,
        device_handle: u32,
        virt_or_dma_handle: u32,
    ) -> Option<PageDir> {
        self.resolve_space_page_dir_with_gpu(
            client,
            va_space_handle,
            device_handle,
            virt_or_dma_handle,
        )
        .map(|(_, dir)| dir)
    }

    /// Resolves the SplitVAS/default page directory physical address for `(client, va_space_handle)`.
    pub fn resolve_space_pdb(
        &self,
        client: u32,
        va_space_handle: u32,
        device_handle: u32,
        virt_or_dma_handle: u32,
    ) -> u64 {
        self.resolve_space_page_dir(client, va_space_handle, device_handle, virt_or_dma_handle)
            .map_or(0, |d| d.address)
    }
    /// Returns the monotonic VA-space identity (`SpaceEntry::space_id`) for `(client, handle)`,
    /// or `0` if no such `0x90f1` space exists.
    pub fn space_id_of(&self, client: u32, handle: u32) -> u64 {
        self.find_space_entry(client, handle)
            .map_or(0, |e| e.space_id)
    }

    pub fn space_handle_with(
        &self,
        space_id: u64,
        mut matches: impl FnMut(u32, u32) -> bool,
    ) -> Option<(u32, u32)> {
        self.spaces
            .iter()
            .flatten()
            .find(|entry| entry.space_id == space_id && matches(entry.client, entry.handle))
            .map(|entry| (entry.client, entry.handle))
    }

    /// Returns the monotonic default VA-space identity (`Entry::default_space_id`) for Device
    /// `(client, device)`, or `0` if not found.
    pub fn device_default_space_id(&self, client: u32, device: u32) -> u64 {
        self.find_device(client, device)
            .map_or(0, |e| e.default_space_id)
    }

    /// Resolves the monotonic VA-space identity (`space_id`) for `(client, va_space_handle, device_handle, virt_or_dma_handle)`.
    pub fn resolve_space_id(
        &self,
        client: u32,
        va_space_handle: u32,
        device_handle: u32,
        virt_or_dma_handle: u32,
    ) -> u64 {
        if va_space_handle != 0 {
            let sid = self.space_id_of(client, va_space_handle);
            if sid != 0 {
                return sid;
            }
        }
        self.find_device(client, device_handle)
            .or_else(|| self.ancestor_device(client, virt_or_dma_handle))
            .or_else(|| self.ancestor_device(client, va_space_handle))
            .map_or(0, |d| d.default_space_id)
    }

    fn dma_map_account_add(&mut self, idx: usize, rec: &DmaMapRecord) {
        self.dma_map_space_unions(rec, true);
        self.dma_maps_live += 1;
        if rec.space_id != 0 {
            let (k0, k1) = memory::space_sid_key(rec.gpu, rec.space_id);
            self.dma_maps_by_sid.insert(k0, k1, idx);
            self.dma_maps_sid_live += 1;
        }
        let (pk0, pk1) = memory::space_pdb_key(rec.gpu, rec.space_pdb);
        self.dma_maps_by_pdb.insert(pk0, pk1, idx);
        self.dma_maps_pdb_live += 1;
        if rec.space_pdb != 0 && rec.space_id == 0 {
            self.dma_maps_nosid_pdb_live += 1;
        }
        self.dma_maps_by_dma.insert(rec.client, rec.dma, idx);
        self.dma_maps_dma_live += 1;
        // a handle of 0 is never asked about ([`Self::dma_maps_active_may_ref`])
        if rec.memory != 0 {
            self.dma_maps_by_memory.insert(rec.client, rec.memory, idx);
        }
        if rec.resolved_mem != 0 {
            self.dma_maps_by_resolved
                .insert(rec.client, rec.resolved_mem, idx);
        }
        if rec.pending_cleanup {
            self.dma_maps_pending += 1;
            return;
        }
        if rec.mem_mapper {
            self.memory.bump_dma_ref(rec.client, rec.resolved_mem, 1);
        }
        if rec.client == 0 {
            return;
        }
        if !self.dma_map_refs_ensure() {
            return;
        }
        for h in [rec.dma, rec.memory, rec.resolved_mem] {
            if h != 0 {
                let b = Self::dma_map_ref_bucket(rec.client, h);
                match self.dma_map_ref_buckets[b].checked_add(1) {
                    Some(next) => self.dma_map_ref_buckets[b] = next,
                    None => {
                        self.dma_map_refs_disabled = true;
                        return;
                    }
                }
            }
        }
    }

    /// Tells the address spaces whose occupied extents [`memory::Table`] keeps that `rec` joins (`add`) or leaves
    /// them: what `push_matching_dma_maps_in` pushes for a space, a sized record of it.
    fn dma_map_space_unions(&mut self, rec: &DmaMapRecord, add: bool) {
        if rec.size == 0 {
            return;
        }
        let ext = memory::Extent {
            base: rec.va,
            last: rec.va.saturating_add(rec.size - 1),
        };
        self.memory
            .space_unions_on_dma_map(ext, add, |gpu, space_pdb, space_id| {
                dma_record_matches_space(rec, gpu, space_pdb, space_id)
            });
    }

    fn dma_map_account_remove(&mut self, idx: usize, rec: &DmaMapRecord) {
        self.dma_map_space_unions(rec, false);
        self.dma_maps_live = self.dma_maps_live.saturating_sub(1);
        if rec.space_id != 0 {
            let (k0, k1) = memory::space_sid_key(rec.gpu, rec.space_id);
            self.dma_maps_by_sid.remove(k0, k1, idx);
            self.dma_maps_sid_live = self.dma_maps_sid_live.saturating_sub(1);
        }
        let (pk0, pk1) = memory::space_pdb_key(rec.gpu, rec.space_pdb);
        self.dma_maps_by_pdb.remove(pk0, pk1, idx);
        self.dma_maps_pdb_live = self.dma_maps_pdb_live.saturating_sub(1);
        if rec.space_pdb != 0 && rec.space_id == 0 {
            self.dma_maps_nosid_pdb_live = self.dma_maps_nosid_pdb_live.saturating_sub(1);
        }
        self.dma_maps_by_dma.remove(rec.client, rec.dma, idx);
        self.dma_maps_dma_live = self.dma_maps_dma_live.saturating_sub(1);
        // a handle of 0 is never asked about ([`Self::dma_maps_active_may_ref`])
        if rec.memory != 0 {
            self.dma_maps_by_memory.remove(rec.client, rec.memory, idx);
        }
        if rec.resolved_mem != 0 {
            self.dma_maps_by_resolved
                .remove(rec.client, rec.resolved_mem, idx);
        }
        if rec.pending_cleanup {
            self.dma_maps_pending = self.dma_maps_pending.saturating_sub(1);
            return;
        }
        if rec.mem_mapper {
            self.memory.bump_dma_ref(rec.client, rec.resolved_mem, -1);
        }
        if rec.client == 0
            || self.dma_map_refs_disabled
            || self.dma_map_ref_buckets.len() != DMA_MAP_REF_BUCKETS
        {
            return;
        }
        for h in [rec.dma, rec.memory, rec.resolved_mem] {
            if h != 0 {
                let b = Self::dma_map_ref_bucket(rec.client, h);
                self.dma_map_ref_buckets[b] = self.dma_map_ref_buckets[b].saturating_sub(1);
            }
        }
    }

    #[inline(never)]
    fn dma_map_push(&mut self, rec: DmaMapRecord) -> Option<usize> {
        let idx = self.dma_maps.insert(rec)?;
        self.dma_map_account_add(idx, &rec);
        Some(idx)
    }

    #[inline(never)]
    fn dma_map_set(&mut self, idx: usize, rec: DmaMapRecord) {
        if let Some(old) = self.dma_maps[idx].replace(rec) {
            self.dma_map_account_remove(idx, &old);
        }
        self.dma_map_account_add(idx, &rec);
    }

    #[inline(never)]
    fn dma_map_clear(&mut self, idx: usize) -> Option<DmaMapRecord> {
        let old = self.dma_maps.clear_slot(idx)?;
        self.dma_map_account_remove(idx, &old);
        Some(old)
    }

    /// Binds a live `DmaMapRecord` to its resolved GA10x root `(space_pdb, space_id)` after
    /// lazy implicit Device default VA-space creation in `post_map_memory_dma`.
    pub fn bind_dma_map_space(
        &mut self,
        client: u32,
        dma: u32,
        memory: u32,
        va: u64,
        space_pdb: u64,
        space_id: u64,
    ) {
        if space_pdb == 0 || !self.dma_maps_active_may_ref(client, dma) {
            return;
        }
        let target = if client != 0
            && dma != 0
            && self.dma_maps_dma_live > 0
            && self.dma_maps_by_dma.is_active()
        {
            self.dma_maps_by_dma.find(client, dma, |idx| {
                self.dma_maps[idx].is_some_and(|rec| {
                    !rec.pending_cleanup
                        && rec.client == client
                        && rec.dma == dma
                        && rec.va == va
                        && rec.size != 0
                        && (memory == 0 || rec.memory == memory)
                })
            })
        } else {
            self.dma_maps.iter().position(|slot| {
                slot.is_some_and(|rec| {
                    !rec.pending_cleanup
                        && rec.client == client
                        && rec.dma == dma
                        && rec.va == va
                        && rec.size != 0
                        && (memory == 0 || rec.memory == memory)
                })
            })
        };
        if let Some(idx) = target {
            if let Some(mut rec) = self.dma_maps[idx] {
                rec.space_pdb = space_pdb;
                if space_id != 0 {
                    rec.space_id = space_id;
                }
                self.dma_map_set(idx, rec);
            }
        }
    }

    /// Returns `true` if any live DMA mapping or pending cleanup still references
    /// page-directory root `pdb`.
    pub fn has_pdb_references(&self, pdb: u64) -> bool {
        if pdb == 0 || self.dma_maps_live == 0 {
            return false;
        }
        self.dma_maps.iter().flatten().any(|r| r.space_pdb == pdb)
    }

    /// Records the page directory for any `0x90f1` space (including GSP-RM SplitVAS)
    /// and synchronizes any duplicated aliases sharing the same VA-space identity.
    pub fn set_split_vas_directory(
        &mut self,
        client: u32,
        handle: u32,
        directory: Option<PageDir>,
    ) -> NvStatus {
        let Some(space_id) = self.find_space_entry(client, handle).map(|e| e.space_id) else {
            return status::OBJECT_NOT_FOUND;
        };
        for entry in self.spaces.iter_mut().flatten() {
            if entry.space_id == space_id {
                entry.directory = directory;
            }
        }
        let gpu = self
            .find(client, handle)
            .map(|e| e.gpu_id)
            .or_else(|| self.ancestor_device(client, handle).map(|d| d.gpu_id))
            .unwrap_or(0);
        self.refresh_virtual_roots_for_space(gpu, space_id);
        status::OK
    }
    /// The four control values have the same encoding as NVOS32_ATTR_PHYSICALITY.
    fn set_device_vidmem_physicality(&mut self, client: u32, handle: u32, value: u32) -> NvStatus {
        if value > 3 {
            return status::INVALID_ARGUMENT;
        }
        let Some(entry) = self
            .device_slot(client, handle)
            .and_then(|slot| self.entries[slot].as_mut())
        else {
            return status::OBJECT_NOT_FOUND;
        };
        entry.vidmem_physicality = value;
        status::OK
    }
    /// Applies the Device default to a full vidmem block and returns the GPU of its parent.
    pub fn prepare_video_request(
        &self,
        client: u32,
        parent: u32,
        params: &mut [u8],
    ) -> Option<u32> {
        let params = params.first_chunk_mut::<{ memory::PARAMS }>()?;
        // A Device handle may be shadowed by a newer Memory entry, so look up Device entries only.
        let device = self.find_device(client, parent).or_else(|| {
            let sub = self
                .find(client, parent)
                .filter(|e| e.kind == Kind::Subdevice)?;
            self.find_device(sub.client, sub.parent)
        })?;
        // USE_EGM keeps its original physicality even on the local vidmem route (stock divergence SD-5204).
        if get(params, 28) & (1 << 24) == 0 {
            let attr = memory::default_physicality(get(params, 24), device.vidmem_physicality);
            put(params, 24, attr);
        }
        Some(device.gpu_id)
    }
    /// Records the page directory for a Device (`0x80`) default VA space (`hVASpace == 0`)
    /// and propagates it to all Devices sharing the same nonzero `default_space_id` on that GPU.
    pub fn set_device_default_directory(
        &mut self,
        client: u32,
        handle: u32,
        directory: Option<PageDir>,
    ) -> NvStatus {
        let Some((gpu_id, space_id)) = self
            .find_device(client, handle)
            .map(|entry| (entry.gpu_id, entry.default_space_id))
        else {
            return status::OBJECT_NOT_FOUND;
        };
        for entry in self.entries.iter_mut().flatten() {
            if entry.kind == Kind::Device
                && ((entry.client == client && entry.handle == handle)
                    || (space_id != 0
                        && entry.gpu_id == gpu_id
                        && entry.default_space_id == space_id))
            {
                entry.default_pdb = directory;
            }
        }
        if space_id != 0 {
            self.refresh_virtual_roots_for_space(gpu_id, space_id);
        } else {
            self.refresh_virtual_roots_for_client(client);
        }
        status::OK
    }
    /// Returns `(default_space_id, default_pdb)` of an existing Device owned by `share_client`
    /// on `gpu_id` (used when another client allocates a Device with `hClientShare` pointing at it).
    pub fn shared_device_default_space(
        &self,
        share_client: u32,
        gpu_id: u32,
    ) -> Option<(u64, Option<PageDir>)> {
        self.shared_device_with_default_space(share_client, gpu_id)
            .map(|e| (e.default_space_id, e.default_pdb))
    }

    fn shared_device_with_default_space(&self, share_client: u32, gpu_id: u32) -> Option<&Entry> {
        if self.devices_live == 0 {
            return None;
        }
        if self.device_by_client_index.is_active() {
            let mut lowest: Option<usize> = None;
            self.device_by_client_index.find(share_client, 0, |slot| {
                if self.entries[slot].is_some_and(|e| {
                    e.client == share_client
                        && e.kind == Kind::Device
                        && e.gpu_id == gpu_id
                        && e.default_space_id != 0
                }) {
                    lowest = Some(lowest.map_or(slot, |l| l.min(slot)));
                }
                false
            });
            return self.entries[lowest?].as_ref();
        }
        self.entries.iter().flatten().find(|e| {
            e.client == share_client
                && e.kind == Kind::Device
                && e.gpu_id == gpu_id
                && e.default_space_id != 0
        })
    }
    /// Visits every live (non-pending) `DmaMapRecord` owned by `client` referencing `handle`
    /// as the virtual DMA object, memory handle, or resolved backing memory handle.
    pub fn for_each_dma_map_for_handle(
        &self,
        client: u32,
        handle: u32,
        mut f: impl FnMut(&DmaMapRecord),
    ) {
        // the indexes answer whether a record names the handle, so a free with none left (the usual case: the maps
        // went first) does not scan every record; client 0 is not indexed
        if client != 0 && !self.dma_maps_active_may_ref(client, handle) {
            return;
        }
        for rec in self.dma_maps.iter().flatten() {
            if !rec.pending_cleanup
                && rec.client == client
                && (rec.dma == handle || rec.memory == handle || rec.resolved_mem == handle)
            {
                f(rec);
            }
        }
    }
    /// Returns the Device (`0x80`) default VA space page directory, if recorded.
    pub fn device_default_directory(&self, client: u32, handle: u32) -> Option<PageDir> {
        self.find_device(client, handle)
            .and_then(|entry| entry.default_pdb)
    }
    /// The page directory recorded for an address space (`None`: none, or no such space).
    pub fn page_directory(&self, client: u32, handle: u32) -> Option<PageDir> {
        self.space_directory(client, handle)
    }
    /// Whether the `0x90f1` VA space `(client, handle)` may become the GPU VA space of the UVM
    /// GPU `gpu_id`: `nvGpuOpsDupAddressSpace` refuses a space of another device with
    /// `NV_ERR_OTHER_DEVICE_FOUND` (ogkm `nv_gpu_ops.c:2816-2817`). A page tree built for one GPU
    /// must never become the PDB of another GPU's space.
    pub fn uvm_space_on_gpu(&self, client: u32, handle: u32, gpu_id: u32) -> NvStatus {
        match self.find(client, handle) {
            None => status::OBJECT_NOT_FOUND,
            Some(entry) if entry.kind != Kind::VaSpace => status::INVALID_OBJECT_HANDLE,
            // 0: no GPU (unknown minor, or a space bound to none) never matches
            Some(entry) if gpu_id == 0 || entry.gpu_id != gpu_id => {
                crate::uvm::status::OTHER_DEVICE_FOUND
            }
            Some(_) => status::OK,
        }
    }
    pub fn page_directory_in_use(&self, space_id: u64, address: u64, sysmem: bool) -> bool {
        self.spaces.iter().flatten().any(|entry| {
            entry.space_id == space_id
                && entry
                    .directory
                    .is_some_and(|dir| dir.sysmem == sysmem && dir.address == address)
        })
    }
    /// Whether the page directory at `address` in that aperture is still the directory of a handle of
    /// `space_id` or of a channel on `gpu`.
    pub fn root_in_use(&self, space_id: u64, gpu: u32, address: u64, sysmem: bool) -> bool {
        self.page_directory_in_use(space_id, address, sysmem)
            || self.channels.root_in_use(gpu, address, sysmem)
    }

    /// Records (or with `None` forgets) the page directory of an externally owned
    /// address space across every live handle sharing its `space_id`: what
    /// `gvaspaceExternalRootDirCommit` `_nv034568rm` and
    /// `gvaspaceExternalRootDirRevoke` `_nv034570rm` leave in the space. The UVM side
    /// calls this from its `set_page_directory` and `unset_page_directory`; a context
    /// share or a channel in the space needs the directory (`rmapi::channel`).
    pub fn set_page_directory(
        &mut self,
        client: u32,
        handle: u32,
        directory: Option<PageDir>,
    ) -> NvStatus {
        let Some((space, space_id)) = self
            .find_space_entry(client, handle)
            .map(|entry| (entry.space, entry.space_id))
        else {
            return status::OBJECT_NOT_FOUND;
        };
        match space {
            Constructed::New(space) if space.externally_owned => {
                for entry in self.spaces.iter_mut().flatten() {
                    if entry.space_id == space_id {
                        entry.directory = directory;
                    }
                }
                let gpu = self
                    .find(client, handle)
                    .map(|e| e.gpu_id)
                    .or_else(|| self.ancestor_device(client, handle).map(|d| d.gpu_id))
                    .unwrap_or(0);
                self.refresh_virtual_roots_for_space(gpu, space_id);
                status::OK
            }
            _ => status::INVALID_ARGUMENT,
        }
    }
    /// The device at or above an object.
    pub fn ancestor_device(&self, client: u32, handle: u32) -> Option<Entry> {
        let mut entry = self.find(client, handle)?;
        for _ in 0..8 {
            if entry.kind == Kind::Device {
                return Some(entry);
            }
            entry = self.find(client, entry.parent)?;
        }
        None
    }
    fn p2p_mut(&mut self, client: u32, handle: u32) -> Option<&mut P2p> {
        self.p2p
            .iter_mut()
            .flatten()
            .find(|entry| entry.client == client && entry.handle == handle)
            .map(|entry| &mut entry.state)
    }

    pub fn sem_surf(&self, client: u32, handle: u32) -> Option<&SemaphoreSurfaceEntry> {
        let sid = self
            .find(client, handle)
            .filter(|e| e.kind == Kind::SemaphoreSurface)?
            .instance;
        self.sem_surfs.iter().flatten().find(|entry| {
            entry.client == client && entry.handle == handle && entry.semsurf_id == sid
        })
    }

    #[inline(never)]
    pub fn dup_sem_surf(
        &mut self,
        src_client: u32,
        src_handle: u32,
        dst_client: u32,
        dst_handle: u32,
    ) -> NvStatus {
        let Some(src) = self.sem_surf(src_client, src_handle).copied() else {
            return status::OK;
        };
        self.insert_sem_surf_copy_for(dst_client, dst_handle, &src)
    }

    #[inline(never)]
    pub fn insert_sem_surf_copy_for(
        &mut self,
        dst_client: u32,
        dst_handle: u32,
        src: &SemaphoreSurfaceEntry,
    ) -> NvStatus {
        if self.sem_surf(dst_client, dst_handle).is_some() {
            return status::INSERT_DUPLICATE_NAME;
        }
        if !self.find(dst_client, dst_handle).is_some_and(|entry| {
            entry.kind == Kind::SemaphoreSurface
                && entry.instance == src.semsurf_id
                && self.find_semsurf(entry.instance).is_some()
        }) {
            return status::OBJECT_NOT_FOUND;
        }
        #[cfg(test)]
        if self.fail_sem_surf_copy {
            return status::INSUFFICIENT_RESOURCES;
        }
        let Some(slot_idx) = self.sem_surfs.alloc_slot() else {
            return status::INSUFFICIENT_RESOURCES;
        };
        if !self.pin_semsurf_backings(src.sem_gpu, src.sem_backing, src.max_gpu, src.max_backing) {
            return status::INSUFFICIENT_RESOURCES;
        }
        self.sem_surfs[slot_idx] = Some(SemaphoreSurfaceEntry {
            client: dst_client,
            handle: dst_handle,
            ..*src
        });
        status::OK
    }

    #[inline(never)]
    pub fn clear_semsurf_slot(&mut self, idx: usize) {
        self.sem_surfs[idx] = None;
    }

    #[inline(never)]
    fn release_semsurf_alias(
        &mut self,
        client: u32,
        handle: u32,
        semsurf_id: Option<u32>,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
    ) {
        let Some(idx) = self.sem_surfs.iter().position(|slot| {
            slot.as_ref().is_some_and(|e| {
                e.client == client
                    && e.handle == handle
                    && semsurf_id.is_none_or(|sid| e.semsurf_id == sid)
            })
        }) else {
            return;
        };
        self.release_semsurf_slot(idx, os, engine);
    }

    /// Releases a removed semaphore surface handle: drops its alias and export pins, removes
    /// handle-scoped waiters, cancels its kernel event, and decrements the shared surface refcount.
    #[inline(never)]
    fn release_semsurf_object(
        &mut self,
        entry: &Entry,
        owner: u32,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
    ) {
        self.release_semsurf_alias(entry.client, entry.handle, Some(entry.instance), os, engine);
        if entry.instance != 0 {
            self.remove_semsurf_handle_waiters(entry.client, entry.handle, entry.instance, os);
            os.cancel_kernel_event(owner, entry.client, entry.handle);
            self.release_semsurf_ref(entry.instance, os, engine);
        }
    }
    /// Allocates a unique non-overlapping GPU VA for dynamic `NV01_MEMORY_VIRTUAL` (`0x70`)
    /// / `NVOS46` (`DMA_OFFSET_FIXED_FALSE` with `in_va == 0`) and compute `SMSKED_MESSAGE`
    /// mappings, avoiding all existing `dma_maps`, `Backing::Virtual`, and matching
    /// `Backing::QuarantinedVirtual` allocations.
    pub fn alloc_space_dma_va(
        &self,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        size: u64,
        align: u64,
    ) -> u64 {
        let align = align.max(0x1_0000);
        let len = size.max(0x1000).div_ceil(0x1000) * 0x1000;
        let mut cand = 0x40_0000_0000u64;
        loop {
            let cand_end = cand.saturating_add(len - 1);
            let mut next_cand: Option<u64> = None;
            if cand <= 0x0000_00ff_ffff_ffff && cand_end >= 0x0000_00f0_0000_0000 {
                let bumped = (0x0000_0100_0000_0000u64.saturating_add(align - 1)) & !(align - 1);
                if bumped > cand {
                    next_cand = Some(bumped);
                }
            }
            for rec in self.dma_maps.iter().flatten() {
                if dma_record_matches_space(rec, gpu, space_pdb, space_id) && rec.size != 0 {
                    let r_end = rec.va.saturating_add(rec.size - 1);
                    if cand <= r_end && cand_end >= rec.va {
                        let bumped =
                            (r_end.saturating_add(1).saturating_add(align - 1)) & !(align - 1);
                        if bumped > cand {
                            next_cand = Some(next_cand.map_or(bumped, |n| n.max(bumped)));
                        }
                    }
                }
            }
            for obj in self.memory.objects.iter().flatten() {
                if obj.gpu == gpu {
                    let ext_opt = match obj.backing {
                        Backing::Virtual {
                            range: Some(ext), ..
                        } => Some(ext),
                        Backing::QuarantinedVirtual {
                            space_pdb: q_pdb,
                            space_id: q_sid,
                            range: ext,
                        } if memory::hw_space_matches(
                            obj.gpu, q_pdb, q_sid, gpu, space_pdb, space_id,
                        ) =>
                        {
                            Some(ext)
                        }
                        _ => None,
                    };
                    if let Some(ext) = ext_opt {
                        if cand <= ext.last && cand_end >= ext.base {
                            let bumped = (ext.last.saturating_add(1).saturating_add(align - 1))
                                & !(align - 1);
                            if bumped > cand {
                                next_cand = Some(next_cand.map_or(bumped, |n| n.max(bumped)));
                            }
                        }
                    }
                }
            }
            match next_cand {
                Some(b) => cand = b,
                None => return cand,
            }
        }
    }
    pub(super) fn has_overlapping_quarantined_va(
        &self,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        end: u64,
    ) -> bool {
        va < end
            && self.memory.has_quarantined()
            && self.memory.objects.iter().flatten().any(|obj| {
                matches!(
                    obj.backing,
                    Backing::QuarantinedVirtual {
                        space_pdb: q_pdb,
                        space_id: q_sid,
                        range,
                    } if memory::hw_space_matches(obj.gpu, q_pdb, q_sid, gpu, space_pdb, space_id)
                        && va <= range.last
                        && range.base < end
                )
            })
    }

    #[inline(always)]
    fn dma_map_ref_bucket(client: u32, handle: u32) -> usize {
        let h = client
            .wrapping_mul(0x9e37_79b1)
            .wrapping_add(handle.wrapping_mul(0x85eb_ca77));
        ((h ^ (h >> 16)) as usize) & (DMA_MAP_REF_BUCKETS - 1)
    }

    fn dma_map_refs_ensure(&mut self) -> bool {
        if self.dma_map_refs_disabled {
            return false;
        }
        if self.dma_map_ref_buckets.is_empty() {
            for _ in 0..DMA_MAP_REF_BUCKETS {
                if !self.dma_map_ref_buckets.try_push(0) {
                    self.dma_map_refs_disabled = true;
                    return false;
                }
            }
        }
        self.dma_map_ref_buckets.len() == DMA_MAP_REF_BUCKETS
    }

    #[inline]
    fn dma_maps_active_may_ref(&self, client: u32, handle: u32) -> bool {
        if self.dma_maps_live <= self.dma_maps_pending || client == 0 {
            return false;
        }
        // `map_memory_dma` accepts `hDma == 0` with a valid client/Device/backing handle; zero
        // handles are not bucket-indexed, so fall back to a conservative scan when any active
        // mapping exists while keeping O(1) bucket lookup for non-zero keys.
        if handle == 0 {
            return true;
        }
        if self.dma_map_refs_disabled || self.dma_map_ref_buckets.len() != DMA_MAP_REF_BUCKETS {
            return true;
        }
        if self.dma_map_ref_buckets[Self::dma_map_ref_bucket(client, handle)] == 0 {
            return false;
        }
        // The 1024 counters are all non-zero once a few thousand mappings live (every allocation of a Vulkan heap is
        // mapped), and each free then scanned every record. The indexes say whether a live record names the handle.
        let (by_dma, by_memory, by_resolved) = (
            &self.dma_maps_by_dma,
            &self.dma_maps_by_memory,
            &self.dma_maps_by_resolved,
        );
        if !(by_dma.is_active() && by_memory.is_active() && by_resolved.is_active()) {
            return true;
        }
        let names = |slot: usize| {
            self.dma_maps[slot].is_some_and(|rec| {
                !rec.pending_cleanup
                    && rec.client == client
                    && (rec.dma == handle || rec.memory == handle || rec.resolved_mem == handle)
            })
        };
        by_dma.find(client, handle, names).is_some()
            || by_memory.find(client, handle, names).is_some()
            || by_resolved.find(client, handle, names).is_some()
    }

    /// Reserves a `dma_maps` slot for `(client, dma, memory, va)` before modifying page tables.
    /// Rejects any overlapping interval in the same `(gpu, space_pdb, space_id)` (including
    /// `Backing::QuarantinedVirtual` extents) or `(client, dma)` unless it is an exact same-key,
    /// same-size non-cleanup remap.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_dma_map(
        &mut self,
        client: u32,
        dma: u32,
        memory: u32,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        size: u64,
    ) -> Result<(), NvStatus> {
        let end = va.checked_add(size).ok_or(status::INVALID_ARGUMENT)?;
        if self.has_overlapping_quarantined_va(gpu, space_pdb, space_id, va, end) {
            return Err(status::INVALID_ARGUMENT);
        }
        let mut exact_match = false;
        let mut check = |slot: &DmaMapRecord| -> Result<(), NvStatus> {
            if slot.size == 0 {
                if !slot.pending_cleanup
                    && slot.client == client
                    && slot.dma == dma
                    && slot.memory == memory
                    && slot.va == va
                    && slot.gpu == gpu
                    && slot.space_pdb == space_pdb
                    && slot.space_id == space_id
                {
                    exact_match = true;
                }
                return Ok(());
            }
            let same_space = dma_record_matches_space(slot, gpu, space_pdb, space_id)
                || (slot.client != 0 && slot.client == client && slot.dma == dma);
            if !same_space {
                return Ok(());
            }
            let s_end = slot.va.saturating_add(slot.size);
            if slot.va < end && s_end > va {
                if !slot.pending_cleanup
                    && slot.client == client
                    && slot.dma == dma
                    && slot.memory == memory
                    && slot.va == va
                    && slot.size == size
                    && slot.gpu == gpu
                    && slot.space_pdb == space_pdb
                    && slot.space_id == space_id
                {
                    exact_match = true;
                } else {
                    return Err(status::INVALID_ARGUMENT);
                }
            }
            Ok(())
        };
        let candidates = self.dma_maps_meeting(gpu, space_pdb, space_id, va, end);
        self.each_dma_map_of(candidates, client, dma, &mut check)?;
        if exact_match {
            return Ok(());
        }
        if self
            .dma_map_push(DmaMapRecord {
                client,
                dma,
                memory,
                resolved_mem: 0,
                gpu,
                space_pdb,
                space_id,
                va,
                size: 0,
                phys_gpu: 0,
                phys_size: 0,
                phys_backing: None,
                pending_cleanup: false,
                hw_mapped: false,
                mem_mapper: false,
                dma_sparse: false,
                made: None,
            })
            .is_none()
        {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        Ok(())
    }
    /// Releases a `size == 0` reservation made by [`Self::reserve_dma_map`] if the mapping
    /// failed before committing; leaves any existing committed mapping intact.
    pub fn cancel_dma_map(&mut self, client: u32, dma: u32, va: u64) {
        if !self.dma_maps_active_may_ref(client, dma) {
            return;
        }
        if let Some(idx) = self.dma_map_lowest(client, dma, |r| {
            !r.pending_cleanup && r.va == va && r.size == 0
        }) {
            let _ = self.dma_map_clear(idx);
        }
    }

    /// The lowest `dma_maps` slot of `(client, dma)` whose record `pred` accepts: the one a scan in slot order finds
    /// first, through `dma_maps_by_dma` (every record is in it) while that is active.
    fn dma_map_lowest(
        &self,
        client: u32,
        dma: u32,
        pred: impl Fn(&DmaMapRecord) -> bool,
    ) -> Option<usize> {
        let hit = |rec: &DmaMapRecord| rec.client == client && rec.dma == dma && pred(rec);
        if self.dma_maps_by_dma.is_active() {
            return self.dma_maps_by_dma.lowest(client, dma, |idx| {
                self.dma_maps[idx].is_some_and(|r| hit(&r))
            });
        }
        self.dma_maps
            .iter()
            .position(|slot| slot.is_some_and(|r| hit(&r)))
    }

    /// Which DMA-map records a map at `[va, end)` in the address space `(gpu, space_pdb, space_id)` must be checked
    /// against: [`DmaMapCandidates::OfHandle`], the records of `(client, dma)`, when no map
    /// of the space meets the range (only a record of the handle can then meet it or be the same mapping), else
    /// [`DmaMapCandidates::All`].
    fn dma_maps_meeting(
        &mut self,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        end: u64,
    ) -> DmaMapCandidates {
        if !self.dma_maps_by_dma.is_active() {
            return DmaMapCandidates::All;
        }
        let Self {
            memory,
            dma_maps,
            dma_maps_live,
            dma_maps_by_sid,
            dma_maps_sid_live,
            dma_maps_by_pdb,
            dma_maps_pdb_live,
            dma_maps_by_dma,
            dma_maps_dma_live,
            dma_maps_nosid_pdb_live,
            ..
        } = self;
        let meets = memory.dma_maps_may_meet(gpu, space_pdb, space_id, va, end, |push| {
            push_matching_dma_maps_in(
                dma_maps,
                *dma_maps_live,
                dma_maps_by_sid,
                *dma_maps_sid_live,
                dma_maps_by_pdb,
                *dma_maps_pdb_live,
                dma_maps_by_dma,
                *dma_maps_dma_live,
                *dma_maps_nosid_pdb_live,
                true,
                gpu,
                space_pdb,
                space_id,
                None,
                push,
            )
        });
        if meets {
            DmaMapCandidates::All
        } else {
            DmaMapCandidates::OfHandle
        }
    }

    /// Runs `check` on each live DMA-map record `candidates` names (every one, or those of `(client, dma)`), until it
    /// fails.
    fn each_dma_map_of(
        &self,
        candidates: DmaMapCandidates,
        client: u32,
        dma: u32,
        mut check: impl FnMut(&DmaMapRecord) -> Result<(), NvStatus>,
    ) -> Result<(), NvStatus> {
        match candidates {
            DmaMapCandidates::All => {
                for rec in self.dma_maps.iter().flatten() {
                    check(rec)?;
                }
            }
            DmaMapCandidates::OfHandle => {
                let mut res = Ok(());
                self.dma_maps_by_dma.find(client, dma, |idx| {
                    if let Some(rec) = self.dma_maps[idx] {
                        if rec.client == client && rec.dma == dma {
                            res = check(&rec);
                        }
                    }
                    res.is_err()
                });
                res?;
            }
        }
        Ok(())
    }
    #[inline(never)]
    pub fn record_dma_map(&mut self, rec: DmaMapRecord) -> Result<Option<DmaMapRecord>, NvStatus> {
        if rec.size == 0 && !rec.pending_cleanup {
            self.cancel_dma_map(rec.client, rec.dma, rec.va);
            return Ok(None);
        }
        let mut demote_idx = None;
        if !rec.pending_cleanup {
            let end = rec
                .va
                .checked_add(rec.size)
                .ok_or(status::INVALID_ARGUMENT)?;
            if self.dma_maps_live > 0 {
                let check = |existing: &DmaMapRecord| -> Result<(), NvStatus> {
                    if existing.size == 0 {
                        return Ok(());
                    }
                    let same_space =
                        dma_record_matches_space(existing, rec.gpu, rec.space_pdb, rec.space_id)
                            || (existing.client != 0
                                && existing.client == rec.client
                                && existing.dma == rec.dma);
                    if !same_space {
                        return Ok(());
                    }
                    let e_end = existing.va.saturating_add(existing.size);
                    if existing.va < end && e_end > rec.va {
                        let exact = !existing.pending_cleanup
                            && existing.client == rec.client
                            && existing.dma == rec.dma
                            && existing.memory == rec.memory
                            && existing.va == rec.va
                            && existing.size == rec.size
                            && existing.gpu == rec.gpu
                            && existing.space_pdb == rec.space_pdb
                            && existing.space_id == rec.space_id;
                        if !exact {
                            return Err(status::INVALID_ARGUMENT);
                        }
                    }
                    Ok(())
                };
                let candidates =
                    self.dma_maps_meeting(rec.gpu, rec.space_pdb, rec.space_id, rec.va, end);
                self.each_dma_map_of(candidates, rec.client, rec.dma, check)?;
                let same = self.dma_map_lowest(rec.client, rec.dma, |e| {
                    !e.pending_cleanup
                        && e.memory == rec.memory
                        && e.va == rec.va
                        && e.gpu == rec.gpu
                        && e.space_pdb == rec.space_pdb
                        && e.space_id == rec.space_id
                });
                if let Some((idx, existing)) = same.and_then(|i| Some((i, self.dma_maps[i]?))) {
                    self.dma_map_set(idx, rec);
                    return Ok(Some(existing));
                }
            }
        } else if rec.size != 0 {
            let end = rec
                .va
                .checked_add(rec.size)
                .ok_or(status::INVALID_ARGUMENT)?;
            if self.dma_maps_live > self.dma_maps_pending {
                for idx in 0..self.dma_maps.len() {
                    if let Some(existing) = self.dma_maps[idx] {
                        let same_space = dma_record_matches_space(
                            &existing,
                            rec.gpu,
                            rec.space_pdb,
                            rec.space_id,
                        );
                        if !existing.pending_cleanup
                            && existing.size != 0
                            && same_space
                            && existing.va < end
                            && existing.va.saturating_add(existing.size) > rec.va
                        {
                            let existing_end = existing.va.saturating_add(existing.size);
                            let merged_va = existing.va.min(rec.va);
                            let merged_size = existing_end.max(end).saturating_sub(merged_va);
                            let same_backing = existing.phys_backing.is_none()
                                || existing.phys_backing == rec.phys_backing;
                            if same_backing {
                                self.dma_map_set(
                                    idx,
                                    DmaMapRecord {
                                        va: merged_va,
                                        size: merged_size,
                                        ..rec
                                    },
                                );
                                return Ok(Some(existing));
                            } else {
                                // Distinct backings: defer demoting `existing` until `dma_map_push`
                                // succeeds so `INSUFFICIENT_RESOURCES` never partially mutates state.
                                demote_idx = Some(idx);
                                break;
                            }
                        }
                    }
                }
            }
        }
        #[cfg(test)]
        if self.fail_dma_map_record {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        if self.dma_map_push(rec).is_none() {
            return Err(status::INSUFFICIENT_RESOURCES);
        }
        if let Some(idx) = demote_idx {
            if let Some(mut existing) = self.dma_maps[idx] {
                // Keep `existing`'s full span and backing pin in its own pending-cleanup record
                // alongside `rec` so neither untouched extents nor either backing pin is leaked.
                existing.pending_cleanup = true;
                existing.memory = 0;
                existing.resolved_mem = 0;
                if !existing.dma_sparse {
                    existing.client = 0;
                    existing.dma = 0;
                }
                self.dma_map_set(idx, existing);
            }
        }
        Ok(None)
    }
    /// Demotes a live `DmaMapRecord` in place to `pending_cleanup` (reusing its existing slab slot
    /// so it cannot fail with OOM) while expanding its span to at least `full_span`.
    #[inline(never)]
    pub fn demote_dma_map_pending(
        &mut self,
        old: &DmaMapRecord,
        full_span: u64,
        hw_mapped: bool,
    ) -> bool {
        if self.dma_maps_live <= self.dma_maps_pending {
            return false;
        }
        for idx in 0..self.dma_maps.len() {
            if let Some(mut rec) = self.dma_maps[idx] {
                if !rec.pending_cleanup
                    && rec.client == old.client
                    && rec.dma == old.dma
                    && rec.memory == old.memory
                    && rec.gpu == old.gpu
                    && rec.space_pdb == old.space_pdb
                    && rec.space_id == old.space_id
                    && rec.va == old.va
                    && rec.size == old.size
                {
                    rec.pending_cleanup = true;
                    rec.memory = 0;
                    rec.resolved_mem = 0;
                    rec.size = rec.size.max(full_span);
                    rec.hw_mapped |= hw_mapped;
                    if !rec.dma_sparse {
                        rec.client = 0;
                        rec.dma = 0;
                    }
                    self.dma_map_set(idx, rec);
                    return true;
                }
            }
        }
        false
    }
    /// Returns `Some((other_client, other_handle))` if another live (non-orphan) memory handle
    /// besides `(client, handle)` shares the same `FLAG_SPARSE` `Backing::Virtual` reservation
    /// `(gpu, space_pdb, space_id, ext)`.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn has_other_sparse_virtual_ref(
        &self,
        client: u32,
        handle: u32,
        gpu: u32,
        space: u32,
        space_pdb: u64,
        space_id: u64,
        ext: memory::Extent,
        is_duped: bool,
    ) -> Option<(u32, u32)> {
        let target_explicit_new = self
            .find_space_entry(client, space)
            .is_some_and(|e| matches!(e.space, Constructed::New(_)));
        self.memory.has_other_sparse_virtual_stamped(
            client,
            handle,
            gpu,
            ext,
            |other_c, other_h, other_s, other_d, stamp| {
                let resolved = if stamp.stamped {
                    stamp.valid.then_some((
                        stamp.gpu,
                        stamp.explicit_new,
                        stamp.space_pdb,
                        stamp.space_id,
                    ))
                } else {
                    resolve_hw_root_in(
                        &self.spaces,
                        &self.space_index,
                        self.spaces_live,
                        &self.entries,
                        &self.entry_index,
                        &self.device_by_client_index,
                        self.devices_live,
                        other_c,
                        other_h,
                        gpu,
                        other_s,
                        None,
                    )
                };
                if let Some((o_gpu, o_explicit_new, o_pdb, o_sid)) = resolved {
                    if hw_root_matches(
                        o_gpu,
                        o_explicit_new,
                        o_pdb,
                        o_sid,
                        gpu,
                        target_explicit_new,
                        space_pdb,
                        space_id,
                    ) {
                        return true;
                    }
                }
                let other_sid = if stamp.stamped && stamp.valid {
                    stamp.space_id
                } else {
                    self.resolve_space_id(other_c, other_s, 0, other_h)
                };
                if other_c == client
                    && other_s == space
                    && (other_s != 0 || space_id == 0 || other_sid == 0)
                {
                    return true;
                }
                if (other_d || is_duped)
                    && other_s == space
                    && other_s != 0
                    && self.space_id_of(other_c, other_s) == 0
                {
                    return true;
                }
                false
            },
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn has_overlapping_dma_map_in_space(
        &self,
        client: u32,
        dma: u32,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        end: u64,
        pending_cleanup: bool,
    ) -> bool {
        if pending_cleanup {
            if self.dma_maps_pending == 0 {
                return false;
            }
        } else if self.dma_maps_live <= self.dma_maps_pending {
            return false;
        }
        self.dma_maps.iter().flatten().any(|rec| {
            rec.pending_cleanup == pending_cleanup
                && rec.overlaps(va, end)
                && (dma_record_matches_space(rec, gpu, space_pdb, space_id)
                    || (rec.client != 0 && rec.client == client && rec.dma == dma))
        })
    }

    pub(super) fn reserve_unconfirmed_dma_map(&mut self, record: DmaMapRecord) -> Option<usize> {
        #[cfg(test)]
        if self.fail_dma_map_record {
            return None;
        }
        self.dma_map_push(record)
    }

    pub(super) fn unconfirmed_dma_map_backing(&self, slot: usize) -> (u32, Backing) {
        let record = self.dma_maps[slot]
            .as_ref()
            .expect("reserved Memory Mapper MAP");
        (
            record.phys_gpu,
            record.phys_backing.expect("pinned MAP backing"),
        )
    }

    pub(super) fn discard_unconfirmed_dma_map(&mut self, slot: usize) {
        let _ = self.dma_map_clear(slot);
    }

    /// The reserved record becomes that of a bind, and keeps its pin.
    pub(super) fn commit_bind(&mut self, slot: usize, bound: BoundMemory, dma_sparse: bool) {
        let record = self.dma_maps[slot].expect("reserved Memory Mapper MAP");
        self.dma_map_set(
            slot,
            DmaMapRecord {
                memory: bound.memory,
                resolved_mem: bound.resolved_mem,
                made: bound.made,
                pending_cleanup: false,
                hw_mapped: true,
                dma_sparse,
                ..record
            },
        );
    }

    /// Before a memory mapper unmaps `[va, end)` of `(client, dma)`: no mapping of the RM API may be there. A bind that
    /// goes on at both ends of the range becomes two, so that [`Self::cut_binds`] cannot fail; [`Self::join_bind`]
    /// undoes that.
    pub(super) fn split_bind(
        &mut self,
        (client, dma): (u32, u32),
        (gpu, space_pdb, space_id): (u32, u64, u64),
        va: u64,
        end: u64,
    ) -> Result<Option<SplitBind>, NvStatus> {
        let mut around = None;
        for (idx, rec) in self.dma_maps.iter().enumerate() {
            let Some(rec) = rec.filter(|rec| !rec.pending_cleanup && rec.overlaps(va, end)) else {
                continue;
            };
            let in_space = dma_record_matches_space(&rec, gpu, space_pdb, space_id);
            if !rec.is_bind() && (in_space || (rec.client, rec.dma) == (client, dma)) {
                return Err(status::INVALID_ARGUMENT);
            }
            if in_space && rec.va < va && rec.va.saturating_add(rec.size) > end {
                around = Some((idx, rec));
            }
        }
        let Some((idx, rec)) = around else {
            return Ok(None);
        };
        let left = va - rec.va;
        let backing = rec.phys_backing.ok_or(status::INVALID_STATE)?;
        if !self.memory.pin_bind(rec.phys_gpu, backing) {
            return Err(status::NO_MEMORY);
        }
        let Some(right) = self.reserve_unconfirmed_dma_map(rec.skip(left)) else {
            self.memory.unpin_export(rec.phys_gpu, backing);
            return Err(status::NO_MEMORY);
        };
        self.dma_map_set(idx, DmaMapRecord { size: left, ..rec });
        Ok(Some(SplitBind {
            left: idx,
            right,
            whole: rec,
        }))
    }

    /// The unmap that [`Self::split_bind`] prepared has failed: the bind is one record with one pin again.
    pub(super) fn join_bind(&mut self, split: SplitBind) {
        let _ = self.dma_map_clear(split.right);
        if let Some(backing) = split.whole.phys_backing {
            self.memory.unpin_export(split.whole.phys_gpu, backing);
        }
        self.dma_map_set(split.left, split.whole);
    }

    /// Takes `[va, end)`, whose entries are gone, out of the binds. The memory of a bind that ends may be freed.
    pub(super) fn cut_binds(
        &mut self,
        os: &mut dyn OsMemory,
        engine: &mut dyn Engine,
        (gpu, space_pdb, space_id): (u32, u64, u64),
        va: u64,
        end: u64,
    ) {
        for idx in 0..self.dma_maps.len() {
            let Some(rec) = self.dma_maps[idx].filter(|rec| {
                rec.is_bind()
                    && rec.overlaps(va, end)
                    && dma_record_matches_space(rec, gpu, space_pdb, space_id)
            }) else {
                continue;
            };
            if rec.va < va {
                self.dma_map_set(
                    idx,
                    DmaMapRecord {
                        size: va - rec.va,
                        ..rec
                    },
                );
            } else if rec.va.saturating_add(rec.size) > end {
                self.dma_map_set(idx, rec.skip(end - rec.va));
            } else {
                let _ = self.dma_map_clear(idx);
                if let Some(backing) = rec.phys_backing {
                    self.unpin_and_release_backing(
                        os,
                        engine,
                        rec.phys_gpu,
                        rec.phys_size,
                        backing,
                    );
                }
            }
        }
        self.retry_pending_native_root_releases(engine);
    }

    pub(super) fn commit_unconfirmed_dma_map(&mut self, slot: usize, size: u64, dma_sparse: bool) {
        let mut record = self.dma_maps[slot].expect("reserved Memory Mapper MAP");
        // Entries that nobody writes again may point to the memory.
        if let Some(backing) = record.phys_backing {
            self.memory.end_return(backing);
        }
        if !dma_sparse {
            record.client = 0;
            record.dma = 0;
        }
        record.size = size;
        record.hw_mapped = true;
        record.dma_sparse = dma_sparse;
        self.dma_map_set(slot, record);
    }

    pub fn has_overlapping_dma_map(&self, client: u32, dma: u32, va: u64, size: u64) -> bool {
        if size == 0 || self.dma_maps_live == 0 {
            return false;
        }
        let end = va.saturating_add(size);
        self.dma_maps.iter().flatten().any(|rec| {
            rec.client == client
                && rec.dma == dma
                && rec.size != 0
                && rec.va < end
                && rec.va.saturating_add(rec.size) > va
        })
    }
    pub fn find_dma_map(
        &self,
        client: u32,
        dma: u32,
        memory: u32,
        va: u64,
    ) -> Option<DmaMapRecord> {
        if !self.dma_maps_active_may_ref(client, dma) {
            return None;
        }
        let idx = self.dma_map_lowest(client, dma, |rec| {
            !rec.pending_cleanup
                && rec.va == va
                && rec.size != 0
                && (memory == 0 || rec.memory == memory)
        })?;
        self.dma_maps[idx]
    }
    pub fn consume_dma_map(
        &mut self,
        client: u32,
        dma: u32,
        memory: u32,
        va: u64,
        size: u64,
    ) -> Option<(DmaMapRecord, bool)> {
        if !self.dma_maps_active_may_ref(client, dma) {
            return None;
        }
        let idx = self.dma_map_lowest(client, dma, |rec| {
            !rec.pending_cleanup
                && rec.va == va
                && rec.size != 0
                && (memory == 0 || rec.memory == memory)
        })?;
        let rec = self.dma_maps[idx]?;
        let removed_full = size == 0 || size >= rec.size;
        if removed_full {
            let _ = self.dma_map_clear(idx);
        } else {
            self.dma_map_set(idx, rec.skip(size));
        }
        Some((rec, removed_full))
    }
    pub fn take_dma_map(
        &mut self,
        client: u32,
        dma: u32,
        va: u64,
        size: u64,
    ) -> Option<DmaMapRecord> {
        self.consume_dma_map(client, dma, 0, va, size)
            .map(|(r, _)| r)
    }
    /// The device above a device or subdevice entry.
    fn device_of(&self, entry: &Entry) -> Option<Entry> {
        match entry.kind {
            Kind::Device => Some(*entry),
            Kind::Subdevice => self.find(entry.client, entry.parent),
            _ => None,
        }
    }
    pub fn remove_entry(&mut self, client: u32, handle: u32) -> Option<Entry> {
        self.remove(client, handle)
    }
    /// Takes `entry`, just cleared from `entries[slot]`, out of the indexes and counts [`Self::insert_entry`] put
    /// it in.
    fn unindex_entry(&mut self, slot: usize, entry: &Entry) {
        self.entry_index.remove(entry.client, entry.handle, slot);
        if entry.kind == Kind::ContextDma {
            self.ctxdmas_live = self.ctxdmas_live.saturating_sub(1);
        }
        if entry.kind == Kind::Device {
            self.device_by_client_index.remove(entry.client, 0, slot);
            self.devices_live = self.devices_live.saturating_sub(1);
        }
    }
    pub fn has_client_gpu_backing_ref(&self, client: u32, gpu_id: u32) -> bool {
        if client == 0 || gpu_id == 0 {
            return false;
        }
        (self.dma_maps_live > 0
            && self
                .dma_maps
                .iter()
                .flatten()
                .any(|rec| rec.client == client && (rec.gpu == gpu_id || rec.phys_gpu == gpu_id)))
            || self
                .pending_evictions
                .iter()
                .flatten()
                .any(|(source, _)| source.client == client && source.gpu == gpu_id)
            || self.sem_surfs.iter().flatten().any(|entry| {
                entry.client == client && (entry.sem_gpu == gpu_id || entry.max_gpu == gpu_id)
            })
    }
    pub fn remove_client(&mut self, os: &mut dyn OsMemory, client: u32) {
        self.remove_client_inner(os, client, None);
    }

    pub fn remove_client_with_engine(
        &mut self,
        os: &mut dyn OsMemory,
        client: u32,
        engine: &mut dyn Engine,
    ) {
        self.remove_client_inner(os, client, Some(engine));
    }

    fn remove_client_inner(
        &mut self,
        os: &mut dyn OsMemory,
        client: u32,
        mut engine: Option<&mut dyn Engine>,
    ) {
        if client == 0 {
            return;
        }
        if self.spaces_live > 0 {
            for idx in 0..self.spaces.len() {
                if self.spaces[idx].is_some_and(|entry| entry.client == client) {
                    let removed = self.clear_space_slot(idx);
                    if let Some(old) = removed {
                        let gpu = self
                            .find(client, old.handle)
                            .map(|e| e.gpu_id)
                            .or_else(|| self.ancestor_device(client, old.handle).map(|d| d.gpu_id))
                            .unwrap_or(0);
                        if let Some(engine) = engine.as_mut() {
                            self.release_native_space_root(
                                old.space_id,
                                old.directory,
                                gpu,
                                &mut **engine,
                            );
                        }
                    }
                }
            }
        }
        if self.p2p_live > 0 {
            for idx in 0..self.p2p.len() {
                if self.p2p[idx].is_some_and(|entry| entry.client == client)
                    && let Some(entry) = self.p2p.clear_slot(idx)
                {
                    self.memory.end_p2p_registrations(client, entry.handle);
                    self.p2p_live = self.p2p_live.saturating_sub(1);
                }
            }
        }
        if self.p2p_links_live > 0 {
            for idx in 0..self.p2p_links.len() {
                if self.p2p_links[idx].is_some_and(|entry| entry.client == client)
                    && self.p2p_links.clear_slot(idx).is_some()
                {
                    self.p2p_links_live = self.p2p_links_live.saturating_sub(1);
                }
            }
        }
        for slot in self.cap_sessions.iter_mut() {
            if let Some(session) = *slot {
                if session.client == client {
                    *slot = None;
                    if session.token != 0 {
                        os.release_cap(session.token);
                    }
                }
            }
        }
        for idx in 0..self.entries.len() {
            if let Some(entry) = self.entries[idx] {
                if entry.client == client {
                    let _ = self.entries.clear_slot(idx);
                    self.unindex_entry(idx, &entry);
                    if entry.kind == Kind::SemaphoreSurface {
                        if let Some(engine) = engine.as_mut() {
                            self.release_semsurf_object(&entry, entry.gpu_id, os, &mut **engine);
                        } else {
                            let mut no_eng = channel::NoEngine;
                            self.release_semsurf_object(&entry, entry.gpu_id, os, &mut no_eng);
                        }
                    }
                }
            }
        }
    }
    pub fn remove_gpu(&mut self, gpu_id: u32) {
        self.remove_gpu_except(gpu_id, |_| false);
    }
    pub fn remove_gpu_except(
        &mut self,
        gpu_id: u32,
        mut should_skip_client: impl FnMut(u32) -> bool,
    ) {
        if gpu_id == 0 {
            return;
        }
        self.events.clear_host_trigger_marks(gpu_id);
        for idx in 0..self.entries.len() {
            if let Some(entry) = self.entries[idx] {
                if entry.gpu_id == gpu_id && !should_skip_client(entry.client) {
                    let _ = self.entries.clear_slot(idx);
                    self.unindex_entry(idx, &entry);
                    let (c, h) = (entry.client, entry.handle);
                    while let Some(s_slot) = self.space_slot(c, h) {
                        let _ = self.clear_space_slot(s_slot);
                    }
                    // no later free finds the entry; the surface must not go here, callbacks queued for it are to run
                    self.semsurfs_orphaned |= entry.kind == Kind::SemaphoreSurface;
                }
            }
        }
    }
    fn remove(&mut self, client: u32, handle: u32) -> Option<Entry> {
        self.remove_inner(client, handle, None)
    }

    pub fn remove_with_engine(
        &mut self,
        client: u32,
        handle: u32,
        engine: &mut dyn Engine,
    ) -> Option<Entry> {
        self.remove_inner(client, handle, Some(engine))
    }

    fn remove_inner(
        &mut self,
        client: u32,
        handle: u32,
        mut engine: Option<&mut dyn Engine>,
    ) -> Option<Entry> {
        let entry = self.entry_slot(client, handle).and_then(|slot| {
            let entry = self.entries.clear_slot(slot)?;
            self.unindex_entry(slot, &entry);
            Some(entry)
        });
        if entry.is_none_or(|e| e.kind != Kind::Memory) {
            let mut removed_sid = 0u64;
            let mut removed_native = None;
            while let Some(s_slot) = self.space_slot(client, handle) {
                if let Some(old) = self.clear_space_slot(s_slot) {
                    removed_sid = old.space_id;
                    incoming_space_root(old, &mut removed_native);
                }
            }
            if removed_sid != 0 {
                let gpu = entry.map_or(0, |e| e.gpu_id);
                self.refresh_virtual_roots_for_space(gpu, removed_sid);
                if let Some((sid, directory)) = removed_native {
                    if let Some(engine) = engine.as_mut() {
                        self.release_native_space_root(sid, directory, gpu, &mut **engine);
                    }
                }
            }
            if let Some(dev) = entry.filter(|e| e.kind == Kind::Device) {
                if dev.default_space_id != 0 {
                    self.refresh_virtual_roots_for_space(dev.gpu_id, dev.default_space_id);
                } else if self.memory.has_zero_sid_virtuals() {
                    self.refresh_virtual_roots_for_client(client);
                }
            }
            if self.p2p_live > 0 {
                for idx in 0..self.p2p.len() {
                    if self.p2p[idx].is_some_and(|e| e.client == client && e.handle == handle)
                        && self.p2p.clear_slot(idx).is_some()
                    {
                        self.memory.end_p2p_registrations(client, handle);
                        self.p2p_live = self.p2p_live.saturating_sub(1);
                    }
                }
            }
            if self.p2p_links_live > 0 {
                for idx in 0..self.p2p_links.len() {
                    if self.p2p_links[idx].is_some_and(|e| e.client == client && e.handle == handle)
                        && self.p2p_links.clear_slot(idx).is_some()
                    {
                        self.p2p_links_live = self.p2p_links_live.saturating_sub(1);
                    }
                }
            }
        }
        entry
    }
}

/// The space a device of VA mode 0 or 1 is constructed with, on its chip's format: what
/// stock's `pDevice->pVASpace` is, for the client's view and for the instance block alike.
fn device_default_space(gpus: &GpuTable, device: &Entry) -> VaSpace {
    gpus.facts(device.gpu_id)
        .map_or(VaSpace::DEVICE_DEFAULT, GpuFacts::default_space)
}

/// The other objects of a client as the channel classes look them up.
struct View<'a, A: RmAlloc> {
    entries: &'a [Option<Entry>],
    spaces: &'a [Option<SpaceEntry>],
    memory: &'a memory::Table<A>,
    /// The GPUs, for the default space of the device.
    gpus: &'a GpuTable,
    /// The device above the object of the request.
    device: Option<Entry>,
}

impl<A: RmAlloc> Resolver for View<'_, A> {
    fn space(&self, client: u32, handle: u32) -> Result<SpaceInfo, NvStatus> {
        if handle == 0 {
            // The default space of the device; a device in MULTIPLE_VASPACES mode has none.
            return match self.device {
                Some(device) if device.va_mode != 2 && device.va_plain => Ok(SpaceInfo {
                    handle: 0,
                    // The same space as the index-3 alias names. `kgmmuInstBlkVaLimitGet`
                    // writes `vaspaceGetVaLimit` of it at 0x208, so on a version 1 chip the
                    // limit is 40 bits for both selectors.
                    space: device_default_space(self.gpus, &device),
                    space_id: device.default_space_id,
                    directory: None,
                }),
                _ => Err(status::INVALID_STATE),
            };
        }
        if handle == client {
            // The client's own object is not an address space.
            return Err(status::INVALID_OBJECT_HANDLE);
        }
        let entry = self
            .entries
            .iter()
            .flatten()
            .find(|entry| entry.client == client && entry.handle == handle)
            .ok_or(status::OBJECT_NOT_FOUND)?;
        if entry.kind != Kind::VaSpace {
            return Err(status::INVALID_OBJECT_HANDLE);
        }
        // A space of another GPU of the client is refused. Stock's lookup
        // (`vaspaceGetByHandleOrDeviceDefault`) does not compare GPUs; the first per-GPU
        // read of the space (`gvaspaceGetGpuState`) asserts for a GPU outside its
        // `gpuMask` and returns NULL, which `gvaspaceGetPageDirBase` then dereferences
        // for a space that is not externally owned. INVALID_STATE is the status
        // `kctxshareInitCommon` gives a space with no page directory for the GPU.
        if self
            .device
            .is_some_and(|device| device.gpu_id != entry.gpu_id)
        {
            return Err(status::INVALID_STATE);
        }
        let entry = self
            .spaces
            .iter()
            .flatten()
            .find(|entry| entry.client == client && entry.handle == handle)
            .ok_or(status::INVALID_STATE)?;
        Ok(SpaceInfo {
            handle,
            space: match entry.space {
                Constructed::New(space) | Constructed::DeviceDefault(space) => space,
            },
            space_id: entry.space_id,
            directory: entry.directory,
        })
    }
    fn memory(&self, client: u32, handle: u32) -> Option<MemoryInfo> {
        let (resolved, window) = match self
            .entries
            .iter()
            .flatten()
            .find(|entry| entry.client == client && entry.handle == handle)
        {
            // A context DMA resolves only to the memory object it was bound to at construction: not
            // to one that names no memory, nor to a later object that reuses the handle.
            Some(entry)
                if entry.kind == Kind::ContextDma
                    && entry.instance != 0
                    && (entry.ctxdma_memory_id == 0
                        || memory_id32(self.memory.object_id(client, entry.instance))
                            != entry.ctxdma_memory_id) =>
            {
                return None;
            }
            Some(entry) if entry.kind == Kind::ContextDma && entry.instance != 0 => {
                // `resolve_memory_with_offset`'s offset and the inclusive limit the context DMA
                // was allocated with: `ctxdmaConstruct` covers `limit + 1` bytes, also for a
                // limit of 0 (both allocation paths always pass the full parameter block).
                let (offset, limit) = if entry.ctxdma_offset != 0 || entry.ctxdma_limit != 0 {
                    (entry.ctxdma_offset, entry.ctxdma_limit)
                } else {
                    (entry.dma_offset, entry.dma_limit)
                };
                (entry.instance, Some((offset, limit.saturating_add(1))))
            }
            _ => (handle, None),
        };
        self.memory.find(client, resolved).map(|object| MemoryInfo {
            handle: resolved,
            size: object.size,
            backing: object.backing,
            gpu: object.gpu,
            window: window.unwrap_or((0, object.size)),
        })
    }
    fn exists(&self, client: u32, handle: u32) -> bool {
        handle == client
            || self
                .entries
                .iter()
                .flatten()
                .any(|entry| entry.client == client && entry.handle == handle)
    }
}

/// The class behaviour for one request: the object table and the GPUs it refers to.
pub struct Bound<'a, const N: usize, A: RmAlloc = DefaultAlloc> {
    pub classes: &'a mut GpuClasses<N, A>,
    pub gpus: &'a mut GpuTable,
    /// The scheduling records of groups and channels. They end in [`Objects::destruct`], like the objects.
    pub nice: &'a mut crate::gpu_nice::GpuNiceTable,
    /// The operating-system side of memory objects.
    pub os: &'a mut dyn OsMemory,
    /// The hardware side of the channel classes.
    pub engine: &'a mut dyn Engine,
    /// The nested user buffer of a command that has one (0x80170d: the channel handles
    /// in, the channel ids out); empty when the adapter copied none.
    pub nested: &'a mut [u8],
}

/// Fault latch, then a scrubbed alloc. `Clean` is already zeroed. `Fallback` is the
/// synchronous path (scrubber down). A wait that times out returns
/// `INSUFFICIENT_RESOURCES` and leaves the spans to the running CE (stock
/// `_waitForPayload`). A clean stop CPU-zeros at most
/// [`channel::RECOVERY_ZERO_BYTES`] of pending spans per call and holds the gpu until
/// the last one, then re-arms; this call still returns the alloc error (stock step 17).
/// An unclean client holds the gpu and returns `INSUFFICIENT_RESOURCES`.
pub fn grant_client_video_for_geom<A: RmAlloc>(
    memory: &mut memory::Table<A>,
    engine: &mut dyn Engine,
    gpu_id: u32,
    block: &mut [u8],
    region: &memory::VideoRegion,
    turing_plus: bool,
    geom: memory::PageGeometry,
) -> Result<memory::ScrubGrant, NvStatus> {
    grant_video(
        memory,
        engine,
        gpu_id,
        block,
        region,
        turing_plus,
        geom,
        &mut ScrubWait::Inside,
    )
}

/// [`grant_client_video_for_geom`] with a choice of where to wait for a scrub.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn grant_video<A: RmAlloc>(
    memory: &mut memory::Table<A>,
    engine: &mut dyn Engine,
    gpu_id: u32,
    block: &mut [u8],
    region: &memory::VideoRegion,
    turing_plus: bool,
    geom: memory::PageGeometry,
    scrub_wait: &mut ScrubWait,
) -> Result<memory::ScrubGrant, NvStatus> {
    // Dynamic BAR1 (#1272): retire what the hardware now allows, free the spans whose
    // pin is gone, then keep every placement below off the VRAM still pinned.
    channel::release_unpinned(memory, engine, gpu_id);
    memory.load_bar1_pins(engine, gpu_id)?;
    if matches!(
        channel::settle_scrub_fault(memory, engine, gpu_id),
        channel::ScrubSettle::Held
    ) {
        return Err(status::INSUFFICIENT_RESOURCES);
    }
    if memory.video_held(gpu_id) {
        return Err(status::INSUFFICIENT_RESOURCES);
    }
    if !engine.video_scrub_active(gpu_id) {
        let video = memory.video_alloc_for_geom(gpu_id, block, region, turing_plus, geom)?;
        return Ok(memory::ScrubGrant::Fallback(video));
    }
    match memory.alloc_video_scrubbed_for_geom(
        gpu_id,
        block,
        region,
        turing_plus,
        geom,
        &mut |wait| match wait {
            None => match engine.video_scrub_sample(gpu_id) {
                Some(seq) => Some(seq),
                None => {
                    engine.video_scrub_retire(gpu_id);
                    None
                }
            },
            Some(seq) if *scrub_wait == ScrubWait::Outside => {
                *scrub_wait = ScrubWait::Owed { gpu: gpu_id, seq };
                None
            }
            Some(seq) => (engine.video_scrub_wait(gpu_id, seq) == status::OK).then_some(seq),
        },
    ) {
        Ok(grant) => Ok(grant),
        Err(st) => {
            let _ = channel::settle_scrub_fault(memory, engine, gpu_id);
            Err(st)
        }
    }
}

#[inline(never)]
pub fn grant_client_video<A: RmAlloc>(
    memory: &mut memory::Table<A>,
    engine: &mut dyn Engine,
    gpu_id: u32,
    block: &mut [u8],
    region: &memory::VideoRegion,
    turing_plus: bool,
) -> Result<memory::ScrubGrant, NvStatus> {
    grant_client_video_for_geom(
        memory,
        engine,
        gpu_id,
        block,
        region,
        turing_plus,
        memory::PageGeometry::V2_DEFAULT,
    )
}

impl<const N: usize, A: RmAlloc> Bound<'_, N, A> {
    /// The end of one handle of a channel group. The scheduling records go on under the handle that has the state of
    /// the group now, or end with the group.
    #[inline(never)]
    fn end_group(&mut self, object: &ObjectRef) {
        let (client, handle) = (object.client, object.handle);
        let channels = &mut self.classes.channels;
        match channels.group_free(&mut *self.engine, client, handle) {
            Some(left) => self.nice.rename_tsg(client, handle, left),
            None => self.nice.remove_tsg(client, handle),
        }
    }

    /// Whether the GPU of the group (client, handle) has the SM number `sm`. A debugger may name a channel
    /// on another GPU than that of its session: `_nv056696rm` and `_nv056661rm` check the SM table of the
    /// target too, after the check against the session's GPU.
    fn debug_group_has_sm(&self, group: (u32, u32), sm: u32) -> bool {
        let mut groups = self.classes.channels.groups.iter().flatten();
        groups
            .find(|kept| (kept.client, kept.handle) == group)
            .and_then(|group| debugger_sm_count(self.gpus.facts(group.gpu)?))
            .is_none_or(|count| sm < count)
    }

    /// Device: the allocation prologue `_nv054074rm`, then the constructor `_nv022139rm`.
    fn device(&mut self, object: &ObjectRef, params: &[u8], scope: &Scope) -> NvStatus {
        // Prologue: the device class needs its parameter block and a GPU that
        // gpumgrGetGpu returns (an initialized one) for the device instance.
        if params.len() < 56 {
            return status::INVALID_ARGUMENT;
        }
        let instance = get(params, 0);
        if instance > MAX_DEVICE_INSTANCE {
            return status::INVALID_ARGUMENT;
        }
        // gpumgrGetDeviceGpuMask of an unused instance is empty and the original then
        // looks at GPU instance 0.
        let prologue = self
            .gpus
            .attached_device(instance)
            .or_else(|| self.gpus.attached_instance(0));
        if prologue.is_none() {
            return status::INVALID_STATE;
        }
        let share = get(params, 4);
        let flags = get(params, 16);
        let (va_size, va_start, va_limit) = (quad(params, 24), quad(params, 32), quad(params, 40));
        if flags & DEVICE_FLAG_RESTRICT_RANGE != 0 && (va_limit < va_start || va_limit == 0) {
            return status::INVALID_ARGUMENT;
        }
        let Some(gpu_id) = self.gpus.attached_device(instance) else {
            return status::INVALID_CLASS;
        };
        if share != 0 && share != object.client {
            match (scope.owner_of)(share) {
                None => return status::INVALID_OBJECT_HANDLE,
                Some(owner) if owner != scope.caller.owner => return status::INVALID_CLIENT,
                Some(_) => {}
            }
        }
        if flags & DEVICE_FLAG_VASPACE_SIZE != 0 && va_size == 0 {
            return status::INVALID_ARGUMENT;
        }
        if flags & DEVICE_FLAG_4000 != 0 && flags & DEVICE_FLAG_2000 == 0 {
            return status::INVALID_ARGUMENT;
        }
        // osIsGpuAccessible: the calling process holds the GPU's device node open. The
        // original asks this of every caller that is not kernel-privileged.
        if !self.gpus.accessible(gpu_id, scope.caller) {
            return status::INSUFFICIENT_PERMISSIONS;
        }
        let no_bounds = va_size == 0 && va_start == 0 && va_limit == 0;
        let va_plain = flags == 0 && no_bounds;
        let chip_va_size = self
            .gpus
            .facts(gpu_id)
            .map_or(vaspace::VaSpace::DEVICE_DEFAULT, GpuFacts::default_space)
            .limit
            .saturating_add(1);
        let default_va_size = if flags & DEVICE_FLAG_VASPACE_SIZE != 0 {
            va_size == chip_va_size
        } else {
            va_size == 0
        };
        let default_geometry = va_start == 0
            && va_limit == 0
            && default_va_size
            && flags
                & !(DEVICE_FLAG_RETRY_PTE_ALLOC_IN_SYS
                    | DEVICE_FLAG_VASPACE_SIZE
                    | DEVICE_FLAG_1000)
                == 0;
        let (default_space_id, default_pdb, default_va_geometry) =
            if share != 0 && share != object.client {
                self.classes
                    .shared_device_with_default_space(share, gpu_id)
                    .map(|owner| {
                        (
                            owner.default_space_id,
                            owner.default_pdb,
                            default_geometry && owner.default_va_geometry,
                        )
                    })
                    .unwrap_or_else(|| (self.classes.alloc_space_id(), None, va_plain))
            } else {
                // hClientShare == 0 names the GPU's global space, not this device's own space.
                let known_geometry = va_plain || (share == object.client && default_geometry);
                (self.classes.alloc_space_id(), None, known_geometry)
            };
        self.classes.insert(Entry {
            client: object.client,
            handle: object.handle,
            parent: object.parent,
            kind: Kind::Device,
            gpu_id,
            instance,
            cache_instance: self.gpus.instance_of(gpu_id).map(|instance| instance as u8),
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: get(params, 48),
            va_plain,
            default_va_geometry,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb,
            default_space_id,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        })
    }

    /// Subdevice (`_nv057381rm`): an instance below 8 that the device does not have yet.
    fn subdevice(&mut self, object: &ObjectRef, params: &[u8]) -> NvStatus {
        let Some(device) = self.classes.find(object.client, object.parent) else {
            return status::INVALID_OBJECT_PARENT;
        };
        let instance = if params.len() >= 4 { get(params, 0) } else { 0 };
        if instance >= MAX_SUBDEVICES {
            return status::INVALID_CLASS;
        }
        let duplicate = self.classes.entries.iter().flatten().any(|entry| {
            entry.kind == Kind::Subdevice
                && entry.client == object.client
                && entry.parent == object.parent
                && entry.instance == instance
        });
        if duplicate {
            return status::INSUFFICIENT_RESOURCES;
        }
        self.classes.insert(Entry {
            client: object.client,
            handle: object.handle,
            parent: object.parent,
            kind: Kind::Subdevice,
            gpu_id: device.gpu_id,
            instance,
            cache_instance: device.cache_instance,
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        })
    }

    /// 0x90f1 under a device or a subdevice (`vaspace::construct`).
    fn va_space(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let Some(device) = self
            .classes
            .find(object.client, object.parent)
            .and_then(|parent| self.classes.device_of(&parent))
        else {
            return status::INVALID_OBJECT_PARENT;
        };
        let Some((format, default_space, native_gpu)) = self
            .gpus
            .facts_mut(device.gpu_id)
            .filter(|facts| facts.boot0 != 0)
            .map(|facts| {
                (
                    facts.mmu_format(),
                    facts.default_space(),
                    !facts.uses_gsp_rm(),
                )
            })
        else {
            return status::NOT_SUPPORTED;
        };
        let default = (device.va_mode != 2 && device.va_plain).then_some(default_space);
        if get(params, 0) == 3 && device.va_mode != 2 && !device.va_plain {
            return status::NOT_SUPPORTED;
        }
        let space = match vaspace::construct(
            params,
            device.va_mode,
            default.as_ref(),
            format,
            default_space.big_page,
        ) {
            Ok(space) => space,
            Err(status) => return status,
        };
        let space = match space {
            Constructed::New(mut s) => {
                // Per-space native roots are MMU v2 `PDE3` roots (Pascal/Volta): Maxwell's MMU v1
                // has no 0x56 map path here and stays on its own refusal ("these functions refuse
                // every GPU with the older page tables", @h4rm0n1c GM107 offline run).
                s.native_default_root =
                    native_gpu && !s.externally_owned && format == MmuFormat::Ver2;
                Constructed::New(s)
            }
            Constructed::DeviceDefault(s) => Constructed::DeviceDefault(s),
        };
        let space_id = if matches!(space, Constructed::DeviceDefault(_)) {
            device.default_space_id
        } else {
            self.classes.alloc_space_id()
        };
        if let Err(st) = self.classes.insert_space_entry(SpaceEntry {
            client: object.client,
            handle: object.handle,
            space_id,
            space,
            directory: None,
        }) {
            return st;
        }
        let result = self.child(object, Kind::VaSpace);
        if result != status::OK {
            self.classes.remove(object.client, object.handle);
        }
        result
    }

    /// 0x503b (`NV50_P2P`, `NV503B_ALLOC_PARAMETERS`, 72 bytes; `_nv049876rm`).
    fn p2p_object(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        if params.len() < 72 {
            return status::INVALID_ARGUMENT;
        }
        let sub_a = get(params, 0);
        let sub_b = get(params, 4);
        let peer_mask_a = get(params, 8);
        let peer_mask_b = get(params, 12);
        let flags = get(params, 28);
        let egm_mask_a = get(params, 32);
        let egm_mask_b = get(params, 36);
        let Some(entry_a) = self
            .classes
            .find(object.client, sub_a)
            .filter(|e| e.kind == Kind::Subdevice)
        else {
            return status::INVALID_ARGUMENT;
        };
        let Some(entry_b) = self
            .classes
            .find(object.client, sub_b)
            .filter(|e| e.kind == Kind::Subdevice)
        else {
            return status::INVALID_ARGUMENT;
        };
        for mask in [peer_mask_a, peer_mask_b, egm_mask_a, egm_mask_b] {
            if mask != 0 && (mask & (mask - 1)) != 0 {
                return status::INVALID_ARGUMENT;
            }
        }
        if sub_a == sub_b && (egm_mask_a != egm_mask_b || peer_mask_a != peer_mask_b) {
            return status::INVALID_ARGUMENT;
        }
        if (flags & 1) != 0 {
            return status::INVALID_ARGUMENT;
        }
        let (gpu_a, gpu_b) = (entry_a.gpu_id, entry_b.gpu_id);
        if gpu_a != gpu_b
            && !crate::rmapi::client::SystemView::has_reciprocal_nvlink(&*self.gpus, gpu_a, gpu_b)
            && !self.gpus.pcie_p2p_allowed_pair(gpu_a, gpu_b)
        {
            return status::NOT_SUPPORTED;
        }
        let dup = self.classes.p2p_links.iter().flatten().any(|link| {
            link.client == object.client
                && ((link.gpu_a == gpu_a && link.gpu_b == gpu_b)
                    || (link.gpu_a == gpu_b && link.gpu_b == gpu_a))
        });
        if dup {
            return status::INVALID_ARGUMENT;
        }
        let Some(slot) = self.classes.p2p_links.ensure_slot() else {
            return status::INSUFFICIENT_RESOURCES;
        };
        // Output fields initialized by `_nv049876rm` (piVar2[10..18]).
        put(params, 40, u32::MAX);
        put(params, 44, u32::MAX);
        put(params, 48, 0);
        put(params, 52, 0);
        put(params, 56, u32::MAX);
        put(params, 60, u32::MAX);
        put(params, 64, 0);
        put(params, 68, 0);
        *slot = Some(P2pLinkEntry {
            client: object.client,
            handle: object.handle,
            gpu_a,
            gpu_b,
        });
        self.classes.p2p_links_live += 1;
        let result = self.child(object, Kind::P2p);
        if result != status::OK {
            self.classes.remove(object.client, object.handle);
            return result;
        }
        if gpu_a != gpu_b {
            if let (Some(bar0_a), Some(bar1_a), Some(bar0_b), Some(bar1_b)) = (
                self.gpus.bar0_phys(gpu_a),
                self.gpus.bar1_phys(gpu_a),
                self.gpus.bar0_phys(gpu_b),
                self.gpus.bar1_phys(gpu_b),
            ) {
                if let Some((peer_a, peer_b)) = self
                    .engine
                    .p2p_mailbox_setup(gpu_a, bar0_a, bar1_a, gpu_b, bar0_b, bar1_b)
                {
                    put(params, 8, 1u32 << peer_a);
                    put(params, 12, 1u32 << peer_b);
                }
            }
        }
        result
    }

    /// 0x503c under a subdevice (`_nv059452rm`).
    fn third_party_p2p(&mut self, object: &ObjectRef, params: &[u8]) -> NvStatus {
        let result = vaspace::p2p_type(params);
        if result != status::OK {
            return result;
        }
        let Some(slot) = self.classes.p2p.ensure_slot() else {
            return status::INSUFFICIENT_RESOURCES;
        };
        *slot = Some(P2pEntry {
            client: object.client,
            handle: object.handle,
            state: P2p::new(),
        });
        self.classes.p2p_live += 1;
        let result = self.child(object, Kind::ThirdPartyP2p);
        if result != status::OK {
            self.classes.remove(object.client, object.handle);
        }
        result
    }

    /// 0x801806 on a device: the space named by the handle at +164, or the device's own.
    /// The format is that of the space's own GPU, as `gvaspaceGetVasInfo` takes it from the
    /// primary GPU of the space's `gpuMask`, not from the device the control names.
    fn va_caps(&self, device: &Entry, params: &mut [u8]) -> NvStatus {
        match self
            .classes
            .va_caps_space(self.gpus, device, get(params, 164))
        {
            Ok((space, gpu_id)) => vaspace::va_caps(&space, self.mmu_format(gpu_id), params),
            Err(status) => status,
        }
    }

    /// GMMU format of the chip with this GPU id.
    fn mmu_format(&self, gpu_id: u32) -> MmuFormat {
        self.gpus
            .facts(gpu_id)
            .map_or(MmuFormat::Ver2, GpuFacts::mmu_format)
    }

    /// The space a device of VA mode 0 or 1 is constructed with, on its chip's format.
    fn default_space(&self, device: &Entry) -> VaSpace {
        device_default_space(self.gpus, device)
    }

    /// The device above the parent of a new object, with the GPU id.
    fn device_above(&self, object: &ObjectRef) -> Option<Entry> {
        self.classes
            .find(object.client, object.parent)
            .and_then(|parent| self.classes.device_of(&parent))
    }

    /// Enters a constructed memory object into both tables.
    fn memory_entry_stamped(
        &mut self,
        object: &ObjectRef,
        entry: memory::Object,
        stamp: memory::VirtRootStamp,
    ) -> NvStatus {
        if let Err(status) = self.classes.memory.insert_stamped(entry, stamp) {
            return status;
        }
        let result = self.child(object, Kind::Memory);
        if result != status::OK {
            self.classes.memory.remove(object.client, object.handle);
        }
        result
    }

    fn memory_entry(&mut self, object: &ObjectRef, entry: memory::Object) -> NvStatus {
        if let Err(status) = self.classes.memory.insert(entry) {
            return status;
        }
        let result = self.child(object, Kind::Memory);
        if result != status::OK {
            self.classes.memory.remove(object.client, object.handle);
        }
        result
    }

    /// 0xc361 (`VOLTA_USERMODE_A`, `_nv059710rm`) and 0x90e6 (`GF100_SUBDEVICE_MASTER`,
    /// `_nv029257rm`): BAR0 register-window objects under a subdevice.
    fn register_window(
        &mut self,
        object: &ObjectRef,
        offset: u64,
        bytes: u64,
        write_only: bool,
        bar1: bool,
        compat_window: bool,
    ) -> NvStatus {
        let Some(device) = self
            .device_above(object)
            .or_else(|| self.classes.ancestor_device(object.client, object.parent))
        else {
            return status::INVALID_OBJECT_PARENT;
        };
        // Allow usermode / subdevice-master register windows on all real NVIDIA architectures.
        if !self
            .gpus
            .facts_mut(device.gpu_id)
            .is_some_and(|facts| facts.boot0 != 0)
        {
            return status::NOT_SUPPORTED;
        }
        if !self.classes.memory.has_room() {
            return status::INSUFFICIENT_RESOURCES;
        }
        self.memory_entry(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu: device.gpu_id,
                size: bytes,
                backing: Backing::Register {
                    offset,
                    bytes,
                    write_only,
                    bar1,
                    compat_window,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            },
        )
    }

    /// 0x40 (`memory::video`): frames of the GPU's physical memory allocator.
    fn video_memory(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let Some(gpu_id) = self
            .classes
            .prepare_video_request(object.client, object.parent, params)
        else {
            return status::INVALID_OBJECT_PARENT;
        };
        let (region, turing_plus, geom) = match self.gpus.facts_mut(gpu_id) {
            Some(facts) if facts.boot0 != 0 => (
                facts.video,
                !facts.is_gv100() && facts.arch()[0] >= 0x160,
                facts.page_geometry(),
            ),
            _ => (None, false, memory::PageGeometry::V2_DEFAULT),
        };
        let Some(region) = region else {
            // No memory manager heap for this GPU (the first open has not built one).
            return status::NOT_SUPPORTED;
        };
        if !self.classes.memory.has_room() {
            return status::INSUFFICIENT_RESOURCES;
        }
        let mut reply = [0u8; memory::PARAMS];
        copy_block(&mut reply, &params[..memory::PARAMS]);
        let compr_req = (get(params, 24) >> 12) & 3;
        let eviction = self.engine.eviction_engine(gpu_id).is_some();
        if eviction {
            self.classes.memory.enable_eviction_tracking();
        }
        // Bound synchronous CE work to one victim and one allocator retry per request.
        let mut retry = eviction;
        let result = loop {
            let result = grant_video(
                &mut self.classes.memory,
                self.engine,
                gpu_id,
                &mut reply,
                &region,
                turing_plus,
                geom,
                &mut self.classes.scrub_wait,
            );
            if retry
                && matches!(result, Err(status::NO_MEMORY))
                && !self.classes.memory.video_held(gpu_id)
                && let Some(engine) = self.engine.eviction_engine(gpu_id)
                && self.classes.evict_one(self.os, engine, gpu_id) == Ok(true)
            {
                retry = false;
                copy_block(&mut reply, &params[..memory::PARAMS]);
                continue;
            }
            break result;
        };
        let (granted, skip_vram_scrub) = match result {
            Ok(memory::ScrubGrant::Clean(video)) => (video, true),
            Ok(memory::ScrubGrant::Fallback(video)) => (video, false),
            Err(status::NO_MEMORY) if !self.classes.memory.video_held(gpu_id) => {
                copy_block(&mut reply, &params[..memory::PARAMS]);
                let Ok(grant) = memory::gtt_request(&mut reply, &region, turing_plus, geom) else {
                    return status::NO_MEMORY;
                };
                // The caller moves mapped memory away, then sends the request again. A request that could not get
                // system memory instead moves nothing: room may not be what it lacks.
                if self.classes.hold_spill {
                    self.classes.shortfall = Some(Shortfall {
                        gpu: gpu_id,
                        client: object.client,
                        parent: object.parent,
                        bytes: grant.size,
                    });
                    return status::NO_MEMORY;
                }
                let pages = match self.os.alloc_gtt_pages(gpu_id, grant.size / 0x1000) {
                    Ok(pages) => pages,
                    Err(st) => return st,
                };
                let rc = self.publish_system(
                    object,
                    gpu_id,
                    pages,
                    &reply,
                    memory::System::gtt(grant.size),
                    true,
                );
                if rc == status::OK {
                    copy_block(&mut params[..memory::PARAMS], &reply);
                }
                return rc;
            }
            Err(st) => return st,
        };
        let mut pte_kind = granted.pte_kind;
        let scrub_res = if skip_vram_scrub {
            // Clean grant: the frames finished scrubbing before they were handed out.
            // Spec 5.2 lines 697-698. Do not write VRAM. A compressible kind still cannot
            // be handed out: physical CE memset does not clear the compression bit cache.
            match clean_grant_compr(pte_kind, compr_req) {
                ComprPolicy::Reject => Err(status::NOT_SUPPORTED),
                ComprPolicy::Downgrade => {
                    pte_kind = downgrade_compressible(&mut reply);
                    Ok(())
                }
                ComprPolicy::Keep => Ok(()),
            }
        } else {
            let engine = &mut *self.engine;
            let channels = &self.classes.channels;
            let memory = &self.classes.memory;
            let mut scrub_res =
                channel::zero_granted_video(memory, engine, channels, gpu_id, &granted, pte_kind);
            // Optional compression (`COMPR_ANY` / `DISABLE_PLC_ANY`, i.e. `compr_req != 1`):
            // when the engine cannot perform compression-aware scrubbing (`NOT_SUPPORTED`, stock divergence SD-109),
            // fall back to the matching uncompressed Turing+ kind, clear the granted compression
            // and ZBC flags in `reply`, and scrub with the uncompressed kind.
            // `COMPR_REQUIRED` (`compr_req == 1`) continues to fail closed.
            if scrub_res == Err(status::NOT_SUPPORTED)
                && matches!(
                    clean_grant_compr(pte_kind, compr_req),
                    ComprPolicy::Downgrade
                )
            {
                pte_kind = downgrade_compressible(&mut reply);
                scrub_res = channel::zero_granted_video(
                    memory, engine, channels, gpu_id, &granted, pte_kind,
                );
            }
            scrub_res
        };
        if let Err(scrub_status) = scrub_res {
            self.classes.memory.free_scatter_id(granted.scatter_id);
            return scrub_status;
        }
        // On Turing+ (GSP-RM) GPUs, select exact uncompressed VRAM PTE kind matching
        // 580.196.07 `memmgrChooseKind_TU102` (0x23d030) / `memmgrChooseKindZ_TU102` (0x23cf50):
        // depth/stencil (`kind` 1 | 16) uses the Z-kind table; all non-depth VRAM uses `0x06`
        // (`NV_MMU_PTE_KIND_GENERIC_MEMORY`, even when `attr` does not set block-linear).
        if (pte_kind == 0 || pte_kind == 0xfe)
            && self.gpus.facts_mut(gpu_id).is_some_and(|f| f.uses_gsp_rm())
        {
            let alloc_kind = get(&reply, 4);
            let out_attr = get(&reply, 24);
            pte_kind = choose_turing_vram_kind(alloc_kind, out_attr);
            put(&mut reply, 32, u32::from(pte_kind));
        }
        let rc = self.memory_entry(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu: gpu_id,
                size: granted.size,
                backing: Backing::Video {
                    offset: granted.offset,
                    bytes: granted.size,
                    page: granted.page,
                    pte_kind,
                    scatter_id: granted.scatter_id,
                },
                p2p: 0,
                device_read_only: get(params, 28) & memory::ATTR2_PROTECTION_DEVICE_READ_ONLY != 0,
                duped: false,
            },
        );
        if rc == status::OK {
            self.classes
                .memory
                .track_video(object.client, object.handle, params, turing_plus);
            copy_block(&mut params[..memory::PARAMS], &reply);
        } else {
            self.classes.memory.free_scatter_id(granted.scatter_id);
        }
        rc
    }

    /// 0x3e (`memory::system`): pages of the operating system.
    fn system_memory(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let Some(device) = self.device_above(object) else {
            return status::INVALID_OBJECT_PARENT;
        };
        if !self.classes.memory.has_room() {
            return status::INSUFFICIENT_RESOURCES;
        }
        let (turing_plus, geom) = self
            .gpus
            .facts_mut(device.gpu_id)
            .map_or((false, memory::PageGeometry::V2_DEFAULT), |f| {
                (!f.is_gv100() && f.arch()[0] >= 0x160, f.page_geometry())
            });
        let mut reply = [0u8; memory::PARAMS];
        copy_block(&mut reply, &params[..memory::PARAMS]);
        let request = match memory::system_for_geom(&mut reply, turing_plus, geom) {
            Ok(request) => request,
            Err(status) => return status,
        };
        let count = request.size / 0x1000;
        let pages = match self.os.alloc_pages(
            device.gpu_id,
            count,
            request.page,
            request.contiguous,
            request.cache,
            request.node,
        ) {
            Ok(pages) => pages,
            Err(status) => return status,
        };
        if let Some(refused) = request.refused {
            let allow_niso_display = refused == status::INVALID_STATE
                && self.gpus.facts_mut(device.gpu_id).is_some_and(|f| {
                    (!f.is_gv100() && f.display_fuse.is_none_or(|fuse| fuse.display_present()))
                        || (f.is_gv100()
                            && f.display_fuse.is_some_and(|fuse| fuse.display_present()))
                });
            let final_refusal = if !allow_niso_display {
                Some(refused)
            } else if request.smmu_refused {
                Some(status::NOT_SUPPORTED)
            } else {
                None
            };
            if let Some(err) = final_refusal {
                self.os.free_pages(
                    device.gpu_id,
                    pages,
                    count,
                    request.contiguous,
                    request.cache,
                );
                return err;
            }
        }
        if request.kernel_mapping {
            if let Err(status) = self.os.kernel_map(device.gpu_id, pages, request.size) {
                self.os.free_pages(
                    device.gpu_id,
                    pages,
                    count,
                    request.contiguous,
                    request.cache,
                );
                return status;
            }
        }
        copy_block(&mut params[..memory::PARAMS], &reply);
        self.publish_system(object, device.gpu_id, pages, &reply, request, false)
    }

    fn publish_system(
        &mut self,
        object: &ObjectRef,
        gpu: u32,
        pages: memory::OsToken,
        params: &[u8],
        request: memory::System,
        spilled: bool,
    ) -> NvStatus {
        let result = self.memory_entry(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu,
                size: request.size,
                backing: request.backing(pages, get(params, 32) as u8, spilled),
                p2p: 0,
                device_read_only: get(params, 28) & memory::ATTR2_PROTECTION_DEVICE_READ_ONLY != 0,
                duped: false,
            },
        );
        // No table entry owns the pages after a failed insert.
        if result != status::OK {
            if request.kernel_mapping {
                self.os.kernel_unmap(gpu, pages);
            }
            self.os.free_pages(
                gpu,
                pages,
                request.size / 0x1000,
                request.contiguous,
                request.cache,
            );
        }
        result
    }

    /// `0xde` on a GPU with an RUSD buffer (`gpushareddataConstruct_IMPL`): a system-memory object of
    /// `sizeof(NV00DE_SHARED_DATA)` bytes on the GPU's one buffer, which it never releases. `None` for a GPU without
    /// a buffer. The allocation's `polledDataMask` is the kernel side's to send (`rusd::Table::alloc_poll`). A shadow
    /// buffer (GSP-RM 580) is mapped as its 620-layout page, for R620 userspace only; other callers get `None`.
    fn shared_data(&mut self, object: &ObjectRef) -> Option<NvStatus> {
        let device = self.device_above(object)?;
        let buffer = self.classes.rusd.buffer(device.gpu_id)?;
        if buffer.shadow && !self.classes.rusd.r620_caller {
            return None;
        }
        if !self.classes.memory.has_room() {
            return Some(status::INSUFFICIENT_RESOURCES);
        }
        let st = self
            .classes
            .rusd
            .add_object(device.gpu_id, object.client, object.handle);
        if st != status::OK {
            return Some(st);
        }
        let st = self.memory_entry(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu: device.gpu_id,
                size: rusd::object_bytes(buffer.shadow),
                backing: Backing::System {
                    pages: buffer.pages,
                    contiguous: true,
                    cache: 0, // NV_MEMORY_CACHED
                    gpu_cacheable: false,
                    kernel_mapped: false,
                    shared: false,
                    pte_kind: 0,
                    spilled: false,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            },
        );
        if st != status::OK {
            self.classes
                .rusd
                .remove_object(object.client, object.handle);
        }
        Some(st)
    }

    /// 0x50a0 (`memory::virtual_memory`): a range of an RM-managed address space.
    fn virtual_memory(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let Some(device) = self.device_above(object) else {
            return status::INVALID_OBJECT_PARENT;
        };
        if let Err(status) = memory::virtual_prologue(params) {
            return status;
        }
        // vaspaceGetByHandleOrDeviceDefault.
        let handle = get(params, 108);
        let space = if handle == 0 {
            if device.va_mode == 2 {
                return status::INVALID_STATE;
            }
            self.default_space(&device)
        } else {
            match self.classes.find(object.client, handle) {
                None => return status::OBJECT_NOT_FOUND,
                Some(entry) if entry.kind != Kind::VaSpace => return status::INVALID_OBJECT_HANDLE,
                Some(_) => match self.classes.space(object.client, handle) {
                    Some(space) => space,
                    None => return status::INVALID_STATE,
                },
            }
        };
        if !self.classes.memory.has_room() {
            return status::INSUFFICIENT_RESOURCES;
        }
        // Reserve `[0x0000_00f0_0000_0000, 0x0000_00ff_ffff_ffff]` (`KERNEL_CTX_VA_START..=END`,
        // matching `ga10x_objects.rs` and `gsp_route.rs`) inside the 40-bit GR VA range on
        // kernel-managed GSP-RM VA spaces for per-TSG and global GR context buffers. Allow only
        // the explicit fixed unmapped guard-page reservation at `0x0000_00ff_ffff_0000`
        // (`<= 64 KiB`) that `libnvidia-eglcore.so` places at the top of the 40-bit VA space.
        const KERNEL_CTX_VA_START: u64 = 0x0000_00f0_0000_0000;
        const KERNEL_CTX_VA_END: u64 = 0x0000_00ff_ffff_ffff;
        const GUARD_PAGE_VA: u64 = 0x0000_00ff_ffff_0000;
        const GUARD_PAGE_MAX_SIZE: u64 = 0x1_0000;
        let req_flags = get(params, 8);
        let req_size = quad(params, 64);
        let req_offset = quad(params, 80);
        let is_guard_page_reservation = (req_flags & memory::FLAG_FIXED) != 0
            && (req_flags & memory::FLAG_SPARSE) == 0
            && req_offset == GUARD_PAGE_VA
            && req_size != 0
            && req_size <= GUARD_PAGE_MAX_SIZE;
        let (is_gsp_rm, reserves_kernel_ctx_va) =
            self.gpus
                .facts_mut(device.gpu_id)
                .map_or((false, false), |f| {
                    let gsp = f.uses_gsp_rm() || f.is_gsp_rm();
                    (gsp, gsp || f.is_gv100() || f.arch()[0] >= 0x130)
                });
        if reserves_kernel_ctx_va
            && !space.externally_owned
            && !is_guard_page_reservation
            && space.start >= KERNEL_CTX_VA_START
            && space.limit <= KERNEL_CTX_VA_END
        {
            return status::NO_MEMORY;
        }
        let heap = memory::Heap {
            start: space.start,
            limit: space.limit,
            externally_owned: space.externally_owned,
        };
        let reserves = memory::virtual_reserves(params);
        let mut reply = [0u8; memory::PARAMS];
        copy_block(&mut reply, &params[..memory::PARAMS]);
        let (turing_plus, geom) = self
            .gpus
            .facts_mut(device.gpu_id)
            .map_or((false, memory::PageGeometry::V2_DEFAULT), |f| {
                (!f.is_gv100() && f.arch()[0] >= 0x160, f.page_geometry())
            });
        let target_space_pdb =
            self.classes
                .resolve_space_pdb(object.client, handle, device.handle, 0);
        let gsp_reserved = if is_gsp_rm {
            Some(memory::Extent {
                base: 0x1_0000_0000,
                last: 0x1_1fff_ffff,
            })
        } else if reserves_kernel_ctx_va && !space.externally_owned {
            let _ = self.classes.retry_and_check_rm_gr_global_va(
                self.engine,
                object.client,
                handle,
                device.gpu_id,
                target_space_pdb,
            );
            Some(memory::Extent {
                base: 0x1_0000_0000,
                last: 0x1_01ff_ffff,
            })
        } else {
            None
        };
        let kernel_ctx_reserved = if reserves_kernel_ctx_va && !space.externally_owned {
            Some(memory::Extent {
                base: KERNEL_CTX_VA_START,
                last: if is_guard_page_reservation {
                    GUARD_PAGE_VA - 1
                } else {
                    KERNEL_CTX_VA_END
                },
            })
        } else {
            None
        };
        let (target_explicit_new, target_space_id) = if handle != 0 {
            self.classes
                .find_space_entry(object.client, handle)
                .map_or((false, 0), |e| {
                    (matches!(e.space, Constructed::New(_)), e.space_id)
                })
        } else {
            (false, device.default_space_id)
        };
        let target_hw_space = if target_explicit_new && target_space_pdb == 0 {
            None
        } else {
            Some((device.gpu_id, target_space_pdb, target_space_id))
        };
        self.classes
            .flush_unstamped_virtual_roots(Some((object.client, device)));
        let range = if self.classes.memory.can_use_virt_root_index() {
            match self.classes.virtual_alloc_indexed(
                &mut reply,
                &heap,
                gsp_reserved,
                kernel_ctx_reserved,
                turing_plus,
                geom,
                device.gpu_id,
                target_explicit_new,
                target_space_pdb,
                target_space_id,
                target_hw_space.is_some(),
            ) {
                Ok(range) => range,
                Err(status) => return status,
            }
        } else {
            match self.classes.virtual_alloc_fallback(
                object.client,
                device,
                &mut reply,
                &heap,
                gsp_reserved,
                kernel_ctx_reserved,
                turing_plus,
                geom,
                target_explicit_new,
                target_space_pdb,
                target_space_id,
                target_hw_space,
            ) {
                Ok(range) => range,
                Err(status) => return status,
            }
        };
        let target_stamp = memory::VirtRootStamp::resolved(
            device.gpu_id,
            target_explicit_new,
            target_space_pdb,
            target_space_id,
        );
        let mut virt_kind = get(&reply, 32) as u8;
        let virt_page = match (get(&reply, 24) >> 23) & 3 {
            1 => memory::PAGE_4K,
            2 => geom.big_page_bytes(),
            3 if geom.huge_page => memory::PAGE_2M,
            _ => memory::PAGE_4K,
        };
        if let (true, Some(range)) = (reserves, range) {
            let size = range.last - range.base + 1;
            if self.os.reserve_page_tables(device.gpu_id, range.base, size) != status::OK {
                // The original does not give the range back to the address heap: it is
                // lost until the address space goes.
                let _ = self.classes.memory.insert_stamped(
                    memory::Object {
                        client: object.client,
                        handle: 0,
                        gpu: device.gpu_id,
                        size,
                        backing: Backing::Virtual {
                            space: handle,
                            range: Some(range),
                            pte_kind: virt_kind,
                            page_size: virt_page,
                            sparse: false,
                        },
                        p2p: 0,
                        device_read_only: false,
                        duped: false,
                    },
                    target_stamp,
                );
                return status::INSUFFICIENT_RESOURCES;
            }
        }
        // On Turing+ (GSP-RM) GPUs, record the virtual surface's PTE kind (`memmgrChooseKind_TU102`)
        // so Vulkan `NV_ESC_RM_MAP_MEMORY_DMA` with `flags & 0x8` (`virtmemMapTo_IMPL` 0x300210)
        // programs the image's depth/generic kind instead of the backing slab's kind.
        if (virt_kind == 0 || virt_kind == 0xfe)
            && self
                .gpus
                .facts_mut(device.gpu_id)
                .is_some_and(|f| f.uses_gsp_rm())
        {
            let alloc_kind = get(&reply, 4);
            let out_attr = get(&reply, 24);
            virt_kind = choose_turing_vram_kind(alloc_kind, out_attr);
            put(&mut reply, 32, u32::from(virt_kind));
        }
        let sparse = (get(&reply, 8) & memory::FLAG_SPARSE) != 0;
        copy_block(&mut params[..memory::PARAMS], &reply);
        self.memory_entry_stamped(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu: device.gpu_id,
                size: quad(params, 64),
                backing: Backing::Virtual {
                    space: handle,
                    range,
                    pte_kind: virt_kind,
                    page_size: virt_page,
                    sparse,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            },
            target_stamp,
        )
    }

    /// 0x71 as `NV_ESC_RM_ALLOC_MEMORY` builds it: a pinned page array (descriptor type 1)
    /// whose token is the descriptor. Any other request for the class is not established.
    fn os_descriptor_memory(
        &mut self,
        object: &ObjectRef,
        params: &mut [u8],
        scope: &Scope,
    ) -> NvStatus {
        let Some(device) = self.device_above(object) else {
            return status::INVALID_OBJECT_PARENT;
        };
        if !scope.caller.pinned || get(params, 32) != 1 {
            return status::NOT_SUPPORTED;
        }
        let (attr, attr2) = (get(params, 8), get(params, 12));
        let (lock, limit) = (quad(params, 16), quad(params, 24));
        // osCreateMemFromOsDescriptor, then osCreateOsDescriptorFromPageArray.
        if limit == 0 {
            return status::INVALID_PARAM_STRUCT;
        }
        if !matches!(attr >> 29, 1 | 5) || attr >> 27 & 3 == 2 {
            return status::INVALID_FLAGS;
        }
        if !self.classes.memory.has_room() {
            return status::INSUFFICIENT_RESOURCES;
        }
        // R580 os_desc_mem.c selects the layout from the OS descriptor before
        // publishing it. NVOS32 function 27 supplies the type and attributes.
        // Ordinary NVOS02 imports and external DMA-BUFs keep the default kind.
        let alloc_type = get(params, 0);
        let pte_kind = if matches!(alloc_type, 1 | 16)
            && attr >> 12 & 3 == 0
            && self
                .gpus
                .facts(device.gpu_id)
                .is_some_and(|gpu| matches!(gpu.arch()[0], 0x160 | 0x170 | 0x190))
        {
            choose_turing_vram_kind(alloc_type, attr)
        } else {
            0
        };
        let count = 1 + limit / 0x1000;
        let pages =
            match self
                .os
                .register_user_pages(device.gpu_id, lock, count, attr2 >> 25 & 3 == 2)
            {
                Ok(pages) => pages,
                Err(status) => return status,
            };
        let result = self.memory_entry(
            object,
            memory::Object {
                client: object.client,
                handle: object.handle,
                gpu: device.gpu_id,
                size: count * 0x1000,
                backing: Backing::UserPages {
                    lock,
                    pages,
                    writable: attr2 & 0x40_0000 == 0,
                    gpu_cacheable: memory::attr2_gpu_cacheable(attr2),
                    pte_kind,
                },
                p2p: 0,
                device_read_only: attr2 & memory::ATTR2_PROTECTION_DEVICE_READ_ONLY != 0,
                duped: false,
            },
        );
        if result != status::OK {
            self.os.unregister_user_pages(device.gpu_id, pages, count);
        }
        result
    }

    /// 0xd01 `NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE` (`_nv019591rm`): the address
    /// space behind an object of the client. Register windows (0xc361, 0x90e6) have no
    /// class here yet.
    fn address_space_type(&self, client: u32, params: &mut [u8]) -> NvStatus {
        let handle = get(params, 0);
        if handle == client {
            return status::INVALID_OBJECT;
        }
        let Some(entry) = self.classes.find(client, handle) else {
            return status::OBJECT_NOT_FOUND;
        };
        let kind = match entry.kind {
            Kind::Memory => match self
                .classes
                .memory
                .find(client, handle)
                .map(|object| object.backing)
            {
                Some(Backing::Video { .. }) => memory::ADDR_SPACE_FBMEM,
                Some(Backing::Register { .. }) => memory::ADDR_SPACE_REGMEM,
                Some(Backing::System { .. } | Backing::UserPages { .. }) => {
                    memory::ADDR_SPACE_SYSMEM
                }
                Some(Backing::Virtual { .. } | Backing::QuarantinedVirtual { .. }) => {
                    return status::INVALID_ARGUMENT;
                }
                None => return status::INVALID_STATE,
            },
            Kind::Channel => {
                let Some((gpu, _, aperture)) = self.classes.channels.channel_userd(client, handle)
                else {
                    return status::INVALID_STATE;
                };
                if aperture != Aperture::Video
                    || !self
                        .gpus
                        .facts(gpu)
                        .is_some_and(|facts| matches!(facts.arch()[0], 0x110 | 0x120 | 0x130))
                {
                    return status::NOT_SUPPORTED;
                }
                // A framebuffer-backed Maxwell/Pascal channel maps its USERD through BAR1.
                memory::ADDR_SPACE_FBMEM
            }
            // An object without a GPU behind it.
            Kind::ConfidentialCompute | Kind::MpsCompute | Kind::SmcSession => {
                return status::INVALID_OBJECT;
            }
            _ => return status::NOT_SUPPORTED,
        };
        put(params, 8, kind);
        status::OK
    }

    /// `sysmemCtrlCmdGetSurfaceNumPhysPages_IMPL` and `sysmemCtrlCmdGetSurfacePhysPages_IMPL`, for kernel
    /// callers only: `pPages` (+0) is a kernel address, `numPages` (+8) its capacity and the count stored.
    fn surface_phys_pages(&mut self, object: &ObjectRef, cmd: u32, params: &mut [u8]) -> NvStatus {
        let Some(Backing::System { pages, .. } | Backing::UserPages { pages, .. }) = self
            .classes
            .memory
            .find(object.client, object.handle)
            .map(|memory| memory.backing)
        else {
            return status::NOT_SUPPORTED;
        };
        let (out, max, at) = if cmd == ctrl_ext10::CMD_CLS_003E_0102 {
            (0, u32::MAX, 0)
        } else {
            (quad(params, 0), get(params, 8), 8)
        };
        if at != 0 && out == 0 {
            return status::INVALID_ARGUMENT;
        }
        match self.os.page_structs(pages, out, max) {
            Ok(count) => {
                put(params, at, count);
                status::OK
            }
            Err(error) => error,
        }
    }

    /// `memCtrlCmdGetSurfacePhysAttrLvm_IMPL` -> `memdescFillMemdescForPhysAttr` (620.85.02 `mem_ctrl.c:278`,
    /// `mem_desc.c`): `memOffset` (+0) in, the GPU's (`AT_GPU`) address of that byte out: a video memory offset, or
    /// the DMA address the GPU uses for system memory. Then the PTE kind (+8), compression offset and format (+12,
    /// +16; no comptags here: 0), aperture (+20), GPU and P2P cache attributes (+24, +28) and the bytes contiguous
    /// from `memOffset` (+40), which stock caps at the end of the 4 KiB page for a discontiguous descriptor.
    /// `mmuContext` (+32) is not read, as in stock.
    fn surface_phys_attr(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let Some(mem) = self.classes.memory.find(object.client, object.handle) else {
            return status::NOT_SUPPORTED;
        };
        let offset = quad(params, 0);
        // stock divergence SD-287: stock reads past the descriptor for such an offset.
        if offset >= mem.size {
            return status::INVALID_OFFSET;
        }
        // (base, address, aperture, kind, GPU cache attribute, contiguous)
        let (base, address, aperture, kind, cache, contiguous) = match mem.backing {
            // vidmem is always GPU-cached (`vidmemConstruct_IMPL`)
            Backing::Video {
                pte_kind,
                scatter_id,
                ..
            } => {
                let (Some((base, _)), Some((address, _))) = (
                    self.classes.memory.video_phys_at(&mem, 0),
                    self.classes.memory.video_phys_at(&mem, offset),
                ) else {
                    return status::INVALID_OFFSET;
                };
                (base, address, 0, u32::from(pte_kind), 1, scatter_id == 0)
            }
            Backing::System {
                pages,
                contiguous,
                gpu_cacheable,
                pte_kind,
                ..
            } => match self.system_page_dma_at(mem.gpu, pages, offset) {
                Ok((base, address)) => (
                    base,
                    address,
                    1,
                    u32::from(pte_kind),
                    if gpu_cacheable { 1 } else { 2 },
                    contiguous,
                ),
                Err(error) => return error,
            },
            Backing::UserPages {
                pages,
                gpu_cacheable,
                pte_kind,
                ..
            } => match self.system_page_dma_at(mem.gpu, pages, offset) {
                Ok((base, address)) => (
                    base,
                    address,
                    1,
                    u32::from(pte_kind),
                    if gpu_cacheable { 1 } else { 2 },
                    false,
                ),
                Err(error) => return error,
            },
            Backing::Virtual { .. } | Backing::QuarantinedVirtual { .. } => {
                return status::NOT_SUPPORTED;
            }
            _ => return status::GENERIC,
        };
        let mut segment = mem.size - offset;
        if !contiguous {
            segment = segment.min(0x1000 - (base.wrapping_add(offset) & 0xfff));
        }
        crate::le::idx::put_u64(params, 0, address);
        put(params, 8, kind);
        put(params, 12, 0);
        put(params, 16, 0);
        put(params, 20, aperture);
        put(params, 24, cache);
        // `_gpuP2PCacheAttrib` stays NV_MEMORY_UNCACHED from `memdescCreate`
        put(params, 28, 2);
        crate::le::idx::put_u64(params, 40, segment);
        status::OK
    }

    /// The GPU's DMA addresses of byte 0 and of byte `offset` of system memory `pages`.
    fn system_page_dma_at(
        &mut self,
        gpu: u32,
        pages: memory::OsToken,
        offset: u64,
    ) -> Result<(u64, u64), NvStatus> {
        let base = self.os.page_dma(gpu, pages, 0)?;
        let page = self.os.page_dma(gpu, pages, offset >> 12)?;
        Ok((base, page.wrapping_add(offset & 0xfff)))
    }

    /// ThirdPartyP2P registration (0x503c0104) and removal (0x503c0105).
    fn p2p_video_memory(
        &mut self,
        object: &ObjectRef,
        register: bool,
        params: &mut [u8],
    ) -> NvStatus {
        let client = object.client;
        let handle = get(params, 0);
        let Some(device) = self.device_above(object) else {
            return status::INVALID_OBJECT_PARENT;
        };
        if !register {
            return self
                .classes
                .memory
                .unregister_p2p_range(client, object.handle, handle);
        }

        // memGetByHandleAndDevice compares device handles, even on the same GPU.
        let Some(resource) = self.classes.find(client, handle) else {
            return status::OBJECT_NOT_FOUND;
        };
        if resource.kind != Kind::Memory {
            return status::INVALID_OBJECT_HANDLE;
        }
        let owner = self
            .classes
            .find(client, resource.parent)
            .and_then(|parent| self.classes.device_of(&parent));
        if owner.is_none_or(|d| d.handle != device.handle) {
            return status::OBJECT_NOT_FOUND;
        }
        let Some(entry) = self.classes.memory.find_mut(client, handle) else {
            return status::INVALID_OBJECT;
        };
        // A spilled class 0x40 object is video memory to the client.
        if !matches!(
            entry.backing,
            Backing::Video { .. } | Backing::System { spilled: true, .. }
        ) {
            return status::NOT_SUPPORTED;
        }

        // R580 third_party_p2p_ctrl.c validates the range before inserting the handle.
        let (address, size, offset) = (quad(params, 8), quad(params, 16), quad(params, 24));
        if size == 0
            || !(address | size | offset).is_multiple_of(memory::PAGE_64K)
            || address.checked_add(size).is_none()
            || offset.checked_add(size).is_none_or(|end| end > entry.size)
        {
            return status::INVALID_ARGUMENT;
        }
        self.classes.memory.register_p2p_range(
            client,
            object.handle,
            handle,
            memory::Extent {
                base: address,
                last: address + size - 1,
            },
        )
    }

    /// The device above the parent of a channel-class object, when its GPU is one the
    /// channel rules were established for.
    fn channel_device(&mut self, object: &ObjectRef) -> Result<Entry, NvStatus> {
        // deviceGetByHandle of the constructors.
        let Some(device) = self.classes.ancestor_device(object.client, object.parent) else {
            return Err(status::INVALID_ARGUMENT);
        };
        if !self
            .gpus
            .facts_mut(device.gpu_id)
            .is_some_and(|facts| facts.boot0 != 0)
        {
            return Err(status::NOT_SUPPORTED);
        }
        Ok(device)
    }

    /// 0xa06c under a device (`channel::Table::group_alloc`).
    fn channel_group(&mut self, object: &ObjectRef, params: &[u8], scope: &Scope) -> NvStatus {
        let device = match self.channel_device(object) {
            Ok(device) => device,
            Err(status) => return status,
        };
        let classes = &mut *self.classes;
        let view = View {
            entries: &classes.entries,
            spaces: &classes.spaces,
            memory: &classes.memory,
            gpus: &*self.gpus,
            device: Some(device),
        };
        let result = classes.channels.group_alloc(
            &mut *self.engine,
            &view,
            &channel::GroupRequest {
                client: object.client,
                handle: object.handle,
                gpu: device.gpu_id,
                va_mode: device.va_mode,
                params,
                internal: scope.internal,
            },
        );
        if result != status::OK {
            return result;
        }
        let result = self.child(object, Kind::ChannelGroup);
        if result != status::OK {
            self.classes
                .channels
                .group_free(&mut *self.engine, object.client, object.handle);
        }
        result
    }

    /// 0x9067 under a group (`channel::Table::share_alloc`).
    fn context_share(&mut self, object: &ObjectRef, params: &mut [u8]) -> NvStatus {
        let device = match self.channel_device(object) {
            Ok(device) => device,
            Err(status) => return status,
        };
        let classes = &mut *self.classes;
        let view = View {
            entries: &classes.entries,
            spaces: &classes.spaces,
            memory: &classes.memory,
            gpus: &*self.gpus,
            device: Some(device),
        };
        // Check the VA before creating the GSP placeholder. The kernel selects
        // the VEID before firmware sees the request, so a bad VA must fail here.
        if self
            .gpus
            .facts(device.gpu_id)
            .is_some_and(GpuFacts::uses_gsp_rm)
        {
            if params.len() < channel::SHARE_PARAMS {
                return status::INVALID_ARGUMENT;
            }
            if let Err(st) = view.share_space(object.client, get(params, 0)) {
                return st;
            }
            return self.child(object, Kind::BinaryApi);
        }
        let result = classes.channels.share_alloc(
            &mut *self.engine,
            &view,
            &mut channel::ShareRequest {
                client: object.client,
                handle: object.handle,
                parent: object.parent,
                params,
            },
        );
        if result != status::OK {
            return result;
        }
        let result = self.child(object, Kind::ContextShare);
        if result != status::OK {
            self.classes
                .channels
                .share_free(object.client, object.handle);
        }
        result
    }

    /// 0xc36f under a group or a device (`channel::Table::channel_alloc`).
    fn gpfifo_channel(&mut self, object: &ObjectRef, params: &mut [u8], scope: &Scope) -> NvStatus {
        let device = match self.channel_device(object) {
            Ok(device) => device,
            Err(status) => return status,
        };
        let allow_sysmem_userd = self
            .gpus
            .facts_mut(device.gpu_id)
            .is_some_and(|facts| facts.is_gv11b());
        let parent_is_group = self
            .classes
            .find(object.client, object.parent)
            .is_some_and(|parent| parent.kind == Kind::ChannelGroup);
        let classes = &mut *self.classes;
        let view = View {
            entries: &classes.entries,
            spaces: &classes.spaces,
            memory: &classes.memory,
            gpus: &*self.gpus,
            device: Some(device),
        };
        let owner = (scope.isolation_of)(object.client).unwrap_or(scope.caller.owner);
        let result = classes.channels.channel_alloc(
            &mut *self.engine,
            &mut *self.os,
            &view,
            scope.isolation_of,
            &mut channel::ChannelRequest {
                class: object.class,
                client: object.client,
                handle: object.handle,
                parent: object.parent,
                parent_is_group,
                va_mode: device.va_mode,
                gpu: device.gpu_id,
                admin: scope.caller.admin,
                allow_sysmem_userd,
                owner: channel::IsolationId(owner),
                userd_owner: channel::UserdFileOwner(scope.caller.owner),
                params,
                internal: scope.internal,
            },
        );
        classes
            .channels
            .drain_retired_userds(&mut classes.memory, self.os, self.engine);
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
        if result != status::OK {
            return result;
        }
        let result = self.child(object, Kind::Channel);
        if result != status::OK {
            self.classes.channels.channel_free_with_memory(
                &mut *self.engine,
                &mut self.classes.memory,
                self.os,
                object.client,
                object.handle,
            );
            self.classes
                .retry_pending_native_root_releases(&mut *self.engine);
        }
        result
    }

    /// 0x275 `NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID` (`_nv019638rm` -> `_nv030562rm`, 268 B).
    #[inline(never)]
    fn gpu_uuid_from_gpu_id(&mut self, params: &mut [u8]) -> NvStatus {
        if params.len() < 268 {
            return status::INVALID_PARAM_STRUCT;
        }
        let gpu_id = get(params, 0);
        let flags = get(params, 4);
        // `cliresCtrlCmdGpuGetUuidFromGpuId_IMPL` (620.85.02 `client_resource.c:5213-5229`): a non-SHA1 type
        // fails the gpumgr cache, then the GPU is looked up, and only a GPU that exists refuses the type.
        let Some(gpu) = self.gpus.facts_mut(gpu_id) else {
            return status::OBJECT_NOT_FOUND;
        };
        if (flags & 4) != 0 {
            return status::INVALID_FLAGS;
        }
        let uuid = gpu.gid_uuid(gpu_id);
        for byte in &mut params[8..264] {
            *byte = core::hint::black_box(0);
        }
        if (flags & 3) == 2 {
            for (i, &b) in uuid.iter().enumerate() {
                params[8 + i] = b;
            }
            put(params, 0x108, 16);
        } else {
            let pos = 8 + write_uuid_text(&mut params[8..], b"GPU-", &uuid);
            params[pos] = 0;
            put(params, 0x108, (pos - 8 + 1) as u32);
        }
        status::OK
    }

    /// 0x20803088 `NV2080_CTRL_CMD_NVLINK_GET_LOCAL_DEVICE_INFO` of the GPU `gpu_id`, at its PCI location
    /// ([`ctrl_ext6::nvlink_local_device_info`]). A pre-GSP chip without a KernelNvlink child answers NOT_SUPPORTED
    /// (`GPU+0x2320` [D]); stock fills the reply first, but a failed control copies nothing out.
    #[inline(never)]
    fn nvlink_local_device_info(&mut self, gpu_id: u32, params: &mut [u8]) -> NvStatus {
        let Some(gpu) = self.gpus.facts_mut(gpu_id) else {
            // The GPU left the driver while the object was alive.
            return status::INVALID_STATE;
        };
        if gpu.boot0 == 0 || physical_pre_gsp_without_kernel_nvlink(gpu) {
            return status::NOT_SUPPORTED;
        }
        let pci_device_id = gpu.pci_device_id;
        let location =
            crate::rmapi::client::SystemView::pci_info(&*self.gpus, gpu_id).unwrap_or((0, 0, 0));
        ctrl_ext6::nvlink_local_device_info(params, location, pci_device_id)
    }

    /// 0xc3c0 and 0xc3b5 under a channel (`channel::Table::object_alloc`).
    // Out of line: inlining the class lookup here pushes `construct` past 1024 bytes of stack.
    #[inline(never)]
    fn engine_object(&mut self, object: &ObjectRef, params: &[u8]) -> NvStatus {
        let device = match self.channel_device(object) {
            Ok(device) => device,
            Err(status) => return status,
        };
        // The class database of the GPU says which engines still own the class.
        let Some((arch, stage)) = self
            .gpus
            .facts_mut(device.gpu_id)
            .and_then(|facts| facts.class_stage().map(|s| (facts.arch(), s)))
        else {
            return status::NOT_SUPPORTED;
        };
        let class_on = |class: u32, descriptor: u32| {
            class_db::records_for_arch(arch, stage).any(|record| record == (class, descriptor))
        };
        let classes = &mut *self.classes;
        let view = View {
            entries: &classes.entries,
            spaces: &classes.spaces,
            memory: &classes.memory,
            gpus: &*self.gpus,
            device: Some(device),
        };
        let result = classes.channels.object_alloc(
            &mut *self.engine,
            &view,
            &channel::ObjectRequest {
                client: object.client,
                handle: object.handle,
                parent: object.parent,
                class: object.class,
                params,
                class_on: &class_on,
            },
        );
        if result != status::OK {
            return result;
        }
        let result = self.child(object, Kind::EngineObject);
        if result != status::OK {
            let classes = &mut *self.classes;
            let view = View {
                entries: &classes.entries,
                spaces: &classes.spaces,
                memory: &classes.memory,
                gpus: &*self.gpus,
                device: Some(device),
            };
            classes
                .channels
                .object_free(&mut *self.engine, &view, object.client, object.handle);
        }
        result
    }

    /// 0x79 (and 0x05 after the fixup) under any object (`event::Table::construct`).
    fn event(
        &mut self,
        object: &ObjectRef,
        class: u32,
        kernel: bool,
        params: &mut [u8],
    ) -> NvStatus {
        let kernel_cb_ex = if kernel
            && class == event::CLASS_KERNEL_CALLBACK_EX
            && params.len() >= event::PARAMS
        {
            let ptr = u64::from_le_bytes(params[16..24].try_into().unwrap());
            self.os.read_kernel_callback_ex(ptr)
        } else {
            None
        };
        let classes = &mut *self.classes;
        let entries = &classes.entries;
        let client = object.client;
        let gpus = &*self.gpus;
        // Objects that implement INotifier (Subdevice, Channel, EngineObject, display/sync BinaryApi
        // and ContextDma).
        let source = |handle: u32| {
            let entry = entries
                .iter()
                .flatten()
                .find(|entry| entry.client == client && entry.handle == handle)?;
            let kind = match entry.kind {
                Kind::Subdevice if gpus.facts(entry.gpu_id).is_some_and(GpuFacts::is_tesla_p4) => {
                    event::Source::SubdeviceOsNonstall
                }
                Kind::Subdevice => event::Source::Subdevice,
                Kind::Channel | Kind::EngineObject | Kind::BinaryApi | Kind::ContextDma => {
                    event::Source::Notifier
                }
                Kind::Memory if entry.is_notifier => event::Source::Notifier,
                _ => return None,
            };
            Some((kind, entry.gpu_id))
        };
        let result = classes.events.construct(
            &mut event::Request {
                client,
                handle: object.handle,
                class,
                kernel,
                kernel_cb_ex,
                params,
            },
            &source,
        );
        if result != status::OK {
            return result;
        }
        let result = self.child(object, Kind::Event);
        if result != status::OK {
            self.classes.events.release(client, object.handle, 0);
        }
        result
    }

    /// Controls of the channel classes and the two device and subdevice commands that
    /// read channel state.
    #[inline(never)]
    fn channel_control(
        &mut self,
        object: &ObjectRef,
        entry: &Entry,
        cmd: u32,
        params: &mut [u8],
    ) -> NvStatus {
        // A command to a copy of a group works on the group.
        let (client, mut handle) = (object.client, object.handle);
        if entry.kind == Kind::ChannelGroup {
            handle = self.classes.channels.group_key(client, handle);
        }
        let device = self.classes.ancestor_device(client, handle);
        let classes = &mut *self.classes;
        let view = View {
            entries: &classes.entries,
            spaces: &classes.spaces,
            memory: &classes.memory,
            gpus: &*self.gpus,
            device,
        };
        let st =
            match (entry.kind, cmd) {
                (Kind::ChannelGroup, channel::CMD_SCHEDULE) => {
                    classes
                        .channels
                        .schedule(&mut *self.engine, &view, client, handle, params)
                }
                (Kind::ChannelGroup, channel::CMD_SET_TIMESLICE) => {
                    let minimum = device
                        .and_then(|device| self.gpus.facts(device.gpu_id))
                        .map_or(0, GpuFacts::min_timeslice_us);
                    if params.len() >= 8 && quad(params, 0) < minimum {
                        // Refused before anything changes: the group keeps its slice.
                        status::NOT_SUPPORTED
                    } else {
                        classes
                            .channels
                            .set_timeslice(&mut *self.engine, client, handle, params)
                    }
                }
                (Kind::ChannelGroup, channel::CMD_PREEMPT) => {
                    classes
                        .channels
                        .preempt(&mut *self.engine, client, handle, params)
                }
                (Kind::Channel, channel::CMD_CLASS_ENGINE_ID) => {
                    classes.channels.class_engine_id(client, handle, params)
                }
                (Kind::Channel, channel::CMD_CHANNEL_SCHEDULE) => classes
                    .channels
                    .channel_schedule(&mut *self.engine, &view, client, handle, params),
                (Kind::Channel, channel::CMD_CHANNEL_BIND) => {
                    classes
                        .channels
                        .channel_bind(&mut *self.engine, client, handle, params)
                }
                (Kind::Channel, channel::CMD_WORK_SUBMIT_TOKEN) => classes
                    .channels
                    .work_submit_token(&mut *self.engine, &mut *self.os, client, handle, params),
                (Kind::Channel, channel::CMD_SET_WORK_SUBMIT_TOKEN_NOTIF) => classes
                    .channels
                    .set_work_submit_token_notif(client, handle, params),
                (Kind::Device, channel::CMD_CHANNEL_LIST) => {
                    classes.channels.channel_list(client, params, self.nested)
                }
                (Kind::Device, channel::CMD_SET_CHANNEL_PROPERTIES) => {
                    let facts = self.gpus.facts(entry.gpu_id);
                    match facts.filter(|facts| facts.is_pre_gsp() && !facts.is_gv11b()) {
                        Some(facts) if params.len() >= 16 => {
                            // Like stock, only a channel of this client below this device.
                            let channel = get(params, 0);
                            let owner = classes.ancestor_device(client, channel);
                            if owner.is_some_and(|owner| owner.handle == handle) {
                                let minimum = facts.min_timeslice_us();
                                classes.channels.set_channel_properties(
                                    &mut *self.engine,
                                    client,
                                    minimum,
                                    params,
                                )
                            } else {
                                status::INVALID_CHANNEL
                            }
                        }
                        Some(_) => status::INVALID_PARAM_STRUCT,
                        None => status::NOT_SUPPORTED,
                    }
                }
                (Kind::Subdevice, channel::CMD_CTX_BUFFER_SIZE) => classes
                    .channels
                    .context_buffer_size(&mut *self.engine, &view, client, params),
                (Kind::Subdevice, channel::CMD_PROMOTE_CTX) => {
                    classes
                        .channels
                        .promote_ctx(&mut *self.engine, client, params)
                }
                (Kind::Subdevice, channel::CMD_EVICT_CTX) => {
                    classes
                        .channels
                        .evict_ctx(&mut *self.engine, client, params)
                }
                (Kind::Subdevice, CMD_GR_SET_CTXSW_PREEMPTION_MODE) => classes
                    .channels
                    .set_ctxsw_preemption_mode(&mut *self.engine, client, entry.gpu_id, params),
                _ => status::NOT_SUPPORTED,
            };
        classes
            .channels
            .drain_retired_userds(&mut classes.memory, self.os, self.engine);
        // A retirement drained above can release the last hardware reference to a deferred
        // native space root.
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
        st
    }

    #[inline(never)]
    fn unmap_range_for_space(
        &mut self,
        gpu_id: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        len: u64,
        restore_sparse: bool,
    ) -> NvStatus {
        if len == 0 {
            return status::OK;
        }
        if space_pdb != 0 {
            self.engine
                .unmap_space_checked(gpu_id, space_pdb, space_id, va, len, restore_sparse)
        } else {
            self.engine
                .unmap_default_vram_checked(gpu_id, va, len, restore_sparse)
        }
    }

    #[inline(never)]
    fn drain_pending_unmap_cleanup_at(&mut self, idx: usize) {
        let Some(rec) = self.classes.dma_maps[idx] else {
            return;
        };
        if !rec.pending_cleanup || (rec.mem_mapper && !rec.hw_mapped) {
            return;
        }
        if rec.mem_mapper
            && self
                .engine
                .space_retired(rec.gpu, rec.space_pdb, rec.space_id)
        {
            self.retire_pending_unmap_cleanup_at(idx, rec);
            return;
        }
        let restore_sparse = rec.dma_sparse
            && rec.client != 0
            && rec.dma != 0
            && matches!(
                self.classes
                    .memory
                    .find(rec.client, rec.dma)
                    .map(|m| m.backing),
                Some(Backing::Virtual { sparse: true, .. })
            );
        let can_release = if !self.engine.has_engine() && !rec.hw_mapped {
            true
        } else {
            let st = self.unmap_range_for_space(
                rec.gpu,
                rec.space_pdb,
                rec.space_id,
                rec.va,
                rec.size,
                restore_sparse,
            );
            st == status::OK
                || (!rec.mem_mapper
                    && self.engine.has_engine()
                    && !self
                        .engine
                        .space_active(rec.gpu, rec.space_pdb, rec.space_id))
        };
        if can_release {
            self.retire_pending_unmap_cleanup_at(idx, rec);
        }
    }

    fn retire_pending_unmap_cleanup_at(&mut self, idx: usize, rec: DmaMapRecord) {
        let _ = self.classes.dma_map_clear(idx);
        if let Some(backing) = rec.phys_backing {
            self.classes.unpin_and_release_backing(
                self.os,
                self.engine,
                rec.phys_gpu,
                rec.phys_size,
                backing,
            );
        }
        // The last pending cleanup for a removed space's native root has retired; retry
        // releasing the cached root now that neither channels nor deferred unmaps hold it.
        self.classes
            .release_native_space_root(rec.space_id, None, rec.gpu, &mut *self.engine);
    }

    #[inline(never)]
    pub(super) fn recover_mem_mapper_map_pins(&mut self, gpu: u32, hardware_quiesced: bool) {
        if self.classes.dma_maps_live == 0 {
            return;
        }
        for idx in 0..self.classes.dma_maps.len() {
            let Some(rec) = self.classes.dma_maps[idx] else {
                continue;
            };
            if rec.gpu == gpu && rec.mem_mapper && rec.pending_cleanup && rec.hw_mapped {
                if hardware_quiesced {
                    self.retire_pending_unmap_cleanup_at(idx, rec);
                } else {
                    self.drain_pending_unmap_cleanup_at(idx);
                }
            }
        }
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
    }

    #[inline(never)]
    pub fn drain_pending_unmap_cleanups(&mut self) {
        if self.classes.dma_maps_pending != 0 {
            let dtotal = self.classes.dma_maps.len();
            for idx in 0..dtotal {
                self.drain_pending_unmap_cleanup_at(idx);
            }
        }
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
    }

    /// The DMA mappings of `object`, which [`Objects::destruct`] frees. `other_sparse_ref` is another
    /// handle on the same sparse reservation. Not inlined: the module check allows a kernel function
    /// a frame of 1024 bytes, and `destruct` was close to it.
    #[inline(never)]
    fn unmap_dma_of_freed(&mut self, object: &ObjectRef, other_sparse_ref: Option<(u32, u32)>) {
        let sparse_has_other_ref = other_sparse_ref.is_some();
        if self
            .classes
            .dma_maps_active_may_ref(object.client, object.handle)
        {
            let dtotal = self.classes.dma_maps.len();
            for idx in 0..dtotal {
                let Some(rec) = self.classes.dma_maps[idx] else {
                    continue;
                };
                if !rec.pending_cleanup
                    && rec.client == object.client
                    && (rec.dma == object.handle
                        || rec.memory == object.handle
                        || rec.resolved_mem == object.handle)
                {
                    let restore_sparse =
                        rec.dma_sparse && (rec.dma != object.handle || sparse_has_other_ref);
                    let can_release = if !self.engine.has_engine() && !rec.hw_mapped {
                        true
                    } else {
                        let st = self.unmap_range_for_space(
                            rec.gpu,
                            rec.space_pdb,
                            rec.space_id,
                            rec.va,
                            rec.size,
                            restore_sparse,
                        );
                        st == status::OK
                            || (self.engine.has_engine()
                                && !self
                                    .engine
                                    .space_active(rec.gpu, rec.space_pdb, rec.space_id))
                    };
                    if can_release {
                        let _ = self.classes.dma_map_clear(idx);
                        if let Some(b) = rec.phys_backing {
                            self.classes.unpin_and_release_backing(
                                self.os,
                                self.engine,
                                rec.phys_gpu,
                                rec.phys_size,
                                b,
                            );
                        }
                    } else {
                        let (next_client, next_dma) = if restore_sparse {
                            if rec.dma != object.handle {
                                (rec.client, rec.dma)
                            } else if let Some((surv_client, surv_handle)) = other_sparse_ref {
                                (surv_client, surv_handle)
                            } else {
                                (0, 0)
                            }
                        } else {
                            (0, 0)
                        };
                        self.classes.dma_map_set(
                            idx,
                            DmaMapRecord {
                                client: next_client,
                                dma: next_dma,
                                memory: 0,
                                resolved_mem: 0,
                                pending_cleanup: true,
                                dma_sparse: restore_sparse && next_client != 0 && next_dma != 0,
                                ..rec
                            },
                        );
                    }
                }
            }
        }
        // A DMA record removed above can be the last reference to a deferred native space root.
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
    }

    /// The memory object `object`, which [`Objects::destruct`] frees: its CPU mappings and its
    /// backing. `held_by_channel`: a live channel still has its USERD in it. `keep_sparse_orphan`:
    /// the space (directory, identity) that keeps the range reserved. Not inlined, like
    /// [`Self::unmap_dma_of_freed`].
    #[inline(never)]
    fn release_freed_memory(
        &mut self,
        object: &ObjectRef,
        held_by_channel: bool,
        keep_sparse_orphan: Option<(u64, u64)>,
    ) {
        if let Some(memory) = self.classes.memory.remove(object.client, object.handle) {
            if let Some((orphan_pdb, orphan_sid)) = keep_sparse_orphan {
                if let Backing::Virtual {
                    range: Some(ext), ..
                } = memory.backing
                {
                    let _ = self.classes.memory.insert(memory::Object {
                        client: 0,
                        handle: 0,
                        gpu: memory.gpu,
                        size: memory.size,
                        backing: Backing::QuarantinedVirtual {
                            space_pdb: orphan_pdb,
                            space_id: orphan_sid,
                            range: ext,
                        },
                        p2p: 0,
                        device_read_only: false,
                        duped: false,
                    });
                }
            }
            // The object's CPU mappings end with it, in the order they were made.
            let os = &mut *self.os;
            self.classes
                .memory
                .drop_mappings(object.client, object.handle, |mapping| {
                    match memory.backing {
                        Backing::System { pages, .. } => os.user_unmap(pages, mapping.address),
                        Backing::Video { .. } => {
                            memory::release_video_mapping(os, memory.gpu, mapping);
                        }
                        Backing::Register { .. } => {
                            if mapping.kernel {
                                os.kernel_unmap_io(mapping.address);
                            } else {
                                os.unmap_register(memory.gpu, mapping.address);
                            }
                        }
                        _ => {}
                    }
                });
            if let Backing::System { pages, .. } = memory.backing {
                let keep_orphan = (held_by_channel
                    || !self
                        .classes
                        .memory
                        .has_backing_ref(memory.gpu, memory.backing))
                    && self.classes.channels.has_sysmem_userd(pages);
                if keep_orphan && !self.classes.memory.has_system_orphan(pages) {
                    let mut orphan = memory;
                    orphan.client = 0;
                    orphan.handle = 0;
                    let _ = self.classes.memory.insert(orphan);
                }
            }
            self.classes.release_backing_if_unreferenced(
                self.os,
                self.engine,
                memory.gpu,
                memory.size,
                memory.backing,
            );
        }
    }

    /// Retries any `pending_cleanup` DMA records overlapping `[va, va + size)` in the same space
    /// before rejecting a fixed-VA map reuse; retains the record and backing pin if cleanup still
    /// cannot be confirmed.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn drain_overlapping_pending_unmap_cleanups(
        &mut self,
        client: u32,
        dma: u32,
        gpu: u32,
        space_pdb: u64,
        space_id: u64,
        va: u64,
        size: u64,
    ) {
        if self.classes.dma_maps_pending == 0 {
            return;
        }
        let Some(end) = va.checked_add(size) else {
            return;
        };
        let dtotal = self.classes.dma_maps.len();
        for idx in 0..dtotal {
            let Some(rec) = self.classes.dma_maps[idx] else {
                continue;
            };
            if !rec.pending_cleanup || rec.size == 0 {
                continue;
            }
            let same_space = dma_record_matches_space(&rec, gpu, space_pdb, space_id)
                || (rec.client != 0 && rec.client == client && rec.dma == dma);
            if !same_space {
                continue;
            }
            let rec_end = rec.va.saturating_add(rec.size);
            if rec.va < end && rec_end > va {
                self.drain_pending_unmap_cleanup_at(idx);
            }
        }
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
    }

    #[inline(never)]
    fn user_shared_data_poll_union(&self, gpu_id: u32) -> u64 {
        let mut union = 0u64;
        for entry in self.classes.user_shared_data_polls.iter().flatten() {
            if entry.gpu_id == gpu_id {
                union |= entry.polled_data_mask;
            }
        }
        union
    }

    #[inline(never)]
    fn has_rusd_poll_pending(&self, gpu_id: u32) -> bool {
        self.gpus.rusd_poll_dirty(gpu_id)
    }

    #[inline(never)]
    fn set_rusd_poll_pending(&mut self, gpu_id: u32) {
        self.gpus.set_rusd_poll_dirty(gpu_id, true);
    }

    #[inline(never)]
    fn clear_rusd_poll_pending(&mut self, gpu_id: u32) {
        self.gpus.set_rusd_poll_dirty(gpu_id, false);
    }

    #[inline(never)]
    fn remove_user_shared_data_poll(&mut self, client: u32, handle: u32) -> Option<(u32, u64)> {
        if self.classes.user_shared_data_polls_live == 0 {
            return None;
        }
        for idx in 0..self.classes.user_shared_data_polls.len() {
            if let Some(entry) = self.classes.user_shared_data_polls[idx] {
                if entry.client == client && entry.handle == handle {
                    if self
                        .classes
                        .user_shared_data_polls
                        .clear_slot(idx)
                        .is_some()
                    {
                        self.classes.user_shared_data_polls_live =
                            self.classes.user_shared_data_polls_live.saturating_sub(1);
                    }
                    return Some((entry.gpu_id, entry.polled_data_mask));
                }
            }
        }
        None
    }

    #[inline(never)]
    fn handle_user_shared_data_poll(
        &mut self,
        client: u32,
        handle: u32,
        gpu_id: u32,
        requested_mask: u64,
    ) -> NvStatus {
        let Some(prev_mask) = self
            .classes
            .user_shared_data_polls
            .iter_mut()
            .flatten()
            .find(|e| e.client == client && e.handle == handle)
            .map(|e| {
                let prev = e.polled_data_mask;
                e.polled_data_mask = requested_mask;
                prev
            })
        else {
            return status::OBJECT_NOT_FOUND;
        };
        let pending = self.has_rusd_poll_pending(gpu_id);
        if prev_mask == requested_mask && !pending {
            return status::OK;
        }
        let union_mask = self.user_shared_data_poll_union(gpu_id);
        let st = self
            .engine
            .request_user_shared_data_poll(gpu_id, union_mask);
        if st == status::OK {
            self.clear_rusd_poll_pending(gpu_id);
        } else {
            if let Some(e) = self
                .classes
                .user_shared_data_polls
                .iter_mut()
                .flatten()
                .find(|e| e.client == client && e.handle == handle)
            {
                e.polled_data_mask = prev_mask;
            }
            self.set_rusd_poll_pending(gpu_id);
        }
        st
    }

    fn child(&mut self, object: &ObjectRef, kind: Kind) -> NvStatus {
        let gpu_id = self
            .classes
            .find(object.client, object.parent)
            .map_or(0, |parent| parent.gpu_id);
        self.classes.insert(Entry {
            client: object.client,
            handle: object.handle,
            parent: object.parent,
            kind,
            gpu_id,
            instance: if matches!(kind, Kind::BinaryApi | Kind::SmcSession) {
                object.class
            } else {
                0
            },
            cache_instance: None,
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        })
    }

    /// `migconfigsessionConstruct_IMPL` (`0xc639`) and `migmonitorsessionConstruct_IMPL`
    /// (`0xc640`) (`mig_config_session.c:45-86`, `mig_monitor_session.c:45-86`, `os.c:4992-5073`).
    #[inline(never)]
    fn construct_smc_session(
        &mut self,
        object: &ObjectRef,
        params: &[u8],
        scope: &Scope,
    ) -> NvStatus {
        let minor = match object.class {
            CLASS_AMPERE_SMC_CONFIG_SESSION => memory::CAP_MINOR_MIG_CONFIG,
            CLASS_AMPERE_SMC_MONITOR_SESSION => memory::CAP_MINOR_MIG_MONITOR,
            _ => return status::INVALID_CLASS,
        };
        if params.len() < 8 {
            return status::INVALID_ARGUMENT;
        }
        // `NVC639_ALLOCATION_PARAMETERS` / `NVC640_ALLOCATION_PARAMETERS` (`clc639.h:38-47`,
        // `clc640.h:38-47`): `{ NvU64 capDescriptor; }`, truncated to `int fd` in `os.c:5001`.
        let fd = quad(params, 0) as i32;
        let token = match self.os.acquire_cap(minor, fd) {
            Ok(token) => token,
            Err(st) if st == status::NOT_SUPPORTED => {
                // On platforms without `nvidia-caps` (`pSys->pOsRmCaps == NULL`), stock falls
                // back to `rmclientIsAdmin` (`mig_config_session.c:71-78`).
                if !scope.caller.admin && !scope.caller.is_kernel() {
                    return status::INSUFFICIENT_PERMISSIONS;
                }
                0
            }
            Err(st) => return st,
        };
        let Some(cap_slot) = self.classes.cap_sessions.ensure_slot() else {
            if token != 0 {
                self.os.release_cap(token);
            }
            return status::INSUFFICIENT_RESOURCES;
        };
        *cap_slot = Some(CapSession {
            client: object.client,
            handle: object.handle,
            class: object.class,
            token,
        });
        let st = self.child(object, Kind::SmcSession);
        if st != status::OK {
            let _ = self
                .classes
                .remove_cap_session(object.client, object.handle);
            if token != 0 {
                self.os.release_cap(token);
            }
            return st;
        }
        status::OK
    }

    #[inline(never)]
    fn construct_semsurf(&mut self, object: &ObjectRef, params: &[u8]) -> NvStatus {
        let gpu_id = self
            .classes
            .find(object.client, object.parent)
            .map_or(0, |parent| parent.gpu_id);
        if params.len() >= 16 && quad(params, 8) != 0 {
            return status::INVALID_ARGUMENT;
        }
        let h_sem = if params.len() >= 4 { get(params, 0) } else { 0 };
        let h_max = if params.len() >= 8 { get(params, 4) } else { 0 };
        let mut semsurf_id = 0u32;
        let mut pinned_sem: Option<memory::Object> = None;
        let mut pinned_max: Option<memory::Object> = None;
        let mut alias_slot_idx: Option<usize> = None;
        if h_sem != 0 {
            let Some(sem_mem) = self.classes.memory.find(object.client, h_sem) else {
                return status::INVALID_OBJECT_HANDLE;
            };
            let (max_mem, same_as_sem) = if h_max == 0 {
                (None, false)
            } else if h_max == h_sem {
                (None, true)
            } else {
                let Some(m) = self.classes.memory.find(object.client, h_max) else {
                    return status::INVALID_OBJECT_HANDLE;
                };
                (Some(m), false)
            };
            // semsurfConstruct_IMPL takes only memory whose NVOS32_ATTR_LOCATION is PCI; the RUSD object is built
            // with attr 0 (gpushareddataConstruct_IMPL -> memConstructCommon), so a semaphore surface is never made
            // on the GPU's RUSD buffer (GSP-RM writes it; the kernel side would write semaphore values into it)
            if let memory::Backing::System { pages, .. } = sem_mem.backing {
                if self.classes.rusd.is_buffer(sem_mem.gpu, pages) {
                    return status::INVALID_PARAMETER;
                }
            }
            let caps = self.gpus.facts_mut(gpu_id).map_or(0, |g| g.semsurf_caps());
            let monitored_fence = (caps & 1) != 0;
            let is_64bit = (caps & 2) != 0;
            // the same for a separate max-submitted memory, which semsurfConstruct_IMPL maps and checks for
            // NVOS32_ATTR_LOCATION_PCI only without 64-bit semaphores (the kernel side writes max values into it)
            if !is_64bit {
                if let Some(memory::Object {
                    gpu,
                    backing: memory::Backing::System { pages, .. },
                    ..
                }) = max_mem
                {
                    if self.classes.rusd.is_buffer(gpu, pages) {
                        return status::INVALID_PARAMETER;
                    }
                }
            }
            // one that a GPU teardown left would hold its memory against the new one
            self.classes.reap_semsurfs(self.os, self.engine);
            let id = self.classes.next_semsurf_id;
            let mut memory_id = id;
            if let memory::Backing::System { pages, .. } = sem_mem.backing {
                let shares = |existing: &&SemSurfEntry| {
                    let pin = self.classes.memory.find(0, existing.sem_pin);
                    pin.is_some_and(|m| {
                        matches!(m.backing, memory::Backing::System { pages: p, .. } if p == pages)
                    })
                };
                let surfaces = self.classes.semsurfs.iter().flatten();
                for existing in surfaces.filter(shares) {
                    if monitored_fence && existing.monitored_fence {
                        return status::IN_USE;
                    }
                    memory_id = existing.memory_id;
                }
            }
            self.classes.next_semsurf_id = id.wrapping_add(1).max(1);
            let sem_pin_h = 0x8000_0000 | id;
            let mut sem_pin = sem_mem;
            sem_pin.client = 0;
            sem_pin.handle = sem_pin_h;
            sem_pin.duped = true;
            if self.classes.memory.insert(sem_pin).is_err() {
                return status::INSUFFICIENT_RESOURCES;
            }
            let max_pin_h = if let Some(mut m_pin) = max_mem {
                let h = 0x9000_0000 | id;
                m_pin.client = 0;
                m_pin.handle = h;
                m_pin.duped = true;
                if self.classes.memory.insert(m_pin).is_err() {
                    let _ = self.classes.memory.remove(0, sem_pin_h);
                    return status::INSUFFICIENT_RESOURCES;
                }
                h
            } else {
                0
            };
            let rec = SemSurfEntry {
                id,
                memory_id,
                refcount: 1,
                export_refs: 0,
                gpu: gpu_id,
                sem_pin: sem_pin_h,
                max_pin: max_pin_h,
                same_as_sem,
                is_64bit,
                monitored_fence,
            };
            if self.classes.semsurfs.insert(rec).is_none() {
                let _ = self.classes.memory.remove(0, sem_pin_h);
                if max_pin_h != 0 {
                    let _ = self.classes.memory.remove(0, max_pin_h);
                }
                return status::INSUFFICIENT_RESOURCES;
            }
            // Mirror into `sem_surfs` for alias/dup and POSIX FD export/import lifecycle.
            // System, Video, and nonzero-lock UserPages backings have a resource key for
            // `pin_export`/`unpin_export`. 32-bit surfaces read/write the max backing as System
            // memory, while 64-bit surfaces never read it and can accept nonzero-lock UserPages.
            let max_entry = if same_as_sem { Some(sem_mem) } else { max_mem };
            let pinnable = |b: memory::Backing| {
                matches!(
                    b,
                    memory::Backing::System { .. } | memory::Backing::Video { .. }
                )
            };
            let max_ok = |m: memory::Object| {
                pinnable(m.backing)
                    || (is_64bit
                        && matches!(m.backing, memory::Backing::UserPages { lock, .. } if lock != 0))
            };
            if !pinnable(sem_mem.backing) || max_entry.is_some_and(|m| !max_ok(m)) {
                self.classes.release_semsurf_ref(id, self.os, self.engine);
                return status::INVALID_OBJECT_HANDLE;
            }
            let Some(sem_slot_idx) = self.classes.sem_surfs.alloc_slot() else {
                self.classes.release_semsurf_ref(id, self.os, self.engine);
                return status::INSUFFICIENT_RESOURCES;
            };
            if !self.classes.pin_semsurf_backings(
                sem_mem.gpu,
                sem_mem.backing,
                max_entry.map_or(0, |m| m.gpu),
                max_entry.map(|m| m.backing),
            ) {
                self.classes.release_semsurf_ref(id, self.os, self.engine);
                return status::INSUFFICIENT_RESOURCES;
            }
            self.classes.sem_surfs[sem_slot_idx] = Some(SemaphoreSurfaceEntry {
                client: object.client,
                handle: object.handle,
                semsurf_id: id,
                sem_gpu: sem_mem.gpu,
                sem_size: sem_mem.size,
                sem_backing: sem_mem.backing,
                max_gpu: max_entry.map_or(0, |m| m.gpu),
                max_size: max_entry.map_or(0, |m| m.size),
                max_backing: max_entry.map(|m| m.backing),
                same_as_sem,
                is_64bit,
            });
            pinned_sem = Some(sem_mem);
            pinned_max = max_entry;
            alias_slot_idx = Some(sem_slot_idx);
            // Match `semsurfConstruct_IMPL` (`0x26a879..0x26a8bf`): initialize every slot's
            // monitored-fence threshold (`+0x10`) to `u64::MAX` when monitored fences are enabled.
            if monitored_fence {
                if let memory::Backing::System { pages, .. } = sem_mem.backing {
                    let slots = sem_mem.size / SEMSURF_STRIDE;
                    let init_thresh = u64::MAX.to_le_bytes();
                    let mut i = 0u64;
                    while i < slots {
                        let off = i * SEMSURF_STRIDE + SEMSURF_MONITORED_FENCE_OFF;
                        let _ = self.os.kernel_write(sem_mem.gpu, pages, off, &init_thresh);
                        i += 1;
                    }
                }
            }
            semsurf_id = id;
        }
        let st = self.classes.insert(Entry {
            client: object.client,
            handle: object.handle,
            parent: object.parent,
            kind: Kind::SemaphoreSurface,
            gpu_id,
            instance: semsurf_id,
            cache_instance: None,
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        });
        if st != status::OK {
            if let Some(m) = pinned_sem {
                self.classes.memory.unpin_export(m.gpu, m.backing);
            }
            if let Some(m) = pinned_max {
                self.classes.memory.unpin_export(m.gpu, m.backing);
            }
            if let Some(idx) = alias_slot_idx {
                self.classes.clear_semsurf_slot(idx);
            }
            if semsurf_id != 0 {
                self.classes
                    .release_semsurf_ref(semsurf_id, self.os, self.engine);
            }
        }
        st
    }

    fn ancestor_allows_display_class(&mut self, object: &ObjectRef) -> bool {
        self.classes
            .ancestor_device(object.client, object.parent)
            .and_then(|d| self.gpus.facts_mut(d.gpu_id))
            .is_some_and(|f| f.allows_display_rm_class(object.class))
    }
}

impl<const N: usize, A: RmAlloc> Objects for Bound<'_, N, A> {
    fn construct(
        &mut self,
        object: &ObjectRef,
        _: &'static ResourceDescriptor,
        params: &mut [u8],
        scope: &Scope,
    ) -> NvStatus {
        // On a Turing–Rubin GPU run by GSP-RM these live in GSP-RM (the kernel's gsp_route.rs / gsp_bringup.rs
        // makes them there, or fails the allocation); nvdriver keeps a plain child for the handle: channel groups,
        // context shares, channels, compute/3D/2D/I2M/copy/media objects, display objects, sync/export objects,
        // and events below them. Display-enabled pre-GSP GPUs (Volta Quadro GV100 / TITAN V) also allocate
        // display RM objects (`0x0073`, `0xc370`, `0xc372`, NvDisplay channels) here.
        let is_gsp_only_class = matches!(
            object.class,
            0xa06c
                | 0x902d
                | 0x9072
                // NV2082_BINAPI_PRIVILEGED (`RS_FLAGS_ALLOC_RPC_TO_PHYS_RM`, like NV2081_BINAPI); the server's
                // class flags have already refused a caller without administrator rights
                | 0x2082
                | 0xa140
                | 0xcd40
                | 0xc46f
                | 0xc56f
                | 0xc86f
                | 0xc96f
                | 0xca6f
                | 0xc5c0
                | 0xc6c0
                | 0xc7c0
                | 0xc9c0
                | 0xcbc0
                | 0xcdc0
                | 0xcec0
                | 0xc597
                | 0xc697
                | 0xc797
                | 0xc997
                | 0xcb97
                | 0xcd97
                | 0xce97
                | 0x9096
                | 0xa040
                | 0xc5b5
                | 0xc6b5
                | 0xc7b5
                | 0xc8b5
                | 0xc9b5
                | 0xcab5
                // Turing–Blackwell NVDEC / NVENC / NVJPG / OFA media engine classes
                | 0xb8b0
                | 0xc4b0
                | 0xc6b0
                | 0xc7b0
                | 0xc9b0
                | 0xcdb0
                | 0xceb0
                | 0xcfb0
                | 0xd1b0
                | 0xb4b7
                | 0xc4b7
                | 0xc7b7
                | 0xc9b7
                | 0xceb7
                | 0xcfb7
                | 0xd0b7
                | 0xd1b7
                | 0xb8d1
                | 0xc4d1
                | 0xc9d1
                | 0xcdd1
                | 0xcfd1
                | 0xb8fa
                | 0xc6fa
                | 0xc7fa
                | 0xc9fa
                | 0xcdfa
                | 0xcefa
                | 0xcffa
                | 0xd1fa
                | 0x00e0
                | 0x00fe
        );
        let is_disp_obj_class =
            crate::gpu::display::DisplayProfile::is_display_rm_class(object.class)
                && !matches!(
                    object.class,
                    0xc371
                        | 0xc671
                        | 0xc771
                        | 0xc971
                        | 0xca71
                        | 0xcb71
                        | 0xc373
                        | 0xc573
                        | 0xc673
                        | 0xc773
                        | 0xc973
                        | 0xca73
                        | 0xcb73
                        | 0xc37d
                        | 0xc57d
                        | 0xc67d
                        | 0xc77d
                        | 0xc97d
                        | 0xca7d
                        | 0xcb7d
                        | 0xc37e
                        | 0xc57e
                        | 0xc67e
                        | 0xc97e
                        | 0xca7e
                        | 0xcb7e
                        | 0xc37b
                        | 0xc57b
                        | 0xc67b
                        | 0xc97b
                        | 0xca7b
                        | 0xcb7b
                        | 0xc37a
                        | 0xc57a
                        | 0xc67a
                        | 0xc97a
                        | 0xca7a
                        | 0xcb7a
                );
        if is_gsp_only_class || is_disp_obj_class {
            if let Some(d) = self.classes.ancestor_device(object.client, object.parent) {
                let allowed = self.gpus.facts_mut(d.gpu_id).is_some_and(|f| {
                    if is_disp_obj_class {
                        f.allows_display_rm_class(object.class)
                    } else {
                        f.uses_gsp_rm()
                    }
                });
                if allowed {
                    return self.child(object, Kind::BinaryApi);
                }
            }
        }
        // Userspace OS events under a GSP-RM BinaryApi parent (e.g. GSP display or GSP channel):
        // register in `events.events` via `self.event()` when a valid source and OS event FD
        // are provided so GSP posted events can be delivered; fall back to a `BinaryApi`
        // placeholder strictly on GSP-RM GPUs when no host OS event registration applies.
        // Pre-GSP GPUs (including display-present GV100) skip this GSP-only fallback and reach
        // `event::Table::construct` directly via the `match object.class` arm below so real
        // registration errors (such as `OBJECT_NOT_FOUND`) are preserved.
        if matches!(object.class, 0x05 | 0x79)
            && self
                .classes
                .find(object.client, object.parent)
                .is_some_and(|p| matches!(p.kind, Kind::BinaryApi))
            && self
                .classes
                .ancestor_device(object.client, object.parent)
                .and_then(|d| self.gpus.facts_mut(d.gpu_id))
                .is_some_and(|f| f.uses_gsp_rm())
        {
            let st = self.event(object, object.class, scope.caller.is_kernel(), params);
            if st == status::OK {
                return status::OK;
            }
            return self.child(object, Kind::BinaryApi);
        }
        match object.class {
            CLASS_DEVICE => self.device(object, params, scope),
            CLASS_SUBDEVICE => self.subdevice(object, params),
            0x2 => {
                let st = self.child(object, Kind::ContextDma);
                if st == status::OK && params.len() >= 12 {
                    // The memory object it is bound to (`ctxdmaConstruct` takes `hMemory` as a Memory
                    // only): 0 when the handle names none.
                    let memory_id =
                        memory_id32(self.classes.memory.object_id(object.client, get(params, 8)));
                    if let Some(entry) = self.classes.find_mut(object.client, object.handle) {
                        entry.ctxdma_flags = get(params, 4);
                        entry.instance = get(params, 8);
                        entry.ctxdma_memory_id = memory_id;
                        if params.len() >= 24 {
                            let off = quad(params, 16);
                            entry.dma_offset = off;
                            entry.ctxdma_offset = off;
                        }
                        if params.len() >= 32 {
                            let lim = quad(params, 24);
                            entry.dma_limit = lim;
                            entry.ctxdma_limit = lim;
                        }
                    }
                }
                st
            }
            // `ksmdbgssnConstruct_IMPL`: `hAppClient` (+4, 0 = the caller's client), `hClass3dObject` (+8).
            CLASS_DEBUGGER => {
                let app = match crate::le::u32(params, 4) {
                    0 => object.client,
                    app => app,
                };
                let target = self.classes.channels.object(app, crate::le::u32(params, 8));
                let st = self.child(object, Kind::BinaryApi);
                if st == status::OK
                    && let Some(entry) = self.classes.find_mut(object.client, object.handle)
                {
                    entry.dma_offset = target.map_or(0, |target| target.serial);
                }
                st
            }
            CLASS_BINARY_API
            | CLASS_DEBUGGER_V2
            | CLASS_GF100_PROFILER
            | CLASS_MAXWELL_PROFILER
            | CLASS_MAXWELL_PROFILER_CONTEXT
            | CLASS_MAXWELL_PROFILER_DEVICE
            | CLASS_ACCESS_COUNTER_NOTIFY_BUFFER
            | CLASS_MAXWELL_SEC2
            | CLASS_NVENC_SW_SESSION
            | CLASS_NVFBC_SW_SESSION
            | CLASS_GF100_TIMED_SEMAPHORE_SW
            | CLASS_SUBDEVICE_DIAG
            | CLASS_NV40_I2C
            | CLASS_GF100_DISP_SF_USER
            | CLASS_GF100_ZBC_CLEAR
            | CLASS_MEMORY_MAPPER
            | CLASS_AMPERE_SMC_PARTITION_REF
            | CLASS_AMPERE_SMC_EXEC_PARTITION_REF
            | CLASS_KEPLER_DEVICE_VGPU
            | CLASS_HOST_VGPU_DEVICE
            | CLASS_GRID_DISPLAYLESS
            | CLASS_HOST_VGPU_DEVICE_KERNEL
            | CLASS_AMP_OFA
            | CLASS_ADA_OFA
            | CLASS_HOPPER_OFA
            | CLASS_AMP_NVJPG
            | CLASS_HOPPER_NVJPG
            | CLASS_MEMORY_MULTICAST_FABRIC
            | 0x90e0
            | 0x90e1
            | 0x90e7
            | 0x90e8
            | 0x90ec
            | 0xc3e0
            | 0xc3e1
            | channel::CLASS_FAULT_BUFFER_MAXWELL => self.child(object, Kind::BinaryApi),
            // `GP100_SUBDEVICE_FB` (`0xc0e1`, present on Pascal GPUs; `0xc0e0` is absent on GP104
            // so `libnvidia-ml` skips SRAM ECC and queries DRAM ECC via `0xc0e1`).
            0xc0e1 => {
                let is_pascal = self
                    .device_above(object)
                    .and_then(|d| self.gpus.facts_mut(d.gpu_id))
                    .is_some_and(|f| f.is_pascal());
                if !is_pascal {
                    return status::NOT_SUPPORTED;
                }
                self.child(object, Kind::BinaryApi)
            }
            // `NV_SEMAPHORE_SURFACE` (`0x00da`, `semsurfConstruct_IMPL`, 16 B):
            // `+0 hSemaphoreMem`, `+4 hMaxSubmittedMem`, `+8 flags (must be 0)`.
            CLASS_SEMAPHORE_SURFACE => self.construct_semsurf(object, params),
            // `NV01_MEMORY_VIRTUAL` (`0x70`, `NV_MEMORY_VIRTUAL_ALLOCATION_PARAMS`, 24 B):
            // dynamic virtual-address-space handle referencing `hVASpace` at +16 (0 = device default).
            0x70 => {
                if let Some(device) = self.device_above(object) {
                    if !self.classes.memory.has_room() {
                        return status::INSUFFICIENT_RESOURCES;
                    }
                    let raw_vas = if params.len() >= 20 {
                        get(params, 16)
                    } else {
                        0
                    };
                    let h_va_space = if raw_vas == u32::MAX { 0 } else { raw_vas };
                    if h_va_space != 0 {
                        match self.classes.find(object.client, h_va_space) {
                            None => return status::OBJECT_NOT_FOUND,
                            Some(e) if e.kind != Kind::VaSpace => {
                                return status::INVALID_OBJECT_HANDLE;
                            }
                            Some(_) => {}
                        }
                    }
                    let limit = if params.len() >= 16 {
                        quad(params, 8)
                    } else {
                        0
                    };
                    self.memory_entry(
                        object,
                        memory::Object {
                            client: object.client,
                            handle: object.handle,
                            gpu: device.gpu_id,
                            size: limit,
                            backing: Backing::Virtual {
                                space: h_va_space,
                                range: None,
                                pte_kind: 0,
                                page_size: memory::PAGE_4K,
                                sparse: false,
                            },
                            p2p: 0,
                            device_read_only: false,
                            duped: false,
                        },
                    )
                } else {
                    self.child(object, Kind::BinaryApi)
                }
            }
            CLASS_CONFIDENTIAL_COMPUTE => self.child(object, Kind::ConfidentialCompute),
            // `MPS_COMPUTE` (`0x900e`, `MpsApi`, `mps_api.c:35-52`, `resource_list.h:94-103`):
            // host-side non-privileged root-client tag object (`RS_NONE` params, single-instance).
            CLASS_MPS_COMPUTE => self.child(object, Kind::MpsCompute),
            CLASS_AMPERE_SMC_CONFIG_SESSION | CLASS_AMPERE_SMC_MONITOR_SESSION => {
                self.construct_smc_session(object, params, scope)
            }
            vaspace::CLASS_VASPACE => self.va_space(object, params),
            CLASS_P2P => self.p2p_object(object, params),
            vaspace::CLASS_THIRD_PARTY_P2P => self.third_party_p2p(object, params),
            memory::CLASS_VIDEO => self.video_memory(object, params),
            memory::CLASS_SYSTEM => self.system_memory(object, params),
            // `NV01_MEMORY_LOCAL_PRIVILEGED` (`0x3f`, `regmemConstruct_IMPL`): BAR0 register space.
            // NOT admin-gated: the stock userspace GL driver issues exactly this
            // allocation (RM_ALLOC_MEMORY class 0x3f, 0x10000 bytes) inside
            // eglCreateContext for every unprivileged client, and stock RM allows it
            // ([O] ioctl trace, round 38: root status 0x0, uid-1000 status 0x1b here
            // caused EGL_BAD_ALLOC). Denying it breaks all non-root GL.
            memory::CLASS_LOCAL_PRIVILEGED => {
                let bar0_size = self
                    .device_above(object)
                    .and_then(|d| self.gpus.facts_mut(d.gpu_id))
                    .and_then(|f| f.bars)
                    .map_or(0x100_0000, |b| b.bar0_size.max(0x100_0000));
                self.register_window(object, 0, bar0_size, false, false, true)
            }
            // `NV01_MEMORY_LOCAL_USER` (`0xc2`, `_rmAllocMemoryLocalUser`): full-FB alias handle
            // returning FB byte length in `params[0..8]` without reserving VRAM heap.
            0xc2 => {
                let st = self.child(object, Kind::BinaryApi);
                if st == status::OK && params.len() >= 8 {
                    let fb_bytes = self
                        .device_above(object)
                        .and_then(|d| self.gpus.facts_mut(d.gpu_id))
                        .map_or(0x4_0000_0000u64, |f| {
                            if let Some(v) = f.video {
                                (v.last.saturating_add(1).saturating_add(0x3fff_ffff))
                                    & !0x3fff_ffff
                            } else if let Some(b) = f.bars {
                                b.bar1_size.max(0x1000_0000)
                            } else {
                                0x4_0000_0000
                            }
                        });
                    crate::le::idx::put_u64(params, 0, fb_bytes);
                }
                st
            }
            memory::CLASS_VIRTUAL => self.virtual_memory(object, params),
            memory::CLASS_OS_DESCRIPTOR => self.os_descriptor_memory(object, params, scope),
            // Usermode doorbell window (`kfifoGetUsermodeMapInfo_GV100` -> `NV_REG_BASE_USERMODE`):
            // BAR0 offset is a GPU architecture property (0x81_0000 on Volta, 0xbb_0000 =
            // NV_VIRTUAL_FUNCTION + 0x30000 on Turing–Blackwell GSP-RM GPUs) regardless of
            // whether the client allocates VOLTA_USERMODE_A (0xc361), TURING_USERMODE_A (0xc461),
            // AMPERE_USERMODE_A (0xc561), HOPPER_USERMODE_A (0xc661), or BLACKWELL_USERMODE_A (0xc761).
            memory::CLASS_USERMODE
            | memory::CLASS_TURING_USERMODE
            | 0xc561
            | memory::CLASS_HOPPER_USERMODE
            | 0xc761
            | 0xc861 => {
                let is_gsp = self
                    .device_above(object)
                    .and_then(|d| self.gpus.facts_mut(d.gpu_id))
                    .is_some_and(|f| f.uses_gsp_rm());
                let base = if is_gsp { 0xbb_0000 } else { 0x81_0000 };
                // NV_HOPPER_USERMODE_A_PARAMS: bBar1Mapping, bPriv
                let bar1 = object.class >= 0xc661 && params.first().is_some_and(|b| *b != 0);
                self.register_window(object, base, 0x1_0000, true, bar1, false)
            }
            // NvDisplay `DispSfUser` (`*71`, `kdispGetDisplaySfUserBaseAndSize_v03_00`: BAR0 0x6f0000, 4 KiB)
            // and `DispCapabilities` (`*73`, `kdispGetDisplayCapsBaseAndSize_v03_00`: BAR0 0x640000, 4 KiB).
            0xc371 | 0xc671 | 0xc771 | 0xc971 | 0xca71 | 0xcb71 => {
                if !self.ancestor_allows_display_class(object) {
                    return status::NOT_SUPPORTED;
                }
                self.register_window(object, 0x6f_0000, 0x1000, false, false, false)
            }
            0xc373 | 0xc573 | 0xc673 | 0xc773 | 0xc973 | 0xca73 | 0xcb73 => {
                if !self.ancestor_allows_display_class(object) {
                    return status::NOT_SUPPORTED;
                }
                self.register_window(object, 0x64_0000, 0x1000, false, false, false)
            }
            // NvDisplay Core / Window / WindowImm / CursorImm channels: register BAR0 user-area
            // window (`_nv040100rm`) so kernel/userspace `NvRmMapMemory` maps PUT/GET registers.
            0xc37d | 0xc57d | 0xc67d | 0xc77d | 0xc97d | 0xca7d | 0xcb7d | 0xc37e | 0xc57e
            | 0xc67e | 0xc97e | 0xca7e | 0xcb7e | 0xc37b | 0xc57b | 0xc67b | 0xc97b | 0xca7b
            | 0xcb7b | 0xc37a | 0xc57a | 0xc67a | 0xc97a | 0xca7a | 0xcb7a => {
                let Some(d) = self.classes.ancestor_device(object.client, object.parent) else {
                    return status::NOT_SUPPORTED;
                };
                let (allowed, is_gsp, head_mask, window_mask) = self
                    .gpus
                    .facts_mut(d.gpu_id)
                    .map_or((false, false, 0, 0), |f| {
                        let is_gsp = f.uses_gsp_rm();
                        let (hmask, wmask) = if is_gsp {
                            (0xff, 0xffff_ffff)
                        } else {
                            f.display_profile()
                                .map_or((0, 0), |p| (p.head_mask(), p.window_mask()))
                        };
                        (
                            f.allows_display_rm_class(object.class),
                            is_gsp,
                            hmask,
                            wmask,
                        )
                    });
                if !allowed {
                    return status::NOT_SUPPORTED;
                }
                use crate::gpu::display::display_channels::{
                    nvdisp_user_area, nvdisp_v0300_channel_num, DispChannelClass,
                };
                let inst = if params.len() >= 4 { get(params, 0) } else { 0 };
                let area = DispChannelClass::from_rm_class(object.class).and_then(|cls| {
                    nvdisp_v0300_channel_num(cls, inst, head_mask, window_mask)
                        .map(|ch| nvdisp_user_area(cls, ch))
                });
                let st = match area {
                    Ok(a) if a.size != 0 => self.register_window(
                        object,
                        u64::from(a.offset),
                        u64::from(a.size),
                        false,
                        false,
                        false,
                    ),
                    Ok(_) | Err(_) if is_gsp => self.child(object, Kind::BinaryApi),
                    Ok(_) => return status::INVALID_ARGUMENT,
                    Err(code) => return NvStatus(code),
                };
                if st == status::OK {
                    if let Some(entry) = self.classes.find_mut(object.client, object.handle) {
                        entry.instance = inst;
                        entry.is_notifier = true;
                    }
                }
                st
            }
            // `NV_MEMORY_EXPORT` (`0x00e0`).
            0x00e0 => self.child(object, Kind::BinaryApi),
            // `RM_USER_SHARED_DATA` (`0xde`): 16 KiB shared-data sysmem buffer.
            memory::CLASS_USER_SHARED_DATA => {
                // a GPU run by GSP-RM 615 maps its one RUSD buffer, whose poll requests the kernel side sends
                // (`rmapi::rusd`); every other GPU keeps the path below
                if let Some(st) = self.shared_data(object) {
                    return st;
                }
                let initial_mask = if params.len() >= 8 {
                    u64::from_le_bytes([
                        params[0], params[1], params[2], params[3], params[4], params[5],
                        params[6], params[7],
                    ])
                } else {
                    0
                };
                let shared_rusd = self.device_above(object).and_then(|d| {
                    self.engine
                        .user_shared_data_backing(d.gpu_id)
                        .map(|t| (d.gpu_id, t))
                });
                let st = if let Some((gpu_id, shared_tok)) = shared_rusd {
                    if !self.classes.memory.has_room() {
                        status::INSUFFICIENT_RESOURCES
                    } else {
                        let shared_backing = Backing::System {
                            pages: shared_tok,
                            contiguous: true,
                            cache: 0,
                            gpu_cacheable: false,
                            kernel_mapped: false,
                            shared: true,
                            pte_kind: 0,
                            spilled: false,
                        };
                        let already_held =
                            self.classes.memory.has_backing_ref(gpu_id, shared_backing);
                        let ret_st = if already_held {
                            status::OK
                        } else {
                            self.os.retain_shared_pages(shared_tok)
                        };
                        if ret_st != status::OK {
                            ret_st
                        } else {
                            let rc = self.memory_entry(
                                object,
                                memory::Object {
                                    client: object.client,
                                    handle: object.handle,
                                    gpu: gpu_id,
                                    size: 0x4000,
                                    backing: shared_backing,
                                    p2p: 0,
                                    device_read_only: false,
                                    duped: false,
                                },
                            );
                            if rc != status::OK && !already_held {
                                self.os.release_shared_pages(shared_tok);
                            }
                            rc
                        }
                    }
                } else {
                    let mut synth = [0u8; memory::PARAMS];
                    put(&mut synth, 0, 0x4e56_5253);
                    put(&mut synth, 24, 0x2a00_0000);
                    put(&mut synth, 64, 0x4000);
                    self.system_memory(object, &mut synth)
                };
                if st != status::OK {
                    return st;
                }
                let Some(device) = self.device_above(object) else {
                    return status::OK;
                };
                let gpu_id = device.gpu_id;
                if self
                    .classes
                    .insert_user_shared_data_poll(
                        object.client,
                        object.handle,
                        gpu_id,
                        initial_mask,
                    )
                    .is_err()
                {
                    if let Some(mem) = self.classes.memory.remove(object.client, object.handle) {
                        if !self.classes.memory.has_backing_ref(mem.gpu, mem.backing) {
                            memory::release(&mem, self.os, self.engine);
                        }
                    }
                    let _ = self.classes.remove(object.client, object.handle);
                    return status::INSUFFICIENT_RESOURCES;
                }
                let is_rusd_arch = self
                    .gpus
                    .facts_mut(gpu_id)
                    .is_some_and(|f| f.arch()[0] >= 0x170);
                if shared_rusd.is_some()
                    && is_rusd_arch
                    && (initial_mask != 0 || self.has_rusd_poll_pending(gpu_id))
                {
                    let union_mask = self.user_shared_data_poll_union(gpu_id);
                    let poll_st = self
                        .engine
                        .request_user_shared_data_poll(gpu_id, union_mask);
                    if poll_st == status::OK {
                        self.clear_rusd_poll_pending(gpu_id);
                    } else if initial_mask != 0 {
                        self.set_rusd_poll_pending(gpu_id);
                        self.remove_user_shared_data_poll(object.client, object.handle);
                        if let Some(mem) = self.classes.memory.remove(object.client, object.handle)
                        {
                            if !self.classes.memory.has_backing_ref(mem.gpu, mem.backing) {
                                memory::release(&mem, self.os, self.engine);
                            }
                        }
                        let _ = self.classes.remove(object.client, object.handle);
                        return poll_st;
                    } else {
                        self.set_rusd_poll_pending(gpu_id);
                    }
                }
                status::OK
            }
            memory::CLASS_SUBDEVICE_MASTER => {
                self.register_window(object, 0, 0x1000, false, false, false)
            }
            channel::CLASS_GROUP => self.channel_group(object, params, scope),
            channel::CLASS_SHARE => self.context_share(object, params),
            channel::CLASS_CHANNEL
            | channel::CLASS_CHANNEL_MAXWELL
            | channel::CLASS_CHANNEL_PASCAL => self.gpfifo_channel(object, params, scope),
            channel::CLASS_COMPUTE
            | channel::CLASS_COMPUTE_MAXWELL_A
            | channel::CLASS_COMPUTE_MAXWELL_B
            | channel::CLASS_COMPUTE_PASCAL_A
            | channel::CLASS_COMPUTE_PASCAL_B
            | channel::CLASS_3D_VOLTA
            | channel::CLASS_TWOD
            | channel::CLASS_I2M
            | channel::CLASS_COPY
            | channel::CLASS_COPY_MAXWELL
            | channel::CLASS_COPY_PASCAL_A
            | channel::CLASS_COPY_PASCAL_B
            | channel::CLASS_NVDEC_GM107
            | channel::CLASS_NVENC_GM107
            | channel::CLASS_NVDEC_GP100
            | channel::CLASS_NVDEC_GP104
            | channel::CLASS_NVDEC
            | channel::CLASS_NVENC_GP100
            | channel::CLASS_NVENC_GP104
            | channel::CLASS_NVENC => self.engine_object(object, params),
            event::CLASS_OS_EVENT
            | event::CLASS_KERNEL_CALLBACK
            | event::CLASS_KERNEL_CALLBACK_EX => {
                self.event(object, object.class, scope.caller.is_kernel(), params)
            }
            // No other class has a constructor yet.
            _ => status::NOT_SUPPORTED,
        }
    }

    fn destruct(&mut self, object: &ObjectRef) {
        #[cfg(test)]
        self.classes.destroyed.push(object.handle);
        // An event's own registration, and (rmapiFreeResourcePrologue) those on a freed source.
        let mut from = 0;
        while let Some((idx, ev)) = self
            .classes
            .events
            .release(object.client, object.handle, from)
        {
            from = idx + 1;
            if ev.callback_fn != 0 {
                self.os.cancel_kernel_event(ev.gpu_id, ev.client, ev.handle);
            }
        }
        let entry_kind = self
            .classes
            .find(object.client, object.handle)
            .map(|entry| entry.kind);
        match entry_kind {
            Some(Kind::EngineObject) => {
                let classes = &mut *self.classes;
                let view = View {
                    entries: &classes.entries,
                    spaces: &classes.spaces,
                    memory: &classes.memory,
                    gpus: &*self.gpus,
                    device: None,
                };
                classes.channels.object_free(
                    &mut *self.engine,
                    &view,
                    object.client,
                    object.handle,
                );
            }
            Some(Kind::Channel) => {
                let channel = self.classes.channels.channel(object.client, object.handle);
                let channel_gpu = channel.map_or(0, |c| c.gpu);
                let os = &mut *self.os;
                self.classes
                    .memory
                    .drop_mappings(object.client, object.handle, |mapping| {
                        if mapping.userd_cookie != 0 {
                            os.unmap_pascal_userd(mapping.userd_cookie);
                        } else if mapping.video || mapping.kernel_io || mapping.bar1_cookie != 0 {
                            memory::release_video_mapping(os, channel_gpu, mapping);
                        }
                    });
                self.classes.channels.channel_free_with_memory(
                    &mut *self.engine,
                    &mut self.classes.memory,
                    self.os,
                    object.client,
                    object.handle,
                );
                self.nice.remove_channel(object.client, object.handle);
                // The freed channel can be the last hardware reference to a deferred native
                // space root.
                self.classes
                    .retry_pending_native_root_releases(&mut *self.engine);
                // The channel held a reference on the descriptor of its USERD memory: an
                // object that was freed meanwhile gives its frames back with the last
                // such channel.
                if let Some(channel) = channel {
                    if channel.userd_aperture != Aperture::Video
                        || (!channel.internal_userd && channel.userd_memory == 0)
                    {
                        channel::release_userd_orphan(
                            &self.classes.channels,
                            &mut self.classes.memory,
                            self.os,
                            self.engine,
                            &channel::RetiredUserd::of(&channel),
                        );
                    }
                }
            }
            Some(Kind::ContextShare) => self
                .classes
                .channels
                .share_free(object.client, object.handle),
            Some(Kind::ChannelGroup) => self.end_group(object),
            Some(Kind::Subdevice) => self.nice.clear_subdevice(object.client, object.handle),
            Some(Kind::SmcSession) => {
                if let Some(token) = self
                    .classes
                    .remove_cap_session(object.client, object.handle)
                {
                    if token != 0 {
                        self.os.release_cap(token);
                    }
                }
            }
            Some(Kind::P2p) => {
                if let Some(link) = self
                    .classes
                    .p2p_links
                    .iter()
                    .flatten()
                    .find(|l| l.client == object.client && l.handle == object.handle)
                    .copied()
                {
                    if link.gpu_a != link.gpu_b {
                        self.engine.p2p_mailbox_teardown(link.gpu_a, link.gpu_b);
                    }
                }
            }
            // An internal child of a channel-class constructor (no entry of its own), or a client.
            None => {
                if object.class == channel::CLASS_GROUP {
                    self.end_group(object);
                } else {
                    // The client itself, after all its objects.
                    if object.internal_class == super::server::CLIENT_CLASS_ID {
                        self.nice.remove_client(object.client);
                        // `_nv054153rm`
                        self.classes.events.purge_client(object.client);
                    }
                    self.classes.channels.internal_free_with_memory(
                        &mut *self.engine,
                        &mut self.classes.memory,
                        self.os,
                        object.client,
                        object.handle,
                    );
                }
            }
            _ => {}
        }
        // A video memory object that still holds the USERD of a live channel: the frames
        // Freeing a USERD memory object immediately returns its frames to the allocator
        // (verified against the executed original in chan-channel-free line 38818).
        let held_by_channel = if !self.classes.channels.channels.is_empty()
            && entry_kind.is_none_or(|k| k == Kind::Memory)
        {
            self.classes
                .channels
                .userd_released(object.client, object.handle)
        } else {
            false
        };
        // A channel or USERD freed above can be the last hardware reference to a deferred
        // native space root.
        self.classes
            .retry_pending_native_root_releases(&mut *self.engine);
        // Check upfront whether `object` is a `FLAG_SPARSE` virtual reservation and whether any
        // other live memory handle (e.g. from `RM_DUP_OBJECT`) still shares that reservation.
        let sparse_cleanup_target = if entry_kind.is_none_or(|k| k == Kind::Memory) {
            self.classes
                .memory
                .find(object.client, object.handle)
                .and_then(|mem| {
                    let Backing::Virtual {
                        space,
                        range: Some(ext),
                        sparse: true,
                        ..
                    } = mem.backing
                    else {
                        return None;
                    };
                    let len = ext.last.saturating_sub(ext.base).saturating_add(1);
                    if len == 0 {
                        return None;
                    }
                    let resolved_dir = self.classes.resolve_space_page_dir_checked_with_gpu(
                        object.client,
                        space,
                        object.parent,
                        object.handle,
                    );
                    let space_pdb_opt = match resolved_dir {
                        Ok(Some((_, dir))) if dir.sysmem => None,
                        Ok(Some((_, dir))) => Some(dir.address),
                        // A native `GPU_NEW` space without a recorded directory never acquired
                        // a per-space root; never substitute the shared default root (0), which
                        // would clear unrelated default-space mappings at the same VA.
                        Ok(None) => {
                            let native_new = self
                                .classes
                                .find_space_entry(object.client, space)
                                .is_some_and(|entry| {
                                    matches!(
                                        entry.space,
                                        Constructed::New(space) if space.native_default_root
                                    )
                                });
                            if native_new {
                                None
                            } else {
                                Some(0)
                            }
                        }
                        Err(_) => None,
                    };
                    let space_id = self.classes.resolve_space_id(
                        object.client,
                        space,
                        object.parent,
                        object.handle,
                    );
                    let other_ref = self.classes.has_other_sparse_virtual_ref(
                        object.client,
                        object.handle,
                        mem.gpu,
                        space,
                        space_pdb_opt.unwrap_or(0),
                        space_id,
                        ext,
                        mem.duped,
                    );
                    Some((mem.gpu, ext, len, space_pdb_opt, space_id, other_ref))
                })
        } else {
            None
        };
        let other_sparse_ref = sparse_cleanup_target.and_then(|(_, _, _, _, _, other)| other);
        // If this object is a sparse virtual DMA allocation being destroyed, retarget any existing
        // pending_cleanup records to a surviving duplicate handle (preserving sparse restoration)
        // or detach them before draining so handle recycling cannot falsely match a later
        // allocation; when this is the LAST live reference, also clear `dma_sparse` on any
        // overlapping pending_cleanup records in the same space so a deferred sibling unmap can
        // never reinstall `SPARSE_PTE` after the reservation is freed.
        if self.classes.dma_maps_pending > 0 {
            let dtotal = self.classes.dma_maps.len();
            for idx in 0..dtotal {
                let Some(mut rec) = self.classes.dma_maps[idx] else {
                    continue;
                };
                if !rec.pending_cleanup {
                    continue;
                }
                let mut changed = false;
                if rec.client == object.client && rec.dma == object.handle {
                    if let Some((surv_client, surv_handle)) = other_sparse_ref {
                        rec.client = surv_client;
                        rec.dma = surv_handle;
                        rec.dma_sparse = true;
                    } else {
                        rec.client = 0;
                        rec.dma = 0;
                        rec.dma_sparse = false;
                    }
                    changed = true;
                }
                if let Some((gpu, ext, len, Some(space_pdb), space_id, None)) =
                    sparse_cleanup_target
                {
                    let ext_end = ext.base.saturating_add(len);
                    if rec.dma_sparse
                        && rec.size != 0
                        && dma_record_matches_space(&rec, gpu, space_pdb, space_id)
                        && rec.va < ext_end
                        && rec.va.saturating_add(rec.size) > ext.base
                    {
                        rec.client = 0;
                        rec.dma = 0;
                        rec.dma_sparse = false;
                        changed = true;
                    }
                }
                if changed {
                    self.classes.dma_map_set(idx, rec);
                }
            }
            self.drain_pending_unmap_cleanups();
        }
        if object.class == rusd::CLASS && self.classes.user_shared_data_polls_live > 0 {
            if let Some((gpu_id, prev_mask)) =
                self.remove_user_shared_data_poll(object.client, object.handle)
            {
                if (prev_mask != 0 || self.has_rusd_poll_pending(gpu_id))
                    && self.engine.user_shared_data_backing(gpu_id).is_some()
                    && self
                        .gpus
                        .facts_mut(gpu_id)
                        .is_some_and(|f| f.arch()[0] >= 0x170)
                {
                    let union_mask = self.user_shared_data_poll_union(gpu_id);
                    let st = self
                        .engine
                        .request_user_shared_data_poll(gpu_id, union_mask);
                    if st == status::OK {
                        self.clear_rusd_poll_pending(gpu_id);
                    } else {
                        self.set_rusd_poll_pending(gpu_id);
                    }
                }
            }
        }
        // Tear down any RM_MAP_MEMORY_DMA mappings referencing this handle (either as the
        // virtual DMA object, ContextDma, or backing memory) before releasing the backing.
        self.unmap_dma_of_freed(object, other_sparse_ref);
        // When freeing the LAST live reference to a `FLAG_SPARSE` virtual reservation on a live
        // engine, clear any restored `SPARSE_PTE` entries back to invalid `0` and confirm
        // retirement BEFORE releasing the software VA range. Pre-reserve a `dma_maps` slot so an
        // unconfirmed unmap can record a retryable `pending_cleanup` entry; if recording still
        // fails, retain a `client: 0, handle: 0` quarantined virtual reservation keyed by
        // `(gpu, space_pdb, space_id)` so no client sharing that root can reuse the VA range.
        let mut keep_sparse_orphan: Option<(u64, u64)> = None;
        if self.engine.has_engine() {
            if let Some((gpu, ext, len, Some(space_pdb), space_id, None)) = sparse_cleanup_target {
                let _ = self.classes.dma_maps.reserve_extra(1);
                let st = self.unmap_range_for_space(gpu, space_pdb, space_id, ext.base, len, false);
                let retired =
                    st == status::OK || !self.engine.space_active(gpu, space_pdb, space_id);
                if !retired
                    && self
                        .classes
                        .record_dma_map(DmaMapRecord {
                            client: 0,
                            dma: 0,
                            memory: 0,
                            resolved_mem: 0,
                            gpu,
                            space_pdb,
                            space_id,
                            va: ext.base,
                            size: len,
                            phys_gpu: gpu,
                            phys_size: 0,
                            phys_backing: None,
                            pending_cleanup: true,
                            hw_mapped: true,
                            mem_mapper: false,
                            dma_sparse: false,
                            made: None,
                        })
                        .is_err()
                {
                    keep_sparse_orphan = Some((space_pdb, space_id));
                }
            }
        }
        if object.class == rusd::CLASS {
            self.classes
                .rusd
                .remove_object(object.client, object.handle);
        }
        self.release_freed_memory(object, held_by_channel, keep_sparse_orphan);
        if object.client == object.handle {
            self.classes
                .remove_client_with_engine(self.os, object.client, &mut *self.engine);
            self.classes
                .retry_pending_native_root_releases(&mut *self.engine);
            return;
        }
        let Some(entry) =
            self.classes
                .remove_with_engine(object.client, object.handle, &mut *self.engine)
        else {
            // GPU teardown can drop the class entry while its semaphore-surface alias remains.
            self.classes.release_semsurf_alias(
                object.client,
                object.handle,
                None,
                self.os,
                self.engine,
            );
            self.classes
                .retry_pending_native_root_releases(&mut *self.engine);
            return;
        };
        if entry.kind == Kind::SemaphoreSurface {
            self.classes
                .release_semsurf_object(&entry, entry.gpu_id, self.os, self.engine);
        }
        if entry.kind == Kind::VaSpace {
            self.classes
                .memory
                .drop_orphans(object.client, object.handle);
        }
        // subdeviceDestruct: the client's compute-mode reservation goes with any of its
        // subdevices on that GPU.
        if entry.kind == Kind::Subdevice {
            if let Some(gpu) = self.gpus.facts_mut(entry.gpu_id) {
                if gpu.props.compute_reservation == object.client {
                    gpu.props.compute_reservation = 0;
                }
                // subdeviceDestruct: reclaim any resource locks (`0x20808163`) held by this
                // subdevice so crashed/killed encoders cannot permanently leak NVENC slots.
                for kind in 0..entry.resource_locks.len() {
                    gpu.props.resource_locks[kind] =
                        gpu.props.resource_locks[kind].saturating_sub(entry.resource_locks[kind]);
                }
                // subdeviceDestruct: its watchdog requests are released.
                let mut requests = entry.watchdog;
                kernel_rc::change_state(
                    &mut gpu.props.watchdog,
                    &mut requests,
                    kernel_rc::OP_CLIENT_DESTRUCTION,
                );
            }
        }
    }

    fn client_control(&mut self, client: u32, cmd: u32, params: &mut [u8]) -> NvStatus {
        match cmd {
            memory::CMD_ADDR_SPACE_TYPE => self.address_space_type(client, params),
            0x275 => self.gpu_uuid_from_gpu_id(params),
            crate::rmapi::client::CMD_NVD_GET_TIMESTAMP => {
                crate::rmapi::client::nvd_timestamp(params, |clock| self.engine.cpu_clock(clock))
            }
            _ => status::NOT_SUPPORTED,
        }
    }

    fn may_have_dependants(&self, object: &ObjectRef) -> bool {
        if matches!(
            object.class,
            vaspace::CLASS_VASPACE
                | channel::CLASS_PHYSICAL_CHANNEL
                | channel::CLASS_GROUP_CONTEXT
                | channel::CLASS_SHARE
        ) {
            return true;
        }
        let client = object.client;
        let handle = object.handle;
        // A context DMA depends on the memory it names (`ctxdmaConstruct`: `refAddDependant`):
        // the very memory object it was bound to (`ctxdma_memory_id`), so a context DMA naming
        // another one, or a later object reusing the handle, forms no edge.
        let memory_id = if handle != 0 {
            memory_id32(self.classes.memory.object_id(client, handle))
        } else {
            0
        };
        if memory_id != 0
            && self.classes.ctxdmas_live != 0
            && self.classes.entries().any(|entry| {
                entry.kind == Kind::ContextDma
                    && entry.client == client
                    && entry.instance == handle
                    && entry.ctxdma_memory_id == memory_id
            })
        {
            return true;
        }
        if !self.classes.channels.channels.is_empty()
            && self.classes.channels.channels.iter().flatten().any(|ch| {
                ch.client == client
                    && (ch.share == handle || ch.notifier.is_some_and(|n| n.memory == handle))
            })
        {
            return true;
        }
        self.classes.p2p_live > 0
            && self
                .classes
                .p2p
                .iter()
                .flatten()
                .any(|entry| entry.client == client && entry.state.depends_on(handle))
    }

    fn depends_on(&self, candidate: &ObjectRef, object: &ObjectRef) -> bool {
        let client = object.client;
        if candidate.client != client || candidate.handle == object.handle {
            return false;
        }
        // A reservation, context share, or channel group in an address space depends on it.
        if object.class == vaspace::CLASS_VASPACE {
            if self.classes.memory.find(client, candidate.handle).is_some_and(
                |m| matches!(m.backing, Backing::Virtual { space, .. } if space == object.handle),
            ) {
                return true;
            }
            if self
                .classes
                .channels
                .share(client, candidate.handle)
                .is_some_and(|share| share.space == object.handle)
            {
                return true;
            }
            if self
                .classes
                .channels
                .group(client, candidate.handle)
                .is_some_and(|group| group.space == Some(object.handle))
            {
                return true;
            }
        }
        // A context DMA depends on its memory (context_dma.c `ctxdmaConstruct`), so freeing the
        // memory frees the context DMA and, through it, a channel naming it as notifier. Only the
        // memory object it was bound to at construction (`ctxdma_memory_id`): a context DMA naming
        // another context DMA forms no dependency chain (so the walk stays bounded), and a later
        // object that reuses the handle isn't its memory.
        if self
            .classes
            .find(client, candidate.handle)
            .is_some_and(|entry| {
                entry.kind == Kind::ContextDma
                    && entry.instance == object.handle
                    && entry.ctxdma_memory_id != 0
                    && memory_id32(self.classes.memory.object_id(client, object.handle))
                        == entry.ctxdma_memory_id
            })
        {
            return true;
        }
        let channels = &self.classes.channels;
        // Channel depends on its error notifier and on its context share.
        if let Some(ch) = channels.channel(client, candidate.handle) {
            if ch.notifier.is_some_and(|n| n.memory == object.handle) || ch.share == object.handle {
                return true;
            }
        }
        // Engine objects (0xc3b5, etc.) on a channel depend on its physical channel (0xc572), which
        // is a child of the channel like them.
        if object.class == channel::CLASS_PHYSICAL_CHANNEL
            && channels
                .channel(client, candidate.parent)
                .is_some_and(|ch| ch.physical == object.handle)
        {
            return true;
        }
        // Context shares (0x9067) and channels (0xc36f) of a group depend on the group's
        // class 0x93 object (kernel_ctxshare.c:168, kernel_channel.c:1054).
        if object.class == channel::CLASS_GROUP_CONTEXT {
            if candidate.class == channel::CLASS_SHARE
                && channels
                    .share(client, candidate.handle)
                    .is_some_and(|share| {
                        channels
                            .group(client, share.group)
                            .is_some_and(|group| group.context == object.handle)
                    })
            {
                return true;
            }
            if let Some(ch) = channels.channel(client, candidate.handle) {
                // The handle it was made under, which can be a copy of the group.
                let parent = match ch.rm_group {
                    0 => candidate.parent,
                    rm_group => rm_group,
                };
                if channels
                    .group(client, parent)
                    .is_some_and(|group| group.context == object.handle)
                {
                    return true;
                }
            }
        }
        // P2P depends on its registered memory objects.
        self.classes.p2p_live > 0
            && self.classes.p2p.iter().flatten().any(|entry| {
                entry.client == client
                    && entry.handle == candidate.handle
                    && entry.state.depends_on(object.handle)
            })
    }

    fn caller_euid(&self) -> u32 {
        self.os.current_euid()
    }
    fn keeps_internal_child(&self, child: &ObjectRef) -> bool {
        // `kchangrpapiSetLegacyMode`'s shares: the group keeps them when the channel that made it legacy fails later
        child.class == channel::CLASS_SHARE
            && self
                .classes
                .channels
                .share(child.client, child.handle)
                .is_some()
    }

    fn nested_free(&self, object: &ObjectRef) -> Option<u32> {
        let channels = &self.classes.channels;
        if object.class == channel::CLASS_GROUP_CONTEXT {
            if channels.groups.is_empty() {
                return None;
            }
            return channels
                .groups
                .iter()
                .flatten()
                .find(|g| g.client == object.client && g.context == object.handle)
                .map(|g| g.graphics_context)
                .filter(|h| *h != 0);
        }
        if channels.channels.is_empty()
            || !matches!(
                object.class,
                channel::CLASS_CHANNEL
                    | channel::CLASS_CHANNEL_MAXWELL
                    | channel::CLASS_CHANNEL_PASCAL
            )
        {
            return None;
        }
        channels
            .channel(object.client, object.handle)
            .map(|ch| ch.rm_group)
            .filter(|h| *h != 0)
    }

    fn control(
        &mut self,
        caller: &Caller,
        object: &ObjectRef,
        method: &ControlMethod,
        params: &mut [u8],
    ) -> NvStatus {
        let Some(entry) = self.classes.find(object.client, object.handle) else {
            return status::NOT_SUPPORTED;
        };
        let system = self.gpus.props;
        if entry.kind == Kind::Subdevice
            && method.id == CMD_GR_SET_CTXSW_PREEMPTION_MODE
            && system.v100_cilp
            && self
                .gpus
                .facts(entry.gpu_id)
                .is_some_and(GpuFacts::is_gv100)
        {
            return self.channel_control(object, &entry, method.id, params);
        }
        if method.id == CMD_CC_CAPABILITIES {
            return cc_capabilities(&system, params);
        }
        if let Some(st) = cc_system_query(method.id, params) {
            return st;
        }
        if matches!(
            entry.kind,
            Kind::ChannelGroup | Kind::ContextShare | Kind::Channel | Kind::EngineObject
        ) || matches!(
            method.id,
            channel::CMD_CHANNEL_LIST
                | channel::CMD_SET_CHANNEL_PROPERTIES
                | channel::CMD_CTX_BUFFER_SIZE
                | channel::CMD_PROMOTE_CTX
                | channel::CMD_EVICT_CTX
        ) {
            return self.channel_control(object, &entry, method.id, params);
        }
        if matches!(
            method.id,
            memory::CMD_P2P_REGISTER_VIDMEM | memory::CMD_P2P_UNREGISTER_VIDMEM
        ) {
            return self.p2p_video_memory(
                object,
                method.id == memory::CMD_P2P_REGISTER_VIDMEM,
                params,
            );
        }
        if method.id == memory::CMD_MEM_SURFACE_INFO {
            // `NV0041_CTRL_CMD_GET_SURFACE_INFO` (`_nv043653rm`): fills `(index, data)`
            // pairs in the nested `surfaceInfoList` buffer.
            if entry.kind != Kind::Memory || params.len() != 16 {
                return status::INVALID_ARGUMENT;
            }
            let count = get(params, 0) as usize;
            let list_ptr = u64::from_le_bytes(params[8..16].try_into().unwrap());
            if count == 0 || list_ptr == 0 {
                return status::OK;
            }
            if self.nested.len() < count * 8 {
                return status::INVALID_ARGUMENT;
            }
            let Some(mem) = self.classes.memory.find(object.client, object.handle) else {
                return status::OBJECT_NOT_FOUND;
            };
            let mut i = 0;
            while i < count {
                let idx = get(self.nested, i * 8);
                let val = match idx {
                    1 => 0, // ATTRS (uncompressed, non-tiled)
                    2 => mem.size as u32,
                    3 => (mem.size >> 32) as u32,
                    5 => 0, // COMPR_COVERAGE
                    7 => {
                        let pages = mem.size >> 12;
                        if pages > u32::MAX as u64 {
                            return status::OUT_OF_RANGE;
                        }
                        pages as u32
                    }
                    8 => 0, // ATTRS2
                    9 => match mem.backing {
                        Backing::Video { .. } => 2, // ADDR_SPACE_FBMEM
                        Backing::System { .. } | Backing::UserPages { .. } => 1, // ADDR_SPACE_SYSMEM
                        _ => 0,
                    },
                    _ => return status::INVALID_ARGUMENT,
                };
                put(self.nested, i * 8 + 4, val);
                i += 1;
            }
            return status::OK;
        }
        if method.id == memory::CMD_MEM_PAGE_SIZE {
            // `_nv043651rm`: returns the memory descriptor's page size (u64).
            if entry.kind != Kind::Memory || params.len() != 8 {
                return status::INVALID_ARGUMENT;
            }
            let page = self
                .classes
                .memory
                .find(object.client, object.handle)
                .map_or(0x1000, |m| match m.backing {
                    Backing::Video { page, .. } => page,
                    _ => 0x1000,
                });
            crate::le::idx::put_u64(params, 0, page);
            return status::OK;
        }
        if matches!(
            method.id,
            ctrl_ext10::CMD_CLS_003E_0102 | ctrl_ext10::CMD_CLS_003E_0103
        ) {
            return self.surface_phys_pages(object, method.id, params);
        }
        if method.id == memory::CMD_MEM_SURFACE_PHYS_ATTR {
            return self.surface_phys_attr(object, params);
        }
        if method.id == ctrl_ext6::CMD_NVLINK_3088 {
            return self.nvlink_local_device_info(entry.gpu_id, params);
        }
        let gsp_short_name = self.gpus.gpu_short_name(entry.gpu_id);
        let Some(gpu) = self.gpus.facts_mut(entry.gpu_id) else {
            // The GPU left the driver while the object was alive.
            return status::INVALID_STATE;
        };
        if gpu.boot0 == 0 {
            return status::NOT_SUPPORTED;
        }
        if method.id == ctrl_ext10::CMD_CLS_00DE_0001 {
            if object.class != memory::CLASS_USER_SHARED_DATA {
                return status::INVALID_OBJECT;
            }
            if params.len() < 8 {
                return status::INVALID_PARAM_STRUCT;
            }
            let gpu_id = entry.gpu_id;
            if gpu.arch()[0] >= 0x170 && self.engine.user_shared_data_backing(gpu_id).is_some() {
                let requested_mask = u64::from_le_bytes([
                    params[0], params[1], params[2], params[3], params[4], params[5], params[6],
                    params[7],
                ]);
                return self.handle_user_shared_data_poll(
                    object.client,
                    object.handle,
                    gpu_id,
                    requested_mask,
                );
            }
            return status::OK;
        }
        match method.id {
            // One GPU per device: this driver builds no multi-GPU devices.
            CMD_NUM_SUBDEVICES => {
                put(params, 0, 1);
                status::OK
            }
            // 0x800281 `_nv022212rm` [A]: single-GPU subdevice mask (1) and per-index bit (1, 0..).
            CMD_GPU_GET_SUBDEVICE_MASKS => {
                clear(params);
                put(params, 0, 1);
                put(params, 4, 1);
                status::OK
            }
            // 0x800282 `_nv022216rm` [A]: validates subdevice <= 1, then headless GV100 has no OBJDISP -> INVALID_STATE (0x40).
            CMD_GPU_SET_DISPLAY_OWNER => {
                if get(params, 0) > 1 {
                    status::INVALID_ARGUMENT
                } else {
                    status::INVALID_STATE
                }
            }
            // 0x800283 `_nv022204rm` [A]: single-GPU display owner is subdevice 0.
            CMD_GPU_GET_DISPLAY_OWNER => {
                put(params, 0, 0);
                status::OK
            }
            // 0x800285 `_nv022220rm` [A]: headless GV100 has no OBJDISP -> INVALID_STATE (0x40).
            CMD_GPU_SET_VIDLINK => status::INVALID_STATE,
            // 0x90e60101 `_nv029304rm`: Intr+0x358 (`_nv037558rm`: FB 0x2000 | LTC 0x0200_0000
            // | GR0 0x1000) and Intr+0x360 (`_nv037615rm`: NVLINK 0x0040_0000) at NV_PMC_INTR_0.
            memory::CMD_MASTER_ERROR_INTR => {
                if object.class != memory::CLASS_SUBDEVICE_MASTER {
                    return status::INVALID_OBJECT;
                }
                const ECC_MASK: u32 = 0x0200_3000;
                const NVLINK_MASK: u32 = 0x0040_0000;
                put(params, 0, 0x100);
                put(params, 4, ECC_MASK);
                put(params, 8, ECC_MASK);
                put(params, 12, NVLINK_MASK);
                status::OK
            }
            CMD_VIRTUALIZATION_MODE => virtualization_mode(&system, &gpu.props, params),
            CMD_SIMULATION_INFO => simulation_info(&gpu.props, params),
            CMD_QUERY_COMPUTE_MODE_RULES => {
                put(params, 0, gpu.props.compute_mode_rules);
                status::OK
            }
            CMD_ACQUIRE_COMPUTE_MODE_RESERVATION => {
                acquire_reservation(&mut gpu.props, object.client)
            }
            CMD_RELEASE_COMPUTE_MODE_RESERVATION => {
                release_reservation(&mut gpu.props, object.client)
            }
            CMD_ARCH_INFO => arch_info(gpu, params),
            // 0x20801702 `_nv058224rm` [D]: NV2080_CTRL_CMD_MC_SERVICE_INTERRUPTS (4 bytes).
            CMD_MC_SERVICE_INTERRUPTS => status::OK,
            // 0x20801703 `_nv058221rm` [D]: NV2080_CTRL_CMD_MC_GET_MANUFACTURER (4 bytes, GPU+0xcf0).
            CMD_MC_GET_MANUFACTURER => {
                put(params, 0, 0x10de);
                status::OK
            }
            CMD_PCI_INFO => pci_info(gpu, params),
            CMD_PCI_INFO_V2 => pci_info_v2(gpu, params),
            CMD_PCI_BAR_INFO => match &gpu.bars {
                Some(bars) => pci_bar_info(bars, params),
                None => status::NOT_SUPPORTED,
            },
            // Pascal (GP100..GP108) and Volta (GV100): the fuse PDI stock prints, when the words were read.
            CMD_GPU_INFO_V2 if pdi_fuse_offsets(gpu).is_some() && gpu.gp100_pdi.is_some() => {
                gpu_info_v2_for_gpu(
                    gpu.gp100_pdi,
                    is_multi_gpu_board(gpu.pci_device_id, gpu.pci_subsystem_id),
                    Some(&gpu.props),
                    gpu.is_tesla_brand(),
                    params,
                )
            }
            CMD_GPU_INFO_V2 => {
                let pdi = if gpu.uuid.iter().any(|&b| b != 0) {
                    u64::from_le_bytes([
                        gpu.uuid[0],
                        gpu.uuid[1],
                        gpu.uuid[2],
                        gpu.uuid[3],
                        gpu.uuid[4],
                        gpu.uuid[5],
                        0,
                        0,
                    ])
                } else {
                    0x0000_d2c3_d23f_25ce
                };
                // Without fuse words there is no PDI (stock divergence SD-138). Not compared with
                // stock: GSP-RM and virtual GPUs keep the bytes of the UUID.
                let pdi = (gpu.uses_gsp_rm() || gpu.props.is_virtual).then_some(pdi);
                gpu_info_v2_for_gpu(
                    pdi,
                    is_multi_gpu_board(gpu.pci_device_id, gpu.pci_subsystem_id),
                    Some(&gpu.props),
                    gpu.is_tesla_brand(),
                    params,
                )
            }
            // `_nv057450rm` (`0x20801816`, 18 B, subdevice): the PEX lane error status and
            // the four lane error counters. The register reader is established for the
            // GM107..GV100 bindings only, so Kepler and unknown chips keep NOT_SUPPORTED.
            // With a GSP session, `gsp_route` sends the control to GSP-RM before it gets
            // here; a GSP GPU that does get here, and a GPU without a live engine (no BAR0
            // to read), keep NOT_SUPPORTED too.
            ctrl_ext6::CMD_BUS_1816 if pex_counter_reader_established(entry.kind, gpu) => {
                self.engine.pex_lane_counters(entry.gpu_id, params)
            }
            // The caller goes on as if its flush was done, so a failed one is an error. GPUs with GSP-RM and
            // Kepler keep the reply that does nothing.
            ctrl_ext7::CMD_SUBDEV_130E if gpu.is_pre_gsp() && gpu.arch()[0] != 0x0e0 => {
                match ctrl_ext7::flush_gpu_cache_evicts_sysmem(params) {
                    Ok(true) => match self.engine.evict_sysmem_from_l2(entry.gpu_id) {
                        Ok(()) => status::OK,
                        Err(st) => st,
                    },
                    Ok(false) => status::OK,
                    Err(st) => st,
                }
            }
            CMD_BUS_INFO | CMD_BUS_INFO_V2 => {
                let family = ArchFamily::from_boot42_arch(gpu.arch()[0] >> 4);
                // The cached IRQ can outlive the MSI vector after PCI error recovery.
                let irq = self.engine.irq_line(entry.gpu_id);
                if method.id == CMD_BUS_INFO_V2 {
                    bus_info_v2_for_family(entry.gpu_id, family, gpu.pcie_link_caps, irq, params)
                } else {
                    bus_info_v1_for_family(
                        entry.gpu_id,
                        family,
                        gpu.pcie_link_caps,
                        irq,
                        params,
                        self.nested,
                    )
                }
            }
            CMD_BIOS_INFO => crate::rmapi::nvml_ctrl::bios_info_v1_with_version(
                gpu.bios_version,
                gpu.bios_oem_version,
                params,
                self.nested,
            ),
            // Before the batch-5 entry, which keeps the GV100 mock's reply for the
            // multi-state oracle (`ctrl_ext5::mc_0810`).
            ctrl_ext5::CMD_MC_0810 => crate::rmapi::nvml_ctrl::bios_info_v2_with_version(
                gpu.bios_version_read
                    .then_some((gpu.bios_version, gpu.bios_oem_version)),
                params,
            ),
            // Stock answers from the InfoROM and a VBIOS bit (stock divergence SD-113).
            CMD_GPU_QUERY_ECC_CONFIGURATION => {
                let modes = (gpu.ecc_modes).unwrap_or(Ok((gpu.ecc_enabled, Some(gpu.ecc_enabled))));
                crate::rmapi::nvml_ctrl::gpu_query_ecc_configuration(modes, params)
            }
            // GM107, Pascal and GV100: board info, InfoROM image and object versions from the InfoROM
            // flash file system [O], which the flat-object scan below does not read. Other chips,
            // and a board whose file system was not found, keep the answers below; an object version
            // has no other source, so that query is refused there.
            CMD_GPU_GET_OEM_BOARD_INFO if gpu.flash_inforom().is_some() => {
                crate::rmapi::nvml_ctrl::gp100_oem_board_info(gpu.flash_inforom(), params)
            }
            CMD_GPU_GET_INFOROM_OBJECT_VERSION if !gpu.uses_gsp_rm() => {
                crate::rmapi::nvml_ctrl::gp100_inforom_object_version(gpu.flash_inforom(), params)
            }
            CMD_GPU_GET_INFOROM_IMAGE_VERSION if gpu.flash_inforom().is_some() => {
                crate::rmapi::nvml_ctrl::gp100_inforom_image_version(gpu.flash_inforom(), params)
            }
            CMD_GPU_GET_OEM_BOARD_INFO => {
                if params.len() < 136 {
                    return status::INVALID_PARAM_STRUCT;
                }
                clear(params);
                if gpu.props.inforom_valid
                    && (gpu.props.inforom_obd_valid
                        || gpu.props.inforom_build_date != 0
                        || gpu.props.inforom_marketing[0] != 0
                        || gpu.props.inforom_serial[0] != 0
                        || gpu.props.inforom_part[0] != 0)
                {
                    put(params, 0x00, gpu.props.inforom_build_date);
                    if gpu.props.inforom_marketing[0] != 0 {
                        let mut i = 0usize;
                        while i < 24 {
                            params[0x04 + i] =
                                core::hint::black_box(gpu.props.inforom_marketing[i]);
                            i += 1;
                        }
                    }
                    if gpu.props.inforom_serial[0] != 0 {
                        let mut i = 0usize;
                        while i < 16 {
                            params[0x1c + i] = core::hint::black_box(gpu.props.inforom_serial[i]);
                            i += 1;
                        }
                    }
                    if gpu.props.inforom_part[0] != 0 {
                        let mut i = 0usize;
                        while i < 20 {
                            params[0x44 + i] = core::hint::black_box(gpu.props.inforom_part[i]);
                            i += 1;
                        }
                    }
                    status::OK
                } else {
                    status::NOT_SUPPORTED
                }
            }
            CMD_GPU_GET_INFOROM_OBJECT_VERSION => {
                crate::rmapi::nvml_ctrl::gpu_inforom_object_version(params, gpu.pci_device_id)
            }
            // 0x2080_1357 `_nv058241rm` (4 B): stock 595.104.02 on GA104 (10de:2484)
            // and TU104GL (10de:1eb1) answers OK with four zero bytes (captured
            // 2026-12-11, tools/ioctl_capture, both dies). The extended batch answers
            // NOT_SUPPORTED everywhere from the GV100 REA, and stock-580 recorded 0x56
            // for this control on GP102 (#371) — the answer is board-dependent. Only
            // the captured boards diverge, so they are intercepted here; every other
            // device keeps falling through to the extended batch.
            ctrl_ext3::CMD_FB_1357 if matches!(gpu.pci_device_id >> 16, 0x2484 | 0x1eb1) => {
                clear(params);
                status::OK
            }
            CMD_GPU_GET_INFOROM_IMAGE_VERSION => {
                if gpu.props.inforom_valid
                    && gpu.props.inforom_img_version[0] != 0
                    && params.len() >= 16
                {
                    let mut i = 0usize;
                    while i < 16 {
                        params[i] = gpu.props.inforom_img_version[i];
                        i += 1;
                    }
                    status::OK
                } else {
                    crate::rmapi::nvml_ctrl::gpu_inforom_image_version(params)
                }
            }
            // Stock `_nv057879rm`: NOT_SUPPORTED with a closed VBIOS gate or without a valid `EEN`, as in
            // `0x20800133`, which also needs the default mode. Without a stored InfoROM answer only the gate
            // decides (stock divergence SD-113).
            CMD_GPU_QUERY_INFOROM_ECC_SUPPORT => match gpu.ecc_modes {
                Some(Err(refused)) => refused,
                None if gpu.vbios_ecc_capable == Some(false) => status::NOT_SUPPORTED,
                _ => status::OK,
            },
            CMD_GPU_GET_FABRIC_PROBE_STATE => fabric_probe_info(params),
            // The chip SKU comes from the board's VBIOS BIT `'i'` data (`chip_sku_from_bit_i`):
            // P100 PCIe 16 GB reports "15F8-892-A1", P106-090 "1C09-090-A1"; when no SKU
            // was read the legacy "896" fallback below is kept.
            CMD_GPU_GET_PART_NUMBER if gpu.vbios_chip_sku[0] != 0 => {
                let dev_id = (gpu.pci_device_id >> 16) as u16;
                let dev_id = if dev_id != 0 { dev_id } else { 0x1db5 };
                crate::rmapi::nvml_ctrl::gpu_part_number_with_sku(
                    dev_id,
                    gpu.vbios_chip_sku,
                    gpu.part_revision(),
                    params,
                )
            }
            CMD_GPU_GET_PART_NUMBER => {
                let dev_id = (gpu.pci_device_id >> 16) as u16;
                let dev_id = if dev_id != 0 { dev_id } else { 0x1db5 };
                crate::rmapi::nvml_ctrl::gpu_part_number(dev_id, gpu.part_revision(), params)
            }
            CMD_FB_GET_OFFLINED_PAGES => {
                // Stock answers this from the GPU's PBL list (`_nv057676rm`, reached through
                // the method table); GSP-RM GPUs keep their GSP route.
                let gsp = gpu.uses_gsp_rm();
                let is_virtual = gpu.props.is_virtual;
                if !gsp {
                    if let Some(entries) = self.gpus.pbl_entries(entry.gpu_id) {
                        return fb_get_offlined_pages(entries, params);
                    }
                }
                clear(params);
                // Stock returns why there is no list, on every chip. Before the first activation, and
                // on a board whose list nvdriver does not read, the status is `PblEntries::NOT_READ`
                // (stock divergence SD-104).
                if gsp || is_virtual {
                    return status::OK;
                }
                self.gpus.pbl_status(entry.gpu_id)
            }
            ctrl_ext7::CMD_SUBDEV_9040 | ctrl_ext6::CMD_PERF20_2096
                if gpu.maxwell_pascal_chip().is_some() || (gpu.is_gv100() && gpu.is_physical()) =>
            {
                if method.id == ctrl_ext6::CMD_PERF20_2096 {
                    match self.gpus.util_log(entry.gpu_id) {
                        Some(log) => log.reply(params),
                        None => status::INVALID_STATE,
                    }
                } else {
                    // The domain and rate of 0x20809064.
                    let (domain, scale) = if names_2x_clock_domains(gpu) {
                        (GP100_GPC2CLK, 2)
                    } else {
                        (1, 1)
                    };
                    match self.gpus.clock_log(entry.gpu_id) {
                        Some(log) => log.reply(domain, scale, params),
                        None => status::INVALID_STATE,
                    }
                }
            }
            ctrl_ext4::CMD_PMGR_A60B if gpu.is_physical() => {
                // stock divergence SD-282: legacy non-GV100 physical boards return NOT_SUPPORTED
                // until the runtime tick records a valid board-power sample (stock returns an
                // empty OK reply on boards whose PMGR power policy is initialized).
                let is_gv100 = gpu.is_gv100();
                match self.gpus.power_log(entry.gpu_id) {
                    Some(log) if is_gv100 || !log.is_empty() => log.reply(params),
                    Some(_) => status::NOT_SUPPORTED,
                    None => status::INVALID_STATE,
                }
            }
            CMD_NVLINK_GET_PLATFORM_INFO => {
                clear(params);
                status::OK
            }
            CMD_ECC_GET_AGGREGATE_ERROR_COUNTS => {
                let st = crate::rmapi::nvml_ctrl::ecc_aggregate_error_counts_with_dram(
                    gpu.ecc_enabled,
                    gpu.live_ecc.valid,
                    gpu.live_ecc.dram_sbe,
                    gpu.live_ecc.dram_dbe,
                    params,
                );
                if st == status::OK && gpu.counts_dram_ecc_only() {
                    crate::rmapi::nvml_ctrl::ecc_aggregate_keep_dram_only(params);
                }
                st
            }
            CMD_ECC_GET_DETAILED_ERROR_COUNTS
                if gpu.counts_dram_ecc_only()
                    && get(params, 0) != crate::rmapi::nvml_ctrl::ECC_UNIT_DRAM =>
            {
                status::NOT_SUPPORTED
            }
            CMD_ECC_GET_DETAILED_ERROR_COUNTS => {
                // On a physical GV100 the places are stock's (`gv100_ecc_place`), and L2 and DRAM follow units 1 and 0 of
                // `0x2080012f`. Other chips keep the stored bit (stock divergence SD-113).
                let gv100 = gpu.gv100_fb_ecc_on();
                let place = gv100.map_or(status::OK, |fb_on| {
                    gpu.gv100_ecc_place(fb_on, get(params, 0), get(params, 4), get(params, 8))
                });
                let partitions = match gv100.and(fb_topology_for_gpu(gpu, gpu.fb_geo)) {
                    Some(fb) => fb.partition_mask,
                    None => gpu.fb_geo.map_or_else(
                        || {
                            gpu.ecc_active_subp_mask
                                .filter(|&m| m != 0)
                                .map_or(0xffff, |m| u32::from(GpuFacts::subp_mask_to_fbpa_mask(m)))
                        },
                        |geo| geo.partition_mask,
                    ),
                };
                let st = crate::rmapi::nvml_ctrl::ecc_detailed_error_counts_with_dram(
                    place == status::OK && (gpu.ecc_enabled || gv100.is_some()),
                    gpu.live_ecc.valid,
                    partitions,
                    &gpu.live_ecc.per_fbpa_sbe,
                    &gpu.live_ecc.per_fbpa_dbe,
                    params,
                );
                if place == status::OK {
                    st
                } else {
                    place
                }
            }
            // GP100: no thermal policy (the GV100 table gives "GPU/Memory Max Operating Temp"
            // 83/85 C; stock 580.178.04 shows N/A for both on a Tesla P100 [O]) and only the two
            // GPU thermal channels, no memory channel.
            CMD_THERMAL_POLICY_GET_INFO | CMD_THERMAL_POLICY_GET_CONTROL if gpu.is_gp100() => {
                status::NOT_SUPPORTED
            }
            CMD_THERMAL_CHANNEL_GET_INFO if gpu.is_gp100() => {
                let regs = gpu.thermal_event_regs.as_ref();
                crate::rmapi::nvml_ctrl::thermal_channel_info_gp100(regs, params)
            }
            CMD_THERMAL_POLICY_GET_INFO => {
                crate::rmapi::nvml_ctrl::thermal_policy_info_for_gpu(gpu, params)
            }
            CMD_THERMAL_POLICY_GET_STATUS => {
                crate::rmapi::nvml_ctrl::thermal_policy_status_for_gpu(gpu, params)
            }
            CMD_THERMAL_POLICY_GET_CONTROL => {
                crate::rmapi::nvml_ctrl::thermal_policy_control_for_gpu(gpu, params)
            }
            CMD_THERMAL_DEVICE_GET_INFO if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::thermal_device_info_gp100(params)
            }
            CMD_THERMAL_DEVICE_GET_INFO if gpu.is_gv100() => {
                crate::rmapi::nvml_ctrl::thermal_device_info(params)
            }
            CMD_THERMAL_DEVICE_GET_INFO => crate::rmapi::nvml_ctrl::thermal_device_info_with_vbios(
                gpu.vbios_thermal_device,
                params,
            ),
            CMD_THERMAL_CHANNEL_GET_INFO => {
                crate::rmapi::nvml_ctrl::thermal_channel_info_for_gpu(gpu, params)
            }
            CMD_THERMAL_CHANNEL_GET_STATUS if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::thermal_channel_status_gp100_opt(
                    gpu.known_temp_celsius(),
                    params,
                )
            }
            CMD_THERMAL_CHANNEL_GET_STATUS if gpu.is_gv100() => {
                crate::rmapi::nvml_ctrl::thermal_channel_status_gv100(gpu, params)
            }
            CMD_THERMAL_CHANNEL_GET_STATUS => {
                crate::rmapi::nvml_ctrl::thermal_channel_status_for_gpu(gpu, params)
            }
            // `_nv058637rm` (`0x2080853c`, 424 B): NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_CONTROL.
            ctrl_ext2::CMD_THERM_853C
                if !gpu.is_gp100()
                    && !gpu.is_gv100()
                    && gpu.vbios_thermal_channel.is_some_and(|h| h.is_available()) =>
            {
                crate::rmapi::nvml_ctrl::thermal_channel_control_for_gpu(gpu, params)
            }
            CMD_THERMAL_EVENT_STATS => {
                let pascal = crate::rmapi::nvml_ctrl::PASCAL_THERMAL_EVENTS;
                let events = gpu
                    .thermal_events
                    .or_else(|| gpu.is_pascal().then_some(pascal));
                crate::rmapi::nvml_ctrl::thermal_event_stats(events, params)
            }
            // GP100's fallback thresholds are the Tesla P100's (slowdown 82 C, shutdown 85 C),
            // not the GV100 fallback values; captured NV_THERM registers and the SW offset
            // still drive the reply when present.
            CMD_THERMAL_EVENT_TEMP if gpu.is_gp100() => {
                let regs = gpu.thermal_event_regs.as_ref();
                crate::rmapi::nvml_ctrl::thermal_event_temp_gp100(regs, params)
            }
            CMD_THERMAL_EVENT_TEMP => {
                crate::rmapi::nvml_ctrl::thermal_event_temp_for_gpu(gpu, params)
            }
            // 0x20808545 `_nv058651rm` -> `_nv059066rm`: thermal clock slowdown factor (12 B).
            ctrl_ext4::CMD_THERM_8545
                if crate::rmapi::nvml_ctrl::therm_slowdown_factor_supported_arch(gpu.arch()[0]) =>
            {
                crate::rmapi::nvml_ctrl::therm_slowdown_factor_for_gpu(
                    gpu,
                    |reg| self.engine.read_bar0(entry.gpu_id, reg),
                    params,
                )
            }
            // `_nv058648rm` (`0x20808540`, 24 B): direct `_nv016237rm` without `_nv058647rm`'s
            // GV100 hotspot/average (`OBJTHERM+0x7320`) conversion.
            ctrl_ext2::CMD_THERM_8540 => {
                crate::rmapi::nvml_ctrl::thermal_event_settings_for_gpu(gpu, params)
            }
            // Tesla P40 and P4: the same set from the board's VBIOS.
            CMD_CLK_DOMAINS_GET_INFO
            | CMD_PERF_VPSTATES_GET_INFO
            | CMD_PERF_VPSTATES_GET_CONTROL
            | CMD_PERF_PSTATES_GET_INFO
            | CMD_PERF_PSTATES_GET_STATUS
            | ctrl_ext4::CMD_PERF_A0A9
            | CMD_PERF_GET_PSTATES20_BOOST
                if gpu.tesla_clocks().is_some() =>
            {
                tesla_clock_table(gpu, method.id, params).unwrap_or(status::NOT_SUPPORTED)
            }
            CMD_PERF_GET_PSTATES20_BOOST
            | CMD_PERF_PSTATES_GET_INFO
            | CMD_PERF_GET_VIRTUAL_PSTATE_INFO
            | CMD_PERF_GET_WORDS_1B98
            | ctrl_ext4::CMD_CLK_9029
            | ctrl_ext4::CMD_PERF_A06B
            | ctrl_ext4::CMD_PERF_A0BE
                if let Some(tables) = &gpu.vbios_gm107_clocks =>
            {
                tables.with_table(|clocks| gm107_clock_table(clocks, method.id, params))
            }
            // `_nv057529rm` (`0x2080901b`, 1980 B): Pascal Boost 3.0 clock-domain group control.
            // Keep R620 2,108 B (`0x40`-stride) and virtual/non-Tesla GPUs on `ctrl_ext2` fallback.
            ctrl_ext2::CMD_CLK_901B
                if gpu.is_physical() && gpu.tesla_clocks().is_some() && params.len() == 1980 =>
            {
                crate::rmapi::nvml_ctrl::clk_domains_control_tesla(params)
            }
            // GP100: stock's clock domain list and the tables NVML reads by its order (the
            // doubled domains of `0x20809064`), `nvml_ctrl::clk_domains_info_gp100` [O].
            CMD_CLK_DOMAINS_GET_INFO if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::clk_domains_info_gp100(params)
            }
            CMD_CLK_DOMAINS_GET_INFO => crate::rmapi::nvml_ctrl::clk_domains_info(params),
            CMD_PERF_GET_PERF_DECREASE_INFO_A014 => {
                crate::rmapi::nvml_ctrl::perf_get_perf_decrease_info_a014(params)
            }
            // GM107: without these two NVML prints no "Clocks Event Reasons" (`maxwell_limits`).
            ctrl_ext4::CMD_CLK_9014 if matches!(gpu.arch(), [0x110, 7, _]) => {
                crate::rmapi::maxwell_limits::clock_of_domain(params)
            }
            ctrl_ext4::CMD_PERF_A079
                if let Some(rated) = crate::rmapi::maxwell_limits::rated_clock(gpu) =>
            {
                crate::rmapi::maxwell_limits::limits_status(rated, params)
            }
            // GP100 (recorded board): NVIDIA's answer (`gp100_clock_domains::PSTATES_A060_WORDS`).
            CMD_PERF_GET_PSTATES20_BOOST if is_gp100_recorded_board(gpu) => {
                if crate::gpu::gp100_clock_domains::pstates_a060(params) {
                    status::OK
                } else {
                    status::INVALID_PARAM_STRUCT
                }
            }
            CMD_PERF_GET_PSTATES20_BOOST => crate::rmapi::nvml_ctrl::perf_pstates20_boost(params),
            ctrl_ext4::CMD_CLK_9029 if let Some(gpc) = gpu.pre_gsp_clk_domains_gpc() => {
                crate::gpu::gsp_clk_offset::pre_gsp_clk_domains_info(gpc, params)
            }
            ctrl_ext4::CMD_CLK_9030 if gpu.pre_gsp_clk_domains_gpc().is_some() => {
                crate::gpu::gsp_clk_offset::pre_gsp_clk_domains_control(params)
            }
            // GP100 (recorded board): NVIDIA's clock units (`gp100_clock_domains::units_info`),
            // which NVML reads on the way to `-ac` and for the supported clocks; nothing is
            // sampled from them.
            ctrl_ext4::CMD_CLK_90B0 if is_gp100_recorded_board(gpu) => {
                if crate::gpu::gp100_clock_domains::units_info(params) {
                    status::OK
                } else {
                    status::INVALID_PARAM_STRUCT
                }
            }
            ctrl_ext4::CMD_CLK_901D
                if gpu.is_physical()
                    && let Some(clocks) = gpu.tesla_clocks().filter(|c| c.clk_progs_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_progs_info_tesla(clocks, params)
            }
            ctrl_ext4::CMD_CLK_901F
                if gpu.is_physical()
                    && let Some(clocks) = gpu.tesla_clocks().filter(|c| c.clk_progs_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_progs_control_tesla(clocks, params)
            }
            ctrl_ext4::CMD_CLK_90A0
                if gpu.is_physical()
                    && let Some(clocks) = gpu
                        .tesla_clocks()
                        .filter(|c| c.adc_count > 0 && c.nafll_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_adc_devices_info_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    |reg| self.engine.read_bar0(entry.gpu_id, reg),
                    params,
                )
            }
            ctrl_ext4::CMD_CLK_90A2
                if gpu.is_physical()
                    && let Some(clocks) = gpu
                        .tesla_clocks()
                        .filter(|c| c.adc_count > 0 && c.nafll_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_adc_devices_control_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    |reg| self.engine.read_bar0(entry.gpu_id, reg),
                    params,
                )
            }
            ctrl_ext4::CMD_CLK_90B0
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.nafll_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_nafll_devices_info_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    params,
                )
            }
            ctrl_ext4::CMD_THERM_8543
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.therm_monitors_read) =>
            {
                crate::rmapi::nvml_ctrl::therm_monitors_info_tesla(clocks, params)
            }
            ctrl_ext4::CMD_CLK_9025
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.freq_ctrl_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_freq_controllers_info_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    params,
                )
            }
            ctrl_ext4::CMD_CLK_90B2
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.nafll_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_nafll_devices_control_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    params,
                )
            }
            ctrl_ext2::CMD_PERF_A0B1
                if let Some(clocks) = gpu
                    .tesla_clocks()
                    .filter(|c| c.vfe_vars_read && c.vfe_var_info_read) =>
            {
                crate::rmapi::nvml_ctrl::perf_vfe_vars_info_tesla(clocks, params)
            }
            ctrl_ext4::CMD_PERF_A0B3
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.vfe_vars_read) =>
            {
                crate::rmapi::nvml_ctrl::perf_vfe_vars_control_tesla(clocks, params)
            }
            ctrl_ext4::CMD_CLK_9027
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.freq_ctrl_read) =>
            {
                crate::rmapi::nvml_ctrl::clk_freq_controllers_control_tesla(
                    clocks,
                    gpu.tesla_gpc_mask(),
                    params,
                )
            }
            ctrl_ext2::CMD_PERF_A0B5
                if let Some(clocks) = gpu.tesla_clocks().filter(|c| c.vfe_equs_read) =>
            {
                crate::rmapi::nvml_ctrl::perf_vfe_equs_info_tesla(clocks, params)
            }
            CMD_PERF_GET_CLOCKS_THROTTLE_REASONS_COUNTERS => {
                crate::rmapi::nvml_ctrl::perf_clocks_throttle_reasons_counters(
                    gpu.clock_reasons,
                    gpu.power_cap_time_ns,
                    // Stock's time of this reply is PTIMER; 0 without one.
                    self.engine.read_ptimer_checked(entry.gpu_id).unwrap_or(0),
                    params,
                )
            }
            CMD_PERF_VPSTATES_GET_INFO if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::perf_vpstates_info_gp100(params)
            }
            CMD_PERF_VPSTATES_GET_CONTROL if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::perf_vpstates_control_gp100(params)
            }
            CMD_PERF_PSTATES_GET_INFO if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::perf_pstates_info_gp100(params)
            }
            CMD_PERF_PSTATES_GET_STATUS if gpu.is_gp100() => {
                crate::rmapi::nvml_ctrl::perf_pstates_status_gp100(params)
            }
            CMD_PERF_VPSTATES_GET_INFO | CMD_PERF_VPSTATES_GET_CONTROL => {
                let info = method.id == CMD_PERF_VPSTATES_GET_INFO;
                let st = crate::rmapi::nvml_ctrl::perf_vpstates_with_clocks(
                    gpu.vbios_clocks,
                    info,
                    gpu.is_gv100() || (info && gpu.arch()[0] == 0x130),
                    params,
                );
                if info && st == status::OK && gpu.vbios_no_customer_boost {
                    params[0x3f] = 0xff;
                }
                st
            }
            CMD_PERF_PSTATES_GET_INFO | CMD_PERF_PSTATES_GET_STATUS
                if gpu.is_gv100()
                    && gpu
                        .vbios_tesla_clocks
                        .is_some_and(|c| c.read && c.gv100_pstate_flags[1] != 0) =>
            {
                crate::rmapi::nvml_ctrl::perf_pstates_gv100(
                    gpu.vbios_tesla_clocks.unwrap(),
                    method.id == CMD_PERF_PSTATES_GET_INFO,
                    params,
                )
            }
            CMD_PERF_PSTATES_GET_INFO => {
                use crate::rmapi::nvml_ctrl as nvml;
                let st = nvml::perf_pstates_info_with_clocks(gpu.vbios_clocks, params);
                nvml::with_max_clocks(st, gpu.vbios_max_clocks, 0x5a0, params)
            }
            CMD_PERF_PSTATES_GET_STATUS => {
                use crate::rmapi::nvml_ctrl as nvml;
                let st = nvml::perf_pstates_status_with_clocks(gpu.vbios_clocks, params);
                nvml::with_max_clocks(st, gpu.vbios_max_clocks, 0x750, params)
            }
            ctrl_ext4::CMD_PMGR_A610 if let Some(devs) = gpu.vbios_pwr_devices => {
                let mut st = status::NOT_SUPPORTED;
                devs.with_table(|d| {
                    if let Some(d) = d.filter(|d| d.is_valid()) {
                        st = crate::rmapi::nvml_ctrl::pmgr_pwr_devices_info(d, params);
                    }
                });
                st
            }
            ctrl_ext4::CMD_PMGR_A616 if let Some(eqs) = gpu.vbios_pwr_equations => {
                let mut st = status::NOT_SUPPORTED;
                eqs.with_table(|e| {
                    if let Some(e) = e.filter(|e| e.is_valid()) {
                        st = crate::rmapi::nvml_ctrl::pmgr_pwr_equations_info(e, params);
                    }
                });
                st
            }
            CMD_PMGR_PWR_MONITOR_GET_INFO => {
                crate::rmapi::nvml_ctrl::pmgr_pwr_monitor_info_for_gpu(gpu, params)
            }
            CMD_PMGR_PWR_MONITOR_GET_STATUS => {
                crate::rmapi::nvml_ctrl::pmgr_pwr_monitor_status_for_gpu(gpu, params)
            }
            CMD_PMGR_PWR_POLICY_GET_INFO
            | CMD_PMGR_PWR_POLICY_GET_CONTROL
            | CMD_PMGR_PWR_POLICY_IDX_INFO_GET
            | CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET_CLIENT
            | CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET
            | CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_INPUT_GET
            | CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_OUTPUT_GET
            | CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET
                if gpu.vbios_no_pwr_limit =>
            {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_without_limit(method.id, params)
            }
            CMD_PMGR_PWR_POLICY_GET_INFO => gpu.with_pwr_policies(|policies| {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_info(policies, params)
            }),
            CMD_PMGR_PWR_POLICY_IDX_INFO_GET => gpu.with_pwr_policies(|policies| {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_idx_info(policies, params)
            }),
            CMD_PMGR_PWR_POLICY_GET_CONTROL => gpu.with_pwr_policies(|policies| {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_control(
                    policies,
                    gpu.power_limit_mw,
                    params,
                )
            }),
            CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET_CLIENT => match gpu.pwr_limit_in_force() {
                Some(limit) => {
                    crate::rmapi::nvml_ctrl::pmgr_pwr_policy_limit_arb_input_get_mw(limit, params)
                }
                None => status::NOT_SUPPORTED,
            },
            CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_GET => match gpu.pwr_limit_in_force() {
                Some(limit) => crate::rmapi::nvml_ctrl::pmgr_pwr_policy_limit_get_mw(limit, params),
                None => status::NOT_SUPPORTED,
            },
            CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_INPUT_GET => gpu.with_pwr_policies(|policies| {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_idx_tgp_limit_arb_input_get(
                    policies, params,
                )
            }),
            CMD_PMGR_PWR_POLICY_IDX_TGP_LIMIT_ARB_OUTPUT_GET => gpu.with_pwr_policies(|policies| {
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_idx_tgp_limit_arb_output_get(
                    policies, params,
                )
            }),
            // On GSP-RM GPUs stock sends 0x2080e61e to GSP-RM (flags 0x44) and never applies or
            // stores the limit in the kernel. When the route is not taken here, refuse it rather
            // than accept it against the local (pre-GSP) bounds.
            CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET if gpu.uses_gsp_rm() => {
                status::NOT_SUPPORTED
            }
            // `nvidia-smi -pl` sets policy index 1. `_nv058597rm` refuses it when the VBIOS has
            // no such policy (Pmgr+0xff8+1 is 0xff). A limit that nothing would enforce is refused
            // too (stock divergence SD-155).
            CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET
                if params.len() >= 12
                    && (!gpu.has_power_governor()
                        || (gpu.vbios_pwr_limits_not_tgp && params[0] == 1)) =>
            {
                status::NOT_SUPPORTED
            }
            CMD_PMGR_PWR_POLICY_IDX_LIMIT_ARB_INPUT_SET => {
                let limits = gpu.pwr_limits();
                crate::rmapi::nvml_ctrl::pmgr_pwr_policy_limit_arb_input_set_for_limits_with_request(
                    limits,
                    &mut gpu.power_limit_mw,
                    &mut gpu.power_limit_request_mw,
                    params,
                )
            }
            // On GSP-RM GPUs stock forwards 0x2080e0af to GSP-RM; on Pre-GSP GPUs only GV100
            // has a live P0/P8 GPC NAFLL clock governor that enforces locked clocks.
            CMD_PERF_LIMITS_SET_STATUS_V2 if gpu.uses_gsp_rm() || !gpu.is_gv100() => {
                status::NOT_SUPPORTED
            }
            CMD_PERF_LIMITS_SET_STATUS_V2 => crate::rmapi::nvml_ctrl::perf_limits_set_status_v2(
                &mut gpu.locked_gpc_range,
                params,
            ),
            CMD_INFOROM_BBX_GET_FLUSH_INFO => gpu.bbx_flush_status(),
            CMD_GR_ECC_GET_ERRORS if gpu.counts_dram_ecc_only() => status::NOT_SUPPORTED,
            CMD_GR_ECC_GET_ERRORS => {
                clear(params);
                status::OK
            }
            CMD_FB_ECC_GET_ERRORS => crate::rmapi::nvml_ctrl::fb_ecc_get_errors_with_dram(
                gpu.ecc_enabled,
                gpu.live_ecc.valid,
                &gpu.live_ecc.per_fbpa_sbe,
                &gpu.live_ecc.per_fbpa_dbe,
                params,
            ),
            ctrl_ext10::CMD_CLS_C0E1_0101
            | ctrl_ext10::CMD_CLS_C0E1_0103
            | ctrl_ext10::CMD_CLS_C0E1_0104
            | ctrl_ext10::CMD_CLS_C0E1_0105
            | ctrl_ext10::CMD_CLS_C0E1_0106
            | ctrl_ext10::CMD_CLS_C0E1_0108
            | ctrl_ext10::CMD_CLS_C0E1_0109
            | ctrl_ext10::CMD_CLS_C0E1_010A
            | ctrl_ext10::CMD_CLS_C0E1_010B
            | ctrl_ext10::CMD_CLS_C0E1_010C => {
                dispatch_c0e1_control(object.class, gpu, method.id, params)
            }
            CMD_FB_INFO_V1 | CMD_FB_INFO_V2 => dispatch_fb_info(
                gpu,
                &mut self.classes.memory,
                self.os,
                self.engine,
                entry.gpu_id,
                method.id,
                params,
                self.nested,
            ),
            CMD_GPU_GID_INFO => gpu_gid_info(entry.gpu_id, gpu, params),
            CMD_GPU_COMPUTE_POLICY => compute_policy_config(
                params,
                self.classes.control_userspace_major,
                gpu.uses_gsp_rm(),
            ),
            // 0x801909 `_nv022243rm` [D]: per-device CUDA limit refcount.
            CMD_PERF_SET_CUDA_LIMIT => gpu.props.apply_cuda_limit(params[0]),
            // 0x2080200a `_nv058209rm` -> `_nv042113rm` -> `_nv058095rm` (8 B).
            CMD_PERF_BOOST => perf_boost(params),
            CMD_DEBUG_SET_EXCEPTION_MASK => {
                gpu.props.hwpm.sm_debugger_attached = true;
                status::OK
            }
            0x83de_0301 => {
                gpu.props.hwpm.sm_debugger_attached = true;
                gpu.props.hwpm.sm_stop_on_any_warp = true;
                status::OK
            }
            0x83de_0302 => {
                gpu.props.hwpm.sm_stop_on_any_warp = false;
                status::OK
            }
            0x83de_0307 => {
                if params.len() < 4 {
                    status::INVALID_PARAM_STRUCT
                } else {
                    gpu.props.hwpm.sm_debugger_attached = get(params, 0) != 0;
                    status::OK
                }
            }
            0x83de_0308 => {
                if params.len() < 4 {
                    status::INVALID_PARAM_STRUCT
                } else {
                    put(params, 0, u32::from(gpu.props.hwpm.sm_debugger_attached));
                    status::OK
                }
            }
            // 0x83de030c `_nv042288rm` -> `_nv056718rm` -> `_nv016059rm` -> `_nv041130rm`:
            // NV83DE_CTRL_CMD_DEBUG_READ_ALL_SM_ERROR_STATES (4824 = 0x12d8 bytes).
            CMD_DEBUG_READ_ALL_SM_ERROR_STATES => {
                if params.len() < 0x12d8 {
                    return status::INVALID_ARGUMENT;
                }
                let num_sms = u32::from_le_bytes([params[4], params[5], params[6], params[7]]);
                if num_sms > 100 {
                    return status::INVALID_ARGUMENT;
                }
                if num_sms == 0 {
                    return status::OK;
                }
                clear(&mut params[8..0x12c8]);
                if let Some(sm_count) = debugger_sm_count(gpu) {
                    let first = get(params, 0x12d4);
                    // Stock adds without a carry check too (`_nv056718rm`). A range that wraps passes the
                    // check below there, copies no SM (`_nv056696rm`) and returns OK. The empty range
                    // `first..=last` does the same here.
                    let last = first.wrapping_add(num_sms - 1);
                    if last >= sm_count {
                        return status::INVALID_ARGUMENT;
                    }
                    let groups = match self.classes.debug_groups(&entry, get(params, 0)) {
                        Ok(groups) => groups,
                        Err(status) => return status,
                    };
                    if groups.is_some_and(|[_, target]| !self.debug_group_has_sm(target, last)) {
                        return status::OBJECT_NOT_FOUND;
                    }
                    let channels = &self.classes.channels;
                    let errors = groups.map(|[_, target]| channels.sm_errors(target));
                    for (sm, words) in errors.into_iter().flatten() {
                        if (first..=last).contains(&sm) {
                            let at = 8 + (sm - first) as usize * 0x30;
                            for (i, &word) in words.iter().enumerate() {
                                put(params, at + i * 4, word);
                            }
                        }
                    }
                }
                // Stock keeps the MMU fault in the graphics context of the debugged object
                // (`_nv041130rm`), so a fault of another context is not reported here. It ends the
                // session with that object (`dbgSessionRemoveDependency_IMPL`): no fault after that.
                let group = self.classes.channels.group_of_object(entry.dma_offset);
                let fault = group.and_then(|group| group.mmu_fault);
                let info = fault.unwrap_or(0);
                put(params, 0x12c8, info);
                put(params, 0x12cc, u32::from(fault.is_some()));
                put(params, 0x12d0, info);
                status::OK
            }
            // 0x83de0310 `_nv042281rm` -> `_nv056711rm`: DEBUG_CLEAR_ALL_SM_ERROR_STATES (8 bytes).
            // Stock clears the registers too: here the recovery has done that.
            ctrl_ext8::CMD_DBG_0310 if debugger_sm_count(gpu).is_some() && params.len() >= 8 => {
                let num_sms = get(params, 4);
                if num_sms == 0 {
                    return status::OK;
                }
                if debugger_sm_count(gpu) < Some(num_sms) {
                    return status::INVALID_ARGUMENT;
                }
                match self.classes.debug_groups(&entry, get(params, 0)) {
                    Ok(Some([session, target])) => {
                        // Stock forgets the MMU fault of the session also when it then refuses.
                        let (sms, status) = if self.debug_group_has_sm(target, num_sms - 1) {
                            (num_sms, status::OK)
                        } else {
                            (0, status::OBJECT_NOT_FOUND)
                        };
                        let channels = &mut self.classes.channels;
                        channels.clear_errors(session, target, sms);
                        status
                    }
                    Ok(None) => status::OK,
                    Err(status) => status,
                }
            }
            CMD_GPU_ECC_STATUS => {
                clear(params);
                // 580.178.04 `_nv031075rm` (Subdevice+0x2a8 -> `_nv057872rm` on a
                // monolithic pre-GSP RM, RM variant index 2), physical GPUs only: for a VF
                // (index 0) `_nv006046rm` installs `_nv057873rm` in that slot instead, which
                // answers from a cached copy and never reads the VBIOS gate [D]:
                // - at +0x79a, with OBJVBIOS+0x2c2 set and bit 0 of OBJVBIOS+0x53c clear, it
                //   tests GPU+0x90e, then GPU+0x4de2 (+0x89a); with both clear it returns
                //   NV_ERR_NOT_SUPPORTED (+0x8b6), with either set it leaves the gate
                //   (`jne +0x7ac`) [D];
                // - before that (+0x767), when no unit record is enabled it returns
                //   NV_ERR_NOT_SUPPORTED if GPU+0x22e0 is null or the InfoROM object 0xf
                //   lookup (`_nv037256rm`) fails [D], and OK otherwise. Only GV100 has that OK
                //   here; every other physical board with ECC off gets NOT_SUPPORTED.
                // GSP-RM is asked first (gsp_route::pre). This local fallback
                // runs only when GSP-RM itself returned NOT_SUPPORTED, so
                // `ecc_enabled` here is the pre-GSP/fallback signal, not a
                // default for a live GSP reply. A GSP reply carrying enabled
                // units never reaches this branch.
                let Some(ecc_on) = gpu.ecc_units_enabled() else {
                    // No ECC unit record is enabled (or the VBIOS gate says the
                    // board is not ECC-capable): stock answers NOT_SUPPORTED
                    // before filling any unit status. This is the GA10x consumer
                    // reply too, not just the pre-GSP path.
                    return status::NOT_SUPPORTED;
                };
                let p100_pcie_16gb = gpu.is_gp100() && gpu.pci_device_id >> 16 == 0x15f8;
                if !ecc_on && gpu.is_physical() {
                    // Units 3 to 6 are supported whatever the state (`_nv005783rm`, stored by
                    // `_nv031926rm`, `_nv031920rm`, `_nv031922rm`, `_nv031915rm`). Units 0 and 1
                    // get their supported byte only with ECC on (`_nv044610rm`) [D]; it is taken
                    // to be 0 before that, as the object is assumed to start zeroed.
                    for &off in &[0x78usize, 0xa0, 0xc8, 0xf0] {
                        crate::le::set::u32(params, off, 0x0001_0000);
                    }
                } else if gpu.ecc_enabled && p100_pcie_16gb && params.len() >= 0x144 {
                    // Tesla P100 PCIe 16 GB (10de:15f8): stock 580.178.04 flags the unit
                    // records 0, 1, 3, 7 and 8 (offsets 0x00, 0x28, 0x78, 0x118, 0x140) and
                    // leaves every other record and all counts 0 [O]. Other GP100 boards
                    // (not observed) keep the list below.
                    for &off in &[0x00usize, 0x28, 0x78, 0x118, 0x140] {
                        put(params, off, 0x0001_0101);
                    }
                } else if ecc_on && params.len() >= 0xf4 {
                    // NV2080_CTRL_GPU_QUERY_ECC_UNIT_STATUS: enabled(1), scrubComplete(1), supported(1)
                    // for units 0 (FBPA), 1 (L2), 3 (L1), 4 (RF), 5 (CBU), 6 (TEX), matching 580.178.04.
                    for &off in &[0x00usize, 0x28, 0x78, 0xa0, 0xc8, 0xf0] {
                        put(params, off, 0x0001_0101);
                    }
                }
                status::OK
            }
            // 0x20803050 `_nv057753rm`: the error counters of the links. 580 layout only.
            ctrl_ext3::CMD_NVLINK_3050
                if entry.kind == Kind::Subdevice
                    && gpu.is_gv100()
                    && params.len() == crate::rmapi::providers::nvlink::COUNTERS_PARAMS =>
            {
                let links = gpu.nvlink_links;
                crate::rmapi::providers::nvlink::counters_gv100(
                    |link| links.get(link).is_some_and(|l| l.active),
                    |register| self.engine.read_bar0(entry.gpu_id, register),
                    params,
                )
            }
            // 0x20803051 `_nv057508rm`: clears the error counters of the links. 580 layout only.
            ctrl_ext3::CMD_NVLINK_3051
                if entry.kind == Kind::Subdevice
                    && gpu.is_gv100()
                    && params.len() == crate::rmapi::providers::nvlink::CLEAR_PARAMS =>
            {
                let links = gpu.nvlink_links;
                crate::rmapi::providers::nvlink::clear_counters_gv100(
                    self.engine,
                    entry.gpu_id,
                    |link| links[link].active,
                    params,
                )
            }
            // 0x20803001 `_nv057428rm` -> Subdevice+0x1d0 (`_nv057429rm` on PF_MONOLITHIC,
            // `_nv006046rm`) -> `_nv047202rm` [A]: no KernelNvlink child, no link masks.
            // VF gets `_nv057430rm` instead (not modelled here: prior path).
            CMD_NVLINK_CAPS if physical_pre_gsp_without_kernel_nvlink(gpu) => {
                crate::gpu::nvlink::encode_caps_without_kernel_nvlink(params)
            }
            // 0x20803002 `_nv057433rm` [A]: same gate (GPU+0x2320), bare-metal branch only
            // (GPU+0xe00 clear), #371. Only the 580 layout (13,344 B) is derived; the R620
            // 27,704-byte block keeps the prior path.
            CMD_NVLINK_STATUS
                if physical_pre_gsp_without_kernel_nvlink(gpu)
                    && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580 =>
            {
                crate::gpu::nvlink::encode_status_without_kernel_nvlink(params)
            }
            // These handlers return NV_ERR_NOT_SUPPORTED when the GPU has no Nvlink child
            // (GPU+0x2328) or, for 0x20803087 (and 0x20803088, `nvlink_local_device_info`), no
            // KernelNvlink child (GPU+0x2320) [D]. The original builds both children on the same
            // pre-GSP chips.
            CMD_NVLINK_GET_LINK_POWER
            | CMD_NVLINK_GET_BYTE_1660
            | ctrl_ext3::CMD_NVLINK_3010
            | ctrl_ext3::CMD_NVLINK_3011
            | ctrl_ext3::CMD_NVLINK_3015
            | ctrl_ext3::CMD_NVLINK_303E
            | ctrl_ext3::CMD_NVLINK_303F
            | ctrl_ext6::CMD_NVLINK_3014
            | ctrl_ext6::CMD_NVLINK_3044
            | ctrl_ext6::CMD_NVLINK_308B
            | ctrl_ext6::CMD_CTRL_2080C6_C601
            | ctrl_ext6::CMD_CTRL_2080C7_C701
                if physical_pre_gsp_without_kernel_nvlink(gpu) =>
            {
                status::NOT_SUPPORTED
            }
            // Tesla P100 PCIe 16 GB: no enabled link, as stock 580.178.04 answers on that
            // board [O]. 580 layout only.
            CMD_NVLINK_STATUS
                if is_gp100_recorded_board(gpu)
                    && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580 =>
            {
                crate::gpu::nvlink::encode_status_no_enabled_links(params)
            }
            // Stock answers both NVLink controls on the CPU side; a GSP-RM GPU reaches this core when
            // GSP-RM says NOT_SUPPORTED. TU102: links 0 and 1. Other Turing chips keep the GV100 shape.
            CMD_NVLINK_STATUS
                if is_tu102(gpu) && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580 =>
            {
                crate::gpu::nvlink::encode_status_tu102(entry.gpu_id, gpu.pci_device_id, params)
            }
            CMD_NVLINK_CAPS if gpu.is_gv100() && gpu.is_physical() => {
                crate::gpu::nvlink::encode_caps_gv100(gpu.gv100_nvlink_caps, params)
            }
            CMD_NVLINK_STATUS
                if gpu.is_gv100()
                    && gpu.is_physical()
                    && gpu
                        .gv100_nvlink_caps
                        .is_none_or(|caps| caps.discovered == 0)
                    && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580 =>
            {
                crate::gpu::nvlink::encode_status_without_kernel_nvlink(params)
            }
            CMD_NVLINK_CAPS => {
                use crate::gpu::chip_arch::ArchFamily;
                let profile = crate::gpu::nvlink::NvlinkProfile::for_family(if is_tu102(gpu) {
                    ArchFamily::Turing
                } else {
                    ArchFamily::Volta
                });
                let link_mask = (1u64 << profile.max_links) - 1;
                crate::gpu::nvlink::encode_caps(profile, link_mask, link_mask, params)
            }
            CMD_NVLINK_STATUS => {
                let local_pci = gpu.pci_device_id;
                let caps = gpu.gv100_nvlink_caps.filter(|_| {
                    gpu.is_physical() && params.len() == crate::gpu::nvlink::STATUS_PARAMS_BYTES_580
                });
                let links = gpu.nvlink_links;
                let mut remote_pcis = [local_pci; 6];
                for (i, link) in links.iter().enumerate() {
                    if link.active && link.remote_gpu_id != 0 {
                        if let Some(rf) = self.gpus.facts_mut(link.remote_gpu_id) {
                            if rf.pci_device_id != 0 {
                                remote_pcis[i] = rf.pci_device_id;
                            }
                        }
                    }
                }
                let st = crate::gpu::nvlink::encode_status_gv100_with_pci(
                    entry.gpu_id,
                    local_pci,
                    &links,
                    &remote_pcis,
                    caps,
                    params,
                );
                if st == status::OK
                    && params.len() == crate::rmapi::r620_translate::SIZE_595_NVLINK_STATUS
                {
                    let mut i = links.len();
                    while i > 0 {
                        i -= 1;
                        let src = 0x20 + i * 208;
                        let dst = 0x20 + i * 216;
                        if i > 0 {
                            crate::le::idx::copy_within(params, src, 208, dst);
                        }
                        crate::le::idx::zero(&mut params[dst + 208..dst + 216]);
                    }
                }
                st
            }
            // 0x20809001 `_nv057541rm` [A][O]: NV2080_CTRL_CMD_CLK_GET_DOMAINS (8 bytes).
            CMD_CLK_GET_DOMAINS => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let dom_type = get(params, 4);
                let mask = match dom_type {
                    _ if gpu.is_gp100() => gp100_clock_domains(dom_type),
                    _ if gpu.tesla_clocks().is_some() => tesla_clock_domains(dom_type),
                    _ if gpu.vbios_gm107_clocks.is_some() => {
                        crate::rmapi::gm107_clocks::clock_domains(dom_type)
                    }
                    0 => 0x003c_0037, // ALL
                    1 => 0x0038_0037, // PROGRAMMABLE_ONLY
                    _ => 0,
                };
                put(params, 0, mask);
                status::OK
            }
            // 0x20809004 `_nv057542rm` [A][O]: NV2080_CTRL_CMD_CLK_GET_INFO_V2 (1544 bytes = 8 + 32*48).
            CMD_CLK_GET_INFO_V2 => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let count = get(params, 4) as usize;
                put(params, 0, 0);
                if count == 0 || count > 31 || 8 + count * 48 > params.len() {
                    return NvStatus(0x3a);
                }
                let mclk_khz = gpu.reported_mclk_khz();
                if count == 1 && get(params, 12) == 0x0000_0010 && mclk_khz.is_none() {
                    return status::NOT_SUPPORTED;
                }
                // GP100 (recorded board): a single GPC/XBAR/SYS/NVD query with no measured
                // value is N/A; the doubled domains NVIDIA's driver names
                // (`gp100_clock_domains`) likewise, and LTC2CLK and HUB2CLK, which nothing here
                // measures. Other GP100 boards keep the merge-base replies (OK with 0).
                if count == 1 && is_gp100_recorded_board(gpu) {
                    use crate::gpu::gp100_clock_domains as dom2;
                    let unknown = match get(params, 12) {
                        0x0000_0001 => gpu.live_gpc_khz == 0,
                        0x0000_0002 => gpu.live_xbar_khz == 0,
                        0x0000_0004 => gpu.live_sys_khz == 0,
                        0x0010_0000 => gpu.live_nvd_khz == 0,
                        dom2::GPC2CLK => gpu.live_gpc_khz == 0,
                        dom2::XBAR2CLK => gpu.live_xbar_khz == 0,
                        dom2::SYS2CLK => gpu.live_sys_khz == 0,
                        dom2::LTC2CLK | dom2::HUB2CLK => true,
                        _ => false,
                    };
                    if unknown {
                        return status::NOT_SUPPORTED;
                    }
                }
                let video_is_sys = GpuFacts::video_clock_is_sys(gpu.boot0, gpu.pci_device_id);
                // SYSCLK, or the video clock made from it, before the first read of the board.
                if count == 1
                    && video_is_sys
                    && gpu.live_sys_khz == 0
                    && match get(params, 12) {
                        0x0000_0004 | 0x0010_0000 => true,
                        GP100_SYS2CLK => gpu.tesla_clocks().is_some(),
                        _ => false,
                    }
                {
                    return status::NOT_SUPPORTED;
                }
                for i in 0..count {
                    let base = 8 + i * 48;
                    let dom = get(params, base + 4);
                    let doubled =
                        gp100_doubled_clock_khz(gpu, dom).filter(|_| names_2x_clock_domains(gpu));
                    // Stock `_nv057542rm` (`0x188eb0..0x188ebb`) writes the domain frequency to
                    // actualFreq (+0x08), targetFreq (+0x0c), and resultFreq (+0x14). Before
                    // Pascal, libnvidia-ml (`0x10fd93..0x10fde7`) computes
                    // `(targetFreq * resultFreq) / actualFreq`, so leaving +0x14 zero yields 0 MHz.
                    // From Pascal on it prints targetFreq alone (`0x10fcb4..0x10fce9`).
                    // Stock's resultFreq is not always the target: on a Tesla P40 at P8 it answers
                    // GPC2CLK 1088000, 1088000 and 25777 kHz [O]. Its source is not known.
                    let (flags, freq, src) = match dom {
                        _ if doubled.is_some() => (0x0, doubled.unwrap_or(0), 0x00),
                        0x0000_0001 => (0x0, gpu.live_gpc_khz, 0x00), // GPCCLK
                        0x0000_0002 => (0x0, gpu.live_xbar_khz, 0x00), // XBARCLK
                        0x0000_0004 => (0x0, gpu.live_sys_khz, 0x00), // SYSCLK
                        0x0000_0010 => (0x5, mclk_khz.unwrap_or(0), 0x0b), // MCLK
                        0x0000_0020 => (0x0, 0x0008_b678, 0x15),      // HOSTCLK 571 MHz
                        0x0004_0000 => (0x8, 0x0001_a5e0, 0x11),      // UTILSCLK 108 MHz
                        0x0008_0000 => (0x8, 0x0008_3d60, 0x07),      // PWRCLK 540 MHz
                        // SD-140, also on a GM107 whose board names SYS2CLK.
                        0x0010_0000 if video_is_sys || gpu.gm107_video_is_sys2clk => {
                            (0x0, gpu.live_sys_khz, 0x00)
                        }
                        0x0010_0000 => (0x0, gpu.live_nvd_khz, 0x00), // NVDCLK
                        0x0020_0000 => {
                            let pcie_gen = gpu
                                .pcie_link_caps
                                .and_then(|c| {
                                    let g = (c.gpu_ctrl_status >> 16) & 0xf;
                                    (1..=6).contains(&g).then_some(g)
                                })
                                .unwrap_or(3);
                            (0x0, pcie_gen, 0x00) // PCIEGENCLK
                        }
                        _ => (0, 0, 0),
                    };
                    put(params, base, flags);
                    put(params, base + 0x08, freq);
                    put(params, base + 0x0c, freq);
                    put(params, base + 0x10, src);
                    put(params, base + 0x14, freq);
                }
                status::OK
            }
            // 0x20809009 `_nv057549rm` [A][O]: public clock domain mask (0xd = GRAPHICS|MEMORY|VIDEO).
            CMD_CLK_GET_PUBLIC_DOMAINS => {
                clear(params);
                if params.len() >= 8 {
                    put(params, 4, 0xd);
                }
                status::OK
            }
            // 0x20809064 `_nv057548rm` [A][O]: public -> internal clock domain mapping table (520 bytes).
            CMD_CLK_GET_PUBLIC_DOMAIN_INFO => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let count = get(params, 4) as usize;
                put(params, 0, 0);
                if count == 0 || count > 32 || 8 + count * 16 > params.len() {
                    return NvStatus(0x3a);
                }
                for i in 0..count {
                    let base = 8 + i * 16;
                    let pub_dom = get(params, base);
                    let gp100 =
                        gp100_public_clock_domain(pub_dom).filter(|_| names_2x_clock_domains(gpu));
                    let (clk_dom, flags, pct) = match pub_dom {
                        _ if gp100.is_some() => gp100.unwrap_or((0, 0, 0)),
                        0x1 => (0x0000_0001, 1, 100), // GRAPHICS -> GPCCLK
                        0x4 => (0x0000_0010, 1, 100), // MEMORY -> MCLK
                        0x8 => (0x0010_0000, 1, 100), // VIDEO -> NVDCLK
                        _ => (0, 0, 0),
                    };
                    put(params, base + 4, clk_dom);
                    put(params, base + 8, flags);
                    put(params, base + 12, pct);
                }
                status::OK
            }
            // 0x2080a001 `_nv058424rm` [A][O]: NV2080_CTRL_CMD_PERF_GET_PSTATES_INFO (16 bytes).
            CMD_PERF_GET_PSTATES_INFO => {
                if params.len() < 16 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0x1); // flags: PSTATES_ENABLED
                put(params, 4, 0x1); // pstates: P0
                put(params, 8, 0x2); // numClkDomains = popcount(0x11)
                put(params, 12, 0x11); // perfClkDomains: GPCCLK | MCLK
                status::OK
            }
            // 0x2080a026 `_nv058431rm` [A][O]: NV2080_CTRL_CMD_PERF_GET_VIRTUAL_PSTATE_INFO (532 bytes).
            CMD_PERF_GET_VIRTUAL_PSTATE_INFO => {
                if params.len() < 20 {
                    return NvStatus(0x3a);
                }
                let count = get(params, 16) as usize;
                if count > 32 || 20 + count * 16 > params.len() {
                    return status::INVALID_ARGUMENT;
                }
                let vp = get(params, 0);
                let idx: u8 = match vp {
                    0 => params[4],
                    0x0000_0200 => 0, // MID_POINT / NOMINAL
                    0x0001_0000 => 1, // CUDA_MAX (arch boost clock)
                    0x0000_0800 => 2, // FULL_DEFLECTION / BASE (arch base clock)
                    0x0000_0400 => 3, // INFLECTION0 / BOOST (VBIOS TURBO_BOOST clock)
                    0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0008 | 0x0000_0010
                    | 0x0000_0020 | 0x0000_0040 | 0x0000_0080 | 0x0000_0100 | 0x0000_1000
                    | 0x0000_2000 | 0x0000_4000 | 0x0000_8000 | 0x0002_0000 | 0x0004_0000
                    | 0x0008_0000 | 0x0010_0000 | 0x0020_0000 | 0x0040_0000 | 0x0080_0000 => {
                        return status::NOT_SUPPORTED;
                    }
                    _ => return status::INVALID_ARGUMENT,
                };
                if idx >= 4 {
                    return status::NOT_SUPPORTED;
                }
                // GP100 (recorded board) reports NVIDIA's own vpstate index (boost: 2), the clock
                // it answers stays the one `idx` names.
                let shown = crate::gpu::gp100_clock_domains::virtual_pstate_index(vp)
                    .filter(|_| is_gp100_recorded_board(gpu))
                    .unwrap_or(idx);
                if vp != 0 {
                    params[4] = shown;
                }
                let orig_flag = get(params, 8) & 0x1000_0000;
                put(params, 8, 0x4 | orig_flag);
                put(params, 12, 0x1); // P0

                // A zero clock in a parsed VBIOS entry means this VBIOS did not provide that
                // field (Maxwell's P-state 4.0 and Virtual P-state 1.0 tables give only the memory,
                // rated and boost clocks), so each one falls back to its architecture default.
                let (d_base, d_boost, _) = GpuFacts::arch_clock_defaults(gpu.boot0);
                let or = |v: u32, default: u32| if v != 0 { v } else { default };
                // On the recorded Tesla P100 the virtual-pstate GPC ratings are NVIDIA's recorded
                // arch clocks; the VBIOS P-state table does not override them (unlike other chips).
                let (base_gpc_khz, boost_gpc_khz, cuda_max_gpc_khz) =
                    if is_gp100_recorded_board(gpu) {
                        (d_base, d_boost, d_boost)
                    } else {
                        gpu.vbios_clocks.map_or((d_base, d_boost, d_boost), |c| {
                            (
                                or(c.base_gpc_khz, d_base),
                                or(c.boost_gpc_khz, d_boost),
                                or(c.cuda_max_gpc_khz, d_boost),
                            )
                        })
                    };
                let gpc_khz = match idx {
                    1 => cuda_max_gpc_khz,
                    3 => boost_gpc_khz,
                    _ => base_gpc_khz,
                };
                // Virtual P-state P0/CUDA_MAX reports the P0 maximum MCLK rather than an idle P8
                // clock (e.g. 405 MHz on GP102 GDDR5X, #631), while still reflecting P0 overclocks
                // above the VBIOS/arch baseline (e.g. GV100 HBM2 at 1107 MHz vs 877.5 MHz stock).
                // Before a live hardware sample arrives, do not let the arch seed override a lower
                // VBIOS P0 MCLK rating. GP100 is the exception: NVIDIA's driver answers a fixed
                // recorded 715000 kHz for the vpstate's memory clock regardless of the VBIOS P0
                // rating or the live PLL reading, so the VBIOS/live-MCLK rule (#633/#636) does not
                // apply there.
                let mclk_khz = if is_gp100_recorded_board(gpu) {
                    crate::gpu::gp100_clock_domains::VPSTATE_MCLK_KHZ
                } else {
                    gpu.vp_mclk_khz()
                };
                // GP100: the selector branch keeps 0x800 (base) apart from 0x400/0x10000 even
                // though both show index 2 (`virtual_pstate_index`). A selector-0 query follows
                // the GPCCLK row (index 2 is base, index 1 or 3 boost), so the GPC2CLK value
                // and the GPCCLK rating name the same row.
                let gpc2_khz = if is_gp100_recorded_board(gpu) {
                    match vp {
                        0x0000_0400 | 0x0001_0000 => {
                            crate::gpu::gp100_clock_domains::BOOST_GPC2_KHZ
                        }
                        0x0000_0000 => match idx {
                            1 | 3 => crate::gpu::gp100_clock_domains::BOOST_GPC2_KHZ,
                            _ => crate::gpu::gp100_clock_domains::BASE_GPC2_KHZ,
                        },
                        _ => crate::gpu::gp100_clock_domains::BASE_GPC2_KHZ,
                    }
                } else {
                    match idx {
                        1 | 3 => crate::gpu::gp100_clock_domains::BOOST_GPC2_KHZ,
                        _ => crate::gpu::gp100_clock_domains::BASE_GPC2_KHZ,
                    }
                };
                for i in 0..count {
                    let base = 20 + i * 16;
                    let dom = get(params, base);
                    // GP100: a CUDA program start asks the domain `0x20809064` names for
                    // graphics (GPC2CLK) and reports half of it as the clock rate (stock:
                    // 2657000 kHz, clock rate 1328500) [O]; twice GPCCLK keeps that rate on
                    // other boards. On the recorded board NVIDIA's GPC2CLK rows are answered.
                    let freq = match dom {
                        crate::gpu::gp100_clock_domains::GPC2CLK
                            if is_gp100_recorded_board(gpu) =>
                        {
                            gpc2_khz
                        }
                        GP100_GPC2CLK if uses_2x_clock_domains(gpu) => gpc_khz.saturating_mul(2),
                        0x0000_0001 => gpc_khz,  // GPCCLK
                        0x0000_0010 => mclk_khz, // MCLK
                        _ => 0,
                    };
                    put(params, base + 4, 0);
                    put(params, base + 8, freq);
                    put(params, base + 12, 0);
                }
                status::OK
            }
            // 0x2080a084 `_nv058403rm` [A][O]: boost capabilities (4 bytes). Without VBIOS data the
            // answer is that of a board with auto boost (stock divergence SD-137).
            CMD_PERF_GET_CAPS => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, gpu.vbios_boost_caps.unwrap_or(0x0100_0001));
                status::OK
            }
            // 0x2080a009 `_nv058386rm` [A][O]: current P-state index (4 bytes; 0 = P0).
            CMD_PERF_GET_CURRENT_PSTATE_INDEX => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0x0);
                status::OK
            }
            // 0x2080a020 `_nv058384rm` [A][O]: perf power-state caps (4 bytes; 0x3 on GV100).
            CMD_PERF_GET_POWERSTATE_CAPS => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0x3);
                status::OK
            }
            // 0x20801315 `_nv057665rm` [A]: NV2080_CTRL_CMD_FB_GET_GPU_CACHE_INFO (16 bytes).
            // powerState ENABLED, writeMode, bypassMode DISABLED, rcmState FULL. The write mode is WRITETHROUGH (0)
            // on each GPU that is not a Tegra one; NVIDIA's public source has WRITEBACK (1) for Tegra (GV11B).
            CMD_FB_GET_GPU_CACHE_INFO => {
                if params.len() < 16 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                put(params, 4, u32::from(gpu.is_gv11b()));
                put(params, 8, 0);
                put(params, 12, 0);
                status::OK
            }
            // 0x20802068 `_nv058388rm` [A][O]: NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE
            // (4 bytes; 0x1 = P0, 0x100 = P8 when the idle P8 governor is in LowPower or live
            // GPC clock is strictly below the 555 MHz GV100 P0 boot floor).
            CMD_PERF_GET_CURRENT_PSTATE => perf_get_current_pstate(gpu, params),
            // 0x20802069 `_nv058425rm` [A]: GPU (1) or FB (2) utilization %.
            CMD_PERF_GET_UTILIZATION => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let domain = get(params, 0);
                if crate::gpu::thermal_power::utilization_internal_domain(domain).is_none() {
                    return status::NOT_SUPPORTED;
                }
                let pct = if domain == 2 {
                    gpu.live_mem_util_pct
                } else {
                    gpu.live_gpu_util_pct
                };
                put(
                    params,
                    4,
                    crate::gpu::thermal_power::clamp_utilization_pct(pct),
                );
                status::OK
            }
            CMD_CE_ALL_CAPS if let Some(topology) = gpu.gp104_topology => {
                let Some(reply) = params.get_mut(..136) else {
                    return status::INVALID_PARAM_STRUCT;
                };
                // Stock reads 0x104034 for each present CE. Publish after all reads succeed.
                let mut caps = [0u8; 12];
                for (instance, slot) in caps.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    if topology.present & (1 << instance) != 0 {
                        let Some(config) = self
                            .os
                            .gp104_ce_config(entry.gpu_id)
                            .filter(|&word| !kernel_ce::register_unreadable(word))
                        else {
                            return status::NOT_SUPPORTED;
                        };
                        crate::le::idx::put_u16(slot, 0, topology.caps(instance as u32, config));
                    }
                }
                clear(&mut reply[caps.len()..]);
                crate::le::idx::copy(&mut reply[..caps.len()], &caps);
                reply[0x80] = topology.present;
                status::OK
            }
            // Only for the engines of a running GPU whose copy-engine map has PCEs for both
            // partners, by the check of `CMD_CE_2A02`: stock leaves a copy engine without PCEs out
            // of the list. Other engines: stock divergence SD-3535.
            ctrl_ext3::CMD_GPU_0147
                if gpu.is_gv100()
                    && gpu.gv100_gr_static_info_loaded
                    && ctrl_ext3::asks_gv100_gr_partners(params)
                    && let Some(partners) = gpu.gv100_gr_partners
                    && let CeState::Loaded(mapping) = gpu.ce
                    && partners.iter().all(|&ce| {
                        matches!(ce, 9 | 10) && mapping.pce_mask_for_lce(ce as usize - 9) != 0
                    }) =>
            {
                ctrl_ext3::gv100_gr_partnerlist(partners, params)
            }
            ctrl_ext3::CMD_CE_2A02 if gpu.ce == CeState::Invalidated => status::INVALID_STATE,
            ctrl_ext3::CMD_CE_2A02 if let CeState::Loaded(mapping) = gpu.ce => {
                if params.len() < 8 {
                    return status::INVALID_ARGUMENT;
                }
                let eng = get(params, 0);
                if !(9..29).contains(&eng) {
                    return status::INVALID_ARGUMENT;
                }
                let lce = (eng - 9) as usize;
                let mask = mapping.pce_mask_for_lce(lce);
                if mask == 0 {
                    return status::NOT_SUPPORTED;
                }
                put(params, 4, mask);
                status::OK
            }
            CMD_CE_ALL_CAPS => ce_all_caps_loaded(gpu, params),
            // NV2080_CTRL_CMD_CE_GET_CAPS_V2: one copy engine of the reply above. Stock 580.178.04
            // run offline on GM107, GP102 and GV100; other chips keep the refusal of `ctrl_ext6`.
            ctrl_ext6::CMD_CE_2A03
                if matches!(gpu.arch(), [0x110, 7, _] | [0x130, 2, _] | [0x140, 0, _]) =>
            {
                // hygiene-allow: black_box (136 bytes of zero would become a memset call)
                let mut all = [core::hint::black_box([0u8; 8]); 17];
                match ce_all_caps_loaded(gpu, all.as_flattened_mut()) {
                    status::OK => ce_caps_v2(all.as_flattened(), params),
                    refused => refused,
                }
            }
            // NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION for NV2080_NOTIFIERS_FIFO_EVENT_MTHD, in the
            // order of stock's `_nv057625rm`: no event on the subdevice, then the action. No state
            // is kept, and only a GV100 services the interrupt that posts this event (SD-221).
            ctrl_ext7::CMD_SUBDEV_0301
                if gpu.is_pre_gsp()
                    && !gpu.is_gv11b()
                    && params.len() >= 8
                    && get(params, 0) == event::FIFO_EVENT_MTHD =>
            {
                let has_event = self
                    .classes
                    .events
                    .events
                    .iter()
                    .flatten()
                    .any(|e| e.client == object.client && e.source == object.handle);
                match get(params, 4) {
                    _ if !has_event => status::INVALID_STATE,
                    0..=2 => status::OK,
                    _ => status::INVALID_ARGUMENT,
                }
            }
            // 0x20800406 `_nv058659rm` [A]: NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO
            // (264 bytes). `source` at +0 (u8), `count` at +1 (u8 <= 16), pairs `(cpu, gpu)` at
            // +0x08 + 16*i and +0x10 + 16*i.
            CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO if gpu.is_pre_gsp() => {
                tmr::time_correlation(&mut *self.engine, entry.gpu_id, params)
            }
            CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO => {
                if params.len() < 264 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let source = params[0];
                let count = params[1];
                if count > 16 {
                    return status::INVALID_ARGUMENT;
                }
                if (source >> 4) == 1 {
                    return status::NOT_SUPPORTED;
                }
                if (source >> 4) != 0 {
                    return status::INVALID_ARGUMENT;
                }
                match source {
                    1 | 2 => {
                        clear(&mut params[8..8 + 16 * usize::from(count)]);
                        status::OK
                    }
                    3 => {
                        clear(&mut params[8..24]);
                        status::OK
                    }
                    _ => status::NOT_SUPPORTED,
                }
            }
            ctrl_ext3::CMD_GPU_016E => {
                if params.len() < 16 {
                    return status::INVALID_PARAM_STRUCT;
                }
                // Stock divergence SD-280: active sessions cannot be enumerated.
                // The list is per GPU, across all clients. Use the same object table
                // that owns A0BC allocations so freeing one immediately updates this test.
                if self.classes.entries.iter().flatten().any(|object| {
                    object.gpu_id == entry.gpu_id
                        && object.kind == Kind::BinaryApi
                        && object.instance == CLASS_NVENC_SW_SESSION
                }) {
                    return status::NOT_SUPPORTED;
                }
                // Stock _nv057827rm writes just sessionCount for an empty list.
                put(params, 0, 0);
                status::OK
            }
            // 0x2080016d `_nv057828rm` [A]: NV2080_CTRL_CMD_GPU_GET_ENCODER_STATS (12 bytes).
            // 0x2080017b `_nv057830rm` [A]: NV2080_CTRL_CMD_GPU_GET_FBC_STATS (12 bytes).
            CMD_GPU_GET_ENCODER_STATS | CMD_GPU_GET_FBC_STATS => {
                if params.len() < 12 {
                    return status::INVALID_PARAM_STRUCT;
                }
                put(params, 0, 0);
                put(params, 4, 0);
                put(params, 8, 0);
                status::OK
            }
            // 0x20801813 `_nv057449rm` [D]: NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS (76 bytes,
            // subdevice): for every mask bit, one PEX counter read from BAR0 (counter ids
            // 1..0x20; bit 21 is the sum of the first eleven) into the matching reply field.
            // The mask is left as sent. The register reader is established for the
            // GM107..GV100 bindings only, so Kepler, unknown chips and GSP GPUs keep the
            // zero reply below; with a GSP session the control goes to GSP-RM before it
            // gets here.
            CMD_BUS_GET_PCIE_ERROR_COUNTERS if pex_counter_reader_established(entry.kind, gpu) => {
                self.engine.pex_counters(entry.gpu_id, params)
            }
            // 0x20801813 where the reader is not established (Kepler, unknown chips, GSP-RM
            // GPUs) or on an object that is not a subdevice: the zero reply, unchanged.
            CMD_BUS_GET_PCIE_ERROR_COUNTERS => {
                if params.len() < 76 {
                    return status::INVALID_PARAM_STRUCT;
                }
                for b in &mut params[4..76] {
                    *b = core::hint::black_box(0);
                }
                status::OK
            }
            // 0x20801819 `_nv057451rm`: the counters behind nvmlDeviceGetPcieThroughput.
            CMD_BUS_GET_PEX_UTIL_COUNTERS if pex_counter_reader_established(entry.kind, gpu) => {
                crate::rmapi::providers::bif::pex_util_counters(
                    |register| self.engine.read_bar0(entry.gpu_id, register),
                    params,
                )
            }
            // 0x20801819 where the reader is not established: the zero reply, unchanged.
            CMD_BUS_GET_PEX_UTIL_COUNTERS => {
                if params.len() < 32 {
                    return status::INVALID_PARAM_STRUCT;
                }
                for b in &mut params[4..32] {
                    *b = core::hint::black_box(0);
                }
                status::OK
            }
            // 0x20802087 `_nv058428rm` [A]: NV2080_CTRL_CMD_PERF_GET_VID_ENG_PERFMON_SAMPLE (12 bytes).
            CMD_PERF_GET_ENGINE_UTILIZATION if !gpu.uses_gsp_rm() => {
                crate::rmapi::nvml_ctrl::perf_video_engine_sample(gpu, params)
            }
            CMD_PERF_GET_ENGINE_UTILIZATION => {
                if params.len() < 12 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let engine = get(params, 0);
                let pct = if engine == 0 {
                    gpu.live_gpu_util_pct.min(100)
                } else {
                    0
                };
                put(params, 4, pct);
                put(params, 8, 166_667);
                status::OK
            }
            // 0x2080a080 `_nv058498rm` [A]: NV2080_CTRL_CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS (52 bytes).
            CMD_PERF_GET_CURRENT_CLOCKS_THROTTLE_REASONS => {
                let points = gpu.vbios_perf_points;
                crate::rmapi::nvml_ctrl::perf_current_clocks_throttle_reasons(points, params)
            }
            // 0x2080a097 `_nv058409rm` [A]: NV2080_CTRL_CMD_PERF_GET_UTILIZATION_V2 (1168 bytes).
            CMD_PERF_GET_UTILIZATION_V2 => {
                if params.len() < 1168 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let num_domains = get(params, 0) as usize;
                let num_clk_samples = get(params, 0x204) as usize;
                if num_domains == 0 || num_domains > 32 || num_clk_samples > 32 {
                    return status::INVALID_ARGUMENT;
                }
                // nvidia-smi 580.178.04 asks for utilization.gpu as the graphics domain of our
                // `0x20809064` reply (and for utilization.memory as 0x10): 0x1000 where the public
                // map is stock's. Stock answers it with the GPU utilization, two more words per
                // domain and its own tail [O].
                let doubled = uses_2x_clock_domains(gpu);
                let names_2x = names_2x_clock_domains(gpu);
                for i in 0..num_domains {
                    let dom = get(params, 4 + 16 * i);
                    let pct = match dom {
                        0x1 => gpu.live_gpu_util_pct.min(100),
                        0x10 => gpu.live_mem_util_pct.min(100),
                        0x1000 if names_2x => gpu.live_gpu_util_pct.min(100),
                        0x20 | 0x1000 | 0x10_0000 => 0,
                        _ => return status::INVALID_ARGUMENT,
                    };
                    put(params, 8 + 16 * i, pct);
                    if let Some((first, second)) =
                        gp100_utilization_v2_extra(dom).filter(|_| doubled)
                    {
                        put(params, 12 + 16 * i, first);
                        put(params, 16 + 16 * i, second);
                    }
                }
                if doubled {
                    put(params, 0x488, 167_000); // samplingPeriodUs
                    put(params, 0x48c, 0); // bValid
                } else {
                    // samplingPeriodUs. GM107: stock's word, offline and with the new domains only [E].
                    put(params, 0x488, if names_2x { 167_000 } else { 166_667 });
                    put(params, 0x48c, 1); // bValid
                }
                status::OK
            }
            // 0x20800513 `_nv058657rm` [A]: NV2080_CTRL_CMD_THERMAL_SYSTEM_EXECUTE_V2 (1432 bytes).
            CMD_THERMAL_SYSTEM_EXECUTE_V2 => {
                crate::rmapi::nvml_ctrl::thermal_system_execute_v2_opt(
                    gpu.known_temp_celsius(),
                    params,
                )
            }
            // 0x2080852e `_nv057638rm`: NV2080_CTRL_CMD_FAN_COOLER_GET_INFO (528 B R580 / 1432 B R620).
            ctrl_ext4::CMD_THERM_852E => crate::rmapi::nvml_ctrl::fan_cooler_get_info_with_pmu(
                gpu.live_fan_pwm_fxp16,
                gpu.live_fan_cooler_identity,
                gpu.live_fan_pmu_status,
                params,
            ),
            // 0x2080852f `_nv057639rm`: NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS (776 B R580 / 844 B R620).
            ctrl_ext2::CMD_THERM_852F => {
                let done = crate::rmapi::nvml_ctrl::fan_cooler_get_status_with_pmu(
                    gpu.live_fan_pwm_fxp16,
                    gpu.live_fan_cooler_identity,
                    gpu.live_fan_pmu_status,
                    params,
                );
                // Stock returns the status of its PMU query as it is (`_nv017936rm`).
                match gpu.live_fan_query_error {
                    Some(failed) if done == status::NOT_SUPPORTED => failed,
                    _ => done,
                }
            }
            // 0x20808530 `_nv057637rm`: NV2080_CTRL_CMD_FAN_COOLER_GET_CONTROL (912 B).
            ctrl_ext4::CMD_THERM_8530 => crate::rmapi::nvml_ctrl::fan_cooler_get_control(
                gpu.live_fan_cooler_identity,
                params,
            ),
            // 0x20808532 `_nv057644rm`: NV2080_CTRL_CMD_FAN_POLICY_GET_INFO (336 B).
            ctrl_ext4::CMD_THERM_8532 => match gpu.vbios_fan_policies {
                Some(p) => {
                    p.with_table(|t| crate::rmapi::nvml_ctrl::fan_policy_get_info(t, params))
                }
                None => crate::rmapi::nvml_ctrl::fan_policy_get_info(None, params),
            },
            // 0x2080853e `_nv057647rm`: NV2080_CTRL_CMD_FAN_TEST_GET_INFO (196 B).
            ctrl_ext4::CMD_THERM_853E if let Some(tests) = gpu.vbios_fan_tests => {
                tests.with_table(|t| crate::rmapi::nvml_ctrl::fan_test_get_info(t, params))
            }
            // The four forms of GR_GET_INFO, of the device and of the subdevice, have one table.
            CMD_GR_INFO
            | ctrl_ext6::CMD_GR_1228
            | ctrl_ext7::CMD_DEV_1104
            | ctrl_ext3::CMD_DEV_GR_1110
                if gpu.is_pre_gsp() =>
            {
                let entries = match method.id {
                    CMD_GR_INFO | ctrl_ext7::CMD_DEV_1104 => gr_info_list(params, self.nested),
                    _ => gr_info_v2_list(params),
                };
                let Some(entries) = entries else {
                    return status::INVALID_ARGUMENT;
                };
                if gpu.is_gv100() && !gpu.gv100_gr_static_info_loaded {
                    return status::INVALID_STATE;
                }
                match &gpu.gr_fs {
                    Some(fs) => fill_gr_info(gpu.arch(), fs, gpu.gr_max_clips(), entries),
                    None => status::NOT_SUPPORTED,
                }
            }
            CMD_GR_INFO => match &gpu.gr_fs {
                Some(fs) => gr_info_for_arch(gpu.arch(), fs, params, self.nested),
                None => status::NOT_SUPPORTED,
            },
            // On GV100 the live engine is published after GR load and a successful golden save.
            // Attach-time GPC/TPC masks alone do not provide the KernelGraphics static info.
            ctrl_ext3::CMD_DEV_GR_1102 if gpu.is_gv100() => gr_caps_v1(
                params,
                self.nested,
                if gpu.gv100_gr_static_info_loaded {
                    status::OK
                } else {
                    status::INVALID_STATE
                },
                &pre_gsp_gr_caps(None, false, gpu.has_quadro_graphics()),
            ),
            ctrl_ext5::CMD_DEV_GR_CAPS_V2 | CMD_GR_CAPS_V2 if gpu.is_gv100() => {
                // Device V2 (_nv022236rm) skips the copy if a prior subdevice supplied the table.
                // Subdevice V2 (_nv058160rm) requires static info even in that case.
                let populated = params[0x28] != 0;
                if (method.id == CMD_GR_CAPS_V2 || !populated) && !gpu.gv100_gr_static_info_loaded {
                    status::INVALID_STATE
                } else if populated {
                    status::OK
                } else {
                    gr_caps_v2(
                        &pre_gsp_gr_caps(None, false, gpu.has_quadro_graphics()),
                        params,
                    )
                }
            }
            // Maxwell/Pascal (580.196.07 `_nv022239rm`, `_nv022238rm`, `_nv058167rm` [A]).
            ctrl_ext3::CMD_DEV_GR_1102 | ctrl_ext5::CMD_DEV_GR_CAPS_V2 | CMD_GR_CAPS_V2
                if gpu.maxwell_pascal_chip().is_some() =>
            {
                let caps = pre_gsp_gr_caps(
                    gpu.maxwell_pascal_chip(),
                    gpu.is_vgx,
                    gpu.has_quadro_graphics(),
                );
                let ready = if gpu.gr_fs.is_some() {
                    status::OK
                } else {
                    status::NOT_SUPPORTED
                };
                if method.id == ctrl_ext3::CMD_DEV_GR_1102 {
                    gr_caps_v1(params, self.nested, ready, &caps)
                } else if ready != status::OK {
                    ready
                } else {
                    gr_caps_v2_pre_gsp(&caps, params)
                }
            }
            // Any other GPU keeps the GV100 table it answered before: byte 1 stays `0x2e` for any brand.
            CMD_GR_CAPS_V2 => match &gpu.gr_fs {
                Some(_) => gr_caps_v2(&pre_gsp_gr_caps(None, false, true), params),
                None => status::NOT_SUPPORTED,
            },
            CMD_GR_GLOBAL_SM_ORDER => match &gpu.gr_fs {
                Some(fs) if gpu.is_gv100() => gr_global_sm_order_gv100(fs, params),
                Some(fs) => gpu
                    .gr_pes
                    .filter(|_| gpu.arch()[0] == 0x130)
                    .and_then(|pes| gr_global_sm_order_pascal(&pes, params))
                    .unwrap_or_else(|| gr_global_sm_order_for_arch(gpu.arch(), fs, params)),
                None => status::NOT_SUPPORTED,
            },
            CMD_GR_SET_CTXSW_PREEMPTION_MODE
                if entry.kind == Kind::Subdevice
                    && self.engine.uses_pascal_runtime_ramfc(entry.gpu_id) =>
            {
                self.classes.channels.set_gp107_compute_preemption(
                    &mut *self.engine,
                    entry.gpu_id,
                    object.client,
                    params,
                )
            }
            CMD_GR_SET_CTXSW_PREEMPTION_MODE => {
                let compute_mode = get(params, 12);
                if compute_mode > 2 {
                    status::INVALID_ARGUMENT
                } else {
                    status::OK
                }
            }
            CMD_GPU_NAME_STRING => gpu_name_string(gpu, params),
            CMD_GPU_SHORT_NAME_STRING => {
                gpu_short_name_string_for_gpu(gpu, &gsp_short_name, params)
            }
            // The original device controls return the same table in both ABI layouts.
            ctrl_ext3::CMD_DEV_FB_1301 | CMD_FB_CAPS_V2 => {
                let caps = [0x0b, 0x01, if gpu.props.is_virtual { 0x02 } else { 0x12 }];
                let output = if method.id == CMD_FB_CAPS_V2 {
                    params
                } else {
                    let Some(table) = legacy_caps_table(params, self.nested, caps.len()) else {
                        return status::INVALID_ARGUMENT;
                    };
                    table
                };
                crate::le::idx::copy(output, &caps);
                status::OK
            }
            ctrl_ext3::CMD_DEV_FIFO_1701 => match legacy_caps_table(params, self.nested, 2) {
                Some(table) => ctrl_ext5::fifo_caps_v2(gpu.arch()[0], table),
                None => status::INVALID_ARGUMENT,
            },
            ctrl_ext5::CMD_DEV_FIFO17_1713 => ctrl_ext5::fifo_caps_v2(gpu.arch()[0], params),
            // 0x801308 [S] mem_mgr_ctrl.c `deviceCtrlCmdSetDefaultVidmemPhysicality`.
            CMD_FB_SET_DEFAULT_VIDMEM_PHYSICALITY => self.classes.set_device_vidmem_physicality(
                object.client,
                object.handle,
                get(params, 0),
            ),
            // 0x20801341 `_nv057683rm` [A]: sets MemorySystem+0x8c49 byte and returns NV_OK.
            CMD_FB_SET_MEMSYS_8C49 => status::OK,
            CMD_MC_QUERY_POWERGATING_PARAMETER | CMD_MC_SET_POWERGATING_PARAMETER => {
                powergating_parameter_list(gpu.arch()[0], params, caller.is_kernel())
            }
            // 0x2080170c `_nv058217rm` [A]: calls OBJGMMU+0x200 and returns NV_OK.
            CMD_MC_SET_GMMU_200 => status::OK,
            // 0x2080182c `_nv057466rm` -> `_nv039109rm` [A]: unconditionally returns NOT_SUPPORTED (0x56).
            CMD_BUS_SET_KBIF_PCIE_GEN => status::NOT_SUPPORTED,
            // 0x2080122a `_nv058170rm` [D]: active GPC mask at +0x10.
            CMD_GR_GPC_MASK => match &gpu.gr_fs {
                Some(fs) => {
                    put(params, 0x10, fs.gpc_mask);
                    status::OK
                }
                None => status::NOT_SUPPORTED,
            },
            // 0x20800137 `_nv057803rm` [A]: forwards to 0x2080122a and writes gpcMask at +0x0.
            CMD_GPU_GET_FERMI_GPC_INFO => match &gpu.gr_fs {
                Some(fs) => {
                    put(params, 0, fs.gpc_mask);
                    status::OK
                }
                None => status::NOT_SUPPORTED,
            },
            // 0x20800138 `_nv057805rm` [A]: forwards gpcId (+0x0) to 0x2080122b and writes tpcMask at +0x4.
            CMD_GPU_GET_FERMI_TPC_INFO => match &gpu.gr_fs {
                Some(fs) => {
                    put(params, 4, fs.tpc_mask_of_physical_gpc(get(params, 0)));
                    status::OK
                }
                None => status::NOT_SUPPORTED,
            },
            // 0x20800143 `_nv057903rm` [A]: 1 sets GPU+0x1e38=1, 2 clears it, else INVALID_ARGUMENT.
            CMD_GPU_SET_COMPUTE_PROHIBITED => match get(params, 0) {
                1 => {
                    gpu.props.byte_1e38 = true;
                    status::OK
                }
                2 => {
                    gpu.props.byte_1e38 = false;
                    status::OK
                }
                _ => status::INVALID_ARGUMENT,
            },
            // 0x20800144 `_nv057811rm` [A]: returns 1 if GPU+0x1e38 != 0 else 2.
            CMD_GPU_GET_COMPUTE_PROHIBITED => {
                put(params, 0, if gpu.props.byte_1e38 { 1 } else { 2 });
                status::OK
            }
            // 0x20800130 `_nv057895rm` [A]: sets GPU+0x1e2c compute mode rules (0..4).
            CMD_SET_COMPUTE_MODE_RULES => {
                let rules = get(params, 0);
                if rules < 4 {
                    gpu.props.compute_mode_rules = rules;
                    status::OK
                } else {
                    status::INVALID_ARGUMENT
                }
            }
            // 0x2080013c `_nv057856rm` [A]: returns NV_OK when OBJGCX (GPU+0x22c0) is present.
            CMD_GPU_QUERY_GCX_PRESENT => status::OK,
            // 0x2080014c `_nv057905rm` [A]: marks FB+0x422 if params[0] != 0, returns NV_OK.
            CMD_GPU_SET_FB_422 => status::OK,
            // 0x2080122b `_nv058182rm` [D]: per-GPC TPC mask at +0x14 for gpcId at +0x10.
            // Non-MIG path: `_nv041177rm` reads the table by physical gpcId (0x6cec97) and gives 0
            // for an id at or above the GPC count (0x6cec8d); `_nv057937rm` fills that table by
            // physical index and leaves fused slots at 0 (0x61b7d3..0x61b7f7). Always NV_OK.
            CMD_GR_TPC_MASK => match &gpu.gr_fs {
                Some(fs) => {
                    put(params, 0x14, fs.tpc_mask_of_physical_gpc(get(params, 0x10)));
                    status::OK
                }
                None => status::NOT_SUPPORTED,
            },
            CMD_GRMGR_FS_INFO => match &gpu.gr_fs {
                Some(fs) => grmgr_fs_info(fs, params),
                None => status::NOT_SUPPORTED,
            },
            // The handler clears the block and the GV100 bus object adds nothing.
            CMD_C2C_INFO | CMD_GSP_FEATURES => {
                clear(params);
                status::OK
            }
            CMD_BYTE_TABLE => byte_table(&gpu.props, params),
            CMD_PREDICATE => {
                params[0] = gpu.props.byte_541f;
                status::OK
            }
            // No entries: the flag byte, the entry count and the trailing byte are cleared.
            CMD_BINARY_API_108 => {
                params[0] = 0;
                put(params, 0x84, 0);
                params[0x3d8] = 0;
                status::OK
            }
            CMD_CLASS_LIST => match gpu.class_stage() {
                Some(stage) => class_list(gpu, stage, params),
                // The sweep ran but the display fuse was never read from the GPU.
                None => status::NOT_SUPPORTED,
            },
            0x80_0201 => match gpu.class_stage() {
                Some(stage) => {
                    // Without a list the reply is only the count.
                    let list = (quad(params, 8) != 0).then_some(&mut *self.nested);
                    match gpu.write_classes(stage, get(params, 0), list) {
                        Ok(count) => {
                            put(params, 0, count);
                            status::OK
                        }
                        Err(st) => st,
                    }
                }
                None => status::NOT_SUPPORTED,
            },
            ctrl_ext5::CMD_DEV_GR_CAPS_V2 => {
                if params.len() < 20 {
                    return status::INVALID_PARAM_STRUCT;
                }
                params[0] = 0x61;
                params[1] = 0x32;
                params[6] = 0x2e;
                params[7] = 0x36;
                params[11] = 0x71;
                params[16] = 0x75;
                status::OK
            }
            0x80_1c01 => {
                use crate::rmapi::providers::nvdec_caps;
                let r580_gsp_user = gpu.uses_gsp_rm()
                    && !caller.is_kernel()
                    && crate::rmapi::abi::current() == crate::rmapi::abi::Abi::R580
                    && self
                        .classes
                        .control_userspace_major
                        .is_none_or(|v| v == 580);
                let out = match nvdec_caps_v1_table(params, self.nested, r580_gsp_user) {
                    Ok(out) => out,
                    Err(st) => return st,
                };
                let read = |register| self.engine.read_bar0(entry.gpu_id, register);
                match nvdec_caps::table(gpu, get(params, 16), read) {
                    Ok(table) => {
                        crate::le::idx::copy(out, &table);
                        status::OK
                    }
                    Err(status) => status,
                }
            }
            0x2080_2002 => {
                // `_nv012984rm` (`NV2080_CTRL_CMD_PERF_GET_LEVEL_INFO`, 24 B): deprecated v1
                // wrapper around `0x2080_200b` (`NV2080_CTRL_CMD_PERF_GET_LEVEL_INFO_V2`).
                // Rejects `perfGetClkInfoListSize > 32` or non-zero size with null pointer,
                // then delegates to `0x2080_200b` (NOT_SUPPORTED on GV100).
                if params.len() < 24 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let list_ptr = quad(params, 8);
                let list_size = get(params, 16);
                if list_size > 32 || (list_size != 0 && list_ptr == 0) {
                    return status::INVALID_ARGUMENT;
                }
                status::NOT_SUPPORTED
            }
            // `_nv022147rm` (`NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2`, 12 B): capsTbl[8], instanceId. The answer is for
            // decoder 0, so instanceId goes back as 0; a refusal writes nothing.
            0x80_1c02 => {
                use crate::rmapi::providers::nvdec_caps;
                if params.len() < 12 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let read = |register| self.engine.read_bar0(entry.gpu_id, register);
                match nvdec_caps::table(gpu, get(params, 8), read) {
                    Ok(table) => {
                        clear(params);
                        crate::le::idx::copy(&mut params[..nvdec_caps::TABLE_BYTES], &table);
                        status::OK
                    }
                    Err(status) => status,
                }
            }
            // `_nv022246rm` -> `_nv022247rm` (`MSENC_GET_CAPS_V2`, 12 bytes): 5 capability bytes of
            // the first NVENC engine, the other 7 as sent. `_nv046437rm` makes them from a fuse and
            // the VBIOS; chips without MSENC (`GM108`/`GP108`) or with unread inputs return
            // `NOT_SUPPORTED` (stock divergence SD-194).
            ctrl_ext5::CMD_DEV_GR1B_1B02 if params.len() == 12 => msenc_get_caps_v2(gpu, params),
            CMD_MSENC_GET_CAPS => {
                let table = match msenc_caps_v1_table(params, self.nested) {
                    Ok(table) => table,
                    Err(st) => return st,
                };
                if gpu.uses_gsp_rm() {
                    // Preserve the local fallback when the GSP route is unavailable.
                    clear(table);
                    status::OK
                } else {
                    msenc_get_caps_v2(gpu, table)
                }
            }
            0x2080_016c => {
                if params.len() < 8 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let enc_type = get(params, 0);
                if enc_type == 2 {
                    return status::NOT_SUPPORTED;
                }
                if enc_type > 1 {
                    return status::INVALID_ARGUMENT;
                }
                put(params, 4, 100);
                status::OK
            }
            CMD_HOST_CAPS => host_caps(&system, &gpu.props, params),
            ctrl_ext3::CMD_DEV_HOST_1401 => {
                match legacy_caps_table(params, self.nested, kernel_bus::HOST_CAPS_BYTES) {
                    Some(table) => host_caps(&system, &gpu.props, table),
                    None => status::INVALID_ARGUMENT,
                }
            }
            CMD_ENGINES | ctrl_ext3::CMD_GPU_0123 => {
                let stage = gpu.engine_stage();
                let arch = gpu.arch();
                // The handler takes the GPU's device lock itself (`_nv054100rm`), which
                // fails for a GPU that gpumgrGetGpu no longer returns.
                if self.gpus.instance_of(entry.gpu_id).is_none() {
                    return status::INVALID_DEVICE;
                }
                match stage {
                    Some(stage) if method.id == CMD_ENGINES => {
                        kernel_ce::engines_for_arch(arch, stage, params)
                    }
                    // Stock asks the V2 handler for the list.
                    Some(stage) => {
                        let types = kernel_ce::engine_types(arch, stage);
                        kernel_ce::engines_v1(types, params, self.nested)
                    }
                    // The copy-engine registers were never read from the GPU.
                    None => status::NOT_SUPPORTED,
                }
            }
            // With GSP-RM, stock sends this control to it and returns its status.
            ctrl_ext6::CMD_PERF20_205A if gpu.uses_gsp_rm() => status::NOT_SUPPORTED,
            ctrl_ext6::CMD_PERF20_205A => ctrl_ext6::perf_205a(params, gpu.props.on_battery),
            ctrl_ext6::CMD_PERF20_205B if !gpu.uses_gsp_rm() => {
                let status =
                    ctrl_ext6::dispatch(method.id, params).unwrap_or(status::NOT_SUPPORTED);
                if status == status::OK {
                    gpu.props.on_battery = get(params, 0) == 1;
                }
                status
            }
            ctrl_ext6::CMD_GR_120F if matches!(gpu.arch()[0], 0x110 | 0x120 | 0x130 | 0x140) => {
                gr_sm_to_gpc_tpc(gpu, params)
            }
            // `_nv057670rm`: LTC mask and count, slice mask and count of partition `params[0]`.
            ctrl_ext6::CMD_FB_1328
                if params.len() >= 20 && matches!(gpu.arch()[0], 0x110 | 0x120 | 0x130 | 0x140) =>
            {
                let [ltcs, slices] = match (gpu.arch()[0], gpu.l2_layout) {
                    // GM107 and GM108: constants for every index (`_nv044755rm`, `_nv044746rm`).
                    (0x110, _) => [1, 0],
                    (_, Some(layout)) => layout.partition(params[0]),
                    // Registers not read: stock divergence SD-122.
                    (_, None) => return status::NOT_SUPPORTED,
                };
                put(params, 4, ltcs);
                put(params, 8, ltcs.count_ones());
                put(params, 12, slices);
                put(params, 16, slices.count_ones());
                status::OK
            }
            ctrl_ext6::CMD_FB_1346
                if params.len() >= 8 && matches!(gpu.arch()[0], 0x110 | 0x120 | 0x130 | 0x140) =>
            {
                // A count that stock refuses gets its own answer from `fs_info`.
                let queries = matches!(get(params, 0) as u16, 1..=0x78);
                if queries && gpu.arch()[0] != 0x110 && gpu.l2_layout.is_none() {
                    return status::NOT_SUPPORTED;
                }
                super::l2_layout::fs_info(gpu.is_gv100(), gpu.l2_layout.as_ref(), params)
            }
            // R580 subdeviceCtrlCmdGpuGetEngineClasslist_IMPL calls gpuGetClassList for
            // one descriptor. Use the CPU-RM database and the already staged nested buffer.
            ctrl_ext3::CMD_GPU_0124
                if let Some(records) =
                    gpu.ada_engine_classes(entry.gpu_id, self.engine, get(params, 0)) =>
            {
                let list = (quad(params, 8) != 0).then_some(&mut *self.nested);
                match class_db::write_class_list(records, get(params, 4), list) {
                    Ok(count) => {
                        put(params, 4, count);
                        status::OK
                    }
                    Err(status) => status,
                }
            }
            // TU102 uses the same descriptor walk with architecture-mapped class IDs.
            ctrl_ext3::CMD_GPU_0124
                if gpu.arch()[0] < 0x160
                    || gpu.tu102_class_engine(get(params, 0), |row| {
                        self.engine.r580_class_engine_kept(entry.gpu_id, row)
                    }) =>
            {
                // A kernel caller can send a count without a list here: the reply is the count.
                let (capacity, list) = (get(params, 4), quad(params, 8));
                let Some(descriptor) = kernel_ce::engine_descriptor(get(params, 0)) else {
                    return status::INVALID_ARGUMENT;
                };
                // The GSP engine filter above already checked the live instance.
                let stage = if gpu.uses_gsp_rm() {
                    Stage::Constructed
                } else if let Some(stage) = gpu.engine_stage() {
                    stage
                } else {
                    return status::NOT_SUPPORTED;
                };
                let list = (list != 0).then_some(&mut *self.nested);
                match class_db::engine_class_list_for_arch(
                    gpu.arch(),
                    stage,
                    descriptor,
                    capacity,
                    list,
                ) {
                    Ok(count) => {
                        put(params, 4, count);
                        status::OK
                    }
                    Err(status) => status,
                }
            }
            vaspace::CMD_VA_CAPS => self.va_caps(&entry, params),
            vaspace::CMD_P2P_REGISTER_VA_SPACE | vaspace::CMD_P2P_UNREGISTER_VA_SPACE => {
                let exists = self.classes.find(object.client, get(params, 0)).is_some();
                let Some(p2p) = self.classes.p2p_mut(object.client, object.handle) else {
                    return status::INVALID_STATE;
                };
                if method.id == vaspace::CMD_P2P_REGISTER_VA_SPACE {
                    p2p.register(params, exists)
                } else {
                    p2p.unregister(params)
                }
            }
            CMD_PCIE_GPU_ATOMICS => bif::supported_gpu_atomics(&gpu.props.atomics, params),
            // `_nv058615rm` (`NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO`, 4 bytes; `subdeviceCtrlCmdRcGetWatchdogInfo_IMPL`,
            // 620.85.02 `kernel_watchdog_ctrl.c:30-75`): KernelRc +0x148 bit 0 (initialized) -> INITIALIZED (4), bit 1
            // -> DISABLED (1), RUNNING (2) when initialized and not disabled. nvdriver runs no watchdog channel and
            // never sets bit 0, so it reports neither INITIALIZED nor RUNNING (stock divergence SD-196).
            CMD_RC_GET_WATCHDOG_INFO => {
                let out =
                    crate::gpu::rc_recovery::rc_watchdog_status(gpu.props.watchdog.flags, true);
                put(params, 0, out);
                status::OK
            }
            // `_nv057815rm` (`0x20800142`, 4 bytes): returns `*(u32 *)(gpu + 0xca4)` (GPU ID).
            CMD_GPU_GET_ID => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, entry.gpu_id);
                status::OK
            }
            // `_nv057841rm` (`0x20800118`, 4 bytes): `1 << (subdevice_instance & 0x1f)`.
            CMD_GPU_GET_SUBDEVICE_MASK => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 1);
                status::OK
            }
            // `_nv057880rm` (`0x20800128`, 4 bytes): `1` when compute-mode refcount < 1, else `2`.
            CMD_GPU_GET_COMPUTE_MODE_RESERVATION_STATE => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(
                    params,
                    0,
                    if gpu.props.compute_reservation == 0 {
                        1
                    } else {
                        2
                    },
                );
                status::OK
            }
            // On a GPU with GSP-RM the list is GSP-RM's. A read that gets here was not sent to it, so the list is
            // not known: an error, never an empty list.
            CMD_RC_GET_ERROR_COUNT | CMD_RC_GET_ERROR_V2 if gpu.uses_gsp_rm() => {
                status::INVALID_STATE
            }
            // `_nv058613rm` (4 bytes): `errorCount`, the number of RC errors RM has in its error list.
            // nvdriver prints an Xid and keeps no such list, so it answers 0, as stock does before the
            // first error (stock divergence SD-118).
            CMD_RC_GET_ERROR_COUNT => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                crate::le::idx::put_u32(params, 0, 0);
                status::OK
            }
            // `_nv058614rm` -> `_nv042157rm` (0x2008 bytes: `whichBuffer`, `outputRecordSize`,
            // `recordBuffer`): no record behind `whichBuffer` is OK with `outputRecordSize` 0, and
            // `recordBuffer` is not written.
            CMD_RC_GET_ERROR_V2 => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                crate::le::idx::put_u32(params, 4, 0);
                status::OK
            }
            // `_nv022214rm` (`0x00800287`, 4 bytes): validates 0 (enable) or 1 (disable), else 0x1f.
            CMD_GPU_MODIFY_SW_STATE_PERSISTENCE => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                match get(params, 0) {
                    0 => {
                        gpu.props.sw_state_persistence = true;
                        status::OK
                    }
                    1 => {
                        gpu.props.sw_state_persistence = false;
                        status::OK
                    }
                    _ => status::INVALID_ARGUMENT,
                }
            }
            // `_nv022215rm` (`0x00800288`, 4 bytes): returns `(gpu+0x91b == 0)` (0=enabled, 1=disabled).
            CMD_GPU_QUERY_SW_STATE_PERSISTENCE => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, u32::from(!gpu.props.sw_state_persistence));
                status::OK
            }
            // `_nv057612rm` (2 bytes: `bTpcRepairPending`, `bChannelRepairPending`): NOT_SUPPORTED on a
            // GPU without an InfoROM. With one, both are FALSE on GM107 to GV100: the InfoROM start
            // (`_nv037147rm`) clears them, and the methods that find or mark a repair do nothing on
            // these chips. On a GSP-RM GPU only GSP-RM knows the answer.
            CMD_ECC_GET_REPAIR_STATUS => {
                if params.len() < 2 {
                    return NvStatus(0x3a);
                }
                let has_inforom = gpu.flash_inforom().is_some() || gpu.props.inforom_valid;
                if gpu.uses_gsp_rm() || !has_inforom {
                    return status::NOT_SUPPORTED;
                }
                clear(params);
                status::OK
            }
            // `_nv057812rm` (`0x20800189`, 4 bytes): reads global `_nv029075rm+0x15c` (0 on non-fabric GV100).
            CMD_GPU_GET_FABRIC_STATE => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                status::OK
            }
            // `_nv057906rm` (`0x20800183`, 4 bytes): GV100 has no MIG (`gpu+0x92d == 0`) -> NOT_SUPPORTED.
            CMD_GPU_SET_MIG_MODE => status::NOT_SUPPORTED,
            // `_nv057853rm` (`0x20800190`, 1 byte): bare-metal GV100 (`_nv060459rm == 0`) -> NOT_SUPPORTED.
            CMD_GPU_SET_VGPU_BAR1_P2P => status::NOT_SUPPORTED,
            // `_nv057852rm` (`0x20800192`, 4 bytes): bare-metal GV100 (`_nv060459rm == 0`) -> INVALID_STATE (0x3b).
            CMD_GPU_SET_VGPU_BAR1_MODE => status::INVALID_STATE,
            // `_nv058506rm` (`0x2080206e`, 12 bytes): domain `0..=4` -> writes `params[4..8] = 0`, else INVALID_ARGUMENT.
            CMD_PERF_GET_PERF_DECREASE_INFO => {
                if params.len() < 12 {
                    return NvStatus(0x3a);
                }
                if get(params, 0) > 4 {
                    return status::INVALID_ARGUMENT;
                }
                put(params, 4, 0);
                status::OK
            }
            // `_nv058404rm` (`0x2080a005`, 8 bytes): `*param = 0`, `param[1] = 2 - (perf+0x881c8 == 0)`.
            CMD_PERF_GET_ACTIVE_CLOCKING => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                put(
                    params,
                    4,
                    if gpu.props.perf_boost_count == 0 {
                        1
                    } else {
                        2
                    },
                );
                status::OK
            }
            // `_nv058530rm` (`0x2080a006`, 8 bytes) -> `_nv050361rm`: `param[1] == 1` releases, `2` acquires, else 0x1f.
            CMD_PERF_SET_ACTIVE_CLOCKING => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                match get(params, 4) {
                    1 => {
                        gpu.props.perf_boost_count = gpu.props.perf_boost_count.saturating_sub(1);
                        status::OK
                    }
                    2 => {
                        gpu.props.perf_boost_count = gpu.props.perf_boost_count.saturating_add(1);
                        status::OK
                    }
                    _ => status::INVALID_ARGUMENT,
                }
            }
            // `_nv058553rm` (`0x2080a00e`, 8 bytes) -> `_nv051049rm`: clears byte[4] when `(param[0] & 1) == 0`;
            // GV100 `perf+0x8e5f0 == 0` -> NOT_SUPPORTED.
            CMD_PERF_SET_AUX_POWER_STATE => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                if (get(params, 0) & 1) == 0 {
                    params[4] = 0;
                }
                status::NOT_SUPPORTED
            }
            // `_nv058552rm` (`0x2080a00f`, 8 bytes): clears `param[0]` and `byte[5]`; GV100 `perf+0x8e5f0 == 0` -> NOT_SUPPORTED.
            CMD_PERF_GET_AUX_POWER_STATE => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                params[5] = 0;
                status::NOT_SUPPORTED
            }
            // `0x20801234` (8 bytes): `numTpcs` of `gpcId`, the number of its TPCs and not their mask
            // (`subdeviceCtrlCmdKGrGetNumTpcsForGpc_IMPL`, 580.178.04 `kernel_graphics.c`).
            CMD_GR_NUM_TPCS_FOR_GPC => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let Some(fs) = gpu.gr_fs_or_gsp_layout() else {
                    return status::NOT_SUPPORTED;
                };
                let gpc_id = get(params, 0) as usize;
                if gpc_id >= fs.gpc_mask.count_ones() as usize || gpc_id >= fs.tpc_masks.len() {
                    return status::INVALID_ARGUMENT;
                }
                put(params, 4, fs.tpc_masks[gpc_id].count_ones());
                status::OK
            }
            // `_nv058185rm` (`0x20801237`, 8 bytes) & `_nv057807rm` (`0x20800139`, 8 bytes, forwards to `0x20801237`):
            // per-GPC PES/ZCULL info (`gpc_id < popcount(gpc_mask)` -> `0x7` on GV100 3 PES/GPC).
            CMD_GR_PES_MASK | CMD_GPU_GET_FERMI_ZCULL_INFO => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let Some(fs) = gpu.gr_fs_or_gsp_layout() else {
                    return status::NOT_SUPPORTED;
                };
                let gpc_id = get(params, 0) as usize;
                if gpc_id >= fs.gpc_mask.count_ones() as usize {
                    return status::INVALID_ARGUMENT;
                }
                put(params, 4, 0x7);
                status::OK
            }
            // `_nv058344rm` (`0x2080300c`, 8 bytes): validates `link_id = params[0] < 6` on GV100.
            CMD_NVLINK_SET_LINK_POWER => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                if params[0] >= 6 {
                    return status::INVALID_ARGUMENT;
                }
                status::OK
            }
            // `_nv058284rm` (`0x2080300e`, 8 bytes): validates `link_id = get(0) < 6`, writes 0 (active L0).
            CMD_NVLINK_GET_LINK_POWER => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                if get(params, 0) >= 6 {
                    return status::INVALID_ARGUMENT;
                }
                put(params, 4, 0);
                status::OK
            }
            // `_nv058342rm` (`0x20803023`, 8 bytes): validates `link_id < 6` (else 0x1f), `params[4] <= 6` (else 0x56).
            CMD_NVLINK_SET_POWER_STATE => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                if get(params, 0) >= 6 {
                    return status::INVALID_ARGUMENT;
                }
                if params[4] > 6 {
                    return status::NOT_SUPPORTED;
                }
                status::OK
            }
            // `_nv058271rm` (`0x2080303a`, 0 bytes): NVLink link sync/clear.
            CMD_NVLINK_SYNC_LINKS => status::OK,
            // `_nv058629rm` (`0x20802211`, 8 bytes): validates `param[0] < 2 && param[1] < 2`, stores `rc+0x128`/`+0x129`.
            CMD_RC_SET_CLEAN_ERROR_HISTORY => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let a = get(params, 0);
                let b = get(params, 4);
                if a >= 2 || b >= 2 {
                    return status::INVALID_ARGUMENT;
                }
                gpu.props.rc_clean_err_hist = [a as u8, b as u8];
                status::OK
            }
            // `_nv057761rm` (`0x20802212`, 8 bytes): reads `rc+0x128` -> `param[0]`, `rc+0x129` -> `param[1]`.
            CMD_RC_GET_CLEAN_ERROR_HISTORY => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 0, u32::from(gpu.props.rc_clean_err_hist[0] != 0));
                put(params, 4, u32::from(gpu.props.rc_clean_err_hist[1] != 0));
                status::OK
            }
            // `0x208001ab` `_nv057840rm` -> GPU+0x1b0 `_nv030900rm` -> GPU+0x188: GM107..GM206
            // bind `_nv030689rm`, which returns NV_ERR_NOT_SUPPORTED (0x56), while GP100 and
            // later bind `_nv030690rm`, which returns OK with the low bit of the
            // GPU+0x170[0x1e] read as the status [D].
            ctrl_ext2::CMD_GPU_01AB if physical_chip_index_between(gpu, 0x18, 0x1c) => {
                status::NOT_SUPPORTED
            }
            // `0x20800160` `_nv057849rm` -> MemorySystem+0xc90: GM107..GM204 bind
            // `_nv045153rm`, which returns NV_ERR_NOT_SUPPORTED (0x56), while GM206 and later
            // bind `_nv045155rm`, which copies MemorySystem+0x8be8/+0x8bf0 (the VPR base and
            // limit) [D].
            ctrl_ext2::CMD_GPU_0160 if physical_chip_index_between(gpu, 0x18, 0x1b) => {
                status::NOT_SUPPORTED
            }
            // `0x2080016b` `_nv057850rm`: query type 0 goes to MemorySystem+0xc90, type 1 to
            // +0xca0, and any other type returns 0x56. On GM107..GM204 both slots bind a
            // refusing function (`_nv045153rm`, `_nv044832rm`), so every type answers
            // 0x56 [D]. GM206 and later bind real functions at both slots and keep the
            // replies below.
            ctrl_ext5::CMD_GPU_016B if physical_chip_index_between(gpu, 0x18, 0x1b) => {
                status::NOT_SUPPORTED
            }
            // `_nv057774rm` (`0x20808163`, 4 bytes): resource lock acquire (`0=>8` or unlimited
            // when `unlock_nvenc_sessions` is enabled, `1=>2`, `2=>1`, else 0x69).
            _ => self.subdevice_control_tail(object, &entry, method.id, params),
        }
    }
}

impl<const N: usize, A: RmAlloc> Bound<'_, N, A> {
    #[inline(never)]
    fn subdevice_control_tail(
        &mut self,
        object: &ObjectRef,
        entry: &Entry,
        method_id: u32,
        params: &mut [u8],
    ) -> NvStatus {
        let Some(gpu) = self.gpus.facts_mut(entry.gpu_id) else {
            if method_id == ctrl_ext5::CMD_GPU_0188 {
                return max_supported_page_size_control(params, 0);
            }
            return super::dispatch_extended(method_id, params).unwrap_or(status::NOT_SUPPORTED);
        };
        match method_id {
            // `_nv057824rm` (`0x20800188`, u64): maximum GMMU page size exposed by the GPU.
            ctrl_ext5::CMD_GPU_0188 => {
                max_supported_page_size_control(params, gpu.max_supported_page_size())
            }
            ctrl_ext6::CMD_FIFO_1109 if gpu.maxwell_pascal_chip().is_some() || gpu.is_gv100() => {
                let channels = self.engine.kernel_ids(entry.gpu_id).channels;
                ctrl_ext6::fifo_info(params, &|index| gpu.fifo_info_value(index, channels))
            }
            // `_nv057760rm`: channel ids of the GPU, then the group ids in use. Without channel ids
            // (no running engine) it gives 0xffffffff and 0.
            ctrl_ext7::CMD_SUBDEV_1108 if gpu.maxwell_pascal_chip().is_some() || gpu.is_gv100() => {
                let kernel = self.engine.kernel_ids(entry.gpu_id);
                let in_use =
                    self.classes
                        .channels
                        .group_ids_in_use(entry.gpu_id, &kernel, &*self.engine);
                put(
                    params,
                    0,
                    if kernel.channels == 0 {
                        u32::MAX
                    } else {
                        kernel.channels
                    },
                );
                put(params, 4, in_use);
                status::OK
            }
            // `_nv057663rm`: without a region the fixed answer stays, no region and NOT_SUPPORTED.
            ctrl_ext3::CMD_FB_1320 => match gpu.fb_region() {
                Some((heap, ltcs)) => ctrl_ext3::one_fb_region(params, heap.base, heap.last, ltcs),
                None => {
                    super::dispatch_extended(method_id, params).unwrap_or(status::NOT_SUPPORTED)
                }
            },
            // `_nv057526rm`: the clock steps behind `nvidia-smi -q -d SUPPORTED_CLOCKS`.
            ctrl_ext7::CMD_SUBDEV_901A if gpu.is_gv100() => {
                super::gv100_clock_steps::reply(gpu.vbios_clocks, params)
            }
            ctrl_ext7::CMD_SUBDEV_901A if is_gp100_recorded_board(gpu) => {
                super::gv100_clock_steps::reply_p100(params)
            }
            ctrl_ext7::CMD_SUBDEV_901A
                if gpu.tesla_clocks().is_some_and(|c| c.clock_steps_read) =>
            {
                match gpu.tesla_clocks() {
                    Some(clocks) => super::gv100_clock_steps::reply_tesla(clocks, params),
                    None => status::NOT_SUPPORTED,
                }
            }
            // `nvidia-smi -ac`: nothing here applies such a clock (stock divergence SD-158).
            ctrl_ext2::CMD_PERF_E0_E0A6 if gpu.is_gv100() || is_gp100_recorded_board(gpu) => {
                status::NOT_SUPPORTED
            }
            // `_nv058407rm` (`0x2080a034`, 20 bytes): the VBIOS PERF TEST SPEC record.
            ctrl_ext::CMD_PERF_GET_INFO_A034 => {
                ctrl_ext::perf_get_info_a034(params, gpu.perf_test_spec.as_ref())
            }
            // `_nv058104rm` (`0x20800a45`, no parameters): whether Perf has a virtual P-state.
            ctrl_ext::CMD_INTERNAL_PERF_CHECK_1FF8 => match gpu.vbios_has_vpstates {
                Some(true) => status::OK,
                Some(false) => status::NOT_SUPPORTED,
                None => {
                    super::dispatch_extended(method_id, params).unwrap_or(status::NOT_SUPPORTED)
                }
            },
            // `_nv057392rm` (`0x2080880a`, 624 bytes): the VBIOS load record this GPU keeps.
            ctrl_ext::CMD_BIOS_GET_TABLE_880A => match gpu.vbios_load_record.as_ref() {
                Some(record) => record.reply(params),
                None => {
                    super::dispatch_extended(method_id, params).unwrap_or(status::NOT_SUPPORTED)
                }
            },
            // `_nv057886rm` (`0x20808163`, 4 bytes) / `_nv057887rm` (`0x20808164`, 4 bytes):
            // resource lock acquire/release (`kind <= 2`, else 0x1f).
            CMD_GPU_ACQUIRE_RESOURCE_LOCK => resource_lock_control(
                gpu,
                self.classes.find_mut(object.client, object.handle),
                params,
                true,
            ),
            CMD_GPU_RELEASE_RESOURCE_LOCK => resource_lock_control(
                gpu,
                self.classes.find_mut(object.client, object.handle),
                params,
                false,
            ),
            // `_nv057857rm` (`0x20808165`, 1 byte): `params[0] = *(u8*)(gpu + 0x6d65)` (0 on GV100).
            CMD_GPU_GET_BYTE_6D65 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058621rm` (`0x208081ea`, 4 bytes): bare-metal GV100 (`gpu+0xe00 == 0`) -> 1, virtual -> 0.
            CMD_GPU_GET_VIRT_BAREMETAL_MODE => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, if gpu.props.is_virtual { 0 } else { 1 });
                status::OK
            }
            // `_nv057851rm` (`0x20800167`, 0 bytes): returns OK unconditionally.
            CMD_GPU_NOOP_0167 => status::OK,
            // `_nv057839rm` (`0x208001b2`, 4 bytes): if `gpu+0x915 != 0` (initialized live GPU),
            // calls `_nv030684rm` -> `*params = *(gpu+0x9c8)` (0 = RECOVERY_ACTION_NONE), returns OK;
            // otherwise returns `0xf` (`GPU_IS_LOST`).
            CMD_GPU_QUERY_STATE_01B2 => {
                if !gpu.gpu_initialized {
                    return NvStatus(0xf);
                }
                if params.len() < 4 {
                    return status::INVALID_PARAM_STRUCT;
                }
                put(params, 0, 0);
                status::OK
            }
            // `_nv058703rm` (`0x208001e4`, 1 byte): returns NOT_SUPPORTED unconditionally.
            CMD_GPU_UNSUPPORTED_01E4 => status::NOT_SUPPORTED,
            // `_nv058661rm` (`0x20800403`, 8 bytes, u64 time_nsec @ +0):
            // `subdeviceCtrlCmdTimerGetTime_IMPL` -> `tmrGetCurrentTime` -> `tmrGetTimeEx_GM107`
            // (`_nv059597rm`): TIME_1, a stable TIME_0, TIME_1 again; PTIMER counts nanoseconds.
            // Stock CPU-RM runs it on the host even on a GSP system (flags 0x10118 have no
            // ROUTE_TO_PHYSICAL), so the live PTIMER is the answer, read per call.
            // Any length but 8 is INVALID_ARGUMENT, as in `_rmapiRmControl`.
            ctrl_ext7::CMD_SUBDEV_0403 => {
                if params.len() != 8 {
                    return status::INVALID_ARGUMENT;
                }
                match self.engine.read_ptimer_checked(entry.gpu_id) {
                    Ok(time) => {
                        put(params, 0, time as u32);
                        put(params, 4, (time >> 32) as u32);
                        status::OK
                    }
                    Err(st) => {
                        // stock divergence SD-71: stock answers OK with ~0 or 0 here.
                        put(params, 0, u32::MAX);
                        put(params, 4, u32::MAX);
                        st
                    }
                }
            }
            // `_nv057440rm` (`0x20801817`, 12 bytes): `params[0] = *(bif+0x965)` (0), `params[1] = *(chipset+0x65)` (0).
            CMD_BUS_GET_BIF_CHIPSET_FLAGS => {
                if params.len() < 2 {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                params[1] = 0;
                status::OK
            }
            // `_nv058340rm` (`0x20803086`, 1 byte): non-MIG GV100 (`_nv041840rm == 0`) -> NOT_SUPPORTED.
            CMD_NVLINK_SET_MIG_FABRIC => status::NOT_SUPPORTED,
            // `_nv058273rm` (`0x20803087`, 1 byte): `params[0] = *(nvlink+0x1660)` (0 on GV100).
            CMD_NVLINK_GET_BYTE_1660 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058372rm` (`0x2080a02a`, 1 byte): `params[0] = *(perf+0x88221)` (0 on GV100).
            CMD_PERF_GET_BYTE_88221 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058373rm` (`0x2080a02b`, 1 byte): `params[0] = *(perf+0x88222)` (0 on GV100).
            CMD_PERF_GET_BYTE_88222 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058539rm` (`0x2080a02f`, 1 byte): `params[0] = *(perf+0x353)`
            // (`SLI_GPU_BOOST_SYNC`, set to 1 by `_nv005850rm` on discrete Maxwell/Pascal/GV100).
            CMD_PERF_GET_BYTE_353 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                let [architecture, implementation, _] = gpu.arch();
                params[0] = ctrl_ext::perf_sli_gpu_boost_sync_default(architecture, implementation);
                status::OK
            }
            // `_nv058385rm` (`0x2080a030`, 4 bytes): `param[0] = (*(perf+0x337) != 0)`.
            CMD_PERF_GET_FLAG_337 => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                put(params, 0, u32::from(gpu.props.perf_flag_337));
                status::OK
            }
            // `_nv058522rm` (`0x2080a031`, 8 bytes): validates `param[1] <= 1`, returns previous
            // `perf+0x337` in bit 0 of `param[0]` (preserving bits 31:1), stores `param[1] != 0`.
            CMD_PERF_SET_FLAG_337 => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                let next = get(params, 4);
                if (next & !1u32) != 0 {
                    return status::INVALID_ARGUMENT;
                }
                let prev = get(params, 0);
                let out0 = if gpu.props.perf_flag_337 {
                    prev | 1
                } else {
                    prev & !1
                };
                put(params, 0, out0);
                gpu.props.perf_flag_337 = next != 0;
                status::OK
            }
            // `_nv058292rm` (`0x20803041`, 8 bytes): GV100 `knvlink+0x815 == 0` -> NOT_SUPPORTED.
            CMD_NVLINK_GET_BYTE_30540 => status::NOT_SUPPORTED,
            // `_nv058525rm` (`0x2080a08d`, 8 B) & `_nv058391rm` (`0x2080a08e`, 1 B): GV100 `perf+0x357 == 0` -> NOT_SUPPORTED.
            CMD_PERF_SET_357 | CMD_PERF_GET_357_BYTE => status::NOT_SUPPORTED,
            // `_nv058543rm` (`0x2080a0a0`, 8 bytes): `param[0] = *(perf+0x1b98)`, `param[1] = *(perf+0x1b9c)` (0, 0).
            CMD_PERF_GET_WORDS_1B98 => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                put(params, 4, 0);
                status::OK
            }
            // `_nv058378rm` (`0x2080a0ba`, 1 byte): returns OK unconditionally.
            CMD_PERF_NOOP_A0BA => status::OK,
            // `_nv058376rm` (`0x2080a0bb`, 1 byte): `params[0] = *(*(clk+0x14b8)+0x179)` (0 on GV100).
            CMD_PERF_GET_CLK_BYTE_179 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058500rm` (`0x2080a0f4`, 6 bytes): GV100 `perf+0x88226 == 0` -> sets `params[0]=0`,
            // `params[2..6] = [0xff, 0, 0xff, 0]` and returns NOT_SUPPORTED.
            CMD_PERF_GET_BYTE_88226 => {
                if params.len() < 6 {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                params[2] = 0xff;
                params[3] = 0;
                params[4] = 0xff;
                params[5] = 0;
                status::NOT_SUPPORTED
            }
            // `_nv058680rm` (`0x20804002`, 4 B) & `_nv058667rm` (`0x20804008`, 4 B): unconditional NOT_SUPPORTED.
            CMD_VGPU_UNSUPPORTED_4002 | CMD_VGPU_UNSUPPORTED_4008 => status::NOT_SUPPORTED,
            // `_nv058374rm` (`0x2080a03a`, 1 byte): GV100 `perf+0x88223 == 0` -> NOT_SUPPORTED.
            CMD_PERF_SET_BYTE_88223 => status::NOT_SUPPORTED,
            // `_nv058507rm` (`0x2080a06c`, 1 byte): `params[0] = *(perf+0x8da2c)` (0 on GV100).
            CMD_PERF_GET_BYTE_8DA2C => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv057533rm` (`0x20809065`, 4 bytes): validates `param[0] != 0`, else 0x1f.
            CMD_CLK_SET_PUBLIC_DOMAIN_65 => {
                if params.len() < 4 {
                    return NvStatus(0x3a);
                }
                if get(params, 0) == 0 {
                    return status::INVALID_ARGUMENT;
                }
                status::OK
            }
            // `_nv058343rm` (`0x20803092`, 1 byte): stores `params[0]` into `knvlink+0x30678`, returns OK.
            CMD_NVLINK_SET_BYTE_30678 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                status::OK
            }
            // `_nv057551rm` (`0x20809038`, 4 B) & `_nv057575rm` (`0x20809039`, 4 B): GV100 `clk+0x7f6 == 0` -> NOT_SUPPORTED.
            CMD_CLK_GET_FLAG_7F6 | CMD_CLK_SET_FLAG_7F6 => status::NOT_SUPPORTED,
            // `_nv058516rm` (`0x2080a053`, 8 B), `_nv058439rm` (`0x2080a06f`, 4 B),
            // `_nv058380rm` (`0x2080a074`, 1 B), `_nv058529rm` (`0x2080a085`, 1 B),
            // `_nv058361rm` (`0x2080a08c`, 4 B): feature-gated on GV100 -> NOT_SUPPORTED.
            CMD_PERF_SET_FLAG_340
            | CMD_PERF_GET_FLAG_378
            | CMD_PERF_SET_FLAG_881F0
            | CMD_PERF_SET_BYTE_8F208
            | CMD_PERF_QUERY_357 => status::NOT_SUPPORTED,
            // `_nv058382rm` (`0x2080a054`, 8 bytes): GV100 `perf+0x33b == 0` -> `param[1] = 1`, OK.
            CMD_PERF_GET_FLAG_33B => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 4, 1);
                status::OK
            }
            // `_nv058551rm` (`0x2080a05e`, 8 bytes): `param[0] = *(perf+0x88210)`, `param[1] = sum` (0, 0).
            // `_nv058423rm` (`0x2080a063`, 8 bytes): `param[0] = 0`, `param[1] = *(perf+0x1b70)` (0).
            CMD_PERF_GET_COUNTERS_88210 | CMD_PERF_GET_WORD_1B70 => {
                if params.len() < 8 {
                    return NvStatus(0x3a);
                }
                put(params, 0, 0);
                put(params, 4, 0);
                status::OK
            }
            // `_nv058440rm` (`0x2080a06e`, 1 byte): `params[0] = *(perf+0x378)` (0 on GV100).
            CMD_PERF_GET_BYTE_378 => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv022211rm` (`0x0080028e`, 1 byte): `params[0] = *(u8*)(gpu + 0x541d)`, `bIsVgx`.
            CMD_GPU_GET_BYTE_541D => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = u8::from(gpu.is_vgx);
                status::OK
            }
            // `_nv022199rm` -> `_nv022200rm` (4 bytes): `NV0080_CTRL_CMD_GPU_GET_BRAND_CAPS`.
            ctrl_ext5::CMD_DEV_GPU_0294 if params.len() >= 4 => {
                put(params, 0, gpu.brand_caps);
                status::OK
            }
            // `_nv022208rm` -> `_nv030737rm` (`0x0080028c`, 12 bytes):
            // `NV0080_CTRL_CMD_GPU_GET_SPARSE_TEXTURE_COMPUTE_MODE`.
            ctrl_ext::CMD_DEV_GPU_GET_VIRTUALIZATION_SWITCH => {
                let [architecture, implementation, _] = gpu.arch();
                ctrl_ext::dev_gpu_get_sparse_texture_compute_mode(
                    params,
                    architecture,
                    implementation,
                    gpu.vram_total_bytes,
                )
            }
            // `_nv022162rm` (`0x0080180d`, 12 bytes): the OBJDMA flags `_nv005860rm` sets for
            // the chip index.
            ctrl_ext::CMD_DEV_DMA_GET_CAPS => ctrl_ext::dev_dma_get_caps(
                params,
                ctrl_ext::dma_caps(
                    gpu.maxwell_pascal_chip_index()
                        .unwrap_or(ctrl_ext::DMA_CAPS_DEFAULT_CHIP_INDEX),
                ),
            ),
            // `_nv022221rm` (`0x00800290`, 0 bytes): no display engine on headless GV100 -> OK.
            CMD_GPU_SYNC_DISPLAY_OWNER => status::OK,
            // `_nv022210rm` (`0x00800298`, 8 bytes): non-MIG GV100 writes `params[0] = *(u8*)(gpu+0x96a)` (0).
            CMD_GPU_GET_BYTE_96A => {
                if params.is_empty() {
                    return NvStatus(0x3a);
                }
                params[0] = 0;
                status::OK
            }
            // `_nv058618rm` (`0x20802207`, 0 bytes): resets RC recovery counter and returns OK.
            CMD_RC_RESET_COUNTER => status::OK,
            CMD_RC_ENABLE_WATCHDOG
            | CMD_RC_DISABLE_WATCHDOG
            | CMD_RC_RELEASE_WATCHDOG_REQUESTS
            | CMD_RC_SOFT_DISABLE_WATCHDOG => {
                let operation = match method_id {
                    CMD_RC_ENABLE_WATCHDOG => kernel_rc::OP_ENABLE,
                    CMD_RC_DISABLE_WATCHDOG => kernel_rc::OP_DISABLE,
                    CMD_RC_SOFT_DISABLE_WATCHDOG => kernel_rc::OP_SOFT_DISABLE,
                    _ => kernel_rc::OP_RELEASE,
                };
                let mut requests = entry.watchdog;
                let result =
                    kernel_rc::change_state(&mut gpu.props.watchdog, &mut requests, operation);
                if let Some(holder) = self.classes.find_mut(object.client, object.handle) {
                    holder.watchdog = requests;
                }
                result
            }
            // `NV2080_CTRL_CMD_FB_GET_SEMAPHORE_SURFACE_LAYOUT` (`0x2080_1352`, 32 B,
            // `subdeviceCtrlCmdGbGetSemaphoreSurfaceLayout_IMPL` `0x257160`):
            // +0x00 maxSubmittedOffset = 0x18, +0x08 monitoredFenceThresholdOffset = 0x10,
            // +0x10 size (stride) = 0x20, +0x18 caps (0 on Volta/Turing, 3 on Ampere+).
            ctrl_ext::CMD_FB_GET_COMPRESSION_CAPS_1352 => {
                if params.len() < 32 {
                    return status::INVALID_PARAM_STRUCT;
                }
                put(params, 0, SEMSURF_MAX_SUBMITTED_OFF as u32);
                put(params, 4, (SEMSURF_MAX_SUBMITTED_OFF >> 32) as u32);
                put(params, 8, SEMSURF_MONITORED_FENCE_OFF as u32);
                put(params, 12, (SEMSURF_MONITORED_FENCE_OFF >> 32) as u32);
                put(params, 16, SEMSURF_STRIDE as u32);
                put(params, 20, (SEMSURF_STRIDE >> 32) as u32);
                put(params, 24, gpu.semsurf_caps());
                status::OK
            }
            // Host-side `NV_SEMAPHORE_SURFACE` (`0x00da`, `semsurfCtrlCmd*` in 580.178.04 open-RM):
            // `0x00da_0001` (`REF_MEMORY`), `0x00da_0003` (`REGISTER_WAITER`), `0x00da_0004`
            // (`SET_VALUE`), and `0x00da_0005` (`UNREGISTER_WAITER`) are handled in `Node::control()`.
            0x00da_0001 if object.class == CLASS_SEMAPHORE_SURFACE => status::OK,
            // NV_SEMAPHORE_SURFACE_CTRL_CMD_BIND_CHANNEL (`0x00da_0002`, 40 bytes) &
            // NV_SEMAPHORE_SURFACE_CTRL_CMD_UNBIND_CHANNEL (`0x00da_0006`, 40 bytes):
            // validate `hChannel` belongs to this client and `numNotifyIndices <= 8`.
            0x00da_0002 | 0x00da_0006 if object.class == CLASS_SEMAPHORE_SURFACE => {
                if params.len() < 40 {
                    return status::INVALID_PARAM_STRUCT;
                }
                let h_channel = get(params, 0);
                let num_indices = get(params, 4);
                if !self.classes.is_channel(object.client, h_channel) {
                    return status::INVALID_OBJECT_HANDLE;
                }
                if num_indices > 8 {
                    return status::INVALID_PARAMETER;
                }
                status::OK
            }
            // NVA0BC_CTRL_CMD_NVENC_SW_SESSION_UPDATE_INFO{,_V2}: stock CPU-RM
            // (`nvencsessionCtrlCmdNvencSwSessionUpdateInfo{,V2}_IMPL`) rejects a
            // timestampBufferSize (+0x10) above NVA0BC_CTRL_CMD_NVENC_MAX_BUFFER_ENTRIES and
            // otherwise only updates session statistics, which nvdriver does not keep.
            ctrl_ext10::CMD_CLS_A0BC_0101 | ctrl_ext10::CMD_CLS_A0BC_0102
                if object.class == CLASS_NVENC_SW_SESSION =>
            {
                const NVENC_MAX_BUFFER_ENTRIES: u32 = 60;
                if params.len() < 32 {
                    return status::INVALID_PARAM_STRUCT;
                }
                if get(params, 16) > NVENC_MAX_BUFFER_ENTRIES {
                    return status::INVALID_ARGUMENT;
                }
                status::OK
            }
            // `_nv058100rm` (`0x20800a80`, 16 bytes): `perf+0x8f1f0`, `perf+0x355`, `perf+0x353`.
            ctrl_ext::CMD_INTERNAL_PERF_GET_8F1F0 => {
                let [architecture, implementation, _] = gpu.arch();
                ctrl_ext::internal_perf_get_8f1f0(
                    params,
                    ctrl_ext::perf_sli_gpu_boost_sync_default(architecture, implementation),
                )
            }
            // `_nv058697rm` (`0x20802605`, 20 bytes): `0x56` once stock built its VOLT 3.x groups.
            ctrl_ext::CMD_VOLT_GET_RAIL_INFO_2605 => ctrl_ext::volt_get_rail_info_2605(
                params,
                gpu.vbios_volt3x_built,
                gpu.volt_legacy_block.as_ref(),
            ),
            // `_nv058692rm` (`0x2080b201`, 2188 B): VOLT 3.x Voltage Rail Table 1.0 info.
            ctrl_ext2::CMD_VOLT_B2_B201 => {
                crate::rmapi::nvml_ctrl::volt_rails_get_info_for_gpu(gpu, params)
            }
            // `_nv058682rm` (`0x2080b205`, 1800 B): VOLT 3.x Voltage Device Table 1.0 info.
            ctrl_ext2::CMD_VOLT_B2_B205 => match gpu.vbios_volt_devices {
                Some(h) => {
                    h.with_table(|t| crate::rmapi::nvml_ctrl::volt_devices_get_info(t, params))
                }
                None => crate::rmapi::nvml_ctrl::volt_devices_get_info(None, params),
            },
            // `_nv058681rm` (`0x2080b207`, 392 B): VOLT 3.x Voltage Device Table 1.0 control.
            ctrl_ext2::CMD_VOLT_B2_B207 => {
                crate::rmapi::nvml_ctrl::volt_devices_get_control_for_gpu(gpu, params)
            }
            // `_nv058689rm` (`0x2080b209`, 524 B): VOLT 3.x Voltage Policy Table 1.0 info.
            ctrl_ext2::CMD_VOLT_B2_B209 => {
                crate::rmapi::nvml_ctrl::volt_policies_get_info_for_gpu(gpu, params)
            }
            // `_nv058687rm` (`0x2080b211`, 520 B): VOLT 3.x Voltage Policy Table 1.0 control.
            ctrl_ext2::CMD_VOLT_B2_B211 => {
                crate::rmapi::nvml_ctrl::volt_policies_get_control_for_gpu(gpu, params)
            }
            // `_nv058691rm` (`0x2080b213`, 1036 B): VOLT 3.x Voltage Rail Table 1.0 control.
            ctrl_ext2::CMD_VOLT_B2_B213 => {
                crate::rmapi::nvml_ctrl::volt_rails_get_control_for_gpu(gpu, params)
            }
            // `_nv017863rm` and `_nv017864rm`: is a virtual head active, and is there one. Only a vGPU makes a head
            // active, and nvdriver runs none.
            ctrl_ext8::CMD_SUBBIN_0110 if gpu.has_virtual_heads() && params.len() == 1 => {
                params[0] = 0;
                status::OK
            }
            ctrl_ext8::CMD_SUBBIN_0111 if gpu.has_virtual_heads() && params.len() == 4 => {
                put(params, 0, 1);
                status::OK
            }
            // `_nv058610rm` (`0x2080a709`, 8 bytes): GPU+0x6b40 as the HAL sets it at PreInit.
            ctrl_ext::CMD_LPWR_GET_FEATURE_A709 => {
                let [architecture, implementation, _] = gpu.arch();
                ctrl_ext::lpwr_get_feature_a709(
                    params,
                    ctrl_ext::lpwr_a709_value(architecture, implementation),
                )
            }
            // `_nv022589rm` -> `_nv037399rm` (`0x208f1105`, 8 bytes): word 0 is 2 for a sound InfoROM and 3 for a
            // damaged one, word 1 is 0. Unknown keeps the fixed refusal (stock divergence SD-207).
            ctrl_ext8::CMD_DIAG_1105
                if params.len() >= 8
                    && gpu
                        .flash_inforom()
                        .is_some_and(|ir| ir.checksums_ok.is_some()) =>
            {
                let ok = gpu.flash_inforom().and_then(|ir| ir.checksums_ok) == Some(true);
                put(params, 0, if ok { 2 } else { 3 });
                put(params, 4, 0);
                status::OK
            }
            _ => super::dispatch_extended(method_id, params).unwrap_or(status::NOT_SUPPORTED),
        }
    }
}

#[inline(never)]
fn max_supported_page_size_control(params: &mut [u8], value: u64) -> NvStatus {
    if params.len() < 8 {
        return NvStatus(0x3a);
    }
    crate::le::idx::put_u64(params, 0, value);
    status::OK
}

#[inline(never)]
fn dispatch_c0e1_control(
    object_class: u32,
    gpu: &GpuFacts,
    method_id: u32,
    params: &mut [u8],
) -> NvStatus {
    if object_class != 0xc0e1 {
        return status::INVALID_OBJECT;
    }
    static ZERO_ECC_V41: [[u32; 8]; 16] = [[0; 8]; 16];
    let geo = gpu.c0e1_ecc_geometry();
    let active_subp_mask = gpu.c0e1_active_subp_mask();
    let with_v41 =
        |f: &mut dyn FnMut(bool, &[[u32; 8]; 16]) -> NvStatus| match gpu.props.inforom_ecc_v41 {
            Some(handle) => handle.with_table(|tbl| match tbl {
                Some(v41) => f(true, v41),
                None => f(false, &ZERO_ECC_V41),
            }),
            None => f(false, &ZERO_ECC_V41),
        };
    match method_id {
        ctrl_ext10::CMD_CLS_C0E1_0101 => crate::rmapi::nvml_ctrl::fb_c0e1_get_ecc_counts(
            geo,
            active_subp_mask,
            gpu.live_ecc.valid,
            &gpu.live_ecc.per_subp_sbe,
            &gpu.live_ecc.per_subp_dbe,
            params,
        ),
        ctrl_ext10::CMD_CLS_C0E1_0103 | ctrl_ext10::CMD_CLS_C0E1_0104 => {
            let counts = if method_id == ctrl_ext10::CMD_CLS_C0E1_0103 {
                &gpu.live_ecc.per_subp_sbe
            } else {
                &gpu.live_ecc.per_subp_dbe
            };
            crate::rmapi::nvml_ctrl::fb_c0e1_get_ecc_addresses(
                geo,
                active_subp_mask,
                gpu.live_ecc.valid,
                counts,
                params,
            )
        }
        ctrl_ext10::CMD_CLS_C0E1_0105 => with_v41(&mut |ecc_v41_valid, ecc_v41| {
            crate::rmapi::nvml_ctrl::fb_c0e1_get_aggregate_ecc_counts(
                geo,
                active_subp_mask,
                ecc_v41_valid,
                ecc_v41,
                params,
            )
        }),
        ctrl_ext10::CMD_CLS_C0E1_0106 => crate::rmapi::nvml_ctrl::fb_c0e1_get_latest_ecc_addresses(
            geo,
            active_subp_mask,
            gpu.live_ecc.valid,
            &gpu.live_ecc.per_subp_sbe,
            &gpu.live_ecc.per_subp_dbe,
            params,
        ),
        ctrl_ext10::CMD_CLS_C0E1_0108 => {
            crate::rmapi::nvml_ctrl::fb_c0e1_get_ecc_enabled_mask(geo, params)
        }
        ctrl_ext10::CMD_CLS_C0E1_0109 | ctrl_ext10::CMD_CLS_C0E1_010B => {
            with_v41(&mut |ecc_v41_valid, ecc_v41| {
                crate::rmapi::nvml_ctrl::fb_c0e1_get_fbpa_ecc_counts(
                    geo,
                    active_subp_mask,
                    method_id == ctrl_ext10::CMD_CLS_C0E1_010B,
                    ecc_v41_valid,
                    ecc_v41,
                    gpu.live_ecc.valid,
                    &gpu.live_ecc.per_subp_sbe,
                    &gpu.live_ecc.per_subp_dbe,
                    params,
                )
            })
        }
        ctrl_ext10::CMD_CLS_C0E1_010A | ctrl_ext10::CMD_CLS_C0E1_010C => {
            with_v41(&mut |ecc_v41_valid, ecc_v41| {
                crate::rmapi::nvml_ctrl::fb_c0e1_get_ltc_ecc_counts(
                    geo,
                    method_id == ctrl_ext10::CMD_CLS_C0E1_010C,
                    ecc_v41_valid,
                    ecc_v41,
                    params,
                )
            })
        }
        _ => status::NOT_SUPPORTED,
    }
}

#[inline(never)]
fn perf_get_current_pstate(gpu: &GpuFacts, params: &mut [u8]) -> NvStatus {
    if params.len() < 4 {
        return NvStatus(0x3a);
    }
    // NV2080_CTRL_PERF_PSTATES_P0 = 0x1, NV2080_CTRL_PERF_PSTATES_P8 = 0x100.
    let pstate = 1u32 << gpu.current_pstate_index();
    put(params, 0, pstate);
    status::OK
}

#[inline(never)]
fn resource_lock_control(
    gpu: &mut GpuFacts,
    holder: Option<&mut Entry>,
    params: &mut [u8],
    acquire: bool,
) -> NvStatus {
    if params.len() < 4 {
        return NvStatus(0x3a);
    }
    let kind = get(params, 0) as usize;
    if kind > 2 {
        return status::INVALID_ARGUMENT;
    }
    if acquire {
        let limit = match kind {
            0 if gpu.props.unlock_nvenc_sessions => u32::MAX,
            0 => 8,
            1 => 2,
            _ => 1,
        };
        if gpu.props.resource_locks[kind] >= limit {
            return NvStatus(0x69);
        }
        gpu.props.resource_locks[kind] = gpu.props.resource_locks[kind].saturating_add(1);
        if let Some(holder) = holder {
            holder.resource_locks[kind] = holder.resource_locks[kind].saturating_add(1);
        }
    } else if let Some(holder) = holder {
        if holder.resource_locks[kind] > 0 {
            holder.resource_locks[kind] -= 1;
            gpu.props.resource_locks[kind] = gpu.props.resource_locks[kind].saturating_sub(1);
        }
    }
    status::OK
}

#[cfg(test)]
#[path = "semsurf_poll_tests.rs"]
mod semsurf_poll_tests;

#[cfg(test)]
mod fifo_info_tests {
    use super::*;

    /// Indices 3 and 10 on a chip outside Maxwell and Pascal keep the values they reported before the
    /// Maxwell/Pascal table: 64 on GV100, 2 on Kepler and Turing.
    #[test]
    fn subcontexts_outside_maxwell_and_pascal_are_unchanged() {
        let cases = [
            (0x1400_00a1, channel::MAX_SUBCONTEXTS), // GV100
            (0x1640_00a1, 2),                        // TU102
            (0x0f00_00a1, 2),                        // Kepler
        ];
        for (boot0, want) in cases {
            let facts = GpuFacts::new(boot0, 0x1db1_10de, 0, boot0 as u8);
            assert_eq!(facts.fifo_info_value(3, 0), want, "boot0 {boot0:#x}");
            assert_eq!(facts.fifo_info_value(10, 0), want, "boot0 {boot0:#x}");
        }
    }
}

#[cfg(test)]
mod waiter_tests {
    use super::*;

    #[test]
    fn unregistering_removes_the_waiter_registered_first() {
        let waiter = |wait_val, new_val| SemSurfWaiter {
            semsurf_id: 1,
            gpu: 5,
            client: 2,
            handle: 3,
            index: 0,
            wait_val,
            new_val,
            notify_handle: 0,
            callback_fn: 0,
            callback_arg: 0,
            os_record: 0,
            order: 0,
            threshold_pending: false,
        };
        let mut classes: GpuClasses<0> = GpuClasses::new();
        assert!(classes.add_semsurf_waiter(waiter(7, 8)).is_ok());
        assert!(classes.add_semsurf_waiter(waiter(10, 11)).is_ok());
        assert!(classes.remove_semsurf_waiter(2, 1, 0, 7, 0));
        assert!(classes.add_semsurf_waiter(waiter(20, 21)).is_ok());
        // Takes the slot before the other one with the same key.
        assert!(classes.add_semsurf_waiter(waiter(10, 12)).is_ok());
        assert_eq!(classes.semsurf_waiters[0].map(|w| w.new_val), Some(12));

        assert!(classes.remove_semsurf_waiter(2, 1, 0, 10, 0));
        let left: std::vec::Vec<u64> = classes
            .semsurf_waiters
            .iter()
            .flatten()
            .map(|w| w.new_val)
            .collect();
        assert_eq!(left, [12, 21]);
    }

    #[test]
    fn p0_2_indexed_va_space_isolation_late_pdb_bind_shared_space_dma_and_sparse_ref() {
        let mut classes: GpuClasses<0> = GpuClasses::new();
        let gpu_id = 0x100u32;
        let mk_device = |client: u32, handle: u32, sid: u64, pdb: Option<PageDir>| Entry {
            client,
            handle,
            parent: client,
            kind: Kind::Device,
            gpu_id,
            instance: 0,
            cache_instance: Some(0),
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: true,
            default_va_geometry: true,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: pdb,
            default_space_id: sid,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };
        let mk_child = |client: u32, handle: u32, parent: u32, kind: Kind| Entry {
            client,
            handle,
            parent,
            kind,
            gpu_id,
            instance: 0,
            cache_instance: Some(0),
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };

        // 1. Multi-client devices: Client 1 (sid=1) and Client 2 (sid=2) start unbound (pdb=0),
        //    plus Client 3 shares Client 1's default_space_id (sid=1).
        let sid1 = classes.alloc_space_id();
        let sid2 = classes.alloc_space_id();
        let pdb1 = PageDir {
            address: 0x4_0000_0000,
            entries: 16,
            sysmem: false,
        };
        let pdb2 = PageDir {
            address: 0x5_0000_0000,
            entries: 16,
            sysmem: false,
        };
        classes
            .insert_entry(mk_device(1, 0x80, sid1, None))
            .unwrap();
        classes
            .insert_entry(mk_device(2, 0x80, sid2, None))
            .unwrap();
        classes
            .insert_entry(mk_device(3, 0x80, sid1, None))
            .unwrap();
        // Insert an unstamped virtual allocation for Client 1 (simulating direct insert / dup).
        classes
            .insert_entry(mk_child(1, 0x100, 0x80, Kind::Memory))
            .unwrap();
        let ext_a = memory::Extent {
            base: 0x1_2000_0000,
            last: 0x1_201f_ffff,
        };
        classes
            .memory
            .insert(memory::Object {
                client: 1,
                handle: 0x100,
                gpu: gpu_id,
                size: 0x20_0000,
                backing: Backing::Virtual {
                    space: 0,
                    range: Some(ext_a),
                    pte_kind: 0,
                    page_size: memory::PAGE_64K,
                    sparse: true,
                },
                p2p: 0,
                device_read_only: false,
                duped: false,
            })
            .unwrap();

        // Before PDB late-bind, Client 1 and Client 2 both sit on default pdb=0 -> alloc_dma_va
        // for Client 2 avoids ext_a (GV100 shared native default root semantics).
        classes
            .insert_entry(mk_child(2, 0x70, 0x80, Kind::Memory))
            .unwrap();
        let (va_shared, slot_shared) = classes
            .alloc_dma_va(
                2, 0, 0x70, 0x90, gpu_id, 0, sid2, 0x20_0000, 0x20_0000, None,
            )
            .expect("va while both pdb=0");
        assert!(va_shared > ext_a.last);
        classes.memory.rollback_dma_va(slot_shared, None);

        // 2. Late-bind distinct PDBs to Client 1 (propagates to Client 3) and Client 2.
        assert_eq!(
            classes.set_device_default_directory(1, 0x80, Some(pdb1)),
            status::OK
        );
        assert_eq!(
            classes.set_device_default_directory(2, 0x80, Some(pdb2)),
            status::OK
        );
        // After PDB late-bind, Client 1's virtual object stamp moved from pdb=0 -> pdb1!
        // Client 2 (pdb2, sid2) is now completely isolated and gets ext_a.base directly!
        let (va_iso, _slot_iso) = classes
            .alloc_dma_va(
                2,
                0,
                0x70,
                0x91,
                gpu_id,
                pdb2.address,
                sid2,
                0x20_0000,
                0x20_0000,
                None,
            )
            .expect("isolated va after late PDB bind");
        assert_eq!(va_iso, ext_a.base);

        // 3. Shared VA space: Client 3 shares sid1 + pdb1 with Client 1, so alloc_dma_va avoids ext_a!
        classes
            .insert_entry(mk_child(3, 0x70, 0x80, Kind::Memory))
            .unwrap();
        let (va_c3, _) = classes
            .alloc_dma_va(
                3,
                0,
                0x70,
                0x92,
                gpu_id,
                pdb1.address,
                sid1,
                0x20_0000,
                0x20_0000,
                None,
            )
            .expect("shared va for client 3");
        assert!(va_c3 > ext_a.last);

        // 4. Explicit SplitVAS + late `set_split_vas_directory` + `dup_space` + `has_other_sparse_virtual_ref`.
        let split_sid = classes.alloc_space_id();
        let split_pdb = PageDir {
            address: 0x6_0000_0000,
            entries: 16,
            sysmem: false,
        };
        classes
            .insert_entry(mk_child(1, 0x90f1, 0x80, Kind::VaSpace))
            .unwrap();
        classes
            .insert_space_entry(SpaceEntry {
                client: 1,
                handle: 0x90f1,
                space_id: split_sid,
                space: Constructed::New(VaSpace::DEVICE_DEFAULT),
                directory: None,
            })
            .unwrap();
        classes
            .insert_entry(mk_child(2, 0x90f2, 0x80, Kind::VaSpace))
            .unwrap();
        assert_eq!(classes.dup_space(1, 0x90f1, 2, 0x90f2), status::OK);

        // Insert sparse virtual objects in Client 1's explicit SplitVAS and Client 2's duped SplitVAS.
        classes
            .insert_entry(mk_child(1, 0x500, 0x80, Kind::Memory))
            .unwrap();
        classes
            .insert_entry(mk_child(2, 0x501, 0x80, Kind::Memory))
            .unwrap();
        classes
            .memory
            .insert_stamped(
                memory::Object {
                    client: 1,
                    handle: 0x500,
                    gpu: gpu_id,
                    size: 0x20_0000,
                    backing: Backing::Virtual {
                        space: 0x90f1,
                        range: Some(ext_a),
                        pte_kind: 0,
                        page_size: memory::PAGE_64K,
                        sparse: true,
                    },
                    p2p: 0,
                    device_read_only: false,
                    duped: false,
                },
                memory::VirtRootStamp::resolved(gpu_id, true, 0, split_sid),
            )
            .unwrap();
        classes
            .memory
            .insert_stamped(
                memory::Object {
                    client: 2,
                    handle: 0x501,
                    gpu: gpu_id,
                    size: 0x20_0000,
                    backing: Backing::Virtual {
                        space: 0x90f2,
                        range: Some(ext_a),
                        pte_kind: 0,
                        page_size: memory::PAGE_64K,
                        sparse: true,
                    },
                    p2p: 0,
                    device_read_only: false,
                    duped: true,
                },
                memory::VirtRootStamp::resolved(gpu_id, true, 0, split_sid),
            )
            .unwrap();

        // Bind split_pdb late and verify both handles still match each other via `has_other_sparse_virtual_ref`
        // while NOT falsely matching Client 1's default-space handle 0x100 (at the exact same ext_a!).
        assert_eq!(
            classes.set_split_vas_directory(1, 0x90f1, Some(split_pdb)),
            status::OK
        );
        assert_eq!(
            classes.has_other_sparse_virtual_ref(
                1,
                0x500,
                gpu_id,
                0x90f1,
                split_pdb.address,
                split_sid,
                ext_a,
                false,
            ),
            Some((2, 0x501))
        );
        assert_eq!(
            classes.has_other_sparse_virtual_ref(
                1,
                0x100,
                gpu_id,
                0,
                pdb1.address,
                sid1,
                ext_a,
                false,
            ),
            None
        );

        // 5. `dma_maps` record in split_sid blocks `alloc_dma_va` in the same split_sid via indexed lookup,
        //    but does NOT block unrelated Client 2 default space.
        let rec = DmaMapRecord {
            client: 1,
            dma: 0x500,
            memory: 0x999,
            resolved_mem: 0x999,
            gpu: gpu_id,
            space_pdb: split_pdb.address,
            space_id: split_sid,
            va: 0x1_2020_0000,
            size: 0x20_0000,
            phys_gpu: gpu_id,
            phys_size: 0x20_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: true,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        assert!(classes.dma_map_push(rec).is_some());
        let (va_split, _) = classes
            .alloc_dma_va(
                1,
                0x90f1,
                0x500,
                0x99a,
                gpu_id,
                split_pdb.address,
                split_sid,
                0x20_0000,
                0x20_0000,
                None,
            )
            .expect("split_vas dma va");
        assert!(
            va_split >= 0x1_2040_0000,
            "must avoid both ext_a and dma_maps record at 0x1_2020_0000 (got {va_split:#x})"
        );
    }

    #[test]
    fn p0_2_device_remove_refreshes_orphan_virtual_root_stamps() {
        let mut classes: GpuClasses<64> = GpuClasses::new();
        let gpu_id = 0x100u32;
        let mk_device = |client: u32, handle: u32, sid: u64, pdb: Option<PageDir>| Entry {
            client,
            handle,
            parent: client,
            kind: Kind::Device,
            gpu_id,
            instance: 0,
            cache_instance: Some(0),
            watchdog: Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: true,
            default_va_geometry: true,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: pdb,
            default_space_id: sid,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };
        let sid1 = classes.alloc_space_id();
        let sid_alt = classes.alloc_space_id();
        let pdb1 = PageDir {
            address: 0x7_0000_0000,
            entries: 16,
            sysmem: false,
        };
        let pdb_alt = PageDir {
            address: 0x8_0000_0000,
            entries: 16,
            sysmem: false,
        };
        classes
            .insert_entry(mk_device(1, 0x80, sid1, Some(pdb1)))
            .unwrap();
        let ext_orphan = memory::Extent {
            base: 0x1_2000_0000,
            last: 0x1_201f_ffff,
        };
        // Orphan `handle == 0, space == 0` virtual (as recorded on `reserve_page_tables` failure).
        classes
            .memory
            .insert_stamped(
                memory::Object {
                    client: 1,
                    handle: 0,
                    gpu: gpu_id,
                    size: 0x20_0000,
                    backing: Backing::Virtual {
                        space: 0,
                        range: Some(ext_orphan),
                        pte_kind: 0,
                        page_size: memory::PAGE_64K,
                        sparse: false,
                    },
                    p2p: 0,
                    device_read_only: false,
                    duped: false,
                },
                memory::VirtRootStamp::resolved(gpu_id, false, pdb1.address, sid1),
            )
            .unwrap();
        assert_eq!(
            classes.memory.virt_object_stamp(0),
            memory::VirtRootStamp::resolved(gpu_id, false, pdb1.address, sid1)
        );

        // Removing the only `Kind::Device` with `default_space_id = sid1` refreshes the orphan
        // stamp to match unindexed `resolve_hw_root_in` (`(gpu_id, false, 0, 0)`).
        assert!(classes.remove(1, 0x80).is_some());
        let expected_after_remove = resolve_hw_root_in(
            &classes.spaces,
            &classes.space_index,
            classes.spaces_live,
            &classes.entries,
            &classes.entry_index,
            &classes.device_by_client_index,
            classes.devices_live,
            1,
            0,
            gpu_id,
            0,
            None,
        )
        .expect("orphan still resolves to native default root");
        assert_eq!(expected_after_remove, (gpu_id, false, 0, 0));
        assert_eq!(
            classes.memory.virt_object_stamp(0),
            memory::VirtRootStamp::resolved(gpu_id, false, 0, 0)
        );

        // Re-adding two devices for client 1 re-stamps the zero-sid orphan to the first device,
        // and removing that first device refreshes the orphan to the remaining device's space.
        classes
            .insert_entry(mk_device(1, 0x80, sid1, Some(pdb1)))
            .unwrap();
        assert_eq!(
            classes.memory.virt_object_stamp(0),
            memory::VirtRootStamp::resolved(gpu_id, false, pdb1.address, sid1)
        );
        classes
            .insert_entry(mk_device(1, 0x81, sid_alt, Some(pdb_alt)))
            .unwrap();
        assert!(classes.remove(1, 0x80).is_some());
        let expected_fallback = resolve_hw_root_in(
            &classes.spaces,
            &classes.space_index,
            classes.spaces_live,
            &classes.entries,
            &classes.entry_index,
            &classes.device_by_client_index,
            classes.devices_live,
            1,
            0,
            gpu_id,
            0,
            None,
        )
        .expect("orphan falls back to remaining device");
        assert_eq!(expected_fallback, (gpu_id, false, pdb_alt.address, sid_alt));
        assert_eq!(
            classes.memory.virt_object_stamp(0),
            memory::VirtRootStamp::resolved(gpu_id, false, pdb_alt.address, sid_alt)
        );

        // Removing a `default_space_id == 0` device while `has_zero_sid_virtuals()` is true
        // also refreshes any child virtual stamped against that device.
        assert!(classes.remove(1, 0x81).is_some());
        assert_eq!(
            classes.memory.virt_object_stamp(0),
            memory::VirtRootStamp::resolved(gpu_id, false, 0, 0)
        );
        classes
            .insert_entry(mk_device(1, 0x82, 0, Some(pdb1)))
            .unwrap();
        let mut child_entry = mk_device(1, 0x101, 0, None);
        child_entry.parent = 0x82;
        child_entry.kind = Kind::Memory;
        classes.insert_entry(child_entry).unwrap();
        let ext_child = memory::Extent {
            base: 0x1_2020_0000,
            last: 0x1_203f_ffff,
        };
        classes
            .memory
            .insert_stamped(
                memory::Object {
                    client: 1,
                    handle: 0x101,
                    gpu: gpu_id,
                    size: 0x20_0000,
                    backing: Backing::Virtual {
                        space: 0,
                        range: Some(ext_child),
                        pte_kind: 0,
                        page_size: memory::PAGE_64K,
                        sparse: false,
                    },
                    p2p: 0,
                    device_read_only: false,
                    duped: false,
                },
                memory::VirtRootStamp::resolved(gpu_id, false, pdb1.address, 0),
            )
            .unwrap();
        assert_eq!(
            classes.memory.virt_object_stamp(1),
            memory::VirtRootStamp::resolved(gpu_id, false, pdb1.address, 0)
        );
        assert!(classes.remove(1, 0x82).is_some());
        let expected_after_zero_sid_remove = resolve_hw_root_in(
            &classes.spaces,
            &classes.space_index,
            classes.spaces_live,
            &classes.entries,
            &classes.entry_index,
            &classes.device_by_client_index,
            classes.devices_live,
            1,
            0x101,
            gpu_id,
            0,
            None,
        )
        .expect("child virtual resolves to native default after device removal");
        assert_eq!(expected_after_zero_sid_remove, (gpu_id, false, 0, 0));
        assert_eq!(
            classes.memory.virt_object_stamp(1),
            memory::VirtRootStamp::resolved(gpu_id, false, 0, 0)
        );
    }
}

#[cfg(test)]
mod lowest_indexed_slot_tests {
    use super::*;

    #[test]
    fn a_duplicate_key_resolves_to_the_lowest_slot() {
        let first = Entry {
            client: 0xc1d0_0001,
            handle: 0x1001,
            parent: 0xc1d0_0001,
            kind: Kind::Device,
            gpu_id: 1,
            instance: 0,
            cache_instance: None,
            watchdog: crate::rmapi::providers::kernel_rc::Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };
        let mut entries: Slab<Entry> = Slab::new();
        let mut index: HandleIndex = HandleIndex::new();
        for e in [first, Entry { gpu_id: 2, ..first }] {
            index.insert(e.client, e.handle, entries.insert(e).unwrap());
        }
        assert!(index.is_active());
        // The chain yields the newer slot first.
        assert_eq!(index.find(first.client, first.handle, |_| true), Some(1));
        assert_eq!(
            lowest_indexed_slot(&entries, &index, first.client, first.handle),
            Some(0)
        );
        assert_eq!(
            lowest_indexed_slot(&entries, &index, first.client, 0x1002),
            None
        );
    }

    /// A new map is checked against every map of its own DMA handle, in any space, also when no map of its space
    /// meets it (the kept extents of the space then rule the others out); a reservation or record lookup by handle
    /// takes the lowest slot, as a scan in slot order does.
    #[test]
    fn a_map_is_checked_against_its_handle_maps_in_every_space() {
        let mut classes: GpuClasses<0> = GpuClasses::new();
        let rec = DmaMapRecord {
            client: 1,
            dma: 0x10,
            memory: 0x20,
            resolved_mem: 0x30,
            gpu: 1,
            space_pdb: 0x1000,
            space_id: 1,
            va: 0x20_0000,
            size: 0x2_0000,
            phys_gpu: 1,
            phys_size: 0x2_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: true,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        assert_eq!(classes.record_dma_map(rec), Ok(None));
        // another space, which holds no map: only the handle's own map in the first space meets the range
        for _ in 0..2 {
            assert_eq!(
                classes.reserve_dma_map(1, 0x10, 0x21, 1, 0x2000, 2, 0x21_0000, 0x1_0000),
                Err(status::INVALID_ARGUMENT)
            );
            let other_space = DmaMapRecord {
                memory: 0x21,
                space_pdb: 0x2000,
                space_id: 2,
                va: 0x21_0000,
                size: 0x1_0000,
                ..rec
            };
            assert_eq!(
                classes.record_dma_map(other_space),
                Err(status::INVALID_ARGUMENT)
            );
        }
        // another handle in that space does not meet anything
        assert_eq!(
            classes.reserve_dma_map(1, 0x11, 0x21, 1, 0x2000, 2, 0x21_0000, 0x1_0000),
            Ok(())
        );
        classes.cancel_dma_map(1, 0x11, 0x21_0000);
        assert_eq!(classes.dma_maps_live, 1);
        // the same reservation again is the one already made
        for _ in 0..2 {
            assert_eq!(
                classes.reserve_dma_map(1, 0x10, 0x22, 1, 0x3000, 3, 0x80_0000, 0x1_0000),
                Ok(())
            );
            assert_eq!(classes.dma_maps_live, 2);
        }
        // a reservation of the same handle and address in a fourth space: the cancel takes the older, lower one
        assert_eq!(
            classes.reserve_dma_map(1, 0x10, 0x22, 1, 0x4000, 4, 0x80_0000, 0x1_0000),
            Ok(())
        );
        let slot_of = |classes: &GpuClasses<0>, pdb: u64| {
            classes
                .dma_maps
                .iter()
                .position(|r| r.is_some_and(|r| r.size == 0 && r.space_pdb == pdb))
        };
        let (older, newer) = (slot_of(&classes, 0x3000), slot_of(&classes, 0x4000));
        assert!(older < newer, "{older:?} {newer:?}");
        classes.cancel_dma_map(1, 0x10, 0x80_0000);
        assert_eq!(slot_of(&classes, 0x3000), None);
        assert_eq!(slot_of(&classes, 0x4000), newer);
    }

    /// The records of a handle are the live ones that name it as DMA object, memory or resolved memory.
    #[test]
    fn the_dma_maps_of_a_handle_name_it() {
        let mut classes: GpuClasses<0> = GpuClasses::new();
        let rec = DmaMapRecord {
            client: 1,
            dma: 0x10,
            memory: 0x20,
            resolved_mem: 0x30,
            gpu: 1,
            space_pdb: 0x1000,
            space_id: 1,
            va: 0x20_0000,
            size: 0x1_0000,
            phys_gpu: 1,
            phys_size: 0x1_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: true,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        let vas_of = |classes: &GpuClasses<0>, client: u32, handle: u32| {
            let mut vas = std::vec::Vec::new();
            classes.for_each_dma_map_for_handle(client, handle, |r| vas.push(r.va));
            vas
        };
        assert_eq!(classes.record_dma_map(rec), Ok(None));
        let second = DmaMapRecord {
            dma: 0x11,
            va: 0x40_0000,
            ..rec
        };
        assert_eq!(classes.record_dma_map(second), Ok(None));
        assert_eq!(vas_of(&classes, 1, 0x10), [0x20_0000]);
        assert_eq!(vas_of(&classes, 1, 0x20), [0x20_0000, 0x40_0000]);
        assert_eq!(vas_of(&classes, 1, 0x30), [0x20_0000, 0x40_0000]);
        assert!(vas_of(&classes, 1, 0x40).is_empty());
        assert!(vas_of(&classes, 2, 0x10).is_empty());
        let found = classes.find_dma_map(1, 0x10, 0x20, 0x20_0000).unwrap();
        assert!(classes.demote_dma_map_pending(&found, found.size, true));
        assert!(vas_of(&classes, 1, 0x10).is_empty());
        assert_eq!(vas_of(&classes, 1, 0x20), [0x40_0000]);
    }

    #[test]
    fn dma_maps_and_live_counters_preserve_exact_semantics() {
        let mut classes: GpuClasses<0> = GpuClasses::new();
        assert_eq!(classes.dma_maps_live, 0);
        assert_eq!(classes.dma_maps_pending, 0);
        assert!(!classes.dma_maps_active_may_ref(1, 0x10));

        // 1) Reserve + cancel keeps live/bucket counts balanced.
        assert_eq!(
            classes.reserve_dma_map(1, 0x10, 0x20, 1, 0x1000, 1, 0x10_0000, 0x1_0000),
            Ok(())
        );
        assert_eq!(classes.dma_maps_live, 1);
        assert_eq!(classes.dma_maps_pending, 0);
        assert!(classes.dma_maps_active_may_ref(1, 0x10));
        assert!(classes.dma_maps_active_may_ref(1, 0x20));
        assert!(!classes.dma_maps_active_may_ref(2, 0x99));
        classes.cancel_dma_map(1, 0x10, 0x10_0000);
        assert_eq!(classes.dma_maps_live, 0);
        assert!(!classes.dma_maps_active_may_ref(1, 0x10));

        // 2) Active record -> unrelated handle skips; partial & full consume stay exact.
        let rec = DmaMapRecord {
            client: 1,
            dma: 0x10,
            memory: 0x20,
            resolved_mem: 0x30,
            gpu: 1,
            space_pdb: 0x1000,
            space_id: 1,
            va: 0x20_0000,
            size: 0x2_0000,
            phys_gpu: 1,
            phys_size: 0x2_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: true,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        assert!(classes.record_dma_map(rec).unwrap().is_none());
        assert_eq!(classes.dma_maps_live, 1);
        assert_eq!(classes.dma_maps_pending, 0);
        assert!(classes.dma_maps_active_may_ref(1, 0x10));
        assert!(classes.dma_maps_active_may_ref(1, 0x20));
        assert!(classes.dma_maps_active_may_ref(1, 0x30));
        assert!(!classes.dma_maps_active_may_ref(2, 0x40));

        // Partial consume keeps live == 1 and active refs alive.
        let (_, full) = classes
            .consume_dma_map(1, 0x10, 0x20, 0x20_0000, 0x1_0000)
            .unwrap();
        assert!(!full);
        assert_eq!(classes.dma_maps_live, 1);
        assert!(classes.dma_maps_active_may_ref(1, 0x30));

        // Demoting to pending_cleanup transitions pending 0 -> 1 and clears active refs.
        let rem = classes.find_dma_map(1, 0x10, 0x20, 0x21_0000).unwrap();
        assert!(classes.demote_dma_map_pending(&rem, rem.size, true));
        assert_eq!(classes.dma_maps_live, 1);
        assert_eq!(classes.dma_maps_pending, 1);
        assert!(!classes.dma_maps_active_may_ref(1, 0x10));
        assert!(!classes.dma_maps_active_may_ref(1, 0x20));
        assert!(!classes.dma_maps_active_may_ref(1, 0x30));

        // Clearing the pending record brings live & pending back to 0.
        let idx = classes
            .dma_maps
            .iter()
            .position(Option::is_some)
            .expect("pending record present");
        assert!(classes.dma_map_clear(idx).is_some());
        assert_eq!(classes.dma_maps_live, 0);
        assert_eq!(classes.dma_maps_pending, 0);

        // 2b) Valid `hDma == 0` mappings (accepted by `map_memory_dma`) stay discoverable,
        // bindable, cancelable, and consumable via conservative scan while non-zero keys remain O(1).
        assert!(!classes.dma_maps_active_may_ref(1, 0));
        assert_eq!(
            classes.reserve_dma_map(1, 0, 0x20, 1, 0x1000, 1, 0x30_0000, 0x1_0000),
            Ok(())
        );
        assert!(classes.dma_maps_active_may_ref(1, 0));
        classes.cancel_dma_map(1, 0, 0x30_0000);
        assert_eq!(classes.dma_maps_live, 0);
        assert!(!classes.dma_maps_active_may_ref(1, 0));

        let zero_dma_rec = DmaMapRecord {
            client: 1,
            dma: 0,
            memory: 0x21,
            resolved_mem: 0x31,
            gpu: 1,
            space_pdb: 0,
            space_id: 0,
            va: 0x40_0000,
            size: 0x1_0000,
            phys_gpu: 1,
            phys_size: 0x1_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: true,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        assert!(classes.record_dma_map(zero_dma_rec).unwrap().is_none());
        assert!(classes.dma_maps_active_may_ref(1, 0));
        assert!(classes.dma_maps_active_may_ref(1, 0x21));
        assert!(!classes.dma_maps_active_may_ref(1, 0x99));
        classes.bind_dma_map_space(1, 0, 0x21, 0x40_0000, 0x2000, 2);
        let found_zero = classes.find_dma_map(1, 0, 0x21, 0x40_0000).unwrap();
        assert_eq!(found_zero.space_pdb, 0x2000);
        assert_eq!(found_zero.space_id, 2);
        let (consumed_zero, full_zero) = classes
            .consume_dma_map(1, 0, 0x21, 0x40_0000, 0x1_0000)
            .unwrap();
        assert_eq!(consumed_zero.memory, 0x21);
        assert!(full_zero);
        assert_eq!(classes.dma_maps_live, 0);
        assert!(!classes.dma_maps_active_may_ref(1, 0));

        // 3) UserSharedDataPoll live counter tracks insert cleanly.
        assert_eq!(classes.user_shared_data_polls_live, 0);
        assert!(classes.find_user_shared_data_poll(1, 0xde01).is_none());
        assert_eq!(
            classes.insert_user_shared_data_poll(1, 0xde01, 1, 0x5),
            Ok(())
        );
        assert_eq!(classes.user_shared_data_polls_live, 1);
        assert_eq!(
            classes.find_user_shared_data_poll(1, 0xde01),
            Some((1, 0x5))
        );
    }

    #[test]
    fn find_device_survives_same_key_memory_and_zero_hdma_is_indexed_for_placement() {
        let mut classes: GpuClasses<64> = GpuClasses::new();
        let client = 0xc1d0_0001;
        let dev_h = 0x8001;
        let gpu_id = 0x0b00;
        let pdb_a = PageDir {
            address: 0x1000_0000,
            entries: 1024,
            sysmem: false,
        };
        let pdb_b = PageDir {
            address: 0x2000_0000,
            entries: 1024,
            sysmem: false,
        };

        let dev_entry = Entry {
            client,
            handle: dev_h,
            parent: client,
            kind: Kind::Device,
            gpu_id,
            instance: 0,
            cache_instance: None,
            watchdog: crate::rmapi::providers::kernel_rc::Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: Some(pdb_a),
            default_space_id: 77,
            vidmem_physicality: 0,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };
        assert!(classes.insert_entry(dev_entry).is_ok());
        // Insert a newer Memory entry sharing `(client, dev_h)` (as a native FD import over a
        // forwarded Device mirror can produce). `entry_index` chains newest first, so plain
        // `find()` sees the Memory entry, while all Device lookup paths must still find Device.
        assert!(classes
            .insert_entry(Entry {
                kind: Kind::Memory,
                default_pdb: None,
                default_space_id: 0,
                ..dev_entry
            })
            .is_ok());
        assert!(classes.entry_index.is_active());
        assert_eq!(
            classes.find(client, dev_h).map(|e| e.kind),
            Some(Kind::Memory)
        );
        assert_eq!(classes.device_default_space_id(client, dev_h), 77);
        assert_eq!(classes.resolve_space_id(client, 0, dev_h, 0), 77);
        assert_eq!(classes.device_default_directory(client, dev_h), Some(pdb_a));
        assert_eq!(
            classes.resolve_space_page_dir_checked_with_gpu(client, 0, dev_h, 0),
            Ok(Some((gpu_id, pdb_a)))
        );
        assert_eq!(
            classes.set_device_default_directory(client, dev_h, Some(pdb_b)),
            status::OK
        );
        assert_eq!(classes.device_default_directory(client, dev_h), Some(pdb_b));

        // Zero-hDma mapping committed in root A must appear as an occupied extent for a
        // same-client zero-hDma placement query in root B, without duplicates in root A.
        let rec = DmaMapRecord {
            client,
            dma: 0,
            memory: 0x5001,
            resolved_mem: 0x5001,
            gpu: gpu_id,
            space_pdb: pdb_a.address,
            space_id: 101,
            va: 0x4000_0000,
            size: 0x20_0000,
            phys_gpu: gpu_id,
            phys_size: 0x20_0000,
            phys_backing: None,
            pending_cleanup: false,
            hw_mapped: false,
            mem_mapper: false,
            dma_sparse: false,
            made: None,
        };
        assert!(classes.dma_map_push(rec).is_some());
        assert!(classes.dma_maps_by_dma.is_active());

        let mut extents_root_b = std::vec::Vec::new();
        assert!(push_matching_dma_maps_in(
            &classes.dma_maps,
            classes.dma_maps_live,
            &classes.dma_maps_by_sid,
            classes.dma_maps_sid_live,
            &classes.dma_maps_by_pdb,
            classes.dma_maps_pdb_live,
            &classes.dma_maps_by_dma,
            classes.dma_maps_dma_live,
            classes.dma_maps_nosid_pdb_live,
            true,
            gpu_id,
            pdb_b.address,
            202,
            Some((client, 0)),
            &mut |ext| {
                extents_root_b.push(ext);
                true
            },
        ));
        assert_eq!(
            extents_root_b,
            std::vec![memory::Extent {
                base: 0x4000_0000,
                last: 0x401f_ffff,
            }]
        );

        let mut extents_root_a = std::vec::Vec::new();
        assert!(push_matching_dma_maps_in(
            &classes.dma_maps,
            classes.dma_maps_live,
            &classes.dma_maps_by_sid,
            classes.dma_maps_sid_live,
            &classes.dma_maps_by_pdb,
            classes.dma_maps_pdb_live,
            &classes.dma_maps_by_dma,
            classes.dma_maps_dma_live,
            classes.dma_maps_nosid_pdb_live,
            true,
            gpu_id,
            pdb_a.address,
            101,
            Some((client, 0)),
            &mut |ext| {
                extents_root_a.push(ext);
                true
            },
        ));
        assert_eq!(extents_root_a.len(), 1);
        for value in [1, 3] {
            assert_eq!(
                classes.set_device_vidmem_physicality(client, dev_h, value),
                status::OK
            );
            assert_eq!(
                classes
                    .find_device(client, dev_h)
                    .unwrap()
                    .vidmem_physicality,
                value
            );
            classes.entry_index = HandleIndex::new();
        }
        assert_eq!(
            classes.set_device_vidmem_physicality(client, 0, 1),
            status::OBJECT_NOT_FOUND
        );
    }

    #[test]
    fn video_request_finds_the_device_behind_a_shadowing_memory_entry() {
        use crate::le::idx::{put_u32, u32 as word};
        let mut classes: GpuClasses<64> = GpuClasses::new();
        let client = 0xc1d0_0003;
        let dev_h = 0x8003;
        let sub_h = 0x2080_0003;
        let gpu_id = 0x0c00;
        let dev_entry = Entry {
            client,
            handle: dev_h,
            parent: client,
            kind: Kind::Device,
            gpu_id,
            instance: 0,
            cache_instance: None,
            watchdog: crate::rmapi::providers::kernel_rc::Requests::default(),
            resource_locks: [0; 3],
            va_mode: 0,
            va_plain: false,
            default_va_geometry: false,
            dma_offset: 0,
            dma_limit: 0,
            default_pdb: None,
            default_space_id: 0,
            vidmem_physicality: 1,
            ctxdma_flags: 0,
            ctxdma_offset: 0,
            ctxdma_limit: 0,
            ctxdma_memory_id: 0,
            is_notifier: false,
        };
        assert!(classes.insert_entry(dev_entry).is_ok());
        assert!(classes
            .insert_entry(Entry {
                kind: Kind::Memory,
                vidmem_physicality: 0,
                ..dev_entry
            })
            .is_ok());
        assert!(classes
            .insert_entry(Entry {
                handle: sub_h,
                kind: Kind::Subdevice,
                parent: dev_h,
                vidmem_physicality: 0,
                ..dev_entry
            })
            .is_ok());
        assert_eq!(
            classes.find(client, dev_h).map(|e| e.kind),
            Some(Kind::Memory)
        );
        for parent in [dev_h, sub_h] {
            let mut params = [0u8; memory::PARAMS];
            put_u32(&mut params, 24, 0);
            assert_eq!(
                classes.prepare_video_request(client, parent, &mut params),
                Some(gpu_id)
            );
            assert_eq!(word(&params, 24), 1 << 27, "parent {parent:#x}");
        }
    }

    #[test]
    fn kepler_gr_sm_params_and_info_match_gk104() {
        let gk104 = [0x0e0, 4, 0xa1];
        assert_eq!(gr_arch_sm_params(gk104), (1, 0x300));
        // K4200: 7 SMs (4 GPCs, TPC masks [2, 2, 2, 1]) -> 7 * 192 = 1344 cores, 0 tensor cores.
        let fs = GrFloorsweeping {
            gpc_mask: 0xf,
            tpc_masks: [0x3, 0x3, 0x3, 0x1, 0, 0, 0, 0],
        };
        let mut entries = [[0u8; 8]; 3];
        put(&mut entries[0], 0, 0x0c); // SM_VERSION
        put(&mut entries[1], 0, 0x1d); // GPU_CORE_COUNT
        put(&mut entries[2], 0, 0x23); // TENSOR_CORE_COUNT
        assert_eq!(fill_gr_info(gk104, &fs, 0, &mut entries), status::OK);
        assert_eq!(get(&entries[0], 4), 0x300);
        assert_eq!(get(&entries[1], 4), 1344);
        assert_eq!(get(&entries[2], 4), 0);
    }

    #[test]
    fn kepler_gk107_does_not_take_gk104_gr_info() {
        let gk107 = [0x0e0, 7, 0xa1];
        let fs = GrFloorsweeping {
            gpc_mask: 0x3,
            tpc_masks: [0x3, 0x3, 0, 0, 0, 0, 0, 0],
        };
        let mut entries = [[0u8; 8]; 1];
        put(&mut entries[0], 0, 0x14); // LITTER_NUM_GPCS
        assert_eq!(
            fill_gr_info(gk107, &fs, 0, &mut entries),
            status::NOT_SUPPORTED
        );
    }
}
