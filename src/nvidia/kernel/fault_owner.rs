//! Same-GPU/module-retained selected GV100 fault-buffer factory.
//! Preparation is real DMA allocation, not fault-producer or IRQ activation.
use crate::{
    dma::LinuxDma,
    fault_ring::{self, FaultRegisters, LinuxFaultRing},
    gpu::GpuLease,
};
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop, MaybeUninit},
    ptr::{self, NonNull},
};
unsafe extern "C" {
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
    fn nv_rs_clock_store_process_context() -> bool;
}
struct Storage<R> {
    ring: MaybeUninit<LinuxFaultRing<R>>,
    initialized: bool,
    closed: bool,
    registers: Option<ManuallyDrop<R>>,
}
use nv_rs_abi::NvStatus;
use nv_rs_core::mmu::{
    fault_ring::{Backing, Packet},
    fault_setup::{DefaultSize, SizePolicy},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Gpu(i32),
    ForeignDevice,
    Unsupported,
    Backing(fault_ring::Error),
    Memory(i32),
    State,
    Setup(nv_rs_core::mmu::fault_setup::Error),
}
/// Pins the GPU storage, PCI cleanup dependency and module before constructing
/// DMA state. No Drop frees backing or releases this lease: explicit close must
/// succeed first. Losing an unclosed owner deliberately retains all resources.
pub struct FaultOwner<R> {
    gpu: Option<ManuallyDrop<GpuLease>>,
    backing: Option<NonNull<Storage<R>>>,
    default_size: Option<DefaultSize>,
}
impl<R> FaultOwner<R> {
    /// # Safety
    /// `pci` is the same live driver-owned PCI lease as `gpu`, and caller holds
    /// the real process-context GPU operation/removal/configuration serialization.
    /// This module is executing in a context allowing final GpuLease release.
    /// `gpu` transfers ownership (use try_clone if the caller needs its lease).
    /// No original-driver-owned device is admitted. DMA-mask negotiation must
    /// agree with all existing DMA contexts on this PCI lease.
    /// Every error returns the owner, including the original GPU/module lease;
    /// call close_unpublished to release it after partial DMA cleanup succeeds.
    #[allow(clippy::result_large_err)] // no allocator; retain partial DMA + lease
    pub unsafe fn prepare(
        gpu: GpuLease,
        pci: *mut c_void,
        bits: u32,
        entries: u32,
    ) -> Result<Self, (Error, Self)> {
        // SAFETY: Caller upholds `prepare`'s `# Safety` contract (live owned `pci` lease,
        // process-context serialization, active module context, compatible DMA mask), forwarded
        // to `prepare_backing`.
        unsafe {
            let mut owner = Self {
                gpu: Some(ManuallyDrop::new(gpu)),
                backing: None,
                default_size: None,
            };
            match owner.prepare_backing(pci, bits, entries) {
                Ok(()) => Ok(owner),
                Err(error) => Err((error, owner)),
            }
        }
    }
    /// Discover original040937's actual default capacity under the real GPU
    /// operation lock, then allocate precisely that many entries. A BAR2 mapping
    /// is still required before fault-base programming; DMA address is not BAR2 VA.
    /// # Safety
    /// All prepare ownership/context conditions apply. Caller verifies the actual
    /// physical PF monolithic, non-GSP-client route; boot identity does not prove
    /// that runtime selection. The fault producer is disabled, no live buffer
    /// is being replaced, and policy
    /// derives from the actual original platform/GPU flags. The register sequence
    /// must be valid for the GPU's initialization, mapping, and IRQ state. Must
    /// run in sleepable process context with no spinlock or RCU read-side section
    /// held and consistent registry/operation/PCI lock order; the operation lock
    /// must not already be held on this task because this method acquires it
    /// through GpuLease.
    #[allow(clippy::result_large_err)] // retains register progress + DMA/GPU owner
    pub unsafe fn prepare_default(
        gpu: GpuLease,
        pci: *mut c_void,
        bits: u32,
        policy: SizePolicy,
    ) -> Result<Self, (Error, Self)> {
        // SAFETY: Caller upholds `prepare_default`'s `# Safety` contract (monolithic PF route,
        // live owned `pci` lease, valid register sequence for the GPU's initialization/mapping/IRQ
        // state, active module and sleepable process context with no spinlock/RCU read-side
        // section or recursive operation lock, consistent lock order), forwarded to
        // `discover_and_prepare`.
        unsafe {
            let mut owner = Self {
                gpu: Some(ManuallyDrop::new(gpu)),
                backing: None,
                default_size: None,
            };
            let result = owner.discover_and_prepare(pci, bits, policy);
            match result {
                Ok(()) => Ok(owner),
                Err(error) => Err((error, owner)),
            }
        }
    }
    unsafe fn discover_and_prepare(
        &mut self,
        pci: *mut c_void,
        bits: u32,
        policy: SizePolicy,
    ) -> Result<(), Error> {
        // SAFETY: Called only from `prepare_default` whose `# Safety` contract guarantees
        // `lock_register_io` and `prepare_backing` preconditions; `registers` is dropped on this
        // task before returning.
        unsafe {
            self.validate_device(pci)?;
            let state = DefaultSize::new(policy, nv_rs_core::gpu::RuntimeVariant::PfMonolithic)
                .map_err(Error::Setup)?;
            self.default_size = Some(state);
            let gpu = self.gpu.as_ref().ok_or(Error::State)?;
            let mut registers = gpu.lock_register_io().map_err(Error::Gpu)?;
            let entries = self
                .default_size
                .as_mut()
                .ok_or(Error::State)?
                .issue(&mut registers)
                .map_err(Error::Setup)?;
            // Keep operation/removal serialization through allocation as well: no
            // other setup may change the capacity between observation and backing.
            let result = self.prepare_backing(pci, bits, entries);
            drop(registers);
            result
        }
    }
    pub fn default_size_progress(&self) -> Option<&DefaultSize> {
        self.default_size.as_ref()
    }
    fn validate_device(&self, pci: *mut c_void) -> Result<(), Error> {
        let gpu = self.gpu.as_ref().ok_or(Error::State)?;
        if !gpu.matches_pci(pci) {
            return Err(Error::ForeignDevice);
        }
        if gpu.identity().map_err(Error::Gpu)? != (0x14, 0) {
            return Err(Error::Unsupported);
        }
        Ok(())
    }
    unsafe fn prepare_backing(
        &mut self,
        pci: *mut c_void,
        bits: u32,
        entries: u32,
    ) -> Result<(), Error> {
        // SAFETY: Called only from `prepare`/`prepare_default` with verified `gpu.matches_pci(pci)`;
        // process context and `Storage<R>` alignment are verified before `nv_rs_clock_store_alloc`,
        // every header field is initialized via raw writes before `prepare_in_place`, and `raw` is
        // uniquely owned by `self.backing`.
        unsafe {
            self.validate_device(pci)?;
            if !nv_rs_clock_store_process_context() {
                return Err(Error::Memory(-11));
            }
            // The shared C allocator guarantees pointer-size alignment. A future
            // over-aligned register owner needs a genuinely aligned allocator.
            if mem::align_of::<Storage<R>>() > mem::align_of::<usize>() {
                return Err(Error::Memory(-22));
            }
            let pointer = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<Storage<R>>()).cast::<Storage<R>>(),
            )
            .ok_or(Error::Memory(-12))?;
            let raw = pointer.as_ptr();
            ptr::addr_of_mut!((*raw).initialized).write(false);
            ptr::addr_of_mut!((*raw).closed).write(false);
            ptr::addr_of_mut!((*raw).registers).write(None);
            self.backing = Some(pointer);
            let backend = LinuxDma::from_owned_pci(pci, bits)
                .map_err(|e| Error::Backing(fault_ring::Error::Dma(e)))?;
            // prepare_in_place establishes a valid ring before every fallible DMA
            // operation. This stable storage avoids large compiler-generated owner
            // copies and remains retained through partial failure and cleanup retry.
            (*raw).initialized = true;
            LinuxFaultRing::<R>::prepare_in_place(
                ptr::addr_of_mut!((*raw).ring).cast(),
                backend,
                entries,
            )
            .map_err(Error::Backing)?;
            // If removal began during allocation, expose no successful prepared owner.
            // The complete backing/lease stays in the returned failure for cleanup.
            self.available()?;
            Ok(())
        }
    }
    pub(super) fn gpu_reference(&self) -> Result<GpuLease, Error> {
        self.available()?;
        self.gpu
            .as_ref()
            .ok_or(Error::State)?
            .try_clone()
            .map_err(Error::Gpu)
    }
    fn available(&self) -> Result<(), Error> {
        self.gpu
            .as_ref()
            .ok_or(Error::State)?
            .identity()
            .map_err(Error::Gpu)?;
        Ok(())
    }
    /// # Safety
    /// Same selected register/access policy, active module, sleepable process
    /// context (no spinlock or RCU read-side section), task-local Drop, and
    /// lock-ordering requirements as `GpuLease::lock_register_io`.
    /// This new BAR2 owner is exclusive and the operation lock is not held yet.
    pub(super) unsafe fn bar2_registers(&self) -> Result<crate::gpu::LockedGpuRegisters, Error> {
        // SAFETY: Caller upholds `bar2_registers`'s `# Safety` contract, which forwards every
        // `GpuLease::lock_register_io` precondition.
        unsafe {
            self.unpublished_extent()?;
            self.gpu
                .as_ref()
                .ok_or(Error::State)?
                .lock_register_io()
                .map_err(Error::Gpu)
        }
    }
    pub(super) fn flush_bar2_cpu_writes(&mut self) -> Result<(), Error> {
        self.available()?;
        self.backing_mut()
            .ok_or(Error::State)?
            .flush_unpublished_cpu_writes()
            .map_err(Error::Backing)
    }
    pub(super) fn unpublished_logical_bytes(&self) -> Result<u64, Error> {
        self.unpublished_extent()?;
        Ok(self.backing_ref().ok_or(Error::State)?.logical_bytes())
    }
    pub(super) fn unpublished_extent(&self) -> Result<(u64, u64), Error> {
        self.available()?;
        self.backing_ref()
            .ok_or(Error::State)?
            .unpublished_extent()
            .map_err(Error::Backing)
    }
    /// # Safety
    /// The enclosing BAR2 candidate retains this owner until this newly owned
    /// context closes, and serializes its allocation/removal policy as in prepare.
    pub(super) unsafe fn bar2_table_backend(
        &self,
        pci: *mut c_void,
        bits: u32,
    ) -> Result<LinuxDma, Error> {
        // SAFETY: `self.validate_device(pci)` verifies `pci` matches the live `gpu` lease and
        // caller upholds `bar2_table_backend`'s `# Safety` lifetime/serialization contract.
        unsafe {
            self.validate_device(pci)?;
            self.unpublished_extent()?;
            LinuxDma::from_owned_pci(pci, bits)
                .map_err(|e| Error::Backing(fault_ring::Error::Dma(e)))
        }
    }
    pub fn dma_address(&self) -> Result<u64, Error> {
        self.available()?;
        self.backing_ref()
            .ok_or(Error::State)?
            .dma_address()
            .map_err(Error::Backing)
    }
    /// # Safety
    /// All LinuxFaultRing::activate hardware/protocol/IRQ/serialization conditions
    /// apply. The supplied register authority belongs to this exact GPU. This
    /// wrapper's GPU lease does not replace the operation lock, register ownership
    /// or interrupt-source lifetime. Activation cannot race removal.
    pub unsafe fn activate(&mut self, registers: R) -> Result<(), (Error, R)> {
        // SAFETY: Caller upholds `activate`'s `# Safety` contract, which forwards all
        // `LinuxFaultRing::activate` hardware, IRQ, and serialization invariants.
        unsafe {
            if let Err(error) = self.available() {
                return Err((error, registers));
            }
            let Some(backing) = self.backing_mut() else {
                return Err((Error::State, registers));
            };
            backing
                .activate(registers)
                .map_err(|(e, r)| (Error::Backing(e), r))
        }
    }
    /// Only for an owner whose backing has never been activated. No live GPU or
    /// IRQ quiescence is inferred. A partial failure keeps GPU/module lease held.
    pub fn close_unpublished(&mut self) -> Result<(), Error> {
        if self.gpu.is_none() {
            return Err(Error::State);
        }
        if let Some(mut pointer) = self.backing {
            // SAFETY: `pointer` is uniquely owned by `self.backing` and `&mut self` ensures
            // exclusive access to the initialized `Storage<R>` header.
            let storage = unsafe { pointer.as_mut() };
            if storage.registers.is_some() {
                return Err(Error::State);
            }
            if storage.initialized && !storage.closed {
                // SAFETY: `storage.initialized && !storage.closed` guarantees `storage.ring` was
                // initialized by `prepare_in_place` and has not yet been closed.
                unsafe { storage.ring.assume_init_mut() }
                    .close_unpublished()
                    .map_err(Error::Backing)?;
                storage.closed = true;
            }
        }
        self.release_storage()?;
        self.release_gpu();
        Ok(())
    }
    /// # Safety
    /// Prove producer disable, removal of hardware references and completion of
    /// all DMA writes, plus IRQ/thread/deferred synchronization as required by
    /// LinuxFaultRing::close_after_quiescence. Removal flags do not prove this.
    /// Caller retains copied/failed packets from Ring::into_retained_parts.
    /// Final lease release executes in a live module context. Failed cleanup
    /// retains backing/register owner/GPU lease and may be explicitly retried.
    pub unsafe fn close_after_quiescence(&mut self) -> Result<Option<R>, Error> {
        // SAFETY: `self.backing` is uniquely owned and `&mut self` grants exclusive access;
        // `storage.ring` is initialized when `storage.initialized && !storage.closed`, and caller
        // upholds `close_after_quiescence`'s `# Safety` quiescence and module-context contract.
        unsafe {
            if self.gpu.is_none() {
                return Err(Error::State);
            }
            if let Some(mut pointer) = self.backing {
                let storage = pointer.as_mut();
                if storage.initialized && !storage.closed {
                    let registers = storage
                        .ring
                        .assume_init_mut()
                        .close_after_quiescence()
                        .map_err(Error::Backing)?;
                    storage.registers = registers.map(ManuallyDrop::new);
                    storage.closed = true;
                }
            }
            let registers = self.release_storage()?;
            self.release_gpu();
            Ok(registers)
        }
    }
    fn backing_ref(&self) -> Option<&LinuxFaultRing<R>> {
        // SAFETY: `self.backing` is uniquely owned by `self` and lives for `&self`.
        let storage = unsafe { self.backing?.as_ref() };
        if !storage.initialized || storage.closed {
            return None;
        }
        // SAFETY: `storage.initialized && !storage.closed` guarantees `storage.ring` is live.
        Some(unsafe { storage.ring.assume_init_ref() })
    }
    fn backing_mut(&mut self) -> Option<&mut LinuxFaultRing<R>> {
        let mut pointer = self.backing?;
        // SAFETY: `self.backing` is uniquely owned by `self` and `&mut self` grants exclusivity.
        let storage = unsafe { pointer.as_mut() };
        if !storage.initialized || storage.closed {
            return None;
        }
        // SAFETY: `storage.initialized && !storage.closed` guarantees `storage.ring` is live.
        Some(unsafe { storage.ring.assume_init_mut() })
    }
    fn release_storage(&mut self) -> Result<Option<R>, Error> {
        let Some(mut pointer) = self.backing else {
            return Ok(None);
        };
        // SAFETY: Pure context-query C helper with no pointer preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(Error::Memory(-11));
        }
        // SAFETY: `pointer` is uniquely owned by `self.backing` and `&mut self` grants exclusivity.
        let storage = unsafe { pointer.as_mut() };
        if storage.initialized && !storage.closed {
            return Err(Error::State);
        }
        let registers = storage.registers.take();
        // SAFETY: Process context was checked above, `pointer` came from `nv_rs_clock_store_alloc`,
        // `storage.ring` is closed (or uninitialized), and `self.backing` is cleared on success.
        let code = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
        if code != 0 {
            storage.registers = registers;
            return Err(Error::Memory(code));
        }
        self.backing = None;
        Ok(registers.map(ManuallyDrop::into_inner))
    }
    fn release_gpu(&mut self) {
        if let Some(gpu) = self.gpu.take() {
            drop(ManuallyDrop::into_inner(gpu));
        }
    }
    fn live_backing(&mut self) -> Result<&mut LinuxFaultRing<R>, NvStatus> {
        self.available().map_err(|_| NvStatus(0x40))?;
        self.backing_mut().ok_or(NvStatus(0x40))
    }
}
impl<R: FaultRegisters> Backing for FaultOwner<R> {
    fn entries(&self) -> u32 {
        self.backing_ref().map_or(0, Backing::entries)
    }
    fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
        self.live_backing()?.clear_nonreplayable_interrupt()
    }
    fn header(&mut self, index: u32) -> Result<u32, NvStatus> {
        self.live_backing()?.header(index)
    }
    fn acquire_payload(&mut self, index: u32) -> Result<(), NvStatus> {
        self.live_backing()?.acquire_payload(index)
    }
    fn packet(&mut self, index: u32) -> Result<Packet, NvStatus> {
        self.live_backing()?.packet(index)
    }
    fn clear_packet(&mut self, index: u32) -> Result<(), NvStatus> {
        self.live_backing()?.clear_packet(index)
    }
    fn release_writes(&mut self) -> Result<(), NvStatus> {
        self.live_backing()?.release_writes()
    }
    fn publish_get(&mut self, index: u32) -> Result<(), NvStatus> {
        self.live_backing()?.publish_get(index)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::mem::MaybeUninit;
    use nv_rs_core::mmu::fault_setup;
    use std::boxed::Box;
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_event_process(value: bool);
        fn fixture_fault_cpu_fail_alloc(value: bool);
        fn fixture_fault_cpu_fail_free(count: u32);
        fn fixture_fault_cpu_live() -> u32;
        fn fixture_live_dma() -> u32;
        fn fixture_small_vm_produce(address: u64, index: u32, value: u32) -> i32;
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
            // SAFETY: Resets process-global host mock toggles between serialized kernel-unit tests.
            unsafe {
                fixture_event_process(true);
                fixture_fault_cpu_fail_alloc(false);
                fixture_fault_cpu_fail_free(0);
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

    #[derive(Debug, Default)]
    struct MockRegs {
        cleared: usize,
        published: Vec<u32>,
    }

    impl FaultRegisters for MockRegs {
        fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
            self.cleared += 1;
            Ok(())
        }

        fn publish_get(&mut self, index: u32) -> Result<(), NvStatus> {
            self.published.push(index);
            Ok(())
        }
    }

    struct OwnerGuard<R>(FaultOwner<R>);

    impl<R> core::ops::Deref for OwnerGuard<R> {
        type Target = FaultOwner<R>;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl<R> core::ops::DerefMut for OwnerGuard<R> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl<R> Drop for OwnerGuard<R> {
        fn drop(&mut self) {
            // SAFETY: Host mock has no hardware fault producer; unwind closes any retained ring.
            let _ = unsafe { self.0.close_after_quiescence() };
        }
    }

    #[test]
    fn prepare_rejects_foreign_unsupported_context_alloc_dma_and_invalid_entry_errors() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5);
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03);

        // Foreign PCI -> Error::ForeignDevice.
        // SAFETY: Deliberately pairs GV100 lease with GP106 PCI handle.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gv100.lease(), gp106.pci, 32, 8) } {
                Ok(_) => panic!("foreign PCI must fail"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(err, Error::ForeignDevice);
        assert_eq!(owner.close_unpublished(), Ok(()));
        assert_eq!(owner.close_unpublished(), Err(Error::State));

        // Non-GV100 GPU (GP106) -> Error::Unsupported.
        // SAFETY: Valid mock GP106 lease and matching PCI handle.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gp106.lease(), gp106.pci, 32, 8) } {
                Ok(_) => panic!("GP106 must be unsupported"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(err, Error::Unsupported);
        assert_eq!(owner.close_unpublished(), Ok(()));

        // Non-process context -> Error::Memory(-11).
        // SAFETY: Simulates non-process context.
        unsafe { fixture_event_process(false) };
        // SAFETY: Valid mock GV100 lease and matching PCI handle.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gv100.lease(), gv100.pci, 32, 8) } {
                Ok(_) => panic!("non-process context must fail"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(err, Error::Memory(-11));
        // SAFETY: Restores process context before closing retained owner.
        unsafe { fixture_event_process(true) };
        assert_eq!(owner.close_unpublished(), Ok(()));

        // CPU storage allocation OOM -> Error::Memory(-12).
        // SAFETY: Simulates clock-store CPU alloc OOM.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        // SAFETY: Valid mock GV100 lease and matching PCI handle.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gv100.lease(), gv100.pci, 32, 8) } {
                Ok(_) => panic!("CPU alloc OOM must fail"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(err, Error::Memory(-12));
        // SAFETY: Restores CPU allocator.
        unsafe { fixture_fault_cpu_fail_alloc(false) };
        assert_eq!(owner.close_unpublished(), Ok(()));

        // Mismatched DMA mask (40 vs 32) retains Storage allocation until close_unpublished().
        // SAFETY: Valid mock GV100 lease and matching PCI handle with mismatched DMA bits.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gv100.lease(), gv100.pci, 40, 8) } {
                Ok(_) => panic!("mismatched DMA bits must fail"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(
            err,
            Error::Backing(fault_ring::Error::Dma(nv_rs_core::dma::BackendError(-16)))
        );
        // SAFETY: Verifies `Storage<R>` allocation is retained before close_unpublished().
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 1);
        assert_eq!(owner.close_unpublished(), Ok(()));
        // SAFETY: Confirms `Storage<R>` allocation was freed.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);

        // Zero entries rejected by LinuxFaultRing::prepare_in_place and cleaned up cleanly.
        // SAFETY: Valid mock GV100 lease and matching PCI handle.
        let (err, owner) =
            match unsafe { FaultOwner::<MockRegs>::prepare(gv100.lease(), gv100.pci, 32, 0) } {
                Ok(_) => panic!("zero entries must fail"),
                Err(pair) => pair,
            };
        let mut owner = OwnerGuard(owner);
        assert_eq!(err, Error::Backing(fault_ring::Error::Invalid));
        assert_eq!(owner.close_unpublished(), Ok(()));
        // SAFETY: Confirms zero leaked DMA and CPU storage allocations.
        unsafe {
            assert_eq!(fixture_live_dma(), 0);
            assert_eq!(fixture_fault_cpu_live(), 0);
        }
    }

    #[test]
    fn prepare_default_and_activated_lifecycle_cover_backing_removal_and_close_retry() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5);

        // Busy fault-size register (bit 31 set) returns Setup(Busy) and retains progress.
        // SAFETY: Seeds mock fault-size register 0x100e34 with bit 31 set (active producer).
        unsafe { fixture_mmio_set(0x100e34, 0x8000_0040) };
        // SAFETY: Valid mock GV100 lease and matching PCI handle.
        let (err, owner) = match unsafe {
            FaultOwner::<MockRegs>::prepare_default(
                gv100.lease(),
                gv100.pci,
                32,
                SizePolicy::HardwareDefault,
            )
        } {
            Ok(_) => panic!("busy fault-size register must fail"),
            Err(pair) => pair,
        };
        let mut busy_owner = OwnerGuard(owner);
        assert_eq!(err, Error::Setup(fault_setup::Error::Busy));
        assert!(busy_owner.default_size_progress().is_some());
        assert_eq!(busy_owner.close_unpublished(), Ok(()));

        // Idle fault-size register with 64 entries succeeds via prepare_default.
        // SAFETY: Seeds mock fault-size register 0x100e34 with idle 64-entry default count.
        unsafe { fixture_mmio_set(0x100e34, 64) };
        // SAFETY: Valid mock GV100 lease and matching PCI handle.
        let mut owner = OwnerGuard(
            match unsafe {
                FaultOwner::<MockRegs>::prepare_default(
                    gv100.lease(),
                    gv100.pci,
                    32,
                    SizePolicy::HardwareDefault,
                )
            } {
                Ok(owner) => owner,
                Err((err, owner)) => {
                    let _guard = OwnerGuard(owner);
                    panic!("prepare_default failed: {err:?}");
                }
            },
        );
        assert!(owner.default_size_progress().is_some());
        assert_eq!(owner.entries(), 64);
        assert_eq!(owner.unpublished_logical_bytes(), Ok(64 * 32));
        let dma = owner.dma_address().expect("dma_address");
        let (ext_dma, ext_bytes) = owner.unpublished_extent().expect("unpublished_extent");
        assert!(dma != 0 && dma & 4095 == 0);
        assert_eq!(ext_dma, dma);
        assert!(ext_bytes >= 64 * 32);
        assert_eq!(owner.flush_bar2_cpu_writes(), Ok(()));
        let cloned_gpu = owner.gpu_reference().expect("gpu_reference");
        drop(cloned_gpu);

        // Activate with MockRegs and verify Backing methods forward cleanly.
        // SAFETY: Host mock has no hardware fault producer or racing IRQ.
        assert!(unsafe { owner.activate(MockRegs::default()) }.is_ok());
        assert_eq!(owner.clear_nonreplayable_interrupt(), Ok(()));
        // Empty entry 0 has valid bit clear, so acquire_payload rejects it.
        assert_eq!(owner.header(0), Ok(0));
        assert_eq!(owner.acquire_payload(0), Err(NvStatus(0x40)));
        // Produce a valid 32-byte fault packet at entry 0 (word 0 payload, word 7 valid bit).
        // SAFETY: `dma` is the live coherent fault-ring DMA buffer owned by `owner`.
        unsafe {
            assert_eq!(fixture_small_vm_produce(dma, 0, 0x1234_5678), 0);
            assert_eq!(fixture_small_vm_produce(dma, 7, 0x8000_0001), 0);
        }
        assert_eq!(owner.header(0), Ok(0x8000_0001));
        assert_eq!(owner.acquire_payload(0), Ok(()));
        assert_eq!(
            owner.packet(0),
            Ok(Packet([0x1234_5678, 0, 0, 0, 0, 0, 0, 0x8000_0001]))
        );
        assert_eq!(owner.clear_packet(0), Ok(()));
        assert_eq!(owner.release_writes(), Ok(()));
        assert_eq!(owner.header(0), Ok(0));
        assert_eq!(owner.publish_get(5), Ok(()));

        // Activated owner refuses close_unpublished.
        assert!(matches!(owner.close_unpublished(), Err(Error::Backing(_))));

        // Marking GPU removed blocks dma_address and Backing operations.
        gv100.mark_removed();
        assert_eq!(owner.dma_address(), Err(Error::Gpu(-19)));
        assert_eq!(owner.header(0), Err(NvStatus(0x40)));
        assert_eq!(owner.publish_get(6), Err(NvStatus(0x40)));

        // Inject one storage free failure: close_after_quiescence closes the ring, preserves
        // returned registers + storage, rejects close_unpublished, and succeeds on retry.
        // SAFETY: Injects one failure in `nv_rs_clock_store_free`.
        unsafe { fixture_fault_cpu_fail_free(1) };
        // SAFETY: Host mock has no hardware producer; exercises storage-free retry path.
        assert!(matches!(
            unsafe { owner.close_after_quiescence() },
            Err(Error::Memory(_))
        ));
        // SAFETY: Verifies `Storage<R>` remains allocated until retry completes.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 1);
        assert_eq!(owner.close_unpublished(), Err(Error::State));
        // SAFETY: Retries close_after_quiescence after clearing injected free failure.
        let regs = unsafe { owner.close_after_quiescence() }
            .expect("retry close_after_quiescence should succeed")
            .expect("activated registers returned");
        assert_eq!(regs.cleared, 1);
        assert_eq!(regs.published, std::vec![5]);
        // Second close_after_quiescence after GPU release returns Error::State.
        // SAFETY: Verifies closed owner returns Error::State.
        assert_eq!(
            unsafe { owner.close_after_quiescence() }.err(),
            Some(Error::State)
        );
        // SAFETY: Confirms zero leaked DMA and CPU storage allocations.
        unsafe {
            assert_eq!(fixture_live_dma(), 0);
            assert_eq!(fixture_fault_cpu_live(), 0);
        }
    }
}
