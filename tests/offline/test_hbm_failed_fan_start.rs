#![allow(unused_unsafe)] // The kernel's FFI calls are safe functions here.
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{hbm_clock::*, registers::RegisterIo};
use std::cell::{Cell, RefCell};

const STOCK: u32 = 0x0001_4102;
const RAISED: u32 = 0x0001_4e02;

thread_local! {
    static SLOT_FREE: Cell<bool> = const { Cell::new(true) };
    static SLOT_REQUESTS: Cell<usize> = const { Cell::new(0) };
    /// Strict slot model: `has_hbm_instability_slot` reports a slot this GPU reserved, not free
    /// capacity. Off for the older tests, which model a slot held since an earlier runtime.
    static SLOT_OWNERSHIP: Cell<bool> = const { Cell::new(false) };
    static SLOT_HELD: Cell<bool> = const { Cell::new(false) };
    static REQUESTED: Cell<u8> = const { Cell::new(0) };
    static UNKNOWN: Cell<bool> = const { Cell::new(false) };
    static LOGS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

mod rmapi_node {
    pub fn reserve_hbm_instability_slot(_: u32) -> bool {
        super::SLOT_REQUESTS.set(super::SLOT_REQUESTS.get() + 1);
        let free = super::SLOT_FREE.get();
        if free {
            super::SLOT_HELD.set(true);
        }
        free
    }
    pub fn has_hbm_instability_slot(_: u32) -> bool {
        if super::SLOT_OWNERSHIP.get() { super::SLOT_HELD.get() } else { super::SLOT_FREE.get() }
    }
    pub fn hbm_clock_unknown(_: u32) -> bool {
        super::UNKNOWN.get()
    }
    pub fn set_hbm_clock_unknown(_: u32, unknown: bool) {
        super::UNKNOWN.set(unknown);
    }
    pub fn hbm_sched_held_mask(_: u32) -> u32 {
        0
    }
}

fn nv_rs_pci_gpu_id(_: u32) -> u32 {
    0
}
unsafe fn nv_rs_v100_disable_dbi<T>(_: T) -> bool {
    false
}
fn nv_rs_os_busy_us(_: u32) {}
fn nv_rs_rmapi_node_trylock() -> i32 {
    panic!("no scheduler hold to release")
}
fn nv_rs_rmapi_node_unlock() {}
fn restore_hbm_pfifo_sched(_: &mut LockedGpuRegisters, _: u32, _: u32, _: u32) {}
fn nv_rs_hbm_clock_log(_: u32, _: u32, _: u32, to_ndiv: u32, _: u32) {
    LOGS.with_borrow_mut(|logs| logs.push((HbmOutcome::Unlocked as u32, to_ndiv)));
}
fn nv_rs_hbm_clock_outcome_log(outcome: u32, requested: u32, _: u32, _: u32, _: u32, _: u32) {
    LOGS.with_borrow_mut(|logs| logs.push((outcome, requested)));
}
fn effective_v100_hbm_ndiv(_: u32) -> HbmNdivSnapshot {
    HbmNdivSnapshot { ndiv: REQUESTED.get(), map_entry: None, map_hash: 0, global_gen: 0, map_gen: 0 }
}

/// The core's register model with a record of every write.
struct LockedGpuRegisters {
    gpu: MockGv100,
    device_id: Option<u16>,
    retained: Option<HbmCoeff>,
    writes: Vec<(u32, u32)>,
    lose_lock_on_write: bool,
    /// A fault that begins when the saved clock is restored.
    after_restore: Option<fn(&mut LockedGpuRegisters)>,
}

impl LockedGpuRegisters {
    fn retained_gv100_hbm(&self) -> Option<HbmCoeff> {
        self.retained
    }
    fn set_retained_gv100_hbm(&mut self, coeff: Option<HbmCoeff>) {
        self.retained = coeff;
        if let (None, Some(fault)) = (coeff, self.after_restore.take()) {
            fault(self);
        }
    }
    fn pci_token(&self) -> u32 {
        0
    }

    fn device_id(&self) -> Result<u16, i32> {
        self.device_id.ok_or(-5)
    }

    fn with_stock_clock() -> Self {
        Self {
            gpu: MockGv100::new(65), device_id: Some(0x1db6), retained: None, writes: Vec::new(), lose_lock_on_write: false, after_restore: None,
        }
    }
}

impl RegisterIo for LockedGpuRegisters {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.gpu.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if self.lose_lock_on_write {
            self.gpu.cfg = [0; FBPA_COUNT];
        }
        self.gpu.write32(offset, value)
    }
}

/* PRODUCTION */

struct Open {
    /// The fan start succeeded, so the open goes on.
    goes_on: bool,
    /// The PMU confirmed the precharge time.
    precharged: bool,
    /// `v100_hbm_ndiv`.
    requested: u8,
    /// An earlier runtime left the memory clock unknown.
    inherited: bool,
    survey_fails: bool,
    lose_lock_on_write: bool,
}

const FAILED: Open = Open {
    goes_on: false,
    precharged: false,
    requested: 0,
    inherited: false,
    survey_fails: false,
    lose_lock_on_write: false,
};

/// Runs the HBM start and the teardown. Returns the register writes, whether the clock is unknown
/// afterwards, and the log lines as (outcome, NDIV).
fn run(open: Open) -> (Vec<(u32, u32)>, bool, Vec<(u32, u32)>) {
    REQUESTED.set(open.requested);
    UNKNOWN.set(open.inherited);
    LOGS.take();
    let mut regs = LockedGpuRegisters::with_stock_clock();
    regs.lose_lock_on_write = open.lose_lock_on_write;
    if open.survey_fails {
        regs.gpu.cfg[3] = 0;
    }
    let (mut session, _) = runtime_hbm_startup(&mut regs, open.goes_on, open.precharged);
    runtime_hbm_teardown(&mut regs, &mut session);
    assert!(!regs.gpu.read_forbidden);
    (regs.writes, UNKNOWN.get(), LOGS.take())
}

#[test]
fn a_failed_fan_start_writes_no_memory_clock() {
    for requested in [0, 78] {
        for survey_fails in [false, true] {
            // A write would lose the lock and leave the clock unknown.
            let open = Open { requested, survey_fails, lose_lock_on_write: true, ..FAILED };
            assert_eq!(run(open), (vec![], false, vec![]), "{requested} {survey_fails}");
        }
    }
}

#[test]
fn a_failed_fan_start_leaves_an_unknown_clock_without_writes_until_confirmed() {
    for requested in [0, 78] {
        for survey_fails in [false, true] {
            let open = Open { requested, inherited: true, survey_fails, lose_lock_on_write: true, ..FAILED };
            assert_eq!(run(open), (vec![], survey_fails, vec![]));
        }
    }
}

#[test]
fn an_unconfirmed_precharge_writes_no_memory_clock_until_the_next_start() {
    let refused = HbmOutcome::PrechargeUnconfirmed as u32;
    for requested in [0, 78] {
        for survey_fails in [false, true] {
            let open = Open { goes_on: true, precharged: false, requested, survey_fails, ..FAILED };
            assert_eq!(run(open), (vec![], false, vec![(refused, requested.into())]));
            // A clock that an earlier runtime left unknown is not restored either. A survey names it.
            let open = Open { goes_on: true, precharged: false, inherited: true, requested, survey_fails, ..FAILED };
            assert_eq!(run(open), (vec![], survey_fails, vec![(refused, requested.into())]));
        }
    }
}

#[test]
fn a_successful_start_and_its_close_write_as_before() {
    let (disabled, unlocked) = (HbmOutcome::Disabled as u32, HbmOutcome::Unlocked as u32);
    for inherited in [false, true] {
        let open = Open { goes_on: true, precharged: true, inherited, ..FAILED };
        assert_eq!(run(open), (vec![(HBMPLL_COEFF_MC, STOCK)], false, vec![(disabled, 0)]));
        let open = Open { goes_on: true, precharged: true, inherited, requested: 78, ..FAILED };
        let writes = vec![(HBMPLL_COEFF_MC, RAISED), (HBMPLL_COEFF_MC, STOCK)];
        assert_eq!(run(open), (writes, false, vec![(unlocked, 78)]));
    }
}

mod bar1_bringup { #[derive(Debug, PartialEq, Eq)] pub enum RuntimeHoldError { Startup(i32) } }

fn failed_restore() -> LockedGpuRegisters {
    failed_restore_at(78)
}
fn failed_restore_at(ndiv: u8) -> LockedGpuRegisters {
    REQUESTED.set(ndiv);
    UNKNOWN.set(false);
    LOGS.take();
    let mut r = LockedGpuRegisters::with_stock_clock();
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
    let raised = HbmCoeff(STOCK).with_ndiv(ndiv).0;
    assert_eq!(r.writes, [(HBMPLL_COEFF_MC, raised)]);
    r.gpu.boot0 = 0xbadf_1100; runtime_hbm_teardown(&mut r, &mut s);
    assert!(UNKNOWN.get() && r.gpu.coeff[0] == raised);
    r.writes.clear();
    r
}

#[test]
fn retained_clock_recovers_waits_and_keeps_baseline() {
    let w = |c| (HBMPLL_COEFF_MC, c);
    // Zero request on a healthy reopen restores factory baseline and clears retained state.
    let mut r = failed_restore(); (r.gpu.boot0, _) = (BOOT0_GV100, REQUESTED.set(0));
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
    assert_eq!((s.baseline, r.retained, r.writes.as_slice()), (Some(HbmCoeff(STOCK)), None, &[w(STOCK)][..]));
    runtime_hbm_teardown(&mut r, &mut s); assert!(!UNKNOWN.get() && r.gpu.coeff[0] == STOCK);
    // Failed canary recovery keeps saved clock; once healthy, 82 restores STOCK first.
    let mut r = failed_restore(); REQUESTED.set(82);
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
    assert!(s.write_inhibited() && !s.is_clock_verified(true) && r.writes.is_empty());
    runtime_hbm_teardown(&mut r, &mut s); assert_eq!(r.retained, Some(HbmCoeff(STOCK)));
    r.gpu.boot0 = BOOT0_GV100;
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
    assert_eq!(r.writes, [w(STOCK), w(HbmCoeff(STOCK).with_ndiv(82).0)]);
    runtime_hbm_teardown(&mut r, &mut s); assert!(!UNKNOWN.get() && r.gpu.coeff[0] == STOCK);
    // Unconfirmed precharge and failed fan starts make zero writes and keep retained + unknown
    // until a later confirmed start restores STOCK first.
    let mut r = failed_restore(); (r.gpu.boot0, _) = (BOOT0_GV100, REQUESTED.set(0));
    for goes_on in [true, false] {
        let (mut s, _) = runtime_hbm_startup(&mut r, goes_on, false);
        assert!(!hbm_work_allowed(&s, &r, &mut Ok(())));
        runtime_hbm_teardown(&mut r, &mut s);
        assert!(r.writes.is_empty() && r.retained == Some(HbmCoeff(STOCK)) && UNKNOWN.get());
    }
    REQUESTED.set(72);
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
    assert_eq!(r.writes, [w(STOCK), w(HbmCoeff(STOCK).with_ndiv(72).0)]);
    runtime_hbm_teardown(&mut r, &mut s);
    assert_eq!((r.retained, UNKNOWN.get(), r.gpu.coeff[0]), (None, false, STOCK));
    // Failed lock on startup retry refuses work (-5) and keeps saved clock across teardown.
    let mut r = failed_restore(); (r.gpu.boot0, r.lose_lock_on_write) = (BOOT0_GV100, true); REQUESTED.set(82);
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true); let mut res = Ok(());
    assert!(!hbm_work_allowed(&s, &r, &mut res) && res == Err(bar1_bringup::RuntimeHoldError::Startup(-5)) && r.writes == [w(STOCK)]);
    runtime_hbm_teardown(&mut r, &mut s);
    assert_eq!((r.writes.as_slice(), r.retained, UNKNOWN.get()), (&[w(STOCK), w(STOCK)][..], Some(HbmCoeff(STOCK)), true));
}

#[test]
fn unverified_clock_and_reopen_refuse_work_but_survey_refusal_allows_it() {
    (REQUESTED.set(78), UNKNOWN.set(false));
    let mut r = LockedGpuRegisters::with_stock_clock(); r.gpu.cfg[3] = 0;
    let (s, _) = runtime_hbm_startup(&mut r, true, true);
    assert!(r.writes.is_empty() && hbm_work_allowed(&s, &r, &mut Ok(())));
    let mut r = LockedGpuRegisters::with_stock_clock(); r.lose_lock_on_write = true;
    let (mut s, _) = runtime_hbm_startup(&mut r, true, true); let mut res = Ok(());
    assert!(r.writes == [(HBMPLL_COEFF_MC, RAISED), (HBMPLL_COEFF_MC, STOCK)] && !hbm_work_allowed(&s, &r, &mut res) && res == Err(bar1_bringup::RuntimeHoldError::Startup(-5)));
    runtime_hbm_teardown(&mut r, &mut s); assert!(UNKNOWN.get() && r.retained == Some(HbmCoeff(STOCK)));
    assert!(!hbm_work_allowed(&runtime_hbm_startup(&mut r, true, false).0, &r, &mut Ok(())));
    r.retained = None;
    assert!(!hbm_work_allowed(&runtime_hbm_startup(&mut r, true, true).0, &r, &mut Ok(())));
    UNKNOWN.set(false);
}

#[test]
fn after_a_verified_restore_only_a_new_failed_clock_change_refuses_work() {
    let f: [(u8, fn(&mut LockedGpuRegisters), bool, bool); 5] = [
        (0, |r| r.gpu.boot0 = 0xbadf_1100, true, false), (78, |r| r.gpu.boot0 = 0xbadf_1100, true, false),
        (0, |r| r.gpu.fbio_fuse = 0xbadf_1100, true, true), (78, |r| r.gpu.fbio_fuse = 0xbadf_1100, true, true),
        (78, |r| r.lose_lock_on_write = true, false, false),
    ];
    for (req, fault, ok, restored) in f {
        let mut r = failed_restore(); (r.gpu.boot0, r.after_restore) = (BOOT0_GV100, Some(fault)); REQUESTED.set(req);
        let (mut s, _) = runtime_hbm_startup(&mut r, true, true);
        assert!(r.after_restore.is_none() && r.writes[0] == (HBMPLL_COEFF_MC, STOCK));
        assert_eq!((r.writes.len(), hbm_work_allowed(&s, &r, &mut Ok(()))), (if ok { 1 } else { 3 }, ok));
        runtime_hbm_teardown(&mut r, &mut s);
        assert_eq!((UNKNOWN.get(), r.retained), (!restored, (!restored).then_some(HbmCoeff(STOCK))));
    }
}

#[test]
fn a_dead_active_fan_refuses_work_even_with_a_verified_hbm_clock() {
    REQUESTED.set(0);
    UNKNOWN.set(false);
    let mut regs = LockedGpuRegisters::with_stock_clock();
    let (session, _) = runtime_hbm_startup(&mut regs, true, true);
    let mut ok = Ok(());
    assert!(hbm_work_allowed_with_fan(&session, &regs, true, &mut ok));
    assert_eq!(ok, Ok(()));
    assert!(!hbm_work_allowed_with_fan(&session, &regs, false, &mut ok));
    assert_eq!(ok, Err(bar1_bringup::RuntimeHoldError::Startup(-5)));
    let mut prior = Err(bar1_bringup::RuntimeHoldError::Startup(-12));
    assert!(!hbm_work_allowed_with_fan(&session, &regs, false, &mut prior));
    assert_eq!(prior, Err(bar1_bringup::RuntimeHoldError::Startup(-12)));
}

#[test]
fn backoff_after_failed_close_respects_retained_and_surveyed_clocks() {
    use HbmBackoffReason::{EccDbe, EccSbe};
    for (device_id, retained) in [(Some(0x1db6), Some(65)), (Some(0x1df6), Some(82)),
                                  (Some(0x1db6), None), (None, None), (Some(0x1df6), None)] {
        for requested in [0, 82] {
            for (reason, legacy_khz) in [(EccDbe, 877_500), (EccSbe, 904_500)] {
                if retained.is_some() && reason != EccDbe { continue; }
                let factory = retained.map(|ndiv| HbmCoeff(STOCK).with_ndiv(ndiv));
                let mut regs = failed_restore_at(if retained == Some(82) { 78 } else { 82 });
                // Model a saved V100S clock or a rebind without a saved record.
                if retained != Some(65) {
                    regs.retained = factory;
                }
                regs.device_id = device_id;
                regs.gpu.boot0 = BOOT0_GV100;
                REQUESTED.set(requested);
                let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
                let mut step = HbmDeferredStep::new();
                if let Some(factory) = factory {
                    let writes = regs.writes.len();
                    step.record_instability(&mut session, reason.bit());
                    assert_eq!(step.needs_active_quiesce(&session), retained == Some(65) && requested == 82);
                    step.poll_and_apply(&mut session, &mut regs, true, |_| {});
                    let expected_khz = if retained == Some(82) { 1_107_000 } else { 877_500 };
                    assert_eq!((session.current_khz, regs.gpu.coeff[0]), (expected_khz, factory.0));
                    if retained == Some(82) { assert_eq!(regs.writes.len(), writes); }
                    continue;
                }
                assert_eq!(session.current_khz, 1_107_000);
                assert!(hbm_work_allowed(&session, &regs, &mut Ok(())));
                for _ in 0..4 {
                    step.record_instability(&mut session, reason.bit());
                    for _ in 0..MAX_SBE_DEFER_TICKS { step.observe_busy_tick(); }
                    step.poll_and_apply(&mut session, &mut regs, true, |_| {});
                }
                if device_id == Some(0x1df6) {
                    assert_eq!(session.current_khz, 1_107_000);
                } else {
                    assert_eq!(session.current_khz, legacy_khz, "{device_id:?}, {requested}, {reason:?}");
                    // On a known 877.5 MHz board `0` goes to the factory clock, not back to the
                    // stranded raise, and the teardown leaves that clock too. Without a device ID
                    // the surveyed clock is kept (stock divergence SD-5492).
                    let known = device_id.and_then(known_factory_ndiv).is_some();
                    let (khz, coeff) = if known { (877_500, STOCK) } else { (1_107_000, HbmCoeff(STOCK).with_ndiv(82).0) };
                    step.record_user_write(0, &mut session);
                    step.poll_and_apply(&mut session, &mut regs, true, |_| {});
                    assert_eq!(session.current_khz, khz);
                    runtime_hbm_teardown(&mut regs, &mut session);
                    assert_eq!((regs.gpu.coeff[0], UNKNOWN.get()), (coeff, false));
                }
            }
        }
    }
}

#[test]
fn the_start_does_not_raise_the_hbm_clock_without_a_backoff_slot() {
    SLOT_FREE.set(false);
    REQUESTED.set(78);
    let mut regs = LockedGpuRegisters::with_stock_clock();
    let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
    assert!(regs.writes.is_empty());
    assert_eq!(session.backoff.active_ndiv, 65);
    assert!(!session.write_inhibited());
    runtime_hbm_teardown(&mut regs, &mut session);
    assert!(regs.writes.is_empty());
    SLOT_FREE.set(true);
    let (session, _) = runtime_hbm_startup(&mut regs, true, true);
    assert_eq!(regs.writes, [(HBMPLL_COEFF_MC, RAISED)]);
    assert_eq!(session.backoff.active_ndiv, 78);
}

/// A raise found at a start that asked for none and holds no slot (an earlier load's restore
/// failed and its module was unloaded) is capped to the factory clock, and the start reserves a
/// slot so the teardown restores it (stock divergence SD-5492).
#[test]
fn a_stranded_raise_reserves_a_slot_so_the_teardown_restores_the_factory_clock() {
    let stranded = HbmCoeff(STOCK).with_ndiv(78).0;
    SLOT_OWNERSHIP.set(true);
    // With a free slot the start takes it, and only that lets the teardown write. With none
    // free nothing is written and the raise stays (the log of the start says where it is).
    for (free, after) in [(true, STOCK), (false, stranded)] {
        (SLOT_FREE.set(free), SLOT_HELD.set(false), SLOT_REQUESTS.set(0));
        REQUESTED.set(0);
        UNKNOWN.set(false);
        let mut regs = LockedGpuRegisters::with_stock_clock();
        regs.gpu.coeff = [stranded; FBPA_COUNT];
        let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
        assert_eq!((SLOT_REQUESTS.get(), SLOT_HELD.get()), (1, free));
        assert!(regs.writes.is_empty());
        runtime_hbm_teardown(&mut regs, &mut session);
        assert_eq!((regs.gpu.coeff[0], UNKNOWN.get()), (after, false), "{free}");
        assert_eq!(regs.writes.len(), usize::from(free));
    }
    (SLOT_OWNERSHIP.set(false), SLOT_HELD.set(false), SLOT_FREE.set(true));
}

#[test]
fn a_retained_clock_needs_admission_and_a_slot_before_any_restore() {
    for requested in [0, 82] {
        for (goes_on, precharged, slot, reservations, admitted) in [
            (true, false, true, 0, false),
            (false, true, true, 0, false),
            (true, true, false, 1, false),
            (true, true, true, 1, true),
        ] {
            SLOT_FREE.set(true);
            let mut regs = failed_restore();
            regs.gpu.boot0 = BOOT0_GV100;
            REQUESTED.set(requested);
            SLOT_FREE.set(slot);
            SLOT_REQUESTS.set(0);
            let (mut session, _) = runtime_hbm_startup(&mut regs, goes_on, precharged);
            let mut result = Ok(());
            assert_eq!(hbm_work_allowed(&session, &regs, &mut result), admitted);
            if admitted {
                assert_eq!(regs.writes.first(), Some(&(HBMPLL_COEFF_MC, STOCK)));
                assert_eq!(regs.retained, None);
            }
            runtime_hbm_teardown(&mut regs, &mut session);
            assert_eq!(SLOT_REQUESTS.get(), reservations, "{goes_on} {precharged} {slot} {requested}");
            if admitted {
                assert_eq!((regs.retained, regs.gpu.coeff[0], UNKNOWN.get()), (None, STOCK, false));
            } else {
                assert!(regs.writes.is_empty(), "{goes_on} {precharged} {slot} {requested}");
                assert_eq!((regs.retained, regs.gpu.coeff[0], UNKNOWN.get()), (Some(HbmCoeff(STOCK)), RAISED, true));
            }
        }
    }
}

/// With DRAM ECC off (`0x9a050c` bit 0 clear, or the read fails) the start writes no raise and
/// says why; the saved clock of an earlier failed close is still restored (stock divergence SD-5492).
#[test]
fn without_dram_ecc_the_start_makes_no_raise_but_restores_a_saved_clock() {
    let ecc_off = HbmOutcome::EccOff as u32;
    for ecc_control in [0, u32::MAX] {
        for requested in [0, 82] {
            REQUESTED.set(requested);
            UNKNOWN.set(false);
            LOGS.take();
            let mut regs = LockedGpuRegisters::with_stock_clock();
            regs.gpu.ecc_control = ecc_control;
            let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
            assert!(session.raises_refused() && regs.writes.is_empty());
            assert_eq!(LOGS.take(), [(ecc_off, u32::from(requested))]);
            runtime_hbm_teardown(&mut regs, &mut session);
            assert_eq!((regs.gpu.coeff[0], UNKNOWN.get()), (STOCK, false));
            assert!(regs.writes.iter().all(|&(_, value)| value == STOCK));
        }
        let mut regs = failed_restore();
        (regs.gpu.boot0, regs.gpu.ecc_control) = (BOOT0_GV100, ecc_control);
        REQUESTED.set(82);
        let (mut session, _) = runtime_hbm_startup(&mut regs, true, true);
        assert_eq!((regs.writes.as_slice(), regs.retained), (&[(HBMPLL_COEFF_MC, STOCK)][..], None));
        runtime_hbm_teardown(&mut regs, &mut session);
        assert_eq!((regs.gpu.coeff[0], UNKNOWN.get()), (STOCK, false));
    }
}
