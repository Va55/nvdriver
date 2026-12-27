//! Owned coherent BAR2 tables, instance backing and explicit root-bind operations.
//! The selected format2 tree covers the admitted full-board windows. Binding
//! requires real register and timeout providers; bind completion alone proves
//! neither TLB/data drain nor producer activation or IRQ ownership.
use crate::{
    dma::LinuxDma,
    fault_owner::{self, FaultOwner},
    gpu::LockedGpuRegisters,
    instance::LinuxInstance,
    page_tables::UnpublishedRoot,
};
use core::{ffi::c_void, mem::ManuallyDrop};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{self, Constraints, Manager},
    gpu::timeout::{self, GpuId, Session},
    memory::{Reservation, VaError, VaSpace},
    mmu::{
        bar2::{self, BoardPlan},
        instance::{InstancePin, Update, VaLimit},
        ramin::{self, BaseFeatures, RootDescriptor, Target},
        rm_tlb,
        table_store::{self, TablePins},
        Aperture, Architecture, Protection, Pte,
    },
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenRange {
    pub start: u64,
    pub end_exclusive: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    New,
    Reserved,
    Building,
    Staged,
    Frozen,
    Failed,
    Closing,
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Range(VaError),
    Fault(fault_owner::Error),
    Dma(dma::Error),
    Backend(dma::BackendError),
    Tables(table_store::Error),
    Board(bar2::Error),
    Instance(nv_rs_core::mmu::instance::Error),
    Ramin(ramin::Error),
    Timeout,
    SafetyCap,
    SessionGpuMismatch,
    Service(NvStatus),
    Tlb(rm_tlb::Error),
}
pub use nv_rs_core::mmu::bar2::BindMode;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindPhase {
    WriteAttempted,
    Fenced,
    Waiting,
    Complete,
    ResetSkipped,
    Failed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindPoll {
    Pending,
    Complete,
    ResetSkipped,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindProgress {
    pub mode: BindMode,
    pub phase: BindPhase,
    pub word: u32,
    pub gpu: GpuId,
    pub remaining: u32,
    pub last_timeout: NvStatus,
    pub failure: Option<Error>,
}
/// Owns both target DMA backing and actual PTE hierarchy through any failure.
/// No Drop releases either GPU/module pins or device-accessible memory.
/// This is a dedicated unpublished address-space candidate, not a suballocator
/// attached to an existing live BAR2 root. Installation must merge/preserve all
/// other BAR2 mappings and validate actual root format/VA limit first.
pub struct FaultBar2<R, const N: usize> {
    fault: Option<ManuallyDrop<FaultOwner<R>>>,
    root: Option<UnpublishedRoot<N>>,
    pending_dma: Option<LinuxDma>,
    range: HiddenRange,
    space: Option<VaSpace<1>>,
    reservation: Option<Reservation>,
    pins: Option<TablePins<N>>,
    phase: Phase,
    mapped_pages: u64,
    extent: Option<(u64, u64)>,
    board: Option<BoardPlan>,
    sparse_pages: u64,
    instance: Option<LinuxInstance>,
    instance_pin: Option<InstancePin>,
    pending_instance_dma: Option<LinuxDma>,
    bind: Option<BindProgress>,
    bind_registers: Option<LockedGpuRegisters>,
    tlb: Option<rm_tlb::Invalidate>,
    tlb_registers: Option<LockedGpuRegisters>,
}
impl<R, const N: usize> FaultBar2<R, N> {
    /// Construct in caller-owned storage; no DMA or virtual mapping is published.
    #[inline(always)]
    pub fn new(fault: FaultOwner<R>, range: HiddenRange) -> Self {
        Self {
            fault: Some(ManuallyDrop::new(fault)),
            root: None,
            pending_dma: None,
            range,
            space: None,
            reservation: None,
            pins: None,
            phase: Phase::New,
            mapped_pages: 0,
            extent: None,
            board: None,
            sparse_pages: 0,
            instance: None,
            instance_pin: None,
            pending_instance_dma: None,
            bind: None,
            bind_registers: None,
            tlb: None,
            tlb_registers: None,
        }
    }
    /// # Safety
    /// Same PCI/removal/operation and live module-context requirements as the
    /// FaultOwner factory. Caller owns this actual hidden BAR2 range for a new
    /// unpublished address space and has recovered its actual platform policy.
    /// No pre-existing live BAR2 mappings/root may be replaced by this tree.
    /// The target fault buffer has never been activated or published elsewhere.
    /// This creates actual coherent tables but does not authorize hardware use.
    pub unsafe fn initialize(&mut self, pci: *mut c_void, bits: u32) -> Result<(), Error> {
        // SAFETY: Caller upholds `initialize`'s `# Safety` contract (owned PCI/removal/module
        // serialization, unpublished hidden BAR2 range), forwarded to `self.build`.
        unsafe {
            if self.phase != Phase::New {
                return Err(Error::State);
            }
            let result = self.build(pci, bits);
            if result.is_err() {
                self.phase = Phase::Failed;
            }
            result
        }
    }
    /// Prepare both complete board windows using a real initialized-format plan.
    /// # Safety
    /// initialize's conditions apply. The plan derives from actual board visible/
    /// hidden policy and ALL original demand contributors. No other BAR2 users or
    /// mappings exist in this dedicated new root, or they must first be preserved
    /// and rebuilt. It is not valid to substitute a small per-fault aperture.
    pub unsafe fn initialize_board(
        &mut self,
        pci: *mut c_void,
        bits: u32,
        plan: BoardPlan,
    ) -> Result<(), Error> {
        // SAFETY: Caller upholds `initialize_board`'s `# Safety` contract (same PCI/module
        // serialization as `initialize` plus genuine complete `BoardPlan`), forwarded to `build`.
        unsafe {
            if self.phase != Phase::New {
                return Err(Error::State);
            }
            let result = (|| {
                if self.range.start != plan.hidden().start()
                    || self.range.end_exclusive != plan.hidden().end_exclusive()
                {
                    return Err(Error::Board(bar2::Error::Window));
                }
                if self
                    .fault
                    .as_ref()
                    .ok_or(Error::State)?
                    .unpublished_logical_bytes()
                    .map_err(Error::Fault)?
                    != u64::from(plan.demand().nonreplayable_bytes())
                {
                    return Err(Error::Board(bar2::Error::Demand));
                }
                self.board = Some(plan);
                self.build(pci, bits)
            })();
            if result.is_err() {
                self.phase = Phase::Failed;
            }
            result
        }
    }
    unsafe fn build(&mut self, pci: *mut c_void, bits: u32) -> Result<(), Error> {
        // SAFETY: Called only from `initialize`/`initialize_board`, whose callers uphold the
        // owned PCI/DMA-mask/module-context contract required by `bar2_table_backend`.
        unsafe {
            let fault = self.fault.as_ref().ok_or(Error::State)?;
            let extent = fault.unpublished_extent().map_err(Error::Fault)?;
            // Full49-bit4K formats are implemented. No truncated BAR2 root shape is
            // inferred from a hidden range; installation still validates that shape.
            if self.range.end_exclusive > 1u64 << 49 {
                return Err(Error::Range(VaError::InvalidRange));
            }
            self.extent = Some(extent);
            self.space = Some(
                VaSpace::new(self.range.start, self.range.end_exclusive, 4096)
                    .map_err(Error::Range)?,
            );
            let reservation = self
                .space
                .as_mut()
                .ok_or(Error::State)?
                .allocate(extent.1, 4096)
                .map_err(Error::Range)?;
            self.reservation = Some(reservation);
            self.phase = Phase::Reserved;
            let backend = fault.bar2_table_backend(pci, bits).map_err(Error::Fault)?;
            let manager = match Manager::<_, N>::new_retaining(
                backend,
                Constraints {
                    dma_bits: bits as u8,
                    max_segment_bytes: 4096,
                    segment_boundary_mask: u64::MAX,
                },
            ) {
                Ok(m) => m,
                Err((error, backend)) => {
                    self.pending_dma = Some(backend);
                    return Err(Error::Dma(error));
                }
            };
            self.root = Some(UnpublishedRoot::uninitialized(
                manager,
                Architecture::Volta,
                false,
            ));
            self.phase = Phase::Building;
            self.root
                .as_mut()
                .ok_or(Error::State)?
                .initialize()
                .map_err(Error::Tables)?;
            if let Some(plan) = self.board {
                for window in [plan.visible(), Some(plan.hidden())].into_iter().flatten() {
                    for va in (window.start()..window.end_exclusive()).step_by(4096) {
                        self.root
                            .as_mut()
                            .ok_or(Error::State)?
                            .sparsify_4k(va)
                            .map_err(Error::Tables)?;
                        self.sparse_pages += 1;
                    }
                }
            }
            for offset in (0..extent.1).step_by(4096) {
                // Selected sysmem/format2 fault template: valid, coherent aperture,
                // no kind/RO/atomic-disable bits. Actual GV100 cache property is
                // verified from original005794 (byte468==1 for chipindex0x23).
                let pte = Pte {
                    address: extent.0 + offset,
                    aperture: Aperture::SystemCoherent,
                    protection: Protection::ReadWriteAtomic,
                    cached: false,
                    access_counters_disabled: false,
                };
                self.root
                    .as_mut()
                    .ok_or(Error::State)?
                    .map_4k(reservation.start + offset, pte)
                    .map_err(Error::Tables)?;
                self.mapped_pages += 1;
            }
            self.fault
                .as_ref()
                .ok_or(Error::State)?
                .unpublished_extent()
                .map_err(Error::Fault)?;
            self.phase = Phase::Staged;
            Ok(())
        }
    }
    /// Prepare the exact039298 BAR2 instance in actual coherent DMA memory.
    /// # Safety
    /// Same owned PCI/configuration/removal/live-module serialization as initialize.
    /// The root is still unpublished. This selected new driver placement uses
    /// coherent, GPU-volatile system-memory PDB backing (not a VRAM descriptor).
    /// The actual format object and complete board plan must already be present.
    pub unsafe fn prepare_instance(&mut self, pci: *mut c_void, bits: u32) -> Result<(), Error> {
        // SAFETY: Caller upholds `prepare_instance`'s `# Safety` contract (owned PCI/module
        // serialization, unpublished root, valid board plan), forwarded to `build_instance`.
        unsafe {
            if self.phase != Phase::Staged || self.instance.is_some() {
                return Err(Error::State);
            }
            let result = self.build_instance(pci, bits);
            if result.is_err() {
                self.phase = Phase::Failed;
            }
            result
        }
    }
    unsafe fn build_instance(&mut self, pci: *mut c_void, bits: u32) -> Result<(), Error> {
        // SAFETY: Called only from `prepare_instance`, whose caller upholds the owned
        // PCI/DMA-mask/module-context contract required by `bar2_table_backend`.
        unsafe {
            let plan = self.board.ok_or(Error::State)?;
            let root_address = self
                .root
                .as_ref()
                .ok_or(Error::State)?
                .dma_address()
                .map_err(Error::Tables)?;
            let backend = self
                .fault
                .as_ref()
                .ok_or(Error::State)?
                .bar2_table_backend(pci, bits)
                .map_err(Error::Fault)?;
            let manager = match Manager::<_, 1>::new_retaining(
                backend,
                Constraints {
                    dma_bits: bits as u8,
                    max_segment_bytes: 4096,
                    segment_boundary_mask: u64::MAX,
                },
            ) {
                Ok(manager) => manager,
                Err((error, backend)) => {
                    self.pending_instance_dma = Some(backend);
                    return Err(Error::Dma(error));
                }
            };
            self.instance = Some(LinuxInstance::new(manager));
            let instance = self.instance.as_mut().ok_or(Error::State)?;
            instance.initialize().map_err(Error::Instance)?;
            let pdb = ramin::encode_pdb(
                Some(RootDescriptor {
                    dma_address: root_address,
                    aperture: ramin::Aperture::SystemCoherent,
                    volatile: true,
                }),
                Target::Base,
                false,
                BaseFeatures {
                    version2: plan.format().version() == 2,
                    big_page_64k: plan.format().big_page_size() == 65536,
                },
            )
            .map_err(Error::Ramin)?;
            instance
                .commit(Update {
                    pdb,
                    va_limit: Some(VaLimit {
                        offset: 0x208,
                        value: plan.va_limit() | 4095,
                    }),
                    ats: None,
                    magic: None,
                })
                .map_err(Error::Instance)?;
            instance.flush_system_memory().map_err(Error::Instance)?;
            self.fault
                .as_ref()
                .ok_or(Error::State)?
                .unpublished_extent()
                .map_err(Error::Fault)?;
            Ok(())
        }
    }
    pub fn sparse_pages(&self) -> u64 {
        self.sparse_pages
    }
    pub fn board_plan(&self) -> Option<BoardPlan> {
        self.board
    }
    pub fn unpublished_instance_address(&self) -> Result<u64, Error> {
        if !matches!(self.phase, Phase::Staged | Phase::Frozen) {
            return Err(Error::State);
        }
        self.instance
            .as_ref()
            .ok_or(Error::State)?
            .dma_address()
            .map_err(Error::Instance)
    }
    pub fn inspect_instance(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        if self.phase != Phase::Staged {
            return Err(Error::State);
        }
        self.instance
            .as_mut()
            .ok_or(Error::State)?
            .read_unpublished(offset, bytes)
            .map_err(Error::Instance)
    }
    pub fn inspect_virtual_page(&mut self, va: u64) -> Result<[u64; 5], Error> {
        if self.phase != Phase::Staged {
            return Err(Error::State);
        }
        let plan = self.board.ok_or(Error::State)?;
        if ![plan.visible(), Some(plan.hidden())]
            .into_iter()
            .flatten()
            .any(|w| va >= w.start() && va < w.end_exclusive())
        {
            return Err(Error::State);
        }
        self.root
            .as_mut()
            .ok_or(Error::State)?
            .inspect_4k(va)
            .map_err(Error::Tables)
    }
    /// Issue actual selected039307 BAR2 bind through this same GPU's locked
    /// Linux register backend and real CPU full fence. No wait is skipped into
    /// completion. Physical mode is an explicit teardown/recovery operation.
    /// # Safety
    /// Actual selected physical GV100 PF access routing is initialized. All
    /// competing BAR2 users/producers/IRQs are quiesced and no original-driver
    /// root is being replaced. `gpu` is this owner's real runtime identity. The
    /// complete board plan, selected format and coherent instance are actual.
    /// No BAR2 accesses may start before bind completion and subsequent required
    /// TLB/sysmembar/CPU-visible scratch setup. Must run in an active module,
    /// sleepable process context with no spinlock or RCU read-side section held
    /// and consistent registry/operation/PCI lock order; keep this owner on
    /// this task while its operation guard is retained and do not recursively
    /// acquire that lock.
    pub unsafe fn issue_bind(&mut self, mode: BindMode, gpu: GpuId) -> Result<(), Error> {
        // SAFETY: Caller upholds `issue_bind`'s `# Safety` contract (quiesced competing BAR2
        // users, real runtime identity, complete board plan/instance, active module and sleepable
        // process context with no spinlock or RCU read-side section held, consistent lock order,
        // stays on acquiring task without recursive operation mutex acquisition).
        unsafe {
            if self.phase != Phase::Frozen
                || self.board.is_none()
                || self.pins.is_none()
                || self.instance_pin.is_none()
                || self.bind_registers.is_some()
                || self.tlb_registers.is_some()
            {
                return Err(Error::State);
            }
            if (mode == BindMode::Virtual && self.bind.is_some())
                || (mode == BindMode::Physical && self.bind.is_none())
            {
                return Err(Error::State);
            }
            let location = if mode == BindMode::Virtual {
                Some(bar2::InstanceLocation {
                    address: self.unpublished_instance_address()?,
                    aperture: ramin::Aperture::SystemCoherent,
                })
            } else {
                None
            };
            let word = bar2::encode_bind(mode, location).map_err(Error::Board)?;
            let registers = self
                .fault
                .as_ref()
                .ok_or(Error::State)?
                .bar2_registers()
                .map_err(Error::Fault)?;
            self.bind_registers = Some(registers);
            self.bind = Some(BindProgress {
                mode,
                phase: BindPhase::WriteAttempted,
                word,
                gpu,
                remaining: 0,
                last_timeout: NvStatus::OK,
                failure: None,
            });
            let result = (|| {
                self.bind_registers
                    .as_mut()
                    .ok_or(Error::State)?
                    .write(0x1714, word)
                    .map_err(|code| Error::Fault(fault_owner::Error::Gpu(code)))?;
                // Linux's actual full mb is stronger than original WC sfence; it
                // does not claim that the bind or prior GPU memory accesses finished.
                self.fault
                    .as_mut()
                    .ok_or(Error::State)?
                    .flush_bar2_cpu_writes()
                    .map_err(Error::Fault)?;
                self.bind.as_mut().ok_or(Error::State)?.phase = BindPhase::Fenced;
                Ok(())
            })();
            if let Err(error) = result {
                self.fail_bind(error);
            }
            result
        }
    }
    pub fn bind_progress(&self) -> Option<&BindProgress> {
        self.bind.as_ref()
    }
    /// Supply the real same-GPU timeout/thread/journal owner. It executes under
    /// this already-held operation guard and must not recursively acquire it.
    /// Reset's native NV_OK is represented as ResetSkipped, never completion.
    pub fn begin_bind_wait<T: timeout::Io>(
        &mut self,
        timing: &mut T,
        session: &mut Session,
    ) -> Result<BindPoll, Error> {
        if self.phase != Phase::Frozen
            || self
                .bind
                .as_ref()
                .is_none_or(|p| p.phase != BindPhase::Fenced)
        {
            return Err(Error::State);
        }
        let result = (|| {
            let progress = self.bind.as_mut().ok_or(Error::State)?;
            if progress.phase != BindPhase::Fenced {
                return Err(Error::State);
            }
            if session.gpu_id() != Some(progress.gpu) {
                return Err(Error::SessionGpuMismatch);
            }
            let state = timing.gpu_state(progress.gpu).map_err(Error::Service)?;
            if state.reset_917 || state.reset_918 != 0 || state.reset_926 {
                progress.phase = BindPhase::ResetSkipped;
                return Ok(BindPoll::ResetSkipped);
            }
            progress.remaining = session.begin(timing).map_err(Error::Service)?.get();
            progress.phase = BindPhase::Waiting;
            Ok(BindPoll::Pending)
        })();
        if let Err(error) = result {
            self.fail_bind(error);
        }
        result
    }
    /// Original loop reads hardware first, then observes prior timeout status,
    /// then timeoutCheck(line15d8). Clear bits win over prior expiry. The exact
    /// selected spin-loop049819 is return-only; no delay callback is fabricated.
    pub fn poll_bind<T: timeout::Io>(
        &mut self,
        timing: &mut T,
        session: &mut Session,
    ) -> Result<BindPoll, Error> {
        if self.phase != Phase::Frozen
            || self
                .bind
                .as_ref()
                .is_none_or(|p| !matches!(p.phase, BindPhase::Waiting | BindPhase::Complete))
        {
            return Err(Error::State);
        }
        let result = (|| {
            let progress = self.bind.as_mut().ok_or(Error::State)?;
            if progress.phase == BindPhase::Complete {
                return Ok(BindPoll::Complete);
            }
            if progress.phase != BindPhase::Waiting {
                return Err(Error::State);
            }
            if session.gpu_id() != Some(progress.gpu) {
                return Err(Error::SessionGpuMismatch);
            }
            let status = self
                .bind_registers
                .as_mut()
                .ok_or(Error::State)?
                .read(0x1710)
                .map_err(|code| Error::Fault(fault_owner::Error::Gpu(code)))?;
            if status & 0xc == 0 {
                progress.phase = BindPhase::Complete;
                return Ok(BindPoll::Complete);
            }
            if progress.last_timeout == timeout::EXPIRED {
                return Err(Error::Timeout);
            }
            if progress.remaining == 0 {
                return Err(Error::SafetyCap);
            }
            progress.remaining -= 1;
            progress.last_timeout = session.check(timing, 0x15d8).map_err(Error::Service)?;
            Ok(BindPoll::Pending)
        })();
        match result {
            Ok(BindPoll::Complete) => {
                self.bind_registers = None;
            }
            Err(error) => self.fail_bind(error),
            _ => {}
        }
        result
    }
    /// # Safety
    /// Caller has admitted the actual selected physical monolithic GV100 path:
    /// no SLI/FW routing, no concurrent invalidates, and genuine initialized
    /// wrapper state. Runtime identity and timeout services are the same GPU.
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held and consistent registry/operation/PCI lock
    /// order; this owner stays on the acquiring task, timeout services may not
    /// recurse into its operation mutex, and all table/target/instance pins
    /// stay retained.
    pub unsafe fn begin_tlb_completion<T: timeout::Io>(
        &mut self,
        timing: &mut T,
        session: &mut Session,
    ) -> Result<(), Error> {
        // SAFETY: Caller upholds `begin_tlb_completion`'s `# Safety` contract (monolithic GV100
        // path, no concurrent invalidates, same-GPU identity, active module and sleepable process
        // context with no spinlock or RCU read-side section held, consistent lock order, stays on
        // acquiring task without recursive operation mutex acquisition, all pins retained).
        unsafe {
            let bind = self.bind.ok_or(Error::State)?;
            if self.phase != Phase::Frozen
                || bind.mode != BindMode::Virtual
                || bind.phase != BindPhase::Complete
                || self.bind_registers.is_some()
                || self.tlb.is_some()
                || self.tlb_registers.is_some()
                || self.pins.is_none()
                || self.instance_pin.is_none()
            {
                return Err(Error::State);
            }
            let operation =
                rm_tlb::Invalidate::coherent_root(bind.gpu, self.unpublished_root_address()?)
                    .map_err(Error::Tlb)?;
            let registers = self
                .fault
                .as_ref()
                .ok_or(Error::State)?
                .bar2_registers()
                .map_err(Error::Fault)?;
            self.tlb_registers = Some(registers);
            self.tlb = Some(operation);
            self.tlb
                .as_mut()
                .ok_or(Error::State)?
                .begin(timing, session)
                .map_err(Error::Tlb)
        }
    }
    pub fn tlb_phase(&self) -> Option<rm_tlb::Phase> {
        self.tlb.as_ref().map(rm_tlb::Invalidate::phase)
    }
    /// Actual current-thread timeout reset is supplied by the retained thread
    /// owner adapter. Complete means this invalidate plus two sysmembars only;
    /// no producer/channel/IRQ quiescence is inferred, and no pins are released.
    pub fn poll_tlb_completion<T: timeout::Io, S: rm_tlb::FlushServices>(
        &mut self,
        timing: &mut T,
        session: &mut Session,
        services: &mut S,
    ) -> Result<rm_tlb::Poll, Error> {
        if self.phase != Phase::Frozen
            || self
                .bind
                .is_none_or(|b| b.mode != BindMode::Virtual || b.phase != BindPhase::Complete)
        {
            return Err(Error::State);
        }
        if self.tlb_phase() == Some(rm_tlb::Phase::Complete) {
            return Ok(rm_tlb::Poll::Complete);
        }
        let result = self
            .tlb
            .as_mut()
            .ok_or(Error::State)?
            .poll(
                self.tlb_registers.as_mut().ok_or(Error::State)?,
                timing,
                session,
                services,
            )
            .map_err(Error::Tlb);
        if result == Ok(rm_tlb::Poll::Complete) {
            self.tlb_registers = None;
        }
        result
    }
    fn fail_bind(&mut self, error: Error) {
        if let Some(progress) = self.bind.as_mut() {
            progress.phase = BindPhase::Failed;
            progress.failure = Some(error);
        }
    }
    /// Release only CPU operation serialization for explicit hardware recovery.
    /// Every DMA/instance/root pin stays held. This proves neither bind success
    /// nor GPU quiescence and does not permit ordinary cleanup.
    pub fn release_bind_guard_for_recovery(&mut self) {
        self.bind_registers = None;
        self.tlb_registers = None;
        if let Some(tlb) = self.tlb.as_mut() {
            tlb.abandon();
        }
        if let Some(progress) = self.bind.as_mut() {
            if progress.phase != BindPhase::Complete {
                progress.phase = BindPhase::Failed;
                if progress.failure.is_none() {
                    progress.failure = Some(Error::State);
                }
            }
        }
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn mapped_pages(&self) -> u64 {
        self.mapped_pages
    }
    pub fn unpublished_virtual_address(&self) -> Result<u64, Error> {
        if !matches!(self.phase, Phase::Staged | Phase::Frozen) {
            return Err(Error::State);
        }
        Ok(self.reservation.ok_or(Error::State)?.start)
    }
    pub fn unpublished_root_address(&self) -> Result<u64, Error> {
        if !matches!(self.phase, Phase::Staged | Phase::Frozen) {
            return Err(Error::State);
        }
        self.root
            .as_ref()
            .ok_or(Error::State)?
            .dma_address()
            .map_err(Error::Tables)
    }
    pub fn backing_extent(&self) -> Option<(u64, u64)> {
        self.extent
    }
    pub fn inspect_page(&mut self, page: u64) -> Result<[u64; 5], Error> {
        if self.phase != Phase::Staged || page >= self.mapped_pages {
            return Err(Error::State);
        }
        let va = self.reservation.ok_or(Error::State)?.start + page * 4096;
        self.root
            .as_mut()
            .ok_or(Error::State)?
            .inspect_4k(va)
            .map_err(Error::Tables)
    }
    /// Pin all real page-table backing. This is not a root/TLB completion token.
    pub fn freeze(&mut self) -> Result<(), Error> {
        if self.phase != Phase::Staged {
            return Err(Error::State);
        }
        match self.root.as_mut().ok_or(Error::State)?.freeze() {
            Ok(pins) => {
                self.pins = Some(pins);
                if let Some(instance) = self.instance.as_mut() {
                    match instance.freeze() {
                        Ok(pin) => self.instance_pin = Some(pin),
                        Err(error) => {
                            self.phase = Phase::Failed;
                            return Err(Error::Instance(error));
                        }
                    }
                }
                self.phase = Phase::Frozen;
                Ok(())
            }
            Err(error) => {
                // Identifier exhaustion can fail before the root is frozen;
                // only a genuinely frozen tree retains a thaw capability.
                if self.root.as_ref().ok_or(Error::State)?.state() == table_store::State::Frozen {
                    self.pins = Some(error.pins);
                }
                self.phase = Phase::Failed;
                Err(Error::Tables(error.error))
            }
        }
    }
    /// # Safety
    /// Remove and complete every GPU root/walk/translation reference and any
    /// fault producer reference before thaw. IRQ/deferred users must be joined.
    /// A CPU fence, BAR2 bind issuance or soft removal flag is not completion.
    pub unsafe fn thaw_after_gpu_quiescence(&mut self) -> Result<(), Error> {
        // SAFETY: Caller upholds `thaw_after_gpu_quiescence`'s `# Safety` contract (every GPU
        // root/walk/translation, fault producer, and IRQ/deferred consumer has been quiesced).
        unsafe {
            self.bind_registers = None;
            self.tlb_registers = None;
            if let Some(pin) = self.instance_pin.take() {
                match self
                    .instance
                    .as_mut()
                    .ok_or(Error::State)?
                    .thaw_after_gpu_quiescence(pin)
                {
                    Ok(()) => {}
                    Err((error, pin)) => {
                        self.instance_pin = Some(pin);
                        return Err(Error::Instance(error));
                    }
                }
            }
            let pins = self.pins.take().ok_or(Error::State)?;
            match self
                .root
                .as_mut()
                .ok_or(Error::State)?
                .thaw_after_gpu_quiescence(pins)
            {
                Ok(()) => {
                    self.phase = Phase::Staged;
                    Ok(())
                }
                Err(error) => {
                    self.pins = Some(error.pins);
                    Err(Error::Tables(error.error))
                }
            }
        }
    }
    /// Only for trees never installed or already explicitly thawed following
    /// actual GPU quiescence. Partial cleanup retains VA and target backing.
    pub fn close_unpublished(&mut self) -> Result<(), Error> {
        if self.phase == Phase::Closed || self.pins.is_some() || self.instance_pin.is_some() {
            return Err(Error::State);
        }
        self.phase = Phase::Closing;
        if let Some(instance) = self.instance.as_mut() {
            instance.close().map_err(Error::Instance)?;
        }
        self.instance = None;
        if let Some(backend) = self.pending_instance_dma.as_mut() {
            backend.close_in_place().map_err(Error::Backend)?;
        }
        self.pending_instance_dma = None;
        if let Some(root) = self.root.as_mut() {
            root.drain_and_close().map_err(Error::Tables)?;
        }
        self.root = None;
        if let Some(backend) = self.pending_dma.as_mut() {
            backend.close_in_place().map_err(Error::Backend)?;
        }
        self.pending_dma = None;
        if let Some(fault) = self.fault.as_mut() {
            fault.close_unpublished().map_err(Error::Fault)?;
        }
        // All actual DMA owners closed before their hidden reservation is freed.
        if let Some(reservation) = self.reservation {
            self.space
                .as_mut()
                .ok_or(Error::State)?
                .release(reservation)
                .map_err(Error::Range)?;
            self.reservation = None;
        }
        // close_unpublished already released every field resource and GPU lease.
        self.fault = None;
        self.phase = Phase::Closed;
        Ok(())
    }
}
