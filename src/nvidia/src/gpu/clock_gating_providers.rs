//! Providers of the GV100 and GP104 clock-gating table loads in `clock_gating`:
//! where each input and service of the Graphics PreInitLocked routine comes
//! from in the original driver, implemented where it is self-contained.
//!
//! - Feature state: _nv031034rm reads registry words the GPU-object function
//!   at +2d0 (_nv030843rm, called by the GPU post-construct routine
//!   _nv031028rm before the engines are created) stores at GPU+6a6c..6a98, and
//!   byte GPU+6d62. With the word's field zero it asks the GPU-object function
//!   at +6e8, which for GV100 is _nv031029rm and returns zero. _nv031133rm
//!   records the outcome in thirteen words at GPU+6d90 that only a diagnostic
//!   dump (_nv013522rm) reads.
//! - Graphics+c78 (_nv032989rm): for Graphics instance 0 the first of four
//!   words _nv034073rm stores in the record at +2b0 of the GPU+1fb8 object.
//!   The OBJBUS function at +300 (_nv018541rm, `bus_stage::pre_init_locked`)
//!   supplies them from registers 120078, 22430 and 22434.
//! - Graphics register object: Graphics+17a8 is the +50 pointer of an object
//!   built in place at Graphics+1758 by _nv031724rm, a child of the GPU+1d30
//!   register object whose base is the parent's base plus the Graphics base
//!   (Graphics+1858, set to 400000 by Graphics+a50 _nv033225rm) minus 400000.
//!   Its 32-bit write (_nv003747rm, _nv037850rm, _nv037851rm) adds that base to
//!   the offset, so a table register is written at its own BAR0 offset.
//! - _nv000333rm returns entry 0 of GPU+1fd8 unless the calling thread holds a
//!   value under the key at +2a8 of the GPU+1fb8 object.
//! - Graphics+160c: set to 01010101 by Graphics+1348 (_nv033433rm), which the
//!   PreInitLocked body _nv033667rm calls when PMC enable bit 12 is set.
//!
//! The class identifiers 2f465a (GPU+1fb8), 01c1bf (GPU+1fc8), d334df
//! (GPU+1fd8) and 112230 (GPU+22c8) are GraphicsManager, KernelMIGManager,
//! Graphics and Lpwr in the public class list; the +11d8 object's class 8ae552
//! is not in it. The registry keys the words come from are RMBlcg and RMSlcg,
//! which is where the two table families' names in `clock_gating` come from.
use super::clock_gating::{self, Child11d8, ChipTable, GraphicsInputs, Inputs, Object22c8};
use super::clock_gating_feature_tables::{ENGINE_FEATURES, FEATURES};
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// The descriptor the callers pass when a feature has no engine.
pub const NO_ENGINE: u32 = clock_gating::UNLISTED_DESCRIPTOR;
const LOG_GPU: u32 = 0xe66_b905;
const LOG_REGISTRY: u32 = 0xe0d_be59;
const LOG_GRAPHICS_MANAGER: u32 = 0xe08_42eb;
const LOG_LOOKUP: u32 = 0xe81_3abb;
const LOG_REGISTER_OBJECT: u32 = 0xe60_71e8;
const LOG_GRAPHICS: u32 = 0xe3b_5d95;
const INVALID_STATE: NvStatus = NvStatus(0x40);

pub trait Diagnostics {
    /// _nv047869rm or _nv047868rm (module, location, ...).
    fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus>;
    /// _nv046745rm(line).
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus>;
    /// _nv046747rm(status, line).
    fn assert_status(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus>;
}

/// The registry words _nv031034rm reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureWords {
    /// GPU+6a6c, RMPowerFeature.
    pub power_feature: u32,
    /// GPU+6a70, RMPowerFeature2.
    pub power_feature2: u32,
    /// GPU+6a98, RMClkSlowDown.
    pub clk_slow_down: u32,
    /// GPU+6a78, RMElcg.
    pub elcg: u32,
    /// GPU+6a80, RMBlcg.
    pub blcg: u32,
    /// GPU+6a84, RMFspg.
    pub fspg: u32,
    /// GPU+6a88, RMSlcg.
    pub slcg: u32,
    /// GPU+6d62, RMDisableFeatureDisablement.
    pub gpu_6d62: bool,
}

/// What _nv030843rm stores of interest here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryOverrides {
    pub words: FeatureWords,
    /// GPU+6d41, set when RmWar1760398 is 1.
    pub gpu_6d41: bool,
}

/// The registry keys `read_registry_overrides` asks for, in the order
/// _nv030843rm reads them among its other keys.
pub const REGISTRY_KEYS: [&str; 9] = [
    "RMPowerFeature",
    "RMDisableFeatureDisablement",
    "RMPowerFeature2",
    "RMElcg",
    "RMBlcg",
    "RMFspg",
    "RMSlcg",
    "RMClkSlowDown",
    "RmWar1760398",
];

pub trait Registry {
    /// _nv049786rm(gpu, key, &value): the value, or none when it returns an
    /// error.
    fn registry_dword(&mut self, key: &'static str) -> Result<Option<u32>, NvStatus>;
}

/// The part of _nv030843rm that stores the feature words and GPU+6d41.
/// `gpu_6d62` and `gpu_6d41` are those bytes before the call: the original
/// only stores them when their keys are present (and the second only for the
/// value 1). No other writer of either byte exists in the object.
pub fn read_registry_overrides<S: Diagnostics + Registry>(
    services: &mut S,
    mut gpu_6d62: bool,
    mut gpu_6d41: bool,
) -> Result<RegistryOverrides, NvStatus> {
    let [power, disablement, power2, elcg, blcg, fspg, slcg, slow_down, war] = REGISTRY_KEYS;
    let power_feature = services.registry_dword(power)?.unwrap_or(0);
    if let Some(value) = services.registry_dword(disablement)? {
        services.log(LOG_REGISTRY, 0x46_0000)?;
        gpu_6d62 = value != 0;
    }
    let power_feature2 = services.registry_dword(power2)?.unwrap_or(0);
    let elcg = services.registry_dword(elcg)?.unwrap_or(0);
    let blcg = services.registry_dword(blcg)?.unwrap_or(u32::MAX);
    let fspg = services.registry_dword(fspg)?.unwrap_or(0);
    let slcg = services.registry_dword(slcg)?.unwrap_or(u32::MAX);
    let clk_slow_down = services.registry_dword(slow_down)?.unwrap_or(0);
    if services.registry_dword(war)? == Some(1) {
        gpu_6d41 = true;
    }
    Ok(RegistryOverrides {
        words: FeatureWords {
            power_feature,
            power_feature2,
            clk_slow_down,
            elcg,
            blcg,
            fspg,
            slcg,
            gpu_6d62,
        },
        gpu_6d41,
    })
}

/// What the feature query and record leave in the GPU object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeatureRecord {
    /// The thirteen words at GPU+6d90.
    pub words: [u32; 13],
    /// The bytes at GPU+6dc4: an engine field of the matching word was read.
    pub engine_field_read: [bool; 8],
}

/// The GPU-object function at +6e8 for GV100, _nv031029rm.
pub const fn gv100_default_feature_state(_feature: u32) -> u32 {
    0
}

/// _nv031034rm(gpu, feature, descriptor) on GV100.
pub fn feature_state<D: Diagnostics>(
    diagnostics: &mut D,
    words: &FeatureWords,
    record: &mut FeatureRecord,
    feature: u32,
    descriptor: u32,
) -> Result<u32, NvStatus> {
    let word = if feature <= 2 {
        words.clk_slow_down
    } else if (0x11..=0x1f).contains(&feature) {
        words.power_feature2
    } else {
        words.power_feature
    };
    let Some(&(_, _, shift, mask)) = FEATURES.iter().find(|row| row.0 == feature) else {
        let state = if words.gpu_6d62 {
            0
        } else {
            gv100_default_feature_state(feature)
        };
        diagnostics.log(LOG_GPU, 0x546_1000)?;
        return Ok(state);
    };
    let state = word >> shift & mask;
    if state != 2 || feature == 6 {
        return Ok(if state == 0 && !words.gpu_6d62 {
            gv100_default_feature_state(feature)
        } else {
            state
        });
    }
    if feature <= 0x1f && 0xa010_2000_u32 >> feature & 1 != 0 {
        return Ok(2);
    }
    let Some(&(_, _, index, shift, mask)) = ENGINE_FEATURES
        .iter()
        .find(|row| row.1 == feature && row.0 == descriptor)
    else {
        return Ok(2);
    };
    let state = match feature {
        0x10 => words.fspg >> shift & mask,
        5 => words.elcg >> shift & mask,
        7 => words.blcg >> shift & mask,
        0x13 => words.slcg >> shift & mask,
        _ => {
            diagnostics.log(LOG_GPU, 0x99e_0000)?;
            0
        }
    };
    record.engine_field_read[index as usize] = true;
    Ok(state)
}

fn store_field(word: &mut u32, shift: u32, mask: u32, value: u32) {
    *word = *word & !(mask << shift) | (value & mask) << shift;
}

/// _nv031134rm(gpu, feature, descriptor, value).
pub fn record_feature_value<D: Diagnostics>(
    diagnostics: &mut D,
    record: &mut FeatureRecord,
    feature: u32,
    descriptor: u32,
    value: u32,
) -> Result<(), NvStatus> {
    let no_engine = descriptor == NO_ENGINE;
    let on_or_off = if value != 0 { 3 } else { 1 };
    let mut whole = |record: &mut FeatureRecord, word: usize, line: u32| {
        record.words[word] = value;
        if !no_engine {
            diagnostics.log(LOG_GPU, line << 16)?;
            diagnostics.assert_failed(line)?;
        }
        Ok::<(), NvStatus>(())
    };
    let summary = match feature {
        0x14 => {
            whole(record, 9, 0x593)?;
            match value {
                0 => 1,
                u32::MAX => 3,
                _ => 2,
            }
        }
        6 if no_engine => {
            record.words[4] = value;
            on_or_off
        }
        0x12 => {
            whole(record, 10, 0x5ae)?;
            on_or_off
        }
        0x15 => {
            whole(record, 11, 0x5c5)?;
            on_or_off
        }
        0x16 => {
            whole(record, 12, 0x5dc)?;
            on_or_off
        }
        _ if no_engine => value,
        _ => match ENGINE_FEATURES
            .iter()
            .find(|row| row.1 == feature && row.0 == descriptor)
        {
            Some(&(_, _, index, shift, mask)) => {
                store_field(&mut record.words[index as usize], shift, mask, value);
                2
            }
            None => value,
        },
    };
    if let Some(&(_, index, shift, mask)) = FEATURES.iter().find(|row| row.0 == feature) {
        store_field(&mut record.words[index as usize], shift, mask, summary);
    }
    Ok(())
}

/// _nv031133rm(gpu, feature, descriptor, flag).
pub fn record_feature<D: Diagnostics>(
    diagnostics: &mut D,
    record: &mut FeatureRecord,
    feature: u32,
    descriptor: u32,
    flag: bool,
) -> Result<(), NvStatus> {
    let value = if flag { 3 } else { 1 };
    record_feature_value(diagnostics, record, feature, descriptor, value)
}

/// The record at +2b0 of the GPU+1fb8 object, as far as it is used here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GrManagerInfo {
    /// +c, +10, +14 and +18.
    pub words: [u32; 4],
    /// +1c: `words` have been stored.
    pub valid: bool,
    /// +25c: bit n set makes PreInitLocked of Graphics instance n return at
    /// once. The constructor _nv033946rm zeroes the record; whether anything
    /// sets a bit before PreInit was not established.
    pub word_25c: u32,
}

/// _nv034073rm(gpu, GPU+1fb8 object, a, b, c, d). The OBJBUS function at +300
/// (GV100 _nv018541rm) passes registers 120078, 22430 and 22434 masked with
/// 1f and the product of the last two.
pub fn set_gr_manager_info(info: &mut GrManagerInfo, a: u32, b: u32, c: u32, d: u32) {
    info.words = [a, b, c, d];
    info.valid = true;
}

/// _nv034023rm(gpu, GPU+1fb8 object).
pub fn gr_manager_first_word<D: Diagnostics>(
    diagnostics: &mut D,
    info: &GrManagerInfo,
) -> Result<u32, NvStatus> {
    if !info.valid {
        diagnostics.log(LOG_GRAPHICS_MANAGER, 0xa53_0000)?;
        diagnostics.assert_failed(0xa53)?;
        return Ok(0);
    }
    Ok(info.words[0])
}

/// The GPU+1fc8 object's fields _nv041838rm reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object1fc8 {
    pub byte_3eb0: bool,
    /// Whether the pointer at +3eb8 is set.
    pub ptr_3eb8: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigInputs {
    pub gpu_1fc8: Option<Object1fc8>,
    /// GPU+92d. The GV100 property initializer _nv005825rm stores zero and
    /// every other writer clears it, so `GV100_MIG` holds for GV100.
    pub gpu_92d: bool,
}

pub const GV100_MIG: MigInputs = MigInputs {
    gpu_1fc8: None,
    gpu_92d: false,
};

/// GP104 (`chip HAL 0x1f`, `_nv005825rm`): `GPU+92d` is cleared (`false`) and
/// `GPU+1fc8` (KernelMIGManager) is absent, so `mig_in_use` is always false.
pub const GP104_MIG: MigInputs = GV100_MIG;

/// _nv041838rm(gpu, GPU+1fc8 object), called only with the object present.
pub fn mig_in_use(mig: MigInputs) -> bool {
    mig.gpu_1fc8
        .is_some_and(|object| mig.gpu_92d && object.byte_3eb0 && object.ptr_3eb8)
}

pub trait MigServices {
    /// _nv033983rm(gpu, GPU+1fb8 object, instance, buffer, &value): the
    /// status and the value it leaves.
    fn nv033983(&mut self, instance: u32) -> Result<(NvStatus, u32), NvStatus>;
}

/// The Graphics function at +c78 for GV100, _nv032989rm(gpu, graphics).
/// `instance` is Graphics+1600, the engine instance the constructor stores.
pub fn graphics_slot_c78<S: Diagnostics + MigServices>(
    services: &mut S,
    mig: MigInputs,
    instance: u32,
    info: &GrManagerInfo,
) -> Result<u32, NvStatus> {
    if mig_in_use(mig) {
        let (status, value) = services.nv033983(instance)?;
        return Ok(if status == NvStatus::OK { value } else { 0 });
    }
    if instance != 0 {
        return Ok(0);
    }
    gr_manager_first_word(services, info)
}

pub trait ThreadLocal {
    /// _nv059517rm(key at +2a8 of the GPU+1fb8 object): the calling thread's
    /// value, zero when it has none. Bit 0 marks a value, the rest is the
    /// Graphics index. _nv034063rm stores it and _nv034062rm removes it.
    fn thread_local_value(&mut self) -> Result<u64, NvStatus>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupInputs {
    /// Whether GPU+1fb8 is set.
    pub gpu_1fb8: bool,
    /// Whether the key at +2a8 of that object is set. Its constructor
    /// _nv033946rm fails without one.
    pub key_2a8: bool,
    pub mig: MigInputs,
    pub gpu_52f3: bool,
    pub gpu_52f2: bool,
}

/// _nv000333rm(gpu) with _nv034037rm: the index of the GPU+1fd8 entry it
/// returns, or none for a null result.
pub fn graphics_index<S: Diagnostics + ThreadLocal>(
    services: &mut S,
    inputs: LookupInputs,
) -> Result<Option<u32>, NvStatus> {
    if !inputs.gpu_1fb8 {
        return Ok(Some(0));
    }
    match thread_graphics_index(services, inputs)? {
        Some(index) if index <= 7 => Ok(Some(index)),
        Some(_) => Ok(None),
        None => {
            services.log(LOG_LOOKUP, 0x1c9a_0000)?;
            services.assert_failed(0x1c9a)?;
            Ok(None)
        }
    }
}

/// _nv034037rm: the index, or none where it returns status 40.
fn thread_graphics_index<S: Diagnostics + ThreadLocal>(
    services: &mut S,
    inputs: LookupInputs,
) -> Result<Option<u32>, NvStatus> {
    let refuse = |services: &mut S, line: u32| {
        services.log(LOG_GRAPHICS_MANAGER, line << 16)?;
        services.assert_failed(line)?;
        Ok(None)
    };
    if !inputs.key_2a8 {
        return refuse(services, 0x290);
    }
    let value = services.thread_local_value()?;
    let found = value & 1 != 0;
    let raw = (value >> 1) as u32;
    let index = raw & 0x7fff_ffff;
    if mig_in_use(inputs.mig) {
        if !found {
            return refuse(services, 0x294);
        }
    } else {
        if !found {
            return Ok(Some(0));
        }
        if index != 0 && inputs.gpu_52f3 && !inputs.gpu_52f2 {
            services.log(LOG_GRAPHICS_MANAGER, 0x2a5_1000)?;
        }
    }
    if raw & 0x7fff_fff8 != 0 {
        return refuse(services, 0x2ab);
    }
    Ok(Some(index))
}

/// The fields of a register object (class data at .rodata+4da9740) that its
/// 32-bit write uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterObject {
    /// +78: register offset of the start of the mapping at +70.
    pub mapping_start: u32,
    /// +7c: added to every offset.
    pub base: u32,
    /// +80.
    pub length: u32,
}

/// Graphics+1858 and +185c.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicsRegisters {
    pub base: u32,
    pub length: u32,
}

/// What the Graphics function at +a50 stores for GV100 (_nv033225rm). The
/// constructor and PreInitLocked call it through _nv031723rm.
pub const GV100_GRAPHICS_REGISTERS: GraphicsRegisters = GraphicsRegisters {
    base: 0x40_0000,
    length: 0x20_0000,
};
/// What the Graphics function at +a50 stores for GP104 (`chip HAL 0x1f`,
/// `_nv005886rm` -> `_nv033224rm`): `Graphics+1858 = 0x40_0000`, `Graphics+185c = 0x20_0000`.
pub const GP104_GRAPHICS_REGISTERS: GraphicsRegisters = GraphicsRegisters {
    base: 0x40_0000,
    length: 0x20_0000,
};
/// _nv033987rm: the base the table registers are relative to.
const GRAPHICS_ORIGIN: u32 = 0x40_0000;

/// _nv031724rm(gpu, graphics, graphics+1758): the object whose +50 pointer is
/// Graphics+17a8, built as a child of the GPU+1d30 object `parent`, or none
/// when Graphics+1858 is zero. The executed status is success on both arms.
/// A zero Graphics+185c takes a failure arm that is not implemented.
pub fn graphics_register_object<D: Diagnostics>(
    diagnostics: &mut D,
    registers: GraphicsRegisters,
    parent: RegisterObject,
) -> Result<Option<RegisterObject>, NvStatus> {
    if registers.base == 0 {
        return Ok(None);
    }
    if registers.length == 0 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    // _nv037841rm, _nv006535rm, _nv003332rm and _nv037840rm with a parent.
    let offset = registers.base.wrapping_sub(GRAPHICS_ORIGIN);
    if offset.wrapping_add(registers.length) > parent.length {
        diagnostics.log(LOG_REGISTER_OBJECT, 0x12b_1110)?;
    }
    Ok(Some(RegisterObject {
        mapping_start: parent.mapping_start,
        base: offset.wrapping_add(parent.base),
        length: registers.length,
    }))
}

/// Leaves of the register object's write, _nv037851rm.
pub trait RegisterObjectServices {
    /// _nv031391rm(gpu, 0), reached through _nv031390rm: low result byte.
    fn nv031391(&mut self) -> Result<bool, NvStatus>;
    /// _nv031156rm(gpu, register, 0): the status. Non-zero drops the write.
    fn nv031156(&mut self, register: u32) -> Result<NvStatus, NvStatus>;
    /// _nv013540rm(gpu, device, instance, register, value, 0x20, &flags,
    /// thread state from _nv059477rm): the flags it leaves. Bit 1 drops the
    /// write.
    fn nv013540(&mut self, register: u32, value: u32) -> Result<u32, NvStatus>;
    /// _nv049615rm(gpu, mapping, offset in the mapping, value).
    fn mapping_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
}

/// The function at +40 of a register object's vtable: _nv003747rm,
/// _nv037850rm and _nv037851rm with width 0x20. `gpu_921` is byte GPU+921,
/// which the GV100 property initializer _nv005825rm clears.
pub fn register_object_write32<S: Diagnostics + RegisterObjectServices>(
    services: &mut S,
    gpu_921: bool,
    object: RegisterObject,
    offset: u32,
    value: u32,
) -> Result<(), NvStatus> {
    if services.nv031391()? {
        services.log(LOG_REGISTER_OBJECT, 0x198_0000)?;
        services.assert_failed(0x198)?;
    }
    let register = offset.wrapping_add(object.base);
    if !gpu_921 {
        if services.nv031156(register)? != NvStatus::OK {
            return Ok(());
        }
        if services.nv013540(register, value)? & 2 != 0 {
            return Ok(());
        }
    }
    services.mapping_write32(register.wrapping_sub(object.mapping_start), value)
}

/// Services of `graphics_pre_init_locked`.
pub trait PreInitServices: RegisterIo + Diagnostics + RegisterObjectServices + ThreadLocal {
    /// _nv031779rm(graphics + object): 0x1658 or 0x1758.
    fn nv031779(&mut self, object: u32) -> Result<(), NvStatus>;
    /// _nv031723rm(gpu, graphics, graphics+1658): the status. It calls the
    /// Graphics function at +a50 first, which for GV100 stores
    /// `GV100_GRAPHICS_REGISTERS`, then builds the object at Graphics+1658
    /// and the tables beneath it. Not implemented here.
    fn nv031723(&mut self, registers: &mut GraphicsRegisters) -> Result<NvStatus, NvStatus>;
}

/// State of Graphics instance 0 and of the objects its PreInitLocked uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreInitState {
    pub words: FeatureWords,
    pub record: FeatureRecord,
    pub inputs: Inputs,
    /// The record at +2b0 of the GPU+1fb8 object.
    pub info: Option<GrManagerInfo>,
    /// The two bitmaps at +640 and +650 of the GPU+1fb8 object.
    pub bitmap_640: [u64; 2],
    pub bitmap_650: [u64; 2],
    pub registers: GraphicsRegisters,
    /// The GPU+1d30 object.
    pub parent: RegisterObject,
    /// The object at Graphics+1758, when one has been built.
    pub register_object: Option<RegisterObject>,
    pub gpu_921: bool,
    /// Graphics+1608 and +160c, four bytes each.
    pub gr_1608: u32,
    pub gr_160c: u32,
    pub gr_1596: bool,
}

/// The `clock_gating` services of Graphics instance 0 without MIG. The
/// functions no GV100 or GP104 first-open input reaches are unavailable.
struct Loader<'a, S> {
    services: &'a mut S,
    chip: ChipTable,
    state: &'a mut PreInitState,
}

impl<S: PreInitServices> RegisterIo for Loader<'_, S> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.services.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.services.write32(offset, value)
    }
}

impl<S: PreInitServices> clock_gating::Services for Loader<'_, S> {
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        feature_state(
            self.services,
            &self.state.words,
            &mut self.state.record,
            feature,
            descriptor,
        )
    }
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        record_feature(
            self.services,
            &mut self.state.record,
            feature,
            descriptor,
            flag,
        )
    }
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        let mig = match self.chip {
            ChipTable::Gv100 => GV100_MIG,
            ChipTable::Gp104 => GP104_MIG,
        };
        let inputs = LookupInputs {
            gpu_1fb8: true,
            key_2a8: true,
            mig,
            gpu_52f3: false,
            gpu_52f2: false,
        };
        // Another thread-local index selects another Graphics object, and a
        // missing register object is a null call in the original.
        if graphics_index(self.services, inputs)? != Some(0) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.state.register_object.map(|_| ()).ok_or(INVALID_STATE)
    }
    fn graphics_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let object = self.state.register_object.ok_or(INVALID_STATE)?;
        register_object_write32(self.services, self.state.gpu_921, object, offset, value)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_118(&mut self, _flag: bool) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        // The original reads through the +2b0 pointer without testing it.
        let info = self.state.info.ok_or(INVALID_STATE)?;
        gr_manager_first_word(self.services, &info)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// The Graphics PreInitLocked body `_nv033667rm(gpu, graphics)` for Graphics
/// instance 0 of a GPU on which `mig_in_use` is false (`GV100_MIG`/`GP104_MIG`),
/// with the `GPU+1fb8` object present, selecting the chip's clock-gating tables
/// (`ChipTable::Gv100` or `ChipTable::Gp104`). Returns the executed original status.
///
/// On a path where the original would call through a missing object the
/// outer error is returned instead.
pub fn graphics_pre_init_locked_for<S: PreInitServices>(
    services: &mut S,
    chip: ChipTable,
    state: &mut PreInitState,
) -> Result<NvStatus, NvStatus> {
    if state.info.is_some_and(|info| info.word_25c & 1 != 0) {
        return Ok(NvStatus::OK);
    }
    // _nv017885rm and _nv017897rm with bit instance + 1.
    state.bitmap_640[0] &= !2;
    state.bitmap_650[0] |= 2;
    if state.registers.base != 0 {
        services.nv031779(0x1658)?;
        services.nv031779(0x1758)?;
        state.register_object = None;
    }
    let status = services.nv031723(&mut state.registers)?;
    if status != NvStatus::OK {
        services.log(LOG_GRAPHICS, 0x308_1000)?;
        services.assert_status(status, 0x308)?;
        return Ok(status);
    }
    if let Some(object) = graphics_register_object(services, state.registers, state.parent)? {
        state.register_object = Some(object);
    }
    // Graphics+d10, then Graphics+1348 (GV100 & GP104 `_nv033433rm`).
    if services.read32(clock_gating::PMC_ENABLE)? & clock_gating::PMC_ENABLE_GRAPHICS != 0 {
        state.gr_1608 = 0x0101_0101;
        state.gr_160c = 0x0101_0101;
    }
    let (inputs, graphics) = (
        state.inputs,
        GraphicsInputs {
            gr_160c: state.gr_160c & 0xff != 0,
            gr_1596: state.gr_1596,
        },
    );
    clock_gating::graphics_clock_gating_for(
        &mut Loader {
            services,
            chip,
            state,
        },
        chip,
        inputs,
        graphics,
    )?;
    Ok(NvStatus::OK)
}

/// GV100 wrapper around [`graphics_pre_init_locked_for`].
pub fn graphics_pre_init_locked<S: PreInitServices>(
    services: &mut S,
    state: &mut PreInitState,
) -> Result<NvStatus, NvStatus> {
    graphics_pre_init_locked_for(services, ChipTable::Gv100, state)
}

/// The GPU+22c8 object as its constructor _nv042751rm leaves it on GV100, for
/// the fields the table loads read. The property initializer _nv005803rm
/// stores bytes 269 and 280 as zero and 244 as one, so the constructor builds
/// the +11d8 object; its initializer _nv005773rm stores bytes 189 and 18b as
/// zero and leaves 183 and 184 as allocated (zero), and the only later stores
/// to those two clear them. The +11c0 pointer is set by _nv021616rm.
pub const GV100_OBJECT_22C8: Object22c8 = Object22c8 {
    ptr_11c0: true,
    byte_269: false,
    byte_280: false,
    child_11d8: Some(Child11d8 {
        byte_183: false,
        byte_184: false,
        byte_189: false,
        byte_18b: false,
    }),
};

/// The `GPU+22c8` (OBJLPWR) object as `_nv042751rm` leaves it on GP104 (`chip HAL 0x1f`):
/// `_nv005803rm` stores `+244 = 1`, `+269 = 0`, `+280 = 0`, and `_nv005773rm` leaves
/// `+183/+184` zero and stores `+189 = 0`, `+18b = 0`.
pub const GP104_OBJECT_22C8: Object22c8 = GV100_OBJECT_22C8;

/// Shared first-open `PreInitState` builder for GV100 and GP104 (`chip HAL 0x1f`).
pub fn first_open_for(
    chip: ChipTable,
    registry: RegistryOverrides,
    info: GrManagerInfo,
    bitmap_640: [u64; 2],
    bitmap_650: [u64; 2],
    parent: RegisterObject,
    gpu_921: bool,
) -> PreInitState {
    let (object_22c8, registers) = match chip {
        ChipTable::Gv100 => (GV100_OBJECT_22C8, GV100_GRAPHICS_REGISTERS),
        ChipTable::Gp104 => (GP104_OBJECT_22C8, GP104_GRAPHICS_REGISTERS),
    };
    PreInitState {
        words: registry.words,
        record: FeatureRecord::default(),
        inputs: Inputs {
            gpu_22c8: Some(object_22c8),
            gpu_6d41: registry.gpu_6d41,
        },
        info: Some(info),
        bitmap_640,
        bitmap_650,
        registers,
        parent,
        register_object: None,
        gpu_921,
        gr_1608: 0,
        gr_160c: 0,
        gr_1596: false,
    }
}

/// State of Graphics instance 0 of a GV100 when its PreInitLocked first runs.
///
/// Required, because they depend on the machine or on state not established:
/// - `registry`: `read_registry_overrides` on the bytes of a new GPU object
///   (both false).
/// - `info`: the record `set_gr_manager_info` filled from the OBJBUS
///   PreInitLocked reads, which runs before Graphics in engine order.
/// - `bitmap_640`, `bitmap_650`: the GPU+1fb8 object's bitmaps as they are.
/// - `parent`: the GPU+1d30 register object.
/// - `gpu_921`: byte GPU+921. The property initializer clears it; three
///   other routines set it and when they run was not established.
///
/// Verified constants: the GPU+22c8 object (`GV100_OBJECT_22C8`),
/// Graphics+1596 (property initializer _nv005782rm stores zero and nothing
/// else writes it), Graphics+1858/185c (`GV100_GRAPHICS_REGISTERS`, stored by
/// the constructor's _nv031723rm call) and Graphics+1608/160c (zero until
/// PreInitLocked stores them).
pub fn gv100_first_open(
    registry: RegistryOverrides,
    info: GrManagerInfo,
    bitmap_640: [u64; 2],
    bitmap_650: [u64; 2],
    parent: RegisterObject,
    gpu_921: bool,
) -> PreInitState {
    first_open_for(
        ChipTable::Gv100,
        registry,
        info,
        bitmap_640,
        bitmap_650,
        parent,
        gpu_921,
    )
}

/// State of Graphics instance 0 of a GP104 (`chip HAL 0x1f`, Tesla P4) when
/// its `StatePreInitLocked` (`_nv033667rm`) first runs.
///
/// Verified against stock `580.178.04` `nv-kernel.o_binary` (`chip HAL 0x1f`):
/// `GPU+6e8 = _nv031029rm` (`0`), `GPU+92d = false` (`_nv005825rm`),
/// `Graphics+a50 = _nv033224rm` (`GP104_GRAPHICS_REGISTERS`),
/// `Graphics+c78 = _nv032989rm` (`_nv005887rm`),
/// `Graphics+1348 = _nv033433rm` (`_nv005889rm`),
/// `Graphics+1596 = false` (`_nv005782rm`), and `GP104_OBJECT_22C8`.
pub fn gp104_first_open(
    registry: RegistryOverrides,
    info: GrManagerInfo,
    bitmap_640: [u64; 2],
    bitmap_650: [u64; 2],
    parent: RegisterObject,
    gpu_921: bool,
) -> PreInitState {
    first_open_for(
        ChipTable::Gp104,
        registry,
        info,
        bitmap_640,
        bitmap_650,
        parent,
        gpu_921,
    )
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::clock_gating_tables::{BLCG, SLCG};
    use super::*;
    use std::{format, string::String, vec::Vec};

    #[derive(Default)]
    struct Model {
        trace: Vec<String>,
        reads: Vec<u32>,
        registry: Vec<(&'static str, u32)>,
        thread_local: u64,
        mig: (u32, u32),
        loop_active: bool,
        sanity: u32,
        filter: u32,
        status_1723: u32,
    }
    impl Diagnostics for Model {
        fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("l:{module:x}:{location:x}"));
            Ok(())
        }
        fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("a:{line:x}"));
            Ok(())
        }
        fn assert_status(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("as:{:x}:{line:x}", status.0));
            Ok(())
        }
    }
    impl Registry for Model {
        fn registry_dword(&mut self, key: &'static str) -> Result<Option<u32>, NvStatus> {
            self.trace.push(format!("k:{key}"));
            Ok(self
                .registry
                .iter()
                .find(|entry| entry.0 == key)
                .map(|entry| entry.1))
        }
    }
    impl MigServices for Model {
        fn nv033983(&mut self, instance: u32) -> Result<(NvStatus, u32), NvStatus> {
            let (status, value) = self.mig;
            self.trace
                .push(format!("m:{instance:x}:{status:x}:{value:x}"));
            Ok((NvStatus(status), value))
        }
    }
    impl ThreadLocal for Model {
        fn thread_local_value(&mut self) -> Result<u64, NvStatus> {
            self.trace.push(format!("t:{:x}", self.thread_local));
            Ok(self.thread_local)
        }
    }
    impl RegisterObjectServices for Model {
        fn nv031391(&mut self) -> Result<bool, NvStatus> {
            self.trace
                .push(format!("lp:{:x}", u32::from(self.loop_active)));
            Ok(self.loop_active)
        }
        fn nv031156(&mut self, register: u32) -> Result<NvStatus, NvStatus> {
            self.trace
                .push(format!("sc:{register:x}:{:x}", self.sanity));
            Ok(NvStatus(self.sanity))
        }
        fn nv013540(&mut self, register: u32, value: u32) -> Result<u32, NvStatus> {
            self.trace
                .push(format!("f:{register:x}:{value:x}:{:x}", self.filter));
            Ok(self.filter)
        }
        fn mapping_write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("o:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl RegisterIo for Model {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self.reads.remove(0);
            self.trace.push(format!("r:{offset:x}:{value:x}"));
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("w:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl PreInitServices for Model {
        fn nv031779(&mut self, object: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("d:{object:x}"));
            Ok(())
        }
        fn nv031723(&mut self, _: &mut GraphicsRegisters) -> Result<NvStatus, NvStatus> {
            self.trace.push(format!("c1723:{:x}", self.status_1723));
            Ok(NvStatus(self.status_1723))
        }
    }

    const NO_OVERRIDES: RegistryOverrides = RegistryOverrides {
        words: FeatureWords {
            power_feature: 0,
            power_feature2: 0,
            clk_slow_down: 0,
            elcg: 0,
            blcg: u32::MAX,
            fspg: 0,
            slcg: u32::MAX,
            gpu_6d62: false,
        },
        gpu_6d41: false,
    };
    const BAR0: RegisterObject = RegisterObject {
        mapping_start: 0,
        base: 0,
        length: 0x100_0000,
    };

    fn v100_info() -> GrManagerInfo {
        // Registers 120078, 22430 and 22434 of the traced V100: 6, 6 and 7.
        let mut info = GrManagerInfo::default();
        set_gr_manager_info(&mut info, 6, 6, 7, 42);
        info
    }

    #[test]
    fn an_empty_registry_gives_the_defaults_and_state_zero() {
        let mut model = Model::default();
        let overrides = read_registry_overrides(&mut model, false, false).unwrap();
        assert_eq!(overrides, NO_OVERRIDES);
        let keys: Vec<String> = REGISTRY_KEYS.iter().map(|key| format!("k:{key}")).collect();
        assert_eq!(model.trace, keys);
        let mut record = FeatureRecord::default();
        for (feature, descriptor) in [(7, 0xd334_df00), (7, 0x174e_2100), (0x13, 0xd334_df00)] {
            let state = feature_state(
                &mut model,
                &overrides.words,
                &mut record,
                feature,
                descriptor,
            );
            assert_eq!(state, Ok(0));
        }
        assert_eq!(record, FeatureRecord::default());
        assert_eq!(model.trace.len(), keys.len());
    }

    #[test]
    fn the_engine_word_decides_when_the_feature_field_is_two() {
        let mut model = Model::default();
        let mut record = FeatureRecord::default();
        let words = FeatureWords {
            power_feature: 2 << 18,
            blcg: 0xffff_fff1,
            ..NO_OVERRIDES.words
        };
        let graphics = feature_state(&mut model, &words, &mut record, 7, 0xd334_df00);
        let other = feature_state(&mut model, &words, &mut record, 7, 0x174e_2100);
        assert_eq!((graphics, other), (Ok(1), Ok(0xf)));
        assert!(record.engine_field_read[5]);
        record_feature(&mut model, &mut record, 7, 0xd334_df00, false).unwrap();
        assert_eq!((record.words[5], record.words[0]), (1, 2 << 18));
    }

    #[test]
    fn first_open_writes_every_table_at_its_own_offset() {
        let mut model = Model {
            reads: [0x1fec_dff1; 2].into(),
            ..Model::default()
        };
        let mut state = gv100_first_open(NO_OVERRIDES, v100_info(), [0; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked(&mut model, &mut state),
            Ok(NvStatus::OK)
        );
        let table = |ident: u32| BLCG.iter().find(|entry| entry.0 == ident).unwrap().1;
        let second = |ident: u32| SLCG.iter().find(|entry| entry.0 == ident).unwrap().1;
        let mut expected: Vec<String> = Vec::new();
        for ident in clock_gating::GRAPHICS_TABLES {
            expected.extend(
                table(ident)
                    .iter()
                    .map(|e| format!("o:{:x}:{:x}", e.0, e.1)),
            );
        }
        let direct = table(clock_gating::TABLE_13B000);
        expected.extend(direct.iter().map(|e| format!("w:{:x}:{:x}", e.0, e.1)));
        for ident in clock_gating::GRAPHICS_TABLES {
            expected.extend(
                second(ident)
                    .iter()
                    .map(|e| format!("o:{:x}:{:x}", e.0, e.1)),
            );
        }
        let writes: Vec<&String> = model
            .trace
            .iter()
            .filter(|entry| entry.starts_with(['o', 'w']))
            .collect();
        assert_eq!(writes.len(), 103);
        assert!(writes.iter().copied().eq(expected.iter()));
        assert_eq!(
            model.trace[..5],
            [
                "d:1658",
                "d:1758",
                "c1723:0",
                "r:200:1fecdff1",
                "r:200:1fecdff1"
            ]
        );
        assert_eq!(
            state.register_object,
            Some(RegisterObject {
                mapping_start: 0,
                base: 0,
                length: 0x20_0000
            })
        );
        assert_eq!((state.gr_160c, state.bitmap_650[0]), (0x0101_0101, 2));
        // Feature 7 is recorded in word 0 and per engine in word 5, feature
        // 0x13 in words 1 and 7.
        assert_eq!(state.record.words[0], 2 << 18);
        assert_eq!(state.record.words[5], 3 | 3 << 8);
        assert_eq!((state.record.words[1], state.record.words[7]), (2 << 6, 1));
        assert_eq!(state.record.engine_field_read, [false; 8]);
    }

    #[test]
    fn graphics_held_in_reset_only_rebuilds_the_register_object() {
        let mut model = Model {
            reads: [0x1fec_cff1; 2].into(),
            ..Model::default()
        };
        let mut state = gv100_first_open(NO_OVERRIDES, v100_info(), [0; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked(&mut model, &mut state),
            Ok(NvStatus::OK)
        );
        assert_eq!(
            model.trace,
            [
                "d:1658",
                "d:1758",
                "c1723:0",
                "r:200:1feccff1",
                "r:200:1feccff1"
            ]
        );
        assert_eq!((state.gr_160c, state.record), (0, FeatureRecord::default()));
    }

    #[test]
    fn a_parent_base_moves_every_graphics_write() {
        let mut model = Model::default();
        let parent = RegisterObject {
            mapping_start: 0x1000,
            base: 0x2000,
            length: 0x100_0000,
        };
        let object = graphics_register_object(&mut model, GV100_GRAPHICS_REGISTERS, parent)
            .unwrap()
            .unwrap();
        register_object_write32(&mut model, true, object, 0x40_41f0, 0xc646).unwrap();
        assert_eq!(model.trace, ["lp:0", "o:4051f0:c646"]);
    }

    #[test]
    fn a_missing_gr_manager_record_is_refused_before_the_dependent_tables() {
        let mut model = Model {
            reads: [0x1fec_dff1; 2].into(),
            ..Model::default()
        };
        let mut state = gv100_first_open(NO_OVERRIDES, v100_info(), [0; 2], [0; 2], BAR0, false);
        state.info = None;
        assert_eq!(
            graphics_pre_init_locked(&mut model, &mut state),
            Err(INVALID_STATE)
        );
        // Table 0x400000 and 0x400001 of the first family were written.
        let writes = model.trace.iter().filter(|e| e.starts_with('o')).count();
        assert_eq!(writes, 13);
    }

    fn hex(word: &str) -> u32 {
        u32::from_str_radix(word, 16).unwrap()
    }

    fn words_of(values: &[u32], gpu_6d62: u32) -> FeatureWords {
        // Oracle order: GPU+6a6c, 6a70, 6a98, 6a78, 6a80, 6a84, 6a88.
        FeatureWords {
            power_feature: values[0],
            power_feature2: values[1],
            clk_slow_down: values[2],
            elcg: values[3],
            blcg: values[4],
            fspg: values[5],
            slcg: values[6],
            gpu_6d62: gpu_6d62 != 0,
        }
    }

    fn mig_of(values: &[u32]) -> MigInputs {
        MigInputs {
            gpu_1fc8: (values[0] != 0).then_some(Object1fc8 {
                byte_3eb0: values[2] != 0,
                ptr_3eb8: values[3] != 0,
            }),
            gpu_92d: values[1] != 0,
        }
    }

    fn record_words(record: &FeatureRecord) -> Vec<String> {
        record
            .words
            .iter()
            .map(|word| format!("{word:x}"))
            .collect()
    }

    #[test]
    #[ignore = "requires the hash-pinned original clock-gating providers oracle"]
    fn compare_original_clock_gating_providers() {
        let path = std::env::var_os("NV_RS_CLOCK_GATING_PROVIDERS_ORACLE")
            .expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let (mut tables, mut counts) = ([0usize; 3], [0usize; 9]);
        for line in fixture.lines() {
            let fields: Vec<&str> = line.split(';').collect();
            if fields[0] == "T" {
                let [_, kind, row] = fields.as_slice() else {
                    panic!("malformed providers oracle");
                };
                let index = match *kind {
                    "F" => {
                        let (a, b, c, d) = FEATURES[tables[0]];
                        let words: Vec<u32> = row.split_whitespace().map(hex).collect();
                        assert_eq!(words, [a, b, c, d], "{line}");
                        0
                    }
                    "E" => {
                        let (a, b, c, d, e) = ENGINE_FEATURES[tables[1]];
                        let words: Vec<u32> = row.split_whitespace().map(hex).collect();
                        assert_eq!(words, [a, b, c, d, e], "{line}");
                        1
                    }
                    "K" => {
                        assert_eq!(*row, REGISTRY_KEYS[tables[2]], "{line}");
                        2
                    }
                    _ => panic!("malformed providers oracle"),
                };
                tables[index] += 1;
                continue;
            }
            let [kind, inputs, result, expected] = fields.as_slice() else {
                panic!("malformed providers oracle");
            };
            let v: Vec<u32> = inputs.split_whitespace().map(hex).collect();
            let mut model = Model::default();
            let (actual, mut events): (String, Vec<String>);
            let entry = match *kind {
                "F" => {
                    let mut record = FeatureRecord::default();
                    let state = feature_state(
                        &mut model,
                        &words_of(&v[2..9], v[9]),
                        &mut record,
                        v[0],
                        v[1],
                    )
                    .unwrap();
                    assert_eq!(record.words, [0; 13], "{line}");
                    actual = format!("{state:x}");
                    events = (0..8)
                        .filter(|index| record.engine_field_read[*index])
                        .map(|index| format!("g{:x}=1", 0x6dc4 + index))
                        .collect();
                    0
                }
                "M" | "R" => {
                    let mut record = FeatureRecord {
                        words: [v[3]; 13],
                        ..FeatureRecord::default()
                    };
                    if *kind == "M" {
                        record_feature_value(&mut model, &mut record, v[0], v[1], v[2]).unwrap();
                    } else {
                        record_feature(&mut model, &mut record, v[0], v[1], v[2] != 0).unwrap();
                    }
                    assert_eq!(record.engine_field_read, [false; 8], "{line}");
                    actual = "-".into();
                    events = record_words(&record);
                    if *kind == "M" {
                        1
                    } else {
                        2
                    }
                }
                "W" => {
                    for (index, key) in REGISTRY_KEYS.into_iter().enumerate() {
                        if v[0] >> index & 1 != 0 {
                            model.registry.push((key, v[1 + index]));
                        }
                    }
                    let overrides =
                        read_registry_overrides(&mut model, v[10] != 0, v[11] != 0).unwrap();
                    // The harness checks the order of the keys itself.
                    let keys: Vec<String> =
                        REGISTRY_KEYS.iter().map(|key| format!("k:{key}")).collect();
                    let asked: Vec<String> = model
                        .trace
                        .iter()
                        .filter(|entry| entry.starts_with("k:"))
                        .cloned()
                        .collect();
                    assert_eq!(asked, keys, "{line}");
                    model.trace.retain(|entry| !entry.starts_with("k:"));
                    let w = overrides.words;
                    actual = "0".into();
                    events = [
                        w.power_feature,
                        w.power_feature2,
                        w.clk_slow_down,
                        w.elcg,
                        w.blcg,
                        w.fspg,
                        w.slcg,
                        u32::from(w.gpu_6d62),
                        u32::from(overrides.gpu_6d41),
                    ]
                    .iter()
                    .map(|word| format!("{word:x}"))
                    .collect();
                    3
                }
                "I" => {
                    let mut info = GrManagerInfo::default();
                    set_gr_manager_info(&mut info, v[0], v[1], v[2], v[3]);
                    assert_eq!(info.word_25c, 0);
                    actual = "-".into();
                    events = info.words.iter().map(|word| format!("{word:x}")).collect();
                    events.push(format!("{:x}", u32::from(info.valid)));
                    4
                }
                "C" => {
                    model.mig = (v[7], v[8]);
                    let info = GrManagerInfo {
                        words: [v[6], 0, 0, 0],
                        valid: v[5] != 0,
                        word_25c: 0,
                    };
                    let value =
                        graphics_slot_c78(&mut model, mig_of(&v[..4]), v[4], &info).unwrap();
                    actual = format!("{value:x}");
                    events = Vec::new();
                    5
                }
                "G" => {
                    model.thread_local = u64::from(v[2]) | u64::from(v[3]) << 32;
                    let inputs = LookupInputs {
                        gpu_1fb8: v[0] != 0,
                        key_2a8: v[1] != 0,
                        mig: mig_of(&v[4..8]),
                        gpu_52f3: v[8] != 0,
                        gpu_52f2: v[9] != 0,
                    };
                    let index = graphics_index(&mut model, inputs).unwrap();
                    actual = index.map_or("-".into(), |index| format!("{index:x}"));
                    events = Vec::new();
                    6
                }
                "A" => {
                    let parent = RegisterObject {
                        mapping_start: v[2],
                        base: v[0],
                        length: v[1],
                    };
                    model.sanity = v[4];
                    model.filter = v[5];
                    model.loop_active = v[6] != 0;
                    let object =
                        graphics_register_object(&mut model, GV100_GRAPHICS_REGISTERS, parent)
                            .unwrap()
                            .unwrap();
                    model.trace.push(format!(
                        "n:{:x}:{:x}:{:x}",
                        object.mapping_start, object.base, object.length
                    ));
                    register_object_write32(&mut model, v[3] != 0, object, v[7], v[8]).unwrap();
                    actual = "0".into();
                    events = Vec::new();
                    7
                }
                "P" => {
                    let [enable, word_c, valid, info, done, base] =
                        [v[0], v[9], v[10], v[11], v[12], v[13]];
                    let [status_1723, gpu_921, gpu_6d41, lpwr, child] =
                        [v[17], v[18], v[19], v[20], v[21]];
                    let [byte_183, byte_184, word_160c, gr_1596] = [v[22], v[23], v[24], v[25]];
                    model.reads = [enable; 2].into();
                    model.status_1723 = status_1723;
                    let mut state = PreInitState {
                        words: words_of(&v[1..8], v[8]),
                        record: FeatureRecord::default(),
                        inputs: Inputs {
                            gpu_22c8: (lpwr != 0).then_some(Object22c8 {
                                child_11d8: (child != 0).then_some(Child11d8 {
                                    byte_183: byte_183 != 0,
                                    byte_184: byte_184 != 0,
                                    byte_189: false,
                                    byte_18b: false,
                                }),
                                ..GV100_OBJECT_22C8
                            }),
                            gpu_6d41: gpu_6d41 != 0,
                        },
                        info: (info != 0).then_some(GrManagerInfo {
                            words: [word_c, 0, 0, 0],
                            valid: valid != 0,
                            word_25c: done,
                        }),
                        bitmap_640: [u64::MAX; 2],
                        bitmap_650: [0; 2],
                        registers: if base != 0 {
                            GV100_GRAPHICS_REGISTERS
                        } else {
                            GraphicsRegisters { base: 0, length: 0 }
                        },
                        parent: RegisterObject {
                            mapping_start: v[16],
                            base: v[14],
                            length: v[15],
                        },
                        register_object: None,
                        gpu_921: gpu_921 != 0,
                        gr_1608: 0,
                        gr_160c: word_160c,
                        gr_1596: gr_1596 != 0,
                    };
                    let status = graphics_pre_init_locked(&mut model, &mut state).unwrap();
                    actual = format!("{:x}", status.0);
                    events = std::vec![
                        format!("b640:{:x}", state.bitmap_640[0]),
                        format!("b650:{:x}", state.bitmap_650[0]),
                        format!("gr1608:{:x}", state.gr_1608),
                        format!("gr160c:{:x}", state.gr_160c),
                    ];
                    events.extend(
                        record_words(&state.record)
                            .iter()
                            .map(|w| format!("rec:{w}")),
                    );
                    events.extend(
                        (0..8)
                            .filter(|index| state.record.engine_field_read[*index])
                            .map(|index| format!("seen:{index:x}")),
                    );
                    assert_eq!((state.bitmap_640[1], state.bitmap_650[1]), (u64::MAX, 0));
                    8
                }
                _ => panic!("malformed providers oracle"),
            };
            assert_eq!(actual, *result, "{line}");
            model.trace.append(&mut events);
            assert_eq!(model.trace.join(" "), *expected, "{line}");
            counts[entry] += 1;
        }
        assert_eq!(tables, [FEATURES.len(), ENGINE_FEATURES.len(), 9]);
        assert_eq!(tables, [0x20, 0x29, 9]);
        assert_eq!(counts, [10212, 13986, 6216, 192, 4, 198, 378, 432, 50]);
    }

    fn first_byte(entry: &str) -> u8 {
        entry.as_bytes().first().copied().unwrap_or(0)
    }

    fn p4_info() -> GrManagerInfo {
        // Tesla P4 (GP104): 2 GPCs, 10 TPCs/GPC max, 20 TPCs total (`0x120078`/`0x22430`/`0x22434`).
        let mut info = GrManagerInfo::default();
        set_gr_manager_info(&mut info, 2, 2, 10, 20);
        info
    }

    #[test]
    fn gp104_first_open_pre_init_loads_all_gp104_gr_blcg_slcg_tables() {
        use super::super::clock_gating::{blcg_table_for, slcg_table_for};

        let mut model = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            ..Model::default()
        };
        let overrides = read_registry_overrides(&mut model, false, false).unwrap();
        assert_eq!(overrides, NO_OVERRIDES);
        model.trace.clear();

        let mut state = gp104_first_open(overrides, p4_info(), [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(state.registers, GP104_GRAPHICS_REGISTERS);
        assert_eq!(state.inputs.gpu_22c8, Some(GP104_OBJECT_22C8));
        assert!(!mig_in_use(GP104_MIG));

        let status =
            graphics_pre_init_locked_for(&mut model, ChipTable::Gp104, &mut state).unwrap();
        assert_eq!(status, NvStatus::OK);
        assert!(model.reads.is_empty());
        assert_eq!(
            model.trace[..5],
            ["d:1658", "d:1758", "c1723:0", "r:200:1000", "r:200:1000"]
        );
        assert_eq!(state.bitmap_640[0], !2u64);
        assert_eq!(state.bitmap_650[0], 2);
        assert_eq!(state.gr_1608, 0x0101_0101);
        assert_eq!(state.gr_160c, 0x0101_0101);
        assert_eq!(
            state.register_object,
            Some(RegisterObject {
                mapping_start: 0,
                base: 0,
                length: GP104_GRAPHICS_REGISTERS.length,
            })
        );
        assert_eq!(state.record.words[0], 2 << 18);
        assert_eq!(state.record.words[5], 3 | 3 << 8);
        assert_eq!((state.record.words[1], state.record.words[7]), (2 << 6, 1));
        assert_eq!(state.record.engine_field_read, [false; 8]);

        let mut expected: Vec<String> = Vec::new();
        for ident in clock_gating::GRAPHICS_TABLES {
            expected.extend(
                blcg_table_for(ChipTable::Gp104, ident)
                    .iter()
                    .map(|e| format!("o:{:x}:{:x}", e.0, e.1)),
            );
        }
        expected.extend(
            blcg_table_for(ChipTable::Gp104, clock_gating::TABLE_13B000)
                .iter()
                .map(|e| format!("w:{:x}:{:x}", e.0, e.1)),
        );
        for ident in clock_gating::GRAPHICS_TABLES {
            expected.extend(
                slcg_table_for(ChipTable::Gp104, ident)
                    .iter()
                    .map(|e| format!("o:{:x}:{:x}", e.0, e.1)),
            );
        }
        let writes: Vec<&String> = model
            .trace
            .iter()
            .filter(|entry| matches!(first_byte(entry), b'o' | b'w'))
            .collect();
        assert_eq!(writes.len(), expected.len());
        assert!(writes.iter().copied().eq(expected.iter()));

        // Side-by-side chip dispatch check: GP104 writes differ from GV100.
        let mut gv_model = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            ..Model::default()
        };
        let mut gv_state =
            gv100_first_open(NO_OVERRIDES, p4_info(), [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked_for(&mut gv_model, ChipTable::Gv100, &mut gv_state),
            Ok(NvStatus::OK)
        );
        let gv_writes: Vec<&String> = gv_model
            .trace
            .iter()
            .filter(|entry| matches!(first_byte(entry), b'o' | b'w'))
            .collect();
        assert_ne!(writes, gv_writes);
    }

    #[test]
    fn gp104_pre_init_handles_overrides_early_returns_and_edge_cases() {
        use super::super::clock_gating::{blcg_table_for, slcg_table_for};

        let info = p4_info();

        // 1. word_25c bit 0 set: returns OK without touching registers or bitmaps.
        let mut done_info = info;
        done_info.word_25c = 1;
        let mut model = Model::default();
        let mut state =
            gp104_first_open(NO_OVERRIDES, done_info, [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked_for(&mut model, ChipTable::Gp104, &mut state),
            Ok(NvStatus::OK)
        );
        assert!(model.trace.is_empty());
        assert_eq!(state.bitmap_640[0], u64::MAX);

        // 2. PMC_ENABLE_GRAPHICS clear: gr_1608/gr_160c stay 0, exact trace without table writes.
        let mut pmc_off = Model {
            reads: [0; 2].into(),
            ..Model::default()
        };
        let mut state_off =
            gp104_first_open(NO_OVERRIDES, info, [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked_for(&mut pmc_off, ChipTable::Gp104, &mut state_off),
            Ok(NvStatus::OK)
        );
        assert!(pmc_off.reads.is_empty());
        assert_eq!((state_off.gr_1608, state_off.gr_160c), (0, 0));
        assert_eq!(
            pmc_off.trace,
            ["d:1658", "d:1758", "c1723:0", "r:200:0", "r:200:0"]
        );

        // 3. nv031723 failure propagates status and logs without creating register object or writes.
        let mut fail_1723 = Model {
            status_1723: 0x40,
            ..Model::default()
        };
        let mut state_fail =
            gp104_first_open(NO_OVERRIDES, info, [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked_for(&mut fail_1723, ChipTable::Gp104, &mut state_fail),
            Ok(NvStatus(0x40))
        );
        assert!(state_fail.register_object.is_none());
        assert_eq!(
            fail_1723.trace,
            [
                "d:1658",
                "d:1758",
                "c1723:40",
                "l:e3b5d95:3081000",
                "as:40:308"
            ]
        );

        // 4. Global BLCG/SLCG disable (RMPowerFeature=1<<18, RMPowerFeature2=1<<6) writes
        //    zero for every GP104 BLCG register and entry.2 for every GP104 SLCG register.
        let mut disabled = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            registry: [("RMPowerFeature", 1 << 18), ("RMPowerFeature2", 1 << 6)].into(),
            ..Model::default()
        };
        let overrides = read_registry_overrides(&mut disabled, false, false).unwrap();
        disabled.trace.clear();
        let mut state_disabled =
            gp104_first_open(overrides, info, [u64::MAX; 2], [0; 2], BAR0, false);
        assert_eq!(
            graphics_pre_init_locked_for(&mut disabled, ChipTable::Gp104, &mut state_disabled),
            Ok(NvStatus::OK)
        );
        let mut expected_disabled: Vec<String> = Vec::new();
        for ident in clock_gating::GRAPHICS_TABLES {
            expected_disabled.extend(
                blcg_table_for(ChipTable::Gp104, ident)
                    .iter()
                    .map(|e| format!("o:{:x}:0", e.0)),
            );
        }
        expected_disabled.extend(
            blcg_table_for(ChipTable::Gp104, clock_gating::TABLE_13B000)
                .iter()
                .map(|e| format!("w:{:x}:0", e.0)),
        );
        for ident in clock_gating::GRAPHICS_TABLES {
            expected_disabled.extend(
                slcg_table_for(ChipTable::Gp104, ident)
                    .iter()
                    .map(|e| format!("o:{:x}:{:x}", e.0, e.2)),
            );
        }
        let disabled_writes: Vec<&String> = disabled
            .trace
            .iter()
            .filter(|entry| matches!(first_byte(entry), b'o' | b'w'))
            .collect();
        assert!(disabled_writes.iter().copied().eq(expected_disabled.iter()));
        assert_eq!(state_disabled.record.words[0], 2 << 18);
        assert_eq!(state_disabled.record.words[5], 1 | (1 << 8));
        assert_eq!(
            (
                state_disabled.record.words[1],
                state_disabled.record.words[7]
            ),
            (0, 0)
        );

        // 5. gpu_921 = true skips sanity/filter checks while still writing all GP104 tables.
        let mut fast = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            ..Model::default()
        };
        let mut state_fast =
            gp104_first_open(NO_OVERRIDES, info, [u64::MAX; 2], [0; 2], BAR0, true);
        assert_eq!(
            graphics_pre_init_locked_for(&mut fast, ChipTable::Gp104, &mut state_fast),
            Ok(NvStatus::OK)
        );
        assert!(!fast
            .trace
            .iter()
            .any(|e| matches!(first_byte(e), b's' | b'f')));
        assert!(fast.trace.iter().any(|e| first_byte(e) == b'o'));

        // 6. Missing register object (registers.base == 0) refuses with INVALID_STATE before writes.
        let mut no_reg = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            ..Model::default()
        };
        let mut state_no_reg =
            gp104_first_open(NO_OVERRIDES, info, [u64::MAX; 2], [0; 2], BAR0, false);
        state_no_reg.registers.base = 0;
        assert_eq!(
            graphics_pre_init_locked_for(&mut no_reg, ChipTable::Gp104, &mut state_no_reg),
            Err(INVALID_STATE)
        );
        assert!(!no_reg
            .trace
            .iter()
            .any(|e| matches!(first_byte(e), b'o' | b'w')));

        // 7. info.words[0] == 0 skips 0x40_0002 / 0x40_0003; gr_1596 = true stops before SLCG.
        let mut zero_gpc = info;
        zero_gpc.words[0] = 0;
        let mut gpc0 = Model {
            reads: [clock_gating::PMC_ENABLE_GRAPHICS; 2].into(),
            ..Model::default()
        };
        let mut state_gpc0 =
            gp104_first_open(NO_OVERRIDES, zero_gpc, [u64::MAX; 2], [0; 2], BAR0, false);
        state_gpc0.gr_1596 = true;
        assert_eq!(
            graphics_pre_init_locked_for(&mut gpc0, ChipTable::Gp104, &mut state_gpc0),
            Err(NvStatus::NOT_SUPPORTED)
        );
        let expected_blcg_01 = blcg_table_for(ChipTable::Gp104, 0x40_0000).len()
            + blcg_table_for(ChipTable::Gp104, 0x40_0001).len();
        let expected_w = blcg_table_for(ChipTable::Gp104, clock_gating::TABLE_13B000).len();
        assert_eq!(
            gpc0.trace.iter().filter(|e| first_byte(e) == b'o').count(),
            expected_blcg_01
        );
        assert_eq!(
            gpc0.trace.iter().filter(|e| first_byte(e) == b'w').count(),
            expected_w
        );
    }
}
