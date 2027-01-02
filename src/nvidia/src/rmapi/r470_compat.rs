//! Offline R470 (`470.256.02`) userspace ABI metadata and Kepler (`GK104`) RMAPI
//! validation helpers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Keeps R470 struct-size deltas (cross-checked against the generated
//! [`super::kepler470_abi`] catalogue), Kepler `GR_GET_INFO` geometry, and the
//! fail-closed `EXEC_REG_OPS` allowlist in one dedicated module. Hardcoded
//! per-board clock replies (`cudart_control`) are intentionally excluded per the
//! `#648` no-fabricated-defaults rule.

use crate::gpu::bar0_poll::is_pri_error_word;
use crate::gpu::gk104_gr;
use crate::le;
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// R470 `NV0000_CTRL_CMD_GPU_GET_PROBED_IDS` (`0x0000_0214`) struct size:
/// `gpuIds[32]` + `excludedGpuIds[32]` (256 B; R580+ adds `gpuFlags[32]` -> 384 B).
pub const PROBED_IDS_SIZE: usize = 256;

/// R470 `NV_CHANNELGPFIFO_ALLOCATION_PARAMETERS` (`0xa06f`) struct size (304 B).
pub const CHANNEL_ALLOC_SIZE: usize = 304;

/// R470 `NVA06C`/`NVA06F_CTRL_CMD_GPFIFO_SCHEDULE` (`0xa06c_0101` / `0xa06f_0103`) size:
/// `{ bEnable: u8, bSkipSubmit: u8 }` (2 B; R580+ adds `bSkipEnable` -> 3 B).
pub const GPFIFO_SCHEDULE_SIZE: usize = 2;

/// R470 `UVM_MAP_EXTERNAL_ALLOCATION_PARAMS` (`0x21`) size (`UVM_MAX_GPUS = 32`).
pub const UVM_MAP_EXTERNAL_ALLOCATION_SIZE: usize = 0x4b0;

/// Byte offset of `rmStatus` inside R470 `UVM_MAP_EXTERNAL_ALLOCATION_PARAMS`.
pub const UVM_MAP_EXTERNAL_ALLOCATION_STATUS_OFFSET: usize = 0x4ac;

/// Kepler (`GK104` / `NV2080_CTRL_MC_ARCH_INFO_ARCHITECTURE_GK100`) architecture major ID.
pub const ARCH_KEPLER: u32 = 0x0e0;

/// Pascal (`GP100` / `NV2080_CTRL_MC_ARCH_INFO_ARCHITECTURE_GP100`) architecture major ID,
/// the first generation with MMU v2 and 2 MiB huge pages.
pub const ARCH_PASCAL: u32 = 0x130;

/// R470 (`470.256.02`) control parameter sizes that differ from the R580 control table.
///
/// Every size matches `kepler470_abi::find_method(cmd).param_size`.
pub const fn resized_control(cmd: u32) -> Option<u32> {
    match cmd {
        0x0000_0214 => Some(PROBED_IDS_SIZE as u32),
        0x0000_0a04 => Some(2_180),
        0x0080_0289 => Some(4),
        0x2080_012f => Some(904),
        0x2080_121b => Some(4_120),
        0x2080_1303 => Some(412),
        0x2080_3002 => Some(5_896),
        0xa06c_0101 => Some(GPFIFO_SCHEDULE_SIZE as u32),
        0xa06f_0103 => Some(GPFIFO_SCHEDULE_SIZE as u32),
        _ => None,
    }
}

/// Returns `true` when `provided` matches R470's 304-byte channel allocation struct for a
/// 580 channel class (`SIZE_580_CHANNEL_ALLOC`).
pub const fn is_channel_alloc_size(expected: usize, provided: usize) -> bool {
    expected == super::r620_translate::SIZE_580_CHANNEL_ALLOC && provided == CHANNEL_ALLOC_SIZE
}

/// Returns `true` when `len` is valid for `NV0000_CTRL_CMD_GPU_GET_PROBED_IDS` (`0x0000_0214`):
/// either exact R470 256-byte layout or R580+ >= 384-byte layout.
pub const fn is_probed_ids_len(len: usize) -> bool {
    len == PROBED_IDS_SIZE || len >= 384
}

/// Returns `true` for Kepler (`0x0e0`) GPUs.
pub const fn is_kepler_arch(arch: [u32; 3]) -> bool {
    arch[0] == ARCH_KEPLER
}

/// Returns `true` for Pascal+ GPUs supporting MMU v2 2 MiB huge pages (`arch[0] >= 0x130`).
/// Pre-Pascal GPUs (Kepler/Maxwell, MMU v1) only support 4 KiB and 64 KiB/128 KiB pages.
pub const fn supports_mmu_v2_huge_2m(arch: [u32; 3]) -> bool {
    arch[0] >= ARCH_PASCAL
}

/// Returns `true` when `NV_FUSE_STATUS_OPT_GPC` (`0x21c1c`) read a PRI fault (`0xbad0_0000..=0xbadf_ffff`),
/// indicating a Kepler GPU whose floorsweeping must be probed from `GPC_UNIT(gpc, 0x2608)`.
pub const fn fuse_opt_gpc_unmapped(fuse_word: u32) -> bool {
    is_pri_error_word(fuse_word)
}

/// GR info entries where GK104 (Kepler 1, SM 3.0, 192 CUDA cores/SMX) differs from the GV100
/// defaults in `fill_gr_info`.
pub const fn gk104_gr_info(idx: u32, sm_count: u32) -> Option<u32> {
    Some(match idx {
        0x00 => 0x8,
        0x14 | 0x15 | 0x16 | 0x19 | 0x1b | 0x25 => 4,
        0x17 | 0x1e | 0x2a => 2,
        0x18 | 0x1a | 0x1c | 0x1f | 0x20 | 0x28 | 0x2b | 0x2c..=0x2e => 1,
        0x1d => sm_count.saturating_mul(192),
        0x23 => 0,
        _ => return None,
    })
}

/// Report bit (`0x0000_0004`) that R470 `libcuda` asks `EXEC_REG_OPS` to clear on
/// `gk104_gr::SM_ESR_REPORT_MASK` (`0x41_9eac`) for every context it creates.
///
/// Note: upstream `gk104_gr` currently programs the raw `GK104_GRCTX_TPC` value
/// `0x0000_1f8f` without clearing this bit; runtime wiring must apply the clear to
/// the golden context before enabling this allowlist entry.
pub const SM_ESR_REPORT_CUDA_CLEARS: u32 = 0x0000_0004;

/// Bytes per `NV2080_CTRL_GPU_REG_OP`.
pub const REG_OP_SIZE: usize = 32;
/// Most register operations accepted in one `EXEC_REG_OPS` call; `libcuda` sends one.
pub const REG_OPS_MAX: u32 = 32;
const REG_OP_WRITE_32: u8 = 1;
const REG_OP_TYPE_GR_CTX: u8 = 1;
const REG_OP_STATUS_SUCCESS: u8 = 0x00;
const REG_OP_STATUS_UNSUPPORTED_OP: u8 = 0x08;

/// Kepler `NV2080_CTRL_CMD_GPU_EXEC_REG_OPS`: `params` is the 48-byte header
/// (`regOpCount` at `+20`), `ops` the nested `NV2080_CTRL_GPU_REG_OP` array.
///
/// Allows only the single context write clearing [`SM_ESR_REPORT_CUDA_CLEARS`] on
/// [`crate::gpu::gk104_gr::SM_ESR_REPORT_MASK`]. Everything else is refused: no
/// register is written on userspace's behalf.
pub fn exec_reg_ops(params: &[u8], ops: &mut [u8]) -> NvStatus {
    if params.len() < 48 {
        return status::INVALID_PARAM_STRUCT;
    }
    let count = le::idx::u32(params, 20);
    if count == 0 || count > REG_OPS_MAX || ops.len() < count as usize * REG_OP_SIZE {
        return status::INVALID_ARGUMENT;
    }
    let mut result = status::OK;
    for i in 0..count as usize {
        let at = i * REG_OP_SIZE;
        let supported = ops[at] == REG_OP_WRITE_32
            && ops[at + 1] == REG_OP_TYPE_GR_CTX
            && le::idx::u32(ops, at + 12) == gk104_gr::SM_ESR_REPORT_MASK
            && le::idx::u32(ops, at + 16) == 0
            && le::idx::u32(ops, at + 20) == 0
            && le::idx::u32(ops, at + 24) == 0
            && le::idx::u32(ops, at + 28) == SM_ESR_REPORT_CUDA_CLEARS;
        ops[at + 2] = if supported {
            REG_OP_STATUS_SUCCESS
        } else {
            result = status::NOT_SUPPORTED;
            REG_OP_STATUS_UNSUPPORTED_OP
        };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rmapi::kepler470_abi;

    /// The request captured from R470 `libcuda` on a K4200.
    fn cuda_request() -> ([u8; 48], [u8; REG_OP_SIZE]) {
        let mut params = [0u8; 48];
        params[20] = 1;
        let mut op = [0u8; REG_OP_SIZE];
        op[0] = REG_OP_WRITE_32;
        op[1] = REG_OP_TYPE_GR_CTX;
        le::set::u32(&mut op, 12, gk104_gr::SM_ESR_REPORT_MASK);
        le::set::u32(&mut op, 28, SM_ESR_REPORT_CUDA_CLEARS);
        (params, op)
    }

    #[test]
    fn reg_ops_allow_only_the_golden_cuda_context_write() {
        let (params, mut op) = cuda_request();
        assert_eq!(exec_reg_ops(&params, &mut op), status::OK);
        assert_eq!(op[2], REG_OP_STATUS_SUCCESS);

        for (at, val) in [(0, 0), (1, 0), (12, 0xa4), (20, 4), (28, 0xff)] {
            let (params, mut op) = cuda_request();
            op[at] = val;
            assert_eq!(
                exec_reg_ops(&params, &mut op),
                status::NOT_SUPPORTED,
                "byte {at}"
            );
            assert_eq!(op[2], REG_OP_STATUS_UNSUPPORTED_OP, "byte {at}");
        }
    }

    #[test]
    fn reg_ops_refuse_bad_counts_and_short_buffers() {
        let (mut params, mut op) = cuda_request();
        assert_eq!(
            exec_reg_ops(&params[..47], &mut op),
            status::INVALID_PARAM_STRUCT
        );
        assert_eq!(
            exec_reg_ops(&params, &mut op[..31]),
            status::INVALID_ARGUMENT
        );
        for count in [0, 2, 33] {
            params[20] = count;
            assert_eq!(exec_reg_ops(&params, &mut op), status::INVALID_ARGUMENT);
        }
    }

    #[test]
    fn resized_controls_match_kepler470_abi_catalogue() {
        let expected = [
            (0x0000_0214, 256),
            (0x0000_0a04, 2_180),
            (0x0080_0289, 4),
            (0x2080_012f, 904),
            (0x2080_121b, 4_120),
            (0x2080_1303, 412),
            (0x2080_3002, 5_896),
            (0xa06c_0101, 2),
            (0xa06f_0103, 2),
        ];
        for (cmd, size) in expected {
            assert_eq!(resized_control(cmd), Some(size), "cmd {cmd:#x}");
            let method = kepler470_abi::find_method(cmd).expect("present in 470 catalogue");
            assert_eq!(method.param_size, size, "catalogue size for {cmd:#x}");
        }
        assert_eq!(resized_control(0xdead_beef), None);
    }

    #[test]
    fn arch_and_size_predicates_match_kepler_and_r580_contracts() {
        assert!(is_kepler_arch([0x0e0, 0x04, 0xa2]));
        assert!(!is_kepler_arch([0x140, 0x00, 0xa1]));
        assert!(!supports_mmu_v2_huge_2m([0x0e0, 0x04, 0xa2]));
        assert!(!supports_mmu_v2_huge_2m([0x110, 0x07, 0xa2]));
        assert!(supports_mmu_v2_huge_2m([0x130, 0x00, 0xa1]));
        assert!(supports_mmu_v2_huge_2m([0x140, 0x00, 0xa1]));

        assert!(is_channel_alloc_size(
            super::super::r620_translate::SIZE_580_CHANNEL_ALLOC,
            CHANNEL_ALLOC_SIZE
        ));
        assert!(!is_channel_alloc_size(
            super::super::r620_translate::SIZE_580_CHANNEL_ALLOC,
            CHANNEL_ALLOC_SIZE - 1
        ));

        assert!(is_probed_ids_len(256));
        assert!(!is_probed_ids_len(383));
        assert!(is_probed_ids_len(384));

        assert!(fuse_opt_gpc_unmapped(0xbadf_1000));
        assert!(!fuse_opt_gpc_unmapped(0x0000_0000));
    }

    #[test]
    fn gk104_gr_info_reports_k4200_and_k5000_geometry() {
        // K4200: 7 SMs -> 1344 cores; K5000: 8 SMs -> 1536 cores.
        assert_eq!(gk104_gr_info(0x1d, 7), Some(1344));
        assert_eq!(gk104_gr_info(0x1d, 8), Some(1536));
        assert_eq!(gk104_gr_info(0x1d, u32::MAX), Some(u32::MAX));
        assert_eq!(gk104_gr_info(0x23, 7), Some(0));
        assert_eq!(gk104_gr_info(0x14, 7), Some(4));
        assert_eq!(gk104_gr_info(0x17, 7), Some(2));
        assert_eq!(gk104_gr_info(0xff, 7), None);
    }
}
