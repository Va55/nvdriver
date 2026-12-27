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
