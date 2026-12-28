//! Actual locked Linux MMIO and OS wall-clock provider for selected timer init.
//! No initialized timer object or readiness is fabricated by this adapter.
use super::{
    clock::LinuxClock,
    gpu::{GpuLease, LockedGpuRegisters},
    pci::{IrqRegisters, LinuxPci},
};
use core::num::NonZeroU32;
use nv_rs_abi::NvStatus;
use nv_rs_core::fifo::deadline;
use nv_rs_core::gpu::{
    bringup::ExecutedStatus,
    registers::RegisterIo,
    timer::{
        self as ptimer, alarm,
        init::{self, Diagnostic, SystemTime},
        interrupt,
    },
    RuntimeVariant,
};

/// Actual GPU and timer software fields for the selected direct BAR route.
/// Retain their owner and exclude changes across use, including power/reset.
pub(crate) struct DeadlineFields {
    pub parent_present: bool,
    pub connected_915: bool,
    pub blocked_917: u8,
    pub lost_or_disabled_918: u16,
    pub blocked_926: u8,
    pub access_state_908: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum DeadlineDiagnostic {
    UnstableLow(u32),
    Alarm(alarm::Diagnostic),
}

pub(crate) struct DeadlineState {
    time: ptimer::State,
    alarm: alarm::State,
    recovery_required: bool,
}

impl DeadlineState {
    pub(crate) fn from_timer(time: ptimer::State) -> Self {
        Self {
            time,
            alarm: alarm::State::from_owner(),
            recovery_required: false,
        }
    }

    /// Caller retains this state until the real timer recovery is completed.
    pub(crate) fn recovery_required(&self) -> bool {
        self.recovery_required
    }

    pub(crate) fn time_state(&self) -> &ptimer::State {
        &self.time
    }
}

const RECOVERY_REQUIRED: NvStatus = NvStatus(0x55);
const READ_LIMIT: NvStatus = NvStatus(0x65);

struct TimeIo<'a> {
    registers: IrqRegisters<'a>,
    diagnostic: &'a mut dyn FnMut(DeadlineDiagnostic),
    recovery_required: &'a mut bool,
}

impl RegisterIo for TimeIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}

impl ptimer::Io for TimeIo<'_> {
    fn bad_low_diagnostic(&mut self, low: u32) {
        (self.diagnostic)(DeadlineDiagnostic::UnstableLow(low));
    }

    fn unstable_low_diagnostic(&mut self, low: u32) {
        self.bad_low_diagnostic(low);
    }

    fn state_init_locked(&mut self, _: &mut ptimer::State) -> Result<ExecutedStatus, NvStatus> {
        *self.recovery_required = true;
        Err(RECOVERY_REQUIRED)
    }

    fn state_load(&mut self, _: &mut ptimer::State, _: u32) -> Result<ExecutedStatus, NvStatus> {
        Err(RECOVERY_REQUIRED)
    }
}

struct DeadlineIo<'a> {
    io: TimeIo<'a>,
    fields: &'a DeadlineFields,
    time: &'a mut ptimer::State,
    register_read_limit: NonZeroU32,
}

impl alarm::Io for DeadlineIo<'_> {
    // FIFO rearm selects the two HAL leaves directly. The general timer
    // scheduler requires an independent live timer-policy provider.
    fn disabled_24c(&mut self) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn countdown_248(&mut self) -> Result<u8, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gpu_access_state_908(&mut self) -> Result<u32, NvStatus> {
        Ok(self.fields.access_state_908)
    }
    fn write_timer(&mut self, offset: u32, value: u32, _: u64) -> Result<(), NvStatus> {
        self.io.write32(offset, value)
    }
    fn read_time_flags0(&mut self) -> Result<alarm::TimeRead, NvStatus> {
        let fields = self.fields;
        let status = if !fields.parent_present
            || fields.blocked_917 != 0
            || fields.lost_or_disabled_918 != 0
            || fields.blocked_926 != 0
        {
            NvStatus(0x10)
        } else if !fields.connected_915 {
            NvStatus(0xf)
        } else {
            NvStatus::OK
        };
        let value = if status == NvStatus::OK {
            ptimer::read_time_ns(&mut self.io, self.time, self.register_read_limit)
                .map_err(|error| match error {
                    ptimer::Error::Unavailable(status) => status,
                    ptimer::Error::SafetyLimit => READ_LIMIT,
                })?
                .original_value()
        } else {
            u64::MAX
        };
        Ok(alarm::TimeRead {
            value,
            status: ExecutedStatus::completed(status),
        })
    }
    fn alarm_pending_flags0(&mut self) -> Result<u8, NvStatus> {
        interrupt::pending(&mut self.io, interrupt::Kind::Alarm).map(u8::from)
    }
    fn diagnostic(&mut self, event: alarm::Diagnostic) -> Result<(), NvStatus> {
        (self.io.diagnostic)(DeadlineDiagnostic::Alarm(event));
        Ok(())
    }
}

/// BAR0-backed sampling and programming for the physical GV100 deadline path.
pub(crate) struct DeadlineTimer<'a> {
    io: DeadlineIo<'a>,
    alarm: &'a mut alarm::State,
}

impl<'a> DeadlineTimer<'a> {
    /// # Safety
    /// This is the actual admitted physical GV100 PF legacy timer. The FIFO
    /// owner serializes sampling/programming, and holds D0, BAR0 and stable
    /// live policy throughout use. The original OS register route and thread
    /// policy must admit direct BAR access. Diagnostics run with IRQs disabled
    /// and must neither sleep nor reenter the FIFO or timer locks.
    pub(crate) unsafe fn new(
        pci: &'a LinuxPci,
        state: &'a mut DeadlineState,
        fields: &'a DeadlineFields,
        register_read_limit: NonZeroU32,
        diagnostic: &'a mut dyn FnMut(DeadlineDiagnostic),
    ) -> Result<Self, NvStatus> {
        // SAFETY: Caller upholds the `# Safety` contract above (admitted direct BAR route and live
        // policy/state for this GV100 PF while `DeadlineTimer` is used).
        unsafe {
            if state.time.runtime != RuntimeVariant::PfMonolithic {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            Ok(Self {
                io: DeadlineIo {
                    io: TimeIo {
                        registers: pci.irq_registers(),
                        diagnostic,
                        recovery_required: &mut state.recovery_required,
                    },
                    fields,
                    time: &mut state.time,
                    register_read_limit,
                },
                alarm: &mut state.alarm,
            })
        }
    }

    fn check_state(&self) -> Result<(), NvStatus> {
        if let Some(status) = self.alarm.unavailable() {
            return Err(status);
        }
        if *self.io.io.recovery_required {
            return Err(RECOVERY_REQUIRED);
        }
        Ok(())
    }
}

impl deadline::Timer for DeadlineTimer<'_> {
    fn sample(&mut self) -> Result<u64, NvStatus> {
        use alarm::Io;
        self.check_state()?;
        // The original FIFO caller consumes the output even on executed errors.
        self.io.read_time_flags0().map(|sample| sample.value)
    }
    fn program(&mut self, program: deadline::Program) -> Result<(), NvStatus> {
        self.check_state()?;
        match program {
            deadline::Program::Alarm(value) => {
                alarm::program_alarm(&mut self.io, self.alarm, value, 0)?;
            }
            // The selected _nv059655rm ignores the alternate-mode argument.
            deadline::Program::Countdown { delta, .. } => {
                alarm::program_countdown(&mut self.io, self.alarm, delta, 0)?;
            }
        }
        // Both child statuses are discarded by the original rearm wrapper.
        Ok(())
    }
}

/// Service the legacy callback interrupt on an admitted physical GV100 PF.
///
/// # Safety
/// The caller must retain the live D0/BAR lease, exclude teardown, and supply
/// the selected legacy timer mode and its IRQ-safe callback for this GPU.
/// The mode and callback registration must stay valid across the call.
/// Other paths modifying PTIMER interrupt state must share the timer lock.
pub(crate) unsafe fn service_interrupt<F: FnOnce()>(
    pci: &super::pci::LinuxPci,
    kind: interrupt::Kind,
    callback: Option<F>,
) -> Result<bool, NvStatus> {
    // SAFETY: Caller upholds the `# Safety` contract above (live D0/BAR lease, teardown excluded,
    // and timer lock serialization for `pci.irq_registers()`).
    unsafe { interrupt::service_legacy(&mut pci.irq_registers(), kind, callback) }
}

/// Service PTIMER when the live legacy FIFO deadline callback is registered.
/// Some records the outcome of an acknowledged interrupt's callback,
/// including callback failure. The outer error is a transport failure.
///
/// # Safety
/// The caller satisfies `service_interrupt` and pins this FIFO, clock mode
/// and thread state to the same admitted PCI owner until dispatch returns.
pub(crate) unsafe fn service_fifo_interrupt(
    pci: &super::pci::LinuxPci,
    kind: interrupt::Kind,
    fifo: &mut impl deadline::Owner,
    mode: deadline::Mode,
) -> Result<Option<Result<(), NvStatus>>, NvStatus> {
    // SAFETY: Caller upholds the `# Safety` contract above, satisfying `service_interrupt`'s
    // preconditions while `fifo` and `mode` remain pinned to `pci`.
    unsafe {
        let mut expiry = None;
        service_interrupt(
            pci,
            kind,
            Some(|| expiry = Some(deadline::service(fifo, mode))),
        )?;
        Ok(expiry)
    }
}

pub trait Diagnostics {
    fn timer_control_diagnostic(&mut self, event: Diagnostic) -> Result<(), NvStatus>;
}
pub struct InitBackend<D: Diagnostics> {
    clock: LinuxClock,
    diagnostics: D,
    // Last field: diagnostic destruction must finish before the final GPU/
    // module pin is released. Diagnostics execute/drop under this same lock
    // and must not recursively acquire it.
    registers: LockedGpuRegisters,
}
impl<D: Diagnostics> InitBackend<D> {
    /// The kind comes from this same locked timer's actual +248 policy.
    pub fn callback_interrupt_pending(
        &mut self,
        kind: nv_rs_core::gpu::timer::interrupt::Kind,
    ) -> Result<bool, NvStatus> {
        nv_rs_core::gpu::timer::interrupt::pending(self, kind)
    }
    /// Restore only the selected enable bit and actual timer+251d marker.
    /// Scheduling and the rest of StateLoad remain separate required work.
    pub fn enable_callback_interrupt(
        &mut self,
        state: &mut nv_rs_core::gpu::timer::interrupt::State,
        kind: nv_rs_core::gpu::timer::interrupt::Kind,
    ) -> Result<nv_rs_core::gpu::bringup::ExecutedStatus, NvStatus> {
        nv_rs_core::gpu::timer::interrupt::enable(self, state, kind)
    }
    /// # Safety
    /// Same actual selected GV100 physical PF, initialized access routing and
    /// policy locks as GpuLease::lock_register_io. Boot identity does not prove
    /// PF/runtime eligibility. The original register interfaces for all used
    /// offsets must resolve to this PCI BAR; an actual display-owned or
    /// multi-GPU register route requires its own retained provider. Keep this
    /// guard on its acquisition task.
    pub unsafe fn acquire(
        gpu: &GpuLease,
        runtime: RuntimeVariant,
        diagnostics: D,
    ) -> Result<Self, i32> {
        // SAFETY: Caller upholds the `# Safety` contract above (same preconditions as
        // `GpuLease::lock_register_io`), and GV100 PF identity is checked before locking.
        unsafe {
            if runtime != RuntimeVariant::PfMonolithic || gpu.identity()? != (0x14, 0) {
                return Err(-95);
            }
            Ok(Self {
                registers: gpu.lock_register_io()?,
                clock: LinuxClock,
                diagnostics,
            })
        }
    }
}
impl<D: Diagnostics> RegisterIo for InitBackend<D> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.registers.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.registers.write32(offset, value)
    }
}
impl<D: Diagnostics> init::Io for InitBackend<D> {
    fn system_time(&mut self) -> Result<SystemTime, NvStatus> {
        Ok(self.clock.system_time())
    }
    fn diagnostic(&mut self, event: Diagnostic) -> Result<(), NvStatus> {
        self.diagnostics.timer_control_diagnostic(event)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::ffi::c_void;
    use core::mem::MaybeUninit;
    use nv_rs_core::gpu::timer::init::Io as InitIo;
    use std::boxed::Box;
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_fail_read(offset: u64);
    }

    unsafe extern "C" fn fixture_gpu_owner_destroy(_owner: *mut c_void) {}
    unsafe extern "C" fn fixture_gpu_owner_retry(_owner: *mut c_void) {}
    unsafe extern "C" fn fixture_gpu_owner_lock(_owner: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn fixture_gpu_owner_unlock(_owner: *mut c_void) {}

    struct FixtureReset;

    impl FixtureReset {
        fn new() -> Self {
            Self::reset();
            Self
        }

        fn reset() {
            // SAFETY: Resets process-global mock MMIO state between serialized kernel-unit tests.
            unsafe {
                fixture_mmio_fail_read(u64::MAX);
                fixture_mmio_disable();
            }
        }
    }

    impl Drop for FixtureReset {
        fn drop(&mut self) {
            Self::reset();
        }
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
    }

    impl GpuFixture {
        fn new(boot_family: u32, device: u16) -> Self {
            // SAFETY: Allocates a mock PCI handle and owned `KernelGpu` storage initialized via
            // `nv_rs_gpu_prepare_owned` and `nv_rs_gpu_set_probe_identity`.
            unsafe {
                let boot0 = boot_family | 0xa1;
                fixture_mmio_set(0, boot0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: boot_family,
                };
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        storage.cast(),
                        storage.cast(),
                        Some(fixture_gpu_owner_destroy),
                        Some(fixture_gpu_owner_retry),
                        Some(fixture_gpu_owner_lock),
                        Some(fixture_gpu_owner_unlock),
                    ),
                    0
                );
                assert_eq!(
                    gpu::nv_rs_gpu_set_probe_identity(storage.cast(), 0, 1, 0, 0, 0),
                    0
                );
                Self {
                    pci,
                    raw: storage.cast(),
                }
            }
        }

        fn lease(&self) -> GpuLease {
            // SAFETY: `self.raw` remains prepared and pinned for the lifetime of `GpuFixture`.
            unsafe { GpuLease::acquire_pinned(self.raw) }.expect("acquire_pinned should succeed")
        }

        fn mark_removed(&self) {
            // SAFETY: Marks the fixture's `KernelGpu` removed via lock-free atomic flag.
            unsafe { gpu::nv_rs_gpu_mark_removed(self.raw) };
        }
    }

    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: Releases the mock GPU and PCI storage once all leases are dropped; skips
            // double-panic during unwinding.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                let rc = fixture_pci_close(self.pci);
                if rc == 0 {
                    drop(Box::from_raw(self.raw.cast::<MaybeUninit<KernelGpu>>()));
                } else if !std::thread::panicking() {
                    panic!("fixture_pci_close failed with {rc}");
                }
            }
        }
    }

    #[derive(Default)]
    struct MockDiagnostics {
        events: Vec<Diagnostic>,
        fail_with: Option<NvStatus>,
    }

    impl Diagnostics for MockDiagnostics {
        fn timer_control_diagnostic(&mut self, event: Diagnostic) -> Result<(), NvStatus> {
            self.events.push(event);
            if let Some(status) = self.fail_with {
                return Err(status);
            }
            Ok(())
        }
    }

    #[test]
    fn deadline_state_preserves_timer_state_and_starts_without_recovery_required() {
        let state = DeadlineState::from_timer(ptimer::State {
            runtime: RuntimeVariant::PfMonolithic,
            usermode_enabled_96c: true,
            retry_times_2510: 4,
            error_count_2514: 2,
        });
        assert!(!state.recovery_required());
        assert_eq!(state.time_state().runtime, RuntimeVariant::PfMonolithic);
        assert!(state.time_state().usermode_enabled_96c);
        assert_eq!(state.time_state().retry_times_2510, 4);
        assert_eq!(state.time_state().error_count_2514, 2);
    }

    #[test]
    fn init_backend_enforces_gv100_pf_admission_and_routes_mmio_interrupts_and_diagnostics() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5);
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03);
        let gv_lease = gv100.lease();
        let gp_lease = gp106.lease();

        // Non-PfMonolithic runtimes on GV100 and non-GV100 chips are rejected with -95.
        for variant in [RuntimeVariant::PfKernelOnly, RuntimeVariant::Vf] {
            // SAFETY: Valid mock GV100 lease; tests runtime variant rejection.
            let res =
                unsafe { InitBackend::acquire(&gv_lease, variant, MockDiagnostics::default()) };
            assert_eq!(res.err(), Some(-95));
        }
        // SAFETY: Valid mock GP106 lease; tests non-GV100 rejection.
        assert_eq!(
            unsafe {
                InitBackend::acquire(
                    &gp_lease,
                    RuntimeVariant::PfMonolithic,
                    MockDiagnostics::default(),
                )
            }
            .err(),
            Some(-95)
        );

        // Seed PTIMER PENDING (0x9100) and ENABLE (0x9140) registers.
        // SAFETY: Seeds mock PTIMER interrupt registers.
        unsafe {
            fixture_mmio_set(u64::from(interrupt::PENDING), 0x2); // Countdown pending, Alarm clear
            fixture_mmio_set(u64::from(interrupt::ENABLE), 0x10); // Pre-existing unrelated bit
        }

        // Acquire InitBackend on GV100 PfMonolithic.
        // SAFETY: Valid mock GV100 PF lease in host single-threaded context.
        let mut backend = unsafe {
            InitBackend::acquire(
                &gv_lease,
                RuntimeVariant::PfMonolithic,
                MockDiagnostics::default(),
            )
        }
        .ok()
        .expect("GV100 PfMonolithic InitBackend::acquire should succeed");

        // callback_interrupt_pending distinguishes Alarm (bit 0) and Countdown (bit 1).
        assert_eq!(
            backend.callback_interrupt_pending(interrupt::Kind::Alarm),
            Ok(false)
        );
        assert_eq!(
            backend.callback_interrupt_pending(interrupt::Kind::Countdown),
            Ok(true)
        );

        // enable_callback_interrupt preserves existing enable bits and only marks 251d for Alarm.
        let mut irq_state = interrupt::State::from_owner(0x5a);
        assert_eq!(
            backend.enable_callback_interrupt(&mut irq_state, interrupt::Kind::Countdown),
            Ok(ExecutedStatus::completed(NvStatus::OK))
        );
        assert_eq!(backend.read32(interrupt::ENABLE), Ok(0x12));
        assert_eq!(irq_state.alarm_enabled_byte(), 0x5a);

        assert_eq!(
            backend.enable_callback_interrupt(&mut irq_state, interrupt::Kind::Alarm),
            Ok(ExecutedStatus::completed(NvStatus::OK))
        );
        assert_eq!(backend.read32(interrupt::ENABLE), Ok(0x13));
        assert_eq!(irq_state.alarm_enabled_byte(), 1);

        // RegisterIo::write32/read32 round-trip and propagate injected MMIO errors.
        assert_eq!(backend.write32(0x9420, 0x1234_5678), Ok(()));
        assert_eq!(backend.read32(0x9420), Ok(0x1234_5678));
        // SAFETY: Injects a read error on PENDING offset.
        unsafe { fixture_mmio_fail_read(u64::from(interrupt::PENDING)) };
        assert!(backend
            .callback_interrupt_pending(interrupt::Kind::Alarm)
            .is_err());

        // init::Io forwards system_time and diagnostic calls.
        let now = backend.system_time().expect("system_time succeeds");
        assert_eq!((now.seconds, now.microseconds), (7, 8));
        assert_eq!(backend.diagnostic(Diagnostic::ControlMessage4e), Ok(()));
        backend.diagnostics.fail_with = Some(NvStatus(0x55));
        assert_eq!(
            backend.diagnostic(Diagnostic::Assertion50),
            Err(NvStatus(0x55))
        );
        assert_eq!(
            backend.diagnostics.events,
            std::vec![Diagnostic::ControlMessage4e, Diagnostic::Assertion50]
        );
        drop(backend);

        // Removed GV100 rejects InitBackend::acquire with -19.
        gv100.mark_removed();
        // SAFETY: Valid mock lease on removed GPU; exercises removal rejection.
        assert_eq!(
            unsafe {
                InitBackend::acquire(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    MockDiagnostics::default(),
                )
            }
            .err(),
            Some(-19)
        );
    }
}
