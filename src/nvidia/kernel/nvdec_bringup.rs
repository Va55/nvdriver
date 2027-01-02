//! Direct bring-up level 5: the GV100 MemorySystem Load step that runs an HS
//! Falcon image on NVDEC (core `gpu::nvdec_hs_run`).
//!
//! No NVDEC, MemorySystem, KernelFifo, OBJLSFM or VBIOS object is constructed
//! in this graph, so every input of the core routine is taken from one of:
//! (a) hardware registers, (b) the retained GPU software image and the
//! registry providers of this module, (c) a GV100 value an original-instruction
//! oracle in this repository established; the report is cited at each use.
//! An input with none of these makes the level refuse before its first
//! register write and log which input is missing.
//!
//! Two answers are computed rather than read from constructed objects: the
//! OBJLSFM bit of the NVDEC Falcon (`lsfm_nvdec_bit`, core `gpu::lsfm_mask`)
//! and the OBJVBIOS function at +270 (a constant body on GV100).
//!
//! Like the other levels this is hardware execution of a verified body
//! outside the original initialization path. The reset after the run is
//! bring-up cleanup and not something the original does at this point.
use crate::{
    device_software,
    firmware_pack::{self, LoadedPack},
    gpu::{GpuLease, LockedGpuRegisters},
    registry::CompleteDwordRegistry,
    timeout_runtime::InitialNbsi,
};
use core::{ffi::c_void, hint::black_box, ptr::NonNull};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        clock_gating, clock_gating_providers as providers, firmware_pack::Pack,
        firmware_unpack::Workspace, lsfm_mask as lsfm, nvdec_hs_inputs as constructed,
        nvdec_hs_run as hs, registers::RegisterIo, timeout::GpuId, RuntimeVariant,
    },
    mmu::{
        engine_cache::{EngineCache, Published},
        engine_discovery::{EngineRecord, Topology},
    },
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
    fn nv_rs_os_busy_us(microseconds: u32);
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
}

/// Note codes of this level. tools/run_hardware_first_open.py names them.
const NOTE_STAGE: u32 = 0x4e44_0001;
const NOTE_MISSING: u32 = 0x4e44_0002;
const NOTE_FIFO_INDEX: u32 = 0x4e44_0003;
const NOTE_FIFO_BIT: u32 = 0x4e44_0004;
const NOTE_PREDICATE: u32 = 0x4e44_0005;
const NOTE_BUNDLE: u32 = 0x4e44_0006;
const NOTE_TAGS: u32 = 0x4e44_0007;
const NOTE_STATUS: u32 = 0x4e44_0008;
const NOTE_CPUCTL_BEFORE: u32 = 0x4e44_0009;
const NOTE_CPUCTL_AFTER: u32 = 0x4e44_000a;
const NOTE_HALT_POLLS: u32 = 0x4e44_000b;
const NOTE_HALT_US: u32 = 0x4e44_000c;
const NOTE_FALCON: u32 = 0x4e44_000d;
const NOTE_GPU_DE0: u32 = 0x4e44_000e;
const NOTE_PMC_ENTRY: u32 = 0x4e44_000f;
/// Plus the 0x100cd0 index 0, 1 or 2.
const NOTE_VPR_BEFORE: u32 = 0x4e44_0010;
const NOTE_VPR_AFTER: u32 = 0x4e44_0014;
const NOTE_CLEANUP: u32 = 0x4e44_0020;
const NOTE_CLEANUP_DMACTL: u32 = 0x4e44_0021;
const NOTE_CLEANUP_PMC: u32 = 0x4e44_0022;
const NOTE_FIRMWARE: u32 = 0x4e44_0030;
/// OBJLSFM+198 as core `lsfm_mask` computes it for the end of InitLocked.
const NOTE_LSFM_MASK: u32 = 0x4e44_0040;
/// The NVDEC Falcon's id (Falcon+608) in bits 15:8 and its bit of the mask.
const NOTE_LSFM_NVDEC: u32 = 0x4e44_0041;
/// OBJACR+37b, +37c, +381 and +391 in bits 0 to 3 after OBJACR PreInitLocked.
const NOTE_LSFM_ACR: u32 = 0x4e44_0042;
/// The first value read from fuse register 0x21434.
const NOTE_LSFM_FUSE: u32 = 0x4e44_0043;
/// The number of clients among the Falcons given (NVDEC and PMU).
const NOTE_LSFM_CLIENTS: u32 = 0x4e44_0044;
/// Why the mask could not be computed: a `LSFM_*` value, with a status or
/// detail in the low 16 bits.
const NOTE_LSFM_REFUSAL: u32 = 0x4e44_0045;
const NOTE_DIAGNOSTIC: u32 = 0x4e44_00d0;
/// Plus the index in `WATCHED`: the first value read from that register.
const NOTE_REGISTER: u32 = 0x4e44_0100;
/// The last value read from 0x8410c and the number of reads.
const NOTE_DMACTL_LAST: u32 = 0x4e44_0180;
/// Plus the index in `SNAPSHOT`: read-only values logged when the level
/// refuses. Diagnostic, not part of the original sequence.
const NOTE_SNAPSHOT: u32 = 0x4e44_0200;

/// Values of `NOTE_STAGE`.
const STAGE_PMC_BIT_CLEAR: u32 = 0xffff_0001;
const STAGE_REFUSED: u32 = 0xffff_0002;
const STAGE_NOT_RUN: u32 = 0xffff_0003;
const STAGE_FAILED: u32 = 0xffff_0004;
const STAGE_COMPLETED: u32 = 0x0005_0000;

/// Values of `NOTE_MISSING`.
const MISSING_FIRMWARE: u32 = 1;
/// `Io::lsfm_manages_falcon`: bit Falcon+608 of the dword at OBJLSFM+198
/// could not be computed by `lsfm_nvdec_bit`; `NOTE_LSFM_REFUSAL` says why.
const MISSING_LSFM_198: u32 = 2;
// 3 was `Io::vbios_slot_270`, now `constructed::GV100_VBIOS_SLOT_270`.
// 4 was `Io::fuse_register_67c`, now `lsfm::FUSE_BLOCK + 0x67c` (`_nv029047rm`).
/// `Io::gpu_slot_3b8`: the GPU function _nv030210rm.
const MISSING_GPU_3B8: u32 = 5;
const MISSING_REGISTRY: u32 = 6;
const MISSING_ENGINE_TABLE: u32 = 7;
const MISSING_ENGINE_RECORD: u32 = 8;
/// A `clock_gating::Services` method no table of register block 0x84000
/// reaches with the GV100 inputs.
const MISSING_CLOCK_SERVICE: u32 = 9;
/// `Io::gpu_section` with GPU+cac naming a slot of the manager's device
/// table, which is not constructed.
const MISSING_DEVICE_TABLE: u32 = 10;
const MISSING_STORAGE: u32 = 11;
/// The KernelFifo function at +170, asked by the lookup for input type 4.
const MISSING_FIFO_170: u32 = 12;
/// The constructed NVDEC interface would not configure the Falcon bases.
const MISSING_FALCON_CONFIGURATION: u32 = 13;

/// Values of `NOTE_LSFM_REFUSAL`, in bits 31:16.
const LSFM_REGISTRY: u32 = 1;
/// GPU+5308 is outside the retained GPU image.
const LSFM_IMAGE: u32 = 2;
/// A core routine met a provider error or a path it does not implement.
const LSFM_CORE: u32 = 3;
/// OBJLSFM ConstructEngine would return this status: the original then has
/// no light-secure Falcon manager.
const LSFM_CONSTRUCT: u32 = 4;
/// The PMU class constructor would return this status.
const LSFM_PMU_CONSTRUCT: u32 = 5;
/// The container lacks a stored 192-byte signature record (the descriptor's
/// low 16 bits follow).
const LSFM_SIGNATURE: u32 = 6;
/// OBJLSFM InitLocked would return this status.
const LSFM_INIT: u32 = 7;
/// Registry values `lsfm_nvdec_bit` replays: the two OBJLSFM keys, the
/// thirteen OBJACR keys and the two PMU keys, in the order core `lsfm_mask`
/// reads them.
pub(crate) const MASK_KEYS: usize = 2 + lsfm::ACR_KEYS.len() + lsfm::PMU_KEYS.len();

/// PMC enable bit of NVDEC on the traced V100. The precondition of
/// reports/gpu-nvdec-hs-run-validation.json: the first-open reset leaves it
/// set. The bit the reset toggles is asked from the device-info table.
const NVDEC_PMC_BIT: u32 = 1 << 15;
const FALCON_DMACTL: u32 = hs::NVDEC_BASE + hs::DMACTL;
const FALCON_CPUCTL: u32 = hs::NVDEC_BASE + hs::CPUCTL;

/// Bounds the original does not have (the validation report's
/// `required_inputs`). The largest transfer of either NVDEC HS image is 0xd00
/// bytes, 832 words; the traced V100 needed one write per 0x100cd0 index.
const MAX_IMEM_WORDS: u32 = 0x400;
const MAX_VPR_INDEX_WRITES: u32 = 8;
/// Scratch for the decoded image (3,840 bytes for bundle 0x1146eb0) and the
/// `hs::SCRATCH_TAIL_BYTES` the preparation needs after it.
const IMAGE_BYTES: usize = 0x2000;
/// The original engine table of a GV100 has 16 records.
pub(crate) type Cache = EngineCache<22>;

/// Registers the validation report lists as expected observations.
static WATCHED: [u32; 9] = [
    hs::REG_1180FC,
    hs::REG_1180F4,
    hs::REG_21644,
    hs::REG_10AC08,
    hs::NVDEC_BASE + hs::ITFEN,
    hs::NVDEC_BASE + hs::HWCFG1,
    FALCON_DMACTL,
    hs::NVDEC_BASE2 + hs::BASE2_24,
    hs::PMC_ENABLE,
];
/// Read-only snapshot logged when the level refuses.
static SNAPSHOT: [u32; 10] = [
    hs::REG_1180FC,
    hs::REG_1180F4,
    hs::REG_21644,
    hs::REG_10AC08,
    hs::NVDEC_BASE + hs::ITFEN,
    hs::NVDEC_BASE + hs::HWCFG1,
    FALCON_DMACTL,
    hs::NVDEC_BASE2 + hs::BASE2_24,
    FALCON_CPUCTL,
    hs::VPR_INDEX,
];

/// Zeroed kernel storage released on drop.
pub(crate) struct Storage {
    pub(crate) pointer: NonNull<c_void>,
}
impl Storage {
    pub(crate) fn zeroed(bytes: usize) -> Option<Self> {
        // SAFETY: `nv_rs_clock_store_alloc` returns either null or a freshly zeroed kernel
        // allocation of `bytes` bytes exclusively owned by the returned `Storage`.
        let pointer = NonNull::new(unsafe { nv_rs_clock_store_alloc(bytes) })?;
        Some(Self { pointer })
    }
    /// The allocator returns at least pointer alignment.
    pub(crate) fn aligned_for<T>(&self) -> bool {
        (self.pointer.as_ptr() as usize).is_multiple_of(core::mem::align_of::<T>())
    }
}
impl Drop for Storage {
    fn drop(&mut self) {
        // SAFETY: `self.pointer` was returned by `nv_rs_clock_store_alloc`, is uniquely owned,
        // and is freed once here in the same process context.
        let _ = unsafe { nv_rs_clock_store_free(self.pointer.as_ptr()) };
    }
}

pub(crate) struct Notes(pub(crate) *mut c_void);
impl Notes {
    pub(crate) fn note(&self, code: u32, value: u32) {
        // SAFETY: `self.0` is the live PCI adapter token passed by the caller (or null, which
        // `nv_rs_bringup_note` handles safely) and takes only plain value arguments.
        unsafe { nv_rs_bringup_note(self.0, code, value) };
    }
    /// Diagnostic only: the value of each register of `list` that reads,
    /// noted under `code` plus its index in the list.
    #[inline(never)]
    pub(crate) fn registers(&self, guard: &mut impl RegisterIo, list: &[u32], code: u32) {
        for (index, &offset) in list.iter().enumerate() {
            if let Ok(value) = RegisterIo::read32(guard, offset) {
                self.note(code + index as u32, value);
            }
        }
    }
}
impl providers::Diagnostics for Notes {
    fn log(&mut self, _module: u32, location: u32) -> Result<(), NvStatus> {
        self.note(NOTE_DIAGNOSTIC, location);
        Ok(())
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
    fn assert_status(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
}

/// _nv049786rm(gpu, key, &value) through the registry owners of this device:
/// the Linux base store, then the constructed-table NBSI prefix the timeout
/// configuration uses. Whether the original's NBSI tables are initialized
/// when it reads these keys was not established.
pub(crate) struct Registry<'a, 'p, 'n> {
    pub(crate) complete: CompleteDwordRegistry<'a, 'p, 'n>,
    pub(crate) notes: Notes,
}
impl Registry<'_, '_, '_> {
    pub(crate) fn dword(&mut self, key: &str) -> Result<Option<u32>, NvStatus> {
        let name = key.as_bytes();
        let mut bytes = [0u8; 64];
        if name.len() >= bytes.len() {
            return Err(NvStatus(0x40));
        }
        nv_rs_core::le::idx::copy(&mut bytes[..name.len()], name);
        let name = crate::registry::cstr_prefix(&bytes).ok_or(NvStatus(0x40))?;
        let read = self.complete.read(name)?;
        Ok((read.status == NvStatus::OK).then_some(read.value))
    }
}
impl providers::Registry for Registry<'_, '_, '_> {
    fn registry_dword(&mut self, key: &'static str) -> Result<Option<u32>, NvStatus> {
        self.dword(key)
    }
}
impl providers::Diagnostics for Registry<'_, '_, '_> {
    fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus> {
        self.notes.log(module, location)
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.notes.assert_failed(line)
    }
    fn assert_status(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.notes.assert_status(status, line)
    }
}

/// What the retained software graph supplies.
pub(crate) struct Software {
    pub(crate) default_us: u32,
    pub(crate) gpu: GpuId,
    pub(crate) flags: hs::GpuFlags,
    pub(crate) gpu_90e: bool,
    pub(crate) gpu_914: bool,
    pub(crate) gpu_91f: bool,
    pub(crate) gpu_4de4: u16,
    pub(crate) gpu_cac: u32,
    pub(crate) gpu_de0: u32,
    /// _nv030843rm's feature words and GPU+6d41 on a new GPU object.
    pub(crate) overrides: Result<providers::RegistryOverrides, NvStatus>,
    /// The three keys _nv046468rm reads.
    pub(crate) engine_keys: Result<[Option<u32>; 3], NvStatus>,
}

/// What `lsfm_nvdec_bit` takes from the software graph besides `Software`.
/// Filled in place; the compiler's fill and copy routines cannot be called
/// from this module.
pub(crate) struct MaskValues {
    /// Whether the registry values were read.
    pub(crate) status: NvStatus,
    /// Bit n: key n of the `MASK_KEYS` had a value.
    pub(crate) present: u32,
    pub(crate) values: [u32; MASK_KEYS],
    pub(crate) gpu_92b: bool,
    pub(crate) chip: lsfm::Chip,
    /// None when the retained image ends before it.
    pub(crate) gpu_5308: Option<u32>,
}
impl MaskValues {
    pub(crate) fn empty() -> Self {
        Self {
            status: NvStatus::NOT_SUPPORTED,
            present: 0,
            values: core::array::from_fn(|_| black_box(0)),
            gpu_92b: false,
            chip: lsfm::GV100_CHIP,
            gpu_5308: None,
        }
    }
}

#[inline(never)]
pub(crate) fn software(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    mask_values: &mut MaskValues,
) -> Result<Software, i32> {
    let pci = guard.pci_token();
    // SAFETY: caller holds `guard` (the GPU operation mutex) and the callback only reads
    // retained software/registry views without re-acquiring the GPU operation mutex.
    unsafe {
        device_software::with(lease, guard, |mut view| {
            let default_us = view
                .with_timeout_data(|data| data.default_us)
                .map_err(|_| -95)?;
            let gpu = view.timeout_key();
            // The GPU object as the PF constructor and the legacy HAL binding
            // (GPU+de0 from the BOOT0 register) left it.
            let mut software = view.parent.with_image(|image| {
                let dword = |at: usize| nv_rs_core::le::idx::u32(image, at);
                Software {
                    default_us,
                    gpu,
                    flags: hs::GpuFlags {
                        byte_915: image[0x915] != 0,
                        byte_917: image[0x917] != 0,
                        byte_918: image[0x918] != 0,
                        byte_919: image[0x919] != 0,
                        byte_926: image[0x926] != 0,
                    },
                    gpu_90e: image[0x90e] != 0,
                    gpu_914: image[0x914] != 0,
                    gpu_91f: image[0x91f] != 0,
                    gpu_4de4: nv_rs_core::le::idx::u16(image, 0x4de4),
                    gpu_cac: dword(0xcac),
                    gpu_de0: dword(0xde0),
                    overrides: Err(NvStatus::NOT_SUPPORTED),
                    engine_keys: Err(NvStatus::NOT_SUPPORTED),
                }
            })?;
            view.parent.with_image(|image| {
                mask_values.gpu_92b = image[0x92b] != 0;
                mask_values.chip.architecture_d00 =
                    nv_rs_core::le::get::u32(image, 0xd00).unwrap_or(0);
                mask_values.chip.implementation_d04 =
                    nv_rs_core::le::get::u32(image, 0xd04).unwrap_or(0);
                mask_values.chip.selector_9e8 = nv_rs_core::le::get::u32(image, 0x9e8).unwrap_or(0);
                mask_values.gpu_5308 = nv_rs_core::le::get::u32(image, 0x5308);
            })?;
            let mut nbsi = InitialNbsi(view.platform);
            let mut registry = Registry {
                complete: CompleteDwordRegistry::new(view.registry, view.parent, &mut nbsi),
                notes: Notes(pci),
            };
            software.overrides = providers::read_registry_overrides(&mut registry, false, false);
            software.engine_keys = (|| {
                let [disable, disable_load, encryption] = constructed::ENGINE_REGISTRY_KEYS;
                Ok([
                    registry.dword(disable)?,
                    registry.dword(disable_load)?,
                    registry.dword(encryption)?,
                ])
            })();
            let read: Result<(), NvStatus> = (|| {
                for index in 0..MASK_KEYS {
                    let key = match index {
                        0 => lsfm::KEY_DISABLE_MASK,
                        1 => lsfm::KEY_FEATURE,
                        _ => match lsfm::ACR_KEYS.get(index - 2) {
                            Some(key) => key,
                            None => lsfm::PMU_KEYS[index - 2 - lsfm::ACR_KEYS.len()],
                        },
                    };
                    if let Some(value) = registry.dword(key)? {
                        mask_values.present |= 1 << index;
                        mask_values.values[index] = value;
                    }
                }
                Ok(())
            })();
            mask_values.status = match read {
                Ok(()) => NvStatus::OK,
                Err(status) => status,
            };
            Ok(software)
        })
    }
    .map_err(|error| error.kernel)?
}

/// Providers of core `lsfm_mask`: BAR0 reads, the registry values `software`
/// read (replayed in the order they were read, which is the order each core
/// routine asks) and the notes.
struct MaskIo<'a> {
    registers: &'a mut LockedGpuRegisters,
    notes: Notes,
    values: &'a MaskValues,
    next: usize,
    fuse: Option<u32>,
}
impl RegisterIo for MaskIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = RegisterIo::read32(self.registers, offset)?;
        if offset == lsfm::FUSE_BLOCK + lsfm::FUSE_WORD {
            self.fuse.get_or_insert(value);
        }
        Ok(value)
    }
    /// None of these routines writes a register.
    fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}
impl providers::Registry for MaskIo<'_> {
    fn registry_dword(&mut self, _key: &'static str) -> Result<Option<u32>, NvStatus> {
        let value = *self.values.values.get(self.next).ok_or(NvStatus(0x40))?;
        let present = self.values.present >> self.next & 1 != 0;
        self.next += 1;
        Ok(present.then_some(value))
    }
}
impl providers::Diagnostics for MaskIo<'_> {
    fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus> {
        self.notes.log(module, location)
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.notes.assert_failed(line)
    }
    fn assert_status(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.notes.assert_status(status, line)
    }
}

fn refusal(reason: u32, detail: u32) -> u32 {
    reason << 16 | detail & 0xffff
}

/// A Falcon as its engine constructor leaves it, from the stored signature
/// record the original's record getter selects.
fn listed_falcon(
    pack: &Pack<'_>,
    descriptor: u32,
    engine_5ec: u32,
    word_650: u32,
    instance_first: u32,
) -> Result<lsfm::Falcon, u32> {
    let prepared = pack
        .descriptor(descriptor)
        .filter(|record| record.header.flags & 1 == 0)
        .and_then(|record| lsfm::signature_prepared(record.stored));
    let Some(prepared) = prepared else {
        return Err(refusal(LSFM_SIGNATURE, descriptor));
    };
    Ok(lsfm::Falcon {
        engine_5ec,
        byte_3a5: false,
        byte_3a7: false,
        byte_3a8: false,
        byte_3aa: false,
        // Stored by the image preparation, which InitLocked calls first.
        word_608: 0,
        // _nv028412rm stores 1 over a zero.
        word_650: if word_650 == 0 { 1 } else { word_650 },
        instance_first,
        prepared,
    })
}

/// `Io::lsfm_manages_falcon`: `_nv043190rm` for the NVDEC Falcon after the
/// original's OBJLSFM ConstructEngine, PreInitLocked and InitLocked, through
/// core `lsfm_mask` (reports/gpu-lsfm-mask-validation.json).
///
/// Sources. Registry and the GPU bytes: this device's owners. Fuse word
/// 0x21434 (after the Jtag register 0x1373a0) and the debug bit of 0x10ac08:
/// hardware, read here; the original reads the fuse word in OBJACR
/// ConstructEngine and OBJLSFM PreInitLocked. Object properties: the GV100
/// initializers (the `GV100_*` constants of core `lsfm_mask`). The NVDEC and
/// PMU Falcons: their stored signature records in the firmware container,
/// Falcon+650 from the PMU constructor's registry override, the instance
/// list from GPU+5308, and Falcon+3a8 clear as the engine constructors leave
/// it for instance 0.
///
/// Presence of OBJLSFM, OBJACR, the PMU object and OBJSEC2, and the NVDEC
/// Falcon being registered with the GPU, are what the original showed on
/// this board (five WPR clients, HS ACR on SEC2, LS PMU:
/// reports/gv100-acr-bootstrap-analysis.json); they are not derived from the
/// GPU child table. The device's other Falcons are left out: a Falcon's bit
/// depends only on that Falcon and the PMU (unit test
/// `a_bit_depends_only_on_its_falcon_and_the_pmu` and the subset cases of the
/// oracle).
#[inline(never)]
fn lsfm_nvdec_bit(
    guard: &mut LockedGpuRegisters,
    notes: &Notes,
    software: &Software,
    values: &MaskValues,
    pack: &Pack<'_>,
) -> Result<bool, u32> {
    lsfm_nvdec(guard, notes, software, values, pack).map(|(disabled, _)| disabled)
}

/// OBJLSFM+198 as `lsfm_nvdec_bit` computes it: the registry word and what
/// OBJLSFM PreInitLocked and the NVDEC Falcon's registration add. The bits
/// of the device's other Falcons are not added (see `lsfm_nvdec`).
pub(crate) fn lsfm_mask(
    guard: &mut LockedGpuRegisters,
    notes: &Notes,
    software: &Software,
    values: &MaskValues,
    pack: &Pack<'_>,
) -> Result<u32, u32> {
    lsfm_nvdec(guard, notes, software, values, pack).map(|(_, mask)| mask)
}

/// The NVDEC Falcon's bit and the whole mask.
#[inline(never)]
fn lsfm_nvdec(
    guard: &mut LockedGpuRegisters,
    notes: &Notes,
    software: &Software,
    values: &MaskValues,
    pack: &Pack<'_>,
) -> Result<(bool, u32), u32> {
    let core = |error: lsfm::Error| match error {
        lsfm::Error::Provider(status) => refusal(LSFM_CORE, status.0),
        lsfm::Error::Unsupported(_) => refusal(LSFM_CORE, 0xffff),
    };
    let provider = |status: NvStatus| refusal(LSFM_CORE, status.0);
    if values.status != NvStatus::OK {
        return Err(refusal(LSFM_REGISTRY, values.status.0));
    }
    let instance_first = lsfm::instance_first(values.gpu_5308.ok_or(refusal(LSFM_IMAGE, 0))?);
    let fuse = lsfm::FuseInputs {
        gpu_4de4: software.gpu_4de4 & 0xff != 0,
        jtag_108: lsfm::GV100_JTAG_108,
    };
    let mut io = MaskIo {
        registers: guard,
        notes: Notes(notes.0),
        values,
        next: 0,
        fuse: None,
    };
    // Object creation zeroes OBJLSFM and its property initializer stores
    // zero to +190.
    let mut manager = lsfm::Lsfm::default();
    let status = lsfm::construct(&mut io, values.chip, &mut manager).map_err(provider)?;
    if status != NvStatus::OK {
        return Err(refusal(LSFM_CONSTRUCT, status.0));
    }
    let mut acr = lsfm::acr_construct_flags(
        &mut io,
        lsfm::AcrConstruct {
            acr: lsfm::GV100_ACR,
            chip: values.chip,
            fuse,
            gpu_4de5: software.gpu_4de4 >> 8 != 0,
            gpu_914: software.gpu_914,
            gpu_92b: values.gpu_92b,
            pmu_d8c: Some(lsfm::GV100_PMU_D8C),
        },
    )
    .map_err(provider)?;
    let pmu_start = lsfm::pmu_constructor_start(&mut io, lsfm::GV100_PMU_435).map_err(core)?;
    if let Some(status) = pmu_start.failed {
        return Err(refusal(LSFM_PMU_CONSTRUCT, status.0));
    }
    lsfm::pre_init_locked(&mut io, &mut manager, Some(&acr), fuse).map_err(provider)?;
    let pmu = lsfm::Pmu {
        word_d8c: lsfm::GV100_PMU_D8C,
        byte_43c: pmu_start.byte_43c,
        instance_first,
    };
    // Whether it goes on to the HS ACR preparation does not change the mask.
    lsfm::acr_pre_init_locked(&mut acr, Some(&pmu)).map_err(core)?;
    let mut falcons = [
        listed_falcon(
            pack,
            lsfm::GV100_NVDEC_SIGNATURE,
            hs::NVDEC_ENGINE,
            0,
            instance_first,
        )?,
        listed_falcon(
            pack,
            lsfm::GV100_PMU_SIGNATURE,
            lsfm::ENGINE_PMU,
            pmu_start.falcon_650,
            instance_first,
        )?,
    ];
    let mut clients = lsfm::Clients {
        count: 0,
        falcons: core::array::from_fn(|_| black_box(0)),
        ids: core::array::from_fn(|_| black_box(0)),
    };
    let status = lsfm::init_locked(
        &mut io,
        &mut manager,
        lsfm::InitInputs {
            acr: Some(acr),
            sec2_513: Some(lsfm::GV100_SEC2_513),
            gpu_4de4: fuse.gpu_4de4,
        },
        &mut falcons,
        &[0, 1],
        1,
        &mut clients,
    )
    .map_err(core)?;
    if status != NvStatus::OK {
        return Err(refusal(LSFM_INIT, status.0));
    }
    let disabled = lsfm::falcon_disabled(&manager, falcons[0].word_608);
    notes.note(NOTE_LSFM_MASK, manager.mask);
    notes.note(
        NOTE_LSFM_NVDEC,
        (falcons[0].word_608 & 0xff) << 8 | u32::from(disabled),
    );
    notes.note(
        NOTE_LSFM_ACR,
        u32::from(acr.byte_37b)
            | u32::from(acr.byte_37c) << 1
            | u32::from(acr.byte_381) << 2
            | u32::from(acr.byte_391) << 3,
    );
    if let Some(word) = io.fuse {
        notes.note(NOTE_LSFM_FUSE, word);
    }
    notes.note(NOTE_LSFM_CLIENTS, u32::from(manager.clients));
    Ok((disabled, manager.mask))
}

/// Values the run's register accesses showed, for the notes.
#[derive(Default)]
struct Observed {
    first: [Option<u32>; WATCHED.len()],
    dmactl_last: u32,
    dmactl_reads: u32,
    cpuctl_first: Option<u32>,
    cpuctl_last: u32,
    /// The 0x100cd0 words by their index field, and how many were read.
    vpr: [u32; 3],
    vpr_reads: u32,
    halt_polls: u32,
    halt_start_ns: u64,
    halt_end_ns: u64,
    missing: u32,
}

struct NvdecIo<'a> {
    registers: &'a mut LockedGpuRegisters,
    records: &'a [EngineRecord],
    words: providers::FeatureWords,
    record: providers::FeatureRecord,
    notes: Notes,
    default_us: u32,
    gpu_cac: u32,
    lsfm_198_bit: bool,
    observed: Observed,
}

impl NvdecIo<'_> {
    fn unavailable<T>(&mut self, input: u32) -> Result<T, NvStatus> {
        self.observed.missing = input;
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn halt_wait_ended(&mut self) {
        if self.observed.halt_start_ns != 0 && self.observed.halt_end_ns == 0 {
            self.observed.halt_end_ns = crate::clock::LinuxClock.monotonic_ns();
        }
    }
}

impl RegisterIo for NvdecIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = RegisterIo::read32(self.registers, offset)?;
        let observed = &mut self.observed;
        if let Some(index) = WATCHED.iter().position(|&watched| watched == offset) {
            observed.first[index].get_or_insert(value);
        }
        match offset {
            FALCON_DMACTL => {
                observed.dmactl_last = value;
                observed.dmactl_reads += 1;
            }
            FALCON_CPUCTL => {
                observed.cpuctl_first.get_or_insert(value);
                observed.cpuctl_last = value;
            }
            hs::VPR_INDEX => {
                if let Some(slot) = observed.vpr.get_mut((value & 3) as usize) {
                    *slot = value;
                    observed.vpr_reads += 1;
                }
            }
            _ => {}
        }
        Ok(value)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.halt_wait_ended();
        RegisterIo::write32(self.registers, offset, value)
    }
}

impl clock_gating::Services for NvdecIo<'_> {
    /// _nv031034rm on the registry words (reports/
    /// gpu-clock-gating-providers-validation.json, item 1).
    fn feature_state(&mut self, feature: u32, descriptor: u32) -> Result<u32, NvStatus> {
        providers::feature_state(
            &mut self.notes,
            &self.words,
            &mut self.record,
            feature,
            descriptor,
        )
    }
    /// _nv031133rm: thirteen words only a diagnostic dump reads.
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        providers::record_feature(&mut self.notes, &mut self.record, feature, descriptor, flag)
    }
    // Block 0x84000 is not a Graphics table and not table 0x240000, and byte
    // 269 of the GPU+22c8 object is clear, so none of the following is reached.
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn graphics_write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn nv042890(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn nv042924(&mut self) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn nv042925(&mut self) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn child_slot_118(&mut self, _flag: bool) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn child_slot_178(&mut self, _offset: u32) -> Result<bool, NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        self.unavailable(MISSING_CLOCK_SERVICE)
    }
}

impl hs::Io for NvdecIo<'_> {
    /// The deadline in monotonic nanoseconds. As at level 4 this is the
    /// configured default interval on the Linux monotonic clock, without the
    /// thread-state timeout, the CPU yield and the flags of _nv059509rm.
    type Timeout = u64;
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
        // SAFETY: `nv_rs_os_busy_us` performs a plain kernel busy-wait taking only a `u32` value.
        unsafe { nv_rs_os_busy_us(microseconds) };
        Ok(())
    }
    /// _nv059492rm resets the thread state's timeout, which this provider
    /// does not use. Its result is discarded by the original.
    fn timeout_reset(&mut self) -> Result<(), NvStatus> {
        self.halt_wait_ended();
        Ok(())
    }
    fn timeout_start(&mut self, microseconds: u32, _flags: u32) -> Result<u64, NvStatus> {
        let now = crate::clock::LinuxClock.monotonic_ns();
        let duration = if microseconds == 0 {
            self.default_us
        } else {
            microseconds
        };
        if microseconds == hs::HALT_TIMEOUT_US {
            self.observed.halt_start_ns = now.max(1);
            self.observed.halt_end_ns = 0;
            self.observed.halt_polls = 0;
        }
        Ok(now.saturating_add(u64::from(duration) * 1000))
    }
    fn timeout_check(&mut self, timeout: &mut u64, line: u32) -> Result<NvStatus, NvStatus> {
        if line == hs::HALT_CHECK_LINE {
            self.observed.halt_polls += 1;
        }
        Ok(if crate::clock::LinuxClock.monotonic_ns() < *timeout {
            NvStatus::OK
        } else {
            hs::TIMEOUT
        })
    }
    /// KernelFifo+1b8 over the engine records built from this GPU's
    /// device-info registers (reports/gpu-nvdec-hs-inputs-validation.json).
    fn fifo_lookup(
        &mut self,
        input_type: u32,
        input: u32,
        output_type: u32,
    ) -> Result<Result<u32, NvStatus>, NvStatus> {
        if input_type == constructed::INPUT_MMU_FAULT {
            return self.unavailable(MISSING_FIFO_170);
        }
        constructed::kernel_fifo_slot_1b8(self.records, 0, input_type, input, output_type)
    }
    /// _nv031478rm returns without touching the thread state unless the
    /// device GPU+cac names has more than one GPU, and a slot above 31 has
    /// none (the same report, cases S). The PF constructor stores 0x20.
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        if self.gpu_cac > 0x1f
            && !constructed::section_uses_thread_state(constructed::section_gpu_count(
                self.gpu_cac,
                None,
            ))
        {
            return Ok(());
        }
        self.unavailable(MISSING_DEVICE_TABLE)
    }
    /// The bit `lsfm_nvdec_bit` computed before the run. The original tests
    /// it after the image has run; nothing between writes OBJLSFM+198.
    fn lsfm_manages_falcon(&mut self) -> Result<bool, NvStatus> {
        Ok(self.lsfm_198_bit)
    }
    fn vbios_slot_270(&mut self) -> Result<bool, NvStatus> {
        Ok(constructed::GV100_VBIOS_SLOT_270)
    }
    /// OBJFUSE+0x168 (`_nv029047rm` bound for GV100 HAL 0x23 by `_nv005974rm`):
    /// `0x21000 + (0x67c & 0xfff) = 0x2167c`.
    fn fuse_register_67c(&mut self) -> Result<u32, NvStatus> {
        Ok(lsfm::FUSE_BLOCK + 0x67c)
    }
    fn gpu_slot_3b8(&mut self) -> Result<bool, NvStatus> {
        self.unavailable(MISSING_GPU_3B8)
    }
}

fn error_code(error: &hs::Error) -> u32 {
    match error {
        hs::Error::Provider(status) => 0x9000_0000 | status.0 & 0x0fff_ffff,
        hs::Error::Unsupported => 0x8000_0001,
        hs::Error::Buffer => 0x8000_0002,
        hs::Error::Layout => 0x8000_0003,
        hs::Error::MissingObject => 0x8000_0004,
        hs::Error::Unpack(_) => 0x8000_0005,
        hs::Error::Signature(_) => 0x8000_0006,
        hs::Error::Imem(_) => 0x8000_0007,
        hs::Error::VprIndex => 0x8000_0008,
    }
}

/// Build the engine records in `storage` from the device-info registers, as
/// the lazy constructor behind KernelFifo+1a8 does (core `mmu::engine_cache`,
/// compared with the original constructor on this board's table in
/// reports/gv100-physical-topology-validation.json).
#[inline(never)]
pub(crate) fn engine_records<'a>(
    storage: &'a Storage,
    topology: &'a Storage,
    guard: &mut LockedGpuRegisters,
    gpu: GpuId,
) -> Option<Published<'a>> {
    if !storage.aligned_for::<Cache>() || !topology.aligned_for::<Topology>() {
        return None;
    }
    // SAFETY: Both allocations are exclusively owned, aligned (checked above), large enough, and
    // live for `'a`; zeroed storage is a valid topology and a valid empty `EngineCache`.
    let (cache, scratch) = unsafe {
        (
            &mut *storage.pointer.cast::<Cache>().as_ptr(),
            &mut *topology.pointer.cast::<Topology>().as_ptr(),
        )
    };
    let owner = cache.adopt(gpu).ok()?;
    cache
        .discover(owner, guard, RuntimeVariant::PfMonolithic, scratch)
        .ok()?;
    let cache: &'a Cache = cache;
    cache.published(owner).ok()
}

/// What the level could not source, logged as it is found.
struct Missing<'a> {
    notes: &'a Notes,
    count: u32,
}
impl Missing<'_> {
    fn add(&mut self, input: u32) {
        self.notes.note(NOTE_MISSING, input);
        self.count += 1;
    }
}

#[inline(never)]
fn log_run(notes: &Notes, observed: &Observed, falcon: &hs::Falcon) {
    for (index, value) in observed.first.iter().enumerate() {
        if let Some(value) = value {
            notes.note(NOTE_REGISTER + index as u32, *value);
        }
    }
    if observed.dmactl_reads != 0 {
        notes.note(NOTE_DMACTL_LAST, observed.dmactl_last);
        notes.note(NOTE_DMACTL_LAST + 1, observed.dmactl_reads);
    }
    if let Some(first) = observed.cpuctl_first {
        notes.note(NOTE_CPUCTL_BEFORE, first);
        notes.note(NOTE_CPUCTL_AFTER, observed.cpuctl_last);
    }
    if observed.halt_start_ns != 0 {
        notes.note(NOTE_HALT_POLLS, observed.halt_polls);
        let elapsed = observed.halt_end_ns.saturating_sub(observed.halt_start_ns) / 1000;
        notes.note(NOTE_HALT_US, elapsed.min(u64::from(u32::MAX)) as u32);
    }
    notes.note(
        NOTE_FALCON,
        u32::from(falcon.byte_3a0) << 16
            | u32::from(falcon.byte_5d5) << 8
            | u32::from(falcon.byte_5d4),
    );
}

/// Level 5. `firmware` is the container requested before the register lock
/// was taken.
/// Report whether NVDEC exists after a successful bring-up or skip.
pub(crate) fn run(
    lease: &GpuLease,
    guard: &mut LockedGpuRegisters,
    firmware: &Result<LoadedPack, firmware_pack::Error>,
) -> Result<bool, i32> {
    let notes = Notes(guard.pci_token());
    let entry = guard.read(hs::PMC_ENABLE)?;
    notes.note(NOTE_PMC_ENTRY, entry);
    let mut missing = Missing {
        notes: &notes,
        count: 0,
    };
    let mut mask_values = MaskValues::empty();
    let software = software(lease, guard, &mut mask_values)?;
    notes.note(NOTE_GPU_DE0, software.gpu_de0);

    // The firmware container (tools/extract_gv100_firmware.py).
    let pack = match firmware {
        Ok(loaded) => loaded.pack().ok(),
        Err(firmware_pack::Error::Request(error)) => {
            notes.note(NOTE_FIRMWARE, *error as u32);
            None
        }
        Err(firmware_pack::Error::Format(_)) => None,
    };
    if pack.is_none() {
        missing.add(MISSING_FIRMWARE);
    }
    if software.overrides.is_err() || software.engine_keys.is_err() {
        missing.add(MISSING_REGISTRY);
    }

    // The engine table, and the two answers the run will ask it for.
    let cache = Storage::zeroed(core::mem::size_of::<Cache>());
    let topology = Storage::zeroed(core::mem::size_of::<Topology>());
    let workspace = Storage::zeroed(core::mem::size_of::<Workspace>())
        .filter(|storage| storage.aligned_for::<Workspace>());
    let image = Storage::zeroed(IMAGE_BYTES);
    let (Some(cache), Some(topology), Some(workspace), Some(image)) =
        (cache, topology, workspace, image)
    else {
        missing.add(MISSING_STORAGE);
        notes.note(NOTE_STAGE, STAGE_REFUSED);
        return Err(-12);
    };
    let published = engine_records(&cache, &topology, guard, software.gpu);
    let records = match &published {
        Some(published) => published.records(),
        None => {
            missing.add(MISSING_ENGINE_TABLE);
            &[]
        }
    };
    // Only a complete topology can establish that there is nothing to boot.
    if published.is_some()
        && !records
            .iter()
            .any(|record| record.descriptor() == hs::NVDEC_ENGINE)
    {
        notes.note(NOTE_STAGE, STAGE_NOT_RUN);
        return Ok(false);
    }
    if entry & NVDEC_PMC_BIT == 0 {
        notes.note(NOTE_STAGE, STAGE_PMC_BIT_CLEAR);
        return Err(-95);
    }
    if published.is_some() {
        let index = constructed::kernel_fifo_slot_1b8(records, 0, 0, hs::NVDEC_ENGINE, 8);
        let bit = match index {
            Ok(Ok(index)) => {
                notes.note(NOTE_FIFO_INDEX, index);
                constructed::kernel_fifo_slot_1b8(records, 0, 8, index, 6)
            }
            other => other,
        };
        match bit {
            Ok(Ok(bit)) => notes.note(NOTE_FIFO_BIT, bit),
            _ => missing.add(MISSING_ENGINE_RECORD),
        }
    }

    // The NVDEC object and its Falcon.
    //
    // Presence of the GPU+2080 object and of the GPU+2308 (OBJSEC2) object:
    // on this board the original ran this step and later loaded SEC2
    // (reports/gpu-nvdec-hs-run-validation.json, original_sequence_on_the_
    // traced_v100; reports/original-trace-b3-segment-map.json). Neither is
    // derived from the GPU child table.
    let interface = constructed::GV100_INTERFACE;
    let keys = software.engine_keys.unwrap_or([None; 3]);
    // _nv046468rm (reports/gpu-nvdec-hs-inputs-validation.json, cases C).
    let engine = constructed::engine_construct(keys[0], keys[1], keys[2], 0, interface);
    let nvdec = hs::Nvdec {
        byte_50: constructed::GV100_PROPERTY_50 || engine.byte_50,
        byte_423: constructed::GV100_PROPERTY_423,
    };
    // _nv028412rm copies GPU+de0 and asks the configuration function (+3c8,
    // bases 0x84000 and 0x84600) only with interface byte +10 set and +11
    // clear (the same report, cases B).
    let mut falcon = hs::Falcon::gv100_nvdec(software.gpu_de0);
    falcon.byte_3a2 = engine.falcon_3a2;
    if !interface.byte_10 || interface.byte_11 || engine.engine != falcon.engine {
        missing.add(MISSING_FALCON_CONFIGURATION);
    }
    if software.gpu_cac <= 0x1f {
        missing.add(MISSING_DEVICE_TABLE);
    }
    if software.gpu_91f {
        missing.add(MISSING_GPU_3B8);
    }
    // Without the container the firmware is already recorded as missing.
    let lsfm_198_bit = pack.as_ref().and_then(|pack| {
        lsfm_nvdec_bit(guard, &notes, &software, &mask_values, pack)
            .map_err(|reason| {
                notes.note(NOTE_LSFM_REFUSAL, reason);
                missing.add(MISSING_LSFM_198);
            })
            .ok()
    });
    let (Some(pack), Ok(overrides), Some(lsfm_198_bit), 0) =
        (pack, software.overrides, lsfm_198_bit, missing.count)
    else {
        // Diagnostic only: read-only values of the registers the run would read
        // first. Not part of the original sequence.
        notes.registers(guard, &SNAPSHOT, NOTE_SNAPSHOT);
        notes.note(NOTE_STAGE, STAGE_REFUSED);
        return Err(-95);
    };

    let inputs = hs::Inputs {
        nvdec: Some(nvdec),
        gpu: software.flags,
        clock: clock_gating::Inputs {
            // reports/gpu-clock-gating-providers-validation.json, item 4. The
            // report leaves three stores to byte 269 unfollowed.
            gpu_22c8: Some(providers::GV100_OBJECT_22C8),
            gpu_6d41: overrides.gpu_6d41,
        },
        clock_table: clock_gating::ChipTable::Gv100,
        // _nv000790rm passes zero to _nv031502rm, and the base Load pass
        // hands its flags to each engine unchanged.
        load_flags: 0,
        max_imem_words: MAX_IMEM_WORDS,
        max_vpr_index_writes: MAX_VPR_INDEX_WRITES,
    };
    let mut io = NvdecIo {
        registers: guard,
        records,
        words: overrides.words,
        record: providers::FeatureRecord::default(),
        notes: Notes(notes.0),
        default_us: software.default_us,
        gpu_cac: software.gpu_cac,
        lsfm_198_bit,
        observed: Observed::default(),
    };

    // MemorySystem+cb8, as MemorySystem+c68 (_nv045171rm) asks it.
    let predicate = hs::scrub_predicate(
        &mut io,
        hs::PredicateInputs {
            nvdec: Some(nvdec),
            // OBJSEC2+50 as its property initializer _nv005840rm stores it
            // (reports/gv100-engine-hal-bindings.json). The value only
            // changes a diagnostic.
            sec2_byte_50: Some(false),
            gpu: software.flags,
            gpu_90e: software.gpu_90e,
            gpu_914: software.gpu_914,
            gpu_91f: software.gpu_91f,
            gpu_4de4: software.gpu_4de4,
            max_vpr_index_writes: MAX_VPR_INDEX_WRITES,
        },
    );
    if io.observed.vpr_reads != 0 {
        for (index, word) in io.observed.vpr.iter().enumerate() {
            notes.note(NOTE_VPR_BEFORE + index as u32, *word);
        }
    }
    let execute = match predicate {
        Ok(predicate) => {
            notes.note(NOTE_PREDICATE, u32::from(predicate.run));
            predicate.run
        }
        Err(error) => {
            notes.note(NOTE_PREDICATE, error_code(&error));
            if io.observed.missing != 0 {
                notes.note(NOTE_MISSING, io.observed.missing);
            }
            log_run(&notes, &io.observed, &falcon);
            notes.note(NOTE_STAGE, STAGE_REFUSED);
            return Err(-95);
        }
    };
    if !execute {
        // MemorySystem+c68 then returns zero without the run.
        log_run(&notes, &io.observed, &falcon);
        notes.note(NOTE_STAGE, STAGE_NOT_RUN);
        return Ok(true);
    }

    // MemorySystem+c78 with the wait at +c80. MemorySystem+8cc5 is clear
    // before it: the traced run used bundle 0x1146eb0 (the validation
    // report, lines 139275-139278).
    let mut memory = hs::MemorySystem::default();
    io.observed.vpr_reads = 0;
    // SAFETY: Zeroed storage is a valid `Workspace` (aligned, checked above); both allocations
    // (`workspace` and `IMAGE_BYTES`-sized `image`) are exclusively owned for this function.
    let (workspace, scratch) = unsafe {
        (
            &mut *workspace.pointer.cast::<Workspace>().as_ptr(),
            core::slice::from_raw_parts_mut(image.pointer.cast::<u8>().as_ptr(), IMAGE_BYTES),
        )
    };
    let outcome = hs::run(
        &mut io,
        &pack,
        workspace,
        scratch,
        &mut falcon,
        &mut memory,
        inputs,
    );
    let bundle = if memory.byte_8cc5 {
        hs::BUNDLE_270
    } else {
        hs::BUNDLE_260
    };
    notes.note(NOTE_BUNDLE, bundle);
    let first = |offset: u32| {
        WATCHED
            .iter()
            .position(|&watched| watched == offset)
            .and_then(|index| io.observed.first[index])
    };
    if let (Some(selector), Some(fuse)) = (first(hs::REG_21644), first(hs::REG_10AC08)) {
        if let Some((image_tag, layout_tag)) = hs::image_tags(&pack, bundle, selector & 1 == 0) {
            let signature_tag = if fuse >> 20 & 1 != 0 { 0xd } else { 0xe };
            notes.note(NOTE_TAGS, signature_tag << 16 | image_tag << 8 | layout_tag);
        }
    }
    notes.note(
        NOTE_STATUS,
        match &outcome {
            Ok(status) => status.0,
            Err(error) => error_code(error),
        },
    );
    if outcome.is_err() && io.observed.missing != 0 {
        notes.note(NOTE_MISSING, io.observed.missing);
    }
    if io.observed.vpr_reads != 0 {
        for (index, word) in io.observed.vpr.iter().enumerate() {
            notes.note(NOTE_VPR_AFTER + index as u32, *word);
        }
    }
    log_run(&notes, &io.observed, &falcon);

    // Bring-up cleanup, not original behaviour: the original leaves the
    // Falcon halted with the image loaded. The Falcon+128 reset the run
    // starts with (_nv028574rm with argument 0: PMC bit off and on with 2
    // microsecond delays, the wait for bits 2:1 of 0x8410c, 0x84084 and the
    // clock-gating tables) returns the engine to the state a reset leaves.
    let cleanup = hs::falcon_slot_220(&mut io, &mut falcon, &inputs, false);
    notes.note(
        NOTE_CLEANUP,
        match &cleanup {
            Ok(status) => status.0,
            Err(error) => error_code(error),
        },
    );
    if let Ok(value) = RegisterIo::read32(&mut io, FALCON_DMACTL) {
        notes.note(NOTE_CLEANUP_DMACTL, value);
    }
    if let Ok(value) = RegisterIo::read32(&mut io, hs::PMC_ENABLE) {
        notes.note(NOTE_CLEANUP_PMC, value);
    }
    match (outcome, cleanup) {
        (Ok(NvStatus::OK), Ok(_)) => {
            notes.note(NOTE_STAGE, STAGE_COMPLETED);
            Ok(true)
        }
        (Err(hs::Error::Provider(NvStatus::NOT_SUPPORTED)), _)
        | (Err(hs::Error::Unsupported), _) => {
            notes.note(NOTE_STAGE, STAGE_REFUSED);
            Err(-95)
        }
        _ => {
            notes.note(NOTE_STAGE, STAGE_FAILED);
            Err(-5)
        }
    }
}
