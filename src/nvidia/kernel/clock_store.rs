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
