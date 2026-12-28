//! GV100 MemorySystem Load step that runs an HS Falcon image on NVDEC.
//!
//! Original call chain, all bound for chip HAL 0x23 by _nv005936rm:
//! MemorySystem Load _nv045893rm calls MemorySystem+c68 (_nv045171rm), which
//! asks MemorySystem+cb8 (_nv045404rm, `scrub_predicate`) and, when that is
//! true, calls MemorySystem+c78 (_nv045174rm, `run`) and discards its status.
//! Later in the same Load, _nv045889rm calls MemorySystem+e98 (_nv044383rm,
//! `vpr_range_write`).
//!
//! `run` covers, in order: MemorySystem+dc8 (_nv044493rm), the image
//! preparation _nv018167rm (bundle and tag selection, unpack), the signature
//! placement _nv016965rm, the direct loader at Falcon+228 (_nv028570rm) with
//! Falcon+220 (_nv028574rm), the Falcon reset at +128 (_nv028679rm,
//! _nv028678rm, _nv028467rm twice), the OBJMC functions that reset reaches
//! (+158 _nv043619rm, +150 _nv043634rm, +188 _nv043603rm, +190 _nv043639rm
//! with _nv041568rm), _nv028539rm, _nv028746rm, _nv028484rm, Falcon+1a0
//! (_nv028785rm with _nv059506rm and the condition _nv055400rm), the NVDEC
//! function at +1e0 (_nv046984rm, the two clock-gating table loads of
//! `clock_gating`), _nv028445rm, the IMEM writer _nv028523rm
//! (`falcon_imem::load`), the DMEM writer _nv028456rm reached through
//! Falcon+1e0 (_nv028457rm), the start at Falcon+1c8 (_nv028764rm), and the
//! wait MemorySystem+c80 (_nv046026rm with _nv028782rm).
//!
//! Only the path a GV100 takes is implemented. The following original
//! branches return `Error::Unsupported` instead of being guessed:
//! - NVDEC+423 set together with a true result of the GPU+20c8 function at
//!   +270: the original then uses the bundle at NVDEC+268 and Falcon+230
//!   (_nv028567rm). The GV100 property initializer _nv005811rm stores zero
//!   at +423.
//! - An MC engine index of 0xd or 0x31, which _nv043619rm maps through other
//!   OBJMC functions. They are not Falcon engines.
//!
//! Fixed by the GV100 function tables and therefore not inputs: GPU+3b0
//! (_nv030929rm) returns zero, Falcon+370 (_nv028766rm) is empty, Falcon+378
//! (_nv028612rm) and +388 (_nv028734rm) return zero, Falcon+1d0
//! (_nv028761rm) and +1d8 (_nv028461rm) return one, OBJACR+370 (_nv016945rm)
//! returns zero, OBJSEC2+438 (_nv055811rm) returns zero, MemorySystem+cc0
//! (_nv045387rm) returns one, MemorySystem+c88 (_nv045113rm) returns
//! 0x3567e0, and _nv049819rm is empty.
//!
//! Not modelled: diagnostics, a second run with the prepared image still
//! cached at NVDEC+498 (the original then skips the selection reads), more
//! than one GPU in the broadcast loop (GPU+cac other than 0x20), and the
//! Falcon reset branch for an engine without a configuration record
//! (Falcon+544 clear) or without OBJMC.
use super::{
    clock_gating, falcon_imem,
    firmware_pack::{Pack, Record},
    firmware_signature,
    firmware_unpack::{self, Limits, Role, Workspace},
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

/// Falcon register bases the NVDEC function at +3c8 (_nv046934rm) reports.
pub const NVDEC_BASE: u32 = 0x8_4000;
pub const NVDEC_BASE2: u32 = 0x8_4600;
/// Engine descriptor _nv046468rm stores at Falcon+5ec for NVDEC instance 0.
pub const NVDEC_ENGINE: u32 = 0x8f99_e100;
/// Clock-gating table _nv046984rm loads after the reset.
pub const NVDEC_TABLE: u32 = 0x8_4000;
/// Bundle returned by the NVDEC function at +260 (_nv018230rm).
pub const BUNDLE_260: u32 = 0x114_6eb0;
/// Bundle returned by the NVDEC function at +270 (_nv018224rm), used when
/// `MemorySystem::byte_8cc5` is set.
pub const BUNDLE_270: u32 = 0x114_6be8;
/// MemorySystem+c88 (_nv045113rm): microseconds allowed for the halt.
pub const HALT_TIMEOUT_US: u32 = 0x35_67e0;
/// Flags _nv046026rm passes to _nv059509rm.
pub const HALT_TIMEOUT_FLAGS: u32 = 4;
/// Source lines passed to _nv059505rm by _nv028782rm and _nv028785rm.
pub const HALT_CHECK_LINE: u32 = 0x76;
pub const SCRUB_CHECK_LINE: u32 = 0x56;
/// Status of _nv059505rm that ends a wait.
pub const TIMEOUT: NvStatus = NvStatus(0x65);
/// Status when the GPU+2080 object is missing or disabled.
pub const NO_ENGINE: NvStatus = NvStatus(0x40);
/// Status _nv046026rm returns when the VPR is still enabled after the run.
pub const VPR_STILL_ENABLED: NvStatus = NvStatus(0x40);
/// Status of the DMEM writer for an empty or unaligned transfer.
pub const DMEM_ARGUMENT: NvStatus = NvStatus(0x1f);
/// Bit of the Load flags that makes _nv046026rm skip the VPR check.
pub const LOAD_FLAG_SKIP_VPR_CHECK: u32 = 0x20;
/// Length of the OBJMC engine list.
pub const ENGINE_BITS: u32 = 0xb3;
/// Engine descriptor class for which _nv028467rm skips the interrupt setup.
pub const ENGINE_11CE10: u32 = 0x11_ce10;

pub const PMC_ENABLE: u32 = 0x200;
pub const VPR_INDEX: u32 = 0x10_0cd0;
pub const VPR_RANGE: u32 = 0x10_0cd8;
pub const REG_1180F4: u32 = 0x11_80f4;
pub const REG_1180FC: u32 = 0x11_80fc;
/// Read by the NVDEC function at +3d8 (_nv046969rm); bit 0 clear selects the
/// tags 0x24 and 0x19.
pub const REG_21644: u32 = 0x2_1644;
/// Read by _nv052308rm; bit 20 selects the tag 0xd signature.
pub const REG_10AC08: u32 = 0x10_ac08;

/// Falcon registers relative to `Falcon::base`.
pub const IRQMCLR: u32 = 0x14;
pub const MAILBOX0: u32 = 0x40;
pub const ITFEN: u32 = 0x48;
pub const REG_84: u32 = 0x84;
pub const CPUCTL: u32 = 0x100;
pub const BOOTVEC: u32 = 0x104;
pub const DMACTL: u32 = 0x10c;
pub const HWCFG1: u32 = 0x12c;
pub const CPUCTL_ALIAS: u32 = 0x130;
pub const DMEMC: u32 = 0x1c0;
pub const DMEMD: u32 = 0x1c4;
/// Register relative to `Falcon::base2` that _nv028445rm ors 0x80 into.
pub const BASE2_24: u32 = 0x24;

pub const CPUCTL_STARTCPU: u32 = 2;
pub const CPUCTL_HALTED: u32 = 0x10;
pub const CPUCTL_ALIAS_EN: u32 = 0x40;

/// A readable CPUCTL word that confirms the Falcon is halted.
pub fn cpuctl_is_halted(word: u32) -> bool {
    !super::bar0_poll::is_pri_fault_word(word) && word & CPUCTL_HALTED != 0
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A provider could not execute.
    Provider(NvStatus),
    /// An original branch this module does not implement.
    Unsupported,
    /// A record needs more room than the caller's buffer or a fixed field has.
    Buffer,
    /// A record's contents make the original read or write outside its data.
    Layout,
    /// The original calls through an object pointer that is null here.
    MissingObject,
    Unpack(firmware_unpack::Kind),
    Signature(firmware_signature::Error),
    Imem(falcon_imem::Error),
    /// The index field of 0x100cd0 did not read back within the caller's
    /// bound. The original retries without a bound.
    VprIndex,
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Provider(status)
    }
}

/// Services of other objects. Register offsets of the inherited `RegisterIo`
/// are BAR0 offsets.
pub trait Io: clock_gating::Services {
    /// The record _nv059509rm fills.
    type Timeout;
    /// _nv049598rm(microseconds).
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus>;
    /// _nv059492rm(gpu). Its result is discarded.
    fn timeout_reset(&mut self) -> Result<(), NvStatus>;
    /// _nv059509rm(GPU+1e08, record, microseconds, flags).
    fn timeout_start(&mut self, microseconds: u32, flags: u32) -> Result<Self::Timeout, NvStatus>;
    /// _nv059505rm(GPU+1e08, record, line): the executed status, 0x65 once
    /// the time has passed.
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus>;
    /// The FIFO function at +1b8 of the object _nv030608rm returns:
    /// (gpu, fifo, input type, input, output type, out). Used with types
    /// (0, 8) for the engine descriptor and (8, 6) for the PMC enable bit.
    /// The inner error is its executed status.
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus>;
    /// _nv031478rm(gpu, 0, 0, begin, name) around the per-GPU loops of
    /// _nv028467rm and _nv028785rm.
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus>;
    /// _nv043190rm(gpu, GPU+2310 object, Falcon+608): whether bit Falcon+608
    /// of that object's word at +198 is set.
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus>;
    /// The function at +270 of the GPU+20c8 object.
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus>;
    /// The function at +168 of the GPU+1e78 object with argument 0x67c: the
    /// BAR0 offset `scrub_predicate` reads when the VPR is enabled.
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus>;
    /// The GPU function at +3b8 (GV100 _nv030210rm), asked by _nv045506rm
    /// when GPU+91f is set.
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus>;
}

/// Bytes of the GPU object the routines test.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuFlags {
    /// Clear: the 0x100cd0 helper _nv045156rm returns zero without access.
    pub byte_915: bool,
    pub byte_917: bool,
    pub byte_918: bool,
    pub byte_919: bool,
    pub byte_926: bool,
}

/// The Falcon object at +18 of the NVDEC interface object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Falcon {
    /// +548 and +550, from the engine's function at +3c8.
    pub base: u32,
    pub base2: u32,
    /// +55c, a copy of GPU+de0 made by _nv028412rm; written to base+0x84.
    pub word_55c: u32,
    /// +5ec, the engine descriptor given to the FIFO.
    pub engine: u32,
    pub byte_3a0: bool,
    /// Set by `run` after the loader returns.
    pub byte_3a2: bool,
    pub byte_3a5: bool,
    /// Set: _nv028539rm also updates bit 0 of base+0x48.
    pub byte_3a6: bool,
    pub byte_3a7: bool,
    pub byte_3ab: bool,
    /// Set: _nv028467rm skips the interrupt setup before the reset.
    pub byte_3b4: bool,
    pub word_582: u16,
    pub byte_583: bool,
    pub byte_5d4: u8,
    pub byte_5d5: u8,
}

impl Falcon {
    /// The NVDEC Falcon of a GV100 as _nv021629rm and _nv046468rm leave it,
    /// for the fields this module reads. `gpu_de0` is the dword at GPU+de0.
    pub const fn gv100_nvdec(gpu_de0: u32) -> Self {
        Self {
            base: NVDEC_BASE,
            base2: NVDEC_BASE2,
            word_55c: gpu_de0,
            engine: NVDEC_ENGINE,
            byte_3a0: false,
            byte_3a2: false,
            byte_3a5: false,
            byte_3a6: false,
            byte_3a7: false,
            byte_3ab: false,
            byte_3b4: false,
            word_582: 0,
            byte_583: false,
            byte_5d4: 0,
            byte_5d5: 0,
        }
    }
}

/// The GPU+2080 object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nvdec {
    pub byte_50: bool,
    pub byte_423: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySystem {
    /// Set by _nv044493rm when bits 24:20 of 0x1180fc are at most 6.
    pub byte_8cc5: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inputs {
    pub nvdec: Option<Nvdec>,
    pub gpu: GpuFlags,
    pub clock: clock_gating::Inputs,
    /// Third argument of MemorySystem Load.
    pub load_flags: u32,
    /// Largest number of 32-bit words one IMEM transfer may write.
    pub max_imem_words: u32,
    /// Largest number of writes of one 0x100cd0 index before `VprIndex`.
    pub max_vpr_index_writes: u32,
}

/// What _nv044833rm (MemorySystem+ca0) stores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VprInfo {
    pub enabled: bool,
    pub start: u64,
    pub end: u64,
}

pub(super) fn rd<S: Io>(io: &mut S, falcon: &Falcon, offset: u32) -> Result<u32, NvStatus> {
    io.read32(falcon.base.wrapping_add(offset))
}

pub(super) fn wr<S: Io>(
    io: &mut S,
    falcon: &Falcon,
    offset: u32,
    value: u32,
) -> Result<(), NvStatus> {
    io.write32(falcon.base.wrapping_add(offset), value)
}

/// _nv045156rm(gpu, index): writes the index until the register's low two
/// bits read back equal to it.
fn vpr_index<S: Io>(io: &mut S, gpu: GpuFlags, index: u32, bound: u32) -> Result<u32, Error> {
    if !gpu.byte_915 || gpu.byte_918 {
        return Ok(0);
    }
    for _ in 0..bound {
        io.write32(VPR_INDEX, index)?;
        let value = io.read32(VPR_INDEX)?;
        if value & 3 == index {
            return Ok(if index.wrapping_sub(2) >= 2 {
                value >> 4
            } else {
                value & !0xf
            });
        }
    }
    Err(Error::VprIndex)
}

/// _nv044833rm, the MemorySystem function at +ca0.
pub fn vpr_info<S: Io>(io: &mut S, gpu: GpuFlags, bound: u32) -> Result<VprInfo, Error> {
    let start = u64::from(vpr_index(io, gpu, 0, bound)?) << 12;
    let end = u64::from(vpr_index(io, gpu, 1, bound)?) << 12 | 0xf_ffff;
    let enabled = vpr_index(io, gpu, 2, bound)? >> 4 & 1 != 0;
    Ok(VprInfo {
        enabled,
        start,
        end,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredicateInputs {
    /// Whether GPU+2080 is set, and its byte +50.
    pub nvdec: Option<Nvdec>,
    /// Whether GPU+2308 is set, and its byte +50.
    pub sec2_byte_50: Option<bool>,
    pub gpu: GpuFlags,
    pub gpu_90e: bool,
    pub gpu_914: bool,
    pub gpu_91f: bool,
    /// The word at GPU+4de4.
    pub gpu_4de4: u16,
    pub max_vpr_index_writes: u32,
}

/// The three MemorySystem fields _nv045506rm stores at +8be0, +8be8, +8bf0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range8be0 {
    pub valid: bool,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Predicate {
    pub run: bool,
    pub range: Range8be0,
}

/// _nv045506rm, the MemorySystem function at +ca8, with +cb0 (_nv045392rm).
fn range_8be0<S: Io>(io: &mut S, inputs: PredicateInputs) -> Result<Range8be0, Error> {
    let listed = io.read32(REG_1180FC)? >> 20 & 0x1f > 6;
    let size = if listed {
        (u64::from(io.read32(REG_1180F4)?) << 20) & 0xf_fff0_0000
    } else {
        if !inputs.gpu_91f {
            return Ok(Range8be0::default());
        }
        0
    };
    if inputs.gpu_91f && io.gpu_slot_3b8()? {
        return Ok(Range8be0::default());
    }
    if size == 0 {
        return Ok(Range8be0::default());
    }
    let start = u64::from(io.read32(REG_1180FC)? & 0xf_ffff) << 20;
    Ok(Range8be0 {
        valid: true,
        start,
        end: start.wrapping_add(size).wrapping_sub(1),
    })
}

/// _nv045404rm, the MemorySystem function at +cb8: whether MemorySystem+c68
/// runs the image.
///
/// The original calls through the GPU+2308 object without testing the
/// pointer; `sec2_byte_50` of `None` returns `MissingObject` at those points.
/// Whether that object's byte +50 is set only changes a diagnostic.
pub fn scrub_predicate<S: Io>(io: &mut S, inputs: PredicateInputs) -> Result<Predicate, Error> {
    let nvdec = inputs.nvdec.is_some_and(|nvdec| !nvdec.byte_50);
    let range = range_8be0(io, inputs)?;
    let done = |run| Ok(Predicate { run, range });
    if inputs.gpu_4de4 != 0 || inputs.gpu_90e {
        return done(false);
    }
    let info = vpr_info(io, inputs.gpu, inputs.max_vpr_index_writes)?;
    if !info.enabled {
        if inputs.gpu_914 {
            return done(false);
        }
        // OBJSEC2+438 is false and MemorySystem+cc0 is true on GV100.
        return match inputs.sec2_byte_50 {
            None if nvdec => Err(Error::MissingObject),
            _ => done(nvdec),
        };
    }
    if info.start > info.end && inputs.gpu_914 {
        return done(false);
    }
    let offset = io.fuse_register_67c()?;
    // A clear bit 0 only produces a diagnostic.
    io.read32(offset)?;
    if inputs.sec2_byte_50.is_none() {
        return Err(Error::MissingObject);
    }
    done(true)
}

/// _nv028539rm(gpu, falcon, first, second).
fn irq_mask<S: Io>(io: &mut S, falcon: &Falcon, first: bool, second: bool) -> Result<(), Error> {
    let old = rd(io, falcon, ITFEN)?;
    let mut new = old;
    if falcon.byte_3a6 {
        new = if first { new | 1 } else { new & !1 };
    }
    new = if second { new | 2 } else { new & !2 };
    if new != old {
        wr(io, falcon, ITFEN, new)?;
    }
    Ok(())
}

/// _nv028746rm(gpu, falcon, 0).
pub(super) fn interrupt_clear<S: Io>(io: &mut S, falcon: &Falcon) -> Result<(), Error> {
    io.delay_us(1)?;
    wr(io, falcon, IRQMCLR, u32::MAX)?;
    Ok(())
}

/// _nv043619rm for a list holding one engine: its PMC enable mask.
fn mc_mask<S: Io>(io: &mut S, index: u32) -> Result<u32, Error> {
    Ok(match index {
        1 => 0x1_0000,
        2 | 0x24 => 0x4000_0000,
        3 => 0x10_0000,
        4 => 0x100,
        0xe => 0x2000,
        0x2b => 8,
        0x2c => 0x2000_0000,
        0x4c => 0x800_0000,
        0x4d => 0x1000_0000,
        0x4e => 1,
        0x4f => 4,
        0x50 => 0x400_0000,
        9 | 0xc | 0xf..=0x17 | 0x23 | 0x26..=0x28 | 0x2f | 0x41 | 0x54 => {
            match io.fifo_lookup(8, index, 6)? {
                Ok(bit) => 1 << (bit & 31),
                Err(_) => 0,
            }
        }
        0xd | 0x31 => return Err(Error::Unsupported),
        _ => 0,
    })
}

/// _nv043634rm, the OBJMC function at +150, with +190.
fn mc_reset<S: Io>(io: &mut S, listed: Option<u32>, enable: bool) -> Result<(), Error> {
    let Some(index) = listed else {
        return Ok(());
    };
    let mask = mc_mask(io, index)?;
    if mask != 0 {
        let value = io.read32(PMC_ENABLE)?;
        io.write32(
            PMC_ENABLE,
            if enable { value | mask } else { value & !mask },
        )?;
        io.delay_us(2)?;
    }
    Ok(())
}

/// _nv055400rm: the condition _nv028785rm waits for.
pub(super) fn scrub_readback<S: Io>(io: &mut S, falcon: &Falcon) -> Result<(u32, bool), Error> {
    let word = rd(io, falcon, DMACTL)?;
    Ok((word, word & 6 == 0))
}

/// The two functions of the engine's interface vtable that _nv028467rm
/// calls on its OBJMC branch. The functions at +d0 (Falcon+378) and at +68
/// with a false argument do nothing for the engines implemented here.
pub(super) trait Engine<S: Io> {
    /// Interface vtable +c8, called before the engine is enabled and after
    /// it was disabled.
    fn slot_c8(&mut self, io: &mut S, falcon: &Falcon, inputs: &Inputs) -> Result<(), Error>;
    /// Interface vtable +68 with a true argument, after the reset.
    fn slot_68(&mut self, io: &mut S, inputs: &Inputs) -> Result<(), Error>;
}

/// NVDEC: +c8 is empty, +68 is _nv046984rm.
struct NvdecEngine;
impl<S: Io> Engine<S> for NvdecEngine {
    fn slot_c8(&mut self, _: &mut S, _: &Falcon, _: &Inputs) -> Result<(), Error> {
        Ok(())
    }
    fn slot_68(&mut self, io: &mut S, inputs: &Inputs) -> Result<(), Error> {
        clock_gating::load_blcg(io, inputs.clock, NVDEC_TABLE)?;
        clock_gating::load_slcg(io, inputs.clock, NVDEC_TABLE)?;
        Ok(())
    }
}

/// Falcon+1a0, _nv028785rm: waits for the memory scrub unless one of the
/// GPU bytes +917, +918, +919, +926 is set.
pub(super) fn scrub_wait<S: Io>(io: &mut S, falcon: &Falcon, gpu: GpuFlags) -> Result<(), Error> {
    if gpu.byte_917 || gpu.byte_918 || gpu.byte_919 || gpu.byte_926 {
        return Ok(());
    }
    io.gpu_section(true)?;
    let mailbox = rd(io, falcon, MAILBOX0)?;
    wr(io, falcon, MAILBOX0, mailbox)?;
    let mut timeout = io.timeout_start(0, 0)?;
    while !scrub_readback(io, falcon)?.1 {
        let status = io.timeout_check(&mut timeout, SCRUB_CHECK_LINE)?;
        if status != NvStatus::OK {
            if status == TIMEOUT {
                scrub_readback(io, falcon)?;
            }
            break;
        }
    }
    io.gpu_section(false)?;
    Ok(())
}

fn reset_phase<S: Io>(
    io: &mut S,
    falcon: &mut Falcon,
    inputs: &Inputs,
    hold: bool,
) -> Result<(), Error> {
    reset_phase_with(io, falcon, inputs, hold, &mut NvdecEngine)
}

/// _nv028467rm(gpu, falcon, hold) on its OBJMC branch.
pub(super) fn reset_phase_with<S: Io, E: Engine<S>>(
    io: &mut S,
    falcon: &mut Falcon,
    inputs: &Inputs,
    hold: bool,
    engine: &mut E,
) -> Result<(), Error> {
    let listed = match io.fifo_lookup(0, falcon.engine, 8)? {
        Ok(index) if index < ENGINE_BITS => Some(index),
        _ => None,
    };
    let mask = match listed {
        Some(index) => mc_mask(io, index)?,
        None => 0,
    };
    let enable = io.read32(PMC_ENABLE)?;
    if !hold {
        if enable & mask != 0 {
            if !falcon.byte_3b4 && falcon.engine >> 8 != ENGINE_11CE10 {
                irq_mask(io, falcon, false, false)?;
                interrupt_clear(io, falcon)?;
            }
            mc_reset(io, listed, false)?;
            engine.slot_c8(io, falcon, inputs)?;
            io.read32(PMC_ENABLE)?;
        }
        io.gpu_section(true)?;
        falcon.word_582 = 0;
        io.gpu_section(false)?;
        return Ok(());
    }
    engine.slot_c8(io, falcon, inputs)?;
    mc_reset(io, listed, true)?;
    // _nv028484rm.
    let config = rd(io, falcon, HWCFG1)?;
    if config >> 4 & 3 == 3 {
        falcon.byte_3a0 = true;
    }
    falcon.byte_5d5 = (config >> 4 & 3) as u8;
    let again = rd(io, falcon, HWCFG1)?;
    falcon.byte_3ab = config >> 30 & 1 != 0;
    falcon.byte_5d4 = (again << 4 | (again & 0xff) >> 6) as u8;
    scrub_wait(io, falcon, inputs.gpu)?;
    io.read32(PMC_ENABLE)?;
    wr(io, falcon, REG_84, falcon.word_55c)?;
    engine.slot_68(io, inputs)
}

/// _nv028574rm, the Falcon function at +220. `after` false resets the
/// engine through Falcon+128; true records whether the GPU+2310 object
/// manages this Falcon. The executed status is discarded by the loader.
pub fn falcon_slot_220<S: Io>(
    io: &mut S,
    falcon: &mut Falcon,
    inputs: &Inputs,
    after: bool,
) -> Result<NvStatus, Error> {
    falcon.byte_583 = false;
    if after {
        if io.lsfm_manages_falcon()? {
            return Ok(NvStatus::NOT_SUPPORTED);
        }
        falcon.byte_3a7 = true;
        falcon.byte_3a5 = false;
        return Ok(NvStatus::OK);
    }
    falcon.byte_3a5 = true;
    falcon.byte_3a7 = false;
    reset_phase(io, falcon, inputs, false)?;
    reset_phase(io, falcon, inputs, true)?;
    Ok(NvStatus::OK)
}

struct Relative<'a, S> {
    io: &'a mut S,
    base: u32,
}

impl<S: Io> RegisterIo for Relative<'_, S> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.io.read32(self.base.wrapping_add(offset))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.io.write32(self.base.wrapping_add(offset), value)
    }
}

/// _nv028523rm. An empty or unaligned transfer only logs in the original.
pub(super) fn imem<S: Io>(
    io: &mut S,
    falcon: &Falcon,
    source: &[u8],
    transfer: falcon_imem::Transfer,
    max_words: u32,
) -> Result<(), Error> {
    let mut relative = Relative {
        io,
        base: falcon.base,
    };
    match falcon_imem::load(&mut relative, source, transfer, max_words) {
        Ok(_) | Err(falcon_imem::Error::Empty | falcon_imem::Error::Unaligned) => Ok(()),
        Err(falcon_imem::Error::Transport { status, .. }) => Err(Error::Provider(status)),
        Err(error) => Err(Error::Imem(error)),
    }
}

/// _nv028456rm(gpu, falcon, destination, source, bytes, port 0, write).
fn dmem<S: Io>(
    io: &mut S,
    falcon: &Falcon,
    destination: u32,
    source: &[u8],
    bytes: u32,
) -> Result<NvStatus, Error> {
    if bytes == 0 || destination & 3 != 0 {
        return Ok(DMEM_ARGUMENT);
    }
    let source = source.get(..bytes as usize).ok_or(Error::Layout)?;
    wr(io, falcon, DMEMC, destination & 0xfffc | 0x0100_0000)?;
    let (words, rest) = source.as_chunks::<4>();
    for word in words {
        wr(io, falcon, DMEMD, crate::le::idx::u32(word, 0))?;
    }
    if !rest.is_empty() {
        let mut last = [0u8; 4];
        crate::le::idx::put_u32(&mut last, 0, rd(io, falcon, DMEMD)?);
        crate::le::idx::copy(&mut last[..rest.len()], rest);
        wr(io, falcon, DMEMD, crate::le::idx::u32(&last, 0))?;
    }
    Ok(NvStatus::OK)
}

/// The tag 0x18, 0x19 or 0x1a record: nine dwords.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout(pub [u32; 9]);

/// _nv028570rm, the Falcon function at +228, called without the wait
/// argument. Returns the status of the DMEM transfer, which the original
/// only logs; the loader's own status is always zero.
pub fn direct_load<S: Io>(
    io: &mut S,
    falcon: &mut Falcon,
    inputs: &Inputs,
    layout: Layout,
    image: &[u8],
) -> Result<NvStatus, Error> {
    let [code, code_bytes, data, data_bytes, _, secure, secure_bytes, ..] = layout.0;
    // The original does not test the layout against the image. Every range
    // and the caller's IMEM bound are checked here before the engine is reset.
    let part = |offset: u32, bytes: u32| {
        image
            .get((offset & !3) as usize..)
            .filter(|source| source.len() >= bytes as usize)
            .ok_or(Error::Layout)
    };
    let code_source = part(code, code_bytes & !3)?;
    let secure_source = part(secure, secure_bytes & !3)?;
    let data_source = part(data, data_bytes)?;
    if (code_bytes >> 2).max(secure_bytes >> 2) > inputs.max_imem_words {
        return Err(Error::Imem(falcon_imem::Error::Budget));
    }
    falcon_slot_220(io, falcon, inputs, false)?;
    interrupt_clear(io, falcon)?;
    // _nv028445rm.
    let address = falcon.base2.wrapping_add(BASE2_24);
    let value = io.read32(address)?;
    io.write32(address, value | 0x80)?;
    wr(io, falcon, DMACTL, 0)?;
    imem(
        io,
        falcon,
        code_source,
        falcon_imem::Transfer {
            destination: 0,
            bytes: code_bytes,
            secure: 0,
            tag: code,
            port: 0,
        },
        inputs.max_imem_words,
    )?;
    imem(
        io,
        falcon,
        secure_source,
        falcon_imem::Transfer {
            destination: code_bytes.wrapping_add(0xff) & !0xff,
            bytes: secure_bytes,
            secure: 1,
            tag: secure,
            port: 0,
        },
        inputs.max_imem_words,
    )?;
    let status = dmem(io, falcon, 0, data_source, data_bytes)?;
    wr(io, falcon, BOOTVEC, 0)?;
    // Falcon+1c8, _nv028764rm.
    if rd(io, falcon, CPUCTL)? & CPUCTL_ALIAS_EN != 0 {
        wr(io, falcon, CPUCTL_ALIAS, CPUCTL_STARTCPU)?;
    } else {
        wr(io, falcon, CPUCTL, CPUCTL_STARTCPU)?;
    }
    falcon_slot_220(io, falcon, inputs, true)?;
    Ok(status)
}

/// _nv028782rm(gpu, falcon, microseconds, flags). A status of _nv059505rm
/// other than zero and 0x65 does not end the wait and is returned once the
/// Falcon halts.
fn wait_halt<S: Io>(io: &mut S, falcon: &Falcon) -> Result<NvStatus, Error> {
    wait_halt_for(io, falcon, HALT_TIMEOUT_US, HALT_TIMEOUT_FLAGS)
}

/// _nv028782rm with the caller's time and flags.
pub(super) fn wait_halt_for<S: Io>(
    io: &mut S,
    falcon: &Falcon,
    microseconds: u32,
    flags: u32,
) -> Result<NvStatus, Error> {
    let mut timeout = io.timeout_start(microseconds, flags)?;
    let mut status = NvStatus::OK;
    while rd(io, falcon, CPUCTL)? & CPUCTL_HALTED == 0 {
        status = io.timeout_check(&mut timeout, HALT_CHECK_LINE)?;
        if status == TIMEOUT {
            break;
        }
    }
    Ok(status)
}

/// Not inlined: the record search is kept out of its callers' frames.
#[inline(never)]
pub(super) fn tagged<'a>(pack: &Pack<'a>, bundle: u32, tag: u32) -> Option<Record<'a>> {
    pack.tagged(bundle, tag)
}

fn limits(bytes: usize) -> Limits {
    Limits {
        max_output: bytes,
        max_blocks: 4096,
        max_symbols: 1 << 24,
    }
}

/// One record decoded to `target`. Not inlined, so that a kernel build holds
/// the decoder's frame once and outside its callers'.
#[inline(never)]
pub(super) fn decode(
    record: &Record<'_>,
    target: &mut [u8],
    max_output: usize,
    workspace: &mut Workspace,
) -> Result<(), Error> {
    firmware_unpack::unpack(
        record.header,
        record.stored,
        target,
        workspace,
        limits(max_output),
    )
    .map(|_| ())
    .map_err(|failure| Error::Unpack(failure.kind))
}

/// _nv017881rm into a fixed field of `N` bytes: the record must decode to
/// exactly as many bytes as the original copies or to more. `buffer` is
/// `SMALL_RECORD_BYTES` of the caller's scratch.
pub(super) fn small<const N: usize>(
    record: &Record<'_>,
    workspace: &mut Workspace,
    buffer: &mut [u8],
) -> Result<[u8; N], Error> {
    let bytes = record.header.decoded_size as usize;
    if bytes < N {
        return Err(Error::Layout);
    }
    if bytes > buffer.len() {
        return Err(Error::Buffer);
    }
    decode(record, buffer, bytes, workspace)?;
    let mut field = [0u8; N];
    crate::le::idx::copy(&mut field, &buffer[..N]);
    Ok(field)
}

pub(super) fn words<const N: usize, const W: usize>(bytes: [u8; N]) -> [u32; W] {
    let mut out = [0u32; W];
    for (word, chunk) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = crate::le::idx::u32(chunk, 0);
    }
    out
}

/// Largest signature record, in bytes, `prepare` accepts for tags 0xd, 0xe.
pub const MAX_SIGNATURE_BYTES: usize = 256;
/// Largest record `prepare` accepts for a fixed field (the layout, the two
/// patch words, the signature count and the versions).
pub const SMALL_RECORD_BYTES: usize = 256;
/// Scratch `prepare` needs after the decoded image: the two signature records
/// and one small record. They are kept there and not on the stack because a
/// kernel build has a bounded frame.
pub const SCRATCH_TAIL_BYTES: usize = 2 * MAX_SIGNATURE_BYTES + SMALL_RECORD_BYTES;

/// What _nv018167rm leaves at NVDEC+450 to +494.
pub struct Prepared<'a> {
    /// +450: the decoded image, `image_bytes` long.
    pub image: &'a mut [u8],
    /// +458.
    pub layout: Layout,
    /// +460 and +468: the tag 0x31 and 0x32 dwords.
    pub patch_location: u32,
    pub patch_index: u32,
    /// +470 (tag 0xd) and +478 (tag 0xe), `signature_bytes` (+480) long.
    /// Each is `MAX_SIGNATURE_BYTES` of the caller's scratch, zero after the
    /// record's bytes.
    pub debug_signature: &'a [u8],
    pub production_signature: &'a [u8],
    pub signature_bytes: u32,
    /// +484: tag 0x2e, or one without it.
    pub signature_count: u8,
    /// +488: tag 0x3c, or zero without it.
    pub versions: [u32; 3],
}

/// Tags of the image and its layout: 0x24 and 0x19 when the NVDEC function at
/// +3d8 is true, otherwise 0x26 and 0x1a, and 0x23 and 0x18 when the first
/// choice has no image.
pub fn image_tags(pack: &Pack<'_>, bundle: u32, slot_3d8: bool) -> Option<(u32, u32)> {
    let first = if slot_3d8 { (0x24, 0x19) } else { (0x26, 0x1a) };
    [first, (0x23, 0x18)]
        .into_iter()
        .find(|tags| tagged(pack, bundle, tags.0).is_some())
}

/// _nv018167rm after the bundle is chosen. The inner error is the executed
/// status: 0x56 without an image, 0x1f for a missing record the original
/// passes on as a null descriptor.
///
/// `image` needs the image's decoded size rounded up to 256 bytes and
/// `SCRATCH_TAIL_BYTES` after it.
#[inline(never)]
pub fn prepare<'a>(
    pack: &Pack<'_>,
    bundle: u32,
    slot_3d8: bool,
    workspace: &mut Workspace,
    image: &'a mut [u8],
) -> Result<Result<Prepared<'a>, NvStatus>, Error> {
    prepare_tagged(pack, bundle, bundle, slot_3d8, NVDEC_TAGS, workspace, image)
}

/// Tags of the patch location, the patch index, the debug signature and the
/// production signature of a bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SignatureTags {
    pub location: u32,
    pub index: u32,
    pub debug: u32,
    pub production: u32,
}
const NVDEC_TAGS: SignatureTags = SignatureTags {
    location: 0x31,
    index: 0x32,
    debug: 0xd,
    production: 0xe,
};

/// `prepare` for a bundle whose signature records carry other tags
/// (_nv016905rm reads 0x3b, 0x3a, 0x3d and 0x39). The image and its layout
/// come from `bundle`; the patch words, the signatures, the count and the
/// versions from `signatures`, which _nv016905rm takes from another getter
/// for some image types.
#[inline(never)]
pub(super) fn prepare_tagged<'a>(
    pack: &Pack<'_>,
    bundle: u32,
    signatures: u32,
    slot_3d8: bool,
    tags: SignatureTags,
    workspace: &mut Workspace,
    image: &'a mut [u8],
) -> Result<Result<Prepared<'a>, NvStatus>, Error> {
    let Some((image_tag, layout_tag)) = image_tags(pack, bundle, slot_3d8) else {
        return Ok(Err(NvStatus::NOT_SUPPORTED));
    };
    let source = tagged(pack, bundle, image_tag).ok_or(Error::Layout)?;
    let bytes = source
        .header
        .allocation_size(Role::Primary)
        .map_err(Error::Unpack)?;
    let (image, tail) = image.split_at_mut_checked(bytes).ok_or(Error::Buffer)?;
    let (signature_area, tail) = tail
        .split_at_mut_checked(2 * MAX_SIGNATURE_BYTES)
        .ok_or(Error::Buffer)?;
    let buffer = tail.get_mut(..SMALL_RECORD_BYTES).ok_or(Error::Buffer)?;
    decode(&source, image, bytes, workspace)?;
    // The original looks the five records up before it reads any of them.
    // They are fetched again one at a time below, which keeps this frame
    // small for a kernel build.
    if tagged(pack, bundle, layout_tag).is_none()
        || [tags.location, tags.index, tags.debug, tags.production]
            .into_iter()
            .any(|tag| tagged(pack, signatures, tag).is_none())
    {
        return Ok(Err(NvStatus::INVALID_ARGUMENT));
    }
    let layout = tagged(pack, bundle, layout_tag).ok_or(Error::Layout)?;
    let layout = Layout(words(small::<36>(&layout, workspace, buffer)?));
    let record = |tag| tagged(pack, signatures, tag).ok_or(Error::Layout);
    let [patch_location] = words(small::<4>(&record(tags.location)?, workspace, buffer)?);
    let [patch_index] = words(small::<4>(&record(tags.index)?, workspace, buffer)?);
    let signature_bytes = record(tags.debug)?.header.decoded_size;
    crate::le::idx::zero(signature_area);
    let (debug_signature, production_signature) = signature_area.split_at_mut(MAX_SIGNATURE_BYTES);
    for (area, tag) in [&mut *debug_signature, &mut *production_signature]
        .into_iter()
        .zip([tags.debug, tags.production])
    {
        let record = record(tag)?;
        let bytes = record.header.decoded_size as usize;
        let target = area.get_mut(..bytes).ok_or(Error::Buffer)?;
        decode(&record, target, bytes, workspace)?;
    }
    let signature_count = match tagged(pack, signatures, 0x2e) {
        Some(record) => small::<4>(&record, workspace, buffer)?[0],
        None => 1,
    };
    let versions = match tagged(pack, signatures, 0x3c) {
        Some(record) => words(small::<12>(&record, workspace, buffer)?),
        None => [0; 3],
    };
    Ok(Ok(Prepared {
        image,
        layout,
        patch_location,
        patch_index,
        debug_signature,
        production_signature,
        signature_bytes,
        signature_count,
        versions,
    }))
}

/// _nv045174rm, the MemorySystem function at +c78, with the wait at +c80.
///
/// Returns the executed status: 0x40 without a usable GPU+2080 object, the
/// preparation status, 0x65 when the Falcon did not halt in time, 0x40 when
/// the VPR is still enabled afterwards, otherwise zero. MemorySystem+c68
/// discards it.
///
/// `image` is scratch for the decoded image and `SCRATCH_TAIL_BYTES` after it
/// (see `prepare`).
pub fn run<S: Io>(
    io: &mut S,
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    image: &mut [u8],
    falcon: &mut Falcon,
    memory: &mut MemorySystem,
    inputs: Inputs,
) -> Result<NvStatus, Error> {
    let Some(nvdec) = inputs.nvdec.filter(|nvdec| !nvdec.byte_50) else {
        return Ok(NO_ENGINE);
    };
    // MemorySystem+dc8, _nv044493rm.
    if io.read32(REG_1180FC)? >> 20 & 0x1f <= 6 {
        memory.byte_8cc5 = true;
    }
    // _nv018167rm.
    let bundle = if memory.byte_8cc5 {
        BUNDLE_270
    } else if io.vbios_slot_270()? && nvdec.byte_423 {
        // NVDEC+268 (_nv018227rm) returns no bundle on GV100.
        return Ok(NvStatus::NOT_SUPPORTED);
    } else {
        BUNDLE_260
    };
    let slot_3d8 = io.read32(REG_21644)? & 1 == 0;
    let prepared = match prepare(pack, bundle, slot_3d8, workspace, image)? {
        Ok(prepared) => prepared,
        Err(status) => return Ok(status),
    };
    // _nv016965rm.
    let debug_fuse = io.read32(REG_10AC08)? >> 20 & 1 != 0;
    firmware_signature::apply(
        prepared.image,
        &prepared.production_signature[..prepared.signature_bytes as usize],
        &prepared.debug_signature[..prepared.signature_bytes as usize],
        firmware_signature::Policy {
            debug_fuse,
            signature_version: 0,
            maximum_version: prepared.versions[0],
            signature_count: prepared.signature_count,
            signature_bytes: prepared.signature_bytes,
            patch_location: prepared.patch_location,
            patch_index: prepared.patch_index,
        },
    )
    .map_err(Error::Signature)?;
    // Selects the signature argument the direct loader does not use.
    io.read32(REG_21644)?;
    if io.vbios_slot_270()? && nvdec.byte_423 {
        return Err(Error::Unsupported);
    }
    direct_load(io, falcon, &inputs, prepared.layout, prepared.image)?;
    falcon.byte_3a2 = true;
    // MemorySystem+c80, _nv046026rm, with NVDEC+444 set.
    io.timeout_reset()?;
    let mut status = wait_halt(io, falcon)?;
    if status == NvStatus::OK
        && inputs.load_flags & LOAD_FLAG_SKIP_VPR_CHECK == 0
        && vpr_info(io, inputs.gpu, inputs.max_vpr_index_writes)?.enabled
    {
        // The NVDEC function at +238 (_nv046979rm) reads the value logged.
        rd(io, falcon, MAILBOX0)?;
        status = VPR_STILL_ENABLED;
    }
    io.timeout_reset()?;
    Ok(status)
}

/// The allocation at MemorySystem+4070 as _nv044383rm reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VprAllocation {
    /// _nv043721rm(allocation, 1, 0).
    pub first: u64,
    /// The qword at +30 of the allocation.
    pub bytes: u64,
    /// _nv043721rm(allocation, 1, bytes - 1).
    pub last: u64,
}

/// _nv044383rm, the MemorySystem function at +e98. `qword_4080` is the qword
/// at MemorySystem+4080. Always returns zero in the original.
pub fn vpr_range_write<S: Io>(
    io: &mut S,
    allocation: Option<VprAllocation>,
    qword_4080: u64,
) -> Result<(), Error> {
    let doubled = qword_4080.wrapping_mul(2);
    let low = (doubled as u32) << 4;
    let high = ((doubled >> 28) as u32) << 4;
    let mut selector = 2;
    if let Some(allocation) = allocation.filter(|allocation| allocation.bytes != 0) {
        io.write32(VPR_RANGE, ((allocation.first >> 12) as u32) << 4)?;
        io.write32(VPR_RANGE, ((allocation.last >> 12) as u32) << 4 | 1)?;
        selector = 0x12;
    }
    io.write32(VPR_RANGE, low | selector)?;
    io.write32(VPR_RANGE, high | 3)?;
    Ok(())
}

#[cfg(test)]
#[path = "nvdec_hs_run_tests.rs"]
mod tests;
