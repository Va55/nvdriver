//! Kernel unit tests for the GV100 StateLoad clock-gating providers.
//!
//! The oracles are the traced first open: reports/original-trace-b3-segment-map.json
//! segment 56 "OBJBUS Load" (lines 140573 to 140583 of
//! reports/original-mmiotrace-b3-first/b3-bar0.txt) and segment 46 "OBJBIF
//! Load" (the two BLCG writes at lines 138876 and 138908).

use super::{
    load_objbif, load_objbus, load_state, policy_state, restore_saved_baselines,
    zero_feature_words, Gv100CgMode, Notes, ObjbusLoad, SavedRegs, SavingIo, MAX_SAVED_REGS,
};
use core::ffi::c_void;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bus_stage::LoadServices, clock_gating_providers::FeatureRecord, registers::RegisterIo,
};

/// A register surface with a value model, write recording, read recording and
/// fault injection: `fault_reads` registers answer with a PRI fault word,
/// `error_reads` registers fail their read, `error_writes` registers fail
/// their write (the attempt is recorded; the value is not applied).
#[derive(Default)]
struct Fixture {
    mem: std::collections::BTreeMap<u32, u32>,
    reads: Vec<u32>,
    writes: Vec<(u32, u32)>,
    fault_reads: Vec<u32>,
    error_reads: Vec<u32>,
    error_writes: Vec<u32>,
}
impl RegisterIo for Fixture {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reads.push(offset);
        if self.error_reads.contains(&offset) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if self.fault_reads.contains(&offset) {
            return Ok(u32::MAX);
        }
        Ok(self.mem.get(&offset).copied().unwrap_or(0))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if self.error_writes.contains(&offset) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.mem.insert(offset, value);
        Ok(())
    }
}
impl Fixture {
    fn trace(&self) -> String {
        self.writes
            .iter()
            .map(|(offset, value)| format!("w:{offset:x}:{value:x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The 11 registers the traced sequence writes, in trace order.
const TRACED_REGS: [u32; 11] = [
    0x1140, 0x1c00, 0x1c04, 0x1900, 0x1904, 0x1908, 0x190c, 0x1910, 0x1914, 0x1918, 0x191c,
];

fn provider(fixture: &mut Fixture) -> ObjbusLoad<'_, Fixture> {
    ObjbusLoad {
        registers: fixture,
        notes: Notes(core::ptr::null_mut()),
        words: zero_feature_words(),
        record: FeatureRecord::default(),
    }
}

/// A fixture whose registers hold a distinctive non-zero baseline, so the
/// saved entries are checkable against what was there before the write.
fn fixture_with_baselines() -> Fixture {
    let mut fixture = Fixture::default();
    for &reg in &TRACED_REGS {
        fixture.mem.insert(reg, 0x5a00_0000 | reg);
    }
    fixture
}

/// The 188 half writes exactly the traced sequence — the interrupt mask, the
/// BLCG and SLCG tables of region 0x1000, and the cleared timeout window —
/// and reads nothing but the baseline of each register it is about to write
/// (the save/restore record of #1803, in the form of `apply_gm107_cg`).
#[test]
fn objbus_load_matches_the_traced_first_open() {
    let mut fixture = fixture_with_baselines();
    let mut saved = SavedRegs::new().expect("kernel heap");
    let status = load_objbus(&mut fixture, core::ptr::null_mut(), &mut saved);
    assert_eq!(status, Ok(NvStatus::OK));
    // reports/original-mmiotrace-b3-first/b3-bar0.txt lines 140573 to
    // 140583 (segment 56 "OBJBUS Load"): W 001140 0x8c0001fe, W 001c00
    // 0x42, W 001c04 0x0, W 001900..00191c 0x0.
    assert_eq!(
        fixture.trace(),
        "w:1140:8c0001fe w:1c00:42 w:1c04:0 w:1900:0 w:1904:0 w:1908:0 w:190c:0 \
         w:1910:0 w:1914:0 w:1918:0 w:191c:0"
    );
    // The only reads are the baselines, one per written register, in write
    // order — the stock sequence itself reads nothing.
    assert_eq!(fixture.reads, TRACED_REGS);
    // Every baseline is recorded before its write, so the teardown can
    // restore it: 11 entries, in write order, holding the pre-write values.
    assert_eq!(saved.len(), 11);
    assert_eq!(saved.skipped(), 0);
    for (i, &reg) in TRACED_REGS.iter().enumerate() {
        assert_eq!(saved.entry(i), Some((reg, 0x5a00_0000 | reg)));
    }
}

/// The bus object state at StateLoad: the property-binder zero bytes and the
/// interrupt mask the early caller and the engine reset leave (trace line
/// 37290).
#[test]
fn load_state_carries_the_early_caller_mask() {
    let state = load_state();
    assert_eq!(state.bus_668, 0x8c00_01fe);
    assert_eq!((state.bus_460, state.bus_461), (0, 0));
    assert_eq!((state.bus_5f0, state.gpu_1ec0_4384), (0, 0));
}

/// Only the bus region is provided; every other region fails closed.
#[test]
fn other_regions_fail_closed() {
    let mut fixture = Fixture::default();
    let mut io = provider(&mut fixture);
    assert_eq!(io.nv030976(0x104000), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(io.gpu_slot_5c8(0x104000), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(fixture.writes.len(), 0);
}

/// The vGPU-host check is false on the bare-metal board the trace came from,
/// so register 0x1538 is never written from it; the providers of the full
/// StateLoad fail closed.
#[test]
fn vgx_is_false_and_unprovided_services_fail_closed() {
    let mut fixture = Fixture::default();
    let mut io = provider(&mut fixture);
    assert_eq!(io.nv036619(), Ok(false));
    assert_eq!(io.gpu_22c8_11d8_present(), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(io.nv019282(0x1b, 0), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(io.nv019141(0x1b, 0), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(io.bar2_instance_address(), Err(NvStatus::NOT_SUPPORTED));
    assert_eq!(io.nv039553(), Err(NvStatus::NOT_SUPPORTED));
    let mut fixture = Fixture::default();
    let mut saved = SavedRegs::new().expect("kernel heap");
    assert_eq!(
        load_objbus(&mut fixture, core::ptr::null_mut::<c_void>(), &mut saved),
        Ok(NvStatus::OK)
    );
    assert!(!fixture.writes.iter().any(|(offset, _)| *offset == 0x1538));
}

/// `gv100_cg` maps like `gm107_cg` (#2999): 0 is off, 1 is the OBJBUS region
/// 0x1000 tables, 2 is the OBJBIF BLCG tables, and every other value has no
/// provider and fails the open.
#[test]
fn mode_mapping_rejects_unassigned_values() {
    assert_eq!(Gv100CgMode::from_param(0), Some(Gv100CgMode::Off));
    assert_eq!(Gv100CgMode::from_param(1), Some(Gv100CgMode::Objbus));
    assert_eq!(Gv100CgMode::from_param(2), Some(Gv100CgMode::Objbif));
    assert_eq!(Gv100CgMode::from_param(3), None);
    assert_eq!(Gv100CgMode::from_param(u32::MAX), None);
}

/// The teardown restore writes the saved baselines in exact reverse order and
/// verifies each read-back, the way `restore_gm107_cg` (#2999) does; the
/// register surface ends up as it was before the provider wrote it.
#[test]
fn restore_writes_baselines_in_reverse_and_verifies() {
    let mut fixture = fixture_with_baselines();
    let mut saved = SavedRegs::new().expect("kernel heap");
    assert_eq!(
        load_objbus(&mut fixture, core::ptr::null_mut(), &mut saved),
        Ok(NvStatus::OK)
    );
    fixture.writes.clear();
    fixture.reads.clear();
    let (restored, failed) = restore_saved_baselines(&mut fixture, &saved);
    assert_eq!((restored, failed), (11, false));
    // Reverse of the write order, and each register read back once.
    let expected: Vec<(u32, u32)> = TRACED_REGS
        .iter()
        .rev()
        .map(|&reg| (reg, 0x5a00_0000 | reg))
        .collect();
    assert_eq!(fixture.writes, expected);
    assert_eq!(fixture.reads.len(), 11);
    // The surface is back to the baselines.
    for &reg in &TRACED_REGS {
        assert_eq!(fixture.mem.get(&reg), Some(&(0x5a00_0000 | reg)));
    }
}

/// A register whose baseline cannot be recorded — a PRI fault word or a
/// failed read — is left untouched and counted as skipped, never written:
/// the provider does not change a register it cannot restore.
#[test]
fn unrecordable_baselines_are_skipped_not_written() {
    let mut fixture = fixture_with_baselines();
    fixture.fault_reads.push(0x1c00);
    fixture.error_reads.push(0x1c04);
    let mut saved = SavedRegs::new().expect("kernel heap");
    assert_eq!(
        load_objbus(&mut fixture, core::ptr::null_mut(), &mut saved),
        Ok(NvStatus::OK)
    );
    assert_eq!(saved.skipped(), 2);
    assert_eq!(saved.len(), 9);
    assert!(!fixture.writes.iter().any(|(offset, _)| *offset == 0x1c00));
    assert!(!fixture.writes.iter().any(|(offset, _)| *offset == 0x1c04));
    // The other nine writes still happen, in trace order.
    assert_eq!(fixture.writes.len(), 9);
    assert_eq!(fixture.writes[0], (0x1140, 0x8c00_01fe));
    // Nothing was recorded for the skipped registers, so the restore cannot
    // touch them either.
    assert!(!saved
        .entry_slice()
        .iter()
        .any(|&(reg, _)| reg == 0x1c00 || reg == 0x1c04));
}

/// A write that fails after the hardware was touched still leaves its
/// baseline recorded: the record is reserved BEFORE the write (the
/// `apply_gm107_cg` form, #2999), so the load reports the failure and the
/// teardown can still restore the register.
#[test]
fn a_failed_write_still_leaves_a_restorable_baseline() {
    let mut fixture = fixture_with_baselines();
    fixture.error_writes.push(0x1c00);
    let mut saved = SavedRegs::new().expect("kernel heap");
    // The failing write propagates: the load reports the error and stops.
    assert_eq!(
        load_objbus(&mut fixture, core::ptr::null_mut(), &mut saved),
        Err(NvStatus::NOT_SUPPORTED)
    );
    // The interrupt mask and the failing BLCG register were attempted, in
    // trace order; nothing after the failure ran.
    assert_eq!(
        fixture.writes,
        vec![(0x1140, 0x8c00_01fe), (0x1c00, 0x42)]
    );
    // The failed write's baseline was recorded BEFORE the write, so the
    // record holds both registers: 2 entries, the second holding 0x1c00's
    // pre-write value. A failed write is not a skipped one — it was
    // attempted, so it is not counted there.
    assert_eq!(saved.len(), 2);
    assert_eq!(saved.skipped(), 0);
    assert_eq!(saved.entry(0), Some((0x1140, 0x5a00_0000 | 0x1140)));
    assert_eq!(saved.entry(1), Some((0x1c00, 0x5a00_0000 | 0x1c00)));
    // Once the fault clears, the teardown restores the whole record —
    // including the register whose write failed — in reverse order.
    fixture.error_writes.clear();
    let (restored, failed) = restore_saved_baselines(&mut fixture, &saved);
    assert_eq!((restored, failed), (2, false));
    assert_eq!(fixture.mem.get(&0x1c00), Some(&(0x5a00_0000 | 0x1c00)));
}

/// The record reserves its room on the kernel heap before any register is
/// written: when the heap cannot provide it there is no record, so the caller
/// loads nothing and no register is written without a baseline (the `-12`
/// refusal of the `gm107_cg` wrapper, #2999).
#[test]
fn save_record_refuses_without_heap_room() {
    let _oom = crate::kernel_vec::test_oom::FailAfterGuard::fail_after(0);
    assert!(SavedRegs::new().is_none());
}

/// The save record is bounded: once it is full, further writes are refused
/// and counted rather than overflowing the record.
#[test]
fn full_save_buffer_refuses_further_writes() {
    let mut fixture = Fixture::default();
    let mut saved = SavedRegs::new().expect("kernel heap");
    {
        let mut io = SavingIo {
            inner: &mut fixture,
            saved: &mut saved,
        };
        for i in 0..=MAX_SAVED_REGS {
            assert_eq!(io.write32(0x2000 + i as u32, 0x11), Ok(()));
        }
    }
    assert_eq!(saved.len(), MAX_SAVED_REGS);
    assert_eq!(saved.skipped(), 1);
    // The refused write never reached the surface.
    assert_eq!(fixture.writes.len(), MAX_SAVED_REGS);
    assert!(!fixture.writes.iter().any(|(offset, _)| *offset == 0x2000 + MAX_SAVED_REGS as u32));
}

/// The two BLCG registers the OBJBIF segment traces written, with their
/// traced values, in trace order: BLCG table 0x0 (line 138876) and BLCG
/// table 0x8b000 (line 138908).
const OBJBIF_REGS: [(u32, u32); 2] = [(0x884e8, 0x44), (0x8e000, 0x4b)];

/// A fixture whose two BLCG registers hold a distinctive non-zero baseline,
/// so the saved entries are checkable against what was there before the
/// write.
fn objbif_fixture_with_baselines() -> Fixture {
    let mut fixture = Fixture::default();
    for &(reg, _) in &OBJBIF_REGS {
        fixture.mem.insert(reg, 0x5a00_0000 | reg);
    }
    fixture
}

/// The OBJBIF Load BLCG half writes exactly the traced sequence — BLCG
/// table 0x0 (`0x884e8` = `0x44`) then BLCG table 0x8b000 (`0x8e000` =
/// `0x4b`), the original Bif -> BifAux order — and reads nothing but the
/// baseline of each register it is about to write (the save/restore record
/// of #1803, in the form of `apply_gm107_cg`). The SLCG register `0x884ec`
/// is not written: the trace shows it read-only.
#[test]
fn objbif_load_matches_the_traced_first_open() {
    let mut fixture = objbif_fixture_with_baselines();
    let mut saved = SavedRegs::new().expect("kernel heap");
    let status = load_objbif(&mut fixture, &mut saved);
    assert_eq!(status, Ok(NvStatus::OK));
    // reports/original-mmiotrace-b3-first/b3-bar0.txt lines 138876 and
    // 138908 (segment 46 "OBJBIF Load"): W 0884e8 0x44, W 08e000 0x4b.
    assert_eq!(fixture.trace(), "w:884e8:44 w:8e000:4b");
    // The only reads are the baselines, one per written register, in write
    // order — the policy path itself reads nothing.
    assert_eq!(fixture.reads, vec![0x884e8, 0x8e000]);
    // Every baseline is recorded before its write, so the teardown can
    // restore it: 2 entries, in write order, holding the pre-write values.
    assert_eq!(saved.len(), 2);
    assert_eq!(saved.skipped(), 0);
    assert_eq!(saved.entry(0), Some((0x884e8, 0x5a00_0000 | 0x884e8)));
    assert_eq!(saved.entry(1), Some((0x8e000, 0x5a00_0000 | 0x8e000)));
}

/// The register-policy state a new GPU object holds before any registry
/// read: the feature words zero and the child gate clear, so both regions
/// load enabled — the state the traced first open ran with.
#[test]
fn policy_state_is_a_new_object_before_registry_reads() {
    let state = policy_state();
    assert_eq!(state.inputs.gpu_6a6c, 0);
    assert_eq!(state.inputs.gpu_6a80, 0);
    assert!(!state.inputs.gpu_6d62);
    assert!(!state.inputs.child_183);
    assert!(!state.gpu_6dc9);
}

/// The teardown restore is shared with the OBJBUS provider: it writes the
/// saved baselines in exact reverse order and verifies each read-back, the
/// way `restore_gm107_cg` (#2999) does; the register surface ends up as it
/// was before the provider wrote it.
#[test]
fn objbif_restore_reverses_the_pair_and_verifies() {
    let mut fixture = objbif_fixture_with_baselines();
    let mut saved = SavedRegs::new().expect("kernel heap");
    assert_eq!(load_objbif(&mut fixture, &mut saved), Ok(NvStatus::OK));
    fixture.writes.clear();
    fixture.reads.clear();
    let (restored, failed) = restore_saved_baselines(&mut fixture, &saved);
    assert_eq!((restored, failed), (2, false));
    // Reverse of the write order, and each register read back once.
    assert_eq!(
        fixture.writes,
        vec![
            (0x8e000, 0x5a00_0000 | 0x8e000),
            (0x884e8, 0x5a00_0000 | 0x884e8),
        ]
    );
    assert_eq!(fixture.reads.len(), 2);
    // The surface is back to the baselines.
    for &(reg, _) in &OBJBIF_REGS {
        assert_eq!(fixture.mem.get(&reg), Some(&(0x5a00_0000 | reg)));
    }
}

/// A register whose baseline cannot be recorded — a PRI fault word or a
/// failed read — is left untouched and counted as skipped, never written:
/// the provider does not change a register it cannot restore. The other
/// region still loads.
#[test]
fn objbif_unrecordable_baseline_is_skipped_not_written() {
    let mut fixture = objbif_fixture_with_baselines();
    fixture.error_reads.push(0x884e8);
    let mut saved = SavedRegs::new().expect("kernel heap");
    assert_eq!(load_objbif(&mut fixture, &mut saved), Ok(NvStatus::OK));
    assert_eq!(saved.skipped(), 1);
    assert_eq!(saved.len(), 1);
    assert!(!fixture.writes.iter().any(|(offset, _)| *offset == 0x884e8));
    // The second table still loads, with its traced value.
    assert_eq!(fixture.writes, vec![(0x8e000, 0x4b)]);
}