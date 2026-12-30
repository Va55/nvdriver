//! Real coherent SYS-only seven-buffer VM for the first selected GV100 program.
//! Preparation/freeze never installs a channel or claims GPU execution.
use crate::{dma::LinuxDma, gpu::GpuLease, instance::LinuxInstance, page_tables::UnpublishedRoot};
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop},
    ptr::{self, NonNull},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{self, Constraints, Handle, Manager, Pin, PinKind},
    gpu::pf_construct::{PciSelection, Profile},
    mmu::{
        self,
        instance::InstancePin,
        ramin::Word,
        table_store::{self, TablePins},
        Aperture, Architecture, Protection, Pte,
    },
};
const PAGE: u64 = 4096;
const ROLES: usize = 7;
const TABLES: usize = 5;
unsafe extern "C" {
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
    fn nv_rs_clock_store_process_context() -> bool;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Role {
    Code = 0,
    Constants = 1,
    Output = 2,
    Qmd = 3,
    Completion = 4,
    Pushbuffer = 5,
    Gpfifo = 6,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Building,
    Writable,
    Frozen,
    Failed,
    Closing,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Layout,
    Input,
    Gpu(i32),
    Profile(NvStatus),
    Dma(dma::Error),
    Backend(dma::BackendError),
    Tables(table_store::Error),
    Instance(mmu::instance::Error),
}
#[derive(Clone, Copy)]
pub struct Layout {
    base: u64,
    limit: u64,
}
impl Layout {
    /// Independent per-instance VA namespace, with seven adjacent 4K mappings in
    /// one 2MiB range. Completion VA satisfies QMD2.2's 40-bit release field.
    pub fn from_base(base: u64) -> Result<Self, Error> {
        let end = base.checked_add(PAGE * ROLES as u64).ok_or(Error::Layout)?;
        let limit = (base | ((1u64 << 21) - 1))
            .checked_add(1)
            .ok_or(Error::Layout)?;
        if base == 0
            || base & (PAGE - 1) != 0
            || end > limit
            || limit > 1u64 << 49
            || base + PAGE * 4 >= 1u64 << 40
        {
            return Err(Error::Layout);
        }
        Ok(Self { base, limit })
    }
    pub fn address(self, role: Role) -> u64 {
        self.base + role as u64 * PAGE
    }
    pub fn limit(self) -> u64 {
        self.limit
    }
}
pub struct Program<'a> {
    pub code: &'a [u8],
    pub constants: &'a [u8],
    pub output_initial: &'a [u8],
    pub qmd: &'a [u8],
}
struct Workspace {
    gpu: Option<ManuallyDrop<GpuLease>>,
    layout: Layout,
    phase: Phase,
    buffers: Option<Manager<LinuxDma, ROLES>>,
    handles: [Option<Handle>; ROLES],
    pins: [Option<Pin>; ROLES],
    root: Option<UnpublishedRoot<TABLES>>,
    root_pins: Option<TablePins<TABLES>>,
    instance: Option<LinuxInstance>,
    instance_pin: Option<InstancePin>,
    pending: Option<LinuxDma>,
    completion_observed: Option<u32>,
}
pub struct SmallVm {
    pointer: Option<NonNull<Workspace>>,
}
pub struct PrepareFailure {
    pub error: Error,
    pub owner: Option<SmallVm>,
    pub gpu: Option<GpuLease>,
}
fn constraints() -> Constraints {
    Constraints {
        dma_bits: 32,
        max_segment_bytes: u64::MAX,
        segment_boundary_mask: u64::MAX,
    }
}
impl SmallVm {
    /// # Safety
    /// pci is the same actual driver-owned PCI lease as gpu. Caller owns module
    /// execution context and serializes probe/removal, and calls from sleepable
    /// process context without holding any spinlock, RCU read-side lock, or the
    /// GPU operation mutex (required by `GpuLease::lock_register_io`). No
    /// original-owned GPU is admitted. This creates unpublished coherent memory
    /// only; actual engine, root/TLB/IRQ/channel initialization remains a
    /// separate required owner.
    pub unsafe fn prepare(
        gpu: GpuLease,
        pci: *mut c_void,
        layout: Layout,
        program: Program<'_>,
    ) -> Result<Self, PrepareFailure> {
        // SAFETY: Process context is checked before allocating `Workspace` via
        // `nv_rs_clock_store_alloc`; every field of `Workspace` is initialized via raw field
        // pointers before forming any reference; and `build` inherits `prepare`'s `# Safety`
        // contract for `pci` and `GpuLease::lock_register_io`.
        unsafe {
            if !nv_rs_clock_store_process_context() {
                return Err(PrepareFailure {
                    error: Error::Gpu(-11),
                    owner: None,
                    gpu: Some(gpu),
                });
            }
            let Some(pointer) = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<Workspace>()).cast::<Workspace>(),
            ) else {
                return Err(PrepareFailure {
                    error: Error::Gpu(-12),
                    owner: None,
                    gpu: Some(gpu),
                });
            };
            let raw = pointer.as_ptr();
            // Construct into actual allocated storage: no large temporary owner on
            // the kernel stack, and every initialized child stays reachable on error.
            ptr::addr_of_mut!((*raw).gpu).write(Some(ManuallyDrop::new(gpu)));
            ptr::addr_of_mut!((*raw).layout).write(layout);
            ptr::addr_of_mut!((*raw).phase).write(Phase::Building);
            ptr::addr_of_mut!((*raw).buffers).write(None);
            ptr::addr_of_mut!((*raw).handles).write([None; ROLES]);
            for index in 0..ROLES {
                ptr::addr_of_mut!((*raw).pins)
                    .cast::<Option<Pin>>()
                    .add(index)
                    .write(core::hint::black_box(None));
            }
            ptr::addr_of_mut!((*raw).root).write(None);
            ptr::addr_of_mut!((*raw).root_pins).write(None);
            ptr::addr_of_mut!((*raw).instance).write(None);
            ptr::addr_of_mut!((*raw).instance_pin).write(None);
            ptr::addr_of_mut!((*raw).pending).write(None);
            ptr::addr_of_mut!((*raw).completion_observed).write(None);
            let mut owner = Self {
                pointer: Some(pointer),
            };
            match owner.build(pci, program) {
                Ok(()) => Ok(owner),
                Err(error) => {
                    owner.work_mut().unwrap().phase = Phase::Failed;
                    Err(PrepareFailure {
                        error,
                        owner: Some(owner),
                        gpu: None,
                    })
                }
            }
        }
    }
    fn work(&self) -> Result<&Workspace, Error> {
        // SAFETY: While `self.pointer` is `Some`, it points to the fully initialized `Workspace`
        // allocation exclusively owned by `self`.
        Ok(unsafe { self.pointer.ok_or(Error::State)?.as_ref() })
    }
    fn work_mut(&mut self) -> Result<&mut Workspace, Error> {
        // SAFETY: While `self.pointer` is `Some`, `&mut self` grants exclusive access to the
        // fully initialized `Workspace` allocation.
        Ok(unsafe { self.pointer.as_mut().ok_or(Error::State)?.as_mut() })
    }
    #[inline(never)]
    unsafe fn build(&mut self, pci: *mut c_void, program: Program<'_>) -> Result<(), Error> {
        // SAFETY: Called only from `prepare`, whose `# Safety` contract guarantees `pci` is the
        // live driver-owned PCI handle matching `gpu` and that the caller is in sleepable process
        // context without holding any spinlock, RCU read lock, or the GPU operation mutex
        // (satisfying `lock_register_io` and `LinuxDma::from_owned_pci`).
        unsafe {
            if program.code.is_empty()
                || [
                    program.code,
                    program.constants,
                    program.output_initial,
                    program.qmd,
                ]
                .iter()
                .any(|b| b.len() > PAGE as usize)
            {
                return Err(Error::Input);
            }
            let work = self.work_mut()?;
            let gpu = work.gpu.as_ref().ok_or(Error::State)?;
            if !gpu.matches_pci(pci) {
                return Err(Error::Gpu(-22));
            }
            let boot = gpu.boot().map_err(Error::Gpu)?;
            let pci_info = gpu.pci_identity().map_err(Error::Gpu)?;
            let virtualization = if (boot.boot1 >> 16) & 3 == 1 {
                Some(
                    gpu.lock_register_io()
                        .map_err(Error::Gpu)?
                        .read(0x8f020)
                        .map_err(Error::Gpu)?,
                )
            } else {
                None
            };
            Profile::from_normal_pci(&PciSelection {
                boot42: boot.boot42,
                boot4: boot.boot1,
                virtualization_8f020: virtualization,
                linux_is_virtfn: pci_info.is_virtfn,
            })
            .map_err(Error::Profile)?;
            Self::create_buffers(work, pci)?;
            let buffers = work.buffers.as_mut().ok_or(Error::State)?;
            Self::initialize_buffers(buffers, &mut work.handles, program)?;
            Self::create_root(work, pci)?;
            Self::map_buffers(work)?;
            Self::create_instance(work, pci)?;
            work.phase = Phase::Writable;
            Ok(())
        }
    }
    #[inline(never)]
    unsafe fn create_buffers(work: &mut Workspace, pci: *mut c_void) -> Result<(), Error> {
        // SAFETY: Called from `build` after verifying `gpu.matches_pci(pci)` under `prepare`'s
        // `# Safety` contract, so `pci` is a live driver-owned PCI device for `from_owned_pci`.
        unsafe {
            let backend = LinuxDma::from_owned_pci(pci, 32).map_err(Error::Backend)?;
            work.buffers = Some(match Manager::new_retaining(backend, constraints()) {
                Ok(m) => m,
                Err((e, b)) => {
                    work.pending = Some(b);
                    return Err(Error::Dma(e));
                }
            });
            Ok(())
        }
    }
    #[inline(never)]
    fn initialize_buffers(
        buffers: &mut Manager<LinuxDma, ROLES>,
        handles: &mut [Option<Handle>; ROLES],
        program: Program<'_>,
    ) -> Result<(), Error> {
        for slot in handles.iter_mut() {
            let handle = match buffers.allocate(PAGE, PAGE) {
                Ok(h) => h,
                Err(e) => {
                    *slot = e.retained;
                    return Err(Error::Dma(e.error));
                }
            };
            *slot = Some(handle);
            for offset in (0..PAGE).step_by(64) {
                buffers
                    .write_cpu(handle, offset, &[0; 64])
                    .map_err(Error::Dma)?;
            }
        }
        for (role, data) in [
            (Role::Code, program.code),
            (Role::Constants, program.constants),
            (Role::Output, program.output_initial),
            (Role::Qmd, program.qmd),
        ] {
            buffers
                .write_cpu(handles[role as usize].ok_or(Error::State)?, 0, data)
                .map_err(Error::Dma)?;
        }
        for handle in handles.iter().flatten() {
            buffers
                .sync_for_device(*handle, 0, PAGE)
                .map_err(Error::Dma)?;
        }
        Ok(())
    }
    #[inline(never)]
    unsafe fn create_root(work: &mut Workspace, pci: *mut c_void) -> Result<(), Error> {
        // SAFETY: Called from `build` after verifying `gpu.matches_pci(pci)` under `prepare`'s
        // `# Safety` contract, so `pci` is a live driver-owned PCI device for `from_owned_pci`.
        unsafe {
            let backend = LinuxDma::from_owned_pci(pci, 32).map_err(Error::Backend)?;
            let manager = match Manager::new_retaining(backend, constraints()) {
                Ok(m) => m,
                Err((e, b)) => {
                    work.pending = Some(b);
                    return Err(Error::Dma(e));
                }
            };
            work.root = Some(UnpublishedRoot::uninitialized(
                manager,
                Architecture::Volta,
                false,
            ));
            work.root
                .as_mut()
                .ok_or(Error::State)?
                .initialize()
                .map_err(Error::Tables)
        }
    }
    #[inline(never)]
    fn map_buffers(work: &mut Workspace) -> Result<(), Error> {
        let root = work.root.as_mut().ok_or(Error::State)?;
        let buffers = work.buffers.as_ref().ok_or(Error::State)?;
        for (index, role) in [
            Role::Code,
            Role::Constants,
            Role::Output,
            Role::Qmd,
            Role::Completion,
            Role::Pushbuffer,
            Role::Gpfifo,
        ]
        .into_iter()
        .enumerate()
        {
            let info = buffers
                .info(work.handles[index].ok_or(Error::State)?)
                .map_err(Error::Dma)?;
            let address = info
                .mapping
                .ok_or(Error::Dma(dma::Error::NotMapped))?
                .address;
            root.map_4k(
                work.layout.address(role),
                Pte {
                    address,
                    aperture: Aperture::SystemCoherent,
                    protection: if !(2..5).contains(&index) {
                        Protection::ReadOnly
                    } else {
                        Protection::ReadWrite
                    },
                    cached: true,
                    access_counters_disabled: false,
                },
            )
            .map_err(Error::Tables)?;
        }
        Ok(())
    }
    #[inline(never)]
    unsafe fn create_instance(work: &mut Workspace, pci: *mut c_void) -> Result<(), Error> {
        // SAFETY: Called from `build` after verifying `gpu.matches_pci(pci)` under `prepare`'s
        // `# Safety` contract, so `pci` is a live driver-owned PCI device for `from_owned_pci`.
        unsafe {
            let root_address = work
                .root
                .as_ref()
                .ok_or(Error::State)?
                .dma_address()
                .map_err(Error::Tables)?;
            let backend = LinuxDma::from_owned_pci(pci, 32).map_err(Error::Backend)?;
            let manager = match Manager::new_retaining(backend, constraints()) {
                Ok(m) => m,
                Err((e, b)) => {
                    work.pending = Some(b);
                    return Err(Error::Dma(e));
                }
            };
            work.instance = Some(LinuxInstance::new(manager));
            let instance = work.instance.as_mut().ok_or(Error::State)?;
            instance.initialize().map_err(Error::Instance)?;
            instance
                .initialize_gv100_small_vm(root_address, work.layout.limit())
                .map_err(Error::Instance)?;
            instance.flush_system_memory().map_err(Error::Instance)?;
            Ok(())
        }
    }
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        self.work()
            .ok()
            .and_then(|w| w.gpu.as_ref())
            .is_some_and(|owner| owner.same_owner(gpu))
    }
    pub fn gpu_reference(&self) -> Result<GpuLease, Error> {
        self.work()?
            .gpu
            .as_ref()
            .ok_or(Error::State)?
            .try_clone()
            .map_err(Error::Gpu)
    }
    /// Device-visible DMA identity for diagnostics/physical fields only. It is
    /// neither the per-instance GPU VA nor a BAR2 virtual address.
    pub fn buffer_dma_address(&self, role: Role) -> Result<u64, Error> {
        let w = self.work()?;
        w.buffers
            .as_ref()
            .ok_or(Error::State)?
            .info(w.handles[role as usize].ok_or(Error::State)?)
            .map_err(Error::Dma)?
            .mapping
            .map(|m| m.address)
            .ok_or(Error::Dma(dma::Error::NotMapped))
    }
    pub fn phase(&self) -> Result<Phase, Error> {
        Ok(self.work()?.phase)
    }
    pub fn gpu_va(&self, role: Role) -> Result<u64, Error> {
        Ok(self.work()?.layout.address(role))
    }
    pub fn root_address(&self) -> Result<u64, Error> {
        self.work()?
            .root
            .as_ref()
            .ok_or(Error::State)?
            .dma_address()
            .map_err(Error::Tables)
    }
    pub fn instance_address(&self) -> Result<u64, Error> {
        self.work()?
            .instance
            .as_ref()
            .ok_or(Error::State)?
            .dma_address()
            .map_err(Error::Instance)
    }
    pub fn inspect_mapping(&mut self, role: Role) -> Result<[u64; 5], Error> {
        let w = self.work_mut()?;
        if w.phase != Phase::Writable {
            return Err(Error::State);
        }
        w.root
            .as_mut()
            .ok_or(Error::State)?
            .inspect_4k(w.layout.address(role))
            .map_err(Error::Tables)
    }
    pub fn read_instance(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let w = self.work_mut()?;
        if w.phase != Phase::Writable {
            return Err(Error::State);
        }
        w.instance
            .as_mut()
            .ok_or(Error::State)?
            .read_unpublished(offset, bytes)
            .map_err(Error::Instance)
    }
    /// Only exact FIFO/RAMFC-owned words; VM PDB/limit/ATS/masks/subcontexts
    /// cannot be overwritten by the channel builder. Commit at most five words.
    pub fn commit_ramfc(&mut self, words: &[Word]) -> Result<(), Error> {
        if words.iter().any(|w| {
            w.offset & 3 != 0
                || !(w.offset < 0x200 || matches!(w.offset, 0x210 | 0x214 | 0x218 | 0x220 | 0x224))
        }) {
            return Err(Error::Input);
        }
        let w = self.work_mut()?;
        if w.phase != Phase::Writable {
            return Err(Error::State);
        }
        let instance = w.instance.as_mut().ok_or(Error::State)?;
        let result = instance
            .commit_words(words)
            .and_then(|()| instance.flush_system_memory())
            .map_err(Error::Instance);
        if result.is_err() {
            w.phase = Phase::Failed;
        }
        result
    }
    pub fn write_buffer(&mut self, role: Role, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        let w = self.work_mut()?;
        if w.phase != Phase::Writable || role == Role::Completion {
            return Err(Error::State);
        }
        let manager = w.buffers.as_mut().ok_or(Error::State)?;
        let h = w.handles[role as usize].ok_or(Error::State)?;
        manager.write_cpu(h, offset, bytes).map_err(Error::Dma)?;
        manager
            .sync_for_device(h, offset, bytes.len() as u64)
            .map_err(Error::Dma)
    }
    pub fn read_buffer(&mut self, role: Role, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let w = self.work_mut()?;
        if w.phase != Phase::Writable {
            return Err(Error::State);
        }
        let manager = w.buffers.as_mut().ok_or(Error::State)?;
        let h = w.handles[role as usize].ok_or(Error::State)?;
        manager
            .sync_for_cpu(h, offset, bytes.len() as u64)
            .map_err(Error::Dma)?;
        manager.read_cpu(h, offset, bytes).map_err(Error::Dma)
    }
    pub fn freeze(&mut self) -> Result<(), Error> {
        let w = self.work_mut()?;
        if w.phase != Phase::Writable {
            return Err(Error::State);
        }
        let manager = w.buffers.as_mut().ok_or(Error::State)?;
        let completion = w.handles[Role::Completion as usize].ok_or(Error::State)?;
        manager
            .write_cpu(completion, 0, &[0u8; 4])
            .map_err(Error::Dma)?;
        manager
            .sync_for_device(completion, 0, 4)
            .map_err(Error::Dma)?;
        w.completion_observed = None;
        w.phase = Phase::Failed;
        let root = w.root.as_mut().ok_or(Error::State)?;
        root.freeze_retaining(&mut w.root_pins)
            .map_err(Error::Tables)?;
        w.instance_pin = Some(
            w.instance
                .as_mut()
                .ok_or(Error::State)?
                .freeze()
                .map_err(Error::Instance)?,
        );
        let manager = w.buffers.as_mut().ok_or(Error::State)?;
        for i in 0..ROLES {
            w.pins[i] = Some(
                manager
                    .pin(w.handles[i].ok_or(Error::State)?, PinKind::GpuMapping)
                    .map_err(Error::Dma)?,
            );
        }
        w.phase = Phase::Frozen;
        Ok(())
    }
    /// # Safety
    /// An actual submitted QMD must release this coherent word after its writes
    /// using the verified GPU system-memory release protocol. Nonzero expected
    /// value avoids interpreting the initialized0 as completion. A match alone
    /// does not quiesce the channel, instance, TLB or any other resource.
    pub unsafe fn completion_word(&mut self, expected: u32) -> Result<u32, Error> {
        // SAFETY: `Phase::Frozen` verifies the completion buffer is mapped and pinned, offset 0
        // is 4-byte aligned within the 4 KiB page, and caller's `# Safety` contract guarantees
        // the GPU release protocol for `read_shared_word`.
        unsafe {
            let w = self.work_mut()?;
            if w.phase != Phase::Frozen || expected == 0 {
                return Err(Error::State);
            }
            w.gpu
                .as_ref()
                .ok_or(Error::State)?
                .identity()
                .map_err(Error::Gpu)?;
            let manager = w.buffers.as_mut().ok_or(Error::State)?;
            let h = w.handles[Role::Completion as usize].ok_or(Error::State)?;
            let info = manager.info(h).map_err(Error::Dma)?;
            let value = manager
                .backend()
                .read_shared_word(
                    &info.backing,
                    &info.mapping.ok_or(Error::Dma(dma::Error::NotMapped))?,
                    0,
                )
                .map_err(Error::Backend)?;
            w.completion_observed = None;
            if value == expected {
                manager.sync_for_cpu(h, 0, PAGE).map_err(Error::Dma)?;
                w.completion_observed = Some(expected);
            }
            Ok(value)
        }
    }
    /// # Safety
    /// The verified QMD release is the last writer to this output range; no
    /// later GPU job/device producer races these reads. All VM pins stay held.
    pub unsafe fn output_word_after_release(
        &mut self,
        expected: u32,
        index: u32,
    ) -> Result<u32, Error> {
        // SAFETY: `Phase::Frozen` and `completion_observed == Some(expected)` confirm the output
        // page is mapped and pinned and the QMD release was observed; `index < 1024` keeps
        // `index * 4` 4-byte aligned within the 4 KiB output page; caller guarantees no racing GPU
        // writer.
        unsafe {
            let w = self.work_mut()?;
            if w.phase != Phase::Frozen
                || w.completion_observed != Some(expected)
                || expected == 0
                || index >= 1024
            {
                return Err(Error::State);
            }
            w.gpu
                .as_ref()
                .ok_or(Error::State)?
                .identity()
                .map_err(Error::Gpu)?;
            let manager = w.buffers.as_ref().ok_or(Error::State)?;
            let info = manager
                .info(w.handles[Role::Output as usize].ok_or(Error::State)?)
                .map_err(Error::Dma)?;
            manager
                .backend()
                .read_shared_word(
                    &info.backing,
                    &info.mapping.ok_or(Error::Dma(dma::Error::NotMapped))?,
                    u64::from(index) * 4,
                )
                .map_err(Error::Backend)
        }
    }
    /// # Safety
    /// Actual channel/runlist/instance/translation/IRQ/deferred references and
    /// in-flight work are removed and completed. Bind or semaphore status alone
    /// is insufficient. The owner stays on its GPU operation/cleanup path.
    pub unsafe fn thaw_after_gpu_quiescence(&mut self) -> Result<(), Error> {
        // SAFETY: Caller's `# Safety` contract guarantees full GPU quiescence across channel,
        // runlist, instance, TLB, and IRQ paths before thawing `instance` and `root` pins.
        unsafe {
            let w = self.work_mut()?;
            if let Some(pin) = w.instance_pin.take() {
                if let Err((e, pin)) = w
                    .instance
                    .as_mut()
                    .ok_or(Error::State)?
                    .thaw_after_gpu_quiescence(pin)
                {
                    w.instance_pin = Some(pin);
                    return Err(Error::Instance(e));
                }
            }
            if let Some(pins) = w.root_pins.take() {
                if let Err(e) = w
                    .root
                    .as_mut()
                    .ok_or(Error::State)?
                    .thaw_after_gpu_quiescence(pins)
                {
                    w.root_pins = Some(e.pins);
                    return Err(Error::Tables(e.error));
                }
            }
            let manager = w.buffers.as_mut().ok_or(Error::State)?;
            for slot in &mut w.pins {
                if let Some(pin) = slot.take() {
                    if let Err(e) = manager.unpin(pin) {
                        *slot = Some(e.pin);
                        return Err(Error::Dma(e.error));
                    }
                }
            }
            w.phase = Phase::Writable;
            Ok(())
        }
    }
    pub fn close(&mut self) -> Result<(), Error> {
        let Some(mut pointer) = self.pointer else {
            return Ok(());
        };
        // SAFETY: While `self.pointer` is `Some`, `&mut self` grants exclusive access to the
        // initialized `Workspace` allocation.
        let w = unsafe { pointer.as_mut() };
        if w.phase == Phase::Frozen
            || w.root_pins.is_some()
            || w.instance_pin.is_some()
            || w.pins.iter().any(Option::is_some)
        {
            return Err(Error::State);
        }
        w.phase = Phase::Closing;
        if let Some(instance) = w.instance.as_mut() {
            instance.close().map_err(Error::Instance)?;
        }
        w.instance = None;
        if let Some(root) = w.root.as_mut() {
            root.drain_and_close().map_err(Error::Tables)?;
        }
        w.root = None;
        if let Some(manager) = w.buffers.as_mut() {
            for slot in &mut w.handles {
                if let Some(h) = *slot {
                    manager.free(h).map_err(Error::Dma)?;
                    *slot = None;
                }
            }
            manager.release_all().map_err(Error::Dma)?;
            manager
                .backend_mut_if_empty()
                .map_err(Error::Dma)?
                .close_in_place()
                .map_err(Error::Backend)?;
        }
        w.buffers = None;
        if let Some(pending) = w.pending.as_mut() {
            pending.close_in_place().map_err(Error::Backend)?;
        }
        w.pending = None;
        let gpu = w.gpu.take().ok_or(Error::State)?;
        // SAFETY: Every child resource inside `Workspace` was closed and cleared to `None` above,
        // `w` is no longer used, and `pointer` was allocated by `nv_rs_clock_store_alloc`.
        let code = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
        if code != 0 {
            // SAFETY: `nv_rs_clock_store_free` returned an error without freeing `pointer`, so
            // `Workspace` remains valid and `gpu` is restored for a later retry.
            unsafe { pointer.as_mut() }.gpu = Some(gpu);
            return Err(Error::Gpu(code));
        }
        self.pointer = None;
        let mut gpu = gpu;
        // SAFETY: `gpu` was moved out via `take()`, the `Workspace` allocation has been freed
        // and `self.pointer` cleared to `None`, so `gpu` is dropped exactly once here.
        unsafe { ManuallyDrop::drop(&mut gpu) };
        Ok(())
    }
}
impl Drop for SmallVm {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::mem::MaybeUninit;
    use std::boxed::Box;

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
        fn fixture_fail_nth_dma(n: u32);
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
                fixture_fail_nth_dma(0);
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
        fn new(boot_family: u32, device: u16, flags: u32) -> Self {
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
                    gpu::nv_rs_gpu_set_probe_identity(storage.cast(), 0, 1, 0, 0, flags),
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
            // SAFETY: Every lease has been released before dropping `GpuFixture`; unprepares the
            // mock `KernelGpu`, frees its boxed storage, and closes the mock PCI handle.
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

    fn sample_program() -> Program<'static> {
        Program {
            code: &[0x11, 0x22, 0x33, 0x44],
            constants: &[0x55, 0x66, 0x77, 0x88],
            output_initial: &[0xaa, 0xbb, 0xcc, 0xdd],
            qmd: &[0xde, 0xad, 0xbe, 0xef],
        }
    }

    fn prepare_err(
        gpu: &GpuFixture,
        pci: *mut c_void,
        layout: Layout,
        program: Program<'_>,
        context: &str,
    ) -> PrepareFailure {
        // SAFETY: `gpu` owns a live prepared mock `KernelGpu` in single-threaded host tests;
        // `pci` is either `gpu.pci` or another live `GpuFixture` PCI token to test mismatch
        // rejection.
        match unsafe { SmallVm::prepare(gpu.lease(), pci, layout, program) } {
            Ok(_) => panic!("{context} must fail"),
            Err(e) => e,
        }
    }

    #[test]
    fn layout_validates_alignment_2mib_window_and_40bit_completion_bounds() {
        assert!(Layout::from_base(0).is_err());
        assert!(Layout::from_base(0x1001).is_err());
        // Crosses the 2 MiB window boundary (0x1fa000 + 7 * 4096 == 0x201000 > 0x200000).
        assert!(Layout::from_base(0x001f_a000).is_err());
        // Completion VA (base + 4 * 4096) reaches 1 << 40 (and crosses 2 MiB), and
        // (1 << 40) + 0x1000 stays within its 2 MiB window so only the 40-bit guard rejects it.
        assert!(Layout::from_base((1u64 << 40) - PAGE * 4).is_err());
        assert!(Layout::from_base((1u64 << 40) + 0x1000).is_err());
        assert!(Layout::from_base(u64::MAX - 0xfff).is_err());

        let layout = Layout::from_base(0x0010_0000).expect("valid aligned base");
        assert_eq!(layout.limit(), 0x0020_0000);
        assert_eq!(layout.address(Role::Code), 0x0010_0000);
        assert_eq!(layout.address(Role::Constants), 0x0010_1000);
        assert_eq!(layout.address(Role::Output), 0x0010_2000);
        assert_eq!(layout.address(Role::Qmd), 0x0010_3000);
        assert_eq!(layout.address(Role::Completion), 0x0010_4000);
        assert_eq!(layout.address(Role::Pushbuffer), 0x0010_5000);
        assert_eq!(layout.address(Role::Gpfifo), 0x0010_6000);

        // Exact highest valid base: all 7 pages fit in the final 2 MiB window below 1 << 40,
        // while advancing by a single page crosses the 2 MiB boundary and is rejected.
        let top_base = (1u64 << 40) - PAGE * 7;
        let top = Layout::from_base(top_base).expect("highest valid base within 40-bit bound");
        assert_eq!(top.address(Role::Completion), top_base + PAGE * 4);
        assert_eq!(top.address(Role::Gpfifo), (1u64 << 40) - PAGE);
        assert!(top.address(Role::Completion) < (1u64 << 40));
        assert!(Layout::from_base(top_base + PAGE).is_err());
    }

    #[test]
    fn prepare_rejects_context_alloc_input_device_profile_and_partial_dma_errors() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing for GPU register queries.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, 0);
        let gv100_vf = GpuFixture::new(0x1400_0000, 0x1db5, 1);
        let layout = Layout::from_base(0x0010_0000).unwrap();

        // Non-process context returns Err(-11) with no workspace allocated and GPU lease returned.
        // SAFETY: Simulates non-process context.
        unsafe { fixture_event_process(false) };
        let err = prepare_err(
            &gv100,
            gv100.pci,
            layout,
            sample_program(),
            "non-process context",
        );
        assert_eq!(err.error, Error::Gpu(-11));
        assert!(err.owner.is_none());
        assert!(err.gpu.is_some());
        drop(err.gpu);
        // SAFETY: Restores process context and simulates workspace alloc OOM.
        unsafe {
            fixture_event_process(true);
            fixture_fault_cpu_fail_alloc(true);
        }
        let err = prepare_err(
            &gv100,
            gv100.pci,
            layout,
            sample_program(),
            "workspace alloc failure",
        );
        assert_eq!(err.error, Error::Gpu(-12));
        assert!(err.owner.is_none());
        assert!(err.gpu.is_some());
        drop(err.gpu);
        // SAFETY: Restores CPU allocator.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // Empty code and oversized buffer are rejected as Error::Input with owner in Phase::Failed.
        let empty = Program {
            code: &[],
            ..sample_program()
        };
        let err = prepare_err(&gv100, gv100.pci, layout, empty, "empty code");
        assert_eq!(err.error, Error::Input);
        assert!(err.gpu.is_none());
        let mut failed_owner = err.owner.expect("failed prepare retains owner");
        assert_eq!(failed_owner.phase(), Ok(Phase::Failed));
        assert_eq!(failed_owner.close(), Ok(()));

        let oversized_buf = [0u8; 4097];
        let oversized = Program {
            qmd: &oversized_buf,
            ..sample_program()
        };
        let err = prepare_err(&gv100, gv100.pci, layout, oversized, "oversized QMD");
        assert_eq!(err.error, Error::Input);
        let mut failed_owner = err.owner.unwrap();
        assert_eq!(failed_owner.close(), Ok(()));

        // Foreign PCI handle returns Error::Gpu(-22).
        let err = prepare_err(
            &gv100,
            gv100_vf.pci,
            layout,
            sample_program(),
            "foreign PCI",
        );
        assert_eq!(err.error, Error::Gpu(-22));
        assert_eq!(err.owner.unwrap().close(), Ok(()));

        // VF profile (linux_is_virtfn == true) returns Error::Profile(NOT_SUPPORTED).
        let err = prepare_err(
            &gv100_vf,
            gv100_vf.pci,
            layout,
            sample_program(),
            "VF profile",
        );
        assert_eq!(err.error, Error::Profile(NvStatus::NOT_SUPPORTED));
        assert_eq!(err.owner.unwrap().close(), Ok(()));

        // Partial DMA failure on the 3rd buffer retains the first 2 buffers until explicit close().
        // SAFETY: Injects failure on the 3rd DMA allocation.
        unsafe { fixture_fail_nth_dma(3) };
        let err = prepare_err(
            &gv100,
            gv100.pci,
            layout,
            sample_program(),
            "injected 3rd DMA failure",
        );
        assert!(matches!(err.error, Error::Dma(_)));
        let mut partial = err.owner.expect("partial DMA failure retains owner");
        assert_eq!(partial.phase(), Ok(Phase::Failed));
        // SAFETY: Verifies the 2 already-allocated DMA pages remain retained before close().
        assert_eq!(unsafe { fixture_live_dma() }, 2);
        assert_eq!(partial.close(), Ok(()));
        // SAFETY: Confirms all DMA and workspace CPU allocations were cleanly released.
        unsafe {
            assert_eq!(fixture_live_dma(), 0);
            assert_eq!(fixture_fault_cpu_live(), 0);
        }
    }

    #[test]
    fn lifecycle_covers_io_ramfc_freeze_completion_output_removal_thaw_and_close_retry() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables mock BAR0 MMIO backing.
        unsafe { fixture_mmio_enable() };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, 0);
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03, 0);
        let gv_lease = gv100.lease();
        let gp_lease = gp106.lease();
        let layout = Layout::from_base(0x0010_0000).unwrap();

        // SAFETY: Valid mock GV100 lease and matching PCI handle in process context.
        let mut vm =
            unsafe { SmallVm::prepare(gv100.lease(), gv100.pci, layout, sample_program()) }
                .ok()
                .expect("SmallVm::prepare should succeed on GV100");
        assert_eq!(vm.phase(), Ok(Phase::Writable));
        assert!(vm.matches_gpu(&gv_lease));
        assert!(!vm.matches_gpu(&gp_lease));
        let cloned_gpu = vm.gpu_reference().expect("gpu_reference");
        assert!(cloned_gpu.same_owner(&gv_lease));
        drop(cloned_gpu);

        assert_eq!(vm.gpu_va(Role::Code), Ok(0x0010_0000));
        assert_eq!(vm.gpu_va(Role::Completion), Ok(0x0010_4000));
        let root_addr = vm.root_address().expect("root_address");
        let inst_addr = vm.instance_address().expect("instance_address");
        let comp_dma = vm.buffer_dma_address(Role::Completion).expect("comp_dma");
        let out_dma = vm.buffer_dma_address(Role::Output).expect("out_dma");
        assert!(root_addr != 0 && root_addr & 4095 == 0);
        assert!(inst_addr != 0 && inst_addr & 4095 == 0);
        assert!(comp_dma != 0 && comp_dma & 4095 == 0);
        assert!(out_dma != 0 && out_dma & 4095 == 0);
        assert_ne!(comp_dma, out_dma);

        // Verify initial buffer payloads and zeroed tail bytes.
        let mut code_readback = [0u8; 8];
        assert_eq!(vm.read_buffer(Role::Code, 0, &mut code_readback), Ok(()));
        assert_eq!(code_readback, [0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0]);

        // Writing Constants succeeds; writing Completion is rejected.
        assert_eq!(
            vm.write_buffer(Role::Constants, 4, &[0x99, 0x88, 0x77, 0x66]),
            Ok(())
        );
        let mut const_readback = [0u8; 8];
        assert_eq!(
            vm.read_buffer(Role::Constants, 0, &mut const_readback),
            Ok(())
        );
        assert_eq!(
            const_readback,
            [0x55, 0x66, 0x77, 0x88, 0x99, 0x88, 0x77, 0x66]
        );
        assert_eq!(
            vm.write_buffer(Role::Completion, 0, &[1, 2, 3, 4]),
            Err(Error::State)
        );

        // Inspect page-table walks for RO Code and RW Output buffers and verify Volta PTE encoding.
        let code_dma = vm.buffer_dma_address(Role::Code).expect("code_dma");
        let code_walk = vm.inspect_mapping(Role::Code).expect("inspect Code");
        let out_walk = vm.inspect_mapping(Role::Output).expect("inspect Output");
        let expected_code_pte = mmu::encode_pte(
            Architecture::Volta,
            Pte {
                address: code_dma,
                aperture: Aperture::SystemCoherent,
                protection: Protection::ReadOnly,
                cached: true,
                access_counters_disabled: false,
            },
            PAGE,
        )
        .unwrap();
        let expected_out_pte = mmu::encode_pte(
            Architecture::Volta,
            Pte {
                address: out_dma,
                aperture: Aperture::SystemCoherent,
                protection: Protection::ReadWrite,
                cached: true,
                access_counters_disabled: false,
            },
            PAGE,
        )
        .unwrap();
        assert_eq!(code_walk[4], expected_code_pte);
        assert_eq!(out_walk[4], expected_out_pte);
        // Volta format-2 PTE bit 6 is READ_ONLY: set for Code, clear for Output.
        assert_eq!((code_walk[4] >> 6) & 1, 1);
        assert_eq!((out_walk[4] >> 6) & 1, 0);

        // Verify commit_ramfc rejects VM-owned offsets (0x200..=0x21c) and unaligned offsets
        // outside that range (0x222), and commits valid words.
        for bad_offset in [0x200, 0x21c, 0x222] {
            assert_eq!(
                vm.commit_ramfc(&[Word {
                    offset: bad_offset,
                    value: 1,
                }]),
                Err(Error::Input)
            );
        }
        assert_eq!(
            vm.commit_ramfc(&[
                Word {
                    offset: 0x220,
                    value: 0x1234_5678,
                },
                Word {
                    offset: 0x224,
                    value: 0x9abc_def0,
                },
            ]),
            Ok(())
        );
        let mut inst_bytes = [0u8; 8];
        assert_eq!(vm.read_instance(0x220, &mut inst_bytes), Ok(()));
        assert_eq!(nv_rs_core::le::idx::u32(&inst_bytes, 0), 0x1234_5678);
        assert_eq!(nv_rs_core::le::idx::u32(&inst_bytes, 4), 0x9abc_def0);

        fn assert_unfrozen_reads_rejected(vm: &mut SmallVm) {
            // SAFETY: Single-threaded host unit test owns `vm` exclusively with no GPU hardware
            // consumer; `completion_word` and `output_word_after_release` check `Phase::Frozen`
            // before touching DMA backing memory.
            unsafe {
                assert_eq!(vm.completion_word(0xfeed_cafe), Err(Error::State));
                assert_eq!(
                    vm.output_word_after_release(0xfeed_cafe, 0),
                    Err(Error::State)
                );
            }
        }

        // Unfrozen VM rejects completion_word and output_word_after_release.
        assert_unfrozen_reads_rejected(&mut vm);

        // Freeze pins buffers, root tables, and instance block, and blocks writable operations.
        assert_eq!(vm.freeze(), Ok(()));
        assert_eq!(vm.phase(), Ok(Phase::Frozen));
        assert_eq!(vm.freeze(), Err(Error::State));
        assert_eq!(vm.inspect_mapping(Role::Code), Err(Error::State));
        assert_eq!(vm.read_instance(0x220, &mut inst_bytes), Err(Error::State));
        assert_eq!(
            vm.commit_ramfc(&[Word {
                offset: 0x220,
                value: 0,
            }]),
            Err(Error::State)
        );
        assert_eq!(
            vm.write_buffer(Role::Constants, 0, &[0; 4]),
            Err(Error::State)
        );
        assert_eq!(
            vm.read_buffer(Role::Constants, 0, &mut const_readback),
            Err(Error::State)
        );
        assert_eq!(vm.close(), Err(Error::State));

        // Frozen completion_word / output_word_after_release protocol.
        // SAFETY: Single-threaded host mock owns the frozen VM and DMA backing with no concurrent
        // GPU hardware producer.
        unsafe {
            assert_eq!(vm.completion_word(0), Err(Error::State));
            assert_eq!(vm.completion_word(0xfeed_cafe), Ok(0));
            assert_eq!(
                vm.output_word_after_release(0xfeed_cafe, 3),
                Err(Error::State)
            );
            assert_eq!(fixture_small_vm_produce(out_dma, 3, 0xdead_beef), 0);
            assert_eq!(fixture_small_vm_produce(comp_dma, 0, 0xfeed_cafe), 0);
            assert_eq!(vm.completion_word(0xfeed_cafe), Ok(0xfeed_cafe));
            assert_eq!(
                vm.output_word_after_release(0xfeed_cafe, 3),
                Ok(0xdead_beef)
            );
            assert_eq!(
                vm.output_word_after_release(0xfeed_cafe, 1024),
                Err(Error::State)
            );
            assert_eq!(vm.output_word_after_release(0, 3), Err(Error::State));
            assert_eq!(vm.output_word_after_release(0x1234, 3), Err(Error::State));
        }

        // Removing the GPU rejects frozen device-word reads with Error::Gpu(-19).
        gv100.mark_removed();
        // SAFETY: Single-threaded host unit test owns the frozen VM with no concurrent GPU
        // producer; both calls check GPU removal state before reading DMA memory.
        unsafe {
            assert_eq!(vm.completion_word(0xfeed_cafe), Err(Error::Gpu(-19)));
            assert_eq!(
                vm.output_word_after_release(0xfeed_cafe, 3),
                Err(Error::Gpu(-19))
            );
        }

        // Thaw unpins everything, restores Phase::Writable, and re-blocks frozen read methods.
        // SAFETY: Single-threaded host mock has no GPU hardware consumer touching the frozen VM.
        let thawed = unsafe { vm.thaw_after_gpu_quiescence() };
        assert_eq!(thawed, Ok(()));
        assert_eq!(vm.phase(), Ok(Phase::Writable));
        assert_unfrozen_reads_rejected(&mut vm);
        assert_eq!(vm.read_buffer(Role::Code, 0, &mut code_readback), Ok(()));

        // Close retry: failed workspace free retains workspace + GPU lease; retry completes cleanly.
        // SAFETY: Configures the single-threaded mock CPU allocator fixture.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert!(matches!(vm.close(), Err(Error::Gpu(_))));
        assert!(vm.matches_gpu(&gv_lease));
        // SAFETY: `fixture_fault_cpu_live` reads a plain single-threaded test counter.
        let live_cpu = unsafe { fixture_fault_cpu_live() };
        assert_eq!(live_cpu, 1);
        assert_eq!(vm.close(), Ok(()));
        assert!(!vm.matches_gpu(&gv_lease));
        assert_eq!(vm.close(), Ok(()));
        // SAFETY: Both fixture helpers read plain single-threaded test counters.
        unsafe {
            assert_eq!(fixture_live_dma(), 0);
            assert_eq!(fixture_fault_cpu_live(), 0);
        }
    }
}
