//! L2 Cache Way Partitioning & Persisting L2 (`EVICT_LAST` / `RML2MaxWaysSysmem`).
//!
//! Controls hardware L2 set-management registers (`NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2` / `_3`)
//! to support `cudaDeviceSetLimit(cudaLimitPersistingL2CacheSize)` and
//! `cudaAccessPropertyPersisting` (pinning hot tensors / KV-cache in L2) as well as
//! `RML2MaxWaysSysmem` way limits.

use crate::gpu::bar0_poll::read32_checked_gpu_lost;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2` (L2 max ways for EVICT_LAST / persisting lines).
pub const NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2: u32 = 0x0017_e2a8;
/// `NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3` (L2 max ways for sysmem / peer traffic).
pub const NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3: u32 = 0x0017_e2ac;

/// GV100 Tesla V100 L2 geometry: 6 MiB total, 16-way set-associative.
pub const GV100_L2_TOTAL_BYTES: u32 = 6 * 1024 * 1024;
pub const GV100_L2_TOTAL_WAYS: u8 = 16;

/// Per-GPU L2 persisting way reservation controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2CachePartition {
    pub total_l2_bytes: u32,
    pub total_ways: u8,
    pub max_persisting_ways: u8,
    pub active_persisting_ways: u8,
    pub max_sysmem_ways: u8,
}

impl Default for L2CachePartition {
    fn default() -> Self {
        Self::gv100()
    }
}

impl L2CachePartition {
    pub const fn gv100() -> Self {
        Self {
            total_l2_bytes: GV100_L2_TOTAL_BYTES,
            total_ways: GV100_L2_TOTAL_WAYS,
            max_persisting_ways: 12, // up to 75% of L2 (4.5 MiB)
            active_persisting_ways: 0,
            max_sysmem_ways: 16,
        }
    }

    /// Programs `NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2` for the requested persisting L2 byte budget.
    /// Returns the actual quantized persisting L2 size in bytes.
    pub fn set_persisting_l2_bytes(
        &mut self,
        io: &mut impl RegisterIo,
        requested_bytes: u32,
    ) -> Result<u32, NvStatus> {
        if self.total_ways == 0 {
            return Err(NvStatus(0x40));
        }
        let bytes_per_way = self.total_l2_bytes / u32::from(self.total_ways);
        if bytes_per_way == 0 {
            return Err(NvStatus(0x40));
        }
        let max_ways = self.max_persisting_ways.min(self.total_ways).min(0x1f);
        let max_bytes = bytes_per_way.saturating_mul(u32::from(max_ways));
        if requested_bytes > max_bytes {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        let ways = u64::from(requested_bytes).div_ceil(u64::from(bytes_per_way)) as u8;
        let clamped_ways = ways.min(max_ways);

        let cur = read32_checked_gpu_lost(io, NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2)?;
        let next = (cur & !0x001f_0000) | ((u32::from(clamped_ways) & 0x1f) << 16);
        io.write32(NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2, next)?;
        self.active_persisting_ways = clamped_ways;
        Ok(bytes_per_way.saturating_mul(u32::from(clamped_ways)))
    }

    /// Programs `RML2MaxWaysSysmem` (`NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3`).
    pub fn set_max_sysmem_ways(
        &mut self,
        io: &mut impl RegisterIo,
        ways: u8,
    ) -> Result<(), NvStatus> {
        if ways == 0 || ways > self.total_ways || ways > 0x1f {
            return Err(NvStatus(0x1f));
        }
        let cur = read32_checked_gpu_lost(io, NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3)?;
        let next = (cur & !0x1f) | (u32::from(ways) & 0x1f);
        io.write32(NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3, next)?;
        self.max_sysmem_ways = ways;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockL2Regs {
        mgmt2: u32,
        mgmt3: u32,
    }

    impl RegisterIo for MockL2Regs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2 => Ok(self.mgmt2),
                NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3 => Ok(self.mgmt3),
                _ => Ok(0),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_2 => self.mgmt2 = value,
                NV_PLTCG_LTCS_LTSS_TSTG_SET_MGMT_3 => self.mgmt3 = value,
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn programs_persisting_l2_ways_and_sysmem_cap() {
        let mut regs = MockL2Regs { mgmt2: 0, mgmt3: 0 };
        let mut l2 = L2CachePartition::gv100();
        let actual = l2
            .set_persisting_l2_bytes(&mut regs, 3 * 1024 * 1024)
            .unwrap();
        assert_eq!(actual, 3 * 1024 * 1024);
        assert_eq!(l2.active_persisting_ways, 8);
        assert_eq!((regs.mgmt2 >> 16) & 0x1f, 8);

        assert_eq!(
            l2.set_persisting_l2_bytes(&mut regs, 5 * 1024 * 1024),
            Err(NvStatus(0x1f))
        );
        l2.set_max_sysmem_ways(&mut regs, 10).unwrap();
        assert_eq!(regs.mgmt3 & 0x1f, 10);

        let mut wide = L2CachePartition::gv100();
        wide.total_ways = 64;
        assert_eq!(wide.set_max_sysmem_ways(&mut regs, 32), Err(NvStatus(0x1f)));

        regs.mgmt2 = u32::MAX;
        regs.mgmt3 = u32::MAX;
        assert_eq!(
            l2.set_persisting_l2_bytes(&mut regs, 1024 * 1024),
            Err(NvStatus(0x0f))
        );
        assert_eq!(l2.set_max_sysmem_ways(&mut regs, 8), Err(NvStatus(0x0f)));

        l2.total_ways = 0;
        assert_eq!(
            l2.set_persisting_l2_bytes(&mut regs, 0),
            Err(NvStatus(0x40))
        );
    }

    #[test]
    fn l2_cache_rmw_fails_closed_on_pri_errors_without_writing_or_mutating() {
        for pri in [0xbad0_0000, 0xbadf_5040] {
            let mut regs = MockL2Regs {
                mgmt2: pri,
                mgmt3: pri,
            };
            let mut l2 = L2CachePartition::gv100();
            assert_eq!(
                l2.set_persisting_l2_bytes(&mut regs, 1024 * 1024),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.mgmt2, pri);
            assert_eq!(l2.active_persisting_ways, 0);

            assert_eq!(
                l2.set_max_sysmem_ways(&mut regs, 8),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(regs.mgmt3, pri);
            assert_eq!(l2.max_sysmem_ways, 16);
        }
    }
}
