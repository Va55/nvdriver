//! Opt-in GV100 StateLoad clock-gating providers (#1803): the OBJBUS Load
//! half for the bus unit (`gv100_cg=1`) and the OBJBIF Load BLCG tables
//! (`gv100_cg=2`).
//!
//! The stock 580.178.04 StateLoad (_nv018654rm) runs the GV100 function at
//! OBJBUS+188 (_nv018574rm) before the OBJBUS+220 half. The 188 half writes
//! the bus interrupt mask, loads the OBJBUS clock-gating tables for region
//! 0x1000 — BLCG _nv030976rm (register 0x1c00) and SLCG _nv030977rm at
//! GPU+0x5c8 (register 0x1c04) — and clears the bus timeout window
//! 0x1900..0x191c. The traced first open shows exactly these writes
//! (reports/original-trace-b3-segment-map.json segment 56 "OBJBUS Load",
//! reports/original-mmiotrace-b3-first/b3-bar0.txt lines 140573 to 140583):
//!
//! ```text
//! W 001140 0x8c0001fe
//! W 001c00 0x42
//! W 001c04 0x0
//! W 001900..00191c 0x0   (eight writes)
//! ```
//!
//! The core bodies (`crate::gpu::bus_stage::load_slot_188` and
//! `crate::gpu::clock_gating::load_blcg`/`load_slcg`) already implement the
//! oracle-checked logic; this module is the kernel provider that feeds them,
//! behind the `gv100_cg` module parameter, in the same form as `gm107_cg`
//! (#2999): `uint`, mode `0444`, `0` = off is the default, and every original
//! register value is recorded before it is written so teardown can restore
//! the bus unit in reverse order. The 220 half already runs through the
//! engine reset (`adapter_start` McReset `bus_slot_220`); the full StateLoad
//! `load` stage additionally needs the GPU+22c8 byte chain
//! (_nv019282rm/_nv019141rm), whose providers do not exist yet.
//!
//! The OBJBIF Load half (#1803, `gv100_cg=2`) is the other clock-gating
//! provider of this module. The stock StateLoad runs the OBJBIF function
//! before the OBJBUS+188 half; the traced first open shows its two BLCG
//! table writes (reports/original-trace-b3-segment-map.json segment 46
//! "OBJBIF Load", reports/original-mmiotrace-b3-first/b3-bar0.txt lines
//! 138876 and 138908):
//!
//! ```text
//! W 0884e8 0x44   (BLCG table 0x0)
//! W 08e000 0x4b   (BLCG table 0x8b000)
//! ```
//!
//! The core body is `crate::gpu::gv100::load::register_policy` — the
//! oracle-checked translation of _nv030976rm -> _nv031034rm -> _nv031133/134
//! (reports/gpu-gv100-register-policy.txt) — run in the original Bif ->
//! BifAux order. The SLCG register 0x884ec is not loaded: between the two
//! BLCG table writes, the stock OBJBIF function (_nv017632rm) may call its
//! per-chip child callback (slot +108 of the object at GPU+22c8, selected by
//! _nv005862rm) with table 0x0, and on a GV100 (chip index 0x23) that
//! callback is _nv019295rm, which only returns and writes nothing
//! (`child_callback_108` in `gv100_register_policy`). The trace agrees:
//! 0x884ec is read-only in the following segment. The segment's PCIe/XVE
//! programming (the AER masks and the rest) is outside this provider.
//!
//! Declared differences from the traced run:
//! - The provider reads each register's original value once before writing
//!   it, so teardown can restore it (the save mechanism of `gm107_cg`
//!   (#2999)); the stock sequence itself reads nothing. The write sequence
//!   stays the exact oracle.
//! - The feature words the table loads consult are zero (the state of a new
//!   GPU object before any registry read). With zero words the default
//!   feature state is 0, so both tables load as enabled, which reproduces
//!   the traced writes exactly. Reading the registry words through
//!   `read_registry_overrides` (the `gr_bringup` path) is a follow-up
//!   (stock divergence SD-5211).
//! - Only region 0x1000 is provided. Any other region fails closed with
//!   NOT_SUPPORTED rather than guessing a table.
//! - `_nv036619rm` (`os_is_vgx_hyper`) returns false: it is an OS-level
//!   vGPU-host check with no BAR0 access (reports/
//!   nvidia-580-artificial-restrictions-rea.md), and the traced board is
//!   bare metal, so the traced run never writes register 0x1538 from it.
use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bringup::ExecutedStatus, bus_stage, clock_gating, clock_gating_providers as providers,
    gv100::load::register_policy, registers::RegisterIo,
};

unsafe extern "C" {
    fn nv_rs_bringup_note(pci: *mut c_void, code: u32, value: u32);
}

/// Note codes of this level ("OB"). The values appear as raw bringup-note
/// pairs in the dmesg output.
pub(crate) const NOTE_STAGE: u32 = 0x4f42_0001;
/// Teardown restore of the saved baselines: `restored` count, with bit 31
/// set when a write failed or did not read back (`0x8000_0000` when the
/// register lock could not be taken).
pub(crate) const NOTE_RESTORE: u32 = 0x4f42_0002;
pub(crate) const NOTE_DIAGNOSTIC: u32 = 0x4f42_00d0;

/// What `gv100_cg` selects. `0` is off (the default); `1` loads the OBJBUS
/// region `0x1000` tables; `2` loads the OBJBIF BLCG tables (regions `0x0`
/// and `0x8b000`). Higher values stay unassigned until their providers land,
/// and `from_param` rejects them so the open fails with `-EINVAL` like
/// `gm107_cg` (#2999) does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gv100CgMode {
    Off,
    Objbus,
    Objbif,
}

impl Gv100CgMode {
    /// Maps the module parameter value; `None` for values no provider serves.
    pub(crate) fn from_param(value: u32) -> Option<Gv100CgMode> {
        match value {
            0 => Some(Gv100CgMode::Off),
            1 => Some(Gv100CgMode::Objbus),
            2 => Some(Gv100CgMode::Objbif),
            _ => None,
        }
    }
}

/// Most registers the provider can save a baseline for. The traced sequence
/// writes 11; the slack covers the table rows a future provider adds under
/// the same parameter.
pub(crate) const MAX_SAVED_REGS: usize = 16;

/// The original register values the provider recorded before writing them,
/// for the teardown restore. `skipped` counts the writes that were refused
/// because the baseline could not be recorded (unreadable register, PRI
/// fault word, or a full record): a register the provider cannot restore is
/// a register it leaves untouched.
///
/// The pairs live on the kernel heap, in the form the `gm107_cg` wrapper
/// (#2999) uses: [`SavedRegs::new`] reserves the room before any register is
/// written, so the record moves between the load and the teardown as a
/// pointer and the per-write store cannot fail.
pub(crate) struct SavedRegs {
    regs: crate::kernel_vec::AutoKernelVec<(u32, u32)>,
    len: usize,
    skipped: u32,
}

impl SavedRegs {
    /// A record with room for `MAX_SAVED_REGS` pairs, reserved before any
    /// register is written — the allocation order of the `gm107_cg` wrapper
    /// (#2999), which refuses with `-12` when the heap cannot provide the
    /// room. This provider is diagnostic, so its caller loads nothing and
    /// notes the outcome instead: no register is ever written without a
    /// baseline.
    pub(crate) fn new() -> Option<Self> {
        let mut regs = crate::kernel_vec::AutoKernelVec(crate::kernel_vec::KernelVec::new());
        if !regs.0.reserve(MAX_SAVED_REGS) {
            return None;
        }
        for _ in 0..MAX_SAVED_REGS {
            if regs.0.push((0u32, 0u32)).is_none() {
                return None;
            }
        }
        Some(Self {
            regs,
            len: 0,
            skipped: 0,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub(crate) fn skipped(&self) -> u32 {
        self.skipped
    }
    fn as_slice(&self) -> &[(u32, u32)] {
        &self.regs.0.as_slice()[..self.len]
    }
    /// The `index`-th saved `(register, original value)` pair, for the tests.
    fn entry(&self, index: usize) -> Option<(u32, u32)> {
        self.as_slice().get(index).copied()
    }
    /// Every saved pair in write order, for the tests.
    fn entry_slice(&self) -> &[(u32, u32)] {
        self.as_slice()
    }
}

/// Records each register's original value before the provider's first write
/// to it, the way `apply_gm107_cg` (#2999) does, so teardown can restore the
/// bus unit to the state it found. A register whose baseline cannot be
/// recorded is left untouched and counted as skipped, never written.
struct SavingIo<'a, R> {
    inner: &'a mut R,
    saved: &'a mut SavedRegs,
}

impl<R: RegisterIo> RegisterIo for SavingIo<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.inner.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if self.saved.len >= MAX_SAVED_REGS {
            self.saved.skipped = self.saved.skipped.saturating_add(1);
            return Ok(());
        }
        let orig = match self.inner.read32(offset) {
            Ok(orig) => orig,
            Err(_) => {
                // No baseline: leave the register untouched.
                self.saved.skipped = self.saved.skipped.saturating_add(1);
                return Ok(());
            }
        };
        if nv_rs_core::gpu::hbm_clock::is_bus_error(orig) {
            // PRI fault word: the register is unreachable, so the write
            // would be pointless and there is nothing to restore.
            self.saved.skipped = self.saved.skipped.saturating_add(1);
            return Ok(());
        }
        // Record the baseline BEFORE the write: the record reserved its
        // room above, so this slot exists and the store cannot fail (the
        // `apply_gm107_cg` form, #2999). Recording first keeps a restorable
        // baseline even when the write itself fails after the hardware has
        // been touched; restoring a register the write never changed is a
        // no-op.
        self.saved.regs.0.as_mut_slice()[self.saved.len] = (offset, orig);
        self.saved.len += 1;
        self.inner.write32(offset, value)?;
        Ok(())
    }
}

/// Runs the OBJBUS+188 half of StateLoad on the bus unit, recording every
/// baseline it writes into `saved` for the teardown restore. The status is
/// diagnostic: the caller notes it under `NOTE_STAGE` and keeps going.
pub(crate) fn load_objbus<R: RegisterIo>(
    registers: &mut R,
    pci: *mut c_void,
    saved: &mut SavedRegs,
) -> Result<NvStatus, NvStatus> {
    let mut io = ObjbusLoad {
        registers: &mut SavingIo {
            inner: registers,
            saved,
        },
        notes: Notes(pci),
        words: zero_feature_words(),
        record: providers::FeatureRecord::default(),
    };
    bus_stage::load_slot_188(&mut io, load_state(), 0)
}

/// Restores every saved baseline in exact reverse order and verifies each
/// register reads back its original value, the way `restore_gm107_cg` (#2999)
/// does. Shared by the OBJBUS and OBJBIF providers: the record holds whatever
/// the provider wrote. Returns `(verified_restores, had_failure)`.
pub(crate) fn restore_saved_baselines<R: RegisterIo>(
    registers: &mut R,
    saved: &SavedRegs,
) -> (u32, bool) {
    let mut restored = 0u32;
    let mut failed = false;
    for &(reg, orig) in saved.as_slice().iter().rev() {
        if registers.write32(reg, orig).is_ok() && registers.read32(reg) == Ok(orig) {
            restored = restored.saturating_add(1);
        } else {
            failed = true;
        }
    }
    (restored, failed)
}

/// Runs the OBJBIF Load BLCG half of StateLoad (`gv100_cg=2`), recording
/// every baseline it writes into `saved` for the teardown restore. The core
/// body is the oracle-checked register-policy translation of _nv030976rm,
/// run in the original Bif -> BifAux order with the no-op child callback
/// between them. The status is diagnostic: the caller notes it under
/// `NOTE_STAGE` and keeps going.
///
/// The GPU+6d90 policy word the original commits before each write is an
/// in-memory mirror here: this diagnostic provider does not persist it
/// (stock divergence SD-5211b), and the two physical writes are the whole
/// oracle. The register surface sees no reads from the policy path itself —
/// only the baseline reads the save record makes (the declared difference
/// above).
pub(crate) fn load_objbif<R: RegisterIo>(
    registers: &mut R,
    saved: &mut SavedRegs,
) -> Result<NvStatus, NvStatus> {
    let mut io = SavingIo {
        inner: registers,
        saved,
    };
    let mut state = policy_state();
    let mut gpu_6d90 = 0u32;
    register_policy::apply(&mut io, &mut state, &mut gpu_6d90, register_policy::Region::Bif)?;
    register_policy::child_callback_108(&mut state);
    register_policy::apply(&mut io, &mut state, &mut gpu_6d90, register_policy::Region::BifAux)?;
    Ok(NvStatus::OK)
}

/// The register-policy state as a new GPU object holds it before any
/// registry read: GPU+6a6c and +6a80 zero, +6d62 clear, and the GPU+22c8 ->
/// owner +11d8 -> child +183 gate clear. With these words `_nv031034rm`
/// returns status 0 for both regions, so both tables load enabled — the
/// values the traced first open shows (`0x44` and `0x4b`). Reading the live
/// registry and object words is a follow-up, as for the OBJBUS feature words.
fn policy_state() -> register_policy::State {
    register_policy::State {
        inputs: register_policy::Inputs {
            gpu_6a6c: 0,
            gpu_6a80: 0,
            gpu_6d62: false,
            child_183: false,
        },
        gpu_6dc9: false,
    }
}

/// The feature words as a new GPU object holds them before any registry
/// read: every word zero and `gpu_6d62` clear. With these words
/// `_nv031034rm` returns the default state 0 for both features, so both
/// tables load as enabled — the values the traced first open shows.
fn zero_feature_words() -> providers::FeatureWords {
    providers::FeatureWords {
        power_feature: 0,
        power_feature2: 0,
        clk_slow_down: 0,
        elcg: 0,
        blcg: 0,
        fspg: 0,
        slcg: 0,
        gpu_6d62: false,
    }
}

/// The bus object state at StateLoad, as the engine reset leaves it: the
/// property-binder zero bytes (OBJBUS+460, +461 and the rest) and the
/// interrupt mask the early caller wrote. Trace line 37290 shows the early
/// enable `R 001100 -> W 001140 0x8c0001fe` before the first open completes,
/// and the engine reset leaves the same mask on the bus.
fn load_state() -> bus_stage::State {
    bus_stage::State {
        bus_460: 0,
        bus_461: 0,
        bus_467: 0,
        bus_469: 0,
        bus_5e4: 0,
        bus_5e8: 0,
        bus_5f0: 0,
        bus_664: 0,
        bus_668: bus_stage::INTERRUPT_MASK_AT_CONSTRUCT | bus_stage::INTERRUPT_MASK_AT_LOAD,
        gpu_4dd8: 0,
        gpu_1ec0_4384: 0,
    }
}

struct Notes(*mut c_void);
impl Notes {
    fn note(&self, code: u32, value: u32) {
        // SAFETY: `self.0` is the live PCI adapter token passed by the caller
        // (or null, which `nv_rs_bringup_note` handles safely) and takes only
        // plain value arguments.
        unsafe { nv_rs_bringup_note(self.0, code, value) };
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

struct ObjbusLoad<'a, R> {
    registers: &'a mut R,
    notes: Notes,
    words: providers::FeatureWords,
    record: providers::FeatureRecord,
}

impl<R: RegisterIo> RegisterIo for ObjbusLoad<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}

impl<R: RegisterIo> bus_stage::Diagnostics for ObjbusLoad<'_, R> {
    fn log(&mut self, _module: u32, location: u32) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, location);
        Ok(())
    }
    fn log_status(
        &mut self,
        _module: u32,
        location: u32,
        _status: NvStatus,
    ) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, location);
        Ok(())
    }
    fn log_bus_timeout(
        &mut self,
        _module: u32,
        location: u32,
        address: u32,
        detail: u32,
        _bit0: u32,
    ) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, location);
        self.notes.note(NOTE_DIAGNOSTIC, address);
        self.notes.note(NOTE_DIAGNOSTIC, detail);
        Ok(())
    }
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
    fn nv046747(&mut self, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
    fn nv046752(&mut self, _level: u32, _status: NvStatus, line: u32) -> Result<(), NvStatus> {
        self.notes.note(NOTE_DIAGNOSTIC, line);
        Ok(())
    }
}

impl<R: RegisterIo> clock_gating::Services for ObjbusLoad<'_, R> {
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
    fn record_feature(
        &mut self,
        feature: u32,
        descriptor: u32,
        flag: bool,
    ) -> Result<(), NvStatus> {
        providers::record_feature(&mut self.notes, &mut self.record, feature, descriptor, flag)
    }
    // Table 0x1000 is not a Graphics table and not table 0x240000, and byte
    // 269 of the GPU+22c8 object is clear, so none of the following is
    // reached.
    fn graphics_select(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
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
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

impl<R: RegisterIo> bus_stage::LoadServices for ObjbusLoad<'_, R> {
    /// _nv030976rm, the BLCG table load for the bus region.
    fn nv030976(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus> {
        self.load_bus_region_table(region, |me| {
            clock_gating::load_blcg(me, me.inputs(), bus_stage::REGION)
        })
    }
    /// The function at GPU+0x5c8, the SLCG table load for the bus region.
    fn gpu_slot_5c8(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus> {
        self.load_bus_region_table(region, |me| {
            clock_gating::load_slcg(me, me.inputs(), bus_stage::REGION)
        })
    }
    // The functions of the full StateLoad below are not reached from this
    // kernel call (flags 0, OBJBUS+5f0 clear, and the GPU+22c8 byte chain has
    // no provider yet); they fail closed rather than guess.
    fn gpu_1f80_slot_4e8(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_address(&mut self) -> Result<u64, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn bar2_instance_aperture(&mut self) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv039553(&mut self) -> Result<ExecutedStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    /// _nv036619rm, `os_is_vgx_hyper`: an OS-level vGPU-host check with no
    /// BAR0 access. False on the bare-metal board the trace came from.
    fn nv036619(&mut self) -> Result<bool, NvStatus> {
        Ok(false)
    }
    fn gpu_22c8_11d8_present(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019282(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn nv019141(&mut self, _id: u32, _byte: u8) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

impl<R: RegisterIo> ObjbusLoad<'_, R> {
    /// The GPU+22c8 object as its constructor leaves it on GV100, and
    /// GPU+6d41 clear. Only byte 269 and the child bytes matter for table
    /// 0x1000; `gpu_6d41` is read only for the Graphics tables.
    fn inputs(&self) -> clock_gating::Inputs {
        clock_gating::Inputs {
            gpu_22c8: Some(providers::GV100_OBJECT_22C8),
            gpu_6d41: false,
        }
    }

    /// Runs a clock-gating table load for the bus region only. Both stock
    /// table loaders — `_nv030976rm` (BLCG) and the function at GPU+0x5c8
    /// (`_nv030977rm`, SLCG) — serve this one region here; any other region
    /// fails closed rather than guess a table.
    fn load_bus_region_table(
        &mut self,
        region: u32,
        load: impl FnOnce(&mut Self) -> Result<(), NvStatus>,
    ) -> Result<ExecutedStatus, NvStatus> {
        if region != bus_stage::REGION {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        load(self)?;
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
}

#[cfg(test)]
#[path = "gv100_objbus_load_tests.rs"]
pub(crate) mod tests;