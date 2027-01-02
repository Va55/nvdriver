//! The Falcon mask of the light-secure Falcon manager (OBJLSFM+198) on
//! GV100 and GP104, and the OBJACR bytes its producers read.
//!
//! One bit per light-secure Falcon id. A set bit means the manager does not
//! handle that Falcon: `_nv043190rm(gpu, lsfm, id)` returns it, and a Falcon
//! whose bit is clear after InitLocked is a client of the WPR image. The
//! original writes the dword in three places only:
//!
//! - ConstructEngine `_nv043185rm`: registry `RMLSFMDisableMask`;
//! - PreInitLocked `_nv043239rm`: all ones without a usable OBJACR or when
//!   the fuse predicate `_nv030951rm` is false;
//! - InitLocked `_nv043236rm` with `_nv043182rm`: all ones without a usable
//!   OBJACR or when the PMU Falcon did not become a client, and one bit per
//!   Falcon that has a signature record but cannot be a client.
//!
//! OBJLSFM Load `_nv043238rm` does not write it, so a Load-stage reader such
//! as the NVDEC HS run sees the InitLocked value.
//!
//! OBJACR+37b ("disabled") is produced by OBJACR ConstructEngine
//! `_nv016731rm` and by the function at OBJACR+100 (`_nv016960rm` on GV100)
//! that PreInitLocked `_nv016961rm` calls; `acr_construct_flags` and
//! `acr_pre_init_locked` are those stores and nothing else of the two
//! routines.
//!
//! Everything here is compared with the original instructions
//! (tools/check_gpu_lsfm_mask_binary.py, reports/gpu-lsfm-mask-validation.json)
//! with the GV100 function tables. Not modelled: diagnostics other than those
//! of the fuse predicate and PreInitLocked, the manager's other mode
//! (OBJLSFM+190 set), RISC-V clients, the WPR placement and region request at
//! the end of InitLocked (core `wpr_blob`), and allocation failures.
use crate::gpu::{
    clock_gating_providers::{Diagnostics, Registry},
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

pub const KEY_DISABLE_MASK: &str = "RMLSFMDisableMask";
pub const KEY_FEATURE: &str = "RmLSFMFeature";
/// The keys OBJACR ConstructEngine reads, in its order.
pub const ACR_KEYS: [&str; 13] = [
    "RmAcrSigningAlgo",
    "RmUseAutoAcr",
    "RMDisableAcr",
    "RMEnableAcr",
    "RmSec2EnableApm",
    "RMAcrExecuteOnSec2",
    "RmEnableRiscvLs",
    "RMAcrUseCeForShadowCopy",
    "RmAllowPrivSecDisabled",
    "RmBootFromHs",
    "RmPmuBootstrapMode",
    "RMEnableAcrRiscv",
    "RmSwapAcrRegions",
];
/// The keys the start of the PMU class constructor reads, in its order.
pub const PMU_KEYS: [&str; 2] = ["RmPmuUcodeProfile", "RmOverrideUprocEngineArch"];

/// Register the Jtag function at +100 (`_nv039060rm`) reads.
pub const JTAG_REGISTER: u32 = 0x13_73a0;
/// The fuse block: the bounds of the OBJFUSE register aperture
/// (`_nv028942rm`) and the base OBJFUSE+168 (`_nv029047rm`) adds.
pub const FUSE_BLOCK: u32 = 0x2_1000;
/// Fuse word of id 0xff000020 in `_nv029006rm`: shift 0, mask 1.
pub const FUSE_WORD: u32 = 0x434;
/// Register the PMU function at +3d8 (`_nv052308rm`) reads; bit 20 selects
/// the debug signature.
pub const DEBUG_REGISTER: u32 = 0x10_ac08;
/// Falcon+5ec of the SEC2 and PMU Falcons.
pub const ENGINE_SEC2: u32 = 0x28c4_0800;
pub const ENGINE_PMU: u32 = 0xf3d7_2200;
/// `_nv043197rm` when no listed Falcon has the id.
pub const NOT_FOUND: NvStatus = NvStatus(0x57);
pub const MAX_CLIENTS: usize = 8;

const ALL: u32 = 0xffff_ffff;
const LOG_FUSE: (u32, u32) = (0x0e80_33c4, 0x008e_0000);
const LOG_LSFM: u32 = 0x0e50_8f24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// OBJLSFM+190 set: the manager's other mode (functions +148, +168,
    /// +170, +180), which no GV100 path reaches with a successful
    /// ConstructEngine.
    ManagerMode,
    /// A Falcon with +650 of 2 or 3 would become a client.
    RiscvClient,
    /// OBJACR+391 set: `_nv016959rm` instead of `_nv016960rm`.
    AcrRiscv,
    /// OBJPMU+435 set, which the GV100 property initializer clears.
    PmuProperty,
    /// An index outside the Falcon storage, or more clients than
    /// `MAX_CLIENTS`.
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Provider(NvStatus),
    Unsupported(Unsupported),
}
impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Provider(status)
    }
}

/// GPU+d00, GPU+d04 and GPU+9e8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chip {
    pub architecture_d00: u32,
    pub implementation_d04: u32,
    pub selector_9e8: u32,
}

/// What `_nv030179rm` and `_nv030823rm` store for BOOT0 0x140000a1.
pub const GV100_CHIP: Chip = Chip {
    architecture_d00: 0x140,
    implementation_d04: 0,
    selector_9e8: 0x23,
};

/// What `_nv030179rm` and `_nv030823rm` store for GP104 BOOT0 `0x1340_00a1`.
pub const GP104_CHIP: Chip = Chip {
    architecture_d00: 0x130,
    implementation_d04: 4,
    selector_9e8: 0x1f,
};

/// Jtag+108 as object creation `_nv006537rm` stores it for chip HAL 0x23.
pub const GV100_JTAG_108: bool = true;
/// Jtag+108 as object creation `_nv006537rm` stores it for GP104 chip HAL 0x1f
/// (`(0xfc00_0000 >> 31) & 1 == 1`; `OBJJTAG+0x100` binds `_nv039060rm`).
pub const GP104_JTAG_108: bool = true;
/// OBJPMU+435 as the property initializer `_nv005852rm` stores it.
pub const GV100_PMU_435: bool = false;
/// OBJPMU+435 as `_nv005852rm` stores it for GP104 chip HAL 0x1f (`OBJPMU+0x330`
/// binds `_nv052502rm` setting `+0x43c`, `+0x340` returns `0x56`, `+0x3d8` binds
/// `_nv052308rm` reading [`DEBUG_REGISTER`]).
pub const GP104_PMU_435: bool = false;
/// OBJPMU+d8c: zero after the creator, the property initializer and the
/// start of the constructor. No store to it was found in the PMU class
/// (search of the decompiled functions; inferred, not executed).
pub const GV100_PMU_D8C: u32 = 0;
/// OBJPMU+d8c on GP104 (same zeroed state as [`GV100_PMU_D8C`]).
pub const GP104_PMU_D8C: u32 = 0;
/// OBJSEC2+513: the function at OBJSEC2+200 (`_nv055614rm`) stores zero
/// unless OBJSEC2+512 is set, which the property initializer `_nv005840rm`
/// clears.
pub const GV100_SEC2_513: bool = false;
/// OBJSEC2+513 on GP104 (`_nv005840rm` clears `+0x512` for chip HAL 0x1f).
pub const GP104_SEC2_513: bool = false;
/// Descriptors of the stored signature records the NVDEC and PMU record
/// getters select for every value of register 0x21644 (addresses in the
/// analysis database; keys of the firmware container).
pub const GV100_NVDEC_SIGNATURE: u32 = 0x114_7610;
pub const GV100_PMU_SIGNATURE: u32 = 0x114_b138;
/// Stored LS signature record descriptors for GP104 (`OBJBSP+0x2e8` and
/// `OBJPMU+0x378` `_nv052124rm`; 192 bytes each in `gp104-runtime.fw`).
pub const GP104_NVDEC_SIGNATURE: u32 = 0x114_75e0;
pub const GP104_PMU_SIGNATURE: u32 = 0x114_b120;
/// `OBJBSP+0x248` on GP104 chip HAL 0x1f binds `_nv018383rm`, which always
/// returns `true` (same as GV100; unlike post-Turing/non-`0x8072f` `_nv046974rm`).
pub const GP104_BSP_248_ELIGIBLE: bool = true;
/// Register and field mask read by GP104 `OBJACR+0x108` (`_nv016734rm`, bound
/// by `_nv005947rm` for chip HAL 0x1f) to populate `OBJACR+0x383`.
pub const GP104_ACR_108_REGISTER: u32 = 0x10_e5f8;
pub const GP104_ACR_108_MASK: u32 = 0x00f0_0000;
/// Display-fuse word queried by GP104 `OBJACR+0x118` (`_nv016737rm`) through
/// `OBJFUSE+0x150` (`_nv028946rm`): fuse id `0xff00_003b` is fuse word `0xc04`
/// (register `0x2_1c04`), shift 0, mask 1. Display is present when bit 0 is
/// clear; headless boards such as the Tesla P4 have it fused off.
pub const GP104_DISPLAY_FUSE_REGISTER: u32 = 0x2_1c04;
/// DPU BAR0 word GP104 `OBJACR+0x118` (`_nv016737rm`) reads when display is
/// present; stock conditionally sets `OBJACR+0x384` from it.
pub const GP104_DPU_BAR0_REGISTER: u32 = 0x62_7100;

/// `_nv031281rm` for the features these routines ask about.
fn feature(feature: u32) -> Option<(u32, u32)> {
    Some(match feature {
        0x2b => (0x170, 2),
        0x3c => (0x180, 0),
        0x3f => (0x1a0, 0xb),
        0x4a => (0x1b0, 0xb),
        0x4b => (0x1b0, 0xc),
        _ => return None,
    })
}

/// `_nv030933rm(gpu, feature)`: the chip is exactly the feature's. None for
/// a feature outside 0x2b, 0x3c, 0x3f, 0x4a and 0x4b.
pub fn chip_is(chip: Chip, id: u32) -> Option<bool> {
    let (architecture, implementation) = feature(id)?;
    Some(architecture == chip.architecture_d00 && implementation == chip.implementation_d04)
}

/// `_nv030932rm(gpu, feature)`: the same top architecture byte and a chip
/// selector not below the feature. (A selector above 0x70 also logs.)
pub fn chip_at_least(chip: Chip, id: u32) -> Option<bool> {
    let (architecture, _) = feature(id)?;
    Some(architecture >> 24 == chip.architecture_d00 >> 24 && id <= chip.selector_9e8)
}

/// The first entry of the instance-location list `_nv028412rm` leaves at
/// Falcon+5e0: the default list {2, 1} unless bits 23:22 of GPU+5308 select
/// another through `_nv043743rm`.
pub fn instance_first(gpu_5308: u32) -> u32 {
    match gpu_5308 >> 22 & 3 {
        1 | 2 => 1,
        _ => 2,
    }
}

/// The OBJLSFM fields these routines store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lsfm {
    /// +198.
    pub mask: u32,
    /// +190. The GV100 property initializer `_nv005835rm` clears it.
    pub byte_190: bool,
    /// +192: the number of clients.
    pub clients: u16,
    /// +1c0, +1c2, +1c4, +1c6.
    pub versions: [u16; 4],
}

/// `_nv043190rm(gpu, lsfm, id)`.
pub fn falcon_disabled(lsfm: &Lsfm, id: u32) -> bool {
    lsfm.mask & bit(id) != 0
}

fn bit(id: u32) -> u32 {
    1 << (id & 0x1f)
}

/// OBJLSFM ConstructEngine, `_nv043185rm`. `lsfm` is the object as its
/// creation leaves it (zeroed, then the property initializer). The result is
/// the executed status: 0x56 when the other mode is selected, because the
/// four GV100 version getters (+108, +128, +130, +138) each answer 1.
pub fn construct<S: Registry>(
    services: &mut S,
    chip: Chip,
    lsfm: &mut Lsfm,
) -> Result<NvStatus, NvStatus> {
    if let Some(value) = services.registry_dword(KEY_DISABLE_MASK)? {
        lsfm.mask = value;
        if chip_is(chip, 0x3f) == Some(true) {
            lsfm.mask &= !0x0400_0000;
        }
    }
    lsfm.versions = [1; 4];
    match services.registry_dword(KEY_FEATURE)? {
        Some(value) => {
            lsfm.byte_190 = value & 1 != 0;
            if !lsfm.byte_190 {
                return Ok(NvStatus::OK);
            }
        }
        None if !lsfm.byte_190 => return Ok(NvStatus::OK),
        None => {}
    }
    Ok(NvStatus::NOT_SUPPORTED)
}

/// What the fuse read consults besides the registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FuseInputs {
    /// Set: `_nv029045rm` answers zero for this word without an access.
    pub gpu_4de4: bool,
    /// Jtag+108: whether the Jtag function at +100 is asked first. Object
    /// creation `_nv006537rm` stores 1 for chip HAL 0x23.
    pub jtag_108: bool,
}

/// `_nv030951rm(gpu)`: OBJFUSE+118 (`_nv029006rm`) with id 0xff000020 and
/// whether its word is 1.
///
/// The word is read through OBJFUSE+100 (`_nv029045rm`). After OBJFUSE
/// ConstructEngine that is the 32-bit read of the register aperture over the
/// fuse block that `_nv028936rm` built; before it, OBJFUSE+168 and the device
/// read. Both are the register `FUSE_BLOCK + FUSE_WORD`, and the oracle
/// covers both.
pub fn fuse_predicate<S: RegisterIo + Diagnostics>(
    services: &mut S,
    inputs: FuseInputs,
) -> Result<bool, NvStatus> {
    if inputs.gpu_4de4 {
        return Ok(false);
    }
    // _nv039060rm: true, and logged, when bit 3 is clear.
    if inputs.jtag_108 && services.read32(JTAG_REGISTER)? >> 3 & 1 == 0 {
        services.log(LOG_FUSE.0, LOG_FUSE.1)?;
        services.assert_failed(0x8e)?;
    }
    Ok(services.read32(FUSE_BLOCK + FUSE_WORD)? & 1 == 1)
}

/// The OBJACR bytes these routines read or store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Acr {
    /// "Disabled".
    pub byte_37b: bool,
    pub byte_37c: bool,
    pub byte_381: bool,
    pub byte_388: bool,
    pub byte_391: bool,
    pub byte_392: bool,
}

/// OBJACR as its creation leaves it on GV100: zeroed storage, then the
/// property initializer `_nv005809rm`, which stores zero to +380..+381, +388,
/// +391 and +392 (reports/gv100-engine-hal-bindings.json).
pub const GV100_ACR: Acr = Acr {
    byte_37b: false,
    byte_37c: false,
    byte_381: false,
    byte_388: false,
    byte_391: false,
    byte_392: false,
};

/// OBJACR as its creation leaves it on GP104 (chip HAL 0x1f): zeroed storage,
/// then `_nv005809rm` (bit 31 of `0xc000_0000` set), which clears +380..+381,
/// +388, +391 and +392 while leaving +37b and +37c zero.
pub const GP104_ACR: Acr = Acr {
    byte_37b: false,
    byte_37c: false,
    byte_381: false,
    byte_388: false,
    byte_391: false,
    byte_392: false,
};

/// OBJLSFM PreInitLocked, `_nv043239rm`. `acr` is the GPU+2318 object.
pub fn pre_init_locked<S: RegisterIo + Diagnostics>(
    services: &mut S,
    lsfm: &mut Lsfm,
    acr: Option<&Acr>,
    fuse: FuseInputs,
) -> Result<NvStatus, NvStatus> {
    if acr.is_none_or(|acr| acr.byte_37b) {
        lsfm.mask = ALL;
        services.log(LOG_LSFM, 0x00b7_0000)?;
        return Ok(NvStatus::OK);
    }
    if !fuse.gpu_4de4 && !fuse_predicate(services, fuse)? {
        services.log(LOG_LSFM, 0x00c1_0000)?;
        lsfm.mask = ALL;
    }
    Ok(NvStatus::OK)
}

/// What OBJACR ConstructEngine reads besides the registry and the fuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcrConstruct {
    /// The object before the call.
    pub acr: Acr,
    pub chip: Chip,
    pub fuse: FuseInputs,
    pub gpu_4de5: bool,
    pub gpu_914: bool,
    pub gpu_92b: bool,
    /// The dword at +d8c of the GPU+2120 (PMU class) object, none without
    /// the object. `_nv052305rm(gpu, pmu, 0)` compares it with zero.
    pub pmu_d8c: Option<u32>,
}

/// The stores of OBJACR ConstructEngine `_nv016731rm` to +37b, +37c, +381
/// and +391, with the registry and fuse reads in its order. Its other stores
/// and the HS image selection at its end are not part of this.
pub fn acr_construct_flags<S: Registry + RegisterIo + Diagnostics>(
    services: &mut S,
    inputs: AcrConstruct,
) -> Result<Acr, NvStatus> {
    let mut acr = inputs.acr;
    let chip = inputs.chip;
    // Neither the chip named by feature 0x3f, nor (unless GPU+4de4 is set)
    // one of 0x4a and 0x4b.
    let older = chip_is(chip, 0x3f) != Some(true)
        && (inputs.fuse.gpu_4de4
            || (chip_is(chip, 0x4a) != Some(true) && chip_is(chip, 0x4b) != Some(true)));
    // By position in `ACR_KEYS`; the other keys store bytes this does not
    // follow.
    for (position, key) in ACR_KEYS.into_iter().enumerate() {
        let value = services.registry_dword(key)?;
        match (position, value) {
            // RMDisableAcr.
            (2, Some(1)) => {
                acr.byte_37b = true;
                acr.byte_391 = false;
            }
            // RMEnableAcr.
            (3, Some(1)) => acr.byte_37c = true,
            // RmEnableRiscvLs.
            (6, Some(1)) => acr.byte_381 = true,
            (6, Some(0)) => acr.byte_381 = false,
            // RmPmuBootstrapMode.
            (10, Some(mode)) if mode != 0 && older => acr.byte_391 = false,
            // RMEnableAcrRiscv.
            (11, Some(value)) => acr.byte_391 = value != 0,
            _ => {}
        }
    }
    // The first answer only changes +38e, +38f and +390.
    fuse_predicate(services, inputs.fuse)?;
    if inputs.gpu_4de5 && !acr.byte_37c {
        acr.byte_37b = true;
    }
    if !inputs.fuse.gpu_4de4 && !fuse_predicate(services, inputs.fuse)? {
        acr.byte_37b = true;
        acr.byte_391 = false;
    }
    if older && inputs.pmu_d8c != Some(0) {
        acr.byte_37b = true;
    }
    if inputs.gpu_914 && !inputs.gpu_92b {
        acr.byte_37b = true;
    }
    Ok(acr)
}

/// The fields of the GPU+2120 (PMU class) object and of its Falcon that
/// OBJACR+100 reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pmu {
    pub word_d8c: u32,
    pub byte_43c: bool,
    /// `_nv052182rm`: the first entry of the Falcon's instance-location list.
    pub instance_first: u32,
}

/// OBJACR PreInitLocked, `_nv016961rm`, as far as OBJACR+37b: the GV100
/// functions at +108 and +118 return zero without effect, then +100
/// (`_nv016960rm`). The result says whether the routine goes on to the
/// function at +130 (the HS ACR preparation, which is not part of this and
/// whose status it returns).
pub fn acr_pre_init_locked(acr: &mut Acr, pmu: Option<&Pmu>) -> Result<bool, Error> {
    if acr.byte_391 {
        return Err(Error::Unsupported(Unsupported::AcrRiscv));
    }
    let usable = pmu.is_some_and(|pmu| {
        pmu.word_d8c == 0 && (pmu.byte_43c || acr.byte_388) && pmu.instance_first == 2
    });
    if !usable {
        acr.byte_37b = true;
    }
    Ok(!acr.byte_37b)
}

/// GP104 `OBJACR+0x108` (`_nv016734rm`, bound by `_nv005947rm` for chip HAL
/// 0x1f): reads [`GP104_ACR_108_REGISTER`] (`0x10_e5f8`) and returns whether
/// bits `23:20` ([`GP104_ACR_108_MASK`]) are non-zero. Stock stores that bit in
/// `OBJACR+0x383`; this model has no such `Acr` field and only returns it.
pub fn gp104_acr_slot_108<S: RegisterIo>(services: &mut S) -> Result<bool, NvStatus> {
    Ok(services.read32(GP104_ACR_108_REGISTER)? & GP104_ACR_108_MASK != 0)
}

/// GP104 `OBJACR+0x118` (`_nv016737rm`), the display-fuse gate stock's
/// `OBJACR PreInitLocked` (`_nv016961rm`) runs between `OBJACR+0x108`
/// (`_nv016734rm`) and `OBJACR+0x100` (`_nv016960rm`). It queries the display
/// fuse through `OBJFUSE+0x150`, which reads the Jtag register
/// ([`JTAG_REGISTER`]) first when Jtag+108 is set, then the display fuse
/// ([`GP104_DISPLAY_FUSE_REGISTER`]); with bit 0 set (display fused off,
/// as on headless boards) it returns `Ok(None)` and stock returns `NV_OK`
/// there without touching `OBJACR+0x384`. A read failure is the non-OK fuse
/// status stock returns before `OBJACR+0x100`. With display present it reads
/// DPU BAR0 ([`GP104_DPU_BAR0_REGISTER`]) and returns that word; stock
/// conditionally sets `OBJACR+0x384` from it, but the store's condition is
/// not established in this tree (no `_nv016737rm` body), so this model
/// returns the word instead of the store (stock divergence SD-5144).
pub fn gp104_acr_slot_118<S: RegisterIo>(services: &mut S) -> Result<Option<u32>, NvStatus> {
    if GP104_JTAG_108 {
        services.read32(JTAG_REGISTER)?;
    }
    let fuse = services.read32(GP104_DISPLAY_FUSE_REGISTER)?;
    if fuse & 1 != 0 {
        return Ok(None);
    }
    Ok(Some(services.read32(GP104_DPU_BAR0_REGISTER)?))
}

/// GP104 `OBJACR PreInitLocked` (`_nv016961rm`) as far as `OBJACR+0x37b` is
/// modelled: runs `OBJACR+0x108` (`_nv016734rm`, [`gp104_acr_slot_108`]),
/// then `OBJACR+0x118` (`_nv016737rm`, [`gp104_acr_slot_118`]), then
/// `OBJACR+0x100` (`_nv016960rm`, [`acr_pre_init_locked`]). A non-OK status
/// of the display-fuse gate is returned before `OBJACR+0x100` runs, as in
/// stock. The gate's `OBJACR+0x384` store is not modelled: its condition is
/// not established in this tree (stock divergence SD-5144);
/// [`gp104_acr_slot_118`] returns the DPU word it would store from.
/// Returns `(continue_to_130, byte_383)`, where `byte_383` is the bit from
/// [`gp104_acr_slot_108`] for the caller to use. It is not written to `acr`.
pub fn acr_pre_init_locked_gp104<S: RegisterIo>(
    services: &mut S,
    acr: &mut Acr,
    pmu: Option<&Pmu>,
) -> Result<(bool, bool), Error> {
    let byte_383 = gp104_acr_slot_108(services)?;
    gp104_acr_slot_118(services)?;
    let continue_to_130 = acr_pre_init_locked(acr, pmu)?;
    Ok((continue_to_130, byte_383))
}

/// The start of the PMU class constructor body `_nv051986rm` (called by the
/// class constructor `_nv003396rm`), which decides Falcon+650 and OBJPMU+43c.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuConstructorStart {
    /// The status it returns before building further objects, if it does.
    pub failed: Option<NvStatus>,
    /// Falcon+650 as it leaves it; `_nv028412rm` later turns zero into 1.
    pub falcon_650: u32,
    /// Set by the function at +330 (`_nv052503rm` on GV100).
    pub byte_43c: bool,
}

/// `pmu_435` is OBJPMU+435, which the GV100 property initializer
/// `_nv005852rm` clears; set is not implemented.
pub fn pmu_constructor_start<S: Registry>(
    services: &mut S,
    pmu_435: bool,
) -> Result<PmuConstructorStart, Error> {
    if pmu_435 {
        return Err(Error::Unsupported(Unsupported::PmuProperty));
    }
    let profile = services.registry_dword(PMU_KEYS[0])?.unwrap_or(0);
    let mut falcon_650 = 0;
    if let Some(value) = services.registry_dword(PMU_KEYS[1])? {
        if value >> 8 & 0xf != 0 {
            falcon_650 = value >> 8 & 0xf;
        }
    }
    let failed = if profile != 0 {
        Some(if profile == 4 {
            NvStatus::NOT_SUPPORTED
        } else {
            NvStatus(0x40)
        })
    } else if matches!(falcon_650, 2 | 3) {
        // The function at +340, which on GV100 returns 0x56.
        Some(NvStatus::NOT_SUPPORTED)
    } else {
        None
    };
    Ok(PmuConstructorStart {
        failed,
        falcon_650,
        byte_43c: failed.is_none(),
    })
}

/// What the image preparation `_nv028614rm` leaves when it is asked. It runs
/// once per Falcon (Falcon+408); on GV100 InitLocked is its first caller, so
/// Falcon+608 is zero until then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// It returns this status and leaves no signature record.
    Failed(NvStatus),
    /// Prepared without a signature record (+3f0 and +3f8 null).
    NoSignature,
    /// A signature record at +3f0.
    Signature {
        /// Falcon+608: the id in the record (plus the instance, +404, for
        /// ids outside 0x13..0x19 and 0x1c).
        word_608: u32,
        /// Whether the 32 production (record +0) or debug (record +32)
        /// signature bytes are all zero.
        production_zero: bool,
        debug_zero: bool,
    },
}

/// Bytes of a stored signature record (`lsf_signature`).
pub const SIGNATURE_BYTES: usize = 192;

/// What `_nv028614rm` leaves for a Falcon of instance 0 whose engine supplied
/// this stored signature record (Falcon+4b0): the record is copied behind an
/// 8-byte header at Falcon+3f0 and its dword at +72 becomes Falcon+608. None
/// for a record of another size.
pub fn signature_prepared(record: &[u8]) -> Option<Prepared> {
    if record.len() != SIGNATURE_BYTES {
        return None;
    }
    let zero = |start: usize| record[start..start + 32].iter().all(|byte| *byte == 0);
    Some(Prepared::Signature {
        word_608: crate::le::idx::u32(record, 72),
        production_zero: zero(0),
        debug_zero: zero(32),
    })
}

/// The Falcon fields these routines read or store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Falcon {
    pub engine_5ec: u32,
    pub byte_3a5: bool,
    /// "Managed by the light-secure Falcon manager".
    pub byte_3a7: bool,
    /// Skipped by the manager.
    pub byte_3a8: bool,
    pub byte_3aa: bool,
    pub word_608: u32,
    pub word_650: u32,
    /// The first entry of the list at +5e0.
    pub instance_first: u32,
    pub prepared: Prepared,
}

/// The records of the list at OBJLSFM+1a0 in the order they were added:
/// per client the index of its Falcon in the storage and Falcon+608 when it
/// was added. The original list is walked in the opposite order (each record
/// is pushed at its head).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clients {
    pub count: usize,
    pub falcons: [u8; MAX_CLIENTS],
    pub ids: [u32; MAX_CLIENTS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitInputs {
    /// The GPU+2318 object.
    pub acr: Option<Acr>,
    /// OBJSEC2+513 of the GPU+2308 object, none without the object.
    pub sec2_513: Option<bool>,
    pub gpu_4de4: bool,
}

struct Init<'a, S> {
    services: &'a mut S,
    lsfm: &'a mut Lsfm,
    inputs: InitInputs,
    acr: Acr,
    falcons: &'a mut [Falcon],
    list: &'a [usize],
    clients: &'a mut Clients,
}

/// `_nv028614rm`: the status and whether a signature record is present.
fn prepare(falcon: &mut Falcon) -> (NvStatus, bool) {
    match falcon.prepared {
        Prepared::Failed(status) => (status, false),
        Prepared::NoSignature => (NvStatus::OK, false),
        Prepared::Signature { word_608, .. } => {
            falcon.word_608 = word_608;
            (NvStatus::OK, true)
        }
    }
}

impl<S: RegisterIo> Init<'_, S> {
    fn falcon(&mut self, index: usize) -> Result<&mut Falcon, Error> {
        self.falcons
            .get_mut(index)
            .ok_or(Error::Unsupported(Unsupported::List))
    }

    /// `_nv043197rm(gpu, lsfm, id, 0xffffffff, &falcon)`: the first listed
    /// Falcon with that id. With GPU+4de4 clear, every Falcon passed on the
    /// way whose signature of the current mode is all zero is marked skipped.
    fn lookup(&mut self, id: u32) -> Result<NvStatus, Error> {
        let list = self.list;
        for &index in list {
            if self.falcon(index)?.byte_3a8 {
                continue;
            }
            let Prepared::Signature {
                production_zero,
                debug_zero,
                ..
            } = self.falcon(index)?.prepared
            else {
                continue;
            };
            prepare(self.falcon(index)?);
            // The PMU function at +3d8.
            let debug = self.services.read32(DEBUG_REGISTER)? >> 20 & 1 != 0;
            let zero = if debug { debug_zero } else { production_zero };
            let gpu_4de4 = self.inputs.gpu_4de4;
            let falcon = self.falcon(index)?;
            if !gpu_4de4 && zero {
                falcon.byte_3a7 = false;
                falcon.byte_3a8 = true;
            } else if falcon.word_608 == id {
                return Ok(NvStatus::OK);
            }
        }
        Ok(NOT_FOUND)
    }

    /// `_nv043182rm(gpu, lsfm, falcon)`.
    fn consider(&mut self, index: usize) -> Result<(), Error> {
        let mask = self.lsfm.mask;
        let (acr, sec2_513) = (self.acr, self.inputs.sec2_513);
        let falcon = self.falcon(index)?;
        let (status, signature) = prepare(falcon);
        if status != NvStatus::OK || !signature {
            return Ok(());
        }
        // OBJLSFM+118, _nv043233rm.
        falcon.byte_3aa = !acr.byte_37b
            && (falcon.engine_5ec != ENGINE_PMU
                || mask & bit(falcon.word_608) == 0
                || sec2_513 == Some(false));
        let id = falcon.word_608;
        if mask & bit(id) != 0 {
            return Ok(());
        }
        let riscv = matches!(falcon.word_650, 2 | 3);
        if riscv && !acr.byte_381 || !acr.byte_392 && falcon.instance_first != 2 {
            self.lsfm.mask |= bit(id);
            return Ok(());
        }
        if riscv {
            return Err(Error::Unsupported(Unsupported::RiscvClient));
        }
        // The record's placement fields depend on this lookup; whether the
        // Falcon becomes a client does not.
        self.lookup(id)?;
        let count = self.clients.count;
        let (Some(slot), Ok(falcon)) = (self.clients.ids.get_mut(count), u8::try_from(index))
        else {
            return Err(Error::Unsupported(Unsupported::List));
        };
        *slot = id;
        self.clients.falcons[count] = falcon;
        self.clients.count += 1;
        let falcon = self.falcon(index)?;
        falcon.byte_3a7 = true;
        if falcon.engine_5ec != ENGINE_PMU {
            falcon.byte_3a5 = false;
        }
        self.lsfm.clients = self.lsfm.clients.wrapping_add(1);
        Ok(())
    }
}

/// OBJLSFM InitLocked, `_nv043236rm`, up to the region request.
///
/// `falcons` is storage; `list` holds the indices of the Falcons registered
/// with the GPU (GPU+3bc8, count GPU+3e00) in their order, and `pmu` the
/// index of the PMU Falcon, which the original reaches through GPU+2120
/// whether or not it is listed. `clients` must be empty. The object the PMU
/// Falcon's owner casts to with class `_nv003202rm` is taken to be absent, as
/// it is for the GV100 PMU class.
///
/// The result is the executed status up to and including the per-client
/// lookups of the placement loop (`NOT_FOUND` when a client is no longer
/// found); the region request `_nv016949rm` that follows is not part of this.
pub fn init_locked<S: RegisterIo>(
    services: &mut S,
    lsfm: &mut Lsfm,
    inputs: InitInputs,
    falcons: &mut [Falcon],
    list: &[usize],
    pmu: usize,
    clients: &mut Clients,
) -> Result<NvStatus, Error> {
    let Some(acr) = inputs.acr.filter(|acr| !acr.byte_37b) else {
        lsfm.mask = ALL;
        return Ok(NvStatus::OK);
    };
    if lsfm.byte_190 {
        return Err(Error::Unsupported(Unsupported::ManagerMode));
    }
    let mut init = Init {
        services,
        lsfm,
        inputs,
        acr,
        falcons,
        list,
        clients,
    };
    // SEC2 first, then the PMU.
    for &index in list {
        let falcon = init.falcon(index)?;
        if !falcon.byte_3a8 && falcon.engine_5ec == ENGINE_SEC2 {
            init.consider(index)?;
            break;
        }
    }
    init.consider(pmu)?;
    if !init.falcon(pmu)?.byte_3a7 && inputs.sec2_513 == Some(false) && !acr.byte_392 {
        init.lsfm.mask = ALL;
    } else {
        for &index in list {
            let falcon = init.falcon(index)?;
            if !falcon.byte_3a8
                && falcon.engine_5ec != ENGINE_PMU
                && falcon.engine_5ec != ENGINE_SEC2
            {
                init.consider(index)?;
            }
        }
    }
    // The placement loop walks the list from its head.
    for position in (0..init.clients.count).rev() {
        let status = init.lookup(init.clients.ids[position])?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    Ok(NvStatus::OK)
}

#[cfg(test)]
#[path = "lsfm_mask_tests.rs"]
mod tests;
