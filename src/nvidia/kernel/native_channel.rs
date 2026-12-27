//! One unpublished native channel, retaining every concrete backing owner.
//! No publication or hardware-admission capability is manufactured here.
use crate::{
    fifo_ids::{self, ChannelIds},
    fifo_memory::{self, FifoMemory},
    fifo_methods::{self, Bar2Mapper, MethodBuffers},
    fifo_ramfc::{self, Policy},
    gpu::GpuLease,
    native_program::{self, ProgramInfo},
    small_vm::{self, Role, SmallVm},
};
use core::{mem::ManuallyDrop, num::NonZeroU32};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    fifo,
    mmu::ramin::{Aperture, Word},
};

/// Required real GR-context backing and its VM linkage, not a readiness flag.
///
/// # Safety
/// Implementations own every context backing, mapping and initialized GR
/// dependency referenced by the returned RAMFC words. `matches` must verify
/// this exact retained GPU and VM, including its address-space generation.
/// Words must be the selected GV100 context-pointer encoding for that owned
/// context. `close` must retire all references before releasing backing, retain
/// them on failure, and must not reacquire an already-held GPU operation lock.
/// This interface supplies only context ownership; it cannot authorize FIFO
/// publication or certify the remaining GR initialization graph.
pub unsafe trait GrContext {
    fn matches(&self, gpu: &GpuLease, vm: &SmallVm) -> bool;
    fn ramfc_binding(&self) -> Result<[Word; 2], NvStatus>;
    fn close(&mut self) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    ForeignOwner,
    Gpu(i32),
    Ids(fifo_ids::Error),
    Vm(small_vm::Error),
    Program(native_program::Error),
    Memory(fifo_memory::Error),
    Methods(fifo_methods::Error),
    Ramfc(fifo_ramfc::Error),
    Context(NvStatus),
}
/// All options are actual selected-runtime policy, not captured constants.
pub struct Parameters {
    pub ramfc: fifo::RamfcParameters,
    pub runqueue: u8,
    pub timeslice_scale: u8,
    pub timeslice_timeout: u8,
    pub seed: u32,
    pub completion: NonZeroU32,
    pub subchannel: u8,
}
pub struct Failure<M: Bar2Mapper, C: GrContext> {
    pub error: Error,
    pub owner: NativeChannel<M, C>,
}
/// ManuallyDrop prevents a forgotten or failed explicit close from releasing a
/// referenced mapping, namespace ID or module pin. Close is retryable in place.
pub struct NativeChannel<M: Bar2Mapper, C: GrContext> {
    vm: ManuallyDrop<SmallVm>,
    memory: ManuallyDrop<FifoMemory>,
    methods: ManuallyDrop<MethodBuffers<M>>,
    ids: ManuallyDrop<ChannelIds>,
    context: Option<ManuallyDrop<C>>,
    program: Option<ProgramInfo>,
    prepared: bool,
    closing: bool,
    closed: bool,
}
impl<M: Bar2Mapper, C: GrContext> NativeChannel<M, C> {
    /// Assemble already-owned, unpublished components. This performs genuine
    /// CPU DMA writes and mandatory BAR2 insertion, never channel MMIO. Every
    /// error returns every input owner, including partially mutated resources.
    ///
    /// # Safety
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding this GPU's
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order (required by `MethodBuffers::map_queue`).
    #[allow(clippy::result_large_err)] // preserve full cleanup graph on every error
    pub unsafe fn prepare(
        vm: SmallVm,
        memory: FifoMemory,
        methods: MethodBuffers<M>,
        ids: ChannelIds,
        context: C,
        parameters: Parameters,
        policy: &mut impl Policy,
    ) -> Result<Self, Failure<M, C>> {
        let mut owner = Self {
            vm: ManuallyDrop::new(vm),
            memory: ManuallyDrop::new(memory),
            methods: ManuallyDrop::new(methods),
            ids: ManuallyDrop::new(ids),
            context: Some(ManuallyDrop::new(context)),
            program: None,
            prepared: false,
            closing: false,
            closed: false,
        };
        // SAFETY: Caller upholds `prepare`'s `# Safety` contract (active module and sleepable
        // process context with no spinlock/RCU read-side section or recursive GPU operation mutex,
        // consistent lock order).
        match unsafe { owner.prepare_inner(parameters, policy) } {
            Ok(()) => Ok(owner),
            Err(error) => Err(Failure { error, owner }),
        }
    }
    unsafe fn prepare_inner(
        &mut self,
        p: Parameters,
        policy: &mut impl Policy,
    ) -> Result<(), Error> {
        let gpu = self.vm.gpu_reference().map_err(Error::Vm)?;
        let context = self.context.as_ref().ok_or(Error::State)?;
        if !self.memory.matches_gpu(&gpu)
            || !self.methods.matches_gpu(&gpu)
            || !self.ids.matches_gpu(&gpu)
            || !context.matches(&gpu, &self.vm)
        {
            return Err(Error::ForeignOwner);
        }
        // Validate provider output before writes; do not accept arbitrary VM
        // words (PDB/limit/subcontexts are exclusively owned by SmallVm).
        let binding = context.ramfc_binding().map_err(Error::Context)?;
        if binding[0].offset != 0x210
            || binding[1].offset != 0x214
            || p.runqueue >= 2
            || !p.ramfc.privileged
        {
            return Err(Error::State);
        }
        let channel = self.ids.channel().map_err(Error::Ids)?;
        let group = self.ids.group().map_err(Error::Ids)?;
        let mut ramfc = p.ramfc;
        ramfc.channel_id = channel;
        ramfc.gpfifo_va = self.vm.gpu_va(Role::Gpfifo).map_err(Error::Vm)?;
        // The ring is the actual 4KiB mapping, eight bytes per entry.
        if ramfc.gpfifo_entries != 512 {
            return Err(Error::State);
        }
        self.program = Some(
            native_program::populate(&mut self.vm, p.seed, p.completion, p.subchannel)
                .map_err(Error::Program)?,
        );
        // map_queue takes/reuses one operation guard internally. No caller
        // guard is held across later RAMIN/VM operations that acquire their own.
        // SAFETY: Called only from `NativeChannel::prepare`, whose `# Safety` contract guarantees
        // the execution-context and lock-ordering preconditions of `MethodBuffers::map_queue`.
        unsafe { self.methods.map_queue(usize::from(p.runqueue)) }.map_err(Error::Methods)?;
        ramfc.method_buffer = Some(
            self.methods
                .bar2_address(usize::from(p.runqueue))
                .map_err(Error::Methods)?,
        );
        let completion =
            fifo_ramfc::initialize(&mut self.vm, &gpu, ramfc, policy).map_err(Error::Ramfc)?;
        if completion.flush_status != NvStatus::OK {
            return Err(Error::Context(completion.flush_status));
        }
        self.vm.commit_ramfc(&binding).map_err(Error::Vm)?;
        fifo_ramfc::bind_userd(&mut self.vm, &gpu, &self.memory).map_err(Error::Ramfc)?;
        self.memory
            .configure(
                fifo::RunlistChannel {
                    tsg: group,
                    channel,
                    runqueue: p.runqueue,
                    instance_address: self.vm.instance_address().map_err(Error::Vm)?,
                    instance_aperture: Aperture::SystemCoherent,
                    userd_address: 0, // replaced with real owned mapping by configure
                    userd_aperture: Aperture::SystemCoherent,
                    timeslice_scale: p.timeslice_scale,
                    timeslice_timeout: p.timeslice_timeout,
                },
                ramfc.gpfifo_entries,
            )
            .map_err(Error::Memory)?;
        self.prepared = true;
        Ok(())
    }
    pub fn program(&self) -> Result<ProgramInfo, Error> {
        if !self.prepared || self.closing || self.closed {
            return Err(Error::State);
        }
        self.program.ok_or(Error::State)
    }
    pub fn read_instance(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        if !self.prepared || self.closing || self.closed {
            return Err(Error::State);
        }
        self.vm.read_instance(offset, bytes).map_err(Error::Vm)
    }
    /// Retryable unpublished cleanup. No GPU mutex may be held by the caller.
    /// Context retirement precedes mappings/backing and ID release. Failure
    /// leaves the remaining graph reachable; it never advances to publication.
    ///
    /// # Safety
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding this GPU's
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order (required by `MethodBuffers::close`).
    pub unsafe fn close(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        self.closing = true;
        if let Some(context) = self.context.as_mut() {
            context.close().map_err(Error::Context)?;
        }
        if let Some(mut context) = self.context.take() {
            // SAFETY: `context.close()` succeeded above and `Option::take()` moved ownership
            // exclusively to this local, so dropping it once cannot alias or double-drop.
            unsafe {
                ManuallyDrop::drop(&mut context);
            }
        }
        // SAFETY: Caller upholds `close`'s `# Safety` contract (active module and sleepable
        // process context with no spinlock/RCU read-side section or recursive GPU operation mutex,
        // consistent lock order), satisfying `MethodBuffers::close`.
        unsafe { self.methods.close() }.map_err(Error::Methods)?;
        self.vm.close().map_err(Error::Vm)?;
        self.memory.close().map_err(Error::Memory)?;
        self.ids.rollback_unpublished().map_err(Error::Ids)?;
        // SAFETY: `methods`, `vm`, `memory`, and `ids` all completed their unpublished close or
        // rollback steps above; `self.closing` was already set and `self.closed` is set immediately
        // after so no method will access or drop these `ManuallyDrop` fields again.
        unsafe {
            ManuallyDrop::drop(&mut self.methods);
            ManuallyDrop::drop(&mut self.vm);
            ManuallyDrop::drop(&mut self.memory);
            ManuallyDrop::drop(&mut self.ids);
        }
        self.closed = true;
        Ok(())
    }
}
