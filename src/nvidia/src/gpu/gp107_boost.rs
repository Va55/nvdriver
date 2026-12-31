//! GP107 CUDA acquire, clear and Subdevice teardown for PERF_BOOST.
//!
//! NVIDIA 580.178.04 `_nv058095rm` selects one of two CUDA slots. Its
//! `_nv057380rm` tail updates the Subdevice's held references, and the
//! `_nv000124rm` clear and destructor path releases them. The final release
//! of a permanent request leaves one countdown tick (`_nv050336rm`).
//! The timer reports each live slot's target before it decrements its count
//! (`_nv050332rm`).
//!
//! This standalone API awaits runtime integration. The RM Subdevice handler
//! currently validates PERF_BOOST requests. A future caller must serialize
//! `State::control` with its board policy.

use core::sync::atomic::{AtomicU64, Ordering};
use nv_rs_abi::NvStatus;

static NEXT_STATE_ID: AtomicU64 = AtomicU64::new(1);

pub const ACQUIRE_CUDA: u32 = 0x12;
pub const CLEAR_CUDA: u32 = 0x10;
pub const PERMANENT: u32 = u32::MAX;
/// NV_ERR_RESET_REQUIRED: the runtime retains an unverified operating point.
pub const RESET_REQUIRED: NvStatus = NvStatus(0x62);

/// Status of a failed acquire once its rollback has been attempted: the acquire's own
/// error when the rollback finished, `RESET_REQUIRED` when it did not (the `Policy`
/// contract: an unfinished rollback is never reported as an ordinary rejection).
pub fn failed_acquire_status(error: NvStatus, rollback: Result<(), NvStatus>) -> NvStatus {
    match rollback {
        Ok(()) => error,
        Err(_) => RESET_REQUIRED,
    }
}

/// Applies one restore result to the rollback retry count.
///
/// A finished restore spends the count back to zero so a later transient failure
/// can retry. A failed restore leaves the count the caller already recorded.
pub fn settle_retry_budget(result: Result<(), NvStatus>, retries: &mut u8) -> Result<(), NvStatus> {
    if result.is_ok() {
        *retries = 0;
    }
    result
}

const CUDA_LIMIT: u32 = 0x13;
const MAX_FINITE_SECONDS: u32 = 3600;
const REFERENCE_ERROR: NvStatus = NvStatus(0xffff);

#[derive(Debug)]
pub struct Admission {
    /// Perf+0x8aa28 in NVIDIA's driver. A value other than 0x13 selects CUDA slot 1.
    pub cuda_selector: u32,
    /// Maximum state index in the installed board policy (Perf+0x380/+0x190).
    pub highest_target: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Demand {
    /// The live CUDA slots' highest requested target at this timer tick.
    /// The real policy also accounts for its other active constraints.
    pub highest_target: Option<u32>,
    pub slot_zero_active: bool,
}

/// Failure reported by [`Policy::update_demand`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DemandError {
    /// Boost demand was refused while the clocks are at the verified baseline
    /// (for example, after a GP102 thermal hard latch restored the baseline).
    /// The tick still expires non-permanent countdowns so released demand does
    /// not re-request on every later tick.
    SuppressedAtBaseline(NvStatus),
    /// The operating point is unverified or could not be updated; the tick
    /// retains pending countdowns so a later tick can retry.
    Unverified(NvStatus),
}

impl DemandError {
    pub const fn status(self) -> NvStatus {
        match self {
            Self::SuppressedAtBaseline(status) | Self::Unverified(status) => status,
        }
    }
}

/// Classifies a raise rejection caused by a latch: a thermal hard latch whose
/// restore left the clocks at the verified baseline suppresses demand without
/// leaving the operating point unverified; any other latch rejection retains
/// pending release countdowns.
pub const fn latched_demand_error(
    status: NvStatus,
    thermal_latched: bool,
    at_baseline: bool,
) -> DemandError {
    if thermal_latched && at_baseline {
        DemandError::SuppressedAtBaseline(status)
    } else {
        DemandError::Unverified(status)
    }
}

/// The real board policy and its transition or timer integration.
///
/// Provider errors leave this module's references unchanged. Implementations
/// must reject unsupported policy or unavailable admission before partial side
/// effects, or undo such effects before returning an ordinary rejection. If
/// rollback cannot finish, return RESET_REQUIRED and retain the saved point
/// in the runtime until recovery or retirement. No client owns that recovery.
pub trait Policy {
    /// Read the current policy under the owner's serialization. This scope
    /// requires the CUDA limit group selected by reason 0x13 in NVIDIA's driver.
    /// Reject an unavailable, busy or different policy with its own status.
    fn admit_cuda(&mut self) -> Result<Admission, NvStatus>;

    /// Set the board limit reason 0x13 to this target and request the normal
    /// transition pass. Only return success once the update has been accepted.
    fn acquire_cuda(&mut self, target: u32) -> Result<(), NvStatus>;

    /// Accept the demand reported by the countdown tick modeled on NVIDIA's driver.
    fn update_demand(&mut self, demand: Demand) -> Result<(), DemandError>;
}

#[derive(Debug, Default)]
pub struct Owner {
    state_id: u64,
    slot: Option<usize>,
    references: u32,
}

impl Owner {
    pub fn is_empty(&self) -> bool {
        self.references == 0
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Slot {
    references: u32,
    target: u32,
    countdown: u32,
    permanent: bool,
}

#[derive(Debug)]
pub struct State {
    id: u64,
    slots: [Slot; 2],
}

impl Default for State {
    fn default() -> Self {
        Self {
            id: NEXT_STATE_ID.fetch_add(1, Ordering::Relaxed),
            slots: [Slot::default(); 2],
        }
    }
}

impl State {
    /// Support permanent CUDA acquire (0x12, u32::MAX) and CUDA clear (0x10, 0).
    /// The other two operation codes with the same CUDA bits and overlong
    /// finite durations return the same invalid-argument error as NVIDIA's driver. Finite
    /// successes, the forced-slot and asynchronous encodings, high flag bits,
    /// nonzero clear duration, and non-CUDA clients remain outside this API.
    pub fn control<P: Policy>(
        &mut self,
        owner: &mut Owner,
        policy: &mut P,
        flags: u32,
        duration: u32,
    ) -> Result<(), NvStatus> {
        match (flags, duration) {
            (ACQUIRE_CUDA, PERMANENT) => self.acquire(owner, policy),
            (CLEAR_CUDA, 0) => self.release(owner, 1),
            (ACQUIRE_CUDA, value) if value > MAX_FINITE_SECONDS => Err(NvStatus::INVALID_ARGUMENT),
            (0x11, _) | (0x13, _) => Err(NvStatus::INVALID_ARGUMENT),
            // stock divergence SD-3845b: finite 1..=3600 s CUDA boost acquisitions intentionally return
            // NOT_SUPPORTED until finite boost countdown timers are implemented.
            _ => Err(NvStatus::NOT_SUPPORTED),
        }
    }

    fn acquire<P: Policy>(&mut self, owner: &mut Owner, policy: &mut P) -> Result<(), NvStatus> {
        let Admission {
            cuda_selector,
            highest_target,
        } = policy.admit_cuda()?;
        let index = usize::from(cuda_selector != CUDA_LIMIT);
        if owner
            .slot
            .is_some_and(|slot| slot != index || owner.state_id != self.id)
        {
            return Err(REFERENCE_ERROR);
        }
        let owner_count = owner.references.checked_add(1).ok_or(REFERENCE_ERROR)?;
        let other = self.slots[1 - index];
        let effective_target = if other.countdown != 0 {
            other.target.max(highest_target)
        } else {
            highest_target
        };
        let slot = &mut self.slots[index];
        if (slot.references > 0 || slot.countdown != 0) && slot.target != highest_target {
            return Err(REFERENCE_ERROR);
        }
        let slot_count = slot.references.checked_add(1).ok_or(REFERENCE_ERROR)?;
        policy.acquire_cuda(effective_target)?;
        *slot = Slot {
            references: slot_count,
            target: highest_target,
            countdown: PERMANENT,
            permanent: true,
        };
        owner.state_id = self.id;
        owner.slot = Some(index);
        owner.references = owner_count;
        Ok(())
    }

    fn release(&mut self, owner: &mut Owner, count: u32) -> Result<(), NvStatus> {
        let Some(index) = owner.slot else {
            return Ok(());
        };
        if owner.state_id != self.id {
            return Err(REFERENCE_ERROR);
        }
        let slot = &mut self.slots[index];
        let owner_count = owner.references.checked_sub(count).ok_or(REFERENCE_ERROR)?;
        let slot_count = slot.references.checked_sub(count).ok_or(REFERENCE_ERROR)?;
        owner.references = owner_count;
        slot.references = slot_count;
        if owner_count == 0 {
            owner.state_id = 0;
            owner.slot = None;
        }
        if slot_count == 0 {
            if slot.permanent {
                slot.countdown = 1;
                slot.permanent = false;
            } else {
                *slot = Slot::default();
            }
        }
        Ok(())
    }

    /// Release exactly the references held by the closing Subdevice.
    pub fn destroy(&mut self, owner: &mut Owner) -> Result<(), NvStatus> {
        if owner.references != 0 {
            self.release(owner, owner.references)?;
        }
        owner.state_id = 0;
        owner.slot = None;
        Ok(())
    }

    pub fn tick<P: Policy>(&mut self, policy: &mut P) -> Result<Demand, NvStatus> {
        let highest_target = self
            .slots
            .iter()
            .filter(|slot| slot.countdown != 0)
            .map(|slot| slot.target)
            .max();
        let demand = Demand {
            highest_target,
            slot_zero_active: self.slots[0].countdown != 0,
        };
        let result = policy.update_demand(demand);
        if matches!(result, Ok(()) | Err(DemandError::SuppressedAtBaseline(_))) {
            for slot in &mut self.slots {
                if !slot.permanent {
                    slot.countdown = slot.countdown.saturating_sub(1);
                }
            }
        }
        match result {
            Ok(()) => Ok(demand),
            Err(error) => Err(error.status()),
        }
    }
}

/// Status of one clock-service call.
///
/// Success maps to zero and failure preserves the request's status code.
pub fn clock_service_status(result: Result<(), NvStatus>) -> u32 {
    result.err().map_or(0, |status| status.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Model {
        admission: u32,
        target: u32,
        admitted: bool,
        block: Option<NvStatus>,
        applied: Option<u32>,
        fail_acquire: bool,
        demand: Option<Demand>,
        fail_update: Option<DemandError>,
        fail_raise: Option<DemandError>,
        raise_requests: u32,
    }

    impl Default for Model {
        fn default() -> Self {
            Self {
                admission: CUDA_LIMIT,
                target: 4,
                admitted: false,
                block: None,
                applied: None,
                fail_acquire: false,
                demand: None,
                fail_update: None,
                fail_raise: None,
                raise_requests: 0,
            }
        }
    }

    impl Policy for Model {
        fn admit_cuda(&mut self) -> Result<Admission, NvStatus> {
            if let Some(status) = self.block {
                return Err(status);
            }
            self.admitted = true;
            Ok(Admission {
                cuda_selector: self.admission,
                highest_target: self.target,
            })
        }

        fn acquire_cuda(&mut self, target: u32) -> Result<(), NvStatus> {
            assert!(self.admitted);
            if self.fail_acquire {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.applied = Some(target);
            Ok(())
        }

        fn update_demand(&mut self, demand: Demand) -> Result<(), DemandError> {
            if let Some(error) = self.fail_update {
                return Err(error);
            }
            if demand.highest_target.is_some() {
                self.raise_requests += 1;
                if let Some(error) = self.fail_raise {
                    return Err(error);
                }
            }
            self.demand = Some(demand);
            Ok(())
        }
    }

    #[test]
    fn failed_acquire_reports_reset_required_only_for_an_unfinished_rollback() {
        let error = NvStatus(0x65);
        assert_eq!(failed_acquire_status(error, Ok(())), error);
        assert_eq!(
            failed_acquire_status(error, Err(NvStatus(0x40))),
            RESET_REQUIRED
        );
    }

    /// Two failed restores, then success on retry 2 (`LIVE_ROLLBACK_RETRIES` in
    /// `ClockHardware`). `retry_rollback` increments before each retry;
    /// `settle_retry_budget` is what `restore` applies on both chip paths.
    #[test]
    fn gp102_restore_success_on_retry_two_clears_rollback_budget() {
        let mut retries = 0u8;
        let failed = Err(NvStatus(0x40));
        assert!(settle_retry_budget(failed, &mut retries).is_err());
        assert_eq!(retries, 0);

        retries += 1;
        assert!(settle_retry_budget(failed, &mut retries).is_err());
        assert_eq!(retries, 1);

        retries += 1;
        assert_eq!(retries, 2);
        assert!(settle_retry_budget(Ok(()), &mut retries).is_ok());
        assert_eq!(retries, 0);
        let transport_failed = false;
        assert!(!transport_failed && retries < 2);
    }

    #[test]
    fn stock_acquire_clear_and_final_tick() {
        let mut state = State::default();
        let mut subdevice = Owner::default();
        let mut policy = Model::default();

        state
            .control(&mut subdevice, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(policy.applied, Some(4));
        assert_eq!(state.slots[0].countdown, PERMANENT);
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));
        state
            .control(&mut subdevice, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert!(!state.slots[0].permanent);
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);
        assert_eq!(
            state.control(&mut subdevice, &mut policy, CLEAR_CUDA, 0),
            Ok(())
        );
    }

    #[test]
    fn repeated_acquire_and_two_subdevices_keep_independent_references() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        for owner in [&mut first, &mut second] {
            state
                .control(owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
                .unwrap();
        }
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state.slots[0].references, 3);
        state.destroy(&mut first).unwrap();
        assert!(state.slots[0].permanent);
        assert_eq!(state.slots[0].references, 1);
        state.destroy(&mut second).unwrap();
        assert_eq!(state.slots[0].references, 0);
        assert_eq!(state.slots[0].countdown, 1);
    }

    #[test]
    fn cuda_slots_aggregate_and_a_live_subdevice_cannot_switch_slots() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        policy.admission = 0x0d;
        policy.target = 6;
        assert_eq!(
            state.control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(REFERENCE_ERROR)
        );
        state
            .control(&mut second, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        let demand = state.tick(&mut policy).unwrap();
        assert_eq!(demand.highest_target, Some(6));
        assert!(demand.slot_zero_active);
        assert_eq!(state.slots[0].references, 1);
        assert_eq!(state.slots[1].references, 1);
    }

    #[test]
    fn excess_clear_does_not_consume_another_subdevice_reference() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model::default();
        for owner in [&mut first, &mut second] {
            state
                .control(owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
                .unwrap();
        }
        state
            .control(&mut first, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(
            state.control(&mut first, &mut policy, CLEAR_CUDA, 0),
            Ok(())
        );
        assert_eq!(state.slots[0].references, 1);
        assert!(state.slots[0].permanent);
        policy.admission = 0x0d;
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(first.slot, Some(1));
        assert_eq!(state.slots[0].references, 1);
    }

    #[test]
    fn invalid_and_unadmitted_requests_do_not_establish_a_reference() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model {
            block: Some(NvStatus::STATE_IN_USE),
            ..Model::default()
        };
        for (flags, duration, expected) in [
            (0x11, 0, NvStatus::INVALID_ARGUMENT),
            (0x13, 0, NvStatus::INVALID_ARGUMENT),
            (ACQUIRE_CUDA, 3601, NvStatus::INVALID_ARGUMENT),
            (ACQUIRE_CUDA, 3600, NvStatus::NOT_SUPPORTED),
            (ACQUIRE_CUDA, PERMANENT, NvStatus::STATE_IN_USE),
        ] {
            assert_eq!(
                state.control(&mut owner, &mut policy, flags, duration),
                Err(expected)
            );
        }
        assert_eq!(state.slots, [Slot::default(); 2]);
        assert!(owner.slot.is_none());
        assert_eq!(policy.applied, None);
        policy.block = None;
        policy.fail_acquire = true;
        assert_eq!(
            state.control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(state.slots, [Slot::default(); 2]);
        assert!(owner.slot.is_none());
    }

    #[test]
    fn failed_timer_publication_retains_the_pending_release_tick() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state.destroy(&mut owner).unwrap();
        policy.fail_update = Some(DemandError::Unverified(NvStatus::NOT_SUPPORTED));
        assert_eq!(state.tick(&mut policy), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(state.slots[0].countdown, 1);
        policy.fail_update = None;
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);
    }

    #[test]
    fn clock_service_status_preserves_acquire_errors_and_maps_success_to_zero() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model {
            fail_acquire: true,
            ..Model::default()
        };
        let result = state.control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT);
        assert_eq!(clock_service_status(result), NvStatus::NOT_SUPPORTED.0);
        assert!(owner.is_empty());
        assert_eq!(policy.applied, None);

        policy.fail_acquire = false;
        let result = state.control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT);
        assert_eq!(clock_service_status(result), 0);
        assert_eq!(policy.applied, Some(4));
    }

    #[test]
    fn latched_demand_error_distinguishes_verified_baseline_from_unverified() {
        let invalid_state = NvStatus(0x40);
        assert_eq!(
            latched_demand_error(invalid_state, true, true),
            DemandError::SuppressedAtBaseline(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, true, false),
            DemandError::Unverified(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, false, true),
            DemandError::Unverified(invalid_state)
        );
        assert_eq!(
            latched_demand_error(invalid_state, false, false),
            DemandError::Unverified(invalid_state)
        );
    }

    #[test]
    fn latched_rejection_at_baseline_consumes_release_countdown_and_stops_re_requesting() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state.destroy(&mut owner).unwrap();
        assert_eq!(state.slots[0].countdown, 1);

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, true));
        assert_eq!(state.tick(&mut policy), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 0);
        assert_eq!(policy.raise_requests, 1);

        let idle = Demand {
            highest_target: None,
            slot_zero_active: false,
        };
        assert_eq!(state.tick(&mut policy), Ok(idle));
        assert_eq!(state.tick(&mut policy), Ok(idle));
        assert_eq!(policy.raise_requests, 1);
    }

    #[test]
    fn unverified_latched_rejection_retains_release_countdown() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state
            .control(&mut owner, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.slots[0].countdown, 1);

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, false));
        assert_eq!(state.tick(&mut policy), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(state.tick(&mut policy), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 1);
        assert_eq!(policy.raise_requests, 2);
    }

    #[test]
    fn latched_rejection_at_baseline_keeps_permanent_slot_until_released() {
        let mut state = State::default();
        let mut owner = Owner::default();
        let mut policy = Model::default();
        let invalid_state = NvStatus(0x40);
        state
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();

        policy.fail_raise = Some(latched_demand_error(invalid_state, true, true));
        assert_eq!(state.tick(&mut policy), Err(invalid_state));
        assert!(state.slots[0].permanent);
        assert_eq!(state.slots[0].countdown, PERMANENT);

        state
            .control(&mut owner, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.tick(&mut policy), Err(invalid_state));
        assert_eq!(state.slots[0].countdown, 0);
        assert_eq!(policy.raise_requests, 2);
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);
        assert_eq!(policy.raise_requests, 2);
    }

    #[test]
    fn cross_state_release_and_destroy_are_rejected_without_corrupting_either_state() {
        let mut state_a = State::default();
        let mut state_b = State::default();
        let mut owner_a = Owner::default();
        let mut owner_b = Owner::default();
        let mut policy = Model::default();
        assert_eq!(
            state_a.control(&mut owner_a, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Ok(())
        );
        assert_eq!(
            state_b.control(&mut owner_b, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Ok(())
        );

        assert_eq!(
            state_b.control(&mut owner_a, &mut policy, CLEAR_CUDA, 0),
            Err(REFERENCE_ERROR)
        );
        assert_eq!(state_b.destroy(&mut owner_a), Err(REFERENCE_ERROR));
        assert!(!owner_a.is_empty());
        assert_eq!(state_b.tick(&mut policy).unwrap().highest_target, Some(4));

        assert_eq!(state_a.destroy(&mut owner_a), Ok(()));
        assert!(owner_a.is_empty());
        assert_eq!(state_b.destroy(&mut owner_b), Ok(()));
        assert!(owner_b.is_empty());
    }

    #[test]
    fn shared_slot_rejects_conflicting_target_and_survives_either_release_order() {
        for reverse_release in [false, true] {
            let mut state = State::default();
            let mut owner_a = Owner::default();
            let mut owner_b = Owner::default();
            let mut policy = Model::default();

            assert_eq!(
                state.control(&mut owner_a, &mut policy, ACQUIRE_CUDA, PERMANENT),
                Ok(())
            );
            policy.target = 5;
            assert_eq!(
                state.control(&mut owner_b, &mut policy, ACQUIRE_CUDA, PERMANENT),
                Err(REFERENCE_ERROR)
            );
            assert!(owner_b.is_empty());
            assert_eq!(state.slots[0].references, 1);
            assert_eq!(state.slots[0].target, 4);

            policy.target = 4;
            assert_eq!(
                state.control(&mut owner_b, &mut policy, ACQUIRE_CUDA, PERMANENT),
                Ok(())
            );
            assert_eq!(state.slots[0].references, 2);

            let (first, second) = if reverse_release {
                (&mut owner_b, &mut owner_a)
            } else {
                (&mut owner_a, &mut owner_b)
            };
            assert_eq!(state.control(first, &mut policy, CLEAR_CUDA, 0), Ok(()));
            assert!(first.is_empty());
            assert_eq!(state.slots[0].references, 1);
            assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));

            assert_eq!(state.control(second, &mut policy, CLEAR_CUDA, 0), Ok(()));
            assert!(second.is_empty());
            assert_eq!(state.slots[0].references, 0);
            assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));
            assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);
        }
    }

    #[test]
    fn acquiring_lower_target_slot_preserves_higher_outstanding_demand() {
        let mut state = State::default();
        let mut high_owner = Owner::default();
        let mut low_owner = Owner::default();
        let mut policy = Model {
            admission: 0x0d,
            target: 6,
            ..Model::default()
        };
        state
            .control(&mut high_owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(policy.applied, Some(6));

        policy.admission = CUDA_LIMIT;
        policy.target = 4;
        state
            .control(&mut low_owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(policy.applied, Some(6));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(6));
    }

    #[test]
    fn reacquiring_slot_during_release_countdown_preserves_pending_higher_target() {
        let mut state = State::default();
        let mut first = Owner::default();
        let mut second = Owner::default();
        let mut policy = Model {
            target: 6,
            ..Model::default()
        };
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state
            .control(&mut first, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.slots[0].references, 0);
        assert_eq!(state.slots[0].countdown, 1);

        policy.target = 4;
        assert_eq!(
            state.control(&mut second, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(REFERENCE_ERROR)
        );
        assert!(second.is_empty());
        assert_eq!(policy.applied, Some(6));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(6));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);

        // Reverse direction: a higher target (6) during a lower (4) slot's release countdown
        // is likewise rejected with REFERENCE_ERROR until the countdown drains.
        policy.target = 4;
        state
            .control(&mut first, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state
            .control(&mut first, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert_eq!(state.slots[0].references, 0);
        assert_eq!(state.slots[0].countdown, 1);
        policy.target = 6;
        assert_eq!(
            state.control(&mut second, &mut policy, ACQUIRE_CUDA, PERMANENT),
            Err(REFERENCE_ERROR)
        );
        assert!(second.is_empty());
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, Some(4));
        assert_eq!(state.tick(&mut policy).unwrap().highest_target, None);
        // Once drained, the new target is admitted cleanly.
        state
            .control(&mut second, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state.slots[0].target, 6);
    }

    #[test]
    fn destroy_multi_ref_shared_owner_rebinds_cleanly_on_fresh_state() {
        let mut state_a = State::default();
        let mut policy = Model::default();
        let mut owner = Owner::default();
        let mut other = Owner::default();
        state_a
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state_a
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        state_a
            .control(&mut other, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state_a.slots[0].references, 3);
        state_a.destroy(&mut owner).unwrap();
        assert!(owner.is_empty());
        assert_eq!(owner.state_id, 0);
        assert_eq!(state_a.slots[0].references, 1);

        let mut state_b = State::default();
        state_b
            .control(&mut owner, &mut policy, ACQUIRE_CUDA, PERMANENT)
            .unwrap();
        assert_eq!(state_b.slots[0].references, 1);
        state_b
            .control(&mut owner, &mut policy, CLEAR_CUDA, 0)
            .unwrap();
        assert!(owner.is_empty());
        assert_eq!(state_b.slots[0].references, 0);
    }
}
