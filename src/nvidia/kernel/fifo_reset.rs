//! Retained selected MC-domain4 reset owner. Completion is scoped to this
//! original reset path, never a FIFO/GR/channel admission capability.
use crate::gpu::{GpuLease, LockedGpuRegisters};
use core::mem::ManuallyDrop;
use nv_rs_abi::NvStatus;
use nv_rs_core::fifo::reset::{self, Phase, State};

/// # Safety
/// Owner retains the actual selected MC/BIF/KernelBif/Bus/controller graph and
/// real OS/TMR services for this exact GPU. It exclusively owns Bus668 and
/// GPU96c mutations for the operation; matches_gpu checks storage identity.
/// Its Drop/close cannot release producers or DMA referenced by a pending
/// reset. Successful close means those references are genuinely retired.
/// Delay/metadata/diagnostic methods execute the real corresponding services,
/// without reacquiring the GPU operation lock supplied to the reset.
pub unsafe trait Dependencies: reset::Services {
    fn matches_gpu(&self, gpu: &GpuLease) -> bool;
    fn bus_interrupt_mask(&self) -> u32;
    fn close(&mut self) -> Result<(), NvStatus>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    ForeignGpu,
    Gpu(i32),
    Executed(NvStatus),
}
pub struct Failure<D: Dependencies> {
    pub error: Error,
    pub owner: Domain4<D>,
}
pub struct Domain4<D: Dependencies> {
    dependencies: Option<ManuallyDrop<D>>,
    state: State,
    // Last; explicit close drops dependency module code before releasing pin.
    gpu: Option<ManuallyDrop<GpuLease>>,
}
impl<D: Dependencies> Domain4<D> {
    /// # Safety
    /// Actual factory selected GV100 PF MC130043609, BIF608/610 and Bus220;
    /// dependencies owns the real initialized interrupt/controller services.
    /// No inference from chip tuple or caller readiness boolean is sufficient.
    #[allow(clippy::result_large_err)] // retain every controller/module owner
    pub unsafe fn new(gpu: GpuLease, dependencies: D) -> Result<Self, Failure<D>> {
        let owner = Self {
            state: State::new(dependencies.bus_interrupt_mask()),
            dependencies: Some(ManuallyDrop::new(dependencies)),
            gpu: Some(ManuallyDrop::new(gpu)),
        };
        let result = owner.validate_owner();
        match result {
            Ok(()) => Ok(owner),
            Err(error) => Err(Failure { error, owner }),
        }
    }
    fn validate_owner(&self) -> Result<(), Error> {
        let gpu = self.gpu.as_ref().ok_or(Error::State)?;
        if gpu.identity().map_err(Error::Gpu)? != (0x14, 0) {
            return Err(Error::Gpu(-95));
        }
        if !self
            .dependencies
            .as_ref()
            .ok_or(Error::State)?
            .matches_gpu(gpu)
        {
            return Err(Error::ForeignGpu);
        }
        Ok(())
    }
    pub fn state(&self) -> State {
        self.state
    }
    /// # Safety
    /// Exclusive actual engine-reset authority: no active channel, DMA producer,
    /// concurrent PCI-command writer or IRQ consumer may race this reset.
    /// Caller owns the actual shutdown/interrupt synchronization protocol. The
    /// borrowed same-GPU operation guard is reused throughout; errors retain
    /// this complete graph and prohibit automatic restart or ordinary close.
    pub unsafe fn execute(&mut self, operation: &mut LockedGpuRegisters) -> Result<(), Error> {
        self.validate_owner()?;
        if !operation.matches_gpu(self.gpu.as_ref().ok_or(Error::State)?) {
            return Err(Error::ForeignGpu);
        }
        reset::run(
            operation,
            &mut **self.dependencies.as_mut().ok_or(Error::State)?,
            &mut self.state,
        )
        .map_err(Error::Executed)
    }
    /// Explicit failure recovery; not original success or permission to submit.
    ///
    /// # Safety
    /// Actual engines, all producers, IRQ/deferred work and address translation
    /// have been quiesced and the parent controller authorizes restoration of
    /// saved PMC/PCI DWORDs. No raw stale value may be replayed after device
    /// replacement or removal. On any failed store retain this owner for retry.
    pub unsafe fn restore_after_quiescence(
        &mut self,
        operation: &mut LockedGpuRegisters,
    ) -> Result<(), Error> {
        self.validate_owner()?;
        if self.state.phase != Phase::Failed {
            return Err(Error::State);
        }
        if !operation.matches_gpu(self.gpu.as_ref().ok_or(Error::State)?) {
            return Err(Error::ForeignGpu);
        }
        if let Some(pmc) = self.state.saved_pmc {
            operation.write(0x200, pmc).map_err(Error::Gpu)?;
        }
        if let Some(command) = self.state.saved_command {
            operation.write(0x88004, command).map_err(Error::Gpu)?;
        }
        if self.state.fifo_enabled.is_some() {
            self.dependencies
                .as_mut()
                .ok_or(Error::State)?
                .set_fifo_enabled(true);
            self.state.fifo_enabled = Some(true);
        }
        self.state.phase = Phase::Recovered;
        Ok(())
    }
    /// No GPU operation mutex may be held by caller. Failed reset cannot release
    /// its graph until explicit real quiescence/recovery above has succeeded.
    pub fn close(&mut self) -> Result<(), Error> {
        if self.gpu.is_none() {
            return Ok(());
        }
        if !matches!(
            self.state.phase,
            Phase::New | Phase::Complete | Phase::Recovered
        ) {
            return Err(Error::State);
        }
        self.dependencies
            .as_mut()
            .ok_or(Error::State)?
            .close()
            .map_err(Error::Executed)?;
        if let Some(mut dependencies) = self.dependencies.take() {
            // SAFETY: `dependencies.close()` succeeded above and `Option::take()` moved ownership
            // exclusively to this local, so dropping it once cannot alias or double-drop.
            unsafe {
                ManuallyDrop::drop(&mut dependencies);
            }
        }
        if let Some(mut gpu) = self.gpu.take() {
            // SAFETY: `dependencies` has already been closed and dropped above, and `Option::take()`
            // moved `gpu` exclusively to this local, so dropping it once cannot alias or double-drop.
            unsafe {
                ManuallyDrop::drop(&mut gpu);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::ffi::c_void;
    use core::mem::MaybeUninit;
    use nv_rs_core::gpu::registers::RegisterIo;
    use std::boxed::Box;
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn nv_rs_pci_bus_master(pci: *mut c_void, enabled: bool) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_get(offset: u64) -> u32;
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
        disable_mmio: bool,
    }

    impl GpuFixture {
        fn new(boot_family: u32, device: u16, init_mmio: bool) -> Self {
            // SAFETY: Single-threaded host test allocates fresh PCI and pinned `KernelGpu`
            // storage with matching `ProbeInfo`.
            unsafe {
                if init_mmio {
                    fixture_mmio_enable();
                }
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
                Self {
                    pci,
                    raw: storage.cast(),
                    disable_mmio: init_mmio,
                }
            }
        }

        fn lease(&self) -> GpuLease {
            // SAFETY: `self.raw` remains prepared and pinned for the lifetime of `GpuFixture`.
            unsafe { GpuLease::acquire_pinned(self.raw).unwrap() }
        }
    }

    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: All `Domain4` owners and `GpuLease` handles are dropped before `GpuFixture`
            // on normal return; skips `assert_eq!` during panic unwind to avoid double-panic abort.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                let close_rc = fixture_pci_close(self.pci);
                if close_rc == 0 {
                    drop(Box::from_raw(self.raw.cast::<MaybeUninit<KernelGpu>>()));
                } else if !std::thread::panicking() {
                    panic!("fixture_pci_close failed with {close_rc}");
                }
                if self.disable_mmio {
                    fixture_mmio_disable();
                }
            }
        }
    }

    struct MockDeps {
        expected: GpuLease,
        bus_mask: u32,
        fifo_events: Vec<bool>,
        bus_errors: Vec<(u32, u32, bool)>,
        fail_delay: Option<NvStatus>,
        fail_closes: u32,
        close_calls: std::rc::Rc<core::cell::Cell<u32>>,
        closed: bool,
    }

    impl MockDeps {
        fn new(expected: GpuLease, bus_mask: u32) -> (Self, std::rc::Rc<core::cell::Cell<u32>>) {
            let close_calls = std::rc::Rc::new(core::cell::Cell::new(0));
            let deps = Self {
                expected,
                bus_mask,
                fifo_events: Vec::new(),
                bus_errors: Vec::new(),
                fail_delay: None,
                fail_closes: 0,
                close_calls: close_calls.clone(),
                closed: false,
            };
            (deps, close_calls)
        }
    }

    fn new_domain4(gpu: &GpuFixture, deps: MockDeps) -> Domain4<MockDeps> {
        // SAFETY: Single-threaded host unit test owns the mock GV100 GPU lease and matching
        // in-memory `MockDeps` with no concurrent register I/O or reset holders.
        match unsafe { Domain4::new(gpu.lease(), deps) } {
            Ok(owner) => owner,
            Err(f) => panic!("Domain4::new failed: {:?}", f.error),
        }
    }

    impl reset::Services for MockDeps {
        fn set_fifo_enabled(&mut self, enabled: bool) {
            self.fifo_events.push(enabled);
        }
        fn set_bus_interrupt_mask(&mut self, mask: u32) {
            self.bus_mask = mask;
        }
        fn delay_us(&mut self, _microseconds: u32) -> Result<NvStatus, NvStatus> {
            if let Some(status) = self.fail_delay {
                return Err(status);
            }
            Ok(NvStatus::OK)
        }
        fn timer_delay_ns(
            &mut self,
            _io: &mut impl RegisterIo,
            _nanoseconds: u32,
        ) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
        fn report_bus_error(&mut self, address: u32, detail: u32, bit0: bool) {
            self.bus_errors.push((address, detail, bit0));
        }
    }

    // SAFETY: Test-only in-memory dependency graph; checks owner identity via `same_owner`,
    // never reacquires GPU locks, and retires cleanly on `close`.
    unsafe impl Dependencies for MockDeps {
        fn matches_gpu(&self, gpu: &GpuLease) -> bool {
            self.expected.same_owner(gpu)
        }
        fn bus_interrupt_mask(&self) -> u32 {
            self.bus_mask
        }
        fn close(&mut self) -> Result<(), NvStatus> {
            self.close_calls.set(self.close_calls.get() + 1);
            if self.fail_closes > 0 {
                self.fail_closes -= 1;
                return Err(NvStatus(0x3f));
            }
            self.closed = true;
            Ok(())
        }
    }

    #[test]
    fn domain4_rejects_non_gv100_and_foreign_dependencies_while_retaining_owner() {
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03, true);
        let (deps, _) = MockDeps::new(gp106.lease(), 0x100);
        // SAFETY: Single-threaded host unit test owns the mock GP106 lease and in-memory
        // dependencies; `Domain4::new` checks GPU identity before mutating hardware state.
        let res = unsafe { Domain4::new(gp106.lease(), deps) };
        let mut failed = match res {
            Ok(_) => panic!("GP106 must be rejected"),
            Err(f) => f,
        };
        assert_eq!(failed.error, Error::Gpu(-95));
        assert_eq!(failed.owner.close(), Ok(()));

        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, false);
        let (foreign_deps, _) = MockDeps::new(gp106.lease(), 0x100);
        // SAFETY: Single-threaded host unit test owns both mock leases; `Domain4::new` checks
        // dependency ownership before mutating hardware state.
        let res = unsafe { Domain4::new(gv100.lease(), foreign_deps) };
        let mut failed = match res {
            Ok(_) => panic!("foreign dependencies must be rejected"),
            Err(f) => f,
        };
        assert_eq!(failed.error, Error::ForeignGpu);
        assert_eq!(failed.owner.close(), Ok(()));
    }

    #[test]
    fn domain4_executes_full_reset_and_retries_close() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);

        // SAFETY: Single-threaded host unit test owns `gv100.pci` and the mock MMIO fixture.
        unsafe {
            assert_eq!(nv_rs_pci_bus_master(gv100.pci, true), 0);
            fixture_mmio_set(0x200, 0x0000_1101);
            fixture_mmio_set(0x1100, 0x0000_0008);
            fixture_mmio_set(0x9084, 0x0012_3401);
            fixture_mmio_set(0x9088, 0xdead_beef);
            fixture_mmio_set(0x9080, 0x1100_0000);
            fixture_mmio_set(0x88714, 0x0000_0801);
        }

        let (mut deps, close_calls) = MockDeps::new(gv100.lease(), 0x100);
        deps.fail_closes = 1;
        let mut owner = new_domain4(&gv100, deps);
        assert_eq!(owner.state().phase, Phase::New);

        // Foreign operation guard is rejected without advancing phase.
        let other_lease = other.lease();
        // SAFETY: Single-threaded test acquires `other_lease`'s register lock in sleepable context.
        let mut other_op = unsafe { other_lease.lock_register_io().unwrap() };
        // SAFETY: Single-threaded test holds `other_op` exclusively; `execute` checks GPU identity
        // before touching any registers.
        let foreign_exec = unsafe { owner.execute(&mut other_op) };
        assert_eq!(foreign_exec, Err(Error::ForeignGpu));
        assert_eq!(owner.state().phase, Phase::New);
        drop(other_op);
        drop(other_lease);

        let lease = gv100.lease();
        // SAFETY: Single-threaded test acquires `lease`'s register lock in sleepable context.
        let mut op = unsafe { lease.lock_register_io().unwrap() };
        // SAFETY: Single-threaded test holds `op` exclusively with no concurrent GPU reset or DMA.
        let exec = unsafe { owner.execute(&mut op) };
        assert_eq!(exec, Ok(()));
        assert_eq!(owner.state().phase, Phase::Complete);
        // `restore_after_quiescence` only applies to `Phase::Failed`.
        // SAFETY: Single-threaded test holds `op` exclusively with no concurrent GPU activity;
        // `restore_after_quiescence` validates `Phase::Failed` before writing registers.
        let restore_completed = unsafe { owner.restore_after_quiescence(&mut op) };
        assert_eq!(restore_completed, Err(Error::State));
        drop(op);
        drop(lease);

        // SAFETY: Single-threaded host unit test reads back mock MMIO state after `op` is dropped.
        unsafe {
            assert_eq!(fixture_mmio_get(0x88004), 0x0000_0004);
            assert_eq!(fixture_mmio_get(0x200), 0x0000_1101);
            assert_eq!(fixture_mmio_get(0x1140), 0x0000_010e);
            assert_eq!(fixture_mmio_get(0x9080), 0x1100_2000);
            assert_eq!(fixture_mmio_get(0x88714), 0x0000_08cf);
        }

        // First close fails in dependencies::close; owner stays retained until retry succeeds,
        // and a subsequent close is a no-op that does not call `MockDeps::close` again.
        assert_eq!(owner.close(), Err(Error::Executed(NvStatus(0x3f))));
        assert_eq!(close_calls.get(), 1);
        assert_eq!(owner.close(), Ok(()));
        assert_eq!(close_calls.get(), 2);
        assert_eq!(owner.close(), Ok(()));
        assert_eq!(close_calls.get(), 2);
    }

    #[test]
    fn domain4_failed_reset_blocks_close_until_restore_after_quiescence() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);

        // SAFETY: Single-threaded host unit test owns `gv100.pci` and the mock MMIO fixture.
        unsafe {
            assert_eq!(nv_rs_pci_bus_master(gv100.pci, true), 0);
            fixture_mmio_set(0x88004, 0x0000_0004);
            fixture_mmio_set(0x200, 0x0000_0301);
        }

        let (mut deps, close_calls) = MockDeps::new(gv100.lease(), 0x20);
        deps.fail_delay = Some(NvStatus(0x65));
        let mut owner = new_domain4(&gv100, deps);

        let lease = gv100.lease();
        // SAFETY: Single-threaded test acquires `lease`'s register lock in sleepable context.
        let mut op = unsafe { lease.lock_register_io().unwrap() };
        // SAFETY: Single-threaded test holds `op` exclusively with no concurrent GPU reset or DMA.
        let exec = unsafe { owner.execute(&mut op) };
        assert_eq!(exec, Err(Error::Executed(NvStatus(0x65))));
        assert_eq!(owner.state().phase, Phase::Failed);
        assert_eq!(owner.state().saved_command, Some(0x0000_0004));
        assert_eq!(owner.state().saved_pmc, Some(0x0000_0301));
        assert_eq!(owner.state().fifo_enabled, Some(false));
        drop(op);

        // Verify failed reset actually cleared PMC bit 8 and PCI bus-master bit before recovery.
        // SAFETY: Single-threaded host unit test reads back mock MMIO state while no op is active.
        unsafe {
            assert_eq!(fixture_mmio_get(0x200), 0x0000_0201);
            assert_eq!(fixture_mmio_get(0x88004), 0);
        }

        // Failed reset cannot close before explicit recovery.
        assert_eq!(owner.close(), Err(Error::State));
        assert_eq!(close_calls.get(), 0);

        // Foreign guard rejected on restore_after_quiescence.
        let other_lease = other.lease();
        // SAFETY: Single-threaded test acquires `other_lease`'s register lock in sleepable context.
        let mut other_op = unsafe { other_lease.lock_register_io().unwrap() };
        // SAFETY: Single-threaded test holds `other_op` exclusively; `restore_after_quiescence`
        // validates GPU identity before writing any registers.
        let foreign_restore = unsafe { owner.restore_after_quiescence(&mut other_op) };
        assert_eq!(foreign_restore, Err(Error::ForeignGpu));
        drop(other_op);
        drop(other_lease);

        // Matching guard restores saved PMC/command registers and unlocks close.
        // SAFETY: Single-threaded test acquires `lease`'s register lock in sleepable context.
        let mut op = unsafe { lease.lock_register_io().unwrap() };
        // SAFETY: Single-threaded test holds `op` exclusively with no concurrent GPU or DMA activity.
        let restore = unsafe { owner.restore_after_quiescence(&mut op) };
        assert_eq!(restore, Ok(()));
        assert_eq!(owner.state().phase, Phase::Recovered);
        assert_eq!(owner.state().fifo_enabled, Some(true));
        drop(op);
        drop(lease);

        // SAFETY: Single-threaded host unit test reads back mock MMIO state after recovery.
        unsafe {
            assert_eq!(fixture_mmio_get(0x200), 0x0000_0301);
            assert_eq!(fixture_mmio_get(0x88004), 0x0000_0004);
        }
        assert_eq!(owner.close(), Ok(()));
        assert_eq!(close_calls.get(), 1);
    }
}
