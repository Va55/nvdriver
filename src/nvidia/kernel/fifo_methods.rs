//! Actual SYS method-buffer backing and retained same-root BAR2 mapping attempts.
//! No mapper is implemented here: it must be the genuine owned global BAR2 root,
//! not the ordinary per-channel VM or a replacement root for this allocation.
use crate::{
    dma::LinuxDma,
    gpu::{GpuLease, LockedGpuRegisters},
};
use core::{ffi::c_void, mem::ManuallyDrop};
use nv_rs_abi::NvStatus;
use nv_rs_core::dma::{self, Constraints, DeviceMapping, Handle, Manager, Pin, PinKind};
#[path = "../src/fifo/methods.rs"]
mod policy;
pub struct MapAttempt<M> {
    pub status: Result<(), NvStatus>,
    pub mapping: Option<M>,
}
/// # Safety
/// Own a reference to the actual same-GPU BAR2 root and its serialization. Every
/// Each insertion reserves a stable nonoverlapping range in that same root;
/// partial insertion returns its cleanup owner in MapAttempt.mapping; None on
/// error means no residual PTE/mapping. Successful remove completes real PTE/TLB
/// retirement before backing unpin. Use the exact ordinary SYS NV_MEMORY_CACHED,
///4KiB AT_GPU page-size, invisible BAR2 flags0/gfidPF mapping policy. Recover
/// its actual PTE cache/volatility route; coherent CPU DMA is not a substitute
/// for that GPU mapping policy. insert/remove reuse the borrowed operation
/// guard and MUST NOT reacquire it. A None removal guard permits only provably
/// unpublished/unbound CPU retirement; required live TLB work must fail rather
/// than be skipped. matches_gpu/address/close are CPU metadata/reference-only
/// and never acquire the operation mutex or destroy the shared hardware root.
/// No default readiness/success implementation.
/// close releases this provider reference only after its mappings are gone; it
/// must not tear down the shared fault/BAR2 root used by other consumers.
pub unsafe trait Bar2Mapper {
    type Mapping;
    fn matches_gpu(&self, gpu: &GpuLease) -> bool;
    /// # Safety
    /// backing is the actual same-GPU coherent DMA mapping and its owner keeps
    /// a mapping pin until this attempt is fully removed. No CPU pointer/PA alias.
    unsafe fn insert_system_coherent(
        &mut self,
        backing: DeviceMapping,
        operation: &mut LockedGpuRegisters,
    ) -> MapAttempt<Self::Mapping>;
    fn address(&self, mapping: &Self::Mapping) -> Result<u64, NvStatus>;
    /// # Safety
    /// All possible hardware consumers of this mapping are quiescent. Successful
    /// return must still complete actual PTE retirement and TLB invalidation.
    unsafe fn remove(
        &mut self,
        mapping: &mut Self::Mapping,
        operation: Option<&mut LockedGpuRegisters>,
    ) -> Result<(), NvStatus>;
    fn close(&mut self) -> Result<(), NvStatus>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Gpu(i32),
    Dma(dma::Error),
    Backend(dma::BackendError),
    Mapping(NvStatus),
    Address,
    Instance(crate::small_vm::Error),
}
fn checked_address(address: u64, bytes: u32) -> Result<u64, Error> {
    if address == 0
        || address & 4095 != 0
        || address
            .checked_add(u64::from(bytes))
            .is_none_or(|end| end > 1u64 << 49)
    {
        Err(Error::Address)
    } else {
        Ok(address)
    }
}
pub struct Failure<M: Bar2Mapper> {
    pub error: Error,
    pub owner: MethodBuffers<M>,
}
pub struct MethodBuffers<M: Bar2Mapper> {
    pool: Option<Manager<LinuxDma, 2>>,
    unmanaged: Option<LinuxDma>,
    handles: [Option<Handle>; 2],
    pins: [Option<Pin>; 2],
    mappings: [Option<M::Mapping>; 2],
    mapper: Option<ManuallyDrop<M>>,
    allocated: bool,
    mapped: [bool; 2],
    published: bool,
    closing: bool,
    closed: bool,
    bytes: u32,
    gpu: Option<ManuallyDrop<GpuLease>>,
}
impl<M: Bar2Mapper> MethodBuffers<M> {
    /// # Safety
    /// Factory has selected the original ordinary GV100 PF-monolithic SYS cached
    /// fault-method-buffer path from actual runtime/instLocOverrides3 policy.
    /// pce_mask is the actual selected CE EngineInfo+28 cached field. pci is the
    /// matching retained driver PCI lease; this owner belongs outside KernelGpu
    /// or its parent must explicitly close it before dropping its driver base.
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding this GPU's
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order.
    #[allow(clippy::result_large_err)] // retains actual partial mappings, DMA and module ownership
    pub unsafe fn prepare_system(
        gpu: GpuLease,
        pci: *mut c_void,
        bits: u8,
        pce_mask: u16,
        mapper: M,
    ) -> Result<Self, Failure<M>> {
        // SAFETY: Caller upholds `prepare_system`'s `# Safety` contract (retained driver PCI
        // lease, active module and sleepable process context with no spinlock/RCU read-side
        // section or recursive operation mutex, consistent lock order), forwarded to `owner.prepare`.
        unsafe {
            let mut owner = Self {
                pool: None,
                unmanaged: None,
                handles: [None; 2],
                pins: [None, None],
                mappings: [None, None],
                mapper: Some(ManuallyDrop::new(mapper)),
                allocated: false,
                mapped: [false; 2],
                published: false,
                closing: false,
                closed: false,
                bytes: policy::buffer_bytes(pce_mask),
                gpu: Some(ManuallyDrop::new(gpu)),
            };
            let result = owner.prepare(pci, bits);
            match result {
                Ok(()) => Ok(owner),
                Err(error) => Err(Failure { error, owner }),
            }
        }
    }
    unsafe fn prepare(&mut self, pci: *mut c_void, bits: u8) -> Result<(), Error> {
        // SAFETY: Called only from `prepare_system` with verified PCI/GPU ownership, active
        // module and sleepable process context without spinlock/RCU or recursive operation lock;
        // `_operation` is dropped before returning on this task, and `pci` is checked against
        // `gpu` before `LinuxDma::from_owned_pci`.
        unsafe {
            let gpu = self.gpu.as_ref().ok_or(Error::State)?;
            if !gpu.matches_pci(pci) || !self.mapper.as_ref().ok_or(Error::State)?.matches_gpu(gpu)
            {
                return Err(Error::Gpu(-22));
            }
            if gpu.identity().map_err(Error::Gpu)? != (0x14, 0) || !(32..=40).contains(&bits) {
                return Err(Error::Gpu(-95));
            }
            let _operation = gpu.lock_register_io().map_err(Error::Gpu)?;
            let backend = LinuxDma::from_owned_pci(pci, u32::from(bits)).map_err(Error::Backend)?;
            self.pool = Some(
                match Manager::new_retaining(
                    backend,
                    Constraints {
                        dma_bits: bits,
                        max_segment_bytes: 0x7000,
                        segment_boundary_mask: u64::MAX,
                    },
                ) {
                    Ok(pool) => pool,
                    Err((error, backend)) => {
                        self.unmanaged = Some(backend);
                        return Err(Error::Dma(error));
                    }
                },
            );
            let pool = self.pool.as_mut().ok_or(Error::State)?;
            for queue in 0..policy::RUNQUEUES {
                let handle = match pool.allocate(u64::from(self.bytes), 4096) {
                    Ok(h) => h,
                    Err(f) => {
                        self.handles[queue] = f.retained;
                        return Err(Error::Dma(f.error));
                    }
                };
                self.handles[queue] = Some(handle);
                for offset in (0..u64::from(self.bytes)).step_by(64) {
                    pool.write_cpu(handle, offset, &[0; 64])
                        .map_err(Error::Dma)?;
                }
                pool.flush_system_memory(handle).map_err(Error::Dma)?;
            }
            self.allocated = true;
            Ok(())
        }
    }
    /// Source580 maps lazily for the requested runqueue after allocating both
    /// buffers. Caller must not already hold the GPU operation lock.
    ///
    /// # Safety
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding this GPU's
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order (matching `GpuLease::lock_register_io`).
    pub unsafe fn map_queue(&mut self, queue: usize) -> Result<(), Error> {
        let gpu = self.gpu.as_ref().ok_or(Error::State)?;
        // SAFETY: Caller upholds `map_queue`'s `# Safety` contract (active module and sleepable
        // process context with no spinlock/RCU read-side section or recursive GPU operation mutex,
        // consistent lock order), and `operation` is dropped on this task before returning.
        let mut operation = unsafe { gpu.lock_register_io() }.map_err(Error::Gpu)?;
        self.map_queue_with_operation(queue, &mut operation)
    }
    pub fn map_queue_with_operation(
        &mut self,
        queue: usize,
        operation: &mut LockedGpuRegisters,
    ) -> Result<(), Error> {
        let gpu = self.gpu.as_ref().ok_or(Error::State)?;
        if !operation.matches_gpu(gpu)
            || !self.mapper.as_ref().ok_or(Error::State)?.matches_gpu(gpu)
        {
            return Err(Error::Gpu(-22));
        }
        gpu.identity().map_err(Error::Gpu)?;
        if queue >= policy::RUNQUEUES || !self.allocated || self.closing || self.closed {
            return Err(Error::State);
        }
        if self.mapped[queue] {
            return self.bar2_address(queue).map(|_| ());
        }
        // Adding a new runqueue after consumer publication requires the full
        // live group/channel transaction, outside this first-native subset.
        if self.published {
            return Err(Error::State);
        }
        // A failed partial insertion remains owned and must be retired through
        // close/recovery before attempting a replacement mapping.
        if self.mappings[queue].is_some() {
            return Err(Error::State);
        }
        let pool = self.pool.as_mut().ok_or(Error::State)?;
        let handle = self.handles[queue].ok_or(Error::State)?;
        let descriptor = pool
            .info(handle)
            .map_err(Error::Dma)?
            .mapping
            .ok_or(Error::State)?;
        if self.pins[queue].is_none() {
            self.pins[queue] = Some(pool.pin(handle, PinKind::GpuMapping).map_err(Error::Dma)?);
        }
        let mapper = self.mapper.as_mut().ok_or(Error::State)?;
        // SAFETY: `descriptor` is this GPU's coherent DMA mapping from `self.pool`,
        // `self.pins[queue]` retains a `PinKind::GpuMapping` pin until `remove` succeeds in
        // `close_inner`, and `operation`/`mapper` were verified to match `gpu`.
        let attempt = unsafe { mapper.insert_system_coherent(descriptor, operation) };
        self.mappings[queue] = attempt.mapping;
        attempt.status.map_err(Error::Mapping)?;
        let address = mapper
            .address(self.mappings[queue].as_ref().ok_or(Error::State)?)
            .map_err(Error::Mapping)?;
        checked_address(address, self.bytes)?;
        self.mapped[queue] = true;
        Ok(())
    }
    pub fn bytes_per_queue(&self) -> u32 {
        self.bytes
    }
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        !self.closed && self.gpu.as_ref().is_some_and(|owner| owner.same_owner(gpu))
    }
    pub fn bar2_address(&self, queue: usize) -> Result<u64, Error> {
        if queue >= policy::RUNQUEUES
            || !self.allocated
            || !self.mapped[queue]
            || self.closing
            || self.closed
        {
            return Err(Error::State);
        }
        let gpu = self.gpu.as_ref().ok_or(Error::State)?;
        gpu.identity().map_err(Error::Gpu)?;
        let mapper = self.mapper.as_ref().ok_or(Error::State)?;
        if !mapper.matches_gpu(gpu) {
            return Err(Error::Gpu(-22));
        }
        let address = mapper
            .address(self.mappings[queue].as_ref().ok_or(Error::State)?)
            .map_err(Error::Mapping)?;
        checked_address(address, self.bytes)
    }
    /// Mark before the first possibly-visible channel/context bind store.
    pub fn mark_gpu_visible(&mut self) -> Result<(), Error> {
        if !self.allocated
            || !self.mapped.iter().any(|mapped| *mapped)
            || self.closing
            || self.closed
        {
            return Err(Error::State);
        }
        for queue in 0..policy::RUNQUEUES {
            if self.mapped[queue] {
                self.bar2_address(queue)?;
            }
        }
        self.published = true;
        Ok(())
    }
    /// # Safety
    /// All channel/runlist/engine/IRQ/deferred references and BAR2 fetches using
    /// these buffers are quiescent. A semaphore or runlist acceptance is not this proof.
    pub unsafe fn mark_quiescent(&mut self) {
        self.published = false;
    }
    /// Failure preserves partial BAR2 owners/pins/DMA and the actual GPU/module
    /// pin for retry. Provider close happens while module ownership is still held.
    /// Caller must not already hold the GPU operation mutex; use
    /// close_with_operation when closing inside a parent's owned operation.
    ///
    /// # Safety
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding this GPU's
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order (matching `GpuLease::lock_register_io`).
    pub unsafe fn close(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if self.published {
            return Err(Error::State);
        }
        let mut operation = match self.gpu.as_ref() {
            // SAFETY: Caller upholds `close`'s `# Safety` contract (active module and sleepable
            // process context with no spinlock/RCU read-side section or recursive GPU operation
            // mutex, consistent lock order), and `operation` is dropped on this task before
            // returning.
            Some(gpu) => match unsafe { gpu.lock_register_io() } {
                Ok(operation) => Some(operation),
                Err(-19) => None,
                Err(error) => return Err(Error::Gpu(error)),
            },
            None => None,
        };
        self.close_inner(operation.as_mut())
    }
    pub fn close_with_operation(
        &mut self,
        operation: &mut LockedGpuRegisters,
    ) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if !self
            .gpu
            .as_ref()
            .is_some_and(|gpu| operation.matches_gpu(gpu))
        {
            return Err(Error::Gpu(-22));
        }
        self.close_inner(Some(operation))
    }
    fn close_inner(&mut self, mut operation: Option<&mut LockedGpuRegisters>) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if self.published {
            return Err(Error::State);
        }
        self.closing = true;
        self.allocated = false;
        for queue in (0..policy::RUNQUEUES).rev() {
            if let Some(mapping) = self.mappings[queue].as_mut() {
                // SAFETY: `self.published` was verified `false` above (either never published or
                // caller proved hardware quiescence via `mark_quiescent`), satisfying `remove`.
                unsafe {
                    self.mapper
                        .as_mut()
                        .ok_or(Error::State)?
                        .remove(mapping, operation.as_deref_mut())
                }
                .map_err(Error::Mapping)?;
                self.mappings[queue] = None;
                self.mapped[queue] = false;
            }
            if let Some(pin) = self.pins[queue].take() {
                if let Err(failure) = self.pool.as_mut().ok_or(Error::State)?.unpin(pin) {
                    self.pins[queue] = Some(failure.pin);
                    return Err(Error::Dma(failure.error));
                }
            }
        }
        if let Some(pool) = self.pool.as_mut() {
            pool.release_all().map_err(Error::Dma)?;
            pool.backend_mut_if_empty()
                .map_err(Error::Dma)?
                .close_in_place()
                .map_err(Error::Backend)?;
            self.pool = None;
        }
        if let Some(backend) = self.unmanaged.as_mut() {
            backend.close_in_place().map_err(Error::Backend)?;
            self.unmanaged = None;
        }
        if let Some(mapper) = self.mapper.as_mut() {
            mapper.close().map_err(Error::Mapping)?;
            // SAFETY: `mapper.close()` succeeded above and `self.mapper` is cleared immediately
            // below, so the `ManuallyDrop` value is dropped at most once.
            unsafe {
                ManuallyDrop::drop(mapper);
            }
            self.mapper = None;
        }
        if let Some(mut gpu) = self.gpu.take() {
            // SAFETY: `gpu` was moved out via `take()` after all mappings, DMA pools, and
            // `mapper` closed, and is dropped at most once.
            unsafe {
                ManuallyDrop::drop(&mut gpu);
            }
        }
        self.closed = true;
        Ok(())
    }
}
// No implicit cleanup: mapper/lease use ManuallyDrop and the DMA context's
// explicit cleanup contract retains unclosed resources, including partial maps.
impl<M: Bar2Mapper> Drop for MethodBuffers<M> {
    fn drop(&mut self) {
        // Mapping tokens may themselves own root references. Dropping an active
        // token could retire mappings too early; preserve it with all DMA/module
        // resources unless explicit close has already removed it successfully.
        for mapping in &mut self.mappings {
            if let Some(owner) = mapping.take() {
                core::mem::forget(owner);
            }
        }
    }
}
/// Write the actual mapped BAR2 address into this same GPU's unpublished
/// channel instance; DMA addresses and ordinary SmallVm VAs cannot enter here.
pub fn bind_to_ramfc<M: Bar2Mapper>(
    vm: &mut crate::small_vm::SmallVm,
    gpu: &GpuLease,
    buffers: &MethodBuffers<M>,
    queue: usize,
) -> Result<(), Error> {
    if !vm.matches_gpu(gpu) || !buffers.matches_gpu(gpu) {
        return Err(Error::Gpu(-22));
    }
    let address = buffers.bar2_address(queue)?;
    vm.commit_ramfc(&[
        nv_rs_core::mmu::ramin::Word {
            offset: 0x220,
            value: address as u32,
        },
        nv_rs_core::mmu::ramin::Word {
            offset: 0x224,
            value: (address >> 32) as u32,
        },
    ])
    .map_err(Error::Instance)
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::{
        gpu::{self, KernelGpu, ProbeInfo},
        small_vm::{Layout, Program, SmallVm},
    };
    use core::mem::MaybeUninit;
    use std::{cell::RefCell, rc::Rc, vec::Vec};

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
        fn fixture_live_dma() -> u32;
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
                assert_eq!(
                    gpu::nv_rs_gpu_set_probe_identity(storage.cast(), 0, 1, 0, 0, 0),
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
                if self.disable_mmio {
                    fixture_mmio_disable();
                }
            }
        }
    }

    #[derive(Default)]
    struct MapperState {
        next_id: usize,
        addresses: Vec<u64>,
        fail_insert: Option<NvStatus>,
        partial_on_fail: bool,
        fail_remove: bool,
        insert_calls: usize,
        removed_ids: Vec<usize>,
        closed: bool,
    }

    struct MockMapper {
        expected_gpu: GpuLease,
        state: Rc<RefCell<MapperState>>,
    }

    // SAFETY: Single-threaded host mock satisfies `Bar2Mapper` contract without touching hardware.
    unsafe impl Bar2Mapper for MockMapper {
        type Mapping = (usize, u64);

        fn matches_gpu(&self, gpu: &GpuLease) -> bool {
            self.expected_gpu.same_owner(gpu)
        }

        unsafe fn insert_system_coherent(
            &mut self,
            _backing: DeviceMapping,
            _operation: &mut LockedGpuRegisters,
        ) -> MapAttempt<Self::Mapping> {
            let mut st = self.state.borrow_mut();
            st.insert_calls += 1;
            let id = st.next_id;
            st.next_id += 1;
            let addr = st
                .addresses
                .get(id)
                .copied()
                .unwrap_or(0x1_0000 + (id as u64) * 0x1_0000);
            if let Some(status) = st.fail_insert {
                let mapping = if st.partial_on_fail {
                    Some((id, addr))
                } else {
                    None
                };
                return MapAttempt {
                    status: Err(status),
                    mapping,
                };
            }
            MapAttempt {
                status: Ok(()),
                mapping: Some((id, addr)),
            }
        }

        fn address(&self, mapping: &Self::Mapping) -> Result<u64, NvStatus> {
            Ok(mapping.1)
        }

        unsafe fn remove(
            &mut self,
            mapping: &mut Self::Mapping,
            _operation: Option<&mut LockedGpuRegisters>,
        ) -> Result<(), NvStatus> {
            let mut st = self.state.borrow_mut();
            if st.fail_remove {
                return Err(NvStatus(0x55));
            }
            st.removed_ids.push(mapping.0);
            Ok(())
        }

        fn close(&mut self) -> Result<(), NvStatus> {
            self.state.borrow_mut().closed = true;
            Ok(())
        }
    }

    #[test]
    fn checked_address_and_prepare_system_enforce_bounds_pci_mapper_and_identity() {
        assert_eq!(checked_address(0, 4096), Err(Error::Address));
        assert_eq!(checked_address(0x1001, 4096), Err(Error::Address));
        assert_eq!(
            checked_address((1u64 << 49) - 4096, 8192),
            Err(Error::Address)
        );
        assert_eq!(
            checked_address((1u64 << 49) - 4096, 4096),
            Ok((1u64 << 49) - 4096)
        );

        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03, false);

        // Foreign PCI -> Gpu(-22).
        let state = Rc::new(RefCell::new(MapperState::default()));
        let mapper = MockMapper {
            expected_gpu: gv100.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Tests foreign PCI rejection against live mock GPU lease.
        let mut foreign_pci = match unsafe {
            MethodBuffers::prepare_system(gv100.lease(), gp106.pci, 32, 0x3, mapper)
        } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Gpu(-22));
                failure.owner
            }
            Ok(_) => panic!("foreign PCI must be rejected"),
        };
        // SAFETY: Test runs in host single-threaded context without holding operation lock.
        assert_eq!(unsafe { foreign_pci.close() }, Ok(()));
        assert!(state.borrow().closed);

        // Foreign mapper -> Gpu(-22).
        let state = Rc::new(RefCell::new(MapperState::default()));
        let mapper = MockMapper {
            expected_gpu: gp106.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Tests foreign mapper rejection against live mock GPU lease.
        let mut foreign_mapper = match unsafe {
            MethodBuffers::prepare_system(gv100.lease(), gv100.pci, 32, 0x3, mapper)
        } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Gpu(-22));
                failure.owner
            }
            Ok(_) => panic!("foreign mapper must be rejected"),
        };
        // SAFETY: Test runs in host single-threaded context without holding operation lock.
        assert_eq!(unsafe { foreign_mapper.close() }, Ok(()));
        assert!(state.borrow().closed);

        // Non-GV100 GPU -> Gpu(-95).
        let state = Rc::new(RefCell::new(MapperState::default()));
        let mapper = MockMapper {
            expected_gpu: gp106.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Tests non-GV100 rejection against live mock GP106 lease.
        let mut wrong_chip = match unsafe {
            MethodBuffers::prepare_system(gp106.lease(), gp106.pci, 32, 0x3, mapper)
        } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Gpu(-95));
                failure.owner
            }
            Ok(_) => panic!("non-GV100 GPU must be rejected"),
        };
        // SAFETY: Test runs in host single-threaded context without holding operation lock.
        assert_eq!(unsafe { wrong_chip.close() }, Ok(()));

        // Out-of-range DMA bit widths (31 and 41) -> Gpu(-95).
        for bad_bits in [31u8, 41u8] {
            let mapper = MockMapper {
                expected_gpu: gv100.lease(),
                state: Rc::new(RefCell::new(MapperState::default())),
            };
            // SAFETY: Tests invalid DMA width rejection on mock GV100 lease.
            let mut bad = match unsafe {
                MethodBuffers::prepare_system(gv100.lease(), gv100.pci, bad_bits, 0x3, mapper)
            } {
                Err(failure) => {
                    assert_eq!(failure.error, Error::Gpu(-95));
                    failure.owner
                }
                Ok(_) => panic!("bits={bad_bits} must be rejected"),
            };
            // SAFETY: Test runs in host single-threaded context without holding operation lock.
            assert_eq!(unsafe { bad.close() }, Ok(()));
        }
    }

    #[test]
    fn partial_map_and_invalid_address_retain_mappings_until_explicit_close() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);

        // Failed partial insertion retains token, blocks remap, and retires on close().
        let state = Rc::new(RefCell::new(MapperState {
            fail_insert: Some(NvStatus(0x51)),
            partial_on_fail: true,
            ..Default::default()
        }));
        let mapper = MockMapper {
            expected_gpu: gv100.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Test owns mock GV100 GPU lease, matching PCI handle, and mock mapper.
        let mut bufs = match unsafe {
            MethodBuffers::prepare_system(gv100.lease(), gv100.pci, 32, 0x3, mapper)
        } {
            Ok(b) => b,
            Err(f) => panic!("prepare_system failed: {:?}", f.error),
        };
        assert_eq!(bufs.bytes_per_queue(), policy::buffer_bytes(0x3));
        // SAFETY: Reads mock live DMA allocation counter (2 runqueues).
        assert_eq!(unsafe { fixture_live_dma() }, 2);
        // SAFETY: Exercises failed partial BAR2 insertion on queue 0.
        assert_eq!(
            unsafe { bufs.map_queue(0) },
            Err(Error::Mapping(NvStatus(0x51)))
        );
        assert_eq!(bufs.bar2_address(0), Err(Error::State));
        // Retry on queue 0 must be refused while the partial mapping is still retained.
        state.borrow_mut().fail_insert = None;
        // SAFETY: Verifies retry is rejected while partial mapping token is retained.
        assert_eq!(unsafe { bufs.map_queue(0) }, Err(Error::State));
        // SAFETY: Explicit close retires partial mapping, releases DMA, and closes mapper.
        assert_eq!(unsafe { bufs.close() }, Ok(()));
        assert_eq!(state.borrow().removed_ids, std::vec![0]);
        assert!(state.borrow().closed);
        // SAFETY: Confirms both DMA buffers were released.
        assert_eq!(unsafe { fixture_live_dma() }, 0);

        // Unaligned BAR2 address fails Address while retaining mapping for close().
        let state = Rc::new(RefCell::new(MapperState {
            addresses: std::vec![0x1001],
            ..Default::default()
        }));
        let mapper = MockMapper {
            expected_gpu: gv100.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Test owns mock GV100 GPU lease, matching PCI handle, and mock mapper.
        let mut bufs = match unsafe {
            MethodBuffers::prepare_system(gv100.lease(), gv100.pci, 32, 0x1, mapper)
        } {
            Ok(b) => b,
            Err(f) => panic!("prepare_system failed: {:?}", f.error),
        };
        // SAFETY: Exercises unaligned BAR2 address rejection on queue 0.
        assert_eq!(unsafe { bufs.map_queue(0) }, Err(Error::Address));
        // SAFETY: Explicit close retires the retained mapping and releases DMA.
        assert_eq!(unsafe { bufs.close() }, Ok(()));
        assert_eq!(state.borrow().removed_ids, std::vec![0]);
        assert!(state.borrow().closed);
        // SAFETY: Confirms all DMA buffers were released.
        assert_eq!(unsafe { fixture_live_dma() }, 0);
    }

    #[test]
    fn map_publish_bind_to_ramfc_and_reverse_close_retry_work_end_to_end() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);
        let gv_lease = gv100.lease();
        let other_lease = other.lease();

        let state = Rc::new(RefCell::new(MapperState {
            addresses: std::vec![0x0000_0001_2345_0000, 0x0000_0002_3456_0000],
            ..Default::default()
        }));
        let mapper = MockMapper {
            expected_gpu: gv100.lease(),
            state: Rc::clone(&state),
        };
        // SAFETY: Test owns mock GV100 GPU lease, matching PCI handle, and mock mapper.
        let mut bufs = match unsafe {
            MethodBuffers::prepare_system(gv100.lease(), gv100.pci, 32, 0x3, mapper)
        } {
            Ok(b) => b,
            Err(f) => panic!("prepare_system failed: {:?}", f.error),
        };
        assert!(bufs.matches_gpu(&gv_lease));
        assert!(!bufs.matches_gpu(&other_lease));
        assert_eq!(bufs.mark_gpu_visible(), Err(Error::State));
        assert_eq!(bufs.bar2_address(0), Err(Error::State));
        // SAFETY: Verifies out-of-range queue index rejection.
        assert_eq!(unsafe { bufs.map_queue(2) }, Err(Error::State));

        // Foreign operation guard rejected by map_queue_with_operation and close_with_operation.
        // SAFETY: Acquires `other` GPU's operation guard exclusively in single-threaded test.
        let mut other_op = unsafe { other_lease.lock_register_io().unwrap() };
        assert_eq!(
            bufs.map_queue_with_operation(0, &mut other_op),
            Err(Error::Gpu(-22))
        );
        assert_eq!(
            bufs.close_with_operation(&mut other_op),
            Err(Error::Gpu(-22))
        );
        drop(other_op);

        // Map queue 0, verify idempotent remap does not call mapper twice, then map queue 1.
        // SAFETY: Test runs in host single-threaded context without holding operation lock.
        assert_eq!(unsafe { bufs.map_queue(0) }, Ok(()));
        assert_eq!(bufs.bar2_address(0), Ok(0x0000_0001_2345_0000));
        // SAFETY: Idempotent second map_queue(0) returns Ok without invoking insert again.
        assert_eq!(unsafe { bufs.map_queue(0) }, Ok(()));
        assert_eq!(state.borrow().insert_calls, 1);

        // Bind queue 0's BAR2 address into a real unpublished SmallVm RAMFC (0x220/0x224).
        let layout = Layout::from_base(0x10_0000).unwrap();
        let program = Program {
            code: &[1, 2, 3, 4],
            constants: &[],
            output_initial: &[],
            qmd: &[],
        };
        // SAFETY: Test owns mock GV100 GPU lease and matching PCI handle.
        let mut vm = match unsafe { SmallVm::prepare(gv100.lease(), gv100.pci, layout, program) } {
            Ok(vm) => vm,
            Err(f) => panic!("SmallVm::prepare failed: {:?}", f.error),
        };
        assert_eq!(
            bind_to_ramfc(&mut vm, &other_lease, &bufs, 0),
            Err(Error::Gpu(-22))
        );
        assert_eq!(
            bind_to_ramfc(&mut vm, &gv_lease, &bufs, 1),
            Err(Error::State)
        );
        assert_eq!(bind_to_ramfc(&mut vm, &gv_lease, &bufs, 0), Ok(()));
        let mut ramfc_words = [0u8; 8];
        assert_eq!(vm.read_instance(0x220, &mut ramfc_words), Ok(()));
        assert_eq!(nv_rs_core::le::idx::u32(&ramfc_words, 0), 0x2345_0000);
        assert_eq!(nv_rs_core::le::idx::u32(&ramfc_words, 4), 0x0000_0001);
        assert_eq!(vm.close(), Ok(()));

        // Publishing while only queue 0 is mapped blocks mapping queue 1 and close().
        assert_eq!(bufs.mark_gpu_visible(), Ok(()));
        // SAFETY: Verifies published buffers reject mapping a new runqueue and close().
        unsafe {
            assert_eq!(bufs.map_queue(1), Err(Error::State));
            assert_eq!(bufs.close(), Err(Error::State));
        }

        // Quiesce, map queue 1, re-publish, then verify reverse-order close retry [1, 0].
        // SAFETY: No hardware consumer exists in host mock.
        unsafe { bufs.mark_quiescent() };
        // SAFETY: Maps queue 1 after unpublishing.
        assert_eq!(unsafe { bufs.map_queue(1) }, Ok(()));
        assert_eq!(bufs.bar2_address(1), Ok(0x0000_0002_3456_0000));
        assert_eq!(bufs.mark_gpu_visible(), Ok(()));
        // SAFETY: Verifies published buffers reject close().
        assert_eq!(unsafe { bufs.close() }, Err(Error::State));

        // Mark quiescent, fail remove once to verify retry, then verify reverse removal [1, 0].
        // SAFETY: No hardware consumer exists in host mock.
        unsafe { bufs.mark_quiescent() };
        state.borrow_mut().fail_remove = true;
        // SAFETY: Exercises failed remove retaining mapping/DMA/mapper for retry.
        assert_eq!(unsafe { bufs.close() }, Err(Error::Mapping(NvStatus(0x55))));
        assert!(!state.borrow().closed);
        // SAFETY: Confirms failed BAR2 removal retained both DMA allocations before retry.
        assert_eq!(unsafe { fixture_live_dma() }, 2);
        state.borrow_mut().fail_remove = false;
        // SAFETY: Retries close after clearing injected removal error.
        assert_eq!(unsafe { bufs.close() }, Ok(()));
        assert_eq!(state.borrow().removed_ids, std::vec![1, 0]);
        assert!(state.borrow().closed);
        assert!(!bufs.matches_gpu(&gv_lease));
        // SAFETY: Third close is idempotent Ok(()).
        assert_eq!(unsafe { bufs.close() }, Ok(()));
        // SAFETY: Confirms all DMA allocations were released.
        assert_eq!(unsafe { fixture_live_dma() }, 0);
    }
}
