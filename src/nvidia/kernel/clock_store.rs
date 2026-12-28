//! GPU-retained CPU clock-object storage with operation-scoped transport.
//! This adopts actual canonical input images; it never discovers or invents
//! missing GPU/FUSE/table/registry facts and never issues a GPU-ready token.
use crate::gpu::GpuLease;
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop},
    num::{NonZeroU32, NonZeroU64},
    ptr::{self, NonNull},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    clock_factory,
    clock_level::{ConstructedObject, Journal},
    clock_level_memory::{Memory, Region, Role},
    clock_pool,
    clock_registry::{Arguments, Factory, FrameSlot, NodeSlot, ObjectSlot, RetainedGraph, Storage},
};
#[path = "clock_store_transport.rs"]
mod transport;
pub use transport::Providers;
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(buffer: *mut c_void) -> i32;
}
/// Canonical layout bytes encoded from independently constructed Rust GPU,
/// MemorySystem, bus, FUSE and VBIOS/table owners at the selected stage.
/// These are internal Rust-owned layouts, not a proprietary RM heap/native
/// C++ owner or executable vtable. Numeric methods identify verified Rust paths.
/// Adoption makes the copied images canonical for this clock owner: callers
/// must route subsequent relevant mutations through its actual providers.
pub struct InitialRegion<'a> {
    pub address: NonZeroU64,
    pub role: Role,
    pub writable: bool,
    pub bytes: &'a [u8],
}
pub struct Capacity {
    pub objects: NonZeroU32,
    pub nodes: NonZeroU32,
    pub frames: NonZeroU32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Transport(i32),
    Factory(clock_factory::Error),
    Reset(clock_pool::Error),
    Binding(NvStatus),
}
pub struct CreationFailure<P: Providers> {
    pub error: i32,
    pub store: ClockStore<P>,
}
struct Buffer {
    pointer: Option<NonNull<u8>>,
    bytes: usize,
}
impl Buffer {
    const fn empty() -> Self {
        Self {
            pointer: None,
            bytes: 0,
        }
    }
    unsafe fn allocate<T>(&mut self, count: usize) -> Result<*mut T, i32> {
        // SAFETY: Caller guarantees process context; size overflow (`<= isize::MAX`),
        // non-nullness, and alignment for `T` are checked before storing `self.pointer`.
        unsafe {
            if self.pointer.is_some() || count == 0 {
                return Err(-22);
            }
            let bytes = mem::size_of::<T>()
                .checked_mul(count)
                .filter(|bytes| *bytes <= isize::MAX as usize)
                .ok_or(-75)?;
            let pointer = NonNull::new(nv_rs_clock_store_alloc(bytes).cast::<u8>()).ok_or(-12)?;
            if !(pointer.as_ptr() as usize).is_multiple_of(mem::align_of::<T>()) {
                let _ = nv_rs_clock_store_free(pointer.as_ptr().cast());
                return Err(-22);
            }
            self.pointer = Some(pointer);
            self.bytes = bytes;
            Ok(pointer.as_ptr().cast())
        }
    }
    unsafe fn release(&mut self) -> Result<(), i32> {
        // SAFETY: Caller guarantees process context and that no references borrow `self.pointer`;
        // `self.pointer` came from `nv_rs_clock_store_alloc` and is cleared on `error == 0`.
        unsafe {
            if let Some(pointer) = self.pointer {
                let error = nv_rs_clock_store_free(pointer.as_ptr().cast());
                if error != 0 {
                    return Err(error);
                }
                self.pointer = None;
                self.bytes = 0;
            }
            Ok(())
        }
    }
    fn raw<T>(&self) -> Result<*mut T, i32> {
        Ok(self.pointer.ok_or(-19)?.as_ptr().cast())
    }
}
struct Image {
    address: NonZeroU64,
    role: Role,
    writable: bool,
    buffer: Buffer,
}
const OBJECT_JOURNAL: usize = 0;
const NODE_JOURNAL: usize = 1;
const OBJECTS: usize = 2;
const NODES: usize = 3;
const FRAMES: usize = 4;
const POOL: usize = 5;
const SHADOW: usize = 6;
const REGIONS: usize = 7;
/// No borrowed input images, callback storage, or stack register guards escape
/// an operation. Invalid-context destruction leaks the complete pinned owner.
pub struct ClockStore<P: Providers> {
    gpu: ManuallyDrop<GpuLease>,
    providers: ManuallyDrop<P>,
    provider_dropped: bool,
    closed: bool,
    images: Buffer,
    image_count: usize,
    buffers: [Buffer; 8],
    capacity: Capacity,
    arguments: Arguments,
    state: Option<RetainedGraph>,
    failed: Option<Error>,
    owner: NonZeroU32,
}
impl<P: Providers> ClockStore<P> {
    /// # Safety
    /// All input facts and actual HAL/provider bindings belong to this GPU at
    /// the selected020153/021074 stage. Adoption must establish the sole
    /// canonical image owner and preserve any real cross-object dependencies.
    /// Caller satisfies GpuLease's module-execution and operation/access-policy
    /// contract through every operation and final Drop. Actual FUSE routing,
    /// table production, registry policy and GPU initialization prerequisites
    /// are mandatory; immutable boot identity alone cannot prove them.
    #[allow(clippy::result_large_err)]
    pub unsafe fn adopt(
        gpu: GpuLease,
        providers: P,
        inputs: &[InitialRegion<'_>],
        capacity: Capacity,
        arguments: Arguments,
    ) -> Result<Self, CreationFailure<P>> {
        // SAFETY: Caller upholds `adopt`'s `# Safety` contract; process context and bounded
        // counts are verified before allocating typed buffers, every allocated element is
        // initialized before `with_memory` borrows it, and failures retain partial storage.
        unsafe {
            let owner = providers.owner_key();
            let mut store = Self {
                gpu: ManuallyDrop::new(gpu),
                providers: ManuallyDrop::new(providers),
                provider_dropped: false,
                closed: false,
                images: Buffer::empty(),
                image_count: 0,
                buffers: [const { Buffer::empty() }; 8],
                capacity,
                arguments,
                state: None,
                failed: None,
                owner,
            };
            let result = (|| {
                store.gpu.identity()?;
                if !store.providers.matches_gpu(&store.gpu) {
                    return Err(-19);
                }
                if !nv_rs_clock_store_process_context() {
                    return Err(-11);
                }
                if inputs.is_empty()
                    || inputs.len() > u16::MAX as usize
                    || store.capacity.objects.get() > u16::MAX as u32
                    || store.capacity.nodes.get() > u16::MAX as u32
                {
                    return Err(-22);
                }
                let descriptors = store.images.allocate::<Image>(inputs.len())?;
                for input in inputs {
                    if input.bytes.is_empty() {
                        return Err(-22);
                    }
                    let mut buffer = Buffer::empty();
                    let destination = buffer.allocate::<u8>(input.bytes.len())?;
                    ptr::copy_nonoverlapping(input.bytes.as_ptr(), destination, input.bytes.len());
                    ptr::write(
                        descriptors.add(store.image_count),
                        Image {
                            address: input.address,
                            role: input.role,
                            writable: input.writable,
                            buffer,
                        },
                    );
                    store.image_count += 1;
                }
                let objects = store.capacity.objects.get() as usize;
                let nodes = store.capacity.nodes.get() as usize;
                let frames = store.capacity.frames.get() as usize;
                let journal =
                    store.buffers[OBJECT_JOURNAL].allocate::<Option<ConstructedObject>>(objects)?;
                for index in 0..objects {
                    ptr::write(journal.add(index), None);
                }
                let journal =
                    store.buffers[NODE_JOURNAL].allocate::<Option<ConstructedObject>>(nodes)?;
                for index in 0..nodes {
                    ptr::write(journal.add(index), None);
                }
                let arena = store.buffers[OBJECTS].allocate::<ObjectSlot>(objects)?;
                for index in 0..objects {
                    ptr::write(arena.add(index), ObjectSlot::vacant());
                }
                let arena = store.buffers[NODES].allocate::<NodeSlot>(nodes)?;
                for index in 0..nodes {
                    ptr::write(arena.add(index), NodeSlot::vacant());
                }
                let arena = store.buffers[FRAMES].allocate::<FrameSlot>(frames)?;
                for index in 0..frames {
                    ptr::write(arena.add(index), FrameSlot::vacant());
                }
                for index in [POOL, SHADOW] {
                    let pool = store.buffers[index].allocate::<clock_pool::Pool>(1)?;
                    initialize_scratch_pool(pool);
                }
                store.buffers[REGIONS].allocate::<Region<'_>>(inputs.len())?;
                // Reject overlapping/logically inconsistent facts before adoption
                // succeeds; no fallback image or initialized graph is substituted.
                store.with_memory(|_| Ok(()))?;
                Ok(())
            })();
            match result {
                Ok(()) => Ok(store),
                Err(error) => Err(CreationFailure { error, store }),
            }
        }
    }
    /// Adopt independently constructed Rust resource/table storage and encode
    /// the required GPU/Memory/FUSE/bus scalars from typed owner inputs.
    /// Partial typed regions reject every unencoded field read, even when its
    /// padding contains zero. This is still only the selected software stage.
    ///
    /// # Safety
    /// Same owning HAL/provider/module contract as adopt. The actual Rust GPU
    /// factory must have selected020153/021074, constructed the resource list
    /// and authoritative VBIOS-derived tables, and completed prerequisites.
    #[allow(clippy::result_large_err)]
    pub unsafe fn adopt_typed(
        gpu: GpuLease,
        providers: P,
        inputs: &[InitialRegion<'_>],
        capacity: Capacity,
        arguments: Arguments,
        facts: &nv_rs_core::gpu::clock_assemble::Inputs,
    ) -> Result<Self, CreationFailure<P>> {
        // SAFETY: Caller upholds `adopt_typed`'s `# Safety` contract (same as `adopt`),
        // forwarded to `Self::adopt` and `store.with_memory`.
        unsafe {
            let expected_gpu = arguments.gpu;
            let expected_clock = arguments.clock;
            let mut store = Self::adopt(gpu, providers, inputs, capacity, arguments)?;
            let result = store.with_memory(|mut memory| {
                if facts.gpu.object.identity != expected_gpu
                    || facts.clock.object.identity != expected_clock
                {
                    return Ok(Err(NvStatus(0x40)));
                }
                Ok(nv_rs_core::gpu::clock_assemble::assemble(
                    &mut memory,
                    facts,
                ))
            });
            match result {
                Ok(Ok(())) => Ok(store),
                error => {
                    let (errno, status) = match error {
                        Err(errno) => (errno, NvStatus(0x40)),
                        Ok(Err(status)) => (-22, status),
                        Ok(Ok(())) => unreachable!(),
                    };
                    store.failed = Some(Error::Binding(status));
                    Err(CreationFailure {
                        error: errno,
                        store,
                    })
                }
            }
        }
    }
    unsafe fn with_memory<T>(
        &mut self,
        apply: impl FnOnce(Memory<'_, '_>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        // SAFETY: `self.images` holds `self.image_count` initialized `Image` descriptors with
        // disjoint buffers, `self.buffers[REGIONS]` has room for `self.image_count` `Region`
        // entries, and `&mut self` guarantees exclusive access for `apply`'s lifetime.
        unsafe {
            let images = self.images.raw::<Image>()?;
            let regions = self.buffers[REGIONS].raw::<Region<'_>>()?;
            for index in 0..self.image_count {
                let image = &mut *images.add(index);
                let bytes =
                    core::slice::from_raw_parts_mut(image.buffer.raw::<u8>()?, image.buffer.bytes);
                ptr::write(
                    regions.add(index),
                    Region {
                        owner: self.owner,
                        address: image.address,
                        role: image.role,
                        writable: image.writable,
                        bytes,
                    },
                );
            }
            let regions = core::slice::from_raw_parts_mut(regions, self.image_count);
            let memory = Memory::bind(self.owner, regions).map_err(|_| -22)?;
            apply(memory)
        }
    }
    fn arguments(&self) -> Arguments {
        Arguments {
            gpu: self.arguments.gpu,
            clock: self.arguments.clock,
            resource_walk_limit: self.arguments.resource_walk_limit,
            callback_step_limit: self.arguments.callback_step_limit,
        }
    }
    /// The selected SOFTWARE factory only; this is not GPU-ready.
    ///
    /// # Safety
    /// Caller establishes actual physical HAL/access prerequisites, module
    /// execution context and removal/operation policy documented by adopt.
    pub unsafe fn initialize(&mut self) -> Result<(), Error> {
        // SAFETY: Caller upholds `initialize`'s `# Safety` contract (matching `adopt`),
        // forwarded to `self.run`.
        unsafe { self.run(false) }
    }
    /// Original selected021074 software reset, including observed-null return.
    ///
    /// # Safety
    /// Same actual owner, module context and access-policy contract as initialize.
    pub unsafe fn reset(&mut self) -> Result<(), Error> {
        // SAFETY: Caller upholds `reset`'s `# Safety` contract (matching `adopt`),
        // forwarded to `self.run`.
        unsafe { self.run(true) }
    }
    unsafe fn run(&mut self, reset: bool) -> Result<(), Error> {
        // SAFETY: Called only from `initialize`/`reset` in verified process context with
        // caller's HAL/operation-lock contract; `registers` is dropped on this task before
        // return, and all typed slices come from disjoint buffers initialized in `adopt`.
        unsafe {
            if self.closed || self.provider_dropped {
                return Err(Error::Transport(-19));
            }
            if self.failed.is_some() {
                return Err(Error::Binding(NvStatus(0x40)));
            }
            if !nv_rs_clock_store_process_context() {
                return Err(Error::Transport(-11));
            }
            self.gpu.identity().map_err(Error::Transport)?;
            if self.providers.owner_key() != self.owner || !self.providers.matches_gpu(&self.gpu) {
                return Err(Error::Transport(-19));
            }
            let mut registers = self.gpu.lock_register_io().map_err(Error::Transport)?;
            // Only raw allocation addresses cross this split. All typed mutable
            // image/arena/provider borrows exist inside this synchronous scope.
            let images = self.images.raw::<Image>().map_err(Error::Transport)?;
            let regions = self.buffers[REGIONS]
                .raw::<Region<'_>>()
                .map_err(Error::Transport)?;
            for index in 0..self.image_count {
                let image = &mut *images.add(index);
                ptr::write(
                    regions.add(index),
                    Region {
                        owner: self.owner,
                        address: image.address,
                        role: image.role,
                        writable: image.writable,
                        bytes: core::slice::from_raw_parts_mut(
                            image.buffer.raw::<u8>().map_err(Error::Transport)?,
                            image.buffer.bytes,
                        ),
                    },
                );
            }
            let memory = Memory::bind(
                self.owner,
                core::slice::from_raw_parts_mut(regions, self.image_count),
            )
            .map_err(Error::Binding)?;
            let arguments = self.arguments();
            let object_count = self.capacity.objects.get() as usize;
            let node_count = self.capacity.nodes.get() as usize;
            let storage = Storage {
                objects: core::slice::from_raw_parts_mut(
                    self.buffers[OBJECTS]
                        .raw::<ObjectSlot>()
                        .map_err(Error::Transport)?,
                    object_count,
                ),
                nodes: core::slice::from_raw_parts_mut(
                    self.buffers[NODES]
                        .raw::<NodeSlot>()
                        .map_err(Error::Transport)?,
                    node_count,
                ),
                frames: core::slice::from_raw_parts_mut(
                    self.buffers[FRAMES]
                        .raw::<FrameSlot>()
                        .map_err(Error::Transport)?,
                    self.capacity.frames.get() as usize,
                ),
                pool: &mut *self.buffers[POOL]
                    .raw::<clock_pool::Pool>()
                    .map_err(Error::Transport)?,
                shadow: &mut *self.buffers[SHADOW]
                    .raw::<clock_pool::Pool>()
                    .map_err(Error::Transport)?,
            };
            let mut transport = transport::Transport {
                memory,
                providers: &mut *self.providers,
                registers: &mut registers,
                gpu: arguments.gpu.get(),
                errno: None,
            };
            let mut journal;
            let bound = if let Some(state) = self.state.take() {
                Factory::resume(&mut transport, storage, state, arguments)
            } else {
                journal = Journal::with_nodes(
                    core::slice::from_raw_parts_mut(
                        self.buffers[OBJECT_JOURNAL]
                            .raw::<Option<ConstructedObject>>()
                            .map_err(Error::Transport)?,
                        object_count,
                    ),
                    core::slice::from_raw_parts_mut(
                        self.buffers[NODE_JOURNAL]
                            .raw::<Option<ConstructedObject>>()
                            .map_err(Error::Transport)?,
                        node_count,
                    ),
                )
                .map_err(Error::Binding)?;
                Factory::bind(&mut transport, &mut journal, storage, arguments)
            };
            let result = match bound {
                Err(status) => Err(Error::Binding(status)),
                Ok(mut factory) => {
                    let operation = if reset {
                        factory.reset().map_err(Error::Reset)
                    } else {
                        factory.initialize().map_err(Error::Factory)
                    };
                    match operation {
                        Err(error) => Err(error),
                        Ok(()) => factory
                            .into_state()
                            .map(|state| self.state = state)
                            .map_err(Error::Binding),
                    }
                }
            };
            let result = if let Some(errno) = transport.errno {
                Err(Error::Transport(errno))
            } else {
                result
            }
            .and_then(|()| self.gpu.identity().map(|_| ()).map_err(Error::Transport));
            if let Err(error) = result {
                self.failed = Some(error);
            }
            result
        }
    }
    /// Immutable CPU diagnostics only, not a readiness/initialization proof.
    pub fn inspect<T>(
        &mut self,
        read: impl FnOnce(&Memory<'_, '_>) -> Result<T, NvStatus>,
    ) -> Result<T, Error> {
        if self.closed || self.provider_dropped {
            return Err(Error::Transport(-19));
        }
        self.gpu.identity().map_err(Error::Transport)?;
        // SAFETY: `self` is open with live initialized image buffers and `&mut self` ensures
        // exclusive access while `with_memory` lends a scoped read-only `&Memory` to `read`.
        unsafe { self.with_memory(|memory| Ok(read(&memory))) }
            .map_err(Error::Transport)?
            .map_err(Error::Binding)
    }
    pub fn failed(&self) -> Option<Error> {
        self.failed
    }
    /// All callback users must already be quiesced. Provider destruction and
    /// CPU frees finish before releasing the final GPU/module lease.
    pub fn close(&mut self) -> Result<(), i32> {
        if self.closed {
            return Ok(());
        }
        // SAFETY: `nv_rs_clock_store_process_context` is a read-only kernel context check
        // with no pointer arguments or preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        // SAFETY: Process context was checked above, `self.provider_dropped` ensures
        // `providers` is dropped at most once, every `Image` buffer and `self.buffers` entry
        // is released before `self.images`, and `self.gpu` is dropped last before `closed = true`.
        unsafe {
            if !self.provider_dropped {
                ManuallyDrop::drop(&mut self.providers);
                self.provider_dropped = true;
            }
            if self.images.pointer.is_some() {
                let images = self.images.raw::<Image>()?;
                for index in 0..self.image_count {
                    (*images.add(index)).buffer.release()?;
                }
            }
            for buffer in &mut self.buffers {
                buffer.release()?;
            }
            self.images.release()?;
            self.state = None;
            ManuallyDrop::drop(&mut self.gpu);
        }
        self.closed = true;
        Ok(())
    }
}
impl<P: Providers> Drop for ClockStore<P> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
unsafe fn initialize_scratch_pool(pool: *mut clock_pool::Pool) {
    // SAFETY: Called only from `adopt` with an aligned, exclusively owned `*mut Pool`
    // from `Buffer::allocate::<clock_pool::Pool>(1)`; every field is written via raw pointers.
    unsafe {
        // Initialize private typed scratch fieldwise, not a large stack value or a
        // fictitious live pool. Factory fills every exposed view from actual bytes.
        let records = ptr::addr_of_mut!((*pool).records).cast::<clock_pool::Record>();
        for index in 0..clock_pool::RECORDS {
            ptr::write(
                records.add(index),
                clock_pool::Record {
                    valid: 0,
                    word_4: 0,
                    word_8: 0,
                    flags_c: 0,
                },
            );
        }
        let slots = ptr::addr_of_mut!((*pool).slots).cast::<Option<clock_pool::NodeId>>();
        for index in 0..clock_pool::LEVELS * clock_pool::SLOTS {
            ptr::write(slots.add(index), None);
        }
        ptr::write(ptr::addr_of_mut!((*pool).depth), 0);
        ptr::write(ptr::addr_of_mut!((*pool).word_820), 0);
        ptr::write(ptr::addr_of_mut!((*pool).word_828), 0);
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, LockedGpuRegisters, ProbeInfo};
    use core::mem::MaybeUninit;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use nv_rs_core::gpu::{
        clock_assemble, clock_factory::RegistryValue, clock_inputs::ObjectOwner,
        gv100::power::FusePolicy,
    };
    use std::boxed::Box;
    use std::sync::Arc;
    use std::vec;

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
        fn new() -> Self {
            // SAFETY: Allocates a mock PCI handle and owned GV100 `KernelGpu` storage.
            unsafe {
                let boot0 = 0x1400_00a1;
                fixture_mmio_set(0, boot0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device: 0x1db5,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: 0x1400_0000,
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
            // SAFETY: Releases mock GPU and PCI storage once all leases are dropped; skips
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

    struct MockProviders {
        owner: NonZeroU32,
        expected_gpu: Option<GpuLease>,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for MockProviders {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    // SAFETY: Test-only mock provider; never acquires GPU mutexes, escapes borrows, or unwinds.
    unsafe impl Providers for MockProviders {
        fn owner_key(&self) -> NonZeroU32 {
            self.owner
        }

        fn matches_gpu(&self, gpu: &GpuLease) -> bool {
            self.expected_gpu
                .as_ref()
                .is_some_and(|expected| expected.same_owner(gpu))
        }

        fn fuse_query_118(
            &mut self,
            _: &mut Memory<'_, '_>,
            _: &mut LockedGpuRegisters,
            _: u64,
            _: ObjectOwner,
            _: u64,
            _: u32,
        ) -> Result<FusePolicy, NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }

        fn memory_engine_mask_8c0(
            &mut self,
            _: &mut Memory<'_, '_>,
            _: &mut LockedGpuRegisters,
            _: u64,
            _: ObjectOwner,
            _: u64,
        ) -> Result<u64, NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }

        fn rm_clk2_enable(
            &mut self,
            _: &mut Memory<'_, '_>,
            _: u64,
        ) -> Result<RegistryValue, NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }

        fn log_047868(&mut self, _: &mut Memory<'_, '_>, _: &[u64]) -> Result<(), NvStatus> {
            Ok(())
        }

        fn log_047869(&mut self, _: &mut Memory<'_, '_>, _: &[u64]) -> Result<(), NvStatus> {
            Ok(())
        }

        fn diagnostic_046745(&mut self, _: &mut Memory<'_, '_>, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }

        fn diagnostic_046747(
            &mut self,
            _: &mut Memory<'_, '_>,
            _: NvStatus,
            _: u32,
        ) -> Result<(), NvStatus> {
            Ok(())
        }

        fn clock_assert_020158(&mut self, _: &mut Memory<'_, '_>) -> Result<(), NvStatus> {
            Ok(())
        }
    }

    fn small_capacity() -> Capacity {
        Capacity {
            objects: NonZeroU32::new(4).unwrap(),
            nodes: NonZeroU32::new(4).unwrap(),
            frames: NonZeroU32::new(4).unwrap(),
        }
    }

    fn default_args() -> Arguments {
        Arguments {
            gpu: NonZeroU64::new(0x10_0000).unwrap(),
            clock: NonZeroU64::new(0x20_0000).unwrap(),
            resource_walk_limit: NonZeroU32::new(8).unwrap(),
            callback_step_limit: NonZeroU32::new(8).unwrap(),
        }
    }

    fn make_provider(expected_gpu: Option<GpuLease>, drops: &Arc<AtomicUsize>) -> MockProviders {
        MockProviders {
            owner: NonZeroU32::new(7).unwrap(),
            expected_gpu,
            drops: Arc::clone(drops),
        }
    }

    #[test]
    fn adopt_rejects_foreign_context_invalid_inputs_oom_and_overlapping_regions() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new();
        let other = GpuFixture::new();
        let drops = Arc::new(AtomicUsize::new(0));
        let region_bytes = [0x11u8; 32];
        let valid_inputs = [InitialRegion {
            address: NonZeroU64::new(0x10_0000).unwrap(),
            role: Role::Other,
            writable: true,
            bytes: &region_bytes,
        }];

        // Provider bound to foreign GPU -> -19.
        // SAFETY: Valid mock GV100 lease; tests foreign provider mismatch rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(other.lease()), &drops),
                &valid_inputs,
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("foreign provider must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -19);
        assert_eq!(fail.store.close(), Ok(()));

        // Non-process context -> -11.
        // SAFETY: Simulates non-process context.
        unsafe { fixture_event_process(false) };
        // SAFETY: Valid mock GV100 lease; exercises non-process context rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &valid_inputs,
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("non-process context must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -11);
        // SAFETY: Restores process context before closing retained store.
        unsafe { fixture_event_process(true) };
        assert_eq!(fail.store.close(), Ok(()));

        // Empty inputs, empty region bytes, and objects > u16::MAX -> -22.
        // SAFETY: Valid mock GV100 lease; exercises empty inputs rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &[],
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("empty inputs must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -22);
        assert_eq!(fail.store.close(), Ok(()));

        let empty_region = [InitialRegion {
            address: NonZeroU64::new(0x10_0000).unwrap(),
            role: Role::Other,
            writable: true,
            bytes: &[],
        }];
        // SAFETY: Valid mock GV100 lease; exercises zero-length region rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &empty_region,
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("empty region bytes must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -22);
        assert_eq!(fail.store.close(), Ok(()));

        let huge_cap = Capacity {
            objects: NonZeroU32::new(u32::from(u16::MAX) + 1).unwrap(),
            ..small_capacity()
        };
        // SAFETY: Valid mock GV100 lease; exercises oversized object capacity rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &valid_inputs,
                huge_cap,
                default_args(),
            )
        } {
            Ok(_) => panic!("objects > u16::MAX must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -22);
        assert_eq!(fail.store.close(), Ok(()));

        // CPU allocator OOM -> -12.
        // SAFETY: Simulates CPU allocator OOM.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        // SAFETY: Valid mock GV100 lease; exercises allocator OOM rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &valid_inputs,
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("OOM must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -12);
        // SAFETY: Restores CPU allocator before closing.
        unsafe { fixture_fault_cpu_fail_alloc(false) };
        assert_eq!(fail.store.close(), Ok(()));

        // Overlapping input regions rejected by Memory::bind -> -22, and cleaned up with zero leaks.
        let overlap = [
            InitialRegion {
                address: NonZeroU64::new(0x10_0000).unwrap(),
                role: Role::Other,
                writable: true,
                bytes: &region_bytes,
            },
            InitialRegion {
                address: NonZeroU64::new(0x10_0010).unwrap(),
                role: Role::Other,
                writable: true,
                bytes: &region_bytes,
            },
        ];
        // SAFETY: Valid mock GV100 lease; exercises overlapping region rejection.
        let mut fail = match unsafe {
            ClockStore::adopt(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &overlap,
                small_capacity(),
                default_args(),
            )
        } {
            Ok(_) => panic!("overlapping regions must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -22);
        assert_eq!(fail.store.close(), Ok(()));
        // SAFETY: Confirms zero leaked CPU allocations across all rejected adopts.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);
    }

    #[test]
    fn adopt_typed_inspect_guards_and_once_only_provider_drop_on_close_retry() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new();
        let owner = NonZeroU32::new(7).unwrap();
        let gpu_id = NonZeroU64::new(0x10_0000).unwrap();
        let clock_id = NonZeroU64::new(0x20_0000).unwrap();
        let mem_id = NonZeroU64::new(0x30_0000).unwrap();
        let fuse_id = NonZeroU64::new(0x40_0000).unwrap();
        let bus_id = NonZeroU64::new(0x50_0000).unwrap();
        let head_id = NonZeroU64::new(0x60_0000).unwrap();

        let gpu_buf = vec![0u8; 0x2070];
        let clock_buf = vec![0u8; 0x14a8];
        let mem_buf = vec![0u8; 0x4388];
        let fuse_buf = vec![0u8; 0x120];
        let bus_buf = vec![0u8; 0x668];
        let head_buf = vec![0u8; 0x18];
        let regions = [
            InitialRegion {
                address: gpu_id,
                role: Role::GpuClockFacts,
                writable: true,
                bytes: &gpu_buf,
            },
            InitialRegion {
                address: clock_id,
                role: Role::ClockManagerFacts,
                writable: true,
                bytes: &clock_buf,
            },
            InitialRegion {
                address: mem_id,
                role: Role::MemorySystemClockFacts,
                writable: true,
                bytes: &mem_buf,
            },
            InitialRegion {
                address: fuse_id,
                role: Role::FuseClockFacts,
                writable: true,
                bytes: &fuse_buf,
            },
            InitialRegion {
                address: bus_id,
                role: Role::BusClockFacts,
                writable: true,
                bytes: &bus_buf,
            },
            InitialRegion {
                address: head_id,
                role: Role::Other,
                writable: false,
                bytes: &head_buf,
            },
        ];

        let obj = |identity| ObjectOwner {
            gpu: owner,
            identity,
        };
        let mut facts = clock_assemble::Inputs {
            gpu: clock_assemble::Gpu {
                object: obj(gpu_id),
                memory: obj(mem_id),
                fuse: obj(fuse_id),
                bus: obj(bus_id),
                display: None,
                notification_owner_2068: 0x77_8899,
                skip_1078_921: true,
            },
            clock: clock_assemble::Clock {
                object: obj(clock_id),
                resource_head: head_id,
                tables: [None; 18],
                pll_settle_time: NonZeroU32::new(64).unwrap(),
                protected_slots_1498: 0x1122,
                diagnostic_field_14a0: 0x3344,
                mode_7e0: true,
                field_7d3: 0x0506,
                flags_1070: 0xdead_beef,
            },
            memory: clock_assemble::MemorySystem {
                object: obj(mem_id),
                engine_mask_method: NonZeroU64::new(0x1111_2222).unwrap(),
                kind_4384: 9,
            },
            fuse: clock_assemble::Fuse {
                object: obj(fuse_id),
                query_118_method: NonZeroU64::new(0x3333_4444).unwrap(),
            },
            bus: clock_assemble::Bus {
                object: obj(bus_id),
                count_664: 12,
            },
            display: None,
        };

        // Mismatched facts.gpu identity vs arguments.gpu returns -22 and sets failed().
        let drops = Arc::new(AtomicUsize::new(0));
        let mut bad_args = default_args();
        bad_args.gpu = NonZeroU64::new(0x11_0000).unwrap();
        // SAFETY: Valid mock GV100 lease; exercises adopt_typed identity mismatch.
        let mut fail = match unsafe {
            ClockStore::adopt_typed(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops),
                &regions,
                small_capacity(),
                bad_args,
                &facts,
            )
        } {
            Ok(_) => panic!("mismatched adopt_typed arguments must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, -22);
        assert_eq!(fail.store.failed(), Some(Error::Binding(NvStatus(0x40))));
        // Failed store rejects initialize() with Error::Binding(0x40).
        // SAFETY: Exercises failed-store quarantine guard on initialize().
        assert_eq!(
            unsafe { fail.store.initialize() },
            Err(Error::Binding(NvStatus(0x40)))
        );
        assert_eq!(fail.store.close(), Ok(()));

        // Valid adopt_typed encodes every typed field, readable via inspect().
        facts.gpu.object = obj(gpu_id);
        let drops_ok = Arc::new(AtomicUsize::new(0));
        // SAFETY: Valid mock GV100 lease and matching regions/facts.
        let mut store = match unsafe {
            ClockStore::adopt_typed(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops_ok),
                &regions,
                small_capacity(),
                default_args(),
                &facts,
            )
        } {
            Ok(store) => store,
            Err(mut f) => {
                let err = f.error;
                let _ = f.store.close();
                panic!("adopt_typed failed: {err}");
            }
        };
        assert_eq!(store.failed(), None);
        assert_eq!(
            store.inspect(|m| m.load(gpu_id.get() + 0x1ec0, 64)),
            Ok(mem_id.get())
        );
        assert_eq!(
            store.inspect(|m| m.load(clock_id.get() + 0x1300, 32)),
            Ok(64)
        );
        assert_eq!(store.inspect(|m| m.load(bus_id.get() + 0x664, 32)), Ok(12));

        // Non-process context rejects initialize(), reset(), and close() with -11.
        // SAFETY: Simulates non-process context.
        unsafe { fixture_event_process(false) };
        // SAFETY: Exercises non-process guard on initialize() and reset().
        unsafe {
            assert_eq!(store.initialize(), Err(Error::Transport(-11)));
            assert_eq!(store.reset(), Err(Error::Transport(-11)));
        }
        assert_eq!(store.close(), Err(-11));
        assert_eq!(drops_ok.load(Ordering::Relaxed), 0);
        // SAFETY: Restores process context.
        unsafe { fixture_event_process(true) };

        // Close retry on a live GPU: failing the first buffer free still drops providers
        // exactly once, rejects further inspect/initialize with -19 (proving the
        // providers_dropped guard independently of GPU removal), and retry frees all buffers.
        // SAFETY: Injects one failure in `nv_rs_clock_store_free`.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert!(store.close().is_err());
        assert_eq!(drops_ok.load(Ordering::Relaxed), 1);
        // SAFETY: Confirms buffers remain allocated until retry completes.
        assert!(unsafe { fixture_fault_cpu_live() } > 0);
        assert_eq!(
            store.inspect(|m| m.load(bus_id.get() + 0x664, 32)),
            Err(Error::Transport(-19))
        );
        // SAFETY: Exercises providers_dropped guard on initialize() while GPU is still live.
        assert_eq!(unsafe { store.initialize() }, Err(Error::Transport(-19)));
        assert_eq!(store.close(), Ok(()));
        assert_eq!(drops_ok.load(Ordering::Relaxed), 1);
        assert_eq!(store.close(), Ok(()));
        // SAFETY: Confirms zero leaked CPU allocations.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);

        // Removing the GPU independently rejects inspect() and initialize() with Transport(-19).
        let drops_removed = Arc::new(AtomicUsize::new(0));
        // SAFETY: Valid mock GV100 lease and matching regions/facts.
        let mut removed_store = match unsafe {
            ClockStore::adopt_typed(
                gv100.lease(),
                make_provider(Some(gv100.lease()), &drops_removed),
                &regions,
                small_capacity(),
                default_args(),
                &facts,
            )
        } {
            Ok(store) => store,
            Err(mut f) => {
                let err = f.error;
                let _ = f.store.close();
                panic!("adopt_typed failed: {err}");
            }
        };
        gv100.mark_removed();
        assert_eq!(
            removed_store.inspect(|m| m.load(bus_id.get() + 0x664, 32)),
            Err(Error::Transport(-19))
        );
        // SAFETY: Exercises removed-GPU guard on initialize().
        assert_eq!(
            unsafe { removed_store.initialize() },
            Err(Error::Transport(-19))
        );
        assert_eq!(removed_store.close(), Ok(()));
        assert_eq!(drops_removed.load(Ordering::Relaxed), 1);
        // SAFETY: Confirms zero leaked CPU allocations.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);
    }
}
