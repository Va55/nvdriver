// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 (`chip HAL 0x1f`) `OBJMSENC` (`NVENC0`/`NVENC1`) non-light-secure Falcon
//! framebuffer DMA bootstrap, fuse presence, IRQ/notifier mapping, and `0xc2b7` lifecycle.
//!
//! Stock 580.178.04 `nv-kernel.o_binary` (`_nv006002rm`, HAL `0x1f`):
//! - `_nv046358rm` (`+0x2a8`): `NVENC0 = 0x1c8000 / 0x1c8800`, `NVENC1 = 0x1cc000 / 0x1cc800`.
//! - `_nv046276rm` (`+0x1c8`): `engdesc = 0xe97b_6c00 | instance`, `mc_idx = 0x26 + instance`.
//! - `_nv046387rm` (`+0x208`): `OBJFUSE+0x100(0xd68)` -> `_nv029044rm`/`_nv029047rm` (`0x2_1d68`);
//!   bit 0 clear -> `NVENC0` present (`0x100`), bit 1 clear -> `NVENC1` present (`0x800`).
//! - `_nv046422rm` (`+0x1f0`): `mc_idx == 0x26 + instance` -> RC error ID `0x2f` / `0x41`
//!   (`ROBUST_CHANNEL_MSENC{0,1}_ERROR`, passed to `_nv028741rm` `flcnService`).
//! - `_nv046424rm` (`+0x1f8`): clock-gating table `(instance + 0x72) << 14`.
//! - `_nv046407rm` (`+0x1e8`) -> `_nv028543rm`: `(IRQSTAT & IRQMASK) != 0`.
//! - `_nv046354rm`: class `0xc2b7` (`NVC2B7_VIDEO_ENCODER`), 12-byte alloc params (`instance` at `+8`).
//! - `_nv046443rm` (`+0x290`) & `_nv046446rm` (`+0x298`): StateLoad/StateUnload with fail-closed rollback.
use super::bar0_poll::{is_masked_pending, is_pri_fault_word, read32_checked};
use super::clock_gating::{
    self, ChipTable, Inputs as ClockGatingInputs, Services as ClockGatingServices,
};
use super::nvdec_hs_run as falcon;
use super::registers::RegisterIo;
use super::video_falcon::{
    service_host_interrupt, set_interface_enable, wait_for_halt as falcon_wait_for_halt,
    wait_idle as falcon_wait_idle, write_interface_enable, FalconInterruptOutcome,
};
use crate::le;
use crate::rmapi::status::{
    INSUFFICIENT_RESOURCES, INVALID_ARGUMENT, INVALID_CLASS, INVALID_STATE, NOT_SUPPORTED,
    OUT_OF_RANGE, STATE_IN_USE,
};
use nv_rs_abi::NvStatus;

/// Stock `_nv028446rm` (`DMATRFCMD_FULL` wait) timeout line passed to `_nv059506rm`.
pub const DMATRF_CHECK_LINE: u32 = 0x590;
/// GP104 `NVC2B7_VIDEO_ENCODER` class ID (`_nv046354rm`).
pub const GP104_NVENC_CLASS: u32 = 0xc2b7;
/// Base engine descriptor for `OBJMSENC` (`_nv046276rm`, `_nv046354rm`).
pub const GP104_NVENC_ENGDESC_BASE: u32 = 0xe97b_6c00;
/// Number of `OBJMSENC` instances on GP104 (`_nv046358rm`).
pub const GP104_NVENC_INSTANCE_COUNT: u32 = 2;
/// `NV_MSENC_ALLOCATION_PARAMETERS` byte length checked by `_nv046354rm`.
pub const GP104_NVENC_ALLOC_PARAM_BYTES: u32 = 0x0c;
/// `OBJFUSE+0x100(0xd68)` BAR0 address on GP104 (`_nv029044rm` -> `_nv029047rm`: `0x21000 + 0xd68`).
pub const GP104_NVENC_FUSE_REG: u32 = 0x0002_1d68;
/// Stock `_nv046387rm` bitmask bits for present `NVENC0` and `NVENC1`.
pub const GP104_NVENC0_PRESENT_BIT: u32 = 1 << 8;
pub const GP104_NVENC1_PRESENT_BIT: u32 = 1 << 11;
/// `MC_ENGINE_IDX_MSENC{0,1}` (`_nv046276rm`, `_nv046422rm`).
pub const GP104_NVENC0_MC_ENGINE_IDX: u16 = 0x26;
pub const GP104_NVENC1_MC_ENGINE_IDX: u16 = 0x27;
/// `ROBUST_CHANNEL_MSENC{0,1}_ERROR` (Xid 47 / Xid 65) passed to `_nv028741rm` by `_nv046422rm`.
/// Distinct from `cl2080_notification.h` non-stall notifier indices (`0x26` / `0x27`).
pub const GP104_NVENC0_RC_ERROR_ID: u32 = 0x2f;
pub const GP104_NVENC1_RC_ERROR_ID: u32 = 0x41;
/// BLCG/SLCG table identifiers `(instance + 0x72) << 14` (`_nv046424rm`).
pub const GP104_NVENC0_CG_TABLE: u32 = 0x1c_8000;
pub const GP104_NVENC1_CG_TABLE: u32 = 0x1c_c000;
pub use super::video_falcon::{
    FALCON_IRQDEST, FALCON_IRQMASK, FALCON_IRQSCLR, FALCON_IRQSTAT, FALCON_IRQ_ERROR_MASK,
    FALCON_IRQ_EXTERR, FALCON_IRQ_HALT, FALCON_IRQ_SWGEN0, FALCON_IRQ_SWGEN1,
};

/// Structured outcome of servicing one GP104 `OBJMSENC` interrupt (`_nv046422rm` -> `_nv028741rm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencInterruptOutcome {
    pub initial_pending: u32,
    pub acked: u32,
    pub rc_error: Option<u32>,
    pub swgen0: bool,
    pub swgen1: bool,
    pub remaining_pending: Option<u32>,
}

/// Error returned by [`EngineRegisters::service_interrupt`], retaining any side effects
/// already committed to hardware before the BAR0 failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencInterruptError {
    pub status: NvStatus,
    pub partial: NvencInterruptOutcome,
}

fn validate_dma_bounds(
    image_address: u64,
    segments: &ImageSegments,
    version: u8,
) -> Result<(), NvStatus> {
    if image_address == 0 || image_address & 0xfff != 0 {
        return Err(INVALID_ARGUMENT);
    }
    let dma_end = image_address
        .checked_add(u64::from(segments.max_dma_end))
        .ok_or(INVALID_ARGUMENT)?;
    let ceiling = if version > 0x5f {
        1u64 << 49
    } else {
        1u64 << 40
    };
    if dma_end > ceiling {
        return Err(INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes the GP104 `OBJMSENC` clock-gating table base `(instance + 0x72) << 14`
/// (`_nv046424rm`), returning `None` if adding `0x72` or shifting left by 14 bits would
/// overflow `u32` (stock divergence SD-5470).
const fn encode_clock_gating_table(instance: u32) -> Option<u32> {
    let Some(base) = instance.checked_add(0x72) else {
        return None;
    };
    if base >= (1 << 18) {
        return None;
    }
    Some(base << 14)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineRegisters {
    instance: u32,
    falcon: u32,
    dma_aperture: u32,
}

impl EngineRegisters {
    /// OBJMSENC interface +0x60 dispatches to `_nv046358rm`.
    pub const fn for_instance(instance: u32) -> Option<Self> {
        match instance {
            0 => Some(Self {
                instance: 0,
                falcon: 0x1c8000,
                dma_aperture: 0x1c8800,
            }),
            1 => Some(Self {
                instance: 1,
                falcon: 0x1cc000,
                dma_aperture: 0x1cc800,
            }),
            _ => None,
        }
    }

    pub const fn instance(self) -> u32 {
        self.instance
    }

    pub const fn falcon(self) -> u32 {
        self.falcon
    }

    pub const fn dma_aperture(self) -> u32 {
        self.dma_aperture
    }

    /// Engine descriptor `0xe97b_6c00 | instance` (`_nv046276rm`).
    pub const fn engine_desc(self) -> u32 {
        GP104_NVENC_ENGDESC_BASE | self.instance
    }

    /// `MC_ENGINE_IDX_MSENC{0,1}` (`0x26 + instance`, `_nv046276rm`).
    pub const fn mc_engine_idx(self) -> u16 {
        GP104_NVENC0_MC_ENGINE_IDX + self.instance as u16
    }

    /// `ROBUST_CHANNEL_MSENC{0,1}_ERROR` (`0x2f` / `0x41`, `_nv046422rm`).
    pub const fn rc_error_id(self) -> u32 {
        if self.instance == 0 {
            GP104_NVENC0_RC_ERROR_ID
        } else {
            GP104_NVENC1_RC_ERROR_ID
        }
    }

    /// Clock-gating table base `(instance + 0x72) << 14` (`_nv046424rm`).
    pub const fn clock_gating_table(self) -> u32 {
        match encode_clock_gating_table(self.instance) {
            Some(table) => table,
            None => unreachable!(),
        }
    }

    /// Loads BLCG then SLCG for this `OBJMSENC` instance (`_nv046424rm`) via `ChipTable::Gp104`.
    pub fn load_clock_gating<S: ClockGatingServices>(
        self,
        services: &mut S,
        inputs: ClockGatingInputs,
    ) -> Result<(), NvStatus> {
        load_clock_gating(services, inputs, self.instance)
    }
}

/// Loads BLCG then SLCG for GP104 `OBJMSENC` `instance` (`_nv046424rm` -> `_nv030976rm`,
/// `GPU+0x5c8` `_nv030977rm`) via `ChipTable::Gp104`, computing `table = (instance + 0x72) << 14`.
///
/// `NVENC0` (`0x1c_8000`) and `NVENC1` (`0x1c_c000`) apply their GP104 BLCG/SLCG tables; `NVENC2`
/// (`0x1d_0000`) is mapped in `_nv030518rm` but has no GP104 rows so both calls are no-ops.
///
/// Intentional divergences from stock `_nv046424rm` (stock divergence SD-5470):
/// - Instances that would overflow the `(instance + 0x72) << 14` table base encoding fail closed
///   with `INVALID_ARGUMENT` instead of wrapping to alias another engine's table.
/// - Both BLCG and SLCG are attempted (matching stock's call sequence), and the first error
///   (BLCG if it fails, otherwise SLCG) is propagated fail-closed instead of discarding both
///   return values (matching `nvdec_gp104::load_clock_gating`).
pub fn load_clock_gating<S: ClockGatingServices>(
    services: &mut S,
    inputs: ClockGatingInputs,
    instance: u32,
) -> Result<(), NvStatus> {
    let table = encode_clock_gating_table(instance).ok_or(INVALID_ARGUMENT)?;
    // Run SLCG even if BLCG fails so a BLCG error does not skip SLCG (stock divergence SD-5470).
    let blcg = clock_gating::load_blcg_for(services, ChipTable::Gp104, inputs, table);
    let slcg = clock_gating::load_slcg_for(services, ChipTable::Gp104, inputs, table);
    blcg.and(slcg)
}

/// Decoded GP104 `OBJMSENC` fuse presence (`_nv046387rm` on `0x2_1d68`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104NvencPresence {
    pub nvenc0: bool,
    pub nvenc1: bool,
    pub stock_mask: u32,
}

impl Gp104NvencPresence {
    /// Decodes `_nv046387rm` from the raw `0x2_1d68` fuse dword: bit 0 clear enables
    /// `NVENC0` (`0x100`), bit 1 clear enables `NVENC1` (`0x800`).
    pub const fn from_fuse_word(fuse: u32) -> Self {
        let nvenc0 = (fuse & 1) == 0;
        let nvenc1 = (fuse & 2) == 0;
        let mut stock_mask = 0;
        if nvenc0 {
            stock_mask |= GP104_NVENC0_PRESENT_BIT;
        }
        if nvenc1 {
            stock_mask |= GP104_NVENC1_PRESENT_BIT;
        }
        Self {
            nvenc0,
            nvenc1,
            stock_mask,
        }
    }

    pub const fn is_present(self, instance: u32) -> bool {
        match instance {
            0 => self.nvenc0,
            1 => self.nvenc1,
            _ => false,
        }
    }

    pub const fn any_present(self) -> bool {
        self.nvenc0 || self.nvenc1
    }
}

/// Reads GP104 fuse register `0x2_1d68` (`_nv046387rm` -> `_nv029044rm`/`_nv029047rm`),
/// failing closed on PRI error / bus-loss words.
pub fn probe_present_engines<S: RegisterIo>(io: &mut S) -> Result<Gp104NvencPresence, NvStatus> {
    let fuse = read32_checked(io, GP104_NVENC_FUSE_REG)?;
    Ok(Gp104NvencPresence::from_fuse_word(fuse))
}

/// Validates GP104 `0xc2b7` channel allocation parameters (`_nv046354rm`).
pub const fn resolve_class_engine_desc(
    class_id: u32,
    param_bytes: u32,
    instance: u32,
) -> Result<u32, NvStatus> {
    if param_bytes != GP104_NVENC_ALLOC_PARAM_BYTES {
        return Err(INVALID_ARGUMENT);
    }
    if class_id != GP104_NVENC_CLASS || instance >= GP104_NVENC_INSTANCE_COUNT {
        return Err(INVALID_CLASS);
    }
    Ok(GP104_NVENC_ENGDESC_BASE | instance)
}

/// Maps `(instance, mc_engine_idx)` to `ROBUST_CHANNEL_MSENC{0,1}_ERROR` (`_nv046422rm`).
pub const fn rc_error_for_mc_engine(instance: u32, mc_engine_idx: u16) -> Option<u32> {
    let Some(regs) = EngineRegisters::for_instance(instance) else {
        return None;
    };
    if mc_engine_idx == regs.mc_engine_idx() {
        Some(regs.rc_error_id())
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageSegments {
    code_offset: u32,
    code_bytes: u32,
    data_offset: u32,
    max_dma_end: u32,
}

impl ImageSegments {
    /// `_nv028533rm` supplies the 0, 1, 2 indices used in `_nv028400rm`.
    /// Validates 256-byte alignment, non-empty IMEM load, and that the fixed
    /// 256-byte DMEM bootstrap DMA (`DMATRFCMD = 0x6600`) stays within `image_bytes`.
    pub fn parse(bytes: &[u8], image_bytes: u32) -> Option<Self> {
        if bytes.len() < 16 {
            return None;
        }
        let code_offset = le::idx::u32(bytes, 0);
        let raw_code_bytes = le::idx::u32(bytes, 4);
        let code_bytes = raw_code_bytes.checked_add(255)? & !255;
        let data_offset = le::idx::u32(bytes, 8);
        let data_bytes = le::idx::u32(bytes, 12);
        let code_end = code_offset.checked_add(code_bytes)?;
        let data_declared_end = data_offset.checked_add(data_bytes)?;
        let data_dma_end = data_offset.checked_add(data_bytes.max(256))?;
        if code_bytes == 0
            || code_offset & 255 != 0
            || data_offset & 255 != 0
            || code_end > image_bytes
            || data_declared_end > image_bytes
            || data_dma_end > image_bytes
        {
            return None;
        }
        Some(Self {
            code_offset,
            code_bytes,
            data_offset,
            max_dma_end: if code_end > data_dma_end {
                code_end
            } else {
                data_dma_end
            },
        })
    }
}

/// Services used by the GP104 OBJMC reset and Falcon DMA wait paths.
pub trait ResetIo: RegisterIo {
    fn delay_us(&mut self, usec: u32);
    fn timeout_start(&mut self) -> Result<(), NvStatus>;
    fn timeout_check(&mut self, line: u32) -> Result<NvStatus, NvStatus>;
}

impl EngineRegisters {
    fn read_hwcfg1_version<S: RegisterIo>(self, io: &mut S) -> Result<u8, NvStatus> {
        let _ = read32_checked(io, self.falcon + falcon::HWCFG1)?;
        let word = read32_checked(io, self.falcon + falcon::HWCFG1)? as u8;
        Ok((word << 4) | (word >> 6))
    }

    fn wait_dmatrf_not_full<S: ResetIo>(self, io: &mut S) -> Result<(), NvStatus> {
        // `_nv028446rm`: poll `DMATRFCMD` (`base + 0x118`) until bit 0 (`FULL`) clears.
        io.timeout_start()?;
        while read32_checked(io, self.falcon + 0x118)? & 1 != 0 {
            let status = io.timeout_check(DMATRF_CHECK_LINE)?;
            if status != NvStatus::OK {
                return Err(status);
            }
        }
        Ok(())
    }

    fn wait_dmatrf_idle<S: ResetIo>(self, io: &mut S) -> Result<(), NvStatus> {
        // Poll `DMATRFCMD` (`base + 0x118`) until bit 1 (`IDLE`) sets before starting the CPU.
        io.timeout_start()?;
        while read32_checked(io, self.falcon + 0x118)? & 2 == 0 {
            let status = io.timeout_check(DMATRF_CHECK_LINE)?;
            if status != NvStatus::OK {
                return Err(status);
            }
        }
        Ok(())
    }

    /// GP104 `Falcon+0xd0` (`_nv028401rm` -> `_nv028531rm` `MAILBOX0 = 0`, then
    /// `_nv028400rm`) using the non-virtual framebuffer aperture.
    ///
    /// The caller owns the copied image and has already applied reset and interrupt
    /// setup. If this returns an error after starting DMA transfers (for example
    /// `OUT_OF_RANGE` or an I/O fault), the caller must re-assert [`Self::hold_reset`]
    /// before releasing the framebuffer image.
    pub fn boot_framebuffer<S: ResetIo>(
        self,
        io: &mut S,
        image_address: u64,
        segments: &ImageSegments,
        version: u8,
    ) -> Result<(), NvStatus> {
        if image_address == 0 || image_address & 0xfff != 0 {
            return Err(INVALID_ARGUMENT);
        }
        let base = self.falcon;
        // `_nv028623rm` -> `_nv028416rm` / `_nv028484rm` -> `_nv028662rm`.
        // Validate the active DMA address ceiling (40-bit vs 49-bit) before
        // touching hardware registers.
        let (resolved_version, version_was_cached) = if version == 0 {
            (self.read_hwcfg1_version(io)?, false)
        } else {
            (version, true)
        };
        validate_dma_bounds(image_address, segments, resolved_version)?;
        // Check IMEM capacity before mutating DMA aperture or issuing DMEM DMA.
        let imem_bytes = (read32_checked(io, base + 0x108)? & 0x1ff) << 8;
        if segments.code_bytes > imem_bytes {
            return Err(OUT_OF_RANGE);
        }
        // `_nv028401rm` -> `_nv028531rm`: clear MAILBOX0 on GP104 non-LS entry.
        io.write32(base + falcon::MAILBOX0, 0)?;
        // `_nv028747rm`, DMA index 6, framebuffer memory type 2.
        let config = read32_checked(io, self.dma_aperture + 24)?;
        io.write32(self.dma_aperture + 24, (config & !3) | 4)?;
        io.write32(base + falcon::DMACTL, 1)?;
        // `_nv028446rm`: unconditional `DMATRFCMD` not-full poll before setting DMATRFBASE.
        self.wait_dmatrf_not_full(io)?;
        io.write32(base + 0x110, (image_address >> 8) as u32)?;
        if !version_was_cached {
            // Preserve the stock `_nv028623rm` read ordering when version was uncached.
            let _ = self.read_hwcfg1_version(io)?;
        }
        if resolved_version > 0x5f {
            io.write32(base + 0x128, ((image_address >> 40) & 0x1ff) as u32)?;
        }
        io.write32(base + 0x114, 0)?;
        io.write32(base + 0x11c, segments.data_offset)?;
        io.write32(base + 0x118, 0x6600)?;
        for offset in (0..segments.code_bytes).step_by(256) {
            self.wait_dmatrf_not_full(io)?;
            io.write32(base + 0x114, offset)?;
            io.write32(base + 0x11c, segments.code_offset + offset)?;
            io.write32(base + 0x118, 0x6610)?;
        }
        self.wait_dmatrf_idle(io)?;
        io.write32(base + falcon::BOOTVEC, 0)?;
        // `_nv028764rm` with the selected +0x1d0 `_nv028761rm`.
        let cpu_control = read32_checked(io, base + falcon::CPUCTL)?;
        let start = if cpu_control & falcon::CPUCTL_ALIAS_EN == 0 {
            falcon::CPUCTL
        } else {
            falcon::CPUCTL_ALIAS
        };
        io.write32(base + start, falcon::CPUCTL_STARTCPU)
    }

    fn change_enable<S: ResetIo>(
        self,
        io: &mut S,
        mask: u32,
        enable: bool,
    ) -> Result<(), NvStatus> {
        let old = read32_checked(io, falcon::PMC_ENABLE)?;
        let value = if enable { old | mask } else { old & !mask };
        io.write32(falcon::PMC_ENABLE, value)?;
        io.delay_us(2);
        Ok(())
    }

    fn reset_mask(reset_bit: u8) -> Result<u32, NvStatus> {
        1u32.checked_shl(reset_bit.into()).ok_or(INVALID_ARGUMENT)
    }

    /// `_nv046446rm` -> `_nv028773rm` -> `_nv028772rm` -> `_nv028467rm(false)`.
    /// Verifies the `PMC_ENABLE` bit actually cleared (returning `INVALID_STATE` if
    /// stuck or on PRI-fault readbacks) so the caller only releases the framebuffer
    /// image after observed reset.
    pub fn hold_reset<S: ResetIo>(self, io: &mut S, reset_bit: u8) -> Result<(), NvStatus> {
        let mask = Self::reset_mask(reset_bit)?;
        if read32_checked(io, falcon::PMC_ENABLE)? & mask == 0 {
            return Ok(());
        }
        // stock divergence SD-5164: a PRI-fault ITFEN word is never written back, but the
        // IRQ clear and PMC clear still run so the engine is reset.
        let itfen = io.read32(self.falcon + falcon::ITFEN)?;
        if !is_pri_fault_word(itfen) {
            write_interface_enable(io, self.falcon, itfen, false)?;
        }
        io.delay_us(1);
        io.write32(self.falcon + falcon::IRQMCLR, u32::MAX)?;
        self.change_enable(io, mask, false)?;
        if read32_checked(io, falcon::PMC_ENABLE)? & mask != 0 {
            return Err(INVALID_STATE);
        }
        Ok(())
    }

    fn reset_for_boot_inner<S: ResetIo>(
        self,
        io: &mut S,
        reset_bit: u8,
        gpu_de0: u32,
        skip_scrub: bool,
    ) -> Result<u8, (NvStatus, bool)> {
        let mask = Self::reset_mask(reset_bit).map_err(|e| (e, false))?;
        // After `reset_bit` is validated, any `hold_reset` failure means the engine is still
        // enabled (e.g. sticky `PMC_ENABLE`) or unreadable (PRI fault), so keep cleanup pending.
        self.hold_reset(io, reset_bit).map_err(|e| (e, true))?;
        // Inlined instead of calling `change_enable`: its single error cannot tell a failed
        // read (nothing written, no cleanup needed) from a failed write (PMC_ENABLE state
        // unknown, cleanup pending) that this function must report separately.
        let old = read32_checked(io, falcon::PMC_ENABLE).map_err(|e| (e, false))?;
        io.write32(falcon::PMC_ENABLE, old | mask)
            .map_err(|e| (e, true))?;
        io.delay_us(2);
        let result = (|| -> Result<u8, NvStatus> {
            let version = self.read_hwcfg1_version(io)?;
            if !skip_scrub {
                let mailbox = read32_checked(io, self.falcon + falcon::MAILBOX0)?;
                io.write32(self.falcon + falcon::MAILBOX0, mailbox)?;
                io.timeout_start()?;
                while read32_checked(io, self.falcon + falcon::DMACTL)? & 6 != 0 {
                    let status = io.timeout_check(falcon::SCRUB_CHECK_LINE)?;
                    if status != NvStatus::OK {
                        if read32_checked(io, self.falcon + falcon::DMACTL)? & 6 != 0 {
                            return Err(status);
                        }
                        break;
                    }
                }
            }
            let _ = read32_checked(io, falcon::PMC_ENABLE)?;
            io.write32(self.falcon + falcon::REG_84, gpu_de0)?;
            Ok(version)
        })();
        if let Err(err) = result {
            return match self.hold_reset(io, reset_bit) {
                Ok(()) => Err((err, false)),
                Err(rb_err) => Err((rb_err, true)),
            };
        }
        result.map_err(|e| (e, false))
    }

    /// GP104 `Falcon+0x128` (`_nv028679rm` -> `_nv028678rm` -> `_nv028467rm(false, true)`),
    /// returning the cached `_nv028484rm` version field.
    ///
    /// On any post-enable error (including incomplete IMEM/DMEM scrub on timeout),
    /// re-asserts [`Self::hold_reset`] before returning so the engine is not left
    /// running in an uninitialized state; if rollback itself fails (e.g., sticky
    /// `PMC_ENABLE`), that error is propagated directly.
    pub fn reset_for_boot<S: ResetIo>(
        self,
        io: &mut S,
        reset_bit: u8,
        gpu_de0: u32,
        skip_scrub: bool,
    ) -> Result<u8, NvStatus> {
        self.reset_for_boot_inner(io, reset_bit, gpu_de0, skip_scrub)
            .map_err(|(err, _)| err)
    }

    /// `_nv028391rm` invokes `_nv028539rm` after the selected `Falcon+0x120`
    /// (`_nv028554rm`) returns false. A clear ready bit suppresses only `ITFEN`.
    pub fn enable_ready_interface<S: RegisterIo>(self, io: &mut S) -> Result<(), NvStatus> {
        if read32_checked(io, self.falcon + 0x294)? & 0x11 == 0x11 {
            self.interface_enable(io, true)?;
        }
        Ok(())
    }

    /// `_nv028539rm` on the GP104 engine with `Falcon+0x3a6` set.
    pub fn interface_enable<S: RegisterIo>(self, io: &mut S, enable: bool) -> Result<(), NvStatus> {
        set_interface_enable(io, self.falcon, enable).map(|_| ())
    }

    /// `_nv046407rm` (`OBJMSENC+0x1e8`) -> `_nv028543rm`: returns `(IRQSTAT & IRQMASK) != 0`.
    pub fn is_interrupt_pending<S: RegisterIo>(self, io: &mut S) -> Result<bool, NvStatus> {
        is_masked_pending(
            io,
            self.falcon + FALCON_IRQSTAT,
            self.falcon + FALCON_IRQMASK,
        )
    }

    /// Services host-routed Falcon interrupts for this `OBJMSENC` instance
    /// (`_nv046422rm` -> `_nv028741rm` -> `_nv028663rm`).
    ///
    /// Validates `mc_engine_idx` before touching BAR0, clears only host-routed pending bits
    /// (`IRQSTAT & IRQMASK & IRQDEST`) via `IRQSCLR`, returns early without re-reading when
    /// idle, populates `rc_error` with `ROBUST_CHANNEL_MSENC{0,1}_ERROR` (`0x2f` / `0x41`) for
    /// the caller to report when `HALT` or `EXTERR` fires, and re-reads the remaining pending
    /// mask after clearing. On a mid-service BAR0 failure, returns [`NvencInterruptError`]
    /// preserving any `initial_pending`, `acked`, and decoded flags already committed.
    pub fn service_interrupt<S: RegisterIo>(
        self,
        io: &mut S,
        mc_engine_idx: u16,
    ) -> Result<NvencInterruptOutcome, NvencInterruptError> {
        let map_outcome = |o: FalconInterruptOutcome| NvencInterruptOutcome {
            initial_pending: o.initial_pending,
            acked: o.acked,
            rc_error: o.rc_error_id,
            swgen0: o.swgen0,
            swgen1: o.swgen1,
            remaining_pending: o.remaining_pending,
        };
        if mc_engine_idx != self.mc_engine_idx() {
            return Err(NvencInterruptError {
                status: INVALID_ARGUMENT,
                partial: map_outcome(FalconInterruptOutcome::empty()),
            });
        }
        service_host_interrupt(io, self.falcon, self.rc_error_id())
            .map(map_outcome)
            .map_err(|e| NvencInterruptError {
                status: e.status,
                partial: map_outcome(e.partial),
            })
    }

    /// Polls `FALCON_IDLESTATE` (`base + 0x4c`) until zero, failing closed on PRI faults.
    pub fn wait_idle<S: RegisterIo, D: FnMut(u32)>(
        self,
        io: &mut S,
        max_polls: u32,
        delay_us: u32,
        delay: D,
    ) -> Result<u32, NvStatus> {
        falcon_wait_idle(io, self.falcon, max_polls, delay_us, delay)
    }

    /// Polls `FALCON_CPUCTL` (`base + 0x100`) until `HALTED` (bit 4) sets (`_nv028782rm`).
    pub fn wait_for_halt<S: RegisterIo, D: FnMut(u32)>(
        self,
        io: &mut S,
        max_polls: u32,
        delay_us: u32,
        delay: D,
    ) -> Result<u32, NvStatus> {
        falcon_wait_for_halt(io, self.falcon, max_polls, delay_us, delay)
    }
}

/// Parameters for [`Gp104NvencEngine::state_load`].
#[derive(Clone, Copy, Debug)]
pub struct Gp104NvencLoadConfig<'a> {
    pub reset_bit: u8,
    pub gpu_de0: u32,
    pub skip_scrub: bool,
    pub image_address: u64,
    pub segments: &'a ImageSegments,
    pub version: u8,
}

/// Stateful GP104 `OBJMSENC` (`NVENC0`/`NVENC1`, `0xc2b7`) runtime engine lifecycle
/// (`_nv046443rm` StateLoad, `_nv046354rm` channel alloc/free, `_nv046446rm` StateUnload).
#[derive(Debug, PartialEq, Eq)]
pub struct Gp104NvencEngine {
    regs: EngineRegisters,
    loaded: bool,
    alloc_count: u32,
    active_reset_bit: Option<u8>,
}

impl Gp104NvencEngine {
    pub const fn new(instance: u32) -> Option<Self> {
        let Some(regs) = EngineRegisters::for_instance(instance) else {
            return None;
        };
        Some(Self {
            regs,
            loaded: false,
            alloc_count: 0,
            active_reset_bit: None,
        })
    }

    pub const fn regs(&self) -> EngineRegisters {
        self.regs
    }

    pub const fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub const fn needs_cleanup(&self) -> bool {
        !self.loaded && self.active_reset_bit.is_some()
    }

    pub const fn active_reset_bit(&self) -> Option<u8> {
        self.active_reset_bit
    }

    pub const fn alloc_count(&self) -> u32 {
        self.alloc_count
    }

    /// Non-mutating caller validation for [`Self::state_load`], safe to run before any BAR0 access.
    pub fn validate_load_args(cfg: Gp104NvencLoadConfig<'_>) -> Result<(), NvStatus> {
        let _ = EngineRegisters::reset_mask(cfg.reset_bit)?;
        // When `cfg.version == 0`, pre-MMIO validation checks the 49-bit upper bound;
        // `state_load` re-checks `validate_dma_bounds` against the resolved `hw_version`.
        let pre_version = if cfg.version == 0 { 0x60 } else { cfg.version };
        validate_dma_bounds(cfg.image_address, cfg.segments, pre_version)
    }

    /// Loads this `OBJMSENC` instance (`_nv046443rm`): validates caller arguments before MMIO,
    /// checks `0x2_1d68` fuse presence, resets/scrubs the Falcon, boots framebuffer microcode,
    /// enables `ITFEN` when ready, and invokes `apply_clock_gating` with `(instance + 0x72) << 14`.
    ///
    /// On any post-reset error, re-asserts [`EngineRegisters::hold_reset`] before returning;
    /// if rollback itself fails (e.g., sticky `PMC_ENABLE` or PRI fault), retains pending
    /// cleanup state (`needs_cleanup() == true`) so a subsequent [`Self::state_unload`] retries
    /// reset with the same `reset_bit`.
    pub fn state_load<S, F>(
        &mut self,
        io: &mut S,
        cfg: Gp104NvencLoadConfig<'_>,
        mut apply_clock_gating: F,
    ) -> Result<(), NvStatus>
    where
        S: ResetIo,
        F: FnMut(&mut S, u32) -> Result<(), NvStatus>,
    {
        if self.loaded || self.active_reset_bit.is_some() {
            return Err(STATE_IN_USE);
        }
        Self::validate_load_args(cfg)?;
        let presence = probe_present_engines(io)?;
        if !presence.is_present(self.regs.instance()) {
            return Err(NOT_SUPPORTED);
        }
        let hw_version =
            match self
                .regs
                .reset_for_boot_inner(io, cfg.reset_bit, cfg.gpu_de0, cfg.skip_scrub)
            {
                Ok(v) => v,
                Err((err, cleanup_pending)) => {
                    if cleanup_pending {
                        self.active_reset_bit = Some(cfg.reset_bit);
                    }
                    return Err(err);
                }
            };
        let boot_version = if cfg.version == 0 {
            hw_version
        } else {
            cfg.version
        };
        let post_reset = (|| -> Result<(), NvStatus> {
            validate_dma_bounds(cfg.image_address, cfg.segments, boot_version)?;
            self.regs
                .boot_framebuffer(io, cfg.image_address, cfg.segments, boot_version)?;
            self.regs.enable_ready_interface(io)?;
            apply_clock_gating(io, self.regs.clock_gating_table())
        })();
        if let Err(err) = post_reset {
            if let Err(rb_err) = self.regs.hold_reset(io, cfg.reset_bit) {
                self.active_reset_bit = Some(cfg.reset_bit);
                return Err(rb_err);
            }
            return Err(err);
        }
        self.loaded = true;
        self.active_reset_bit = Some(cfg.reset_bit);
        Ok(())
    }

    /// Allocates one `0xc2b7` channel object on this loaded `OBJMSENC` instance.
    pub fn alloc_channel(
        &mut self,
        class_id: u32,
        param_bytes: u32,
        instance: u32,
    ) -> Result<u32, NvStatus> {
        if !self.loaded {
            return Err(INVALID_STATE);
        }
        let _ = resolve_class_engine_desc(class_id, param_bytes, instance)?;
        if instance != self.regs.instance() {
            return Err(INVALID_ARGUMENT);
        }
        let next = self
            .alloc_count
            .checked_add(1)
            .ok_or(INSUFFICIENT_RESOURCES)?;
        self.alloc_count = next;
        Ok(next)
    }

    /// Releases one channel object allocated on this `OBJMSENC` instance.
    pub fn free_channel(&mut self) -> Result<u32, NvStatus> {
        let next = self.alloc_count.checked_sub(1).ok_or(INVALID_STATE)?;
        self.alloc_count = next;
        Ok(next)
    }

    /// Unloads this `OBJMSENC` instance (`_nv046446rm`). Validates `reset_bit` (including
    /// matching the load-time reset bit), refuses active channels with `STATE_IN_USE`,
    /// retries reset if rollback cleanup is pending, is idempotent when clean/unloaded,
    /// and clears `active_reset_bit` only after verified `PMC_ENABLE` reset. A failed
    /// reset leaves the engine unloaded with cleanup pending, so allocations are refused.
    pub fn state_unload<S: ResetIo>(&mut self, io: &mut S, reset_bit: u8) -> Result<(), NvStatus> {
        let _ = EngineRegisters::reset_mask(reset_bit)?;
        if self.alloc_count != 0 {
            return Err(STATE_IN_USE);
        }
        let Some(expected_bit) = self.active_reset_bit else {
            return Ok(());
        };
        if reset_bit != expected_bit {
            return Err(INVALID_ARGUMENT);
        }
        // stock divergence SD-5164: teardown in progress. `loaded` drops first so
        // `alloc_channel` refuses, while `active_reset_bit` stays set so a later unload
        // retries the reset.
        self.loaded = false;
        self.regs.hold_reset(io, expected_bit)?;
        self.active_reset_bit = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use self::std::vec::Vec;
    use super::*;

    #[derive(Default)]
    struct Trace {
        ops: Vec<(bool, u32, u32)>,
        delays: Vec<u32>,
        checked_lines: Vec<u32>,
        ready_reg: u32,
        itfen: u32,
        pmc_enable: u32,
        pmc_sticky_mask: u32,
        pmc_fault_on_read: Option<(u32, u32)>,
        pmc_reads: u32,
        fuse_word: u32,
        irqstat: u32,
        irqmask: u32,
        irqdest: u32,
        irqstat_after_clear: Option<u32>,
        fail_irqsclr: bool,
        idlestate_polls: u32,
        idlestate_override: Option<u32>,
        cpuctl_halt_polls: u32,
        hwcfg1: u32,
        cpuctl: u32,
        dmactl_scrub_polls: u32,
        dmatrf_override: Option<u32>,
        dmatrf_busy_polls: u32,
        dmatrf_idle_polls: u32,
        dmatrf_busy_on_write: u32,
        dmatrf_idle_on_write: u32,
        dmatrf_writes: u32,
        timeout_status: Option<NvStatus>,
    }

    impl Trace {
        fn with_ready(ready_reg: u32) -> Self {
            Self {
                ready_reg,
                hwcfg1: 4,
                ..Self::default()
            }
        }
    }

    fn segment_bytes(words: [u32; 4]) -> [u8; 16] {
        let mut out = [0u8; 16];
        for (i, w) in words.iter().enumerate() {
            le::idx::put_u32(&mut out, i * 4, *w);
        }
        out
    }

    impl RegisterIo for Trace {
        fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
            let value = match register {
                0x200 => {
                    self.pmc_reads += 1;
                    if let Some((nth, word)) = self.pmc_fault_on_read {
                        if self.pmc_reads == nth {
                            word
                        } else {
                            self.pmc_enable
                        }
                    } else {
                        self.pmc_enable
                    }
                }
                GP104_NVENC_FUSE_REG => self.fuse_word,
                0x1c8008 | 0x1cc008 => self.irqstat,
                0x1c8018 | 0x1cc018 => self.irqmask,
                0x1c801c | 0x1cc01c => self.irqdest,
                0x1c8048 | 0x1cc048 => self.itfen,
                0x1c804c | 0x1cc04c => {
                    if let Some(word) = self.idlestate_override {
                        word
                    } else if self.idlestate_polls > 0 {
                        self.idlestate_polls -= 1;
                        1
                    } else {
                        0
                    }
                }
                0x1c8100 | 0x1cc100 => {
                    if self.cpuctl_halt_polls > 0 {
                        self.cpuctl_halt_polls -= 1;
                        self.cpuctl & !falcon::CPUCTL_HALTED
                    } else {
                        self.cpuctl
                    }
                }
                0x1c8108 | 0x1cc108 => 0x1010,
                0x1c810c | 0x1cc10c => {
                    if self.dmactl_scrub_polls > 0 {
                        self.dmactl_scrub_polls -= 1;
                        6
                    } else {
                        0
                    }
                }
                0x1c8118 | 0x1cc118 => {
                    if let Some(word) = self.dmatrf_override {
                        word
                    } else if self.dmatrf_busy_polls > 0 {
                        self.dmatrf_busy_polls -= 1;
                        1
                    } else if self.dmatrf_idle_polls > 0 {
                        self.dmatrf_idle_polls -= 1;
                        0
                    } else {
                        2
                    }
                }
                0x1c812c | 0x1cc12c => self.hwcfg1,
                0x1c8294 | 0x1cc294 => self.ready_reg,
                _ => 0,
            };
            self.ops.push((false, register, value));
            Ok(value)
        }

        fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
            self.ops.push((true, register, value));
            if register == 0x200 {
                self.pmc_enable = value | self.pmc_sticky_mask;
            } else if register == 0x1c8004 || register == 0x1cc004 {
                if self.fail_irqsclr {
                    return Err(INVALID_STATE);
                }
                self.irqstat = self
                    .irqstat_after_clear
                    .take()
                    .unwrap_or(self.irqstat & !value);
            } else if register == 0x1c8048 || register == 0x1cc048 {
                self.itfen = value;
            } else if register == 0x1c8118 || register == 0x1cc118 {
                self.dmatrf_writes += 1;
                if self.dmatrf_busy_on_write != 0 && self.dmatrf_writes == self.dmatrf_busy_on_write
                {
                    self.dmatrf_busy_polls += 1;
                }
                if self.dmatrf_idle_on_write != 0 && self.dmatrf_writes == self.dmatrf_idle_on_write
                {
                    self.dmatrf_idle_polls += 1;
                }
            }
            Ok(())
        }
    }

    impl ResetIo for Trace {
        fn delay_us(&mut self, usec: u32) {
            self.delays.push(usec);
        }

        fn timeout_start(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }

        fn timeout_check(&mut self, line: u32) -> Result<NvStatus, NvStatus> {
            self.checked_lines.push(line);
            Ok(self.timeout_status.unwrap_or(NvStatus::OK))
        }
    }

    #[test]
    fn gp104_encoder_instances_and_segment_bounds() {
        let e0 = EngineRegisters::for_instance(0).unwrap();
        let e1 = EngineRegisters::for_instance(1).unwrap();
        assert_eq!((e0.falcon(), e0.dma_aperture()), (0x1c8000, 0x1c8800));
        assert_eq!((e1.falcon(), e1.dma_aperture()), (0x1cc000, 0x1cc800));
        assert_eq!(EngineRegisters::for_instance(2), None);
        assert!(ImageSegments::parse(&[0; 15], 0x1000).is_none());
        // Zero code, misalignment, overflow, code_end > image, and fixed 256B DMEM DMA past end.
        #[rustfmt::skip]
        let bad: &[([u32; 4], u32)] = &[
            ([0, 0, 0x200, 0x100], 0x1000), ([0x10, 0x100, 0x200, 0x100], 0x1000),
            ([0, 0x100, 0x210, 0x100], 0x1000), ([0, u32::MAX, 0, 0], u32::MAX),
            ([0, 0x100, u32::MAX - 0xff, 0x200], u32::MAX), ([0xf00, 0x200, 0, 0x100], 0x1000),
            ([0, 0x500, 0x1000, 0x200], 0x1100), ([0, 0x100, 0x1000, 0], 0x1000),
        ];
        for &(words, len) in bad {
            assert!(ImageSegments::parse(&segment_bytes(words), len).is_none());
        }
    }

    #[test]
    fn gp104_encoder_framebuffer_trace_matches_original() {
        // Relocated 580.178.04 GP104 _nv028401rm -> _nv028531rm + _nv028400rm + _nv028446rm.
        let segments =
            ImageSegments::parse(&segment_bytes([0, 0x500, 0x1ab00, 0x400]), 0x1af00).unwrap();
        let mut trace = Trace {
            dmatrf_busy_polls: 1,
            ..Trace::with_ready(0)
        };
        let encoder = EngineRegisters::for_instance(0).unwrap();
        encoder
            .boot_framebuffer(&mut trace, 0x3f00_0000, &segments, 0x40)
            .unwrap();
        #[rustfmt::skip]
        let mut expected = Vec::from([
            (false, 0x1c8108, 0x1010), (true, 0x1c8040, 0), (false, 0x1c8818, 0),
            (true, 0x1c8818, 4), (true, 0x1c810c, 1), (false, 0x1c8118, 1),
            (false, 0x1c8118, 2), (true, 0x1c8110, 0x3f0000), (true, 0x1c8114, 0),
            (true, 0x1c811c, 0x1ab00), (true, 0x1c8118, 0x6600),
        ]);
        for offset in [0, 0x100, 0x200, 0x300, 0x400] {
            expected.extend([
                (false, 0x1c8118, 2),
                (true, 0x1c8114, offset),
                (true, 0x1c811c, offset),
                (true, 0x1c8118, 0x6610),
            ]);
        }
        expected.extend([
            (false, 0x1c8118, 2),
            (true, 0x1c8104, 0),
            (false, 0x1c8100, 0),
            (true, 0x1c8100, 2),
        ]);
        assert_eq!(
            (trace.ops, trace.checked_lines),
            (expected, Vec::from([DMATRF_CHECK_LINE]))
        );
    }

    #[test]
    fn gp104_encoder_boot_edges_49bit_alias_dmatrf_timeout_and_errors() {
        let segments =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x100, 0x100]), 0x200).unwrap();
        let cross =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x1000, 0x200]), 0x1200).unwrap();
        let enc1 = EngineRegisters::for_instance(1).unwrap();
        let mut io = Trace::with_ready(0);
        #[rustfmt::skip]
        let bad_addrs = [
            (0u64, &segments, 0x40u8), (0x1001, &segments, 0x40), (1u64 << 40, &segments, 0x40),
            ((1u64 << 40) - 0x1000, &cross, 0x40), (1u64 << 49, &segments, 0x60),
        ];
        for (addr, segs, ver) in bad_addrs {
            assert_eq!(
                enc1.boot_framebuffer(&mut io, addr, segs, ver),
                Err(INVALID_ARGUMENT)
            );
        }
        assert!(io.ops.is_empty());

        // Version > 0x5f writes upper bits ((addr >> 40) & 0x1ff) to +0x128; CPUCTL alias_en selects +0x130.
        io.cpuctl = falcon::CPUCTL_ALIAS_EN;
        enc1.boot_framebuffer(&mut io, (0x15au64 << 40) | 0x4000_0000, &segments, 0x60)
            .unwrap();
        assert!(io.ops.contains(&(true, 0x1cc128, 0x15a)));
        assert_eq!(io.ops.last(), Some(&(true, 0x1cc130, 2)));

        // Uncached version == 0 reads HWCFG1 to select 40-bit vs 49-bit DMA ceiling.
        let mut uncached40 = Trace::with_ready(0);
        assert_eq!(
            enc1.boot_framebuffer(&mut uncached40, 1u64 << 40, &segments, 0),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(uncached40.ops, [(false, 0x1cc12c, 4), (false, 0x1cc12c, 4)]);
        let mut uncached49 = Trace {
            hwcfg1: 6,
            ..Trace::with_ready(0)
        };
        enc1.boot_framebuffer(
            &mut uncached49,
            (0x15au64 << 40) | 0x4000_0000,
            &segments,
            0,
        )
        .unwrap();
        assert_eq!(uncached49.ops.first(), Some(&(false, 0x1cc12c, 6)));
        assert!(uncached49.ops.contains(&(true, 0x1cc128, 0x15a)));

        // IMEM overflow (> 0x10 * 256 = 0x1000) returns OUT_OF_RANGE before any DMA write.
        let big_segs =
            ImageSegments::parse(&segment_bytes([0, 0x1100, 0x1100, 0x100]), 0x1200).unwrap();
        let mut io2 = Trace::with_ready(0);
        assert_eq!(
            enc1.boot_framebuffer(&mut io2, 0x4000_0000, &big_segs, 0x40),
            Err(OUT_OF_RANGE)
        );
        assert_eq!(io2.ops, [(false, 0x1cc108, 0x1010)]);

        // DMATRFCMD timeout aborts boot before programming DMATRFBASE.
        let mut to_io = Trace {
            dmatrf_busy_polls: 4,
            timeout_status: Some(falcon::TIMEOUT),
            ..Trace::with_ready(0)
        };
        assert_eq!(
            enc1.boot_framebuffer(&mut to_io, 0x4000_0000, &segments, 0x40),
            Err(falcon::TIMEOUT)
        );
        assert!(!to_io.ops.iter().any(|&(w, r, _)| w && r == 0x1cc110));

        // Multi-chunk IMEM (> 8 FIFO entries): per-chunk FULL poll + final IDLE wait before STARTCPU.
        let multi = ImageSegments::parse(&segment_bytes([0, 0xa00, 0xa00, 0x100]), 0xb00).unwrap();
        let mut multi_io = Trace {
            dmatrf_busy_on_write: 5,
            dmatrf_idle_on_write: 11,
            ..Trace::with_ready(0)
        };
        enc1.boot_framebuffer(&mut multi_io, 0x4000_0000, &multi, 0x40)
            .unwrap();
        assert_eq!(multi_io.dmatrf_writes, 11);
        assert_eq!(
            multi_io.checked_lines,
            Vec::from([DMATRF_CHECK_LINE, DMATRF_CHECK_LINE])
        );

        // Mid-loop FULL timeout and final IDLE timeout both abort before BOOTVEC / CPUCTL_STARTCPU.
        let mut mid_to = Trace {
            dmatrf_busy_on_write: 2,
            timeout_status: Some(falcon::TIMEOUT),
            ..Trace::with_ready(0)
        };
        assert_eq!(
            enc1.boot_framebuffer(&mut mid_to, 0x4000_0000, &multi, 0x40),
            Err(falcon::TIMEOUT)
        );
        assert_eq!(mid_to.dmatrf_writes, 2);
        assert!(!mid_to
            .ops
            .iter()
            .any(|&(w, r, _)| w && (r == 0x1cc104 || r == 0x1cc100)));

        let mut idle_to = Trace {
            dmatrf_idle_on_write: 2,
            timeout_status: Some(falcon::TIMEOUT),
            ..Trace::with_ready(0)
        };
        assert_eq!(
            enc1.boot_framebuffer(&mut idle_to, 0x4000_0000, &segments, 0x40),
            Err(falcon::TIMEOUT)
        );
        assert_eq!(idle_to.dmatrf_writes, 2);
        assert!(!idle_to
            .ops
            .iter()
            .any(|&(w, r, _)| w && (r == 0x1cc104 || r == 0x1cc100)));
    }

    #[test]
    fn gp104_encoder_reset_skip_scrub_timeout_rollback_and_sticky_pmc() {
        let enc = EngineRegisters::for_instance(0).unwrap();
        let mut idle = Trace::default();
        enc.hold_reset(&mut idle, 18).unwrap();
        assert_eq!(idle.ops, [(false, 0x200, 0)]);

        let mut io = Trace {
            pmc_enable: 1 << 18,
            hwcfg1: 4,
            dmactl_scrub_polls: 1,
            ..Trace::default()
        };
        assert_eq!(
            enc.reset_for_boot(&mut io, 18, 0xdead_beef, false),
            Ok(0x40)
        );
        assert_eq!(
            (io.delays, io.checked_lines),
            (Vec::from([1, 2, 2]), Vec::from([falcon::SCRUB_CHECK_LINE]))
        );
        assert!(
            io.ops.contains(&(true, 0x1c8014, u32::MAX))
                && io.ops.contains(&(true, 0x1c8084, 0xdead_beef))
        );

        // skip_scrub = true skips MAILBOX0/DMACTL scrub polling completely.
        let mut skip = Trace {
            hwcfg1: 4,
            dmactl_scrub_polls: 3,
            ..Trace::default()
        };
        assert_eq!(enc.reset_for_boot(&mut skip, 18, 0x1234, true), Ok(0x40));
        assert!(!skip
            .ops
            .iter()
            .any(|&(_, r, _)| r == 0x1c810c || r == 0x1c8040));

        // Scrub timeout / error while DMACTL & 6 != 0 returns Err and rolls engine back into reset.
        for err in [falcon::TIMEOUT, INVALID_STATE] {
            let mut to = Trace {
                hwcfg1: 4,
                dmactl_scrub_polls: 4,
                timeout_status: Some(err),
                ..Trace::default()
            };
            assert_eq!(enc.reset_for_boot(&mut to, 18, 0x1234, false), Err(err));
            assert_eq!(to.pmc_enable & (1 << 18), 0);
        }

        // Sticky PMC_ENABLE bit fails hold_reset with INVALID_STATE and propagates out of reset_for_boot rollback.
        let mut sticky = Trace {
            pmc_enable: 1 << 18,
            pmc_sticky_mask: 1 << 18,
            ..Trace::default()
        };
        assert_eq!(
            (
                enc.hold_reset(&mut sticky, 18),
                enc.hold_reset(&mut sticky, 32)
            ),
            (Err(INVALID_STATE), Err(INVALID_ARGUMENT))
        );
        let mut sticky_rollback = Trace {
            pmc_enable: 0,
            pmc_sticky_mask: 1 << 18,
            hwcfg1: 4,
            dmactl_scrub_polls: 4,
            timeout_status: Some(falcon::TIMEOUT),
            ..Trace::default()
        };
        assert_eq!(
            enc.reset_for_boot(&mut sticky_rollback, 18, 0x1234, false),
            Err(INVALID_STATE)
        );
        assert_ne!(sticky_rollback.pmc_enable & (1 << 18), 0);
    }

    #[test]
    fn gp104_encoder_interface_enable_and_noop_suppression() {
        let encoder = EngineRegisters::for_instance(0).unwrap();
        for bits in [0, 1, 0x10, 0x11] {
            let mut io = Trace::with_ready(bits);
            encoder.enable_ready_interface(&mut io).unwrap();
            let mut expected = Vec::from([(false, 0x1c8294, bits)]);
            if bits == 0x11 {
                expected.extend([(false, 0x1c8048, 0), (true, 0x1c8048, 3)]);
            }
            assert_eq!(io.ops, expected);
        }
        let mut on = Trace {
            itfen: 3,
            ..Trace::default()
        };
        encoder.interface_enable(&mut on, true).unwrap();
        let mut off = Trace {
            itfen: 0,
            ..Trace::default()
        };
        encoder.interface_enable(&mut off, false).unwrap();
        assert_eq!(
            (on.ops, off.ops),
            (
                Vec::from([(false, 0x1c8048, 3)]),
                Vec::from([(false, 0x1c8048, 0)])
            )
        );
    }

    #[test]
    fn gp104_nvenc_presence_descriptors_rc_errors_and_irq_poll() {
        let e0 = EngineRegisters::for_instance(0).unwrap();
        let e1 = EngineRegisters::for_instance(1).unwrap();
        assert_eq!(
            (
                e0.instance(),
                e0.engine_desc(),
                e0.mc_engine_idx(),
                e0.rc_error_id(),
                e0.clock_gating_table()
            ),
            (0, 0xe97b_6c00, 0x26, 0x2f, 0x1c_8000)
        );
        assert_eq!(
            (
                e1.instance(),
                e1.engine_desc(),
                e1.mc_engine_idx(),
                e1.rc_error_id(),
                e1.clock_gating_table()
            ),
            (1, 0xe97b_6c01, 0x27, 0x41, 0x1c_c000)
        );

        // _nv046387rm: 0x2_1d68 bit 0/1 clear -> NVENC0 (0x100) / NVENC1 (0x800).
        for (fuse, exp0, exp1, mask) in [
            (0x0, true, true, 0x900),
            (0x1, false, true, 0x800),
            (0x2, true, false, 0x100),
            (0x3, false, false, 0x0),
        ] {
            let mut io = Trace {
                fuse_word: fuse,
                ..Trace::default()
            };
            let p = probe_present_engines(&mut io).unwrap();
            assert_eq!((p.nvenc0, p.nvenc1, p.stock_mask), (exp0, exp1, mask));
            assert_eq!(
                (p.is_present(0), p.is_present(1), p.is_present(2)),
                (exp0, exp1, false)
            );
            assert_eq!(p.any_present(), exp0 || exp1);
        }
        let mut pri_bad = Trace {
            fuse_word: 0xbadf_5040,
            ..Trace::default()
        };
        assert_eq!(probe_present_engines(&mut pri_bad), Err(INVALID_STATE));

        // _nv046354rm class + param size validation, and _nv046422rm RC error ID mapping.
        assert_eq!(resolve_class_engine_desc(0xc2b7, 12, 0), Ok(0xe97b_6c00));
        assert_eq!(resolve_class_engine_desc(0xc2b7, 12, 1), Ok(0xe97b_6c01));
        assert_eq!(
            resolve_class_engine_desc(0xc2b7, 8, 0),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(resolve_class_engine_desc(0xc3b7, 12, 0), Err(INVALID_CLASS));
        assert_eq!(resolve_class_engine_desc(0xc2b7, 12, 2), Err(INVALID_CLASS));
        assert_eq!(rc_error_for_mc_engine(0, 0x26), Some(0x2f));
        assert_eq!(rc_error_for_mc_engine(1, 0x27), Some(0x41));
        assert_eq!(rc_error_for_mc_engine(0, 0x27), None);
        assert_eq!(rc_error_for_mc_engine(2, 0x28), None);

        // _nv046407rm -> _nv028543rm IRQ pending + PRI fault guards (IRQSTAT & IRQMASK), wait_idle, wait_for_halt.
        let mut irq_io = Trace {
            irqstat: 0x10,
            irqmask: 0x10,
            idlestate_polls: 2,
            cpuctl: falcon::CPUCTL_HALTED,
            cpuctl_halt_polls: 1,
            ..Trace::default()
        };
        assert_eq!(e0.is_interrupt_pending(&mut irq_io), Ok(true));
        irq_io.irqmask = 0x20;
        assert_eq!(e0.is_interrupt_pending(&mut irq_io), Ok(false));
        irq_io.irqmask = 0xbadf_0000;
        assert_eq!(e0.is_interrupt_pending(&mut irq_io), Err(INVALID_STATE));
        irq_io.irqstat = u32::MAX;
        assert_eq!(e0.is_interrupt_pending(&mut irq_io), Err(INVALID_STATE));
        let mut delays = Vec::new();
        assert_eq!(
            e0.wait_idle(&mut irq_io, 0, 10, |_| {}),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(e0.wait_idle(&mut irq_io, 4, 10, |d| delays.push(d)), Ok(0));
        assert_eq!(delays, [10, 10]);
        irq_io.idlestate_polls = 5;
        assert_eq!(
            e0.wait_idle(&mut irq_io, 2, 10, |_| {}),
            Err(falcon::TIMEOUT)
        );
        irq_io.idlestate_override = Some(0xbadf_5040);
        assert_eq!(e0.wait_idle(&mut irq_io, 2, 10, |_| {}), Err(INVALID_STATE));
        delays.clear();
        assert_eq!(
            e0.wait_for_halt(&mut irq_io, 0, 5, |_| {}),
            Err(INVALID_ARGUMENT)
        );
        assert_eq!(
            e0.wait_for_halt(&mut irq_io, 3, 5, |d| delays.push(d)),
            Ok(falcon::CPUCTL_HALTED)
        );
        assert_eq!(delays, [5]);
        // PRI fault with CPUCTL_HALTED bit 4 set must still fail closed with INVALID_STATE.
        irq_io.cpuctl = 0xbadf_5050;
        assert_eq!(
            e0.wait_for_halt(&mut irq_io, 2, 5, |_| {}),
            Err(INVALID_STATE)
        );
        irq_io.cpuctl = 0;
        assert_eq!(
            e0.wait_for_halt(&mut irq_io, 2, 5, |_| {}),
            Err(falcon::TIMEOUT)
        );
    }

    #[test]
    fn gp104_nvenc_engine_lifecycle_load_channel_rollback_and_unload() {
        assert!(Gp104NvencEngine::new(2).is_none());
        let segments =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x100, 0x100]), 0x200).unwrap();
        let cfg = Gp104NvencLoadConfig {
            reset_bit: 18,
            gpu_de0: 0x1234,
            skip_scrub: false,
            image_address: 0x3f00_0000,
            segments: &segments,
            version: 0,
        };

        // Pure caller validation (reset_bit >= 32, bad image_address, explicit 40-bit overflow) issues zero MMIO.
        let mut eng0 = Gp104NvencEngine::new(0).unwrap();
        for bad_cfg in [
            Gp104NvencLoadConfig {
                reset_bit: 32,
                ..cfg
            },
            Gp104NvencLoadConfig {
                image_address: 0,
                ..cfg
            },
            Gp104NvencLoadConfig {
                image_address: 0x1001,
                ..cfg
            },
            Gp104NvencLoadConfig {
                image_address: 1u64 << 40,
                version: 0x40,
                ..cfg
            },
            Gp104NvencLoadConfig {
                image_address: 1u64 << 49,
                version: 0x60,
                ..cfg
            },
        ] {
            let mut zero_io = Trace::with_ready(0x11);
            assert_eq!(
                eng0.state_load(&mut zero_io, bad_cfg, |_, _| Ok(())),
                Err(INVALID_ARGUMENT)
            );
            assert!(zero_io.ops.is_empty());
        }
        let mut unloaded_bad_bit = Trace::default();
        assert_eq!(
            eng0.state_unload(&mut unloaded_bad_bit, 32),
            Err(INVALID_ARGUMENT)
        );
        assert!(unloaded_bad_bit.ops.is_empty());

        // Fuse PRI fault and fused-off NVENC1 both fail before touching PMC_ENABLE.
        let mut eng1 = Gp104NvencEngine::new(1).unwrap();
        let mut pri_fuse_io = Trace {
            fuse_word: u32::MAX,
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng1.state_load(&mut pri_fuse_io, cfg, |_, _| Ok(())),
            Err(INVALID_STATE)
        );
        assert_eq!(pri_fuse_io.ops, [(false, GP104_NVENC_FUSE_REG, u32::MAX)]);
        let mut fused_io = Trace {
            fuse_word: 0x2,
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng1.state_load(&mut fused_io, cfg, |_, _| Ok(())),
            Err(NOT_SUPPORTED)
        );
        assert_eq!(fused_io.ops, [(false, GP104_NVENC_FUSE_REG, 0x2)]);

        // Post-reset failures (boot_framebuffer IMEM OUT_OF_RANGE, enable_ready_interface PRI fault,
        // clock-gating Err) all roll engine back into reset and leave loaded=false.
        let big_segs =
            ImageSegments::parse(&segment_bytes([0, 0x1100, 0x1100, 0x100]), 0x1200).unwrap();
        let mut imem_io = Trace::with_ready(0x11);
        assert_eq!(
            eng0.state_load(
                &mut imem_io,
                Gp104NvencLoadConfig {
                    segments: &big_segs,
                    ..cfg
                },
                |_, _| Ok(())
            ),
            Err(OUT_OF_RANGE)
        );
        assert!(!eng0.is_loaded() && (imem_io.pmc_enable & (1 << 18)) == 0);
        let mut ready_pri_io = Trace::with_ready(u32::MAX);
        assert_eq!(
            eng0.state_load(&mut ready_pri_io, cfg, |_, _| Ok(())),
            Err(INVALID_STATE)
        );
        assert!(!eng0.is_loaded() && (ready_pri_io.pmc_enable & (1 << 18)) == 0);
        let mut cg_fail_io = Trace::with_ready(0x11);
        assert_eq!(
            eng0.state_load(&mut cg_fail_io, cfg, |_, _| Err(INVALID_STATE)),
            Err(INVALID_STATE)
        );
        assert!(!eng0.is_loaded() && (cg_fail_io.pmc_enable & (1 << 18)) == 0);
        // DMATRFCMD PRI fault (0xbad0_0002 has bit 0 clear and bit 1 set) aborts boot and rolls back.
        let mut dmatrf_pri_io = Trace {
            dmatrf_override: Some(0xbad0_0002),
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng0.state_load(&mut dmatrf_pri_io, cfg, |_, _| Ok(())),
            Err(INVALID_STATE)
        );
        assert!(
            !eng0.is_loaded()
                && !eng0.needs_cleanup()
                && (dmatrf_pri_io.pmc_enable & (1 << 18)) == 0
        );

        let mut sticky_io = Trace {
            pmc_sticky_mask: 1 << 18,
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng0.state_load(&mut sticky_io, cfg, |_, _| Err(OUT_OF_RANGE)),
            Err(INVALID_STATE)
        );
        assert!(!eng0.is_loaded() && eng0.needs_cleanup() && eng0.active_reset_bit() == Some(18));
        // Pending cleanup blocks fresh load and mismatched unload bit with zero MMIO, then
        // retries hold_reset once sticky condition clears.
        let before_retry = sticky_io.ops.len();
        assert_eq!(
            eng0.state_load(&mut sticky_io, cfg, |_, _| Ok(())),
            Err(STATE_IN_USE)
        );
        assert_eq!(eng0.state_unload(&mut sticky_io, 19), Err(INVALID_ARGUMENT));
        assert_eq!(sticky_io.ops.len(), before_retry);
        assert_eq!(eng0.state_unload(&mut sticky_io, 18), Err(INVALID_STATE));
        assert!(eng0.needs_cleanup());
        sticky_io.pmc_sticky_mask = 0;
        eng0.state_unload(&mut sticky_io, 18).unwrap();
        assert!(
            !eng0.is_loaded()
                && !eng0.needs_cleanup()
                && eng0.active_reset_bit().is_none()
                && (sticky_io.pmc_enable & (1 << 18)) == 0
        );

        // NVENC1 happy path with explicit version=0x60 (49-bit DMA) + GP104_NVENC1_CG_TABLE.
        let mut io1 = Trace::with_ready(0x11);
        let mut cg1 = Vec::new();
        let cfg_49 = Gp104NvencLoadConfig {
            image_address: (0x15au64 << 40) | 0x4000_0000,
            version: 0x60,
            ..cfg
        };
        eng1.state_load(&mut io1, cfg_49, |_, table| {
            cg1.push(table);
            Ok(())
        })
        .unwrap();
        assert!(eng1.is_loaded() && cg1 == [GP104_NVENC1_CG_TABLE]);
        assert!(io1.ops.contains(&(true, 0x1cc128, 0x15a)));
        // Mismatched unload reset_bit is rejected before MMIO without clearing bit 18.
        let before_mismatch = io1.ops.len();
        assert_eq!(eng1.state_unload(&mut io1, 19), Err(INVALID_ARGUMENT));
        assert_eq!(io1.ops.len(), before_mismatch);
        assert!(eng1.is_loaded() && (io1.pmc_enable & (1 << 18)) != 0);
        eng1.state_unload(&mut io1, 18).unwrap();
        assert!(!eng1.is_loaded() && (io1.pmc_enable & (1 << 18)) == 0);

        // NVENC0 StateLoad -> duplicate load refused -> 0xc2b7 channel alloc/overflow/free -> unload.
        let mut io = Trace::with_ready(0x11);
        let mut cg_tables = Vec::new();
        eng0.state_load(&mut io, cfg, |_, table| {
            cg_tables.push(table);
            Ok(())
        })
        .unwrap();
        assert!(eng0.is_loaded() && cg_tables == [GP104_NVENC0_CG_TABLE]);
        assert_eq!(
            eng0.state_load(&mut io, cfg, |_, _| Ok(())),
            Err(STATE_IN_USE)
        );
        assert_eq!(eng0.alloc_channel(0xc2b7, 8, 0), Err(INVALID_ARGUMENT));
        assert_eq!(eng0.alloc_channel(0xc2b7, 12, 1), Err(INVALID_ARGUMENT));
        assert_eq!(eng0.alloc_channel(0xc3b7, 12, 0), Err(INVALID_CLASS));
        assert_eq!(eng0.alloc_channel(0xc2b7, 12, 2), Err(INVALID_CLASS));
        assert_eq!(eng0.alloc_channel(0xc2b7, 12, 0), Ok(1));
        assert_eq!(eng0.alloc_count(), 1);
        eng0.alloc_count = u32::MAX;
        assert_eq!(
            eng0.alloc_channel(0xc2b7, 12, 0),
            Err(INSUFFICIENT_RESOURCES)
        );
        assert_eq!(eng0.alloc_count(), u32::MAX);
        eng0.alloc_count = 1;
        assert_eq!(eng0.state_unload(&mut io, 18), Err(STATE_IN_USE));
        assert_eq!(eng0.free_channel(), Ok(0));
        assert_eq!(eng0.free_channel(), Err(INVALID_STATE));

        // Bad/mismatched reset_bit, PRI faults on PMC_ENABLE (initial, RMW, verify), and sticky
        // PMC_ENABLE during loaded unload all preserve loaded=true without writing PRI words.
        assert_eq!(eng0.state_unload(&mut io, 32), Err(INVALID_ARGUMENT));
        assert_eq!(eng0.state_unload(&mut io, 19), Err(INVALID_ARGUMENT));
        assert!(eng0.is_loaded());
        for fault_read in [1, 2, 3] {
            let mut pri_unload = Trace {
                pmc_enable: 1 << 18,
                pmc_fault_on_read: Some((fault_read, 0xbad0_0000)),
                ..Trace::default()
            };
            assert_eq!(eng0.state_unload(&mut pri_unload, 18), Err(INVALID_STATE));
            assert!(!eng0.is_loaded() && eng0.needs_cleanup());
            assert_eq!(eng0.alloc_channel(0xc2b7, 12, 0), Err(INVALID_STATE));
            assert!(!pri_unload
                .ops
                .iter()
                .any(|&(w, r, v)| w && r == 0x200 && is_pri_fault_word(v)));
        }
        io.pmc_sticky_mask = 1 << 18;
        assert_eq!(eng0.state_unload(&mut io, 18), Err(INVALID_STATE));
        assert!(!eng0.is_loaded() && eng0.needs_cleanup());
        assert_eq!(eng0.alloc_channel(0xc2b7, 12, 0), Err(INVALID_STATE));
        io.pmc_sticky_mask = 0;
        eng0.state_unload(&mut io, 18).unwrap();
        assert!(!eng0.is_loaded() && eng0.active_reset_bit().is_none());
        assert_eq!(eng0.alloc_channel(0xc2b7, 12, 0), Err(INVALID_STATE));
        let before = io.ops.len();
        eng0.state_unload(&mut io, 18).unwrap();
        assert_eq!(io.ops.len(), before);
    }

    #[test]
    fn gp104_nvenc_hold_reset_clears_pmc_despite_itfen_pri_fault() {
        let e0 = EngineRegisters::for_instance(0).unwrap();
        let mut io = Trace {
            itfen: 0xbad0_0000,
            pmc_enable: 1 << 18,
            ..Trace::default()
        };
        assert_eq!(e0.hold_reset(&mut io, 18), Ok(()));
        assert_eq!(io.pmc_enable & (1 << 18), 0);
        // The PRI-fault ITFEN word is never written back.
        assert!(!io.ops.iter().any(|&(w, r, _)| w && r == 0x1c8048));
        assert!(io
            .ops
            .contains(&(true, e0.falcon() + falcon::IRQMCLR, u32::MAX)));
    }

    #[test]
    fn gp104_nvenc_hold_reset_disables_itfen_from_single_read() {
        let e0 = EngineRegisters::for_instance(0).unwrap();
        let mut io = Trace {
            itfen: 0x3,
            pmc_enable: 1 << 18,
            ..Trace::default()
        };
        assert_eq!(e0.hold_reset(&mut io, 18), Ok(()));
        assert_eq!(io.pmc_enable & (1 << 18), 0);
        // ITFEN is read once and the disable write is computed from that value.
        let itfen_reads = io
            .ops
            .iter()
            .filter(|&&(w, r, _)| !w && r == 0x1c8048)
            .count();
        assert_eq!(itfen_reads, 1);
        assert!(io.ops.contains(&(true, 0x1c8048, 0x0)));
    }

    #[test]
    fn gp104_nvenc_state_load_opening_hold_reset_failure_sets_cleanup_pending() {
        let segments =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x100, 0x100]), 0x200).unwrap();
        let cfg = Gp104NvencLoadConfig {
            reset_bit: 18,
            gpu_de0: 0x1234,
            skip_scrub: false,
            image_address: 0x3f00_0000,
            segments: &segments,
            version: 0,
        };

        // Already-enabled sticky PMC_ENABLE fails the opening hold_reset and retains cleanup_pending.
        let mut eng = Gp104NvencEngine::new(0).unwrap();
        let mut sticky = Trace {
            pmc_enable: 1 << 18,
            pmc_sticky_mask: 1 << 18,
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng.state_load(&mut sticky, cfg, |_, _| Ok(())),
            Err(INVALID_STATE)
        );
        assert!(!eng.is_loaded() && eng.needs_cleanup() && eng.active_reset_bit() == Some(18));
        assert_eq!(
            eng.state_load(&mut sticky, cfg, |_, _| Ok(())),
            Err(STATE_IN_USE)
        );
        sticky.pmc_sticky_mask = 0;
        eng.state_unload(&mut sticky, 18).unwrap();
        assert!(
            !eng.is_loaded()
                && !eng.needs_cleanup()
                && eng.active_reset_bit().is_none()
                && (sticky.pmc_enable & (1 << 18)) == 0
        );

        // Opening PMC_ENABLE PRI fault also retains cleanup_pending until a later unload verifies reset.
        let mut pri_fault = Trace {
            pmc_enable: 1 << 18,
            pmc_fault_on_read: Some((1, 0xbad0_0000)),
            ..Trace::with_ready(0x11)
        };
        assert_eq!(
            eng.state_load(&mut pri_fault, cfg, |_, _| Ok(())),
            Err(INVALID_STATE)
        );
        assert!(!eng.is_loaded() && eng.needs_cleanup() && eng.active_reset_bit() == Some(18));
        pri_fault.pmc_fault_on_read = None;
        eng.state_unload(&mut pri_fault, 18).unwrap();
        assert!(
            !eng.is_loaded()
                && !eng.needs_cleanup()
                && eng.active_reset_bit().is_none()
                && (pri_fault.pmc_enable & (1 << 18)) == 0
        );
    }

    #[test]
    fn gp104_nvenc_state_load_uncached_version_enforces_40bit_ceiling() {
        let segments =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x100, 0x100]), 0x200).unwrap();
        let cross =
            ImageSegments::parse(&segment_bytes([0, 0x100, 0x1000, 0x200]), 0x1200).unwrap();
        let mut eng = Gp104NvencEngine::new(1).unwrap();

        // cfg.version == 0 resolves hw_version <= 0x5f (both hwcfg1 == 4 -> 0x40 and hwcfg1 == 0 -> 0x00)
        // and rejects 40-bit-overflowing DMA ranges before touching Falcon DMA/IMEM, rolling back PMC_ENABLE.
        for (hwcfg1, addr, segs) in [
            (4u32, 1u64 << 40, &segments),
            (4u32, (1u64 << 40) - 0x1000, &cross),
            (0u32, 1u64 << 40, &segments),
        ] {
            let mut io = Trace {
                hwcfg1,
                ..Trace::with_ready(0x11)
            };
            let cfg = Gp104NvencLoadConfig {
                reset_bit: 18,
                gpu_de0: 0x1234,
                skip_scrub: false,
                image_address: addr,
                segments: segs,
                version: 0,
            };
            assert_eq!(
                eng.state_load(&mut io, cfg, |_, _| Ok(())),
                Err(INVALID_ARGUMENT)
            );
            assert!(
                !eng.is_loaded()
                    && !eng.needs_cleanup()
                    && eng.active_reset_bit().is_none()
                    && (io.pmc_enable & (1 << 18)) == 0
            );
            assert!(!io
                .ops
                .iter()
                .any(|&(_, r, _)| r == 0x1cc108 || r == 0x1cc110 || r == 0x1cc118));
        }

        // cfg.version == 0 with hwcfg1 == 6 (hw_version == 0x60 > 0x5f) permits a 49-bit address.
        let mut io49 = Trace {
            hwcfg1: 6,
            ..Trace::with_ready(0x11)
        };
        let cfg49 = Gp104NvencLoadConfig {
            reset_bit: 18,
            gpu_de0: 0x1234,
            skip_scrub: false,
            image_address: (0x15au64 << 40) | 0x4000_0000,
            segments: &segments,
            version: 0,
        };
        eng.state_load(&mut io49, cfg49, |_, _| Ok(())).unwrap();
        assert!(eng.is_loaded() && io49.ops.contains(&(true, 0x1cc128, 0x15a)));
        eng.state_unload(&mut io49, 18).unwrap();
    }

    #[test]
    fn gp104_nvenc_service_interrupt_matches_580_filtering_rc_and_partial_errors() {
        let e0 = EngineRegisters::for_instance(0).unwrap();
        let e1 = EngineRegisters::for_instance(1).unwrap();

        // Wrong mc_engine_idx fails before touching BAR0.
        let mut wrong_io = Trace::default();
        let err = e0
            .service_interrupt(&mut wrong_io, GP104_NVENC1_MC_ENGINE_IDX)
            .unwrap_err();
        assert_eq!(err.status, INVALID_ARGUMENT);
        assert_eq!(err.partial.acked, 0);
        assert!(wrong_io.ops.is_empty());

        // Non-host bits (masked out by IRQMASK or IRQDEST) are never cleared.
        let mut idle_io = Trace {
            irqstat: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0 | 0x01,
            irqmask: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqdest: 0x01,
            ..Trace::default()
        };
        let idle = e0
            .service_interrupt(&mut idle_io, GP104_NVENC0_MC_ENGINE_IDX)
            .unwrap();
        assert_eq!(
            idle,
            NvencInterruptOutcome {
                initial_pending: 0,
                acked: 0,
                rc_error: None,
                swgen0: false,
                swgen1: false,
                remaining_pending: Some(0),
            }
        );
        assert!(!idle_io.ops.iter().any(|&(w, _, _)| w));
        assert_eq!(idle_io.ops.len(), 3);

        // SWGEN0/SWGEN1 clear without emitting an RC error; IRQDEST-only masked EXTERR stays set.
        let mut sw_io = Trace {
            irqstat: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1 | FALCON_IRQ_EXTERR,
            irqmask: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1 | FALCON_IRQ_EXTERR,
            irqdest: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1,
            ..Trace::default()
        };
        let sw = e0
            .service_interrupt(&mut sw_io, GP104_NVENC0_MC_ENGINE_IDX)
            .unwrap();
        assert_eq!(
            sw,
            NvencInterruptOutcome {
                initial_pending: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1,
                acked: FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1,
                rc_error: None,
                swgen0: true,
                swgen1: true,
                remaining_pending: Some(0),
            }
        );
        assert_eq!(sw_io.irqstat, FALCON_IRQ_EXTERR);
        assert!(sw_io
            .ops
            .contains(&(true, 0x1c8004, FALCON_IRQ_SWGEN0 | FALCON_IRQ_SWGEN1)));

        // HALT on NVENC0 reports Xid 47 (0x2f); non-zero remaining_pending is surfaced.
        let mut h0_io = Trace {
            irqstat: FALCON_IRQ_HALT,
            irqmask: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqdest: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqstat_after_clear: Some(FALCON_IRQ_SWGEN0),
            ..Trace::default()
        };
        let h0 = e0
            .service_interrupt(&mut h0_io, GP104_NVENC0_MC_ENGINE_IDX)
            .unwrap();
        assert_eq!(
            h0,
            NvencInterruptOutcome {
                initial_pending: FALCON_IRQ_HALT,
                acked: FALCON_IRQ_HALT,
                rc_error: Some(GP104_NVENC0_RC_ERROR_ID),
                swgen0: false,
                swgen1: false,
                remaining_pending: Some(FALCON_IRQ_SWGEN0),
            }
        );
        assert!(h0_io.ops.contains(&(true, 0x1c8004, FALCON_IRQ_HALT)));
        // EXTERR on NVENC1 reports Xid 65 (0x41).
        let mut h1_io = Trace {
            irqstat: FALCON_IRQ_EXTERR | FALCON_IRQ_SWGEN1,
            irqmask: FALCON_IRQ_EXTERR | FALCON_IRQ_SWGEN1,
            irqdest: FALCON_IRQ_EXTERR | FALCON_IRQ_SWGEN1,
            ..Trace::default()
        };
        let h1 = e1
            .service_interrupt(&mut h1_io, GP104_NVENC1_MC_ENGINE_IDX)
            .unwrap();
        assert_eq!(h1.rc_error, Some(GP104_NVENC1_RC_ERROR_ID));
        assert!(h1.swgen1 && h1.remaining_pending == Some(0));
        assert!(h1_io
            .ops
            .contains(&(true, 0x1cc004, FALCON_IRQ_EXTERR | FALCON_IRQ_SWGEN1)));

        // PRI fault on IRQSTAT, IRQMASK, or IRQDEST fails closed without clearing IRQSCLR.
        for (stat, mask, dest) in [
            (0xbadf_5000, u32::MAX, u32::MAX),
            (FALCON_IRQ_HALT, u32::MAX, FALCON_IRQ_HALT),
            (FALCON_IRQ_HALT, FALCON_IRQ_HALT, 0xbadf_5000),
        ] {
            let mut pre_fault = Trace {
                irqstat: stat,
                irqmask: mask,
                irqdest: dest,
                ..Trace::default()
            };
            let pre_err = e0
                .service_interrupt(&mut pre_fault, GP104_NVENC0_MC_ENGINE_IDX)
                .unwrap_err();
            assert_eq!(pre_err.status, INVALID_STATE);
            assert_eq!(pre_err.partial.acked, 0);
            assert!(!pre_fault.ops.iter().any(|&(w, _, _)| w));
        }

        // Write error on IRQSCLR preserves initial_pending without claiming acked/rc_error.
        let mut wr_fault = Trace {
            irqstat: FALCON_IRQ_HALT,
            irqmask: FALCON_IRQ_HALT,
            irqdest: FALCON_IRQ_HALT,
            fail_irqsclr: true,
            ..Trace::default()
        };
        let wr_err = e0
            .service_interrupt(&mut wr_fault, GP104_NVENC0_MC_ENGINE_IDX)
            .unwrap_err();
        assert_eq!(wr_err.status, INVALID_STATE);
        assert_eq!(wr_err.partial.initial_pending, FALCON_IRQ_HALT);
        assert_eq!(wr_err.partial.acked, 0);
        assert_eq!(wr_err.partial.rc_error, None);
        assert_eq!(wr_err.partial.remaining_pending, None);

        // Mid-service PRI fault on remaining-pending re-read preserves acked & rc_error.
        let mut mid_fault = Trace {
            irqstat: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqmask: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqdest: FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0,
            irqstat_after_clear: Some(0xbadf_5000),
            ..Trace::default()
        };
        let mid_err = e0
            .service_interrupt(&mut mid_fault, GP104_NVENC0_MC_ENGINE_IDX)
            .unwrap_err();
        assert_eq!(mid_err.status, INVALID_STATE);
        assert_eq!(mid_err.partial.acked, FALCON_IRQ_HALT | FALCON_IRQ_SWGEN0);
        assert_eq!(mid_err.partial.rc_error, Some(GP104_NVENC0_RC_ERROR_ID));
        assert!(mid_err.partial.swgen0);
        assert_eq!(mid_err.partial.remaining_pending, None);
    }

    #[derive(Default)]
    struct ClockGatingTrace {
        writes: Vec<(u32, u32)>,
        feature_queries: Vec<(u32, u32)>,
        feature_records: Vec<(u32, u32, bool)>,
        feature_state_val: u32,
        fail_query: Option<(u32, u32)>,
        fail_w: Option<u32>,
        fail_w_status: Option<NvStatus>,
    }

    impl RegisterIo for ClockGatingTrace {
        fn read32(&mut self, _register: u32) -> Result<u32, NvStatus> {
            Err(INVALID_STATE)
        }
        fn write32(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_w == Some(register) {
                return Err(self.fail_w_status.unwrap_or(INVALID_STATE));
            }
            self.writes.push((register, value));
            Ok(())
        }
    }

    impl ClockGatingServices for ClockGatingTrace {
        fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
            self.feature_queries.push((feature, descriptor));
            if self.fail_query == Some((feature, descriptor)) {
                return Err(INVALID_STATE);
            }
            Ok(self.feature_state_val)
        }
        fn record_feature(
            &mut self,
            feature: u32,
            descriptor: u32,
            enabled: bool,
        ) -> Result<(), NvStatus> {
            self.feature_records.push((feature, descriptor, enabled));
            Ok(())
        }
        fn nv042890(&mut self) -> Result<bool, NvStatus> {
            Ok(false)
        }
        fn nv042924(&mut self) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
        fn nv042925(&mut self) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
        fn child_slot_118(&mut self, _enabled: bool) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
        fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
            Err(INVALID_STATE)
        }
        fn graphics_select(&mut self) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
        fn graphics_write32(&mut self, _register: u32, _value: u32) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
        fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
            Err(INVALID_STATE)
        }
        fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
            Err(INVALID_STATE)
        }
    }

    #[test]
    fn load_clock_gating_matches_gp104_tables_and_fails_closed() {
        let cg_in = ClockGatingInputs {
            gpu_22c8: None,
            gpu_6d41: false,
        };
        let desc = GP104_NVENC_ENGDESC_BASE;
        let (f_blcg, f_slcg) = (clock_gating::FEATURE_BLCG, clock_gating::FEATURE_SLCG);

        let enc0_blcg = [(0x1c_8f20, 0xc042)];
        let enc0_slcg = [
            (0x1c_8134, 0x2_0008),
            (0x1c_8874, 0),
            (0x1c_8f24, 0),
            (0x1c_9200, u32::MAX),
            (0x1c_9204, u32::MAX),
            (0x1c_9208, u32::MAX),
        ];
        let enc1_blcg = [(0x1c_cf20, 0xc042)];
        let enc1_slcg = [
            (0x1c_c134, 0x2_0008),
            (0x1c_c874, 0),
            (0x1c_cf24, 0),
            (0x1c_d200, u32::MAX),
            (0x1c_d204, u32::MAX),
            (0x1c_d208, u32::MAX),
        ];

        // NVENC0 and NVENC1 via EngineRegisters::load_clock_gating write BLCG then SLCG.
        for (inst, blcg, slcg) in [
            (0u32, enc0_blcg.as_slice(), enc0_slcg.as_slice()),
            (1u32, enc1_blcg.as_slice(), enc1_slcg.as_slice()),
        ] {
            let mut cg = ClockGatingTrace::default();
            EngineRegisters::for_instance(inst)
                .unwrap()
                .load_clock_gating(&mut cg, cg_in)
                .unwrap();
            assert_eq!(cg.writes, [blcg, slcg].concat());
            assert_eq!(cg.feature_queries, [(f_blcg, desc), (f_slcg, desc)]);
            assert_eq!(
                cg.feature_records,
                [(f_blcg, desc, true), (f_slcg, desc, true)]
            );
        }

        // Disabled feature state (1) selects zero for BLCG and second column for SLCG.
        let mut cg_dis = ClockGatingTrace {
            feature_state_val: 1,
            ..ClockGatingTrace::default()
        };
        load_clock_gating(&mut cg_dis, cg_in, 0).unwrap();
        assert_eq!(
            cg_dis.writes,
            [
                (0x1c_8f20, 0),
                (0x1c_8134, 0x3_fffe),
                (0x1c_8874, 0xf),
                (0x1c_8f24, 0x1ffe),
                (0x1c_9200, u32::MAX),
                (0x1c_9204, u32::MAX),
                (0x1c_9208, u32::MAX),
            ]
        );
        assert_eq!(cg_dis.feature_records, [(f_blcg, desc, false)]);

        // Suppression flags skip BLCG (byte_183) or SLCG (byte_184) independently.
        let suppressed = |byte_183, byte_184| ClockGatingInputs {
            gpu_22c8: Some(clock_gating::Object22c8 {
                ptr_11c0: false,
                byte_269: false,
                byte_280: false,
                child_11d8: Some(clock_gating::Child11d8 {
                    byte_183,
                    byte_184,
                    byte_189: false,
                    byte_18b: false,
                }),
            }),
            gpu_6d41: false,
        };
        let mut cg_no_blcg = ClockGatingTrace::default();
        load_clock_gating(&mut cg_no_blcg, suppressed(true, false), 1).unwrap();
        assert_eq!(cg_no_blcg.writes, enc1_slcg);
        assert_eq!(cg_no_blcg.feature_queries, [(f_slcg, desc)]);
        assert_eq!(cg_no_blcg.feature_records, [(f_slcg, desc, true)]);

        let mut cg_no_slcg = ClockGatingTrace::default();
        load_clock_gating(&mut cg_no_slcg, suppressed(false, true), 1).unwrap();
        assert_eq!(cg_no_slcg.writes, enc1_blcg);
        assert_eq!(cg_no_slcg.feature_queries, [(f_blcg, desc)]);
        assert_eq!(cg_no_slcg.feature_records, [(f_blcg, desc, true)]);

        // NVENC2 (0x1d_0000) is mapped on GP104 but has no BLCG/SLCG rows: clean no-op.
        let mut cg_enc2 = ClockGatingTrace::default();
        load_clock_gating(&mut cg_enc2, cg_in, 2).unwrap();
        assert!(cg_enc2.writes.is_empty());
        assert!(cg_enc2.feature_queries.is_empty());
        assert!(cg_enc2.feature_records.is_empty());

        // Instances that would overflow `(instance + 0x72) << 14` fail closed without aliasing.
        for bad_instance in [0x3_ff8e, 1u32 << 18, 0x4000_0000, u32::MAX] {
            let mut cg_bad = ClockGatingTrace::default();
            assert_eq!(
                load_clock_gating(&mut cg_bad, cg_in, bad_instance),
                Err(INVALID_ARGUMENT)
            );
            assert!(cg_bad.writes.is_empty());
            assert!(cg_bad.feature_queries.is_empty());
        }

        // BLCG query/write errors still run SLCG, then fail closed returning the first error.
        let mut cg_q_err = ClockGatingTrace {
            fail_query: Some((f_blcg, desc)),
            ..ClockGatingTrace::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_q_err, cg_in, 0),
            Err(INVALID_STATE)
        );
        assert_eq!(cg_q_err.writes, enc0_slcg);
        assert_eq!(cg_q_err.feature_queries, [(f_blcg, desc), (f_slcg, desc)]);
        assert_eq!(cg_q_err.feature_records, [(f_slcg, desc, true)]);

        let mut cg_blcg_err = ClockGatingTrace {
            fail_w: Some(0x1c_8f20),
            ..ClockGatingTrace::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_blcg_err, cg_in, 0),
            Err(INVALID_STATE)
        );
        assert_eq!(cg_blcg_err.writes, enc0_slcg);
        assert_eq!(
            cg_blcg_err.feature_queries,
            [(f_blcg, desc), (f_slcg, desc)]
        );
        assert_eq!(
            cg_blcg_err.feature_records,
            [(f_blcg, desc, true), (f_slcg, desc, true)]
        );

        let mut cg_slcg_err = ClockGatingTrace {
            fail_w: Some(0x1c_c134),
            ..ClockGatingTrace::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_slcg_err, cg_in, 1),
            Err(INVALID_STATE)
        );
        assert_eq!(cg_slcg_err.writes, enc1_blcg);
        assert_eq!(
            cg_slcg_err.feature_queries,
            [(f_blcg, desc), (f_slcg, desc)]
        );

        // When both BLCG and SLCG fail with distinct statuses, both are attempted
        // and the BLCG error is returned.
        let mut cg_both_err = ClockGatingTrace {
            fail_query: Some((f_blcg, desc)),
            fail_w: Some(0x1c_8134),
            fail_w_status: Some(NOT_SUPPORTED),
            ..ClockGatingTrace::default()
        };
        assert_eq!(
            load_clock_gating(&mut cg_both_err, cg_in, 0),
            Err(INVALID_STATE)
        );
        assert!(cg_both_err.writes.is_empty());
        assert_eq!(
            cg_both_err.feature_queries,
            [(f_blcg, desc), (f_slcg, desc)]
        );

        // EngineRegisters::clock_gating_table shares encode_clock_gating_table.
        assert_eq!(
            EngineRegisters::for_instance(0)
                .unwrap()
                .clock_gating_table(),
            encode_clock_gating_table(0).unwrap()
        );
        assert_eq!(
            EngineRegisters::for_instance(1)
                .unwrap()
                .clock_gating_table(),
            encode_clock_gating_table(1).unwrap()
        );
        assert_eq!(encode_clock_gating_table(2), Some(0x1d_0000));
        assert_eq!(encode_clock_gating_table(0x3_ff8e), None);
    }
}
