//! Actual selected OBJHAL metadata, 030179 BOOT/HAL binding, and Maxwell/Pascal
//! Pre-GSP Boot, MMU v1/v2, ACR/PMU/SEC2/GR/FECS, and FIFO/CCSR/PBDMA HAL.
//!
//! All algorithms, register offsets, and bit encodings below are ported directly
//! from REA of `nv-kernel.o_binary` (580.178.04) and verified against Unicorn
//! binary oracles (`tools/oracle_maxwell_pascal.py`).

use core::num::NonZeroU64;
use nv_rs_abi::NvStatus;

include!("legacy_hal_data.rs");

pub trait Io {
    fn store_gpu(&mut self, offset: u16, width: u8, value: u64) -> Result<(), NvStatus>;
}

pub struct LegacyHal {
    base: NonZeroU64,
    index: u32,
    image: [u8; 0x50],
}

impl LegacyHal {
    /// Original 006656 root-form object; typed shared Rust registry owns parent
    /// links and lifetime instead of a fabricated native C++ parent.
    pub fn gv100(base: NonZeroU64) -> Result<Self, NvStatus> {
        Self::selected(base, 0x23)
    }
    /// Shared original006656 root metadata, with an actually registered HAL.
    pub fn selected(base: NonZeroU64, index: u32) -> Result<Self, NvStatus> {
        if !matches!(index, 0x20 | 0x23) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        base.get().checked_add(0x50).ok_or(NvStatus(0x40))?;
        let mut object = Self {
            base,
            index,
            image: [0; 0x50],
        };
        for (offset, value) in [
            (0, 0x05ea39a0),
            (8, 0x05ea39b8),
            (0x10, base.get() + 8),
            (0x38, base.get() + 8),
            (0x40, base.get()),
            (0x48, SETUP_IDENTITY),
        ] {
            crate::le::idx::put_u64(&mut object.image, offset, value);
        }
        Ok(object)
    }

    pub fn logical_base(&self) -> NonZeroU64 {
        self.base
    }

    pub fn image(&self) -> &[u8; 0x50] {
        &self.image
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn setup_labels(&self) -> &'static [u64; 2] {
        &SETUP
    }

    pub fn interface_labels(&self) -> &'static [u64; 205] {
        &INTERFACES
    }

    /// Exact 030179 store/order with 034616/034617 selection. Only this actual
    /// registered HAL exists in the supplied selected owner; no other factory
    /// slot is invented. Missing match is executed original 56, not unavailable.
    pub fn bind_boot<B: Io>(
        &self,
        io: &mut B,
        boot0: u32,
        boot42: u32,
        soc_chip_id: u32,
    ) -> Result<NvStatus, NvStatus> {
        let key = if soc_chip_id == 0 { boot0 } else { soc_chip_id };
        io.store_gpu(0xde0, 32, u64::from(boot0))?;
        io.store_gpu(0xde4, 32, u64::from(boot42))?;
        let mut slots = [false; 113];
        slots[self.index as usize] = true;
        let Some(index) = crate::hardware::chip_dispatch(key, boot42, &slots) else {
            return Ok(NvStatus(0x56));
        };
        if index != self.index as usize {
            return Err(NvStatus(0x40));
        }
        io.store_gpu(0x9e8, 32, index as u64)?;
        io.store_gpu(0x1e68, 64, self.base.get())?;
        Ok(NvStatus::OK)
    }

    /// Multi-architecture HAL binding (Maxwell, Pascal, Volta, Turing, Ampere+) generalizing
    /// `bind_boot` off hardcoded GV100 slot 35.
    pub fn bind_boot_multi_arch<B: Io>(
        &self,
        io: &mut B,
        boot0: u32,
        boot42: u32,
        soc_chip_id: u32,
    ) -> Result<usize, NvStatus> {
        let key = if soc_chip_id == 0 { boot0 } else { soc_chip_id };
        io.store_gpu(0xde0, 32, u64::from(boot0))?;
        io.store_gpu(0xde4, 32, u64::from(boot42))?;
        let slots = [true; 113];
        let Some(index) = crate::hardware::chip_dispatch(key, boot42, &slots) else {
            return Err(NvStatus(0x56));
        };
        io.store_gpu(0x9e8, 32, index as u64)?;
        io.store_gpu(0x1e68, 64, self.base.get())?;
        Ok(index)
    }
}

/// Kepler (`GK104`..`GK107`), Maxwell (`GM107`..`GM206`) & Pascal (`GP100`..`GP108`)
/// chip identification and HAL capability profiles. Kepler identity is sourced from
/// the NVIDIA 470.256.02 oracle and kept in a separate profile table; its pre-GSP
/// HAL is refused before any register write or firmware request.
pub mod chip {
    use super::{KEPLER_PROFILES, MAXWELL_PASCAL_PROFILES};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ChipId {
        Gk104,
        Gk106,
        Gk107,
        Gm107,
        Gm108,
        Gm200,
        Gm204,
        Gm206,
        Gp100,
        Gp102,
        Gp104,
        Gp106,
        Gp107,
        Gp108,
    }

    impl ChipId {
        /// Kepler GK10x (`PMC_BOOT_42` arch `0x0e`, impls 4/6/7). These parts
        /// predate the 580.178.04 baseline; identity/classes come from 470.256.02
        /// and the pre-GSP boot path refuses them with `-EOPNOTSUPP`.
        pub const fn is_kepler(self) -> bool {
            matches!(self, Self::Gk104 | Self::Gk106 | Self::Gk107)
        }

        pub const fn is_maxwell(self) -> bool {
            matches!(
                self,
                Self::Gm107 | Self::Gm108 | Self::Gm200 | Self::Gm204 | Self::Gm206
            )
        }

        pub const fn is_maxwell_gen1(self) -> bool {
            matches!(self, Self::Gm107 | Self::Gm108)
        }

        /// Whether the chip has the PCIe P2P mailbox (`NV_P2P`, `0x139000`). On these four stock's
        /// `_nv005953rm` / `_nv005902rm` install mailbox functions that touch no register, and on
        /// a Tesla M10 and a Quadro K1200 (GM107) the registers answer with a PRI error.
        pub const fn has_p2p_mailbox(self) -> bool {
            !matches!(self, Self::Gm107 | Self::Gm108 | Self::Gp107 | Self::Gp108)
        }

        /// Maxwell/Pascal lack Volta's `0xc361` doorbell (`_nv040435rm`) and use BAR1 USERD
        /// (`GP_PUT` at `+0x8c`, `_nv027839rm`). Kepler's USERD path is not established by
        /// the 470 REA yet, so it stays false until ported.
        pub const fn uses_bar1_userd(self) -> bool {
            !self.is_kepler()
        }

        /// Maxwell/Pascal do not support Volta SCG subcontexts (`VEID != 0`).
        pub const fn has_scg_subcontexts(self) -> bool {
            false
        }

        /// Per-chip pre-GSP firmware pack name for Maxwell/Pascal bring-up.
        /// Kepler has no 580.178.04 pack; its name is an identifier only.
        pub const fn firmware_pack_name(self) -> &'static str {
            match self {
                Self::Gk104 | Self::Gk106 | Self::Gk107 => "kepler.fw",
                Self::Gm107 | Self::Gm108 | Self::Gm200 | Self::Gm204 | Self::Gm206 => "gm20x.fw",
                Self::Gp100 => "gp100.fw",
                Self::Gp102 | Self::Gp104 | Self::Gp106 | Self::Gp107 | Self::Gp108 => "gp10x.fw",
            }
        }

        /// NUL-terminated `dev_err` text when this chip's pre-GSP pack is not loaded.
        /// Names the `request_firmware` path and `tools/extract_gv100_firmware.py`.
        pub const fn missing_firmware_log(self) -> &'static [u8] {
            match self {
                Self::Gk104 | Self::Gk106 | Self::Gk107 => {
                    b"pre-gsp firmware: Kepler GK10x has no 580.178.04 pack; the 470.256.02 HAL port has not landed, so first open is refused with -EOPNOTSUPP before firmware is requested\0"
                }
                Self::Gm107 | Self::Gm108 | Self::Gm200 | Self::Gm204 | Self::Gm206 => {
                    b"pre-gsp firmware: nvidia-rs/580.178.04/gm20x.fw failed; extract with tools/extract_gv100_firmware.py --family gm20x, then copy target/firmware/nvidia-rs to /lib/firmware (docs/INSTALL.md)\0"
                }
                Self::Gp100 => {
                    b"pre-gsp firmware: nvidia-rs/580.178.04/gp100.fw failed; extract with tools/extract_gv100_firmware.py --family gp100, then copy target/firmware/nvidia-rs to /lib/firmware (docs/INSTALL.md)\0"
                }
                Self::Gp102 | Self::Gp104 | Self::Gp106 | Self::Gp107 | Self::Gp108 => {
                    b"pre-gsp firmware: nvidia-rs/580.178.04/gp10x.fw failed; extract with tools/extract_gv100_firmware.py --family gp10x, then copy target/firmware/nvidia-rs to /lib/firmware (docs/INSTALL.md)\0"
                }
            }
        }

        /// NUL-terminated `dev_err` text when this chip's runtime comes up without compute.
        ///
        /// The GP100 path starts neither FECS nor GPCCS, so nothing on the graphics runlist
        /// ever runs: `nvidia-smi` works, but a CUDA program waits forever in
        /// `cuDevicePrimaryCtxRetain` with no other sign of the reason (#1649).
        pub const fn no_compute_log(self) -> Option<&'static [u8]> {
            match self {
                Self::Gp100 => Some(
                    b"CUDA does not run on GP100 yet: nvidia-smi works, but creating a CUDA context hangs or fails because FECS and GPCCS are not started\0",
                ),
                _ => None,
            }
        }

        /// REA-verified 580.178.04 `(acr_hs_bundle, acr_sig_bundle)` pair for Maxwell/Pascal
        /// (`_nv016827rm`/`_nv016823rm` GM20x, `_nv016828rm`/`_nv016825rm` GP100, `_nv016888rm` GP10x),
        /// or `None` on GM107/GM108 which do not support ACR (`_nv016915rm`).
        pub const fn acr_firmware_bundles(self) -> Option<(u32, u32)> {
            match self {
                // Kepler GK10x: ACR/SEC2 absent on GK107 (470 REA B3); no 580 pack.
                Self::Gk104 | Self::Gk106 | Self::Gk107 => None,
                Self::Gm107 | Self::Gm108 => None,
                Self::Gm200 | Self::Gm204 | Self::Gm206 => Some((0x0114_32b8, 0x0114_3200)),
                Self::Gp100 => Some((0x0114_3290, 0x0114_31b8)),
                Self::Gp102 | Self::Gp104 | Self::Gp106 | Self::Gp107 | Self::Gp108 => {
                    Some((0x0114_3150, 0x0114_3150))
                }
            }
        }

        pub const fn is_maxwell_gen2(self) -> bool {
            matches!(self, Self::Gm200 | Self::Gm204 | Self::Gm206)
        }

        pub const fn is_pascal(self) -> bool {
            matches!(
                self,
                Self::Gp100 | Self::Gp102 | Self::Gp104 | Self::Gp106 | Self::Gp107 | Self::Gp108
            )
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum MmuVersion {
        /// Maxwell 2-level MMU v1 (`gmmuFmtIsVersionSupported_GM10X`, `_nv040784rm`).
        V1 = 1,
        /// Pascal 5-level MMU v2 (`gmmuFmtIsVersionSupported_GP10X`, `_nv040785rm`).
        V2 = 2,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum AcrFalconTarget {
        /// GM107 / GM108: ACR not supported (`_nv016915rm` returns `0x56`).
        None,
        /// GM200..GM206 (`_nv016827rm`) & GP100 (`_nv016828rm`): ACR runs on PMU (`0x10a000`).
        Pmu,
        /// GP102..GP108 (`_nv016888rm`): ACR runs on SEC2 (`0x87000`).
        Sec2,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ChipProfile {
        pub id: ChipId,
        pub hal_index: u32,
        pub arch: u8,
        pub impl_id: u8,
        pub mmu_version: MmuVersion,
        pub va_bits: u8,
        pub supports_sparse: bool,
        pub supports_per_vas_big_page: bool,
        pub acr_target: AcrFalconTarget,
        pub acr_bundle_offset: u32,
        pub pmu_pri_reset: bool,
        pub runlist_entry_bytes: u8,
        pub max_channels: u32,
        pub fault_buffer_class: u32,
        pub gr_class: u32,
        pub compute_class: u32,
        pub copy_class: u32,
        pub gpfifo_class: u32,
    }

    pub fn profile_for_hal_index(hal_index: u32) -> Option<&'static ChipProfile> {
        let mut i = 0;
        while i < MAXWELL_PASCAL_PROFILES.len() {
            if MAXWELL_PASCAL_PROFILES[i].hal_index == hal_index {
                return Some(&MAXWELL_PASCAL_PROFILES[i]);
            }
            i += 1;
        }
        let mut i = 0;
        while i < KEPLER_PROFILES.len() {
            if KEPLER_PROFILES[i].hal_index == hal_index {
                return Some(&KEPLER_PROFILES[i]);
            }
            i += 1;
        }
        None
    }

    pub fn profile_for_arch_impl(arch: u8, impl_id: u8) -> Option<&'static ChipProfile> {
        let mut i = 0;
        while i < MAXWELL_PASCAL_PROFILES.len() {
            let p = &MAXWELL_PASCAL_PROFILES[i];
            if p.arch == arch && p.impl_id == impl_id {
                return Some(p);
            }
            i += 1;
        }
        let mut i = 0;
        while i < KEPLER_PROFILES.len() {
            let p = &KEPLER_PROFILES[i];
            if p.arch == arch && p.impl_id == impl_id {
                return Some(p);
            }
            i += 1;
        }
        None
    }

    /// Decode `NV_PMC_BOOT_0` (`0x000000`) / `NV_PMC_BOOT_42` (`0x0000a8` for
    /// Maxwell/Pascal, `0x000a00` for Kepler) into a chip profile. `boot_0[28:24]`
    /// is arch (`0x0e` Kepler, `0x11`/`0x12`/`0x13` Maxwell/Pascal) and
    /// `boot_0[23:20]` is impl; when `boot_42` is populated, `boot_42[28:24]` /
    /// `[23:20]` carry the same fields. A `boot_42` that is not a register value is
    /// ignored: GK107's `0xa8` reads `0xbad0011f`, so Kepler identity comes from
    /// `boot_0` or the `0xa00` word, never `0xa8`.
    pub fn profile_for_pmc_boot(boot0: u32, boot42: u32) -> Option<&'static ChipProfile> {
        let readable = boot42 != u32::MAX && (boot42 >> 20) != 0xbad;
        let word = if readable && (boot42 >> 24) & 0x1f != 0 {
            boot42
        } else {
            boot0
        };
        let arch = ((word >> 24) & 0x1f) as u8;
        let impl_id = ((word >> 20) & 0x0f) as u8;
        profile_for_arch_impl(arch, impl_id)
    }

    pub fn profile_for_chip(id: ChipId) -> &'static ChipProfile {
        let mut i = 0;
        while i < MAXWELL_PASCAL_PROFILES.len() {
            if MAXWELL_PASCAL_PROFILES[i].id == id {
                return &MAXWELL_PASCAL_PROFILES[i];
            }
            i += 1;
        }
        let mut i = 0;
        while i < KEPLER_PROFILES.len() {
            if KEPLER_PROFILES[i].id == id {
                return &KEPLER_PROFILES[i];
            }
            i += 1;
        }
        &MAXWELL_PASCAL_PROFILES[0]
    }
}

/// Shared MMIO operation record for offline-verifiable register traces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioOp {
    Write32 { reg: u32, val: u32 },
    Read32 { reg: u32 },
    Poll32 { reg: u32, mask: u32, expect: u32 },
}

/// A BAR0 word that is not the all-ones or `0xbad*` unreadable pattern.
pub const fn readable_u32(value: u32) -> bool {
    value != u32::MAX && value >> 20 != 0xbad
}

/// Maxwell MMU v1 (`GM107`–`GM206`) page table formats, walker, instance-block PDB,
/// and TLB invalidation.
///
/// REA symbols in `nv-kernel.o_binary` (580.178.04):
/// - `_nv040784rm`: `gmmuFmtIsVersionSupported_GM10X` (`version == 1`)
/// - `_nv040761rm`: `gmmuFmtInitLevels_GM10X` (2-level dual 64K/128K + 4K, 40-bit VA)
/// - `_nv040765rm`: `gmmuFmtInitPdeMulti_GM10X` (8-byte dual PDE)
/// - `_nv040769rm`: `gmmuFmtInitPde_GM10X` (no-op on v1)
/// - `_nv040780rm`: `gmmuFmtInitPte_GM10X` (8-byte PTE)
/// - `_nv040750rm`: `gmmuFmtInitCaps_GM107` (sparse = false)
/// - `_nv040752rm`: `gmmuFmtInitCaps_GM20X` (sparse = true)
/// - `_nv040835rm`: `gmmuInstBlkInitPdb_GM107`
/// - `_nv040836rm`: `gmmuInstBlkInitPdb_GM20X` (adds per-VAS big page size bit 11)
/// - `_nv040839rm`: `gmmuInstBlkInitVaLimit_GM10X`
/// - `_nv040940rm`: `gmmuInvalidateTlbPdb_GM10X` (`0x100cb8` only)
/// - `_nv040639rm`: wait for `0x100c80` bits 23:16 (`PRI_FIFO_SPACE`) nonzero, before the trigger
/// - `_nv040663rm`: `gmmuInvalidateTlbTrigger_GM10X` (`0x100cbc`, then `0x100c80` bit 15 set)
pub mod mmu_v1 {
    use super::chip::ChipId;
    use super::MmioOp;
    use nv_rs_abi::NvStatus;

    /// The two `NV_PFB_PRI_MMU_CTRL` waits are the same on Maxwell and Pascal: stock installs
    /// `_nv040639rm` (HAL slot `0x160`, wait for `PRI_FIFO_SPACE` nonzero) and `_nv040663rm`
    /// (slot `0x168`, trigger then wait for `PRI_FIFO_EMPTY` set) for both families.
    pub use super::mmu_v2_pascal::{invalidate_space, MMU_CTRL_PRI_FIFO_EMPTY};

    pub const NV_PFB_PRI_MMU_CTRL: u32 = 0x0010_0c80;
    /// `NV_PFB_PRI_MMU_CTRL_VM_PG_SIZE` (bit 0): `0` = 128 KiB big pages, `1` = 64 KiB.
    /// GM10x lacks GM20x's per-VAS bit 11 (`0x800`), so bit 0 selects big-page size
    /// globally across the MMU (`_nv045759rm`, MIT nouveau `fb/gf100.c`).
    pub const MMU_CTRL_VM_PG_SIZE_64K: u32 = 1 << 0;
    /// GM10x broadcast LTC big-page control (`LTC_BROADCAST` `0x17e000` + `0x264`,
    /// reached via `_nv045002rm(..., 0xffffffff)` in `_nv045759rm`, MIT nouveau `ltc/gm107.c`).
    pub const NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL: u32 = 0x0017_e264;
    /// Bit 1 of [`NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL`]: `1` = 128 KiB big pages, `0` = 64 KiB.
    pub const LTC_BIG_PAGE_128K: u32 = 1 << 1;
    pub const NV_PFB_PRI_MMU_INVALIDATE_PDB: u32 = 0x0010_0cb8;
    pub const NV_PFB_PRI_MMU_INVALIDATE: u32 = 0x0010_0cbc;
    /// `_nv041678rm`: `NV_PFB_CSTATUS` / `NV_USABLE_FB_SIZE_IN_MB` (`reg << 20`).
    pub const NV_PFB_CSTATUS_VRAM_MB: u32 = 0x0011_83a4;
    /// `_nv027839rm`: BAR1 USERD `GP_PUT` register offset on Maxwell/Pascal.
    pub const USERD_GP_PUT_OFFSET: u32 = 0x8c;
    /// `_nv028142rm`: `NV_PTOP_DEVICE_INFO(0)` base register for runlist discovery.
    pub const NV_PTOP_DEVICE_INFO_BASE: u32 = 0x0002_2700;

    /// Exact `_nv041678rm` VRAM size calculation: `u64::from(reg) << 20` (1 MiB units).
    #[inline]
    pub const fn vram_bytes_from_cstatus(reg: u32) -> Option<u64> {
        if reg == 0 || reg == u32::MAX {
            None
        } else {
            Some((reg as u64) << 20)
        }
    }

    /// 2-level 40-bit Maxwell MMU v1 page-table index decomposition (`walk_or_alloc_v1`)
    /// for a 4 KiB page at `va` with `big_page_shift` (`16` = 64 KiB, `17` = 128 KiB).
    /// Returns `(pde_index, small_pte_index)`.
    #[inline]
    pub const fn walk_index_4k(va: u64, big_page_shift: u8) -> Option<(usize, usize)> {
        if big_page_shift != 16 && big_page_shift != 17 {
            return None;
        }
        let pde_shift = (big_page_shift as u64) + 10;
        let pde_idx = ((va >> pde_shift) & ((1u64 << (40 - pde_shift)) - 1)) as usize;
        let pte_bits = pde_shift - 12;
        let pte_idx = ((va >> 12) & ((1u64 << pte_bits) - 1)) as usize;
        Some((pde_idx, pte_idx))
    }

    pub const NV_MMU_PTE_KIND_PITCH: u8 = 0x00;
    pub const NV_MMU_PTE_KIND_SMSKED_MESSAGE: u8 = 0xca;

    /// Exact `_nv040784rm`: Maxwell supports MMU version 1 only.
    pub const fn is_version_supported(version: u32) -> bool {
        version == 1
    }

    /// Exact `_nv040750rm` (GM107/GM108 -> false) vs `_nv040752rm` (GM20X -> true).
    pub const fn supports_sparse(chip: ChipId) -> bool {
        matches!(chip, ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206)
    }

    /// Observed before/after BAR0 values from [`init_gm10x_big_page_128k`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Gm10xBigPageInit {
        pub mmu_ctrl_before: u32,
        pub mmu_ctrl_after: u32,
        pub ltc_ctrl_before: u32,
        pub ltc_ctrl_after: u32,
    }

    const BAR0_ACCESS_FAILED: NvStatus = NvStatus(0xffff);

    const fn valid_bar0(value: u32) -> bool {
        value != u32::MAX && (value >> 20) != 0xbad
    }

    /// Programs GM10x (GM107/GM108) into 128 KiB big-page mode, matching stock 580.178.04
    /// `_nv045759rm` (`defaultBigPageSize = 0x20000`) and MIT nouveau `gf100_fb_init_page` /
    /// `gm107_ltc_init`:
    /// - clears bit 0 (`MMU_CTRL_VM_PG_SIZE_64K`) of `NV_PFB_PRI_MMU_CTRL` (`0x100c80`);
    /// - sets bit 1 (`LTC_BIG_PAGE_128K`) of broadcast LTC `+0x264` (`0x17e264`).
    ///
    /// Non-GM10x chips (including GM20x, which uses per-PDB bit 11 via `_nv045760rm`, and
    /// Pascal+) return `Ok(None)` without touching BAR0. Already-configured cards skip writes
    /// idempotently. Both initial registers are read and validated before either write so an
    /// unreadable BAR0 value (`0xffff_ffff` or `0xbad*`) fails without mutating hardware; if
    /// `MMU_CTRL` is updated and a valid LTC readback confirms the LTC write did not latch,
    /// `MMU_CTRL` is best-effort restored to its prior value before returning the error
    /// (unreadable / bus-fault readbacks fail immediately without speculative rollback).
    pub fn init_gm10x_big_page_128k(
        chip: ChipId,
        io: &mut impl crate::gpu::registers::RegisterIo,
    ) -> Result<Option<Gm10xBigPageInit>, NvStatus> {
        if !chip.is_maxwell_gen1() {
            return Ok(None);
        }
        let mmu_before = io.read32(NV_PFB_PRI_MMU_CTRL)?;
        let ltc_before = io.read32(NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL)?;
        if !valid_bar0(mmu_before) || !valid_bar0(ltc_before) {
            return Err(BAR0_ACCESS_FAILED);
        }

        let mmu_changed = mmu_before & MMU_CTRL_VM_PG_SIZE_64K != 0;
        let mmu_after = if mmu_changed {
            io.write32(NV_PFB_PRI_MMU_CTRL, mmu_before & !MMU_CTRL_VM_PG_SIZE_64K)?;
            let back = io.read32(NV_PFB_PRI_MMU_CTRL)?;
            if !valid_bar0(back) || back & MMU_CTRL_VM_PG_SIZE_64K != 0 {
                return Err(BAR0_ACCESS_FAILED);
            }
            back
        } else {
            mmu_before
        };

        let ltc_after = if ltc_before & LTC_BIG_PAGE_128K == 0 {
            io.write32(
                NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL,
                ltc_before | LTC_BIG_PAGE_128K,
            )?;
            let back = io.read32(NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL)?;
            if !valid_bar0(back) {
                return Err(BAR0_ACCESS_FAILED);
            }
            if back & LTC_BIG_PAGE_128K == 0 {
                if mmu_changed {
                    let _ = io.write32(NV_PFB_PRI_MMU_CTRL, mmu_before);
                }
                return Err(BAR0_ACCESS_FAILED);
            }
            back
        } else {
            ltc_before
        };

        Ok(Some(Gm10xBigPageInit {
            mmu_ctrl_before: mmu_before,
            mmu_ctrl_after: mmu_after,
            ltc_ctrl_before: ltc_before,
            ltc_ctrl_after: ltc_after,
        }))
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LevelFmt {
        pub virt_addr_bit_lo: u8,
        pub virt_addr_bit_hi: u8,
        pub entry_size: u8,
        pub num_sub_levels: u8,
        pub is_page_table: bool,
    }

    /// Exact `_nv040761rm` (`gmmuFmtInitLevels_GM10X`).
    /// `big_page_shift` MUST be 16 (64 KiB) or 17 (128 KiB).
    pub const fn init_levels_gm10x(big_page_shift: u8) -> Result<[LevelFmt; 3], NvStatus> {
        if big_page_shift != 16 && big_page_shift != 17 {
            return Err(NvStatus(0x1f)); // NV_ERR_INVALID_ARGUMENT
        }
        Ok([
            // Level 0: PDE (dual big+small)
            LevelFmt {
                virt_addr_bit_lo: big_page_shift + 10,
                virt_addr_bit_hi: 39,
                entry_size: 8,
                num_sub_levels: 2,
                is_page_table: false,
            },
            // Level 1: Big PTE (64 KiB or 128 KiB)
            LevelFmt {
                virt_addr_bit_lo: big_page_shift,
                virt_addr_bit_hi: big_page_shift + 9,
                entry_size: 8,
                num_sub_levels: 0,
                is_page_table: true,
            },
            // Level 2: Small PTE (4 KiB)
            LevelFmt {
                virt_addr_bit_lo: 12,
                virt_addr_bit_hi: big_page_shift + 9,
                entry_size: 8,
                num_sub_levels: 0,
                is_page_table: true,
            },
        ])
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum PdeAperture {
        Invalid = 0,
        VideoMemory = 1,
        SysMemCoh = 2,
        SysMemNcoh = 3,
    }

    impl PdeAperture {
        pub const fn from_bits(v: u8) -> Self {
            match v & 3 {
                1 => Self::VideoMemory,
                2 => Self::SysMemCoh,
                3 => Self::SysMemNcoh,
                _ => Self::Invalid,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum PdeSize {
        Full = 0,
        Half = 1,
        Quarter = 2,
        Eighth = 3,
    }

    impl PdeSize {
        pub const fn from_bits(v: u8) -> Self {
            match v & 3 {
                1 => Self::Half,
                2 => Self::Quarter,
                3 => Self::Eighth,
                _ => Self::Full,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PdeMultiParams {
        pub aperture_big: PdeAperture,
        pub size: PdeSize,
        pub addr_big: u64,
        pub vol_big: bool,
        pub aperture_small: PdeAperture,
        pub vol_small: bool,
        pub addr_small: u64,
    }

    /// Exact `_nv040765rm` (`gmmuFmtInitPdeMulti_GM10X`) 8-byte dual PDE encoder.
    /// - `APERTURE_BIG`: bits `1:0`
    /// - `SIZE`: bits `3:2`
    /// - `ADDRESS_BIG_SYS`: bits `31:4` (phys >> 12); `ADDRESS_BIG_VID`: bits `28:4`
    /// - `APERTURE_SMALL`: bits `33:32`
    /// - `VOL_SMALL`: bit `34`
    /// - `VOL_BIG`: bit `35`
    /// - `ADDRESS_SMALL_SYS`: bits `63:36` (phys >> 12); `ADDRESS_SMALL_VID`: bits `60:36`
    pub const fn encode_pde_multi(p: PdeMultiParams) -> u64 {
        let big_mask: u64 = match p.aperture_big {
            PdeAperture::VideoMemory => 0x01ff_ffff, // 25 bits (28:4)
            _ => 0x0fff_ffff,                        // 28 bits (31:4)
        };
        let small_mask: u64 = match p.aperture_small {
            PdeAperture::VideoMemory => 0x01ff_ffff, // 25 bits (60:36)
            _ => 0x0fff_ffff,                        // 28 bits (63:36)
        };
        let mut raw: u64 = 0;
        raw |= (p.aperture_big as u64) & 0x3;
        raw |= ((p.size as u64) & 0x3) << 2;
        raw |= ((p.addr_big >> 12) & big_mask) << 4;
        raw |= ((p.aperture_small as u64) & 0x3) << 32;
        raw |= (p.vol_small as u64) << 34;
        raw |= (p.vol_big as u64) << 35;
        raw |= ((p.addr_small >> 12) & small_mask) << 36;
        raw
    }

    pub const fn decode_pde_multi(raw: u64) -> PdeMultiParams {
        let aperture_big = PdeAperture::from_bits((raw & 0x3) as u8);
        let size = PdeSize::from_bits(((raw >> 2) & 0x3) as u8);
        let big_mask: u64 = match aperture_big {
            PdeAperture::VideoMemory => 0x01ff_ffff,
            _ => 0x0fff_ffff,
        };
        let addr_big = ((raw >> 4) & big_mask) << 12;
        let aperture_small = PdeAperture::from_bits(((raw >> 32) & 0x3) as u8);
        let vol_small = ((raw >> 34) & 1) != 0;
        let vol_big = ((raw >> 35) & 1) != 0;
        let small_mask: u64 = match aperture_small {
            PdeAperture::VideoMemory => 0x01ff_ffff,
            _ => 0x0fff_ffff,
        };
        let addr_small = ((raw >> 36) & small_mask) << 12;
        PdeMultiParams {
            aperture_big,
            size,
            addr_big,
            vol_big,
            aperture_small,
            vol_small,
            addr_small,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum PteAperture {
        VideoMemory = 0,
        Peer = 1,
        SysMemCoh = 2,
        SysMemNcoh = 3,
    }

    impl PteAperture {
        pub const fn from_bits(v: u8) -> Self {
            match v & 3 {
                1 => Self::Peer,
                2 => Self::SysMemCoh,
                3 => Self::SysMemNcoh,
                _ => Self::VideoMemory,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PteParams {
        pub valid: bool,
        pub privilege: bool,
        pub read_only: bool,
        pub encrypted: bool,
        pub phys_addr: u64,
        pub peer_id: u8,
        pub volatile: bool,
        pub aperture: PteAperture,
        pub lock: bool,
        pub kind: u8,
        pub comptagline: u32,
        pub read_disable: bool,
        pub write_disable: bool,
    }

    /// Exact `_nv040780rm` (`gmmuFmtInitPte_GM10X`) 8-byte PTE encoder.
    /// - `VALID`: bit 0, `PRIVILEGE`: bit 1, `READ_ONLY`: bit 2, `ENCRYPTED`: bit 3
    /// - `ADDRESS_SYS`: bits `31:4` (phys >> 12); `ADDRESS_VID`: bits `28:4`, `VID_PEER`: bits `31:29`
    /// - `VOL`: bit 32, `APERTURE`: bits `34:33`, `LOCK`: bit 35
    /// - `KIND`: bits `43:36`, `COMPTAGLINE`: bits `60:44` (17 bits), `READ_DISABLE`: bit 62, `WRITE_DISABLE`: bit 63
    pub const fn encode_pte(p: PteParams) -> u64 {
        let mut raw: u64 = 0;
        raw |= p.valid as u64;
        raw |= (p.privilege as u64) << 1;
        raw |= (p.read_only as u64) << 2;
        raw |= (p.encrypted as u64) << 3;
        match p.aperture {
            PteAperture::VideoMemory | PteAperture::Peer => {
                raw |= ((p.phys_addr >> 12) & 0x01ff_ffff) << 4;
                raw |= ((p.peer_id as u64) & 0x7) << 29;
            }
            PteAperture::SysMemCoh | PteAperture::SysMemNcoh => {
                raw |= ((p.phys_addr >> 12) & 0x0fff_ffff) << 4;
            }
        }
        raw |= (p.volatile as u64) << 32;
        raw |= ((p.aperture as u64) & 0x3) << 33;
        raw |= (p.lock as u64) << 35;
        raw |= (p.kind as u64) << 36;
        raw |= ((p.comptagline as u64) & 0x1_ffff) << 44;
        raw |= (p.read_disable as u64) << 62;
        raw |= (p.write_disable as u64) << 63;
        raw
    }

    pub const fn decode_pte(raw: u64) -> PteParams {
        let aperture = PteAperture::from_bits(((raw >> 33) & 0x3) as u8);
        let (phys_addr, peer_id) = match aperture {
            PteAperture::VideoMemory | PteAperture::Peer => {
                (((raw >> 4) & 0x01ff_ffff) << 12, ((raw >> 29) & 0x7) as u8)
            }
            PteAperture::SysMemCoh | PteAperture::SysMemNcoh => {
                (((raw >> 4) & 0x0fff_ffff) << 12, 0)
            }
        };
        PteParams {
            valid: (raw & 1) != 0,
            privilege: ((raw >> 1) & 1) != 0,
            read_only: ((raw >> 2) & 1) != 0,
            encrypted: ((raw >> 3) & 1) != 0,
            phys_addr,
            peer_id,
            volatile: ((raw >> 32) & 1) != 0,
            aperture,
            lock: ((raw >> 35) & 1) != 0,
            kind: ((raw >> 36) & 0xff) as u8,
            comptagline: ((raw >> 44) & 0x1_ffff) as u32,
            read_disable: ((raw >> 62) & 1) != 0,
            write_disable: ((raw >> 63) & 1) != 0,
        }
    }

    /// GM20X sparse PTE encoding (`VALID=0`, `VOL=1`, `_nv040752rm`).
    /// On GM107/GM108 (`_nv040750rm`), sparse is not supported and returns `NV_ERR_NOT_SUPPORTED`.
    pub const fn encode_sparse_pte(chip: ChipId) -> Result<u64, NvStatus> {
        if !supports_sparse(chip) {
            return Err(NvStatus(0x56));
        }
        Ok(1u64 << 32)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct VaWalkV1 {
        pub pde_index: u32,
        pub big_pte_index: u32,
        pub small_pte_index: u32,
        pub big_page_offset: u32,
        pub small_page_offset: u32,
    }

    /// Walk a 40-bit Maxwell VA into PDE / Big-PTE / Small-PTE indices.
    pub const fn walk_va(va: u64, big_page_shift: u8) -> Result<VaWalkV1, NvStatus> {
        if big_page_shift != 16 && big_page_shift != 17 {
            return Err(NvStatus(0x1f));
        }
        if (va >> 40) != 0 {
            return Err(NvStatus(0x1f));
        }
        let pde_shift = big_page_shift + 10;
        let pde_index = ((va >> pde_shift) & ((1u64 << (40 - pde_shift)) - 1)) as u32;
        let big_pte_index = ((va >> big_page_shift) & 0x3ff) as u32;
        let small_bits = (big_page_shift + 10) - 12;
        let small_pte_index = ((va >> 12) & ((1u64 << small_bits) - 1)) as u32;
        let big_page_offset = (va & ((1u64 << big_page_shift) - 1)) as u32;
        let small_page_offset = (va & 0xfff) as u32;
        Ok(VaWalkV1 {
            pde_index,
            big_pte_index,
            small_pte_index,
            big_page_offset,
            small_page_offset,
        })
    }

    /// Instance block PDB words at `inst + 0x200` / `inst + 0x204` (`_nv040835rm` / `_nv040836rm`)
    /// and VA limit at `inst + 0x208` (`_nv040839rm`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct InstBlkPdbV1 {
        pub word_200: u32,
        pub word_204: u32,
        pub va_limit_208: u64,
    }

    pub const fn encode_inst_pdb(
        chip: ChipId,
        pdb_phys: u64,
        aperture: PdeAperture,
        volatile: bool,
        big_page_64k: bool,
        va_base: u64,
        va_limit: u64,
    ) -> InstBlkPdbV1 {
        let ap_bits = match aperture {
            PdeAperture::VideoMemory => 0u32,
            PdeAperture::SysMemCoh => 2u32,
            PdeAperture::SysMemNcoh => 3u32,
            PdeAperture::Invalid => 0u32,
        };
        let mut word_200 = ((pdb_phys as u32) & 0xffff_f000) | ((volatile as u32) << 2) | ap_bits;
        if chip.is_maxwell_gen2() && big_page_64k {
            // Exact `_nv040836rm`: GM20X per-VASpace 64K big page size at bit 11.
            word_200 |= 1 << 11;
        }
        let word_204 = ((pdb_phys >> 32) & 0xff) as u32;
        // Exact `_nv040839rm`: 40-bit VA limit encoded at inst + 0x208.
        let va_limit_208 = ((va_limit.wrapping_sub(va_base)) & 0x00ff_ffff_f000) | 0xfff;
        InstBlkPdbV1 {
            word_200,
            word_204,
            va_limit_208,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TlbInvalidateParams {
        pub pdb_phys: u64,
        pub pdb_is_sysmem: bool,
        pub all_va: bool,
        pub all_pdb: bool,
        pub hubtlb_only: bool,
        pub sys_membar: bool,
        pub ack_type: u8,
    }

    /// Exact `_nv040940rm` + `_nv040663rm` Maxwell TLB invalidation MMIO trace. The final poll
    /// waits for `PRI_FIFO_EMPTY` (bit 15) to be set, which is also what an idle MMU reads.
    /// The caller waits for [`invalidate_space`] first (`_nv040639rm`).
    /// Note: Maxwell writes ONLY `0x100cb8` (`NV_PFB_PRI_MMU_INVALIDATE_PDB`),
    /// never `0x100cec` (which was introduced on Pascal).
    pub fn encode_tlb_invalidate_mmio(p: TlbInvalidateParams) -> [MmioOp; 3] {
        let pdb_val = (((p.pdb_phys >> 12) as u32) << 4) | ((p.pdb_is_sysmem as u32) << 1);
        let mut inv_val: u32 = 1u32 << 31; // TRIGGER
        if p.all_va {
            inv_val |= 1 << 0;
        }
        if p.all_pdb {
            inv_val |= 1 << 1;
        }
        if p.hubtlb_only {
            inv_val |= 1 << 2;
        }
        if p.sys_membar {
            inv_val |= 1 << 6;
        }
        inv_val |= ((p.ack_type as u32) & 0x3) << 7;
        [
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_INVALIDATE_PDB,
                val: pdb_val,
            },
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_INVALIDATE,
                val: inv_val,
            },
            MmioOp::Poll32 {
                reg: NV_PFB_PRI_MMU_CTRL,
                mask: MMU_CTRL_PRI_FIFO_EMPTY,
                expect: MMU_CTRL_PRI_FIFO_EMPTY,
            },
        ]
    }

    /// [`super::mmu_v2_pascal::Bar1VramSpan`] in Maxwell's format: one directory entry, and a small page table an eighth
    /// of its full size. That reaches past the span with 64 KiB and with 128 KiB big pages.
    pub struct Bar1VramSpan {
        table: u64,
        data: u64,
        pages: u16,
    }

    impl Bar1VramSpan {
        pub const PAGE: u64 = super::mmu_v2_pascal::Bar1VramSpan::PAGE;
        pub const VA: u64 = super::mmu_v2_pascal::Bar1VramSpan::VA;
        pub const TABLE_BYTES: u64 = 9 * Self::PAGE;

        pub fn new(table: u64, data: u64, bytes: u64) -> Option<Self> {
            let pages = super::bar1_span_pages(table, Self::TABLE_BYTES, data, bytes)?;
            Some(Self { table, data, pages })
        }

        pub fn directory(&self) -> (u64, u64) {
            let pde = encode_pde_multi(PdeMultiParams {
                aperture_big: PdeAperture::Invalid,
                size: PdeSize::Eighth,
                addr_big: 0,
                vol_big: false,
                aperture_small: PdeAperture::VideoMemory,
                vol_small: false,
                addr_small: self.table + Self::PAGE,
            });
            (0, pde)
        }

        pub fn pte(&self, index: u16) -> Option<(u64, u64)> {
            if index >= self.pages {
                return None;
            }
            let page = u64::from(index);
            let word = encode_pte(PteParams {
                valid: true,
                privilege: false,
                read_only: false,
                encrypted: false,
                phys_addr: self.data + page * Self::PAGE,
                peer_id: 0,
                volatile: false,
                aperture: PteAperture::VideoMemory,
                lock: false,
                kind: NV_MMU_PTE_KIND_PITCH,
                comptagline: 0,
                read_disable: false,
                write_disable: false,
            });
            Some((Self::PAGE + 8 * (Self::VA / Self::PAGE + page), word))
        }
    }
}

/// How many pages a `Bar1VramSpan` maps for `bytes` of VRAM at `data`, if it can, with its tables at `table`.
fn bar1_span_pages(table: u64, table_bytes: u64, data: u64, bytes: u64) -> Option<u16> {
    use mmu_v2_pascal::Bar1VramSpan as Span;

    if table == 0
        || data == 0
        || bytes == 0
        || bytes > Span::VA
        || (table | data | bytes) & (Span::PAGE - 1) != 0
    {
        return None;
    }
    let table_end = table.checked_add(table_bytes)?;
    let data_end = data.checked_add(bytes)?;
    if table_end > 1 << 37 || data_end > 1 << 37 || (table < data_end && data < table_end) {
        return None;
    }
    Some((bytes / Span::PAGE) as u16)
}

/// Pascal MMU v2 (`GP100`–`GP108`) 5-level 49-bit VA page table formats, walker,
/// instance-block PDB, TLB invalidation, and `0xb069` (`MAXWELL_FAULT_BUFFER_A`)
/// single-queue fault buffer handling vs Volta.
///
/// REA symbols in `nv-kernel.o_binary` (580.178.04):
/// - `_nv040785rm`: `gmmuFmtIsVersionSupported_GP10X` (`version == 2`)
/// - `_nv040762rm`: `gmmuFmtInitLevels_GP10X` (6 levels, 49-bit VA)
/// - `_nv040768rm`: `gmmuFmtInitPde_GP10X` (8-byte single PDE3/2/1)
/// - `_nv040766rm`: `gmmuFmtInitPdeMulti_GP10X` (16-byte dual PDE0)
/// - `_nv040781rm`: `gmmuFmtInitPte_GP10X` (8-byte PTE)
/// - `_nv040837rm`: `gmmuInstBlkInitPdb_GP10X`
/// - `_nv040840rm`: `gmmuInstBlkInitVaLimit_GP10X`
/// - `_nv040941rm`: `gmmuInvalidateTlbPdb_GP10X` (`0x100cb8` + `0x100cec`)
/// - `_nv040696rm`: `gmmuEnableFaultIntr_GP10X` (`0x160 = 0x200`, queue 1 only)
/// - `_nv040684rm`: `gmmuDisableFaultIntr_GP10X` (`0x180 = 0x200`, queue 1 only)
pub mod mmu_v2_pascal {
    use super::MmioOp;
    use crate::mmu;
    use nv_rs_abi::NvStatus;

    pub const NV_PFB_PRI_MMU_CTRL: u32 = 0x0010_0c80;
    pub const NV_PFB_PRI_MMU_INVALIDATE_PDB: u32 = 0x0010_0cb8;
    pub const NV_PFB_PRI_MMU_INVALIDATE: u32 = 0x0010_0cbc;
    pub const NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB: u32 = 0x0010_0cec;
    /// `NV_PFB_PRI_MMU_CTRL_PRI_FIFO_SPACE` (23:16): room for a new invalidate.
    pub const MMU_CTRL_PRI_FIFO_SPACE: u32 = 0x00ff_0000;
    /// `NV_PFB_PRI_MMU_CTRL_PRI_FIFO_EMPTY` (15): 1 once the invalidates sent are done. An
    /// idle P100 reads `0x0020_8001` (space 0x20, empty set).
    pub const MMU_CTRL_PRI_FIFO_EMPTY: u32 = 1 << 15;

    /// A TLB invalidate may be sent: the PRI FIFO has space (as nouveau's
    /// `gf100_vmm_invalidate` and NVIDIA's open RM wait before the writes).
    pub const fn invalidate_space(ctrl: u32) -> bool {
        ctrl != u32::MAX && ctrl & MMU_CTRL_PRI_FIFO_SPACE != 0
    }

    /// The invalidates sent are done: the PRI FIFO is empty again (`PRI_FIFO_EMPTY` set, as
    /// nouveau waits for after the trigger).
    pub const fn invalidate_done(ctrl: u32) -> bool {
        ctrl != u32::MAX && ctrl & MMU_CTRL_PRI_FIFO_EMPTY != 0
    }

    /// Pascal fault interrupt control via `NV_PMC_INTR_EN_SET(0)` / `NV_PMC_INTR_EN_CLEAR(0)`
    /// (`_nv040696rm` / `_nv040684rm`), vs Volta `NV_PFB_PRI_MMU_FAULT_BUFFER_*` (`0x100a2c`/`0x100a34`).
    pub const NV_PMC_INTR_EN_SET_0: u32 = 0x0000_0160;
    pub const NV_PMC_INTR_EN_CLEAR_0: u32 = 0x0000_0180;
    pub const NV_PMC_INTR_REPLAYABLE_FAULT_BIT: u32 = 0x0000_0200;
    pub const MAXWELL_FAULT_BUFFER_A_CLASS: u32 = 0xb069;
    pub const PASCAL_FAULT_QUEUE_REPLAYABLE: u32 = 1;

    /// Exact `_nv040785rm`: Pascal supports MMU version 2.
    pub const fn is_version_supported(version: u32) -> bool {
        version == 2
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LevelFmt {
        pub virt_addr_bit_lo: u8,
        pub virt_addr_bit_hi: u8,
        pub entry_size: u8,
        pub num_sub_levels: u8,
        pub is_page_table: bool,
    }

    /// One 2 MiB Pascal BAR1 page-table span backed by owned VRAM.
    ///
    /// The caller must zero all five table pages before writing the returned
    /// entries. Unused directory slots and PTEs must remain invalid.
    pub struct Bar1VramSpan {
        table: u64,
        data: u64,
        pages: u16,
    }

    impl Bar1VramSpan {
        pub const PAGE: u64 = 0x1000;
        pub const VA: u64 = 0x20_0000;
        pub const TABLE_BYTES: u64 = 5 * Self::PAGE;

        pub fn new(table: u64, data: u64, bytes: u64) -> Option<Self> {
            let pages = super::bar1_span_pages(table, Self::TABLE_BYTES, data, bytes)?;
            Some(Self { table, data, pages })
        }

        pub fn directories(&self) -> [(u64, u64); 4] {
            let single = |page| {
                encode_pde_single(PdeSingleParams {
                    aperture: Aperture::VideoMemory,
                    volatile: false,
                    addr: self.table + page * Self::PAGE,
                })
            };
            let dual = encode_pde_multi(PdeMultiParams {
                aperture_big: Aperture::Invalid,
                vol_big: false,
                addr_big: 0,
                aperture_small: Aperture::VideoMemory,
                vol_small: false,
                addr_small: self.table + 4 * Self::PAGE,
            });
            // VA = 2 MiB uses PDE0 index 1 and zero for the upper indices.
            [
                (0, single(1)),
                (Self::PAGE, single(2)),
                (2 * Self::PAGE, single(3)),
                (3 * Self::PAGE + 16 + 8, dual[1]),
            ]
        }

        pub fn pte(&self, index: u16) -> Option<(u64, u64)> {
            if index >= self.pages {
                return None;
            }
            let page = u64::from(index);
            let word = encode_pte(PteParams {
                valid: true,
                aperture: Aperture::VideoMemory,
                volatile: false,
                encrypted: false,
                privilege: false,
                read_only: false,
                atomic_disable: true,
                phys_addr: self.data + page * Self::PAGE,
                peer_id: 0,
                comptagline: 0,
                kind: 0,
            });
            // GP100 PTE aperture 0 selects VRAM; its PDE aperture is 1.
            // See Nouveau's gp100_vmm_valid and gf100_vmm_aper.
            Some((4 * Self::PAGE + 8 * page, word & !(3 << 1)))
        }

        /// GP104 4 KiB VRAM PTE encoded via `mmu::encode_pte(Architecture::Pascal)`
        /// (`ReadWriteAtomic`, i.e., `ATOMIC_DISABLE = 0`, cached VRAM aperture `0`).
        pub fn gp104_pte(&self, index: u16) -> Option<(u64, u64)> {
            if index >= self.pages {
                return None;
            }
            let page = u64::from(index);
            let pte = mmu::Pte {
                address: self.data + page * Self::PAGE,
                aperture: mmu::Aperture::Video,
                protection: mmu::Protection::ReadWriteAtomic,
                cached: true,
                access_counters_disabled: false,
            };
            let word = mmu::encode_pte(mmu::Architecture::Pascal, pte, Self::PAGE).ok()?;
            Some((4 * Self::PAGE + 8 * page, word))
        }
    }

    /// Exact `_nv040762rm` (`gmmuFmtInitLevels_GP10X`): 6 levels covering 49-bit VA.
    pub const fn init_levels_gp10x() -> [LevelFmt; 6] {
        [
            // Level 0: PDE3 (bits 48:47)
            LevelFmt {
                virt_addr_bit_lo: 47,
                virt_addr_bit_hi: 48,
                entry_size: 8,
                num_sub_levels: 1,
                is_page_table: false,
            },
            // Level 1: PDE2 (bits 46:38)
            LevelFmt {
                virt_addr_bit_lo: 38,
                virt_addr_bit_hi: 46,
                entry_size: 8,
                num_sub_levels: 1,
                is_page_table: false,
            },
            // Level 2: PDE1 (bits 37:29)
            LevelFmt {
                virt_addr_bit_lo: 29,
                virt_addr_bit_hi: 37,
                entry_size: 8,
                num_sub_levels: 1,
                is_page_table: false,
            },
            // Level 3: PDE0 / 2M PTE (bits 28:21, 16-byte dual PDE)
            LevelFmt {
                virt_addr_bit_lo: 21,
                virt_addr_bit_hi: 28,
                entry_size: 16,
                num_sub_levels: 2,
                is_page_table: true,
            },
            // Level 4: 64K Big PTE (bits 20:16)
            LevelFmt {
                virt_addr_bit_lo: 16,
                virt_addr_bit_hi: 20,
                entry_size: 8,
                num_sub_levels: 0,
                is_page_table: true,
            },
            // Level 5: 4K Small PTE (bits 20:12)
            LevelFmt {
                virt_addr_bit_lo: 12,
                virt_addr_bit_hi: 20,
                entry_size: 8,
                num_sub_levels: 0,
                is_page_table: true,
            },
        ]
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Aperture {
        Invalid = 0,
        VideoMemory = 1,
        SysMemCoh = 2,
        SysMemNcoh = 3,
    }

    impl Aperture {
        pub const fn from_bits(v: u8) -> Self {
            match v & 3 {
                1 => Self::VideoMemory,
                2 => Self::SysMemCoh,
                3 => Self::SysMemNcoh,
                _ => Self::Invalid,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PdeSingleParams {
        pub aperture: Aperture,
        pub volatile: bool,
        pub addr: u64,
    }

    /// Exact `_nv040768rm` (`gmmuFmtInitPde_GP10X`) 8-byte single PDE (PDE3/2/1).
    /// - `IS_PTE`: bit 0 (`0` for PDE)
    /// - `APERTURE`: bits `2:1`
    /// - `VOL`: bit 3
    /// - `ADDR_SYS`: bits `53:8` (phys >> 12); `ADDR_VID`: bits `32:8` (phys >> 12)
    pub const fn encode_pde_single(p: PdeSingleParams) -> u64 {
        let mask: u64 = match p.aperture {
            Aperture::VideoMemory => 0x01ff_ffff, // 25 bits (32:8)
            _ => 0x3fff_ffff_ffff,                // 46 bits (53:8)
        };
        let mut raw: u64 = 0;
        raw |= ((p.aperture as u64) & 0x3) << 1;
        raw |= (p.volatile as u64) << 3;
        raw |= ((p.addr >> 12) & mask) << 8;
        raw
    }

    pub const fn decode_pde_single(raw: u64) -> PdeSingleParams {
        let aperture = Aperture::from_bits(((raw >> 1) & 0x3) as u8);
        let volatile = ((raw >> 3) & 1) != 0;
        let mask: u64 = match aperture {
            Aperture::VideoMemory => 0x01ff_ffff,
            _ => 0x3fff_ffff_ffff,
        };
        let addr = ((raw >> 8) & mask) << 12;
        PdeSingleParams {
            aperture,
            volatile,
            addr,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PdeMultiParams {
        pub aperture_big: Aperture,
        pub vol_big: bool,
        pub addr_big: u64,
        pub aperture_small: Aperture,
        pub vol_small: bool,
        pub addr_small: u64,
    }

    /// Exact `_nv040766rm` (`gmmuFmtInitPdeMulti_GP10X`) 16-byte dual PDE0.
    /// - Word 0 (Big 64K PT, 256-byte aligned, shift 8):
    ///   `APERTURE_BIG` `2:1`, `VOL_BIG` bit 3, `ADDR_BIG_SYS` `53:4` (shift 8), `ADDR_BIG_VID` `32:4` (shift 8).
    /// - Word 1 (Small 4K PT, 4K aligned, shift 12):
    ///   `APERTURE_SMALL` `66:65` (word1 `2:1`), `VOL_SMALL` bit 67 (word1 bit 3),
    ///   `ADDR_SMALL_SYS` `117:72` (word1 `53:8`, shift 12), `ADDR_SMALL_VID` `96:72` (word1 `32:8`, shift 12).
    pub const fn encode_pde_multi(p: PdeMultiParams) -> [u64; 2] {
        let big_mask: u64 = match p.aperture_big {
            Aperture::VideoMemory => 0x1fff_ffff, // 29 bits (32:4)
            _ => 0x0003_ffff_ffff_ffff,           // 50 bits (53:4)
        };
        let small_mask: u64 = match p.aperture_small {
            Aperture::VideoMemory => 0x01ff_ffff, // 25 bits (32:8)
            _ => 0x3fff_ffff_ffff,                // 46 bits (53:8)
        };
        let mut lo: u64 = 0;
        lo |= ((p.aperture_big as u64) & 0x3) << 1;
        lo |= (p.vol_big as u64) << 3;
        lo |= ((p.addr_big >> 8) & big_mask) << 4;

        let mut hi: u64 = 0;
        hi |= ((p.aperture_small as u64) & 0x3) << 1;
        hi |= (p.vol_small as u64) << 3;
        hi |= ((p.addr_small >> 12) & small_mask) << 8;
        [lo, hi]
    }

    pub const fn decode_pde_multi(raw: [u64; 2]) -> PdeMultiParams {
        let aperture_big = Aperture::from_bits(((raw[0] >> 1) & 0x3) as u8);
        let vol_big = ((raw[0] >> 3) & 1) != 0;
        let big_mask: u64 = match aperture_big {
            Aperture::VideoMemory => 0x1fff_ffff,
            _ => 0x0003_ffff_ffff_ffff,
        };
        let addr_big = ((raw[0] >> 4) & big_mask) << 8;

        let aperture_small = Aperture::from_bits(((raw[1] >> 1) & 0x3) as u8);
        let vol_small = ((raw[1] >> 3) & 1) != 0;
        let small_mask: u64 = match aperture_small {
            Aperture::VideoMemory => 0x01ff_ffff,
            _ => 0x3fff_ffff_ffff,
        };
        let addr_small = ((raw[1] >> 8) & small_mask) << 12;
        PdeMultiParams {
            aperture_big,
            vol_big,
            addr_big,
            aperture_small,
            vol_small,
            addr_small,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PteParams {
        pub valid: bool,
        pub aperture: Aperture,
        pub volatile: bool,
        pub encrypted: bool,
        pub privilege: bool,
        pub read_only: bool,
        pub atomic_disable: bool,
        pub phys_addr: u64,
        pub peer_id: u8,
        pub comptagline: u32,
        pub kind: u8,
    }

    /// Exact `_nv040781rm` (`gmmuFmtInitPte_GP10X`) 8-byte PTE encoder.
    /// - `VALID`: bit 0, `APERTURE`: bits `2:1`, `VOL`: bit 3, `ENCRYPTED`: bit 4
    /// - `PRIVILEGE`: bit 5, `READ_ONLY`: bit 6, `ATOMIC_DISABLE`: bit 7
    /// - `ADDR_SYS`: bits `53:8` (shift 12); `ADDR_VID`: bits `32:8` (shift 12), `PEER`: bits `35:33`
    /// - `COMPTAGLINE`: bits `53:36` (18 bits, when VID/PEER), `KIND`: bits `63:56`
    pub const fn encode_pte(p: PteParams) -> u64 {
        let mut raw: u64 = 0;
        raw |= p.valid as u64;
        raw |= ((p.aperture as u64) & 0x3) << 1;
        raw |= (p.volatile as u64) << 3;
        raw |= (p.encrypted as u64) << 4;
        raw |= (p.privilege as u64) << 5;
        raw |= (p.read_only as u64) << 6;
        raw |= (p.atomic_disable as u64) << 7;
        match p.aperture {
            Aperture::VideoMemory => {
                raw |= ((p.phys_addr >> 12) & 0x01ff_ffff) << 8;
                raw |= ((p.peer_id as u64) & 0x7) << 33;
                raw |= ((p.comptagline as u64) & 0x3_ffff) << 36;
            }
            _ => {
                raw |= ((p.phys_addr >> 12) & 0x3fff_ffff_ffff) << 8;
            }
        }
        raw |= (p.kind as u64) << 56;
        raw
    }

    pub const fn decode_pte(raw: u64) -> PteParams {
        let aperture = Aperture::from_bits(((raw >> 1) & 0x3) as u8);
        let (phys_addr, peer_id, comptagline) = match aperture {
            Aperture::VideoMemory => (
                ((raw >> 8) & 0x01ff_ffff) << 12,
                ((raw >> 33) & 0x7) as u8,
                ((raw >> 36) & 0x3_ffff) as u32,
            ),
            _ => ((((raw >> 8) & 0x3fff_ffff_ffff) << 12), 0, 0),
        };
        PteParams {
            valid: (raw & 1) != 0,
            aperture,
            volatile: ((raw >> 3) & 1) != 0,
            encrypted: ((raw >> 4) & 1) != 0,
            privilege: ((raw >> 5) & 1) != 0,
            read_only: ((raw >> 6) & 1) != 0,
            atomic_disable: ((raw >> 7) & 1) != 0,
            phys_addr,
            peer_id,
            comptagline,
            kind: ((raw >> 56) & 0xff) as u8,
        }
    }

    /// Pascal sparse PTE (`VALID=0`, `VOL=1`).
    pub const fn encode_sparse_pte() -> u64 {
        1u64 << 3
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct VaWalkV2 {
        pub pde3: u32,
        pub pde2: u32,
        pub pde1: u32,
        pub pde0: u32,
        pub pte_64k: u32,
        pub pte_4k: u32,
    }

    /// Walk a 49-bit Pascal VA across all 5 levels.
    pub const fn walk_va(va: u64) -> Result<VaWalkV2, NvStatus> {
        if (va >> 49) != 0 {
            return Err(NvStatus(0x1f));
        }
        Ok(VaWalkV2 {
            pde3: ((va >> 47) & 0x3) as u32,
            pde2: ((va >> 38) & 0x1ff) as u32,
            pde1: ((va >> 29) & 0x1ff) as u32,
            pde0: ((va >> 21) & 0xff) as u32,
            pte_64k: ((va >> 16) & 0x1f) as u32,
            pte_4k: ((va >> 12) & 0x1ff) as u32,
        })
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct InstBlkPdbV2 {
        pub word_200: u32,
        pub word_204: u32,
        pub va_limit_208: u64,
    }

    /// Exact `_nv040837rm` + `_nv040840rm` Pascal instance-block PDB & 49-bit VA limit.
    /// Sets bit 10 (`VER2` MMU format), `0x30` (ATS/priv), and bit 11 (64K big page).
    pub const fn encode_inst_pdb(
        pdb_phys: u64,
        aperture: Aperture,
        volatile: bool,
        big_page_64k: bool,
        va_base: u64,
        va_limit: u64,
    ) -> InstBlkPdbV2 {
        let ap_bits = match aperture {
            Aperture::VideoMemory => 0u32,
            Aperture::SysMemCoh => 2u32,
            Aperture::SysMemNcoh => 3u32,
            Aperture::Invalid => 0u32,
        };
        let mut word_200 = ((pdb_phys as u32) & 0xffff_f000)
            | ((volatile as u32) << 2)
            | ap_bits
            | (1 << 10) // NV_RAMIN_PAGE_DIR_BASE_VER2
            | 0x30;
        if big_page_64k {
            word_200 |= 1 << 11;
        }
        let word_204 = (pdb_phys >> 32) as u32;
        let va_limit_208 = (va_limit.wrapping_sub(va_base)) | 0xfff;
        InstBlkPdbV2 {
            word_200,
            word_204,
            va_limit_208,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TlbInvalidateParams {
        pub pdb_phys: u64,
        pub pdb_is_sysmem: bool,
        pub all_va: bool,
        pub all_pdb: bool,
        pub replay_mode: u8,
        pub sys_membar: bool,
        pub ack_type: u8,
        pub cache_level: u8,
    }

    /// Exact `_nv040941rm` + `_nv040663rm` Pascal TLB invalidation MMIO trace.
    /// Writes BOTH `0x100cb8` (`INVALIDATE_PDB`) and `0x100cec` (`INVALIDATE_UPPER_PDB`).
    pub fn encode_tlb_invalidate_mmio(p: TlbInvalidateParams) -> [MmioOp; 4] {
        let pdb_lo = (((p.pdb_phys >> 12) as u32) << 4) | ((p.pdb_is_sysmem as u32) << 1);
        let pdb_hi = ((p.pdb_phys >> 40) as u32) & 0x000f_ffff;
        let mut inv_val: u32 = 1u32 << 31; // TRIGGER
        if p.all_va {
            inv_val |= 1 << 0;
        }
        if p.all_pdb {
            inv_val |= 1 << 1;
        }
        inv_val |= ((p.replay_mode as u32) & 0x7) << 3;
        if p.sys_membar {
            inv_val |= 1 << 6;
        }
        inv_val |= ((p.ack_type as u32) & 0x3) << 7;
        inv_val |= ((p.cache_level as u32) & 0x7) << 24;
        [
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_INVALIDATE_PDB,
                val: pdb_lo,
            },
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB,
                val: pdb_hi,
            },
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_INVALIDATE,
                val: inv_val,
            },
            MmioOp::Poll32 {
                reg: NV_PFB_PRI_MMU_CTRL,
                mask: MMU_CTRL_PRI_FIFO_EMPTY,
                expect: MMU_CTRL_PRI_FIFO_EMPTY,
            },
        ]
    }

    /// Exact `_nv040941rm` + `_nv040663rm` Pascal TLB invalidation MMIO trace.
    /// Targeted requests write both PDB words before triggering `0x100cbc` and
    /// polling `NV_PFB_PRI_MMU_CTRL` (`0x100c80`) bit 15 (`PRI_FIFO_EMPTY`).
    /// When `all_pdb` is set, `_nv040663rm` skips the PDB writes and goes
    /// straight to the trigger and poll.
    pub fn encode_acknowledged_tlb_invalidate_mmio(
        p: TlbInvalidateParams,
    ) -> impl ExactSizeIterator<Item = MmioOp> {
        encode_tlb_invalidate_mmio(p)
            .into_iter()
            .skip(2 * usize::from(p.all_pdb))
    }

    /// Exact `_nv040696rm` / `_nv040684rm`: Pascal enables/disables replayable fault
    /// interrupts via `NV_PMC_INTR_EN_SET(0)` (`0x160`) / `NV_PMC_INTR_EN_CLEAR(0)` (`0x180`)
    /// with bit 9 (`0x200`), and ONLY for queue index 1 (returns `0x1f` INVALID_ARGUMENT otherwise).
    pub const fn fault_intr_mmio(queue: u32, enable: bool) -> Result<MmioOp, NvStatus> {
        if queue != PASCAL_FAULT_QUEUE_REPLAYABLE {
            return Err(NvStatus(0x1f)); // Exact _nv040696rm / _nv040684rm return status
        }
        Ok(MmioOp::Write32 {
            reg: if enable {
                NV_PMC_INTR_EN_SET_0
            } else {
                NV_PMC_INTR_EN_CLEAR_0
            },
            val: NV_PMC_INTR_REPLAYABLE_FAULT_BIT,
        })
    }

    /// 32-byte Pascal `MAXWELL_FAULT_BUFFER_A` (`0xb069`) entry decoded per `clb069.h`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PascalFaultEntry {
        pub inst_ptr: u64,
        pub inst_aperture: u8,
        pub fault_addr: u64,
        pub timestamp: u64,
        pub engine_id: u16,
        pub fault_type: u8,
        pub access_type: u8,
        pub client_id: u8,
        pub client_type: u8,
        pub gpc_id: u8,
        pub valid: bool,
    }

    impl PascalFaultEntry {
        pub const fn decode(words: [u32; 8]) -> Self {
            let inst_lo = (words[0] & 0xffff_f000) as u64;
            let inst_hi = (words[1] as u64) << 32;
            let inst_aperture = ((words[0] >> 8) & 0x3) as u8;
            let fault_addr = ((words[2] & 0xffff_f000) as u64) | ((words[3] as u64) << 32);
            let timestamp = (words[4] as u64) | ((words[5] as u64) << 32);
            let engine_id = (words[6] & 0x1ff) as u16;
            let w7 = words[7];
            Self {
                inst_ptr: inst_lo | inst_hi,
                inst_aperture,
                fault_addr,
                timestamp,
                engine_id,
                fault_type: (w7 & 0x1f) as u8,
                access_type: ((w7 >> 16) & 0xf) as u8,
                client_id: ((w7 >> 8) & 0x7f) as u8,
                client_type: ((w7 >> 20) & 0x1) as u8,
                gpc_id: ((w7 >> 24) & 0x1f) as u8,
                valid: (w7 & 0x8000_0000) != 0,
            }
        }
    }
}

/// Maxwell & Pascal Pre-GSP Boot: ACR WPR/LSFM bootstrap, PMU/SEC2 falcon reset &
/// IMEM/DMEM transfer, and GR/FECS/GPCCS netlist & golden context creation.
///
/// REA symbols in `nv-kernel.o_binary` (580.178.04):
/// - `OBJACR` (`_nv005947rm`): `_nv016915rm` (GM10X NOT_SUPPORTED `0x56`),
///   `_nv016827rm` (GM20X PMU bundle `0x11432b8`), `_nv016828rm` (GP100 PMU bundle `0x1143290`),
///   `_nv016888rm` (GP102..GP108 SEC2 bundle `0x1143150`)
/// - `OBJPMU` (`_nv006032rm +0x78`): `_nv052249rm` (GM107..GP100 `0x56`),
///   `_nv052252rm` (GP102..GP108 `0x10a3c0` + 10 readbacks)
/// - `OBJFLCN` (`_nv005876rm +0x1e0`): `_nv028456rm` (`+0x1c0`/`+0x1c4` DMEM, `0x01000000` AINCW)
pub mod pre_gsp_boot {
    use super::chip::{profile_for_chip, AcrFalconTarget, ChipId};
    use super::MmioOp;
    use crate::gpu::falcon_imem::{load_blocks, Relative};
    use nv_rs_abi::NvStatus;

    pub const NV_PMC_ENABLE: u32 = 0x0000_0200;
    pub const NV_PMC_ENABLE_PMU_BIT: u32 = 1 << 13;

    pub const PMU_FALCON_BASE: u32 = 0x0010_a000;
    pub const SEC2_FALCON_BASE: u32 = 0x0008_7000;
    pub const FECS_FALCON_BASE: u32 = 0x0040_9000;
    pub const GPCCS_FALCON_BASE: u32 = 0x0041_a000;

    pub const NV_PPWR_FALCON_ENGINE: u32 = 0x0010_a3c0;

    // Falcon register offsets (`_nv028456rm`)
    pub const FALCON_CPUCTL: u32 = 0x100;
    pub const FALCON_BOOTVEC: u32 = 0x104;
    pub const FALCON_DMACTL: u32 = 0x10c;
    pub const FALCON_IMEMC_BASE: u32 = 0x180;
    pub const FALCON_IMEMD_BASE: u32 = 0x184;
    pub const FALCON_DMEMC_BASE: u32 = 0x1c0;
    pub const FALCON_DMEMD_BASE: u32 = 0x1c4;
    pub const FALCON_MEMC_AINCW: u32 = 0x0100_0000;
    pub const FALCON_MEMC_AINCR: u32 = 0x0200_0000;

    // MMU VPR/WPR registers (`_nv016745rm`/`_nv016948rm`):
    // 0x100cd0 is VPR_INFO; 0x100cd4 is self-indexed WPR_INFO (write index&0xf, read data).
    pub const NV_PFB_PRI_MMU_VPR_INFO: u32 = 0x0010_0cd0;
    pub const NV_PFB_PRI_MMU_WPR_INFO: u32 = 0x0010_0cd4;
    pub const NV_PFB_PRI_MMU_WPR_INFO_INDEX: u32 = NV_PFB_PRI_MMU_WPR_INFO;
    pub const NV_PFB_PRI_MMU_WPR_INFO_DATA: u32 = NV_PFB_PRI_MMU_WPR_INFO;
    pub const WPR_INFO_INDEX_ALLOW_READ: u32 = 0;
    pub const WPR_INFO_INDEX_ALLOW_WRITE: u32 = 1;
    pub const WPR_INFO_INDEX_WPR1_ADDR_LO: u32 = 2;
    pub const WPR_INFO_INDEX_WPR1_ADDR_HI: u32 = 3;

    // FECS / GPCCS golden context registers
    pub const NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0: u32 = 0x0040_9040;
    pub const NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_1: u32 = 0x0040_9044;
    pub const NV_PGRAPH_PRI_FECS_METHOD_DATA: u32 = 0x0040_9500;
    pub const NV_PGRAPH_PRI_FECS_METHOD_PUSH: u32 = 0x0040_9504;
    pub const FECS_METHOD_HALT_PIPELINE: u32 = 0x0000_0004;
    pub const FECS_METHOD_WFI_GOLDEN_SAVE: u32 = 0x0000_0009;
    pub const FECS_METHOD_DISCOVER_IMAGE_SIZE: u32 = 0x0000_0010;
    pub const FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE: u32 = 0x0000_0016;
    pub const FECS_METHOD_DISCOVER_PM_IMAGE_SIZE: u32 = 0x0000_0025;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct AcrBootstrapPlan {
        pub target: AcrFalconTarget,
        pub falcon_base: u32,
        pub bundle_offset: u32,
        pub lsfm_falcon_mask: u32,
    }

    /// Resolve ACR bootstrap plan for Maxwell/Pascal (`OBJACR` `_nv005947rm`).
    /// Returns `NV_ERR_NOT_SUPPORTED` (`0x56`) on GM107/GM108 (`_nv016915rm`).
    pub fn acr_bootstrap_plan(chip: ChipId) -> Result<AcrBootstrapPlan, NvStatus> {
        let p = profile_for_chip(chip);
        match p.acr_target {
            AcrFalconTarget::None => Err(NvStatus(0x56)),
            AcrFalconTarget::Pmu => Ok(AcrBootstrapPlan {
                target: AcrFalconTarget::Pmu,
                falcon_base: PMU_FALCON_BASE,
                bundle_offset: p.acr_bundle_offset,
                // FECS (bit 0), GPCCS (bit 1), PMU (bit 2)
                lsfm_falcon_mask: 0x07,
            }),
            AcrFalconTarget::Sec2 => Ok(AcrBootstrapPlan {
                target: AcrFalconTarget::Sec2,
                falcon_base: SEC2_FALCON_BASE,
                bundle_offset: p.acr_bundle_offset,
                // FECS (bit 0), GPCCS (bit 1), PMU (bit 2), SEC2 (bit 7)
                lsfm_falcon_mask: 0x87,
            }),
        }
    }

    /// Encode WPR1 region query via self-indexed `NV_PFB_PRI_MMU_WPR_INFO` (`0x100cd4`,
    /// REA `_nv016745rm`/`_nv016948rm`). Full bounds/access decoding is
    /// `acr_wpr_region::read_region`; register `0x100cd0` is VPR.
    pub fn encode_wpr_query_mmio() -> [MmioOp; 4] {
        [
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_WPR_INFO,
                val: WPR_INFO_INDEX_WPR1_ADDR_LO,
            },
            MmioOp::Read32 {
                reg: NV_PFB_PRI_MMU_WPR_INFO,
            },
            MmioOp::Write32 {
                reg: NV_PFB_PRI_MMU_WPR_INFO,
                val: WPR_INFO_INDEX_WPR1_ADDR_HI,
            },
            MmioOp::Read32 {
                reg: NV_PFB_PRI_MMU_WPR_INFO,
            },
        ]
    }

    /// Decodes `(start, end_inclusive)` bytes from raw `NV_PFB_PRI_MMU_WPR_INFO` (`0x100cd4`)
    /// `ADDR_LO` (`index=2`) and `ADDR_HI` (`index=3`) words (`_nv016745rm`).
    pub const fn decode_wpr_bounds(lo_raw: u32, hi_raw: u32) -> Option<(u64, u64)> {
        if (lo_raw & 0xf) != WPR_INFO_INDEX_WPR1_ADDR_LO
            || (hi_raw & 0xf) != WPR_INFO_INDEX_WPR1_ADDR_HI
        {
            return None;
        }
        let start = ((lo_raw >> 4) as u64) << 12;
        let last_base = ((hi_raw >> 4) as u64) << 12;
        if start == 0 || last_base < start {
            return None;
        }
        Some((start, last_base + 0x1_ffff))
    }

    /// Discovered GR & CE runlist IDs from `NV_PTOP_DEVICE_INFO` (`0x22700`, `_nv028142rm`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PtopRunlistDiscovery {
        pub gr_runlist: u32,
        pub ce_runlist: u32,
        pub entries_scanned: u32,
    }

    /// Parses up to 64 `NV_PTOP_DEVICE_INFO` entries (`0x22700 + i*4`, `_nv028142rm`) to
    /// extract real GR and CE runlist IDs on Maxwell/Pascal.
    pub fn parse_ptop_device_info(
        mut read32: impl FnMut(u32) -> Option<u32>,
    ) -> PtopRunlistDiscovery {
        let mut gr_runlist = 0u32;
        let mut ce_runlist = 1u32;
        let mut entries_scanned = 0u32;
        let mut current_engine_type: Option<u32> = None;
        let mut i = 0u32;
        while i < 64 {
            let Some(word) = read32(0x0002_2700 + i * 4) else {
                break;
            };
            if word == 0 || word == 0xffff_ffff || (word >> 20) == 0xbad {
                break;
            }
            entries_scanned += 1;
            let entry_type = word & 0x3;
            match entry_type {
                // ENTRY_ENGINE_TYPE (3): engine enum in bits [30:26]
                3 => {
                    current_engine_type = Some((word >> 26) & 0x1f);
                }
                // ENTRY_DATA (1): runlist_id valid when bit 28 set, runlist in bits [13:9]
                1 if (word & (1 << 28)) != 0 => {
                    let rl = (word >> 9) & 0x1f;
                    match current_engine_type {
                        Some(0) => gr_runlist = rl,     // GR
                        Some(1..=3) => ce_runlist = rl, // CE0..CE2
                        _ => {}
                    }
                }
                _ => {}
            }
            if (word & (1 << 31)) == 0 {
                current_engine_type = None;
            }
            i += 1;
        }
        PtopRunlistDiscovery {
            gr_runlist,
            ce_runlist,
            entries_scanned,
        }
    }

    /// Exact `OBJPMU` reset (`_nv006032rm +0x78`):
    /// - `GM107..GP100` (`_nv052249rm`): returns `NvStatus(0x56)` (no `0x10a3c0` PRI reset).
    /// - `GP102..GP108` (`_nv052252rm`): writes `0x10a3c0 = hold_reset ? 1 : 0` followed by
    ///   10 readbacks of `0x10a3c0` to flush the reset pulse.
    pub fn pmu_pri_reset_mmio(
        chip: ChipId,
        hold_reset: bool,
        out: &mut [MmioOp; 11],
    ) -> Result<usize, NvStatus> {
        let p = profile_for_chip(chip);
        if !p.pmu_pri_reset {
            return Err(NvStatus(0x56));
        }
        out[0] = MmioOp::Write32 {
            reg: NV_PPWR_FALCON_ENGINE,
            val: hold_reset as u32,
        };
        let mut i = 1;
        while i < 11 {
            out[i] = MmioOp::Read32 {
                reg: NV_PPWR_FALCON_ENGINE,
            };
            i += 1;
        }
        Ok(11)
    }

    /// Exact `_nv028456rm`: Falcon DMEM write sequence via `falcon_base + 0x1c0 + port*8`
    /// (`DMEMC` with `AINCW` `0x01000000`) and `falcon_base + 0x1c4 + port*8` (`DMEMD`).
    pub fn falcon_dmem_write_mmio(
        falcon_base: u32,
        port: u32,
        dmem_offset: u32,
        words: &[u32],
        out: &mut [MmioOp],
    ) -> Result<usize, NvStatus> {
        if (dmem_offset & 3) != 0 || port >= 4 || out.len() < words.len() + 1 {
            return Err(NvStatus(0x1f));
        }
        let dmemc = falcon_base + FALCON_DMEMC_BASE + port * 8;
        let dmemd = falcon_base + FALCON_DMEMD_BASE + port * 8;
        out[0] = MmioOp::Write32 {
            reg: dmemc,
            val: (dmem_offset & 0x00ff_fffc) | FALCON_MEMC_AINCW,
        };
        let mut i = 0;
        while i < words.len() {
            out[i + 1] = MmioOp::Write32 {
                reg: dmemd,
                val: words[i],
            };
            i += 1;
        }
        Ok(words.len() + 1)
    }

    /// Encode FECS method push for Maxwell/Pascal GR golden context discovery/creation
    /// (`NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX(0)` clear -> `METHOD_DATA` -> `METHOD_PUSH` ->
    /// poll `MAILBOX(0)` non-zero).
    pub fn fecs_method_push_mmio(method: u32, data: u32) -> [MmioOp; 4] {
        [
            MmioOp::Write32 {
                reg: NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0,
                val: 0,
            },
            MmioOp::Write32 {
                reg: NV_PGRAPH_PRI_FECS_METHOD_DATA,
                val: data,
            },
            MmioOp::Write32 {
                reg: NV_PGRAPH_PRI_FECS_METHOD_PUSH,
                val: method,
            },
            MmioOp::Read32 {
                reg: NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0,
            },
        ]
    }

    /// FECS golden context size discovery for Maxwell/Pascal pre-GSP bring-up. Pushes
    /// `FECS_METHOD_DISCOVER_IMAGE_SIZE` through `exec` (which returns the last read) and no
    /// other method: stock 580.178.04 does not follow it with `FECS_METHOD_HALT_PIPELINE`
    /// (#1918). Returns `0x18_0000` when FECS gives no plausible size.
    pub fn discover_fecs_ctx_size<E>(
        mut exec: impl FnMut(&[MmioOp]) -> Result<u32, E>,
    ) -> Result<u64, E> {
        let size = exec(&fecs_method_push_mmio(FECS_METHOD_DISCOVER_IMAGE_SIZE, 0))?;
        if valid_legacy_fecs_ctx_size(size) {
            Ok(u64::from(size))
        } else {
            Ok(0x18_0000)
        }
    }

    /// FECS `FALCON_CPUCTL`.
    pub const NV_PGRAPH_PRI_FECS_CPUCTL: u32 = 0x0040_9100;

    /// `NV_PGRAPH_PRI_FECS_CPUCTL` shows that FECS does not run: the Falcon is halted (bit 4), or
    /// the graphics engine is off and answers with a PRI error. Every compute context needs FECS.
    /// All ones is a lost GPU, which says nothing about FECS.
    pub const fn fecs_is_stopped(cpuctl: u32) -> bool {
        cpuctl != u32::MAX && (cpuctl >> 20 == 0xbad || cpuctl & 0x10 != 0)
    }

    /// Poll iterations for `exec_mmio_ops`. Matches the kernel bring-up loops
    /// (10_000 x 1 us); a poll that never matches must fail loudly, never
    /// silently continue with the last observed value.
    pub const MMIO_POLL_ITERATIONS: u32 = 10_000;

    /// Failure classes for `exec_mmio_ops`. `Register` preserves the provider's
    /// own error; `BusLost` is a `0xffff_ffff`/`0xbad*` BAR0 readback (device
    /// gone or reset); `Timeout` means the poll exhausted `MMIO_POLL_ITERATIONS`
    /// without matching.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ExecError<E> {
        Register(E),
        BusLost,
        Timeout,
    }

    /// Executes a slice of `MmioOp` against a caller-owned register provider,
    /// returning the last read value (if any). Polls are decomposed into plain
    /// `Read32` operations, so the provider never receives `Poll32`. A poll
    /// that reads a lost BAR0 (`0xffff_ffff` or `0xbad*_****`) or never reaches
    /// its condition is an error instead of a silent success with a stale
    /// readback.
    pub fn exec_mmio_ops<E: Copy>(
        mut apply: impl FnMut(MmioOp) -> Result<u32, E>,
        ops: &[MmioOp],
        mut delay_us: impl FnMut(),
    ) -> Result<u32, ExecError<E>> {
        let mut last_read = 0u32;
        for &op in ops {
            match op {
                MmioOp::Write32 { .. } => {
                    apply(op).map_err(ExecError::Register)?;
                }
                MmioOp::Read32 { .. } => {
                    last_read = apply(op).map_err(ExecError::Register)?;
                }
                MmioOp::Poll32 { reg, mask, expect } => {
                    let mut matched = false;
                    for _ in 0..MMIO_POLL_ITERATIONS {
                        let value = apply(MmioOp::Read32 { reg }).map_err(ExecError::Register)?;
                        if value == u32::MAX || value >> 20 == 0xbad {
                            return Err(ExecError::BusLost);
                        }
                        last_read = value;
                        if value & mask == expect {
                            matched = true;
                            break;
                        }
                        delay_us();
                    }
                    if !matched {
                        return Err(ExecError::Timeout);
                    }
                }
            }
        }
        Ok(last_read)
    }

    /// GM107 GR netlist firmware descriptor in `580.178.04` `nv-kernel.o_binary`
    /// (`_nv032796rm`, HAL index `0x18`; appended to `gm20x.fw` by `extract_gv100_firmware.py`).
    pub const GM107_GR_NETLIST_DESCRIPTOR: u32 = 0x0114_7e08;
    /// Upper bound on the decoded GM107 GR netlist image (128 KiB).
    pub const GM107_GR_NETLIST_MAX_BYTES: usize = 0x2_0000;

    /// `NV_PMC_ENABLE_PGRAPH` (bit 12): graphics engine reset gate (`gm107/dev_master.h`).
    pub const NV_PMC_ENABLE_PGRAPH: u32 = 1 << 12;
    /// `NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX(0)` (`gm107/dev_graphics_nobundle.h`, `gr_fecs_start.rs`).
    pub const NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0: u32 = 0x0040_9800;
    /// Falcon `CPUCTL_ALIAS` offset (`gm107/dev_falcon_v4.h`).
    pub const FALCON_CPUCTL_ALIAS: u32 = 0x130;
    /// `NV_PFALCON_FALCON_CPUCTL_STARTCPU` (bit 1) and `ALIAS_EN` (bit 6).
    pub const FALCON_CPUCTL_STARTCPU: u32 = 1 << 1;
    pub const FALCON_CPUCTL_ALIAS_EN: u32 = 1 << 6;
    /// `NV_PFALCON_FALCON_DMACTL` IMEM/DMEM scrub status bits (`bits 2:1`).
    pub const FALCON_DMACTL_SCRUBBING: u32 = 0x6;
    /// `NV_PFALCON_FALCON_IRQMCLR` (`gm107/dev_falcon_v4.h`, `gr_level::falcon_unload`).
    pub const FALCON_IRQMCLR: u32 = 0x14;
    /// `NV_PFALCON_FALCON_ITFEN` (`gm107/dev_falcon_v4.h`, `gr_level::falcon_unload`):
    /// bits `1:0` (`CTXEN`/`MTHDEN`).
    pub const FALCON_ITFEN: u32 = 0x48;
    pub const FALCON_ITFEN_MASK: u32 = 0x3;
    /// `NV_PFALCON_FALCON_HWCFG`: bits `8:0` IMEM blocks, bits `17:9` DMEM blocks (256 B/block);
    /// the DMEM size is decoded by `wpr_blob::dmem_bytes`.
    pub const FALCON_HWCFG: u32 = 0x108;
    const FALCON_MEM_BLOCK_BYTES: usize = 256;
    /// 16-bit `IMEMC`/`DMEMC` offset limit.
    const FALCON_MEM_MAX_BYTES: usize = 0x1_0000;
    /// FECS watchdog method and timeout value (`gr_fecs_start.rs`).
    pub const FECS_METHOD_WATCHDOG: u32 = 0x21;
    pub const FECS_WATCHDOG_TIMEOUT: u32 = 0x7fff_ffff;

    /// Maximum poll duration (2 s) and step (10 us) for GM107 scrub, ready, and query waits.
    pub const GM107_FECS_POLL_TIMEOUT_US: u32 = 2_000_000;
    pub const GM107_FECS_POLL_STEP_US: u32 = 10;
    /// Bounded scrub wait (10 ms) during best-effort error cleanup so failure recovery never
    /// doubles a 2 s busy-wait.
    pub const GM107_FECS_CLEANUP_SCRUB_TIMEOUT_US: u32 = 10_000;
    /// Tries at turning PGRAPH back on in cleanup, each a write and its readback.
    pub const GM107_PGRAPH_RESTORE_ATTEMPTS: u32 = 3;
    /// Number of leading 32-bit words read back per Falcon section to verify upload integrity.
    pub const GM107_FALCON_VERIFY_WORDS: usize = 16;

    /// Failure classes for GM107 non-secure FECS/GPCCS netlist boot.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Gm107FecsError {
        UnsupportedChip,
        NetlistInvalid,
        Register(NvStatus),
        BusLost,
        ResetFailed,
        ScrubTimeout,
        VerifyMismatch,
        ReadyTimeout,
        /// `NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0` still held a value after it was cleared.
        MailboxNotCleared,
        QueryTimeout,
        InvalidSize,
    }

    /// Failure detail for GM107 non-secure FECS/GPCCS netlist boot.
    ///
    /// `recovered` is `true` only when error-path cleanup confirmed BAR0 is valid,
    /// PGRAPH is enabled in `NV_PMC_ENABLE`, both Falcons finished scrubbing, and
    /// `NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0` was cleared — meaning the caller can safely
    /// fall back to the legacy pre-GSP step-4 discovery path.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Gm107FecsFailure {
        pub error: Gm107FecsError,
        pub recovered: bool,
    }

    /// Maps a [`boot_gm107_fecs_gpccs`] outcome for pre-GSP step 4:
    /// - `Ok(sizes)` -> `Ok(Some(u64::from(sizes.main_ctx)))`
    /// - `Err(f)` with `f.recovered` -> `Ok(None)` (fall through to legacy step 4)
    /// - `Err(f)` with `!f.recovered` -> `Err(f.error)` (preserve error; GPU state unconfirmed)
    ///   and the error goes to `report`, because the Falcons may still be running
    pub fn gm107_netlist_step4_outcome(
        result: Result<Gm107FecsSizes, Gm107FecsFailure>,
        report: impl FnOnce(Gm107FecsError),
    ) -> Result<Option<u64>, Gm107FecsError> {
        match result {
            Ok(sizes) => Ok(Some(u64::from(sizes.main_ctx))),
            Err(failure) if failure.recovered => Ok(None),
            Err(failure) => {
                report(failure.error);
                Err(failure.error)
            }
        }
    }

    /// Borrowed FECS and GPCCS DMEM/IMEM slices (regions 0..4) from a decoded GM107 GR netlist.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Gm107FecsImages<'a> {
        pub fecs_dmem: &'a [u8],
        pub fecs_imem: &'a [u8],
        pub gpccs_dmem: &'a [u8],
        pub gpccs_imem: &'a [u8],
    }

    impl Gm107FecsImages<'_> {
        /// Whether all four images have content; an empty one must never reach a Falcon.
        fn all_present(&self) -> bool {
            !(self.fecs_dmem.is_empty()
                || self.fecs_imem.is_empty()
                || self.gpccs_dmem.is_empty()
                || self.gpccs_imem.is_empty())
        }
    }

    /// Context image sizes reported by FECS via `NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX(0)`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Gm107FecsSizes {
        pub main_ctx: u32,
        pub zcull_ctx: u32,
        pub pm_ctx: u32,
    }

    #[inline]
    fn bar0_valid(v: u32) -> bool {
        v != u32::MAX && (v >> 20) != 0xbad
    }

    /// Returns `true` when a legacy FECS `DISCOVER_IMAGE_SIZE` readback is a plausible
    /// context size (>= 4 KiB and not a `0xffff_ffff` or `0xbad*_****` PRI/BAR0 error word).
    #[inline]
    pub fn valid_legacy_fecs_ctx_size(fecs_size: u32) -> bool {
        fecs_size >= 0x1000 && bar0_valid(fecs_size)
    }

    fn check_falcon_capacity(
        io: &mut impl crate::gpu::registers::RegisterIo,
        base: u32,
        dmem: &[u8],
        imem: &[u8],
    ) -> Result<(), Gm107FecsError> {
        let hwcfg = io
            .read32(base + FALCON_HWCFG)
            .map_err(Gm107FecsError::Register)?;
        if !bar0_valid(hwcfg) {
            return Err(Gm107FecsError::BusLost);
        }
        let imem_cap =
            (((hwcfg & 0x1ff) as usize) * FALCON_MEM_BLOCK_BYTES).min(FALCON_MEM_MAX_BYTES);
        let dmem_cap = (crate::gpu::wpr_blob::dmem_bytes(hwcfg) as usize).min(FALCON_MEM_MAX_BYTES);
        let imem_padded = imem
            .len()
            .div_ceil(FALCON_MEM_BLOCK_BYTES)
            .saturating_mul(FALCON_MEM_BLOCK_BYTES);
        let dmem_padded = dmem.len().div_ceil(4).saturating_mul(4);
        if imem_cap == 0 || dmem_cap == 0 || imem_padded > imem_cap || dmem_padded > dmem_cap {
            return Err(Gm107FecsError::NetlistInvalid);
        }
        Ok(())
    }

    /// Parses regions 0..4 (FECS data, FECS code, GPCCS data, GPCCS code) from a decoded
    /// GM107 GR netlist record (`0x1147e08`).
    pub fn extract_gm107_fecs_images(
        netlist_bytes: &[u8],
    ) -> Result<Gm107FecsImages<'_>, Gm107FecsError> {
        if netlist_bytes.is_empty() || netlist_bytes.len() > GM107_GR_NETLIST_MAX_BYTES {
            return Err(Gm107FecsError::NetlistInvalid);
        }
        let parsed = crate::gpu::gr_netlist::Netlist::parse(
            netlist_bytes,
            crate::gpu::gr_netlist::Limits {
                max_bytes: GM107_GR_NETLIST_MAX_BYTES,
                max_regions: 4096,
            },
        )
        .map_err(|_| Gm107FecsError::NetlistInvalid)?;
        let fecs_dmem = parsed.get(0).ok_or(Gm107FecsError::NetlistInvalid)?.bytes;
        let fecs_imem = parsed.get(1).ok_or(Gm107FecsError::NetlistInvalid)?.bytes;
        let gpccs_dmem = parsed.get(2).ok_or(Gm107FecsError::NetlistInvalid)?.bytes;
        let gpccs_imem = parsed.get(3).ok_or(Gm107FecsError::NetlistInvalid)?.bytes;
        let images = Gm107FecsImages {
            fecs_dmem,
            fecs_imem,
            gpccs_dmem,
            gpccs_imem,
        };
        if !images.all_present() {
            return Err(Gm107FecsError::NetlistInvalid);
        }
        Ok(images)
    }

    fn load_falcon_dmem(
        io: &mut impl crate::gpu::registers::RegisterIo,
        base: u32,
        data: &[u8],
    ) -> Result<(), Gm107FecsError> {
        io.write32(base + FALCON_DMEMC_BASE, FALCON_MEMC_AINCW)
            .map_err(Gm107FecsError::Register)?;
        let words = data.len().div_ceil(4);
        let mut i = 0usize;
        while i < words {
            io.write32(base + FALCON_DMEMD_BASE, crate::le::u32(data, 4 * i))
                .map_err(Gm107FecsError::Register)?;
            i += 1;
        }
        Ok(())
    }

    fn load_falcon_imem(
        io: &mut impl crate::gpu::registers::RegisterIo,
        base: u32,
        data: &[u8],
    ) -> Result<(), NvStatus> {
        load_blocks(&mut Relative { io, base }, data, 0, false, 0)
    }

    fn verify_falcon_prefix(
        io: &mut impl crate::gpu::registers::RegisterIo,
        base: u32,
        ctl: u32,
        port: u32,
        data: &[u8],
    ) -> Result<(), Gm107FecsError> {
        io.write32(base + ctl, FALCON_MEMC_AINCR)
            .map_err(Gm107FecsError::Register)?;
        let words = data.len().div_ceil(4).min(GM107_FALCON_VERIFY_WORDS);
        let mut i = 0usize;
        while i < words {
            let got = io.read32(base + port).map_err(Gm107FecsError::Register)?;
            if got != crate::le::u32(data, 4 * i) {
                return Err(Gm107FecsError::VerifyMismatch);
            }
            i += 1;
        }
        Ok(())
    }

    /// `nvkm_falcon_v1_start` (Nouveau's `nvkm/falcon/v1.c`, Linux v6.8, MIT): a Falcon that has
    /// the alias register is started through it.
    pub(in crate::gpu) fn start_falcon(
        io: &mut impl crate::gpu::registers::RegisterIo,
        base: u32,
    ) -> Result<(), Gm107FecsError> {
        let cpuctl = io
            .read32(base + FALCON_CPUCTL)
            .map_err(Gm107FecsError::Register)?;
        if !bar0_valid(cpuctl) {
            return Err(Gm107FecsError::BusLost);
        }
        let target = if cpuctl & FALCON_CPUCTL_ALIAS_EN != 0 {
            base + FALCON_CPUCTL_ALIAS
        } else {
            base + FALCON_CPUCTL
        };
        io.write32(target, FALCON_CPUCTL_STARTCPU)
            .map_err(Gm107FecsError::Register)
    }

    /// Clears FECS ctxsw mailbox 0 and confirms it by readback: a write that reports success is not
    /// enough, since a value left in the mailbox would pass for the next answer.
    fn clear_fecs_mailbox(
        io: &mut impl crate::gpu::registers::RegisterIo,
    ) -> Result<(), Gm107FecsError> {
        io.write32(NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0, 0)
            .map_err(Gm107FecsError::Register)?;
        match io.read32(NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0) {
            Ok(0) => Ok(()),
            Ok(value) if bar0_valid(value) => Err(Gm107FecsError::MailboxNotCleared),
            Ok(_) => Err(Gm107FecsError::BusLost),
            Err(status) => Err(Gm107FecsError::Register(status)),
        }
    }

    /// Pushes a FECS method once mailbox 0 is confirmed clear for its answer.
    pub(in crate::gpu) fn push_fecs_method(
        io: &mut impl crate::gpu::registers::RegisterIo,
        method: u32,
        data: u32,
    ) -> Result<(), Gm107FecsError> {
        clear_fecs_mailbox(io)?;
        io.write32(NV_PGRAPH_PRI_FECS_METHOD_DATA, data)
            .map_err(Gm107FecsError::Register)?;
        io.write32(NV_PGRAPH_PRI_FECS_METHOD_PUSH, method)
            .map_err(Gm107FecsError::Register)
    }

    /// Starts GPCCS, then FECS, once both are loaded (`gf100_gr_init_ctxctl_ext` in Nouveau's
    /// `nvkm/engine/gr/gf100.c`, Linux v6.8, MIT). FECS mailbox 0 turns odd when they are ready.
    pub(in crate::gpu) fn start_loaded_gpccs_fecs(
        io: &mut impl crate::gpu::registers::RegisterIo,
    ) -> Result<(), Gm107FecsError> {
        clear_fecs_mailbox(io)?;
        io.write32(GPCCS_FALCON_BASE + FALCON_DMACTL, 0)
            .map_err(Gm107FecsError::Register)?;
        io.write32(FECS_FALCON_BASE + FALCON_DMACTL, 0)
            .map_err(Gm107FecsError::Register)?;
        start_falcon(io, GPCCS_FALCON_BASE)?;
        start_falcon(io, FECS_FALCON_BASE)
    }

    fn query_fecs_mailbox(
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
        method: u32,
    ) -> Result<u32, Gm107FecsError> {
        push_fecs_method(io, method, 0)?;
        let mut waited = 0u32;
        loop {
            let value = io
                .read32(NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0)
                .map_err(Gm107FecsError::Register)?;
            if !bar0_valid(value) {
                return Err(Gm107FecsError::BusLost);
            }
            if value != 0 {
                return Ok(value);
            }
            if waited >= GM107_FECS_POLL_TIMEOUT_US {
                return Err(Gm107FecsError::QueryTimeout);
            }
            delay_us(GM107_FECS_POLL_STEP_US);
            waited = waited.saturating_add(GM107_FECS_POLL_STEP_US);
        }
    }

    /// Best-effort Falcon interface disable and interrupt mask matching stock `_nv027643rm` /
    /// `_nv029887rm` (`gr_level::falcon_unload`). Aborts without writing if BAR0 is unreadable.
    fn quiesce_gm107_falcon(
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
        base: u32,
    ) {
        let Ok(itfen) = io.read32(base + FALCON_ITFEN) else {
            return;
        };
        if !bar0_valid(itfen) {
            return;
        }
        if itfen & FALCON_ITFEN_MASK != 0 {
            let _ = io.write32(base + FALCON_ITFEN, itfen & !FALCON_ITFEN_MASK);
        }
        delay_us(1);
        let _ = io.write32(base + FALCON_IRQMCLR, 0xffff_ffff);
    }

    /// Sets PGRAPH on in `NV_PMC_ENABLE` from the saved `pmc` and confirms it by readback. A
    /// failed write or read is retried, up to [`GM107_PGRAPH_RESTORE_ATTEMPTS`] in all, so one
    /// transient error does not leave PGRAPH disabled.
    fn restore_pgraph_enable(io: &mut impl crate::gpu::registers::RegisterIo, pmc: u32) -> bool {
        let mut attempt = 0u32;
        while attempt < GM107_PGRAPH_RESTORE_ATTEMPTS {
            if io
                .write32(NV_PMC_ENABLE, pmc | NV_PMC_ENABLE_PGRAPH)
                .is_ok()
                && matches!(
                    io.read32(NV_PMC_ENABLE),
                    Ok(on) if bar0_valid(on) && on & NV_PMC_ENABLE_PGRAPH != 0
                )
            {
                return true;
            }
            attempt += 1;
        }
        false
    }

    /// Waits up to `timeout_us` for FECS and GPCCS IMEM/DMEM scrubbing (`FALCON_DMACTL` bits 2:1)
    /// to complete. The first check comes before any delay, so a `timeout_us` of 0 checks once.
    fn wait_gm107_falcon_scrub(
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
        timeout_us: u32,
    ) -> Result<(), Gm107FecsError> {
        let mut waited = 0u32;
        loop {
            let fecs = io
                .read32(FECS_FALCON_BASE + FALCON_DMACTL)
                .map_err(Gm107FecsError::Register)?;
            let gpccs = io
                .read32(GPCCS_FALCON_BASE + FALCON_DMACTL)
                .map_err(Gm107FecsError::Register)?;
            if !bar0_valid(fecs) || !bar0_valid(gpccs) {
                return Err(Gm107FecsError::BusLost);
            }
            if (fecs | gpccs) & FALCON_DMACTL_SCRUBBING == 0 {
                return Ok(());
            }
            if waited >= timeout_us {
                return Err(Gm107FecsError::ScrubTimeout);
            }
            delay_us(GM107_FECS_POLL_STEP_US);
            waited = waited.saturating_add(GM107_FECS_POLL_STEP_US);
        }
    }

    /// Reads `NV_PMC_ENABLE` for cleanup, trying a failed or invalid read once more.
    fn read_pmc_enable(io: &mut impl crate::gpu::registers::RegisterIo) -> Option<u32> {
        let mut read = || io.read32(NV_PMC_ENABLE).ok().filter(|&v| bar0_valid(v));
        read().or_else(read)
    }

    /// Best-effort cleanup after any failure once PGRAPH reset or Falcon bring-up has started:
    /// quiesces FECS/GPCCS interfaces and interrupts (stock `_nv027643rm`/`_nv029887rm`),
    /// ensures PGRAPH is reset (stopping any started Falcon) and left enabled in `NV_PMC_ENABLE`
    /// with scrubbed IMEM/DMEM and a zeroed ctxsw mailbox 0 — the quiescent state expected by
    /// the legacy step-4 fallback path.
    ///
    /// `turned_off_from` is the `NV_PMC_ENABLE` value from before the caller turned PGRAPH off, if
    /// it did: PGRAPH is turned back on from it even when the register can't be read here.
    fn cleanup_gm107_gr_after_error(
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
        quiesce_falcons: bool,
        pulse_reset: bool,
        turned_off_from: Option<u32>,
    ) -> bool {
        let pmc = match read_pmc_enable(io) {
            Some(pmc) => pmc,
            // Nothing can be confirmed from here, but PGRAPH must not stay off.
            None => {
                if let Some(saved) = turned_off_from {
                    let _ = restore_pgraph_enable(io, saved);
                }
                return false;
            }
        };
        let was_enabled = pmc & NV_PMC_ENABLE_PGRAPH != 0;
        if quiesce_falcons && was_enabled {
            quiesce_gm107_falcon(io, delay_us, FECS_FALCON_BASE);
            quiesce_gm107_falcon(io, delay_us, GPCCS_FALCON_BASE);
        }
        let need_scrub = !was_enabled || pulse_reset;
        if !was_enabled {
            if !restore_pgraph_enable(io, pmc) {
                return false;
            }
        } else if pulse_reset {
            let mut reset_confirmed = false;
            if io
                .write32(NV_PMC_ENABLE, pmc & !NV_PMC_ENABLE_PGRAPH)
                .is_ok()
            {
                // Flush the reset write and confirm bit 12 cleared.
                reset_confirmed =
                    matches!(read_pmc_enable(io), Some(off) if off & NV_PMC_ENABLE_PGRAPH == 0);
            }
            // PGRAPH goes back on whether or not the clear was confirmed, but an unconfirmed
            // clear does not show the Falcons stopped.
            if !restore_pgraph_enable(io, pmc) || !reset_confirmed {
                return false;
            }
        }
        // Without a reset here nothing is scrubbing, so one check is enough.
        let timeout_us = if need_scrub {
            GM107_FECS_CLEANUP_SCRUB_TIMEOUT_US
        } else {
            0
        };
        let scrub_done = match wait_gm107_falcon_scrub(io, delay_us, timeout_us) {
            Ok(()) => true,
            Err(Gm107FecsError::ScrubTimeout) => false,
            Err(_) => return false,
        };
        // Only a confirmed clear shows that the mailbox is readable and holds no old answer.
        let mailbox_clear = clear_fecs_mailbox(io).is_ok();
        scrub_done && mailbox_clear
    }

    /// Resets PGRAPH via `NV_PMC_ENABLE` bit 12 and waits for FECS and GPCCS IMEM/DMEM
    /// scrubbing (`FALCON_DMACTL` bits 2:1) to complete (MIT nouveau `gf100_gr_reset`).
    /// Separated from [`load_and_start_gm107_fecs_gpccs`] so later GM107 GR non-context init
    /// can run between reset and falcon start without duplicating falcon loading.
    /// On failure after clearing PGRAPH, attempts best-effort recovery so PGRAPH is not left
    /// disabled.
    pub fn reset_gm107_gr_and_wait_scrub(
        chip: ChipId,
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<(), Gm107FecsFailure> {
        if chip != ChipId::Gm107 {
            return Err(Gm107FecsFailure {
                error: Gm107FecsError::UnsupportedChip,
                recovered: false,
            });
        }
        let pmc = io.read32(NV_PMC_ENABLE).map_err(|st| Gm107FecsFailure {
            error: Gm107FecsError::Register(st),
            recovered: false,
        })?;
        if !bar0_valid(pmc) {
            return Err(Gm107FecsFailure {
                error: Gm107FecsError::BusLost,
                recovered: false,
            });
        }
        io.write32(NV_PMC_ENABLE, pmc & !NV_PMC_ENABLE_PGRAPH)
            .map_err(|st| Gm107FecsFailure {
                error: Gm107FecsError::Register(st),
                recovered: false,
            })?;
        let mut disable_ignored = false;
        let mut reset_confirmed = false;
        let res = (|| -> Result<(), Gm107FecsError> {
            let off = io.read32(NV_PMC_ENABLE).map_err(Gm107FecsError::Register)?;
            if !bar0_valid(off) {
                return Err(Gm107FecsError::BusLost);
            }
            if (off & NV_PMC_ENABLE_PGRAPH) != 0 {
                disable_ignored = true;
                return Err(Gm107FecsError::ResetFailed);
            }
            reset_confirmed = true;
            io.write32(NV_PMC_ENABLE, off | NV_PMC_ENABLE_PGRAPH)
                .map_err(Gm107FecsError::Register)?;
            let on = io.read32(NV_PMC_ENABLE).map_err(Gm107FecsError::Register)?;
            if !bar0_valid(on) {
                return Err(Gm107FecsError::BusLost);
            }
            if (on & NV_PMC_ENABLE_PGRAPH) == 0 {
                return Err(Gm107FecsError::ResetFailed);
            }
            wait_gm107_falcon_scrub(io, delay_us, GM107_FECS_POLL_TIMEOUT_US)
        })();
        if let Err(err) = res {
            if disable_ignored {
                return Err(Gm107FecsFailure {
                    error: err,
                    recovered: false,
                });
            }
            let quiesce = matches!(err, Gm107FecsError::ScrubTimeout);
            // An unread or unreadable flush does not show the Falcons stopped: cleanup must
            // then reset PGRAPH itself and confirm it before the legacy path may run.
            let recovered =
                cleanup_gm107_gr_after_error(io, delay_us, quiesce, !reset_confirmed, Some(pmc));
            return Err(Gm107FecsFailure {
                error: err,
                recovered,
            });
        }
        Ok(())
    }

    /// Loads GM107 FECS and GPCCS DMEM/IMEM non-securely (GM107 has no ACR per `_nv016915rm`),
    /// verifies the uploaded prefix, starts GPCCS then FECS, waits for FECS ctxsw ready on
    /// `0x409800`, sets the FECS watchdog timeout, and queries main/zcull/PM context sizes
    /// (MIT nouveau `nvkm/falcon/v1.c` and `nvkm/engine/gr/gf100.c`).
    pub fn load_and_start_gm107_fecs_gpccs(
        chip: ChipId,
        images: &Gm107FecsImages<'_>,
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<Gm107FecsSizes, Gm107FecsFailure> {
        if chip != ChipId::Gm107 {
            return Err(Gm107FecsFailure {
                error: Gm107FecsError::UnsupportedChip,
                recovered: false,
            });
        }
        if !images.all_present() {
            return Err(Gm107FecsFailure {
                error: Gm107FecsError::NetlistInvalid,
                recovered: false,
            });
        }

        let res = (|| -> Result<Gm107FecsSizes, Gm107FecsError> {
            check_falcon_capacity(io, FECS_FALCON_BASE, images.fecs_dmem, images.fecs_imem)?;
            check_falcon_capacity(io, GPCCS_FALCON_BASE, images.gpccs_dmem, images.gpccs_imem)?;
            load_falcon_dmem(io, FECS_FALCON_BASE, images.fecs_dmem)?;
            load_falcon_imem(io, FECS_FALCON_BASE, images.fecs_imem)
                .map_err(Gm107FecsError::Register)?;
            load_falcon_dmem(io, GPCCS_FALCON_BASE, images.gpccs_dmem)?;
            load_falcon_imem(io, GPCCS_FALCON_BASE, images.gpccs_imem)
                .map_err(Gm107FecsError::Register)?;

            verify_falcon_prefix(
                io,
                FECS_FALCON_BASE,
                FALCON_DMEMC_BASE,
                FALCON_DMEMD_BASE,
                images.fecs_dmem,
            )?;
            verify_falcon_prefix(
                io,
                FECS_FALCON_BASE,
                FALCON_IMEMC_BASE,
                FALCON_IMEMD_BASE,
                images.fecs_imem,
            )?;
            verify_falcon_prefix(
                io,
                GPCCS_FALCON_BASE,
                FALCON_DMEMC_BASE,
                FALCON_DMEMD_BASE,
                images.gpccs_dmem,
            )?;
            verify_falcon_prefix(
                io,
                GPCCS_FALCON_BASE,
                FALCON_IMEMC_BASE,
                FALCON_IMEMD_BASE,
                images.gpccs_imem,
            )?;

            start_loaded_gpccs_fecs(io)?;

            let mut waited = 0u32;
            loop {
                let mb0 = io
                    .read32(NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0)
                    .map_err(Gm107FecsError::Register)?;
                if !bar0_valid(mb0) {
                    return Err(Gm107FecsError::BusLost);
                }
                if mb0 & 1 != 0 {
                    break;
                }
                if waited >= GM107_FECS_POLL_TIMEOUT_US {
                    return Err(Gm107FecsError::ReadyTimeout);
                }
                delay_us(GM107_FECS_POLL_STEP_US);
                waited = waited.saturating_add(GM107_FECS_POLL_STEP_US);
            }

            push_fecs_method(io, FECS_METHOD_WATCHDOG, FECS_WATCHDOG_TIMEOUT)?;

            let main_ctx = query_fecs_mailbox(io, delay_us, FECS_METHOD_DISCOVER_IMAGE_SIZE)?;
            if !valid_legacy_fecs_ctx_size(main_ctx) {
                return Err(Gm107FecsError::InvalidSize);
            }
            let zcull_ctx =
                query_fecs_mailbox(io, delay_us, FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE)?;
            let pm_ctx = query_fecs_mailbox(io, delay_us, FECS_METHOD_DISCOVER_PM_IMAGE_SIZE)?;
            Ok(Gm107FecsSizes {
                main_ctx,
                zcull_ctx,
                pm_ctx,
            })
        })();
        match res {
            Ok(sizes) => Ok(sizes),
            Err(err) => {
                let recovered = cleanup_gm107_gr_after_error(io, delay_us, true, true, None);
                Err(Gm107FecsFailure {
                    error: err,
                    recovered,
                })
            }
        }
    }

    /// Full standalone GM107 FECS/GPCCS non-secure boot: resets PGRAPH, waits for Falcon
    /// scrubbing, loads and verifies FECS/GPCCS netlist images, starts GPCCS then FECS,
    /// and discovers GR context buffer sizes via `0x409800`.
    pub fn boot_gm107_fecs_gpccs(
        chip: ChipId,
        images: &Gm107FecsImages<'_>,
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> Result<Gm107FecsSizes, Gm107FecsFailure> {
        reset_gm107_gr_and_wait_scrub(chip, io, delay_us)?;
        load_and_start_gm107_fecs_gpccs(chip, images, io, delay_us)
    }

    /// Quiesces GM107 FECS/GPCCS, pulses PGRAPH reset via `NV_PMC_ENABLE` bit 12, waits for
    /// IMEM/DMEM scrub, and clears `NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0`, leaving GR in the state
    /// stock `580.178.04` leaves at unbind (observed on M10 die 3 and K1200: `CPUCTL = 0x10`
    /// halted, mailbox 0 clear), so a warm stop cannot leave netlist firmware resident across
    /// a later open or pack rollback.
    pub fn unload_gm107_fecs_gpccs(
        chip: ChipId,
        io: &mut impl crate::gpu::registers::RegisterIo,
        delay_us: &mut impl FnMut(u32),
    ) -> bool {
        if chip != ChipId::Gm107 {
            return false;
        }
        cleanup_gm107_gr_after_error(io, delay_us, true, true, None)
    }

    /// Runs `unload` when the runtime lets go of a GPU, for both ways that happens: a warm stop
    /// and a failed activation. Nothing runs unless this start `booted` the netlist Falcons and
    /// the engines are `retired`: the unload resets PGRAPH, which would cut off live work.
    /// Falcons left loaded always go to `report`: with the unload's error, or with `-EBUSY` when it
    /// was skipped for engines not retired. Only the unload's own error is returned, since the
    /// caller already has the reason the engines did not retire.
    pub fn unload_booted_gm107_netlist(
        booted: bool,
        retired: bool,
        unload: impl FnOnce() -> Result<(), i32>,
        report: impl FnOnce(i32),
    ) -> Result<(), i32> {
        if !booted {
            return Ok(());
        }
        if !retired {
            report(crate::rmapi::system::EBUSY);
            return Ok(());
        }
        let result = unload();
        if let Err(err) = result {
            report(err);
        }
        result
    }
}

/// Maxwell & Pascal FIFO Runlist (8-byte entries), CCSR (`0x800000`), and PBDMA/RAMFC
/// channel initialization.
///
/// REA symbols in `nv-kernel.o_binary` (580.178.04):
/// - `_nv040406rm`: `kfifoRunlistGetEntrySize_GM107` -> `8` bytes (all Maxwell & Pascal!)
/// - `_nv040407rm`: `kfifoRunlistGetEntrySize_GV100` -> `16` bytes (Volta+)
/// - `_nv040435rm`: `kfifoGetUsermodeDoorbell_GM107` -> `0x56` (no `0x810090` doorbell)
/// - `_nv028203rm`: `fifoRunlistWriteSubmit_GM107` (`0x2270` & `0x2274`)
/// - `_nv028191rm`: `fifoRunlistPollPending_GM107` (`0x2284 + runlist_id * 8` bit 20)
/// - `_nv028142rm`: `fifoRunlistPreempt_GM107` (`0x2a30 + runlist_id * 4 = 0`)
/// - `_nv028126rm`: `fifoRunlistSchedDisable_GM107` (`0x262c = 1 << runlist_id`)
/// - `_nv027684rm`: `fifoCcsrBind_GM107` (`0x800000 + chid * 8`)
/// - `_nv027719rm`: `fifoCcsrUnbind_GM107` (`0x800000 + chid * 8 = 0`)
/// - `_nv040207rm`: `fifoCcsrEnable_GM107` (`0x800004 + chid * 8 |= 0x400`)
/// - `_nv027818rm`: forces a context reload (`0x800004 + chid * 8 |= 0x100`); it does not enable
/// - `_nv040204rm`: `fifoCcsrDisable_GM107` (`0x800004 + chid * 8 |= 0x800`)
/// - `_nv027717rm`: `fifoCcsrGetStatus_GM107` (`0x800004 + chid * 8`)
/// - `_nv027896rm`: `fifoPbdmaGpBase_GM107` (`pbdma_id * 0x2000 + 0x40048`)
/// - `_nv027839rm`: `fifoUserdOffsets_GM107` (`GET=0x40, PUT=0x44, GP_GET=0x88, GP_PUT=0x8c`)
/// - `_nv027748rm`: `fifoRamfcWriteUserd_GM107` (`word2 = (target & 3) | ((addr >> shift) << 9)`, `word3 = (addr >> 32) & 0xff`)
pub mod fifo {
    use super::chip::{profile_for_chip, ChipId};
    use super::MmioOp;

    pub const NV_PFIFO_RUNLIST_BASE: u32 = 0x0000_2270;
    pub const NV_PFIFO_RUNLIST: u32 = 0x0000_2274;
    pub const NV_PFIFO_ENG_RUNLIST_STATUS_BASE: u32 = 0x0000_2284;
    pub const NV_PFIFO_ENG_RUNLIST_PENDING_BIT: u32 = 0x0010_0000;
    pub const NV_PFIFO_SCHED_DISABLE: u32 = 0x0000_262c;
    pub const NV_PFIFO_PREEMPT_RUNLIST_BASE: u32 = 0x0000_2a30;

    pub const NV_PCCSR_CHANNEL_INST_BASE: u32 = 0x0080_0000;
    pub const NV_PCCSR_CHANNEL_BASE: u32 = 0x0080_0004;
    pub const NV_PCCSR_CHANNEL_STRIDE: u32 = 8;
    pub const NV_PCCSR_CHANNEL_INST_BIND: u32 = 0x8000_0000;
    /// Bit 10. Bit 8 is `FORCE_CTX_RELOAD`, which leaves the channel disabled.
    pub const NV_PCCSR_CHANNEL_ENABLE_SET: u32 = 0x0000_0400;
    pub const NV_PCCSR_CHANNEL_ENABLE_CLR: u32 = 0x0000_0800;

    pub const NV_PPBDMA_BASE: u32 = 0x0004_0000;
    pub const NV_PPBDMA_STRIDE: u32 = 0x0000_2000;
    pub const NV_PPBDMA_GP_BASE_OFF: u32 = 0x0048;

    // Exact `_nv027839rm` USERD offsets
    pub const USERD_GET_OFFSET: u32 = 0x40;
    pub const USERD_PUT_OFFSET: u32 = 0x44;
    pub const USERD_GP_GET_OFFSET: u32 = 0x88;
    pub const USERD_GP_PUT_OFFSET: u32 = 0x8c;

    /// Exact `_nv040406rm`: 8 bytes for all Maxwell & Pascal chips (vs 16 on Volta `_nv040407rm`).
    pub fn runlist_entry_size(chip: ChipId) -> u8 {
        profile_for_chip(chip).runlist_entry_bytes
    }

    fn legacy_chip_for_arch(arch: [u32; 3]) -> Option<ChipId> {
        if (arch[0] & 0x0f) != 0 || (arch[0] >> 4) > u8::MAX as u32 || arch[1] > u8::MAX as u32 {
            return None;
        }
        super::chip::profile_for_arch_impl((arch[0] >> 4) as u8, arch[1] as u8).map(|p| p.id)
    }

    /// Chips whose copy-engine runlists are read from the PTOP device-info table.
    pub const fn copy_runlists_from_ptop(chip: ChipId) -> bool {
        matches!(
            chip,
            ChipId::Gm107 | ChipId::Gp100 | ChipId::Gp102 | ChipId::Gp104 | ChipId::Gp106
        )
    }

    /// Whether an RM `GpuFacts::arch()` triple (`[arch, impl_id, rev]`) reads its
    /// copy-engine runlists from the PTOP device-info table.
    pub fn arch_copy_runlists_from_ptop(arch: [u32; 3]) -> bool {
        legacy_chip_for_arch(arch).is_some_and(copy_runlists_from_ptop)
    }

    /// Chips with a driver-owned Pascal BAR1 USERD pool (`GP100`/`GP104`/`GP106`/`GP107`).
    pub const fn supports_pascal_userd_bar1(chip: ChipId) -> bool {
        matches!(
            chip,
            ChipId::Gp100 | ChipId::Gp104 | ChipId::Gp106 | ChipId::Gp107
        )
    }

    /// Chips whose channels have their USERD in the driver-owned BAR1 pool: GM107 and `supports_pascal_userd_bar1`.
    pub const fn has_bar1_userd_pool(chip: ChipId) -> bool {
        matches!(chip, ChipId::Gm107) || supports_pascal_userd_bar1(chip)
    }

    /// Whether an RM `GpuFacts::arch()` triple (`[arch, impl_id, rev]`) uses the
    /// driver-owned BAR1 USERD pool.
    pub fn arch_has_bar1_userd_pool(arch: [u32; 3]) -> bool {
        legacy_chip_for_arch(arch).is_some_and(has_bar1_userd_pool)
    }

    fn bit_mask_u8(slots: [Option<u8>; 9]) -> u32 {
        slots
            .into_iter()
            .flatten()
            .fold(0, |mask, bit| mask | (1u32 << (u32::from(bit) & 31)))
    }

    /// Build a bitmask of runlists confirmed to host copy engines by the PTOP table.
    pub fn copy_runlist_mask(copy: [Option<u8>; 9]) -> u32 {
        bit_mask_u8(copy)
    }

    /// The runlist that a PTOP device-info word names. The caller checks that it is an enum word (tag 2).
    const fn ptop_runlist(word: u32) -> Option<u8> {
        if word & 16 != 0 {
            Some((word >> 21 & 15) as u8)
        } else {
            None
        }
    }

    /// The `NV_PMC_ENABLE` reset bit named by a PTOP device-info enum word (tag 2):
    /// `HAS_RESET` (bit 2) gates `RESET_ENUM` (bits 13:9; Nouveau `top/gk104.c`).
    const fn ptop_reset_bit(word: u32) -> Option<u8> {
        if word & (1 << 2) != 0 {
            Some(((word >> 9) & 0x1f) as u8)
        } else {
            None
        }
    }

    /// One bit for each runlist that the card's PTOP device-info table names. `None`: a failed read,
    /// or no runlist.
    pub fn ptop_runlist_mask(words: impl IntoIterator<Item = u32>) -> Option<u32> {
        let mut mask = 0;
        for word in words {
            if crate::gpu::bar0_poll::is_pri_fault_word(word) {
                return None;
            }
            if word & 3 == 2
                && let Some(runlist) = ptop_runlist(word)
            {
                mask |= 1 << runlist;
            }
        }
        (mask != 0).then_some(mask)
    }

    /// Runlists 1..=5 are video runlists. 16-byte runlist chips always skip the hardware TSG
    /// preempt there. Maxwell keeps that guard unless PTOP confirms a copy engine on the runlist.
    /// Pascal puts copy engines there, so it preempts in hardware.
    pub const fn skips_tsg_preempt(
        legacy_8b_runlist: bool,
        is_maxwell: bool,
        runlist: u8,
        copy_runlist_mask: u32,
    ) -> bool {
        matches!(runlist, 1..=5)
            && (!legacy_8b_runlist
                || (is_maxwell && (copy_runlist_mask & (1u32 << (runlist as u32))) == 0))
    }

    /// Copy-engine runlists and `NV_PMC_ENABLE` reset bits decoded from the PTOP device-info table.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PascalCopyPtop {
        pub runlists: [Option<u8>; 9],
        pub reset_bits: [Option<u8>; 9],
    }

    impl PascalCopyPtop {
        /// Keep only the logical copy engines whose bit is set in `present`.
        pub fn keep_copy_engines(self, present: u32) -> Self {
            Self {
                runlists: keep_copy_engines(self.runlists, present),
                reset_bits: keep_copy_engines(self.reset_bits, present),
            }
        }

        /// `NV_PMC_ENABLE` bitmask covering every copy engine in this table that advertises `HAS_RESET`.
        pub fn pmc_reset_mask(self) -> u32 {
            bit_mask_u8(self.reset_bits)
        }
    }

    /// Decode the copy-engine runlists and `NV_PMC_ENABLE` reset bits from the PTOP device-info table.
    pub fn pascal_copy_ptop(words: impl IntoIterator<Item = u32>) -> Option<PascalCopyPtop> {
        let mut runlists = [None; 9];
        let mut reset_bits = [None; 9];
        let mut fields = 0u8;
        let mut instance = None;
        let mut runlist = None;
        let mut reset_bit = None;
        let mut engine_type = None;

        for word in words {
            if word == u32::MAX || word >> 20 == 0xbad {
                return None;
            }
            let tag = word & 3;
            if word == 0 && fields == 0 {
                continue;
            }
            if tag == 0 || fields & (1 << tag) != 0 {
                return None;
            }
            fields |= 1 << tag;
            match tag {
                1 => instance = Some(((word >> 26) & 15) as usize),
                2 => {
                    runlist = ptop_runlist(word).or(runlist);
                    reset_bit = ptop_reset_bit(word).or(reset_bit);
                }
                3 => engine_type = Some((word & 0x7fff_fffc) >> 2),
                _ => {}
            }
            if word >> 31 != 0 {
                continue;
            }

            let ce = match engine_type? {
                ty @ 1..=3 => Some((ty - 1) as usize),
                0x13 => Some(instance?),
                _ => None,
            };
            if let Some(ce) = ce {
                let slot = runlists.get_mut(ce)?;
                if slot.replace(runlist?).is_some() {
                    return None;
                }
                reset_bits[ce] = reset_bit;
            }
            fields = 0;
            instance = None;
            runlist = None;
            reset_bit = None;
            engine_type = None;
        }

        (fields == 0).then_some(PascalCopyPtop {
            runlists,
            reset_bits,
        })
    }

    /// Decode the copy-engine records in the Pascal PTOP device-info table.
    pub fn pascal_copy_runlists(words: impl IntoIterator<Item = u32>) -> Option<[Option<u8>; 9]> {
        pascal_copy_ptop(words).map(|ptop| ptop.runlists)
    }

    /// `copy` without the logical copy engines that have no bit in `present`.
    pub fn keep_copy_engines(mut copy: [Option<u8>; 9], present: u32) -> [Option<u8>; 9] {
        for (lce, runlist) in copy.iter_mut().enumerate() {
            if present >> lce & 1 == 0 {
                *runlist = None;
            }
        }
        copy
    }

    /// Kepler's 8-byte channel runlist entry: the CHID alone (nouveau's `gk104_runl_insert_chan`).
    pub const fn encode_runlist_channel_v1(chid: u32) -> [u32; 2] {
        [chid & 0x0fff, 0]
    }

    /// Maxwell's and Pascal's TSG entry, `_nv055353rm` (the HAL table `_nv006009rm` gives it to GM107..GP108):
    /// identifier, type (bit 13), timeslice and member count share word zero.
    pub const fn encode_pascal_runlist_tsg(
        id: u32,
        length: u8,
        scale: u8,
        timeout: u8,
    ) -> Option<[u32; 2]> {
        if id >= 4096 || length >= 64 || scale >= 16 {
            return None;
        }
        let control = (1 << 13) | (scale as u32) << 14 | (timeout as u32) << 18;
        Some([id | control | (length as u32) << 26, 0])
    }

    /// Pascal stores the CHID/runqueue and VRAM instance page in separate words.
    pub const fn encode_pascal_runlist_channel(entry: [u32; 4]) -> Option<[u32; 2]> {
        if entry[0] & 0x30 != 0 || entry[3] > 0xfff {
            return None;
        }
        let channel = entry[2] & 0xfff;
        let runqueue = (entry[0] >> 1) & 1;
        Some([
            channel | (runqueue << 14),
            (entry[2] >> 12) | (entry[3] << 20),
        ])
    }

    /// Maxwell's and GP100's channel entry, `_nv055350rm`: GP102's without the runqueue, which that function does not write.
    pub const fn encode_maxwell_runlist_channel(entry: [u32; 4]) -> Option<[u32; 2]> {
        encode_pascal_runlist_channel([entry[0] & !2, entry[1], entry[2], entry[3]])
    }

    /// Exact `_nv028203rm` + `_nv028191rm`: runlist base/submit + pending poll.
    pub const fn encode_runlist_submit_mmio(
        base_page: u32,
        target: u32,
        num_entries: u16,
        runlist_id: u32,
    ) -> [MmioOp; 3] {
        [
            MmioOp::Write32 {
                reg: NV_PFIFO_RUNLIST_BASE,
                val: (base_page & 0x0fff_ffff) | ((target & 0x3) << 28),
            },
            MmioOp::Write32 {
                reg: NV_PFIFO_RUNLIST,
                val: (num_entries as u32) | ((runlist_id & 0xf) << 20),
            },
            MmioOp::Poll32 {
                reg: NV_PFIFO_ENG_RUNLIST_STATUS_BASE + runlist_id * 8,
                mask: NV_PFIFO_ENG_RUNLIST_PENDING_BIT,
                expect: 0,
            },
        ]
    }

    /// Exact `_nv028142rm` runlist preempt.
    pub const fn encode_runlist_preempt_mmio(runlist_id: u32) -> MmioOp {
        MmioOp::Write32 {
            reg: NV_PFIFO_PREEMPT_RUNLIST_BASE + runlist_id * 4,
            val: 0,
        }
    }

    /// Exact `_nv028126rm` runlist schedule disable.
    pub const fn encode_runlist_sched_disable_mmio(runlist_id: u32) -> MmioOp {
        MmioOp::Write32 {
            reg: NV_PFIFO_SCHED_DISABLE,
            val: 1u32 << (runlist_id & 0x1f),
        }
    }

    /// Exact `_nv027684rm`: bind channel instance block in CCSR (`0x800000 + chid * 8`).
    pub const fn ccsr_bind_mmio(chid: u32, inst_phys: u64, target: u32) -> MmioOp {
        let reg = NV_PCCSR_CHANNEL_INST_BASE + chid * NV_PCCSR_CHANNEL_STRIDE;
        let val = (((inst_phys >> 12) as u32) & 0x0fff_ffff)
            | ((target & 0x3) << 28)
            | NV_PCCSR_CHANNEL_INST_BIND;
        MmioOp::Write32 { reg, val }
    }

    /// Exact `_nv027719rm`: unbind channel in CCSR (`0x800000 + chid * 8 = 0`).
    pub const fn ccsr_unbind_mmio(chid: u32) -> MmioOp {
        MmioOp::Write32 {
            reg: NV_PCCSR_CHANNEL_INST_BASE + chid * NV_PCCSR_CHANNEL_STRIDE,
            val: 0,
        }
    }

    /// Exact `_nv040207rm`: enable channel via `0x800004 + chid * 8 |= 0x400`.
    pub const fn ccsr_enable_mmio(chid: u32, cur_status: u32) -> MmioOp {
        MmioOp::Write32 {
            reg: NV_PCCSR_CHANNEL_BASE + chid * NV_PCCSR_CHANNEL_STRIDE,
            val: cur_status | NV_PCCSR_CHANNEL_ENABLE_SET,
        }
    }

    /// Exact `_nv040204rm`: disable channel via `0x800004 + chid * 8 |= 0x800`.
    pub const fn ccsr_disable_mmio(chid: u32, cur_status: u32) -> MmioOp {
        MmioOp::Write32 {
            reg: NV_PCCSR_CHANNEL_BASE + chid * NV_PCCSR_CHANNEL_STRIDE,
            val: cur_status | NV_PCCSR_CHANNEL_ENABLE_CLR,
        }
    }

    /// Exact `_nv027717rm`: CCSR status register address.
    pub const fn ccsr_status_reg(chid: u32) -> u32 {
        NV_PCCSR_CHANNEL_BASE + chid * NV_PCCSR_CHANNEL_STRIDE
    }

    /// Exact `_nv027896rm`: PBDMA `GP_BASE` register address.
    pub const fn pbdma_gp_base_reg(pbdma_id: u32) -> u32 {
        NV_PPBDMA_BASE + pbdma_id * NV_PPBDMA_STRIDE + NV_PPBDMA_GP_BASE_OFF
    }

    /// Exact `_nv027748rm`: RAMFC USERD pointer encoding (`word2` and `word3`).
    pub const fn encode_ramfc_userd_ptr(addr: u64, shift: u8, target: u32) -> (u32, u32) {
        let word2 = (target & 0x3) | (((addr >> (shift & 0x3f)) as u32) << 9);
        let word3 = ((addr >> 32) & 0xff) as u32;
        (word2, word3)
    }

    /// Maxwell/Pascal RAMFC channel initialization words (offsets into instance block).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RamfcInit {
        pub gp_base_lo: u32,
        pub gp_base_hi: u32,
        pub userd_lo: u32,
        pub userd_hi: u32,
        pub hce_ctrl: u32,
        pub formats: u32,
    }

    pub const fn build_ramfc_init(
        gpfifo_va: u64,
        gpfifo_log2_entries: u8,
        userd_phys: u64,
        userd_target: u32,
    ) -> RamfcInit {
        let gp_base_lo = (gpfifo_va as u32) & 0xffff_fff8;
        let gp_base_hi =
            (((gpfifo_va >> 32) as u32) & 0xff) | (((gpfifo_log2_entries as u32) & 0x1f) << 16);
        let (userd_lo, userd_hi) = encode_ramfc_userd_ptr(userd_phys, 9, userd_target);
        RamfcInit {
            gp_base_lo,
            gp_base_hi,
            userd_lo,
            userd_hi,
            hce_ctrl: 0x0000_0020,
            formats: 0x0000_0000,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};
    include!("legacy_hal_original.rs");

    struct Backend {
        bytes: Vec<u8>,
        offsets: Vec<u16>,
    }

    impl Io for Backend {
        fn store_gpu(&mut self, offset: u16, width: u8, value: u64) -> Result<(), NvStatus> {
            self.offsets.push(offset);
            let start = usize::from(offset);
            let length = usize::from(width / 8);
            self.bytes[start..start + length].copy_from_slice(&value.to_le_bytes()[..length]);
            Ok(())
        }
    }

    #[test]
    fn gtx_850m_copy_runlists_come_from_ptop_and_preempt_in_hardware() {
        // Nonzero words of BAR0 0x22700, read on a GTX 850M (10de:1391) under the stock 580.178.04.
        let gm107 = [
            0x8006183e, 0x80000003, 0x400005, 0x90828c3e, 0x80000007, 0x1040ad, 0x9403aa3e,
            0x8000000f, 0x1060dd, 0x84289e3e, 0x80000043, 0x84085, 0x8c679c3e, 0x80000037, 0x87095,
            0x8848243e, 0x8000003b, 0x1c80cd,
        ];
        let ptop = fifo::pascal_copy_ptop(gm107).unwrap();
        let copy = ptop.runlists;
        assert_eq!(copy[..3], [Some(4), None, Some(0)]);
        assert_eq!(ptop.pmc_reset_mask(), (1 << 6) | (1 << 21));
        for id in [
            chip::ChipId::Gm107,
            chip::ChipId::Gp100,
            chip::ChipId::Gp102,
            chip::ChipId::Gp104,
            chip::ChipId::Gp106,
        ] {
            assert!(fifo::copy_runlists_from_ptop(id));
        }
        let mask = fifo::copy_runlist_mask(copy);
        assert_ne!(mask & (1 << 4), 0);
        assert_ne!(mask & (1 << 0), 0);
        for video_runlist in [1, 2, 3, 5] {
            assert_eq!(mask & (1 << video_runlist), 0);
            assert!(fifo::skips_tsg_preempt(true, true, video_runlist, mask));
            assert!(fifo::skips_tsg_preempt(true, true, video_runlist, 0));
            // 16-byte runlist chips keep the video guard whatever PTOP says.
            assert!(fifo::skips_tsg_preempt(false, false, video_runlist, mask));
            assert!(fifo::skips_tsg_preempt(
                false,
                false,
                video_runlist,
                u32::MAX
            ));
            // Pascal puts copy engines on these runlists and preempts in hardware.
            assert!(!fifo::skips_tsg_preempt(true, false, video_runlist, 0));
        }
        assert!(!fifo::skips_tsg_preempt(true, true, 4, mask));
        assert!(!fifo::skips_tsg_preempt(true, true, 0, mask));
        assert!(!fifo::skips_tsg_preempt(true, true, 6, mask));
        assert!(!fifo::skips_tsg_preempt(false, false, 0, 0));
        assert!(!fifo::skips_tsg_preempt(false, false, 6, 0));
        let malformed_mask = fifo::pascal_copy_runlists([u32::MAX])
            .map(fifo::copy_runlist_mask)
            .unwrap_or(0);
        assert_eq!(malformed_mask, 0);
        assert!(fifo::skips_tsg_preempt(true, true, 4, malformed_mask));
        assert!(!fifo::copy_runlists_from_ptop(chip::ChipId::Gm204));
        assert!(!fifo::skips_tsg_preempt(true, true, 0, 0));
        assert!(!fifo::skips_tsg_preempt(true, true, 6, 0));
        assert!(!fifo::skips_tsg_preempt(true, false, 4, mask));
        assert!(fifo::skips_tsg_preempt(false, false, 4, 1 << 4));
    }

    #[test]
    fn pascal_copy_runlists_match_next_p100_and_p104() {
        // PR #282 hardware fixtures (7d19fff). Nonzero words from the hardware PTOP table at BAR0 0x22700.
        let gp100 = [
            0x8006183e, 0x80000003, 0x400005, 0x98c28c3e, 0x8000004f, 0x1040ad, 0x9ce30e3e,
            0x8000004f, 0x41040b5, 0xac03aa3e, 0x8000004f, 0x81040dd, 0x84289e3e, 0x80000043,
            0x84015, 0x8c679c3e, 0x80000037, 0x87095, 0x8848243e, 0x8000003b, 0x1c80cd, 0x9080a63e,
            0x8000003b, 0x41cc08d, 0xa1052c3e, 0x8000004f, 0xc1040e5, 0xa525ae3e, 0x8000004f,
            0x101040ed, 0xa941303e, 0x8000004f, 0x141040f5, 0x94a2083e, 0x8000003b, 0x81d00a5,
            0x800b320e, 0x8000004b, 0xa00001,
        ];
        let gp104 = [
            0x8006183e, 0x80000003, 0x400005, 0x9c028c3e, 0x8000004f, 0x1040ad, 0xa0030e3e,
            0x8000004f, 0x41040b5, 0x94a3aa3e, 0x8000004f, 0x81040dd, 0x8c679c3e, 0x80000037,
            0x87095, 0x98c52c3e, 0x8000004f, 0xc1040e5,
        ];
        let gp100_ptop = fifo::pascal_copy_ptop(gp100).unwrap();
        assert_eq!(
            gp100_ptop.runlists,
            [
                Some(6),
                Some(7),
                Some(0),
                Some(8),
                Some(9),
                Some(10),
                None,
                None,
                None,
            ]
        );
        assert_eq!(
            gp100_ptop.pmc_reset_mask(),
            (1 << 6) | (1 << 7) | (1 << 21) | (1 << 22) | (1 << 23) | (1 << 24)
        );
        let present = crate::rmapi::providers::kernel_ce::GP100_PCIE_PRESENT;
        let gp100_pcie = gp100_ptop.keep_copy_engines(present);
        assert_eq!(
            gp100_pcie.runlists,
            [
                Some(6),
                Some(7),
                Some(0),
                None,
                None,
                None,
                None,
                None,
                None
            ]
        );
        assert_eq!(gp100_pcie.pmc_reset_mask(), (1 << 6) | (1 << 7) | (1 << 21));
        assert_eq!(
            fifo::keep_copy_engines(fifo::pascal_copy_runlists(gp100).unwrap(), present),
            gp100_pcie.runlists
        );
        let gp104_ptop = fifo::pascal_copy_ptop(gp104).unwrap();
        assert_eq!(
            gp104_ptop.runlists,
            [
                Some(0),
                Some(0),
                Some(5),
                Some(6),
                None,
                None,
                None,
                None,
                None,
            ]
        );
        assert_eq!(
            gp104_ptop.pmc_reset_mask(),
            (1 << 6) | (1 << 7) | (1 << 21) | (1 << 22)
        );

        // A data word with runlist 5 and no HAS_RESET bit followed by each direct CE type.
        for ty in 1..=3 {
            let ptop = fifo::pascal_copy_ptop([0x80a0_0012, (ty << 2) | 3]).unwrap();
            assert_eq!(ptop.runlists[(ty - 1) as usize], Some(5));
            assert_eq!(ptop.reset_bits[(ty - 1) as usize], None);
            assert_eq!(ptop.pmc_reset_mask(), 0);
        }
        let ce2 = [0x80a0_0012, 0x0f];
        assert_eq!(fifo::pascal_copy_runlists(ce2.into_iter().chain(ce2)), None);
        assert_eq!(fifo::pascal_copy_runlists([ce2[0], ce2[0], ce2[1]]), None);
        assert_eq!(fifo::pascal_copy_runlists([ce2[0]]), None);
        assert_eq!(fifo::pascal_copy_runlists([ce2[0], 0, ce2[1]]), None);
        assert_eq!(fifo::pascal_copy_runlists([ce2[0], 0x4f]), None);
        assert_eq!(fifo::pascal_copy_runlists([0x0f]), None);
        assert_eq!(fifo::pascal_copy_runlists([0x80a0_0002, 0x0f]), None);
        assert_eq!(
            fifo::pascal_copy_runlists([ce2[0], 0x8000_004f, 0x2400_0001]),
            None
        );
        assert_eq!(fifo::pascal_copy_runlists([u32::MAX]), None);
        assert_eq!(fifo::pascal_copy_runlists([0xbad0_0000]), None);
    }

    #[test]
    fn actual_original_hal_object_initializer_and_boot_bindings_match() {
        let hal = LegacyHal::gv100(NonZeroU64::new(0x24070000).unwrap()).unwrap();
        assert_eq!(hal.image(), &ORIGINAL_HAL);
        assert_eq!(hal.interface_labels(), &ORIGINAL_INTERFACES);
        for &(boot0, boot42, soc, pattern, status, index, pointer) in ORIGINAL_BOOT_ROWS {
            let mut backend = Backend {
                bytes: vec![pattern; 0x6e70],
                offsets: Vec::new(),
            };
            assert_eq!(
                hal.bind_boot(&mut backend, boot0, boot42, soc),
                Ok(NvStatus(status))
            );
            assert_eq!(
                u32::from_le_bytes(backend.bytes[0xde0..0xde4].try_into().unwrap()),
                boot0
            );
            assert_eq!(
                u32::from_le_bytes(backend.bytes[0xde4..0xde8].try_into().unwrap()),
                boot42
            );
            assert_eq!(
                u32::from_le_bytes(backend.bytes[0x9e8..0x9ec].try_into().unwrap()),
                index
            );
            assert_eq!(
                u64::from_le_bytes(backend.bytes[0x1e68..0x1e70].try_into().unwrap()),
                pointer
            );
            assert_eq!(
                backend.offsets,
                if status == 0 {
                    vec![0xde0, 0xde4, 0x9e8, 0x1e68]
                } else {
                    vec![0xde0, 0xde4]
                }
            );
        }
    }

    #[test]
    fn kepler_gk10x_profiles_match_470_identity_and_fail_closed_fields() {
        assert_eq!(KEPLER_PROFILES.len(), 3);
        for (id, arch, implementation_id, hal, gr, compute, copy, gpfifo) in [
            (
                chip::ChipId::Gk104,
                0x0e,
                0x04,
                0x0f,
                0xa097,
                0xa0c0,
                0xa0b5,
                0xa06f,
            ),
            (
                chip::ChipId::Gk106,
                0x0e,
                0x06,
                0x10,
                0xa097,
                0xa0c0,
                0xa0b5,
                0xa06f,
            ),
            (
                chip::ChipId::Gk107,
                0x0e,
                0x07,
                0x11,
                0xa097,
                0xa0c0,
                0xa0b5,
                0xa06f,
            ),
        ] {
            let p = chip::profile_for_chip(id);
            assert_eq!(p.id, id);
            assert!(id.is_kepler());
            assert!(!id.is_maxwell());
            assert!(!id.is_pascal());
            assert!(!id.uses_bar1_userd());
            assert_eq!(
                (p.arch, p.impl_id, p.hal_index),
                (arch, implementation_id, hal)
            );
            assert_eq!(p.mmu_version, chip::MmuVersion::V1);
            assert_eq!(p.va_bits, 40);
            assert!(!p.supports_sparse);
            assert!(!p.supports_per_vas_big_page);
            assert_eq!(p.acr_target, chip::AcrFalconTarget::None);
            assert_eq!(p.acr_bundle_offset, 0);
            assert!(!p.pmu_pri_reset);
            assert_eq!(p.runlist_entry_bytes, 0);
            assert_eq!(p.max_channels, 0);
            assert_eq!(p.fault_buffer_class, 0);
            assert_eq!(
                (p.gr_class, p.compute_class, p.copy_class, p.gpfifo_class),
                (gr, compute, copy, gpfifo)
            );
            assert_eq!(id.firmware_pack_name(), "kepler.fw");
            assert!(id.missing_firmware_log().ends_with(&[0]));
            assert_eq!(id.acr_firmware_bundles(), None);
            let boot0 = ((arch as u32) << 24) | ((implementation_id as u32) << 20);
            assert_eq!(chip::profile_for_pmc_boot(boot0, 0).unwrap().id, id);
            let boot42 = boot0;
            assert_eq!(chip::profile_for_pmc_boot(0, boot42).unwrap().id, id);
            assert_eq!(
                chip::profile_for_arch_impl(arch, implementation_id)
                    .unwrap()
                    .id,
                id
            );
            assert_eq!(chip::profile_for_hal_index(hal).unwrap().id, id);
        }
        // The NVS 510 words: `0xa8` is an error value there and must not hide `boot_0`.
        for unreadable in [0xbad0_011f, u32::MAX] {
            let profile = chip::profile_for_pmc_boot(0x0e73_d0a2, unreadable);
            assert_eq!(profile.unwrap().id, chip::ChipId::Gk107);
        }
        // Kepler capability fields never enter Maxwell/Pascal paths.
        assert!(chip::profile_for_arch_impl(0x11, 0x07).unwrap().id == chip::ChipId::Gm107);
        assert!(chip::profile_for_arch_impl(0x0e, 0x08).is_none());
        assert!(!chip::ChipId::Gm107.is_pascal());
        assert!(chip::ChipId::Gp108.is_pascal());
    }

    #[test]
    fn maxwell_pascal_chip_profiles_match_rea_hal_table() {
        assert_eq!(MAXWELL_PASCAL_PROFILES.len(), 11);
        for &(hal_idx, arch, impl_id, mmu_ver, sparse, acr_bundle, pri_reset, rl_bytes, max_ch) in
            ORIGINAL_MAXWELL_PASCAL_PROFILES
        {
            let p = chip::profile_for_hal_index(hal_idx).unwrap();
            assert_eq!(p.arch, arch);
            assert_eq!(p.impl_id, impl_id);
            assert_eq!(p.mmu_version as u8, mmu_ver);
            assert_eq!(p.supports_sparse, sparse);
            assert_eq!(p.acr_bundle_offset, acr_bundle);
            assert_eq!(p.pmu_pri_reset, pri_reset);
            assert_eq!(p.runlist_entry_bytes, rl_bytes);
            assert_eq!(p.max_channels, max_ch);
            let boot0 = ((arch as u32) << 24) | ((impl_id as u32) << 20);
            assert_eq!(chip::profile_for_pmc_boot(boot0, 0).unwrap().id, p.id);
        }
    }

    #[test]
    fn maxwell_mmu_v1_levels_pde_pte_walker_and_tlb_match_rea() {
        assert!(mmu_v1::is_version_supported(1));
        assert!(!mmu_v1::is_version_supported(2));
        assert!(!mmu_v1::supports_sparse(chip::ChipId::Gm107));
        assert!(mmu_v1::supports_sparse(chip::ChipId::Gm200));
        assert_eq!(
            mmu_v1::encode_sparse_pte(chip::ChipId::Gm107),
            Err(NvStatus(0x56))
        );
        assert_eq!(
            mmu_v1::encode_sparse_pte(chip::ChipId::Gm204),
            Ok(1u64 << 32)
        );

        let lv64 = mmu_v1::init_levels_gm10x(16).unwrap();
        assert_eq!(
            (lv64[0].virt_addr_bit_lo, lv64[0].virt_addr_bit_hi),
            (26, 39)
        );
        assert_eq!(
            (lv64[1].virt_addr_bit_lo, lv64[1].virt_addr_bit_hi),
            (16, 25)
        );
        assert_eq!(
            (lv64[2].virt_addr_bit_lo, lv64[2].virt_addr_bit_hi),
            (12, 25)
        );

        let lv128 = mmu_v1::init_levels_gm10x(17).unwrap();
        assert_eq!(
            (lv128[0].virt_addr_bit_lo, lv128[0].virt_addr_bit_hi),
            (27, 39)
        );
        assert_eq!(
            (lv128[1].virt_addr_bit_lo, lv128[1].virt_addr_bit_hi),
            (17, 26)
        );
        assert_eq!(
            (lv128[2].virt_addr_bit_lo, lv128[2].virt_addr_bit_hi),
            (12, 26)
        );
        assert_eq!(mmu_v1::init_levels_gm10x(18), Err(NvStatus(0x1f)));

        let pde_in = mmu_v1::PdeMultiParams {
            aperture_big: mmu_v1::PdeAperture::VideoMemory,
            size: mmu_v1::PdeSize::Half,
            addr_big: 0x0001_2345_0000,
            vol_big: true,
            aperture_small: mmu_v1::PdeAperture::SysMemCoh,
            vol_small: true,
            addr_small: 0x0009_abcd_0000,
        };
        let pde_raw = mmu_v1::encode_pde_multi(pde_in);
        assert_eq!(pde_raw, ORIGINAL_MMU_V1_PDE_VECTOR);
        assert_eq!(mmu_v1::decode_pde_multi(pde_raw), pde_in);

        let pte_in = mmu_v1::PteParams {
            valid: true,
            privilege: true,
            read_only: false,
            encrypted: false,
            phys_addr: 0x0000_55aa_1000,
            peer_id: 3,
            volatile: true,
            aperture: mmu_v1::PteAperture::VideoMemory,
            lock: true,
            kind: 0xfe,
            comptagline: 0x1_2345,
            read_disable: false,
            write_disable: true,
        };
        let pte_raw = mmu_v1::encode_pte(pte_in);
        assert_eq!(pte_raw, ORIGINAL_MMU_V1_PTE_VECTOR);
        assert_eq!(mmu_v1::decode_pte(pte_raw), pte_in);

        let w = mmu_v1::walk_va(0x0000_00ab_cdef_1234, 16).unwrap();
        assert_eq!(w.pde_index, (0x00ab_cdef_1234u64 >> 26) as u32);
        assert_eq!(
            w.big_pte_index,
            ((0x00ab_cdef_1234u64 >> 16) & 0x3ff) as u32
        );
        assert_eq!(
            w.small_pte_index,
            ((0x00ab_cdef_1234u64 >> 12) & 0x3fff) as u32
        );
        assert_eq!(mmu_v1::walk_va(1u64 << 40, 16), Err(NvStatus(0x1f)));

        // Instance block PDB GM107 vs GM200 (bit 11 difference)
        let pdb_gm107 = mmu_v1::encode_inst_pdb(
            chip::ChipId::Gm107,
            0x0000_0003_4567_8000,
            mmu_v1::PdeAperture::SysMemCoh,
            true,
            true,
            0,
            0x00ff_ffff_ffff,
        );
        let pdb_gm200 = mmu_v1::encode_inst_pdb(
            chip::ChipId::Gm200,
            0x0000_0003_4567_8000,
            mmu_v1::PdeAperture::SysMemCoh,
            true,
            true,
            0,
            0x00ff_ffff_ffff,
        );
        assert_eq!(pdb_gm107.word_200, 0x4567_8006);
        assert_eq!(pdb_gm200.word_200, 0x4567_8806);
        assert_eq!(pdb_gm200.word_204, 0x03);

        // TLB invalidate Maxwell: 0x100cb8 + 0x100cbc + poll 0x100c80 (NO 0x100cec)
        let ops = mmu_v1::encode_tlb_invalidate_mmio(mmu_v1::TlbInvalidateParams {
            pdb_phys: 0x0000_0001_2345_6000,
            pdb_is_sysmem: true,
            all_va: true,
            all_pdb: false,
            hubtlb_only: false,
            sys_membar: true,
            ack_type: 1,
        });
        assert_eq!(
            ops[0],
            MmioOp::Write32 {
                reg: 0x100cb8,
                val: 0x0123_4562
            }
        );
        assert_eq!(
            ops[1],
            MmioOp::Write32 {
                reg: 0x100cbc,
                val: 0x8000_00c1
            }
        );
    }

    #[test]
    fn pascal_bar1_vram_span_has_distinct_userd_pages() {
        use mmu_v2_pascal::Bar1VramSpan as Span;
        let table = 0x3fcd_fa000;
        let data = 0x3fce_00000;
        let span = Span::new(table, data, Span::VA).unwrap();
        for index in 0..512 {
            let (offset, pte) = span.pte(index).unwrap();
            assert_eq!(offset, 4 * Span::PAGE + 8 * u64::from(index));
            assert_eq!(pte & 7, 1); // Valid with a VRAM aperture.
            assert_eq!(span.gp104_pte(index), Some((offset, pte & !0x80)));
            assert_eq!(
                ((pte >> 8) & 0x01ff_ffff) << 12,
                data + u64::from(index) * Span::PAGE
            );
        }
        assert!(span.pte(512).is_none());
        assert!(span.gp104_pte(512).is_none());
        assert!(Span::new(data, data, Span::PAGE).is_none());
        assert!(Span::new(table, data, Span::VA + Span::PAGE).is_none());
        assert_eq!(
            span.directories(),
            [
                (0, 0x3fcdfb02),
                (0x1000, 0x3fcdfc02),
                (0x2000, 0x3fcdfd02),
                (0x3018, 0x3fcdfe02),
            ],
        );
        assert_eq!(span.pte(0), Some((0x4000, 0x3fce0081)));
        assert_eq!(span.pte(511), Some((0x4ff8, 0x3fcfff81)));
        let limit = 1u64 << 37;
        assert!(Span::new(table, limit - Span::PAGE, Span::PAGE).is_some());
        assert!(Span::new(table, limit, Span::PAGE).is_none());
        assert!(Span::new(table, data + 1, Span::PAGE).is_none());
    }

    #[test]
    fn maxwell_bar1_vram_span_maps_its_pages_with_either_big_page_size() {
        use mmu_v1::Bar1VramSpan as Span;
        let (table, data) = (0xfec0_0000, 0xfee0_0000);
        let span = Span::new(table, data, Span::VA).unwrap();
        assert_eq!(span.directory(), (0, 0x00fe_c011_0000_000c));
        assert_eq!(span.pte(0), Some((0x2000, 0x00fe_e001)));
        assert_eq!(span.pte(511), Some((0x2ff8, 0x00fe_fff1)));
        assert_eq!(span.pte(512), None);
        for big_page_shift in [16, 17] {
            for index in [0, 1, 511] {
                let at = mmu_v1::walk_va(Span::VA + u64::from(index) * Span::PAGE, big_page_shift)
                    .unwrap();
                let slot = Span::PAGE + 8 * u64::from(at.small_pte_index);
                assert_eq!((at.pde_index, slot), (0, span.pte(index).unwrap().0));
                assert!(slot < Span::TABLE_BYTES);
            }
        }
        // the tables take nine pages, so a pool that would do for Pascal's five overlaps them
        assert!(Span::new(table, table + 8 * Span::PAGE, Span::PAGE).is_none());
        assert!(Span::new(table, table + 9 * Span::PAGE, Span::PAGE).is_some());
        assert!(Span::new(table, data, Span::VA + Span::PAGE).is_none());
    }

    #[test]
    fn pascal_mmu_v2_levels_pde_pte_tlb_and_fault_buffer_match_rea() {
        assert!(!mmu_v2_pascal::is_version_supported(1));
        assert!(mmu_v2_pascal::is_version_supported(2));

        let lv = mmu_v2_pascal::init_levels_gp10x();
        assert_eq!(
            (
                lv[0].virt_addr_bit_lo,
                lv[0].virt_addr_bit_hi,
                lv[0].entry_size
            ),
            (47, 48, 8)
        );
        assert_eq!(
            (
                lv[3].virt_addr_bit_lo,
                lv[3].virt_addr_bit_hi,
                lv[3].entry_size
            ),
            (21, 28, 16)
        );
        assert_eq!(
            (
                lv[4].virt_addr_bit_lo,
                lv[4].virt_addr_bit_hi,
                lv[4].entry_size
            ),
            (16, 20, 8)
        );
        assert_eq!(
            (
                lv[5].virt_addr_bit_lo,
                lv[5].virt_addr_bit_hi,
                lv[5].entry_size
            ),
            (12, 20, 8)
        );

        let pde_s = mmu_v2_pascal::PdeSingleParams {
            aperture: mmu_v2_pascal::Aperture::SysMemCoh,
            volatile: true,
            addr: 0x0000_1234_5678_9000,
        };
        let raw_s = mmu_v2_pascal::encode_pde_single(pde_s);
        assert_eq!(raw_s, ORIGINAL_MMU_V2_PDE_SINGLE_VECTOR);
        assert_eq!(mmu_v2_pascal::decode_pde_single(raw_s), pde_s);

        let pde_m = mmu_v2_pascal::PdeMultiParams {
            aperture_big: mmu_v2_pascal::Aperture::VideoMemory,
            vol_big: true,
            addr_big: 0x0000_0001_2345_6700,
            aperture_small: mmu_v2_pascal::Aperture::SysMemNcoh,
            vol_small: false,
            addr_small: 0x0000_2345_6789_a000,
        };
        let raw_m = mmu_v2_pascal::encode_pde_multi(pde_m);
        assert_eq!(raw_m, ORIGINAL_MMU_V2_PDE_MULTI_VECTOR);
        assert_eq!(mmu_v2_pascal::decode_pde_multi(raw_m), pde_m);

        let pte = mmu_v2_pascal::PteParams {
            valid: true,
            aperture: mmu_v2_pascal::Aperture::VideoMemory,
            volatile: true,
            encrypted: false,
            privilege: true,
            read_only: false,
            atomic_disable: true,
            phys_addr: 0x0000_0000_abcd_e000,
            peer_id: 2,
            comptagline: 0x2_3456,
            kind: 0xdb,
        };
        let raw_pte = mmu_v2_pascal::encode_pte(pte);
        assert_eq!(raw_pte, ORIGINAL_MMU_V2_PTE_VECTOR);
        assert_eq!(mmu_v2_pascal::decode_pte(raw_pte), pte);

        // Pascal TLB invalidate writes BOTH 0x100cb8 and 0x100cec
        let params = mmu_v2_pascal::TlbInvalidateParams {
            pdb_phys: 0x0000_0501_2345_6000,
            pdb_is_sysmem: true,
            all_va: true,
            all_pdb: false,
            replay_mode: 0,
            sys_membar: true,
            ack_type: 1,
            cache_level: 0,
        };
        let ops = mmu_v2_pascal::encode_tlb_invalidate_mmio(params);
        assert_eq!(
            ops[0],
            MmioOp::Write32 {
                reg: 0x100cb8,
                val: 0x0123_4562
            }
        );
        assert_eq!(
            ops[1],
            MmioOp::Write32 {
                reg: 0x100cec,
                val: 0x0000_0005
            }
        );
        assert_eq!(
            ops[3],
            MmioOp::Poll32 {
                reg: 0x100c80,
                mask: 1 << 15,
                expect: 1 << 15,
            }
        );

        let targeted_iter = mmu_v2_pascal::encode_acknowledged_tlb_invalidate_mmio(params);
        assert_eq!(targeted_iter.len(), 4);
        assert!(targeted_iter.eq(ops));
        let all_pdb_iter = mmu_v2_pascal::encode_acknowledged_tlb_invalidate_mmio(
            mmu_v2_pascal::TlbInvalidateParams {
                all_pdb: true,
                ..params
            },
        );
        assert_eq!(all_pdb_iter.len(), 2);
        assert!(all_pdb_iter.eq([
            MmioOp::Write32 {
                reg: 0x100cbc,
                val: 0x8000_00c3,
            },
            ops[3],
        ]));

        // Pascal 0xb069 fault buffer intr: queue 1 -> 0x160/0x180 = 0x200; queue 0 -> 0x1f
        assert_eq!(
            mmu_v2_pascal::fault_intr_mmio(1, true),
            Ok(MmioOp::Write32 {
                reg: 0x160,
                val: 0x200
            })
        );
        assert_eq!(
            mmu_v2_pascal::fault_intr_mmio(1, false),
            Ok(MmioOp::Write32 {
                reg: 0x180,
                val: 0x200
            })
        );
        assert_eq!(mmu_v2_pascal::fault_intr_mmio(0, true), Err(NvStatus(0x1f)));

        let entry = mmu_v2_pascal::PascalFaultEntry::decode([
            0x1234_5200,
            0x0000_0001,
            0xabcd_e000,
            0x0000_0002,
            0x1122_3344,
            0x5566_7788,
            0x0000_0015,
            0x8312_3405,
        ]);
        assert!(entry.valid);
        assert_eq!(entry.inst_ptr, 0x0000_0001_1234_5000);
        assert_eq!(entry.inst_aperture, 2);
        assert_eq!(entry.fault_addr, 0x0000_0002_abcd_e000);
        assert_eq!(entry.fault_type, 5);
        assert_eq!(entry.client_id, 0x34);
        assert_eq!(entry.access_type, 2);
        assert_eq!(entry.client_type, 1);
        assert_eq!(entry.gpc_id, 3);
    }

    #[test]
    fn pre_gsp_boot_acr_pmu_falcon_and_fifo_match_rea() {
        assert_eq!(
            pre_gsp_boot::acr_bootstrap_plan(chip::ChipId::Gm107),
            Err(NvStatus(0x56))
        );
        assert_eq!(
            pre_gsp_boot::acr_bootstrap_plan(chip::ChipId::Gm200)
                .unwrap()
                .bundle_offset,
            0x0114_32b8
        );
        assert_eq!(
            pre_gsp_boot::acr_bootstrap_plan(chip::ChipId::Gp100)
                .unwrap()
                .bundle_offset,
            0x0114_3290
        );
        assert_eq!(
            pre_gsp_boot::acr_bootstrap_plan(chip::ChipId::Gp102)
                .unwrap()
                .bundle_offset,
            0x0114_3150
        );

        let mut pmu_ops = [MmioOp::Read32 { reg: 0 }; 11];
        assert_eq!(
            pre_gsp_boot::pmu_pri_reset_mmio(chip::ChipId::Gp100, true, &mut pmu_ops),
            Err(NvStatus(0x56))
        );
        assert_eq!(
            pre_gsp_boot::pmu_pri_reset_mmio(chip::ChipId::Gp102, true, &mut pmu_ops),
            Ok(11)
        );
        assert_eq!(
            pmu_ops[0],
            MmioOp::Write32 {
                reg: 0x10a3c0,
                val: 1
            }
        );
        assert_eq!(pmu_ops[10], MmioOp::Read32 { reg: 0x10a3c0 });

        let mut dmem_ops = [MmioOp::Read32 { reg: 0 }; 4];
        let n = pre_gsp_boot::falcon_dmem_write_mmio(
            pre_gsp_boot::PMU_FALCON_BASE,
            0,
            0x100,
            &[0xdead_beef, 0xcafe_babe],
            &mut dmem_ops,
        )
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            dmem_ops[0],
            MmioOp::Write32 {
                reg: 0x10a1c0,
                val: 0x0100_0100
            }
        );
        assert_eq!(
            dmem_ops[1],
            MmioOp::Write32 {
                reg: 0x10a1c4,
                val: 0xdead_beef
            }
        );

        // FIFO runlist (8 bytes), submit, CCSR, PBDMA, RAMFC
        assert_eq!(fifo::runlist_entry_size(chip::ChipId::Gm107), 8);
        assert_eq!(fifo::runlist_entry_size(chip::ChipId::Gp100), 8);
        assert_eq!(fifo::runlist_entry_size(chip::ChipId::Gp108), 8);
        assert_eq!(fifo::encode_runlist_channel_v1(0x42), [0x42, 0]);
        // The list a Tesla M10 accepted: TSG 0 with eight channels, then channel 0 [O].
        assert_eq!(
            fifo::encode_pascal_runlist_tsg(0, 8, 3, 0x80),
            Some([0x2200_e000, 0])
        );
        assert_eq!(
            fifo::encode_maxwell_runlist_channel([0, 0, 0xfca7_c000, 0]),
            Some([0, 0xf_ca7c])
        );
        // a runqueue is left out on Maxwell
        assert_eq!(
            fifo::encode_maxwell_runlist_channel([2, 0, 0x3fc0_0007, 3]),
            Some([7, 0x33_fc00])
        );
        assert_eq!(
            fifo::encode_pascal_runlist_tsg(7, 8, 4, 0x80),
            Some([0x2201_2007, 0])
        );
        assert_eq!(fifo::encode_pascal_runlist_tsg(7, 64, 0, 0x80), None);
        assert_eq!(
            fifo::encode_pascal_runlist_channel([2, 0, 0x3fc0_0007, 3]),
            Some([0x4007, 0x0033_fc00]),
        );
        assert_eq!(fifo::encode_pascal_runlist_channel([0x30, 0, 7, 0]), None);
        let rl = fifo::encode_runlist_submit_mmio(0x12345, 2, 16, 1);
        assert_eq!(
            rl[0],
            MmioOp::Write32 {
                reg: 0x2270,
                val: 0x2001_2345
            }
        );
        assert_eq!(
            rl[1],
            MmioOp::Write32 {
                reg: 0x2274,
                val: 0x0010_0010
            }
        );
        assert_eq!(
            fifo::ccsr_bind_mmio(5, 0x0000_0000_1234_5000, 0),
            MmioOp::Write32 {
                reg: 0x800028,
                val: 0x8001_2345
            }
        );
        // Stock 580.178.04 on a Tesla M10 [T]: channel 1 reads 0x1100_0000, is written 0x1100_0400
        // and then reads 0x1100_0001, which is enabled.
        assert_eq!(
            fifo::ccsr_enable_mmio(1, 0x1100_0000),
            MmioOp::Write32 {
                reg: 0x80000c,
                val: 0x1100_0400
            }
        );
        assert_eq!(
            fifo::ccsr_disable_mmio(5, 0),
            MmioOp::Write32 {
                reg: 0x80002c,
                val: 0x800
            }
        );
        assert_eq!(fifo::pbdma_gp_base_reg(2), 0x44048);
        assert_eq!(
            fifo::encode_ramfc_userd_ptr(0x0000_0005_1234_5000, 9, 2),
            ((0x1234_5000u32) | 2, 5)
        );
    }

    #[test]
    fn exec_mmio_ops_reports_poll_timeout_bus_loss_and_last_read() {
        use super::MmioOp;
        use pre_gsp_boot::{exec_mmio_ops, ExecError};

        // Writes return their provider result; the executor returns the last read.
        let ops = [
            MmioOp::Write32 { reg: 1, val: 7 },
            MmioOp::Read32 { reg: 2 },
        ];
        let mut reads = 0u32;
        let result: Result<u32, ExecError<i32>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Write32 { reg, val } => {
                    assert_eq!((reg, val), (1, 7));
                    Ok(0)
                }
                MmioOp::Read32 { reg } => {
                    reads += 1;
                    Ok(reg + 100)
                }
                MmioOp::Poll32 { .. } => Err(-22),
            },
            &ops,
            || {},
        );
        assert_eq!(result, Ok(102));
        assert_eq!(reads, 1);

        // A poll that never matches is a timeout, never a silent success.
        let poll = [MmioOp::Poll32 {
            reg: 0x10_0c80,
            mask: 1 << 15,
            expect: 0,
        }];
        let result: Result<u32, ExecError<()>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { .. } => Ok(1 << 15),
                MmioOp::Write32 { .. } => Ok(0),
                MmioOp::Poll32 { .. } => unreachable!(),
            },
            &poll,
            || {},
        );
        assert_eq!(result, Err(ExecError::Timeout));

        // A poll that observes a lost BAR0 (`0xffff_ffff`) fails immediately.
        let result: Result<u32, ExecError<()>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { .. } => Ok(u32::MAX),
                MmioOp::Write32 { .. } => Ok(0),
                MmioOp::Poll32 { .. } => unreachable!(),
            },
            &poll,
            || {},
        );
        assert_eq!(result, Err(ExecError::BusLost));

        // `0xbad*` PRI error readbacks are also bus loss.
        let result: Result<u32, ExecError<()>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { .. } => Ok(0xbad0_0001),
                MmioOp::Write32 { .. } => Ok(0),
                MmioOp::Poll32 { .. } => unreachable!(),
            },
            &poll,
            || {},
        );
        assert_eq!(result, Err(ExecError::BusLost));

        // A matching poll succeeds with the matched value as the last read.
        let mut values = [1u32 << 15, 1 << 15, 0, 0x42].into_iter();
        let result: Result<u32, ExecError<()>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { .. } => Ok(values.next().unwrap()),
                MmioOp::Write32 { .. } => Ok(0),
                MmioOp::Poll32 { .. } => unreachable!(),
            },
            &poll,
            || {},
        );
        assert_eq!(result, Ok(0));

        // Provider errors are preserved.
        let result: Result<u32, ExecError<&str>> = exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { .. } => Err("gone"),
                MmioOp::Write32 { .. } => Ok(0),
                MmioOp::Poll32 { .. } => unreachable!(),
            },
            &[MmioOp::Read32 { reg: 3 }],
            || {},
        );
        assert_eq!(result, Err(ExecError::Register("gone")));
    }

    #[test]
    fn maxwell_pascal_vram_sizing_mmu_v1_walk_and_video_bases_match_580_rea() {
        // _nv041678rm: 0x1183a4 << 20
        assert_eq!(
            mmu_v1::vram_bytes_from_cstatus(8192),
            Some(8 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            mmu_v1::vram_bytes_from_cstatus(12288),
            Some(12 * 1024 * 1024 * 1024)
        );
        assert_eq!(mmu_v1::vram_bytes_from_cstatus(0), None);
        assert_eq!(mmu_v1::vram_bytes_from_cstatus(u32::MAX), None);

        // 2-level 40-bit MMU v1 walk (64 KiB big page -> PDE bits 39:26, 4 KiB PTE bits 25:12)
        assert_eq!(
            mmu_v1::walk_index_4k(0x0000_0000_0402_3000, 16),
            Some((1, 0x23))
        );
        // 128 KiB big page -> PDE bits 39:27, 4 KiB PTE bits 26:12
        assert_eq!(
            mmu_v1::walk_index_4k(0x0000_0000_0801_0000, 17),
            Some((1, 0x10))
        );
        assert_eq!(mmu_v1::walk_index_4k(0x1000, 15), None);

        assert!(chip::ChipId::Gm204.uses_bar1_userd());
        assert!(!chip::ChipId::Gp102.has_scg_subcontexts());
        assert_eq!(chip::ChipId::Gm204.firmware_pack_name(), "gm20x.fw");
        assert_eq!(chip::ChipId::Gp100.firmware_pack_name(), "gp100.fw");
        assert_eq!(chip::ChipId::Gp102.firmware_pack_name(), "gp10x.fw");

        use crate::gpu::video_falcon::VideoEngine;
        assert_eq!(VideoEngine::Nvdec0.class_id_for_arch(0x124), 0xb0b0);
        assert_eq!(VideoEngine::Nvdec0.class_id_for_arch(0x130), 0xc1b0);
        assert_eq!(VideoEngine::Nvdec0.class_id_for_arch(0x132), 0xc2b0);
        assert_eq!(VideoEngine::Nvdec0.base_for_arch(0x172), 0x0084_8000);
    }

    /// Stock `_nv040663rm` writes `0x100cbc` and then reads `0x100c80` until bit 15
    /// (`PRI_FIFO_EMPTY`) is set. An idle MMU already shows it set, so the wait must match
    /// an idle readback and must not match a busy one.
    #[test]
    fn maxwell_tlb_invalidate_waits_for_pri_fifo_empty_set() {
        let ops = mmu_v1::encode_tlb_invalidate_mmio(mmu_v1::TlbInvalidateParams {
            pdb_phys: 0x0000_0001_2345_6000,
            pdb_is_sysmem: true,
            all_va: true,
            all_pdb: true,
            hubtlb_only: false,
            sys_membar: true,
            ack_type: 1,
        });
        let MmioOp::Poll32 { reg, mask, expect } = ops[2] else {
            panic!("the Maxwell invalidate must end in a poll");
        };
        assert_eq!(reg, 0x0010_0c80);
        let done = |ctrl: u32| ctrl & mask == expect;
        // Idle: FIFO space nonzero, PRI_FIFO_EMPTY set.
        assert!(done(0x0010_8000));
        // Busy: the invalidate is still in the FIFO.
        assert!(!done(0x0010_0000));
        assert_eq!((mask, expect), (1 << 15, 1 << 15));
    }

    /// Stock `_nv040639rm` (HAL slot `0x160`, called ahead of the trigger) reads `0x100c80`
    /// until bits 23:16 (`PRI_FIFO_SPACE`) are nonzero.
    #[test]
    fn maxwell_tlb_invalidate_space_is_pri_fifo_space_nonzero() {
        use mmu_v1::invalidate_space;
        assert!(invalidate_space(0x0010_8000));
        assert!(invalidate_space(0x0001_0000) && invalidate_space(0x0080_0000));
        // No space: every other bit set does not count.
        assert!(!invalidate_space(0xff00_ffff));
        assert!(!invalidate_space(0x0000_8000));
        // A lost bus reads all ones.
        assert!(!invalidate_space(u32::MAX));
    }

    /// The Maxwell arm of `LiveEngine::flush_tlb_checked` waits for PRI FIFO space before it
    /// runs the invalidate ops, in the order stock calls slots `0x160` and `0x168`.
    #[test]
    fn maxwell_flush_tlb_waits_for_space_before_the_invalidate() {
        let engine = include_str!("../../kernel/rmapi_engine.rs");
        let arm = engine
            .split_once("EngineArchMode::Maxwell(_) => {\n                let ops = mmu_v1::encode_tlb_invalidate_mmio")
            .and_then(|(_, rest)| rest.split_once("EngineArchMode::Pascal(_) => {"))
            .map(|(arm, _)| arm)
            .expect("Maxwell arm of flush_tlb_checked");
        let space = arm
            .find("self.poll_mmu_ctrl_checked(mmu_v1::invalidate_space)?;")
            .expect("PRI FIFO space wait");
        let run = arm
            .find("self.exec_legacy_mmio_checked(op)?;")
            .expect("invalidate ops");
        assert!(space < run);
    }

    #[test]
    fn pascal_invalidate_requires_fifo_empty() {
        use mmu_v2_pascal::{encode_tlb_invalidate_mmio, invalidate_done, invalidate_space};
        let idle = 0x0020_8001;
        assert!(invalidate_space(idle));
        assert!(!invalidate_space(0x0000_8001));
        assert!(!invalidate_space(u32::MAX));
        let params = mmu_v2_pascal::TlbInvalidateParams {
            pdb_phys: 0x1000,
            pdb_is_sysmem: false,
            all_va: true,
            all_pdb: true,
            replay_mode: 0,
            sys_membar: true,
            ack_type: 1,
            cache_level: 0,
        };
        let ops = encode_tlb_invalidate_mmio(params);
        let MmioOp::Poll32 { mask, expect, .. } = ops[3] else {
            panic!("the fourth op is the poll");
        };
        assert!(invalidate_done(idle));
        assert!(!invalidate_done(0x0001_0000));
        assert!(!invalidate_done(u32::MAX));
        assert_eq!(idle & mask, expect);
        assert_ne!(0x0001_0000 & mask, expect);
    }

    #[test]
    fn missing_pre_gsp_firmware_log_names_file_and_extractor() {
        fn has(hay: &[u8], needle: &[u8]) -> bool {
            hay.windows(needle.len()).any(|window| window == needle)
        }
        let cases: [(chip::ChipId, &[u8], &[u8]); 3] = [
            (
                chip::ChipId::Gp107,
                b"nvidia-rs/580.178.04/gp10x.fw",
                b"tools/extract_gv100_firmware.py --family gp10x",
            ),
            (
                chip::ChipId::Gp100,
                b"nvidia-rs/580.178.04/gp100.fw",
                b"tools/extract_gv100_firmware.py --family gp100",
            ),
            (
                chip::ChipId::Gm204,
                b"nvidia-rs/580.178.04/gm20x.fw",
                b"tools/extract_gv100_firmware.py --family gm20x",
            ),
        ];
        for (id, path, hint) in cases {
            let msg = id.missing_firmware_log();
            assert_eq!(
                msg.last().copied(),
                Some(0),
                "{id:?} log is not NUL-terminated"
            );
            assert!(has(msg, path), "{id:?} log does not name {path:?}: {msg:?}");
            assert!(
                has(msg, hint),
                "{id:?} log does not name the extractor: {msg:?}"
            );
        }
        assert_eq!(
            chip::ChipId::Gp102.missing_firmware_log(),
            chip::ChipId::Gp107.missing_firmware_log()
        );
        assert_eq!(
            chip::ChipId::Gm107.missing_firmware_log(),
            chip::ChipId::Gm204.missing_firmware_log()
        );
    }

    #[test]
    fn only_gp100_logs_that_cuda_does_not_run() {
        fn has(hay: &[u8], needle: &[u8]) -> bool {
            hay.windows(needle.len()).any(|window| window == needle)
        }
        let msg = chip::ChipId::Gp100
            .no_compute_log()
            .expect("GP100 has no compute runtime");
        assert_eq!(msg.last().copied(), Some(0));
        assert_eq!(msg.iter().filter(|&&byte| byte == 0).count(), 1);
        for needle in [&b"CUDA"[..], b"GP100", b"nvidia-smi works", b"hangs"] {
            assert!(has(msg, needle), "log does not say {needle:?}");
        }
        for id in [
            chip::ChipId::Gm107,
            chip::ChipId::Gm200,
            chip::ChipId::Gp102,
            chip::ChipId::Gp104,
            chip::ChipId::Gp107,
        ] {
            assert_eq!(id.no_compute_log(), None, "{id:?}");
        }
    }

    struct MockBar0 {
        mmu: u32,
        ltc: u32,
        writes: std::vec::Vec<(u32, u32)>,
        reads: usize,
        ignore_mmu_writes: bool,
        ignore_ltc_writes: bool,
        ltc_post_write_readback: Option<u32>,
        ltc_written: bool,
    }

    impl MockBar0 {
        fn new(mmu: u32, ltc: u32) -> Self {
            Self {
                mmu,
                ltc,
                writes: std::vec::Vec::new(),
                reads: 0,
                ignore_mmu_writes: false,
                ignore_ltc_writes: false,
                ltc_post_write_readback: None,
                ltc_written: false,
            }
        }
    }

    impl crate::gpu::registers::RegisterIo for MockBar0 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads += 1;
            match offset {
                mmu_v1::NV_PFB_PRI_MMU_CTRL => Ok(self.mmu),
                mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL => {
                    if self.ltc_written
                        && let Some(override_val) = self.ltc_post_write_readback
                    {
                        return Ok(override_val);
                    }
                    Ok(self.ltc)
                }
                _ => Err(NvStatus(0x1f)),
            }
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            match offset {
                mmu_v1::NV_PFB_PRI_MMU_CTRL => {
                    if !self.ignore_mmu_writes {
                        self.mmu = value;
                    }
                }
                mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL => {
                    self.ltc_written = true;
                    if !self.ignore_ltc_writes {
                        self.ltc = value;
                    }
                }
                _ => return Err(NvStatus(0x1f)),
            }
            Ok(())
        }
    }

    #[test]
    fn gm10x_big_page_init_clears_mmu_bit0_and_sets_ltc_bit1() {
        for chip in [chip::ChipId::Gm107, chip::ChipId::Gm108] {
            let mut io = MockBar0::new(0x0020_8001, 0x3f80_0ff1);
            let res = mmu_v1::init_gm10x_big_page_128k(chip, &mut io)
                .unwrap()
                .expect("GM10x must return Some");
            assert_eq!(res.mmu_ctrl_before, 0x0020_8001);
            assert_eq!(res.mmu_ctrl_after, 0x0020_8000);
            assert_eq!(res.ltc_ctrl_before, 0x3f80_0ff1);
            assert_eq!(res.ltc_ctrl_after, 0x3f80_0ff3);
            assert_eq!(
                io.writes,
                std::vec![
                    (mmu_v1::NV_PFB_PRI_MMU_CTRL, 0x0020_8000),
                    (mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL, 0x3f80_0ff3),
                ]
            );
        }
    }

    #[test]
    fn gm10x_big_page_init_is_idempotent_when_already_128k() {
        let mut io = MockBar0::new(0x0020_8000, 0x3f80_0ff3);
        let res = mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut io)
            .unwrap()
            .unwrap();
        assert_eq!(res.mmu_ctrl_after, 0x0020_8000);
        assert_eq!(res.ltc_ctrl_after, 0x3f80_0ff3);
        assert!(io.writes.is_empty(), "stock-prepared card needs no writes");
        assert_eq!(io.reads, 2);
    }

    #[test]
    fn gm10x_big_page_init_skips_non_gm10x_chips() {
        for chip in [
            chip::ChipId::Gm200,
            chip::ChipId::Gm204,
            chip::ChipId::Gm206,
            chip::ChipId::Gp100,
            chip::ChipId::Gp104,
            chip::ChipId::Gp107,
        ] {
            let mut io = MockBar0::new(0x0020_8001, 0x3f80_0ff1);
            assert_eq!(mmu_v1::init_gm10x_big_page_128k(chip, &mut io), Ok(None));
            assert_eq!(io.reads, 0, "{chip:?} must not read BAR0");
            assert!(io.writes.is_empty(), "{chip:?} must not write BAR0");
        }
    }

    #[test]
    fn gm10x_big_page_init_rejects_unreadable_bar0_and_unlatched_writes() {
        for bad in [u32::MAX, 0xbadf_1201] {
            let mut io = MockBar0::new(bad, 0x3f80_0ff3);
            assert_eq!(
                mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut io),
                Err(NvStatus(0xffff))
            );
            assert!(io.writes.is_empty());

            // Both already-configured and 64 KiB initial MMU values must fail
            // before writing when LTC is unreadable.
            for mmu in [0x0020_8000, 0x0020_8001] {
                let mut io2 = MockBar0::new(mmu, bad);
                assert_eq!(
                    mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut io2),
                    Err(NvStatus(0xffff))
                );
                assert!(io2.writes.is_empty(), "must not write MMU when LTC is bad");
                assert_eq!(io2.mmu, mmu);
            }
        }

        // Write does not latch in MMU_CTRL -> error.
        let mut stuck_mmu = MockBar0::new(0x0020_8001, 0x3f80_0ff3);
        stuck_mmu.ignore_mmu_writes = true;
        assert_eq!(
            mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut stuck_mmu),
            Err(NvStatus(0xffff))
        );

        // Write does not latch in LTC_BIG_PAGE_CTRL when MMU was already 128 KiB -> error,
        // no spurious MMU write.
        let mut stuck_ltc = MockBar0::new(0x0020_8000, 0x3f80_0ff1);
        stuck_ltc.ignore_ltc_writes = true;
        assert_eq!(
            mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut stuck_ltc),
            Err(NvStatus(0xffff))
        );
        assert_eq!(
            stuck_ltc.writes,
            std::vec![(mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL, 0x3f80_0ff3)]
        );
    }

    #[test]
    fn gm10x_big_page_init_restores_mmu_when_ltc_write_fails_to_latch() {
        let mut io = MockBar0::new(0x0020_8001, 0x3f80_0ff1);
        io.ignore_ltc_writes = true;
        assert_eq!(
            mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut io),
            Err(NvStatus(0xffff))
        );
        assert_eq!(
            io.mmu, 0x0020_8001,
            "MMU_CTRL must be restored to prior value if LTC fails to latch"
        );
        assert_eq!(
            io.writes,
            std::vec![
                (mmu_v1::NV_PFB_PRI_MMU_CTRL, 0x0020_8000),
                (mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL, 0x3f80_0ff3),
                (mmu_v1::NV_PFB_PRI_MMU_CTRL, 0x0020_8001),
            ]
        );
    }

    #[test]
    fn gm10x_big_page_init_does_not_restore_mmu_when_ltc_readback_is_unreadable() {
        for bad in [u32::MAX, 0xbadf_1201] {
            let mut io = MockBar0::new(0x0020_8001, 0x3f80_0ff1);
            io.ltc_post_write_readback = Some(bad);
            assert_eq!(
                mmu_v1::init_gm10x_big_page_128k(chip::ChipId::Gm107, &mut io),
                Err(NvStatus(0xffff))
            );
            assert_eq!(
                io.writes,
                std::vec![
                    (mmu_v1::NV_PFB_PRI_MMU_CTRL, 0x0020_8000),
                    (mmu_v1::NV_PLTCG_LTCS_LTSS_BIG_PAGE_CTRL, 0x3f80_0ff3),
                ],
                "unreadable LTC readback must abort without speculative MMU restore"
            );
            assert_eq!(io.mmu, 0x0020_8000);
        }
    }

    #[test]
    fn legacy_start_wires_gm10x_big_page_128k_init_before_acr() {
        let src = include_str!("../../kernel/adapter_start.rs");
        let start = src
            .find("fn boot_maxwell_pascal_pre_gsp_inner(")
            .expect("boot_maxwell_pascal_pre_gsp_inner present in adapter_start.rs");
        let body = &src[start..];
        let bp_pos = body
            .find("init_gm10x_big_page_128k")
            .expect("boot_maxwell_pascal_pre_gsp_inner must call init_gm10x_big_page_128k");
        let acr_pos = body
            .find("pre_gsp_boot::acr_bootstrap_plan")
            .expect("acr_bootstrap_plan present");
        assert!(
            bp_pos < acr_pos,
            "GM10x big-page mode init must run before ACR / engine bring-up"
        );
    }

    #[test]
    fn fecs_ctx_size_discovery_pushes_only_discover_image_size() {
        use super::MmioOp;

        // `(FECS readback, context size)`: a plausible size is kept, anything else falls back.
        for (readback, expected) in [
            (0x0001_a900, 0x0001_a900),
            (0x1000, 0x1000),
            (0x0fff, 0x18_0000),
            (0, 0x18_0000),
            (0xbadf_1234, 0x18_0000),
            (u32::MAX, 0x18_0000),
        ] {
            let mut writes = Vec::new();
            let size = pre_gsp_boot::discover_fecs_ctx_size(|ops| {
                pre_gsp_boot::exec_mmio_ops(
                    |op| match op {
                        MmioOp::Write32 { reg, val } => {
                            writes.push((reg, val));
                            Ok(0)
                        }
                        MmioOp::Read32 { reg } => {
                            assert_eq!(reg, pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0);
                            Ok(readback)
                        }
                        MmioOp::Poll32 { .. } => Err(-22),
                    },
                    ops,
                    || {},
                )
            });
            assert_eq!(size, Ok(expected), "readback {readback:#x}");
            // Every register write, so a halt_pipeline (0x04) push fails here however it is
            // spelled (#1918).
            assert_eq!(
                writes,
                [
                    (pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX_0, 0),
                    (pre_gsp_boot::NV_PGRAPH_PRI_FECS_METHOD_DATA, 0),
                    (pre_gsp_boot::NV_PGRAPH_PRI_FECS_METHOD_PUSH, 0x10),
                ],
                "readback {readback:#x}"
            );
        }

        assert_eq!(
            pre_gsp_boot::discover_fecs_ctx_size(|_| Err::<u32, i32>(-5)),
            Err(-5)
        );

        // adapter_start.rs is not built for host tests: strip comments before checking that it
        // goes through the helper and rejects direct pushes or raw writes to the push register.
        let src = include_str!("../../kernel/adapter_start.rs");
        assert_eq!(check_adapter_fecs_wiring(src), Ok(()));
    }

    /// Values read on hardware: a GTX 1060 (#1593) and a Tesla P100 (#141) on this driver, GP107
    /// cards with the graphics engine off (#332), and stock with a CUDA context on the P100 (#141).
    #[test]
    fn a_start_with_fecs_stopped_logs_that_cuda_does_not_run() {
        for (cpuctl, stopped) in [
            (0x10, true),
            (0xbadf_1201, true),
            (0x60, false),
            (u32::MAX, false),
        ] {
            assert_eq!(
                pre_gsp_boot::fecs_is_stopped(cpuctl),
                stopped,
                "{cpuctl:#x}"
            );
        }
        // adapter_start.rs is not built for host tests: check that the start uses the result.
        let code = strip_rust_comments(include_str!("../../kernel/adapter_start.rs"));
        let start = &code[code.find("fn boot_maxwell_pascal_pre_gsp_inner(").unwrap()..];
        let check = start
            .find("pre_gsp_boot::fecs_is_stopped(")
            .expect("the start does not check FECS");
        let log = start
            .find("nv_rs_legacy_no_compute_log(")
            .expect("the start does not log that CUDA does not run");
        assert!(check < log);
        // One line for each GPU: GP100 has its own (`no_compute_log`).
        assert!(start[..check].contains("if runtime && profile.id.no_compute_log().is_none()"));
    }

    fn strip_rust_comments(src: &str) -> std::string::String {
        let b = src.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        let mut keep_from = 0;
        while i < b.len() {
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    out.extend_from_slice(&b[keep_from..i]);
                    i += 2;
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                    keep_from = i;
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    out.extend_from_slice(&b[keep_from..i]);
                    out.push(b' ');
                    i += 2;
                    let mut depth = 1usize;
                    while i < b.len() && depth > 0 {
                        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                            depth += 1;
                            i += 2;
                        } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                            depth -= 1;
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    keep_from = i;
                }
                b'"' => {
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' {
                            i = (i + 2).min(b.len());
                        } else if b[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'r' if {
                    let prev = i.checked_sub(1).map(|p| b[p]);
                    let prev2 = i.checked_sub(2).map(|p| b[p]);
                    match prev {
                        None => true,
                        Some(p) if !(p.is_ascii_alphanumeric() || p == b'_') => true,
                        Some(b'b' | b'c') => {
                            !matches!(prev2, Some(p) if p.is_ascii_alphanumeric() || p == b'_')
                        }
                        _ => false,
                    }
                } =>
                {
                    let mut j = i + 1;
                    while j < b.len() && b[j] == b'#' {
                        j += 1;
                    }
                    if b.get(j) == Some(&b'"') {
                        let hashes = j - (i + 1);
                        i = j + 1;
                        while i < b.len() {
                            if b[i] == b'"'
                                && i + 1 + hashes <= b.len()
                                && b[i + 1..i + 1 + hashes].iter().all(|&c| c == b'#')
                            {
                                i += 1 + hashes;
                                break;
                            }
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
                b'\'' => {
                    if b.get(i + 1) == Some(&b'\\') && i + 3 <= b.len() {
                        if let Some(end) = b[i + 3..].iter().position(|&c| c == b'\'') {
                            if end <= 8 {
                                i += 3 + end + 1;
                                continue;
                            }
                        }
                    } else if let Some(&ch) = b.get(i + 1) {
                        if ch.is_ascii() && b.get(i + 2) == Some(&b'\'') {
                            i += 3;
                            continue;
                        }
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        out.extend_from_slice(&b[keep_from..]);
        std::string::String::from_utf8(out).expect("ASCII-delimited slice of valid UTF-8")
    }

    fn contains_hex_u32_literal(code: &str, target: u32) -> bool {
        let b = code.as_bytes();
        let target = u64::from(target);
        let mut i = 0;
        while i + 2 < b.len() {
            let prev_is_ident = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            if !prev_is_ident && b[i] == b'0' && (b[i + 1] == b'x' || b[i + 1] == b'X') {
                let mut j = i + 2;
                let mut val = 0u64;
                let mut digits = false;
                let mut overflow = false;
                while j < b.len() {
                    let c = b[j];
                    let d = match c {
                        b'0'..=b'9' => u64::from(c - b'0'),
                        b'a'..=b'f' => u64::from(c - b'a' + 10),
                        b'A'..=b'F' => u64::from(c - b'A' + 10),
                        b'_' => {
                            j += 1;
                            continue;
                        }
                        _ => break,
                    };
                    digits = true;
                    if !overflow {
                        val = (val << 4) | d;
                        if val > u64::from(u32::MAX) {
                            overflow = true;
                        }
                    }
                    j += 1;
                }
                if digits && !overflow && val == target {
                    return true;
                }
                i = j;
                continue;
            }
            i += 1;
        }
        false
    }

    fn check_adapter_fecs_wiring(src: &str) -> Result<(), &'static str> {
        let code = strip_rust_comments(src);
        if !code.contains("pre_gsp_boot::discover_fecs_ctx_size(") {
            return Err("missing discover_fecs_ctx_size call");
        }
        if code.contains("fecs_method_push_mmio") {
            return Err("direct fecs_method_push_mmio call");
        }
        if code.contains("NV_PGRAPH_PRI_FECS_METHOD_PUSH")
            || contains_hex_u32_literal(&code, pre_gsp_boot::NV_PGRAPH_PRI_FECS_METHOD_PUSH)
        {
            return Err("direct NV_PGRAPH_PRI_FECS_METHOD_PUSH reference");
        }
        Ok(())
    }

    #[test]
    fn adapter_fecs_wiring_guard_rejects_comments_and_raw_pushes() {
        let ok_with_comments = r##"
            // Avoid fecs_method_push_mmio, NV_PGRAPH_PRI_FECS_METHOD_PUSH, and 0x409504.
            /* nested /* 0x0040_9504 */ block comment */
            let _s = "http://example.invalid // keep quote";
            let _r = r#"keep /* raw */ literal"#;
            let _c = '/';
            let _q = '\'';
            let _sz = pre_gsp_boot::discover_fecs_ctx_size(exec)?;
        "##;
        assert_eq!(check_adapter_fecs_wiring(ok_with_comments), Ok(()));

        let ok_other_hex = r#"
            let _a = 0x4095040;
            let _b = 0x1409504;
            let _sz = pre_gsp_boot::discover_fecs_ctx_size(exec)?;
        "#;
        assert_eq!(check_adapter_fecs_wiring(ok_other_hex), Ok(()));

        for commented in [
            "// pre_gsp_boot::discover_fecs_ctx_size(exec)?;\n",
            "/* pre_gsp_boot::discover_fecs_ctx_size(exec)?; */",
        ] {
            assert_eq!(
                check_adapter_fecs_wiring(commented),
                Err("missing discover_fecs_ctx_size call"),
                "{commented:?}"
            );
        }

        assert_eq!(
            check_adapter_fecs_wiring(
                "let _sz = pre_gsp_boot::discover_fecs_ctx_size(exec)?;\n\
                 let _ = pre_gsp_boot::fecs_method_push_mmio(4, 0);"
            ),
            Err("direct fecs_method_push_mmio call")
        );

        for raw_push in [
            "MmioOp::Write32 { reg: NV_PGRAPH_PRI_FECS_METHOD_PUSH, val: 4 }",
            "MmioOp::Write32 { reg: 0x409504, val: 4 }",
            "MmioOp::Write32 { reg: 0x0040_9504, val: 4 }",
            "MmioOp::Write32 { reg: 0x0000_0040_9504u32, val: 4 }",
            "MmioOp::Write32 { reg: 0X409504, val: 4 }",
        ] {
            let src = std::format!(
                "let _sz = pre_gsp_boot::discover_fecs_ctx_size(exec)?;\nlet _ = {raw_push};"
            );
            assert_eq!(
                check_adapter_fecs_wiring(&src),
                Err("direct NV_PGRAPH_PRI_FECS_METHOD_PUSH reference"),
                "{raw_push}"
            );
        }
    }

    #[test]
    fn fecs_method_constants_match_nvgpu_hardware_ids() {
        // nvgpu hw_gr_*.h: halt_pipeline = 0x04, wfi_golden_save = 0x09,
        // discover_image_size = 0x10.
        assert_eq!(pre_gsp_boot::FECS_METHOD_HALT_PIPELINE, 0x04);
        assert_eq!(pre_gsp_boot::FECS_METHOD_WFI_GOLDEN_SAVE, 0x09);
        assert_eq!(pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE, 0x10);
        let ops = pre_gsp_boot::fecs_method_push_mmio(pre_gsp_boot::FECS_METHOD_HALT_PIPELINE, 0);
        assert_eq!(ops.len(), 4);
    }

    fn build_synthetic_netlist(regions: &[(u32, &[u8])]) -> std::vec::Vec<u8> {
        let header_bytes = 8 + regions.len() * 12;
        let mut out = std::vec::Vec::new();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(regions.len() as u32).to_le_bytes());
        let mut offset = header_bytes as u32;
        for &(id, data) in regions {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            offset += data.len() as u32;
        }
        for &(_, data) in regions {
            out.extend_from_slice(data);
        }
        out
    }

    struct MockGm107FecsBar0 {
        pmc: u32,
        fecs_scrub_polls: u32,
        gpccs_scrub_polls: u32,
        fecs_cpuctl: u32,
        gpccs_cpuctl: u32,
        fecs_hwcfg: u32,
        gpccs_hwcfg: u32,
        ignore_pgraph_disable: bool,
        ignore_pgraph_reenable: bool,
        fecs_itfen: u32,
        gpccs_itfen: u32,
        fecs_irqmclr: u32,
        gpccs_irqmclr: u32,
        fecs_running: bool,
        gpccs_running: bool,
        pgraph_reset_pulses: u32,
        pgraph_was_cleared: bool,
        fecs_dmem: std::vec::Vec<u32>,
        fecs_imem: std::vec::Vec<u32>,
        gpccs_dmem: std::vec::Vec<u32>,
        gpccs_imem: std::vec::Vec<u32>,
        fecs_tags: std::vec::Vec<u32>,
        gpccs_tags: std::vec::Vec<u32>,
        fecs_dmem_rd: usize,
        fecs_imem_rd: usize,
        gpccs_dmem_rd: usize,
        gpccs_imem_rd: usize,
        started: std::vec::Vec<(u32, u32)>,
        mb0: u32,
        ready_polls: u32,
        ready_done: bool,
        method_data: u32,
        queries: std::vec::Vec<(u32, u32)>,
        corrupt_fecs_imem_word0: bool,
        force_bus_lost_on: Option<u32>,
        fail_read_once: Option<(u32, u32)>,
        fail_read_n: Option<(u32, u32, u32)>,
        fail_write_once: Option<(u32, u32)>,
        never_ready: bool,
        never_scrub: bool,
        query_timeout: bool,
        invalid_main_ctx: bool,
        /// Clears of mailbox 0 to let through before one is dropped.
        drop_mb0_clear: Option<u32>,
        /// Reads of mailbox 0 that still show its old value after a method is pushed.
        answer_delay: u32,
        /// An answer on its way to mailbox 0, and the reads left before it shows.
        pending_answer: Option<(u32, u32)>,
    }

    impl MockGm107FecsBar0 {
        fn new() -> Self {
            Self {
                pmc: 0xa031_316d,
                fecs_scrub_polls: 2,
                gpccs_scrub_polls: 1,
                fecs_cpuctl: 0x10,             // halted, ALIAS_EN=0
                gpccs_cpuctl: 0x10 | (1 << 6), // halted, ALIAS_EN=1 (exercises alias path)
                fecs_hwcfg: 0x2020_2060, // live M10 die 3 & K1200: 96 IMEM blk (24 KiB), 16 DMEM blk (4 KiB)
                gpccs_hwcfg: 0x2010_1838, // live M10 die 3 & K1200: 56 IMEM blk (14 KiB), 12 DMEM blk (3 KiB)
                ignore_pgraph_disable: false,
                ignore_pgraph_reenable: false,
                fecs_itfen: 0x3,
                gpccs_itfen: 0x3,
                fecs_irqmclr: 0,
                gpccs_irqmclr: 0,
                fecs_running: false,
                gpccs_running: false,
                pgraph_reset_pulses: 0,
                pgraph_was_cleared: false,
                fecs_dmem: std::vec::Vec::new(),
                fecs_imem: std::vec::Vec::new(),
                gpccs_dmem: std::vec::Vec::new(),
                gpccs_imem: std::vec::Vec::new(),
                fecs_tags: std::vec::Vec::new(),
                gpccs_tags: std::vec::Vec::new(),
                fecs_dmem_rd: 0,
                fecs_imem_rd: 0,
                gpccs_dmem_rd: 0,
                gpccs_imem_rd: 0,
                started: std::vec::Vec::new(),
                mb0: 0,
                ready_polls: 2,
                ready_done: false,
                method_data: 0,
                queries: std::vec::Vec::new(),
                corrupt_fecs_imem_word0: false,
                force_bus_lost_on: None,
                fail_read_once: None,
                fail_read_n: None,
                fail_write_once: None,
                never_ready: false,
                never_scrub: false,
                query_timeout: false,
                invalid_main_ctx: false,
                drop_mb0_clear: None,
                answer_delay: 0,
                pending_answer: None,
            }
        }
    }

    impl crate::gpu::registers::RegisterIo for MockGm107FecsBar0 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if let Some((reg, rem)) = self.fail_read_once {
                if reg == offset {
                    if rem == 0 {
                        self.fail_read_once = None;
                        return Err(NvStatus::NOT_SUPPORTED);
                    }
                    self.fail_read_once = Some((reg, rem - 1));
                }
            }
            if let Some((reg, skip, rem)) = self.fail_read_n {
                if reg == offset {
                    if skip > 0 {
                        self.fail_read_n = Some((reg, skip - 1, rem));
                    } else if rem > 0 {
                        self.fail_read_n = if rem > 1 {
                            Some((reg, 0, rem - 1))
                        } else {
                            None
                        };
                        return Err(NvStatus::NOT_SUPPORTED);
                    }
                }
            }
            if self.force_bus_lost_on == Some(offset) {
                return Ok(0xbadf_5040);
            }
            let is_gr_falcon = (0x0040_9000..0x0040_a000).contains(&offset)
                || (0x0041_a000..0x0041_b000).contains(&offset);
            if is_gr_falcon && (self.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH) == 0 {
                return Ok(0xbadf_1100);
            }
            match offset {
                pre_gsp_boot::NV_PMC_ENABLE => Ok(self.pmc),
                0x0040_9048 => Ok(self.fecs_itfen),
                0x0041_a048 => Ok(self.gpccs_itfen),
                0x0040_9108 => Ok(self.fecs_hwcfg),
                0x0041_a108 => Ok(self.gpccs_hwcfg),
                0x0040_910c => {
                    if self.never_scrub {
                        Ok(0x6)
                    } else if self.fecs_scrub_polls > 0 {
                        self.fecs_scrub_polls -= 1;
                        Ok(0x6)
                    } else {
                        Ok(0)
                    }
                }
                0x0041_a10c => {
                    if self.never_scrub {
                        Ok(0x6)
                    } else if self.gpccs_scrub_polls > 0 {
                        self.gpccs_scrub_polls -= 1;
                        Ok(0x2)
                    } else {
                        Ok(0)
                    }
                }
                0x0040_9100 => Ok(self.fecs_cpuctl),
                0x0041_a100 => Ok(self.gpccs_cpuctl),
                0x0040_91c4 => {
                    let v = self.fecs_dmem.get(self.fecs_dmem_rd).copied().unwrap_or(0);
                    self.fecs_dmem_rd += 1;
                    Ok(v)
                }
                0x0040_9184 => {
                    let mut v = self.fecs_imem.get(self.fecs_imem_rd).copied().unwrap_or(0);
                    if self.corrupt_fecs_imem_word0 && self.fecs_imem_rd == 0 {
                        v ^= 0xdead_beef;
                    }
                    self.fecs_imem_rd += 1;
                    Ok(v)
                }
                0x0041_a1c4 => {
                    let v = self
                        .gpccs_dmem
                        .get(self.gpccs_dmem_rd)
                        .copied()
                        .unwrap_or(0);
                    self.gpccs_dmem_rd += 1;
                    Ok(v)
                }
                0x0041_a184 => {
                    let v = self
                        .gpccs_imem
                        .get(self.gpccs_imem_rd)
                        .copied()
                        .unwrap_or(0);
                    self.gpccs_imem_rd += 1;
                    Ok(v)
                }
                pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0 => {
                    if let Some((answer, reads)) = self.pending_answer {
                        if reads == 0 {
                            self.pending_answer = None;
                            self.mb0 = answer;
                        } else {
                            self.pending_answer = Some((answer, reads - 1));
                        }
                    }
                    if self.mb0 != 0 {
                        return Ok(self.mb0);
                    }
                    if !self.fecs_running || self.never_ready || self.ready_done {
                        return Ok(0);
                    }
                    if self.ready_polls > 0 {
                        self.ready_polls -= 1;
                        Ok(0)
                    } else {
                        self.ready_done = true;
                        self.mb0 = 1;
                        Ok(1)
                    }
                }
                _ => Ok(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if let Some((reg, rem)) = self.fail_write_once {
                if reg == offset {
                    if rem == 0 {
                        self.fail_write_once = None;
                        return Err(NvStatus::NOT_SUPPORTED);
                    }
                    self.fail_write_once = Some((reg, rem - 1));
                }
            }
            let is_gr_falcon = (0x0040_9000..0x0040_a000).contains(&offset)
                || (0x0041_a000..0x0041_b000).contains(&offset);
            if is_gr_falcon && (self.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH) == 0 {
                return Ok(());
            }
            match offset {
                pre_gsp_boot::NV_PMC_ENABLE => {
                    let was_on = (self.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH) != 0;
                    let mut effective = value;
                    if self.ignore_pgraph_disable {
                        effective |= self.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH;
                    }
                    if self.ignore_pgraph_reenable && !was_on {
                        effective &= !pre_gsp_boot::NV_PMC_ENABLE_PGRAPH;
                    }
                    let now_on = (effective & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH) != 0;
                    self.pmc = effective;
                    if was_on && !now_on {
                        self.pgraph_was_cleared = true;
                        self.fecs_running = false;
                        self.gpccs_running = false;
                        self.fecs_dmem.clear();
                        self.fecs_imem.clear();
                        self.gpccs_dmem.clear();
                        self.gpccs_imem.clear();
                        self.mb0 = 0;
                        self.ready_done = false;
                        self.pending_answer = None;
                        if self.fecs_scrub_polls == 0 {
                            self.fecs_scrub_polls = 1;
                        }
                        if self.gpccs_scrub_polls == 0 {
                            self.gpccs_scrub_polls = 1;
                        }
                    } else if !was_on && now_on && self.pgraph_was_cleared {
                        self.pgraph_was_cleared = false;
                        self.pgraph_reset_pulses += 1;
                    }
                }
                0x0040_9048 => self.fecs_itfen = value,
                0x0041_a048 => self.gpccs_itfen = value,
                0x0040_9014 => self.fecs_irqmclr |= value,
                0x0041_a014 => self.gpccs_irqmclr |= value,
                0x0040_91c0 => {
                    if value == pre_gsp_boot::FALCON_MEMC_AINCW {
                        self.fecs_dmem.clear();
                    } else if value == pre_gsp_boot::FALCON_MEMC_AINCR {
                        self.fecs_dmem_rd = 0;
                    }
                }
                0x0040_91c4 => self.fecs_dmem.push(value),
                0x0040_9180 => {
                    if value == pre_gsp_boot::FALCON_MEMC_AINCW {
                        self.fecs_imem.clear();
                        self.fecs_tags.clear();
                    } else if value == pre_gsp_boot::FALCON_MEMC_AINCR {
                        self.fecs_imem_rd = 0;
                    }
                }
                0x0040_9188 => self.fecs_tags.push(value),
                0x0040_9184 => self.fecs_imem.push(value),
                0x0041_a1c0 => {
                    if value == pre_gsp_boot::FALCON_MEMC_AINCW {
                        self.gpccs_dmem.clear();
                    } else if value == pre_gsp_boot::FALCON_MEMC_AINCR {
                        self.gpccs_dmem_rd = 0;
                    }
                }
                0x0041_a1c4 => self.gpccs_dmem.push(value),
                0x0041_a180 => {
                    if value == pre_gsp_boot::FALCON_MEMC_AINCW {
                        self.gpccs_imem.clear();
                        self.gpccs_tags.clear();
                    } else if value == pre_gsp_boot::FALCON_MEMC_AINCR {
                        self.gpccs_imem_rd = 0;
                    }
                }
                0x0041_a188 => self.gpccs_tags.push(value),
                0x0041_a184 => self.gpccs_imem.push(value),
                0x0041_a100 | 0x0041_a130 => {
                    self.started.push((offset, value));
                    if (value & pre_gsp_boot::FALCON_CPUCTL_STARTCPU) != 0 {
                        self.gpccs_running = true;
                    }
                }
                0x0040_9100 | 0x0040_9130 => {
                    self.started.push((offset, value));
                    if (value & pre_gsp_boot::FALCON_CPUCTL_STARTCPU) != 0 {
                        self.fecs_running = true;
                    }
                }
                pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0 => {
                    if value == 0 {
                        if let Some(left) = self.drop_mb0_clear {
                            self.drop_mb0_clear = left.checked_sub(1);
                            if left == 0 {
                                return Ok(());
                            }
                        }
                    }
                    self.mb0 = value;
                }
                pre_gsp_boot::NV_PGRAPH_PRI_FECS_METHOD_DATA => self.method_data = value,
                pre_gsp_boot::NV_PGRAPH_PRI_FECS_METHOD_PUSH => {
                    self.queries.push((value, self.method_data));
                    if !self.fecs_running || self.query_timeout {
                        self.mb0 = 0;
                    } else if value != pre_gsp_boot::FECS_METHOD_WATCHDOG {
                        let answer = match value {
                            pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE => {
                                if self.invalid_main_ctx {
                                    0x100
                                } else {
                                    0x1_a900
                                }
                            }
                            pre_gsp_boot::FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE => 0x0_9600,
                            pre_gsp_boot::FECS_METHOD_DISCOVER_PM_IMAGE_SIZE => 0x0_4000,
                            _ => 0,
                        };
                        if self.answer_delay == 0 {
                            self.mb0 = answer;
                        } else {
                            self.pending_answer = Some((answer, self.answer_delay));
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn gm107_fecs_extract_images_parses_regions_and_rejects_invalid() {
        let blob = build_synthetic_netlist(&[
            (0, &[1, 2, 3, 4]),
            (1, &[5, 6, 7, 8, 9]),
            (2, &[10, 11, 12, 13]),
            (3, &[14, 15, 16, 17]),
        ]);
        let imgs = pre_gsp_boot::extract_gm107_fecs_images(&blob).expect("valid 4-region netlist");
        assert_eq!(imgs.fecs_dmem, &[1, 2, 3, 4]);
        assert_eq!(imgs.fecs_imem, &[5, 6, 7, 8, 9]);
        assert_eq!(imgs.gpccs_dmem, &[10, 11, 12, 13]);
        assert_eq!(imgs.gpccs_imem, &[14, 15, 16, 17]);

        let missing = build_synthetic_netlist(&[(0, &[1, 2, 3, 4]), (1, &[5, 6, 7, 8])]);
        assert_eq!(
            pre_gsp_boot::extract_gm107_fecs_images(&missing),
            Err(pre_gsp_boot::Gm107FecsError::NetlistInvalid)
        );
        let empty_region = build_synthetic_netlist(&[
            (0, &[]),
            (1, &[5, 6, 7, 8]),
            (2, &[1, 2, 3, 4]),
            (3, &[9, 10, 11, 12]),
        ]);
        assert_eq!(
            pre_gsp_boot::extract_gm107_fecs_images(&empty_region),
            Err(pre_gsp_boot::Gm107FecsError::NetlistInvalid)
        );
    }

    #[test]
    fn gm107_fecs_boot_rejects_non_gm107_without_mmio() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };
        for chip in [
            chip::ChipId::Gm108,
            chip::ChipId::Gm200,
            chip::ChipId::Gp100,
            chip::ChipId::Gp104,
        ] {
            let mut io = MockGm107FecsBar0::new();
            io.force_bus_lost_on = Some(pre_gsp_boot::NV_PMC_ENABLE);
            let mut waited = 0u32;
            assert_eq!(
                pre_gsp_boot::boot_gm107_fecs_gpccs(chip, &imgs, &mut io, &mut |us| waited += us),
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::UnsupportedChip,
                    recovered: false,
                })
            );
            assert_eq!(waited, 0);
            assert!(io.started.is_empty());
        }
    }

    #[test]
    fn gm107_fecs_boot_loads_verifies_starts_and_queries_sizes() {
        // 5-byte IMEM exercises trailing partial word zero-fill and 64-word tag padding.
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[0x11, 0x22, 0x33, 0x44, 0x55],
            fecs_imem: &[0xaa, 0xbb, 0xcc, 0xdd, 0xee],
            gpccs_dmem: &[0x01, 0x02, 0x03, 0x04],
            gpccs_imem: &[0x10; 260], // > 256 bytes -> 2 IMEM tags (0 and 1), 128 words padded
        };
        let mut io = MockGm107FecsBar0::new();
        let mut waited = 0u32;
        let sizes =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |us| {
                waited += us
            })
            .expect("GM107 FECS/GPCCS boot succeeds");
        assert_eq!(
            sizes,
            pre_gsp_boot::Gm107FecsSizes {
                main_ctx: 0x1_a900,
                zcull_ctx: 0x0_9600,
                pm_ctx: 0x0_4000,
            }
        );
        assert_eq!(io.fecs_dmem, std::vec![0x4433_2211, 0x0000_0055]);
        assert_eq!(io.fecs_imem.len(), 64);
        assert_eq!(io.fecs_imem[0], 0xddcc_bbaa);
        assert_eq!(io.fecs_imem[1], 0x0000_00ee);
        assert_eq!(io.fecs_tags, std::vec![0]);
        assert_eq!(io.gpccs_imem.len(), 128);
        assert_eq!(io.gpccs_tags, std::vec![0, 1]);
        // GPCCS starts first (via CPUCTL_ALIAS since ALIAS_EN is set), then FECS via CPUCTL.
        assert_eq!(io.started, std::vec![(0x0041_a130, 2), (0x0040_9100, 2)]);
        assert_eq!(
            io.queries,
            std::vec![
                (
                    pre_gsp_boot::FECS_METHOD_WATCHDOG,
                    pre_gsp_boot::FECS_WATCHDOG_TIMEOUT
                ),
                (pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE, 0),
                (pre_gsp_boot::FECS_METHOD_DISCOVER_ZCULL_IMAGE_SIZE, 0),
                (pre_gsp_boot::FECS_METHOD_DISCOVER_PM_IMAGE_SIZE, 0),
            ]
        );
        assert!(waited > 0);
    }

    #[test]
    fn gm107_fecs_boot_fails_closed_on_bus_loss_timeout_and_mismatch() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };

        let mut io_bus = MockGm107FecsBar0::new();
        io_bus.force_bus_lost_on = Some(pre_gsp_boot::NV_PMC_ENABLE);
        let res_bus = pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_bus,
            &mut |_| {},
        );
        assert_eq!(
            res_bus,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::BusLost,
                recovered: false,
            })
        );
        assert_eq!(
            step4_outcome(res_bus),
            Err(pre_gsp_boot::Gm107FecsError::BusLost)
        );

        let mut io_scrub = MockGm107FecsBar0::new();
        io_scrub.never_scrub = true;
        let res_scrub = pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_scrub,
            &mut |_| {},
        );
        assert_eq!(
            res_scrub,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ScrubTimeout,
                recovered: false,
            })
        );
        assert_eq!(
            step4_outcome(res_scrub),
            Err(pre_gsp_boot::Gm107FecsError::ScrubTimeout)
        );

        let mut io_mismatch = MockGm107FecsBar0::new();
        io_mismatch.corrupt_fecs_imem_word0 = true;
        let res_mismatch = pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_mismatch,
            &mut |_| {},
        );
        assert_eq!(
            res_mismatch,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::VerifyMismatch,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res_mismatch), Ok(None));
        assert!(
            io_mismatch.started.is_empty(),
            "must not start falcons after readback mismatch"
        );

        let mut io_ready = MockGm107FecsBar0::new();
        io_ready.never_ready = true;
        let res_ready = pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_ready,
            &mut |_| {},
        );
        assert_eq!(
            res_ready,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res_ready), Ok(None));
    }

    /// Step 4's outcome of `result`. Checks on the way that `report` hears of a failure exactly
    /// when the reset or the cleanup could not confirm a quiet GR.
    fn step4_outcome(
        result: Result<pre_gsp_boot::Gm107FecsSizes, pre_gsp_boot::Gm107FecsFailure>,
    ) -> Result<Option<u64>, pre_gsp_boot::Gm107FecsError> {
        let mut reported = None;
        let outcome = pre_gsp_boot::gm107_netlist_step4_outcome(result, |err| reported = Some(err));
        let unconfirmed = result.err().filter(|f| !f.recovered).map(|f| f.error);
        assert_eq!((reported, outcome.err()), (unconfirmed, unconfirmed));
        outcome
    }

    /// The legacy step-4 size query, as the caller runs it after a recovered failure.
    fn run_fallback(io: &mut MockGm107FecsBar0) -> Result<u32, pre_gsp_boot::ExecError<NvStatus>> {
        use crate::gpu::registers::RegisterIo;
        pre_gsp_boot::exec_mmio_ops(
            |op| match op {
                MmioOp::Read32 { reg } => io.read32(reg),
                MmioOp::Write32 { reg, val } => io.write32(reg, val).map(|()| 0),
                MmioOp::Poll32 { reg, .. } => io.read32(reg),
            },
            &pre_gsp_boot::fecs_method_push_mmio(pre_gsp_boot::FECS_METHOD_DISCOVER_IMAGE_SIZE, 0),
            || {},
        )
    }

    #[test]
    fn gm107_fecs_boot_error_paths_restore_quiescent_gr_state() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };

        // 1. Failure between PGRAPH disable and re-enable (post-disable PMC read fails once).
        let mut io = MockGm107FecsBar0::new();
        io.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 1));
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_ne!(
            io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH,
            0,
            "PGRAPH must not be left disabled after post-disable read error"
        );
        assert!(!io.fecs_running && !io.gpccs_running);
        assert_eq!(io.fecs_scrub_polls, 0);
        assert_eq!(io.gpccs_scrub_polls, 0);
        assert_eq!(io.mb0, 0);
        assert_eq!(
            run_fallback(&mut io),
            Ok(0),
            "fallback step-4 query must read clean halted 0, not PRI error"
        );

        // 2. Failure on PGRAPH re-enable write (second PMC write fails once).
        let mut io = MockGm107FecsBar0::new();
        io.fail_write_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 1));
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_ne!(
            io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH,
            0,
            "PGRAPH must be re-enabled after transient re-enable write failure"
        );
        assert!(!io.fecs_running && !io.gpccs_running);
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 3. Failure during upload verification (VerifyMismatch): quiesce + reset pulse wipes partial upload.
        let mut io = MockGm107FecsBar0::new();
        io.corrupt_fecs_imem_word0 = true;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::VerifyMismatch,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(io.pgraph_reset_pulses, 2);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert_eq!(io.fecs_itfen & 3, 0);
        assert_eq!(io.gpccs_itfen & 3, 0);
        assert_eq!(io.fecs_irqmclr, 0xffff_ffff);
        assert_eq!(io.gpccs_irqmclr, 0xffff_ffff);
        assert!(io.fecs_imem.is_empty() && io.gpccs_imem.is_empty());
        assert!(!io.fecs_running && !io.gpccs_running);
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 4. Partially started pair: GPCCS started, then FECS CPUCTL read fails.
        let mut io = MockGm107FecsBar0::new();
        io.fail_read_once = Some((
            pre_gsp_boot::FECS_FALCON_BASE + pre_gsp_boot::FALCON_CPUCTL,
            0,
        ));
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(io.started, std::vec![(0x0041_a130, 2)]);
        assert_eq!(io.pgraph_reset_pulses, 2);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert!(!io.gpccs_running, "cleanup must halt started GPCCS");
        assert!(!io.fecs_running);
        assert_eq!(io.fecs_itfen & 3, 0);
        assert_eq!(io.gpccs_itfen & 3, 0);
        assert_eq!(io.fecs_irqmclr, 0xffff_ffff);
        assert_eq!(io.gpccs_irqmclr, 0xffff_ffff);
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 5. Ready timeout after both Falcons started: cleanup stops both Falcons and clears mailbox.
        let mut io = MockGm107FecsBar0::new();
        io.never_ready = true;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(io.started.len(), 2);
        assert_eq!(io.pgraph_reset_pulses, 2);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert!(!io.gpccs_running && !io.fecs_running);
        assert_eq!(io.mb0, 0);
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 6. Size query failure (InvalidSize and QueryTimeout): cleanup stops both Falcons and clears stale mailbox.
        let mut io = MockGm107FecsBar0::new();
        io.invalid_main_ctx = true;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::InvalidSize,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(io.pgraph_reset_pulses, 2);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert!(!io.gpccs_running && !io.fecs_running);
        assert_eq!(io.mb0, 0);
        assert_eq!(run_fallback(&mut io), Ok(0));

        let mut io = MockGm107FecsBar0::new();
        io.query_timeout = true;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::QueryTimeout,
                recovered: true,
            })
        );
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(io.pgraph_reset_pulses, 2);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert!(!io.gpccs_running && !io.fecs_running);
        assert_eq!(io.mb0, 0);
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 7. Scrub timeout: keeps PGRAPH enabled, quiesces Falcons, does not double the 2 s busy-wait,
        //    and reports `recovered: false` so step 4 preserves the error.
        let mut io = MockGm107FecsBar0::new();
        io.never_scrub = true;
        let mut waited = 0u32;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |us| {
                waited = waited.saturating_add(us);
            });
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ScrubTimeout,
                recovered: false,
            })
        );
        assert_eq!(
            step4_outcome(res),
            Err(pre_gsp_boot::Gm107FecsError::ScrubTimeout)
        );
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        assert_eq!(io.fecs_itfen & 3, 0);
        assert_eq!(io.gpccs_itfen & 3, 0);
        assert_eq!(io.fecs_irqmclr, 0xffff_ffff);
        assert_eq!(io.gpccs_irqmclr, 0xffff_ffff);
        assert_eq!(io.mb0, 0);
        assert!(
            waited <= pre_gsp_boot::GM107_FECS_POLL_TIMEOUT_US + 20_000,
            "scrub timeout cleanup must not add another full 2s busy-wait (waited {waited} us)"
        );

        // 8. One-shot read failure on `pulse_reset`'s post-clear NV_PMC_ENABLE flush read
        //    (read index 4: 0..2 in reset_gm107_gr_and_wait_scrub, 3 entry, 4 flush read):
        //    must still re-enable PGRAPH from the prior `pmc`, scrub, clear mailbox, and recover.
        let mut io = MockGm107FecsBar0::new();
        io.never_ready = true;
        io.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 4));
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                recovered: true,
            })
        );
        assert_ne!(
            io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH,
            0,
            "pulse_reset flush-read failure must not leave PGRAPH disabled"
        );
        assert!(!io.gpccs_running && !io.fecs_running);
        assert_eq!(io.mb0, 0);
        assert_eq!(step4_outcome(res), Ok(None));
        assert_eq!(run_fallback(&mut io), Ok(0));

        // 9. Unconfirmed recovery (every confirmation read from index 5 on, after the pulse_reset
        //    re-enable, fails): step 4 must preserve the original error instead of falling through.
        let mut io = MockGm107FecsBar0::new();
        io.never_ready = true;
        io.fail_read_n = Some((
            pre_gsp_boot::NV_PMC_ENABLE,
            5,
            pre_gsp_boot::GM107_PGRAPH_RESTORE_ATTEMPTS,
        ));
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                recovered: false,
            })
        );
        assert_eq!(
            step4_outcome(res),
            Err(pre_gsp_boot::Gm107FecsError::ReadyTimeout)
        );

        // 10. Mailbox 0 reads as a PRI error throughout while writes succeed: its clear can't be
        //     confirmed, so cleanup must not report recovery.
        let mut io = MockGm107FecsBar0::new();
        io.force_bus_lost_on = Some(pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0);
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::BusLost,
                recovered: false,
            })
        );
        assert_eq!(
            step4_outcome(res),
            Err(pre_gsp_boot::Gm107FecsError::BusLost)
        );
        assert!(!io.gpccs_running && !io.fecs_running);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);

        // 11. Cleanup's own re-enable fails once, as a write (index 3: 0..1 in the reset, 2 the
        //     cleanup clear) or as its readback (index 5): the retry restores PGRAPH and recovers.
        for write in [true, false] {
            let mut io = MockGm107FecsBar0::new();
            io.never_ready = true;
            if write {
                io.fail_write_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 3));
            } else {
                io.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 5));
            }
            let res = pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(
                res,
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                    recovered: true,
                }),
                "write={write}"
            );
            assert!(io.fail_write_once.is_none() && io.fail_read_once.is_none());
            assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
            assert!(!io.gpccs_running && !io.fecs_running);
            assert_eq!(run_fallback(&mut io), Ok(0));
        }
    }

    #[test]
    fn gm107_fecs_boot_rejects_a_mailbox_that_was_not_cleared() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };
        let not_cleared = Err(pre_gsp_boot::Gm107FecsFailure {
            error: pre_gsp_boot::Gm107FecsError::MailboxNotCleared,
            recovered: true,
        });

        // FECS answers late, so the mailbox holds its old value for a few reads after each push.
        // With every clear taking effect the sizes are right.
        let mut io = MockGm107FecsBar0::new();
        io.answer_delay = 3;
        assert_eq!(
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {}),
            Ok(pre_gsp_boot::Gm107FecsSizes {
                main_ctx: 0x1_a900,
                zcull_ctx: 0x0_9600,
                pm_ctx: 0x0_4000,
            })
        );

        // One clear is dropped while the mailbox holds something: the ready flag (1, before the
        // watchdog method), the main size (3, before the ZCULL query) or the ZCULL size (4, before
        // the PM query). The method must not be pushed, or the old value passes for its answer.
        // Clear 0 is the one before the start (below); at clear 2 the mailbox is already empty.
        for (clear, pushed) in [(1, 0), (3, 2), (4, 3)] {
            let mut io = MockGm107FecsBar0::new();
            io.answer_delay = 3;
            io.drop_mb0_clear = Some(clear);
            let res = pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(res, not_cleared, "clear {clear}");
            assert!(io.drop_mb0_clear.is_none());
            assert_eq!(io.queries.len(), pushed, "clear {clear}");
            assert!(!io.gpccs_running && !io.fecs_running);
            assert_eq!(io.mb0, 0);
        }

        // An old ready flag survives the clear before the start: neither Falcon is started, or the
        // flag would pass for FECS being ready.
        let mut io = MockGm107FecsBar0::new();
        io.mb0 = 1;
        io.drop_mb0_clear = Some(0);
        let res = pre_gsp_boot::load_and_start_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io,
            &mut |_| {},
        );
        assert_eq!(res, not_cleared);
        assert!(io.started.is_empty());
        assert!(io.queries.is_empty());
    }

    #[test]
    fn gm107_fecs_load_empty_image_reports_unrecovered() {
        let base = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };
        for empty in [
            pre_gsp_boot::Gm107FecsImages {
                fecs_dmem: &[],
                ..base
            },
            pre_gsp_boot::Gm107FecsImages {
                fecs_imem: &[],
                ..base
            },
            pre_gsp_boot::Gm107FecsImages {
                gpccs_dmem: &[],
                ..base
            },
            pre_gsp_boot::Gm107FecsImages {
                gpccs_imem: &[],
                ..base
            },
        ] {
            let mut io = MockGm107FecsBar0::new();
            let res = pre_gsp_boot::load_and_start_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &empty,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(
                res,
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::NetlistInvalid,
                    recovered: false,
                })
            );
            assert_eq!(
                step4_outcome(res),
                Err(pre_gsp_boot::Gm107FecsError::NetlistInvalid)
            );
        }
    }

    #[test]
    fn gm107_fecs_reset_checks_pgraph_disable_and_reenable() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };

        // Initial reset ignores PGRAPH clear -> fail closed with zero uploads or starts.
        let mut io = MockGm107FecsBar0::new();
        io.ignore_pgraph_disable = true;
        let res =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io, &mut |_| {});
        assert_eq!(
            res,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ResetFailed,
                recovered: false,
            })
        );
        assert!(io.fecs_dmem.is_empty() && io.fecs_imem.is_empty());
        assert!(io.gpccs_dmem.is_empty() && io.gpccs_imem.is_empty());
        assert!(io.started.is_empty());

        // Initial reset ignores PGRAPH re-enable -> fail closed as ResetFailed, recovered: false.
        let mut io2 = MockGm107FecsBar0::new();
        io2.ignore_pgraph_reenable = true;
        let res2 =
            pre_gsp_boot::boot_gm107_fecs_gpccs(chip::ChipId::Gm107, &imgs, &mut io2, &mut |_| {});
        assert_eq!(
            res2,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ResetFailed,
                recovered: false,
            })
        );
        assert!(io2.started.is_empty());

        // Cleanup pulse_reset ignores PGRAPH clear -> recovered: false.
        let mut io3 = MockGm107FecsBar0::new();
        io3.never_ready = true;
        assert!(pre_gsp_boot::reset_gm107_gr_and_wait_scrub(
            chip::ChipId::Gm107,
            &mut io3,
            &mut |_| {},
        )
        .is_ok());
        io3.ignore_pgraph_disable = true;
        let res3 = pre_gsp_boot::load_and_start_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io3,
            &mut |_| {},
        );
        assert_eq!(
            res3,
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::ReadyTimeout,
                recovered: false,
            })
        );
    }

    #[test]
    fn gm107_fecs_reset_unconfirmed_clear_is_not_recovered_without_a_reset() {
        // (clear ignored, expected `recovered`): the flush read after the first PGRAPH clear
        // fails once, so only cleanup can tell whether the Falcons were stopped.
        for (ignored, recovered) in [(true, false), (false, true)] {
            let mut io = MockGm107FecsBar0::new();
            // Falcons left running by an earlier start: scrubbed long ago.
            io.fecs_running = true;
            io.gpccs_running = true;
            io.fecs_scrub_polls = 0;
            io.gpccs_scrub_polls = 0;
            io.ignore_pgraph_disable = ignored;
            io.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 1));
            let res = pre_gsp_boot::reset_gm107_gr_and_wait_scrub(
                chip::ChipId::Gm107,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(
                res,
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                    recovered,
                }),
                "ignored={ignored}"
            );
            assert_eq!(io.fecs_running || io.gpccs_running, ignored);
            assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        }
    }

    #[test]
    fn gm107_fecs_reset_turns_pgraph_back_on_when_cleanup_cannot_read_pmc() {
        // Reads of NV_PMC_ENABLE: 0 is the entry read, 1 the flush after the clear, 2 and 3 cleanup's
        // own, 4..=6 the restore's readbacks. From the flush on, `failed` of them fail.
        for failed in [3, 6] {
            let mut io = MockGm107FecsBar0::new();
            io.fail_read_n = Some((pre_gsp_boot::NV_PMC_ENABLE, 1, failed));
            let before = io.pmc;
            let res = pre_gsp_boot::reset_gm107_gr_and_wait_scrub(
                chip::ChipId::Gm107,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(
                res,
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                    recovered: false,
                }),
                "failed={failed}"
            );
            assert!(io.fail_read_n.is_none());
            assert_eq!(io.pmc, before, "failed={failed}: PGRAPH left off");
        }

        // Cleanup's first read fails and its second works: it goes on and confirms the recovery.
        let mut io = MockGm107FecsBar0::new();
        io.fail_read_n = Some((pre_gsp_boot::NV_PMC_ENABLE, 1, 2));
        let before = io.pmc;
        assert_eq!(
            pre_gsp_boot::reset_gm107_gr_and_wait_scrub(chip::ChipId::Gm107, &mut io, &mut |_| {}),
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::Register(NvStatus::NOT_SUPPORTED),
                recovered: true,
            })
        );
        assert_eq!(io.pmc, before);
    }

    #[test]
    fn gm107_valid_legacy_fecs_ctx_size_rejects_all_bad_words() {
        for bad in [
            0u32,
            0xfff,
            0xbad0_0000,
            0xbad0_1234,
            0xbadf_0000,
            0xbadf_5040,
            u32::MAX,
        ] {
            assert!(
                !pre_gsp_boot::valid_legacy_fecs_ctx_size(bad),
                "0x{bad:08x} must be rejected"
            );
            assert_eq!(
                pre_gsp_boot::discover_fecs_ctx_size(|_| Ok::<u32, i32>(bad)),
                Ok(0x18_0000),
                "discover_fecs_ctx_size must reject 0x{bad:08x}"
            );
        }
        for good in [0x1000u32, 0x18700, 0x1a900] {
            assert!(
                pre_gsp_boot::valid_legacy_fecs_ctx_size(good),
                "0x{good:08x} must be accepted"
            );
            assert_eq!(
                pre_gsp_boot::discover_fecs_ctx_size(|_| Ok::<u32, i32>(good)),
                Ok(u64::from(good)),
                "discover_fecs_ctx_size must accept 0x{good:08x}"
            );
        }
    }

    #[test]
    fn gm107_fecs_checks_hwcfg_capacity_before_upload() {
        let ok_small = &[1u8; 4];
        // FECS live HWCFG: IMEM 24576 B (96 blk), DMEM 4096 B (16 blk).
        // Exact IMEM capacity succeeds (positive control).
        let exact_fecs_imem = std::vec![0xabu8; 24576];
        let imgs_exact = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: ok_small,
            fecs_imem: &exact_fecs_imem,
            gpccs_dmem: ok_small,
            gpccs_imem: ok_small,
        };
        let mut io_ok = MockGm107FecsBar0::new();
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs_exact,
            &mut io_ok,
            &mut |_| {},
        )
        .is_ok());

        // IMEM 24577 B pads to 24832 B > 24576 B -> rejected before upload.
        let over_fecs_imem = std::vec![0xabu8; 24577];
        // GPCCS DMEM 3073 B pads to 3076 B > 3072 B -> rejected before upload.
        let over_gpccs_dmem = std::vec![0xcdu8; 3073];
        // GPCCS IMEM 14337 B pads to 14592 B > 14336 B -> rejected before upload.
        let over_gpccs_imem = std::vec![0xefu8; 14337];
        let over_fecs_dmem = std::vec![0x11u8; 4097];
        for (label, imgs) in [
            (
                "fecs_imem",
                pre_gsp_boot::Gm107FecsImages {
                    fecs_imem: &over_fecs_imem,
                    ..imgs_exact
                },
            ),
            (
                "fecs_dmem",
                pre_gsp_boot::Gm107FecsImages {
                    fecs_dmem: &over_fecs_dmem,
                    ..imgs_exact
                },
            ),
            (
                "gpccs_imem",
                pre_gsp_boot::Gm107FecsImages {
                    gpccs_imem: &over_gpccs_imem,
                    ..imgs_exact
                },
            ),
            (
                "gpccs_dmem",
                pre_gsp_boot::Gm107FecsImages {
                    gpccs_dmem: &over_gpccs_dmem,
                    ..imgs_exact
                },
            ),
        ] {
            let mut io = MockGm107FecsBar0::new();
            let res = pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs,
                &mut io,
                &mut |_| {},
            );
            assert_eq!(
                res,
                Err(pre_gsp_boot::Gm107FecsFailure {
                    error: pre_gsp_boot::Gm107FecsError::NetlistInvalid,
                    recovered: true,
                }),
                "{label} overflow must fail before upload"
            );
            assert!(
                io.fecs_dmem.is_empty() && io.fecs_imem.is_empty(),
                "{label}"
            );
            assert!(
                io.gpccs_dmem.is_empty() && io.gpccs_imem.is_empty(),
                "{label}"
            );
            assert!(io.started.is_empty(), "{label}");
        }

        // Zero HWCFG rejected.
        let mut io_zero = MockGm107FecsBar0::new();
        io_zero.fecs_hwcfg = 0;
        assert_eq!(
            pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs_exact,
                &mut io_zero,
                &mut |_| {}
            )
            .unwrap_err()
            .error,
            pre_gsp_boot::Gm107FecsError::NetlistInvalid
        );
        assert!(io_zero.started.is_empty());

        // Single-register BusLost reading HWCFG fails before upload and reports recovered: true
        // once cleanup confirms BAR0, PGRAPH, scrub, and mailbox 0 are quiescent.
        let mut io_bus = MockGm107FecsBar0::new();
        io_bus.force_bus_lost_on =
            Some(pre_gsp_boot::FECS_FALCON_BASE + pre_gsp_boot::FALCON_HWCFG);
        assert_eq!(
            pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs_exact,
                &mut io_bus,
                &mut |_| {}
            ),
            Err(pre_gsp_boot::Gm107FecsFailure {
                error: pre_gsp_boot::Gm107FecsError::BusLost,
                recovered: true,
            })
        );
        assert!(io_bus.fecs_imem.is_empty() && io_bus.started.is_empty());
    }

    #[test]
    fn gm107_fecs_unload_halts_falcons_and_clears_firmware() {
        let imgs = pre_gsp_boot::Gm107FecsImages {
            fecs_dmem: &[1, 2, 3, 4],
            fecs_imem: &[5, 6, 7, 8],
            gpccs_dmem: &[9, 10, 11, 12],
            gpccs_imem: &[13, 14, 15, 16],
        };
        let mut io = MockGm107FecsBar0::new();
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io,
            &mut |_| {},
        )
        .is_ok());
        assert!(io.fecs_running && io.gpccs_running);
        assert!(!io.fecs_imem.is_empty() && !io.gpccs_imem.is_empty());
        assert_ne!(io.mb0, 0);

        // Non-GM107 chip refused without touching hardware.
        assert!(!pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm200,
            &mut io,
            &mut |_| {},
        ));
        assert!(io.fecs_running && io.gpccs_running);

        // Unload quiesces, pulses PGRAPH reset, scrubs, and clears mailbox.
        assert!(pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &mut io,
            &mut |_| {},
        ));
        assert!(!io.fecs_running && !io.gpccs_running);
        assert!(io.fecs_dmem.is_empty() && io.fecs_imem.is_empty());
        assert!(io.gpccs_dmem.is_empty() && io.gpccs_imem.is_empty());
        assert_eq!(io.fecs_itfen & 3, 0);
        assert_eq!(io.gpccs_itfen & 3, 0);
        assert_eq!(io.fecs_irqmclr, 0xffff_ffff);
        assert_eq!(io.gpccs_irqmclr, 0xffff_ffff);
        assert_eq!(io.mb0, 0);
        assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);

        // A later legacy fallback discovery reads halted 0 rather than the prior pack's firmware.
        assert_eq!(run_fallback(&mut io), Ok(0));

        // So does a later start on the same GPU: nothing of the first one is left to answer it.
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io,
            &mut |_| {},
        )
        .is_ok());

        // The PGRAPH clear is ignored and the flush read (index 1, after the entry read) fails
        // once: the retry sees bit 12 still set, so unload must not report the Falcons stopped.
        // With the clear working, the same one-shot failure is confirmed by the retry.
        for (ignore_pgraph_disable, stopped) in [(true, false), (false, true)] {
            let mut io = MockGm107FecsBar0::new();
            assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs,
                &mut io,
                &mut |_| {},
            )
            .is_ok());
            io.ignore_pgraph_disable = ignore_pgraph_disable;
            io.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 1));
            assert_eq!(
                pre_gsp_boot::unload_gm107_fecs_gpccs(chip::ChipId::Gm107, &mut io, &mut |_| {}),
                stopped
            );
            assert_eq!(!io.fecs_running && !io.gpccs_running, stopped);
            assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        }

        // Both consecutive pulse_reset flush reads fail: PGRAPH must still be re-enabled from
        // the prior `pmc`, and unload must return false rather than reporting the Falcons stopped.
        for ignore_pgraph_disable in [true, false] {
            let mut io = MockGm107FecsBar0::new();
            assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &imgs,
                &mut io,
                &mut |_| {},
            )
            .is_ok());
            io.ignore_pgraph_disable = ignore_pgraph_disable;
            io.fail_read_n = Some((pre_gsp_boot::NV_PMC_ENABLE, 1, 2));
            assert!(!pre_gsp_boot::unload_gm107_fecs_gpccs(
                chip::ChipId::Gm107,
                &mut io,
                &mut |_| {},
            ));
            assert_eq!(io.fecs_running && io.gpccs_running, ignore_pgraph_disable);
            assert_ne!(io.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);
        }

        // The re-enable write (index 1, after the clear) fails once: unload retries it, so PGRAPH
        // is not left disabled and the Falcons are stopped.
        let mut io_retry = MockGm107FecsBar0::new();
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_retry,
            &mut |_| {},
        )
        .is_ok());
        io_retry.fail_write_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 1));
        assert!(pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &mut io_retry,
            &mut |_| {},
        ));
        assert!(io_retry.fail_write_once.is_none());
        assert!(!io_retry.fecs_running && !io_retry.gpccs_running);
        assert_ne!(io_retry.pmc & pre_gsp_boot::NV_PMC_ENABLE_PGRAPH, 0);

        // The first read of NV_PMC_ENABLE fails once: unload tries it again and stops the Falcons.
        let mut io_read = MockGm107FecsBar0::new();
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_read,
            &mut |_| {},
        )
        .is_ok());
        io_read.fail_read_once = Some((pre_gsp_boot::NV_PMC_ENABLE, 0));
        assert!(pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &mut io_read,
            &mut |_| {},
        ));
        assert!(io_read.fail_read_once.is_none());
        assert!(!io_read.fecs_running && !io_read.gpccs_running);

        // Mailbox 0 can't be read back after the unload: not reported as clean.
        let mut io_mb = MockGm107FecsBar0::new();
        assert!(pre_gsp_boot::boot_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &imgs,
            &mut io_mb,
            &mut |_| {},
        )
        .is_ok());
        io_mb.force_bus_lost_on = Some(pre_gsp_boot::NV_PGRAPH_PRI_FECS_CTXSW_MAILBOX0);
        assert!(!pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &mut io_mb,
            &mut |_| {},
        ));

        // BusLost during unload returns false.
        io.force_bus_lost_on = Some(pre_gsp_boot::NV_PMC_ENABLE);
        assert!(!pre_gsp_boot::unload_gm107_fecs_gpccs(
            chip::ChipId::Gm107,
            &mut io,
            &mut |_| {},
        ));
    }

    #[test]
    fn gm107_netlist_unload_runs_only_after_a_boot_and_reports_its_failure() {
        // (booted, engines retired, unload result, unload runs, reported)
        for (booted, retired, outcome, runs, reported) in [
            (false, true, Err(-5), false, None),
            (false, false, Err(-5), false, None),
            (
                true,
                false,
                Err(-5),
                false,
                Some(crate::rmapi::system::EBUSY),
            ),
            (true, true, Ok(()), true, None),
            (true, true, Err(-5), true, Some(-5)),
        ] {
            let (mut ran, mut seen) = (false, None);
            let got = pre_gsp_boot::unload_booted_gm107_netlist(
                booted,
                retired,
                || {
                    ran = true;
                    outcome
                },
                |err| seen = Some(err),
            );
            assert_eq!(ran, runs, "booted={booted} retired={retired}");
            assert_eq!(got, if runs { outcome } else { Ok(()) });
            assert_eq!(seen, reported);
        }
    }

    #[test]
    fn legacy_start_wires_gm107_netlist_fecs_boot() {
        let src = include_str!("../../kernel/adapter_start.rs");
        let start = src
            .find("fn boot_maxwell_pascal_pre_gsp_inner(")
            .expect("boot_maxwell_pascal_pre_gsp_inner present in adapter_start.rs");
        let body = &src[start..];
        assert!(
            body.contains("prepare_gm107_netlist"),
            "boot_maxwell_pascal_pre_gsp_inner must decode GM107 netlist in sleepable context"
        );
        assert!(
            body.contains("boot_gm107_netlist_fecs"),
            "boot_maxwell_pascal_pre_gsp_inner must boot GM107 FECS/GPCCS from netlist"
        );
        assert!(
            src.contains("gm107_netlist_step4_outcome"),
            "boot_gm107_netlist_fecs must map recoverable cleanup status to legacy step-4 fallback"
        );
        assert!(
            body.contains("discover_fecs_ctx_size"),
            "legacy step-4 fallback must use pre_gsp_boot::discover_fecs_ctx_size"
        );
        assert_eq!(
            body.matches("unload_gm107_netlist_fecs(").count(),
            2,
            "warm stop and activation failure must both unload GM107 netlist Falcons"
        );
        assert!(
            body.contains("failure.retirement.is_ok()") && body.contains("retired.is_ok()"),
            "each unload must be told whether its engines are known to have stopped"
        );
        assert!(
            src.contains("unload_booted_gm107_netlist(")
                && src.matches("NOTE_LEGACY_GR_UNLOAD_FAIL,").count() == 2,
            "a failed start and the unload both ways must log Falcons that may still be running"
        );
        assert!(
            src.contains("unload_gm107_fecs_gpccs"),
            "unload_gm107_netlist_fecs must call unload_gm107_fecs_gpccs"
        );
        let extractor = include_str!("../../../../tools/extract_gv100_firmware.py");
        assert!(
            extractor.contains("0x1147e08"),
            "extract_gv100_firmware.py must include GM107 GR netlist descriptor 0x1147e08 in gm20x.fw"
        );
    }
}
