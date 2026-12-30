// Host bridge for test_runtime_owner_trace.py. Only the park loop and result
// propagation are extracted from src/nvidia/kernel/*.rs.
use crate as bar1_bringup;
// Only the unsigned status payload is passed through compose_runtime_hold_result.
type NvStatus = u32;
type Pci = *mut core::ffi::c_void;

// SAFETY: The signatures match the synchronous C fixture and its worker excerpt.
unsafe extern "C" {
    fn run_cases();
    fn nv_rs_runtime_park_wait(pci: Pci) -> i32;
    fn nv_rs_hwmon_publish_gv100_thermal_limits(pci: Pci, max_mc: i32, crit_mc: i32, thermal1_sets_max: bool);
    fn nv_rs_runtime_gr_reset_complete(pci: Pci, status: i32);
    fn nv_rs_runtime_hshub_get_args(pci: Pci, cfg: *mut u32);
    fn nv_rs_runtime_hshub_complete(pci: Pci, status: i32);
    fn record(pci: Pci, event: u8);
}

fn event(pci: Pci, tag: u8) {
    // SAFETY: record only compares the opaque token and appends a bounded tag.
    unsafe { record(pci, tag) }
}

mod rmapi_engine {
    pub fn notify_gr_reset_complete(pci: super::Pci) {
        super::event(pci, b'N');
    }
}

struct Io {
    registers: Pci,
}

struct Limits {
    max_mc: i32,
    crit_mc: i32,
    thermal1_sets_max: bool,
}

fn outcome<T: Default + Eq>(status: T) -> Result<(), T> {
    if status == T::default() {
        Ok(())
    } else {
        Err(status)
    }
}

// SAFETY: the C fixture calls synchronously with a live token for the entire dispatch.
#[unsafe(no_mangle)]
unsafe extern "C" fn mock_hold(
    pci: Pci,
    activate: i32,
    cleanup: i32,
    slots: NvStatus,
    teardown: i32,
    incomplete: bool,
    fail_gr: bool,
    fail_hshub: bool,
) -> i32 {
    let io = Io { registers: pci };
    let on_tick = |p| event(p, b'T');
    let on_gr_reset = |p| {
        event(p, b'G');
        !fail_gr
    };
    let on_hshub_update = |p, a, b, c, d| {
        assert_eq!([a, b, c, d], [1, 2, 3, 4]);
        event(p, b'H');
        !fail_hshub
    };
    let startup = outcome(activate).map(|()| Some(Limits {
        max_mc: 88_031, crit_mc: 90_062, thermal1_sets_max: true,
    }));
    // SAFETY: callbacks use the same live token. get_args writes exactly four u32s.
    // DISPATCH
    event(pci, b'D');
    let hold = compose_runtime_hold_result(
        startup,
        outcome(cleanup),
        outcome(slots),
        7,
        cleanup == 0,
        |e| {
            assert_eq!(e, cleanup);
            event(pci, b'C');
        },
        |e| {
            assert_eq!(e, slots);
            event(pci, b'S');
        },
    );
    let (result, retirement) = level_status(
        if incomplete {
            STEPS_ALL & !1
        } else {
            STEPS_ALL
        },
        hold,
    );
    if let Some(r) = retirement {
        assert_eq!((r.slot, r.startup, r.engine_retired), (7, startup, cleanup == 0));
        assert_eq!(r.error, if cleanup != 0 { cleanup } else { -5 });
        assert_eq!(result, r.startup.and(Err(r.error)));
        event(pci, b'Q');
    }
    let stage = finish_stage_teardown(retirement, || {
        event(pci, b'F');
        outcome(teardown)
    });
    if retirement.is_some() {
        assert_eq!(stage, result);
    } else {
        assert_eq!(stage, outcome(teardown));
    }
    stage.and(result).err().unwrap_or(0)
}

fn main() {
    // SAFETY: run_cases owns all mock state and makes no asynchronous calls.
    unsafe { run_cases() }
}
