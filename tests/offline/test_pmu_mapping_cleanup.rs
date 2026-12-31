use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{level_guard, pmu_irq_service, pmu_unload};
use std::ptr::NonNull;

const NOTE_DMA_KEPT: u32 = 1;
const NOTE_CLEANUP: u32 = 2;

struct Notes;
impl Notes {
    fn note(&self, _: u32, _: u32) {}
}

struct Space {
    mapped: u32,
    descriptors_live: bool,
}

impl Space {
    fn in_use(&self) -> bool {
        self.mapped != 0
    }

    fn release(&mut self) -> Result<(), ()> {
        if self.in_use() {
            return Err(());
        }
        self.descriptors_live = false;
        Ok(())
    }
}

struct Persist {
    space: Space,
    buffer: Option<u32>,
    second: Option<u32>,
    deferred: u32,
    reset_pending: bool,
    load_attempted: bool,
    kernel_state: u32,
    fail_step_one: bool,
    cleanup: u32,
    pmu_vbios: Option<Box<()>>,
    status_shape: Option<()>,
    pcie_input_rails: bool,
    volt_groups_loaded: Option<bool>,
    volt_standard_loaded: bool,
    clk_groups_loaded: bool,
    perf_loaded: bool,
    clock_notice: Option<()>,
    fan: Option<()>,
}

struct Parts<'a> {
    persist: NonNull<Persist>,
    notes: Notes,
    dma: Option<&'a mut Vec<u32>>,
}

type LockedGpuRegisters = Vec<u32>;

#[derive(Default)]
struct Unloaded {
    ran: bool,
    fallback: bool,
}

struct PmuIo<'a, 'b> {
    registers: &'a mut LockedGpuRegisters,
    parts: &'a mut Parts<'b>,
}

macro_rules! field {
    ($io:expr, $name:ident) => {{
        // SAFETY: The test owns the live Persist, and each access is exclusive.
        unsafe { &mut (*$io.parts.persist.as_ptr()).$name }
    }};
}

impl PmuIo<'_, '_> {
    fn unmap_step(&mut self, step: u32) -> Result<(), NvStatus> {
        self.registers.push(step);
        if step == 1 && *field!(self, fail_step_one) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let mask = 1 << step;
        field!(self, space).mapped &= !mask;
        *field!(self, cleanup) |= mask;
        Ok(())
    }

    /* DEFER HOOK */
}

fn system_release(dma: &mut Vec<u32>, backing: u32) -> bool {
    dma.push(backing);
    true
}

/* PRODUCTION */

#[test]
fn only_confirmed_or_unpublished_mappings_can_be_released() {
    use CleanupOutcome::{Complete, Retained};
    for (case, mapped, stopped, expected) in [
        ("unconfirmed", 7, false, Retained),
        ("descriptor only", 0, false, Retained),
        ("failed unmap", 7, true, Retained),
        ("confirmed", 7, true, Complete),
        ("pre-Load", 0, false, Complete),
        ("detach confirmed", 7, true, Complete),
        ("detach unconfirmed", 7, false, Retained),
    ] {
        let detach = case.starts_with("detach");
        let mut state = Persist {
            space: Space {
                mapped,
                descriptors_live: true,
            },
            buffer: Some(8),
            second: Some(9),
            deferred: if detach { 0 } else { mapped & 3 },
            reset_pending: false,
            load_attempted: case != "pre-Load",
            kernel_state: pmu_irq_service::STATE_NONE,
            fail_step_one: case == "failed unmap",
            cleanup: 0,
            pmu_vbios: Some(Box::new(())),
            status_shape: Some(()),
            pcie_input_rails: true,
            volt_groups_loaded: Some(true),
            volt_standard_loaded: true,
            clk_groups_loaded: true,
            perf_loaded: true,
            clock_notice: Some(()),
            fan: Some(()),
        };
        let mut freed = Vec::new();
        let mut registers = Vec::new();
        let mut parts = Parts {
            persist: NonNull::from(&mut state),
            notes: Notes,
            dma: Some(&mut freed),
        };

        let outcome = if detach {
            detach_through_acr(&mut registers, &mut parts, stopped)
        } else {
            cleanup(&mut registers, &mut parts, stopped, &Unloaded::default())
        };
        let unmaps: &[u32] = match (stopped, detach) {
            (false, _) => &[],
            (true, true) => &[0, 1, 2],
            (true, false) => &[0, 1, 0, 1, 2],
        };
        assert_eq!(registers, unmaps, "unmap order: {case}");
        assert_eq!(outcome, expected, "cleanup outcome: {case}");
        assert_eq!(state.fan.is_none(), stopped, "fan session: {case}");
        if !detach {
            assert!(!state.pcie_input_rails, "pcie_input_rails: {case}");
            assert_eq!(state.volt_groups_loaded, None, "volt_groups_loaded: {case}");
            assert!(!state.volt_standard_loaded, "volt_standard_loaded: {case}");
            assert!(!state.clk_groups_loaded, "clk_groups_loaded: {case}");
            assert!(!state.perf_loaded, "perf_loaded: {case}");
            assert_eq!(state.clock_notice, None, "clock_notice: {case}");
        }
        assert_eq!(state.space.descriptors_live, expected == Retained, "{case}");
        if expected == Complete {
            assert_eq!((state.space.mapped, state.cleanup), (0, 0x3f), "{case}");
            assert_eq!(freed, [8, 9], "{case}");
        } else {
            assert_eq!(state.space.mapped, if stopped { 2 } else { mapped });
            assert_eq!((state.buffer, state.second), (Some(8), Some(9)), "{case}");
            assert!(freed.is_empty(), "{case}");
        }
    }
}

struct AcrFixture<'a, 'b> {
    registers: &'a mut LockedGpuRegisters,
    parts: &'a mut Parts<'b>,
    unload_seen: bool,
    stopped: bool,
    outcome: Option<CleanupOutcome>,
}

struct DetachedPmu;
impl DetachedPmu {
    fn run(&mut self, acr: &mut AcrFixture<'_, '_>, _: &(), _: &(), _: &(), _: &mut ()) {
        let mut io = PmuIo {
            registers: acr.registers,
            parts: acr.parts,
        };
        /* CLASS UNLOAD */
        for step in 0..3 {
            io.unmap_or_defer(step).unwrap();
        }
        assert!(io.registers.is_empty(), "detach unmapped before ACR unload");
    }

    fn after_unload(&mut self, io: &mut AcrFixture<'_, '_>, _: &(), stopped: bool) -> bool {
        assert!(io.unload_seen, "cleanup before ACR unload");
        let unloaded = Unloaded {
            ran: true,
            fallback: false,
        };
        let outcome = cleanup(io.registers, io.parts, stopped, &unloaded);
        io.outcome = Some(outcome);
        outcome == CleanupOutcome::Retained
    }
}

fn unload_step(io: &mut AcrFixture<'_, '_>, _: &(), _: &(), _: &mut ()) -> (Result<(), ()>, bool) {
    assert!(io.registers.is_empty());
    assert!(io.parts.dma.as_deref().unwrap().is_empty());
    io.unload_seen = true;
    (Ok(()), io.stopped)
}

fn any_region_set(_: &mut AcrFixture<'_, '_>) -> bool {
    false
}

fn detach_through_acr(
    registers: &mut LockedGpuRegisters,
    parts: &mut Parts<'_>,
    stopped: bool,
) -> CleanupOutcome {
    let mut io = AcrFixture {
        registers,
        parts,
        unload_seen: false,
        stopped,
        outcome: None,
    };
    let mut detached = DetachedPmu;
    let while_loaded = Some(&mut detached);
    let (loaded, set_after_load, set_at_entry) = (true, true, false);
    let (prepared, composed, used, unload, mut falcon) = (&(), &(), (), &(), ());
    /* ACR ORDER */
    assert_eq!(unload_result, Some(Ok(())));
    assert!(!still_set);
    assert_eq!(
        pmu_mappings_retained, !stopped,
        "unconfirmed ACR stop released DMA"
    );
    io.outcome.unwrap()
}
