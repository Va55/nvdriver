//! Single owned GV100 framebuffer heap and bounded PRAMIN CPU access.
//! Admission requires actual completed memory/ownership initialization; discovery
//! alone proves neither. No original-driver-bound device may reach this owner.
use crate::gpu::{GpuLease, LockedGpuRegisters};
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop},
    ptr::{self, NonNull},
    sync::atomic::{AtomicU64, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        acr_image::{Request, ServiceError, VramIo},
        pf_construct::{PciSelection, Profile},
    },
    mmu::{
        pramin::{self, Registers},
        vram::{self, Heap},
    },
};
const CAPACITY: usize = 8;
static NEXT: AtomicU64 = AtomicU64::new(1);
unsafe extern "C" {
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(p: *mut c_void) -> i32;
    fn nv_rs_clock_store_process_context() -> bool;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Input,
    Kernel(i32),
    Profile(NvStatus),
    Memory(vram::Error),
    Window(pramin::Error),
}
struct RegisterIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    last: Option<i32>,
}
impl Registers for RegisterIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|e| {
            self.last = Some(e);
            NvStatus(0x40)
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.guard.write(offset, value).map_err(|e| {
            self.last = Some(e);
            NvStatus(0x40)
        })
    }
}
struct Workspace {
    gpu: Option<ManuallyDrop<GpuLease>>,
    id: u64,
    next: u64,
    retired: bool,
    heap: Option<Heap<'static, CAPACITY>>,
    slots: Option<NonNull<[vram::Slot; CAPACITY]>>,
    probe: vram::Probe,
    window: pramin::Window,
}
pub struct VramOwner {
    pointer: Option<NonNull<Workspace>>,
}
pub struct PrepareFailure {
    pub error: Error,
    pub owner: Option<VramOwner>,
    pub gpu: Option<GpuLease>,
}
pub struct Descriptor {
    owner: u64,
    id: u64,
    request: Request,
    backing: Option<vram::Allocation>,
    mapped: bool,
}
pub struct CpuMapping {
    owner: u64,
    id: u64,
    range: vram::Range,
    pin: Option<vram::Pin>,
}
pub struct GpuPin {
    owner: u64,
    id: u64,
    pin: Option<vram::Pin>,
}
impl VramOwner {
    /// # Safety
    /// Exactly one framebuffer heap is admitted for this actual owned GPU. Its
    /// memory-controller/devinit path completed, hardware users from prior
    /// owners are quiesced, OS console/framebuffer users detached, and the
    /// conservative256KiB VGA/1MiB VBIOS bounds cover those firmware users.
    /// Existing WPR ranges remain protected; active VPR is rejected and requires
    /// actual signed scrub before retry. Caller retains module context and does
    /// not recursively hold this GPU's operation mutex. None of these facts is
    /// inferred from BOOT identity, LOCAL_MEMORY_RANGE or a successful probe.
    pub unsafe fn prepare_after_memory_init(gpu: GpuLease) -> Result<Self, PrepareFailure> {
        // SAFETY: Caller upholds the `prepare_after_memory_init` safety contract (exclusive
        // framebuffer heap admission, module context, non-recursive operation mutex). Process
        // context is checked before allocating `Workspace`, every field is initialized via raw
        // field pointers before forming `&mut Workspace`, and `discover` runs on the same task.
        unsafe {
            if !nv_rs_clock_store_process_context() {
                return Err(PrepareFailure {
                    error: Error::Kernel(-11),
                    owner: None,
                    gpu: Some(gpu),
                });
            }
            let id =
                match NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1)) {
                    Ok(v) => v,
                    Err(_) => {
                        return Err(PrepareFailure {
                            error: Error::State,
                            owner: None,
                            gpu: Some(gpu),
                        })
                    }
                };
            let Some(pointer) = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<Workspace>()).cast::<Workspace>(),
            ) else {
                return Err(PrepareFailure {
                    error: Error::Kernel(-12),
                    owner: None,
                    gpu: Some(gpu),
                });
            };
            let raw = pointer.as_ptr();
            ptr::addr_of_mut!((*raw).gpu).write(Some(ManuallyDrop::new(gpu)));
            ptr::addr_of_mut!((*raw).id).write(id);
            ptr::addr_of_mut!((*raw).next).write(1);
            ptr::addr_of_mut!((*raw).retired).write(false);
            ptr::addr_of_mut!((*raw).heap).write(None);
            ptr::addr_of_mut!((*raw).slots).write(None);
            ptr::addr_of_mut!((*raw).probe).write(vram::Probe::new());
            ptr::addr_of_mut!((*raw).window).write(pramin::Window::new());
            let mut owner = Self {
                pointer: Some(pointer),
            };
            if let Err(error) = owner.discover() {
                return Err(PrepareFailure {
                    error,
                    owner: Some(owner),
                    gpu: None,
                });
            }
            Ok(owner)
        }
    }
    fn work(&self) -> Result<&Workspace, Error> {
        // SAFETY: `self.pointer` is an owned, fully initialized `Workspace` allocation that
        // remains live until `close` clears it, and `&self` prevents mutable aliasing.
        Ok(unsafe { self.pointer.ok_or(Error::State)?.as_ref() })
    }
    fn work_mut(&mut self) -> Result<&mut Workspace, Error> {
        // SAFETY: `self.pointer` is an owned, fully initialized `Workspace` allocation that
        // remains live until `close` clears it, and `&mut self` guarantees exclusive access.
        Ok(unsafe { self.pointer.as_mut().ok_or(Error::State)?.as_mut() })
    }
    #[inline(never)]
    unsafe fn discover(&mut self) -> Result<(), Error> {
        // SAFETY: Invoked only from `prepare_after_memory_init` in verified process context
        // with the caller's exclusive GPU/module contract; `guard` is dropped before return on
        // the acquiring task, and `storage` is initialized element-by-element before being
        // borrowed exclusively by `w.heap` (which is cleared before `w.slots` is freed in `close`).
        unsafe {
            let w = self.work_mut()?;
            let gpu = w.gpu.as_ref().ok_or(Error::State)?;
            let boot = gpu.boot().map_err(Error::Kernel)?;
            let pci = gpu.pci_identity().map_err(Error::Kernel)?;
            let mut guard = gpu.lock_register_io().map_err(Error::Kernel)?;
            let virtualization = if (boot.boot1 >> 16) & 3 == 1 {
                Some(guard.read(0x8f020).map_err(Error::Kernel)?)
            } else {
                None
            };
            Profile::from_normal_pci(&PciSelection {
                boot42: boot.boot42,
                boot4: boot.boot1,
                virtualization_8f020: virtualization,
                linux_is_virtfn: pci.is_virtfn,
            })
            .map_err(Error::Profile)?;
            // Never silently re-purpose a coherent/noncoherent SYS PRAMIN window.
            // The selected original CPU-copy leaf assumes a framebuffer window.
            if guard.read(0x1700).map_err(Error::Kernel)? & 0x03000000 != 0 {
                return Err(Error::Input);
            }
            let mut io = RegisterIo {
                guard: &mut guard,
                last: None,
            };
            let facts = w
                .probe
                .discover(&mut io)
                .map_err(|e| io.last.map(Error::Kernel).unwrap_or(Error::Memory(e)))?;
            let mut storage = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<[vram::Slot; CAPACITY]>())
                    .cast::<[vram::Slot; CAPACITY]>(),
            )
            .ok_or(Error::Kernel(-12))?;
            w.slots = Some(storage);
            for index in 0..CAPACITY {
                storage
                    .as_ptr()
                    .cast::<vram::Slot>()
                    .add(index)
                    .write(core::hint::black_box(vram::Slot::empty()));
            }
            // Independent CPU allocation outlives the exclusive Heap borrow. It is
            // never aliased by Workspace references and is freed only after heap=None.
            w.heap = Some(Heap::new(facts, storage.as_mut()).map_err(Error::Memory)?);
            Ok(())
        }
    }
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        self.work()
            .ok()
            .and_then(|w| w.gpu.as_ref())
            .is_some_and(|g| g.same_owner(gpu))
    }
    pub fn physical_backing_range(&self, descriptor: &Descriptor) -> Result<vram::Range, Error> {
        let w = self.work()?;
        if descriptor.owner != w.id {
            return Err(Error::Input);
        }
        w.heap
            .as_ref()
            .ok_or(Error::State)?
            .range(descriptor.backing.as_ref().ok_or(Error::State)?)
            .map_err(Error::Memory)
    }
    /// Logical descriptor bytes, distinct from the owned whole-page backing.
    /// Matching580 memdesc preserves requested Size after heap rounding.
    pub fn physical_range(&self, descriptor: &Descriptor) -> Result<vram::Range, Error> {
        let backing = self.physical_backing_range(descriptor)?;
        let end = backing
            .start
            .checked_add(u64::from(descriptor.request.bytes))
            .ok_or(Error::State)?;
        if end > backing.end {
            return Err(Error::State);
        }
        Ok(vram::Range {
            start: backing.start,
            end,
        })
    }
    fn operation(&self) -> Result<LockedGpuRegisters, Error> {
        let gpu = self.work()?.gpu.as_ref().ok_or(Error::State)?;
        // SAFETY: This `VramOwner` was admitted by `prepare_after_memory_init` in module context;
        // callers (`read`/`copy`) run in sleepable context without holding this GPU's operation
        // mutex and drop the returned guard on the acquiring task.
        unsafe { gpu.lock_register_io() }.map_err(Error::Kernel)
    }
    /// Read an exclusively CPU-mapped allocation. Caller must not already hold
    /// this GPU operation mutex; use read_with_operation in a locked parent.
    pub fn read(
        &mut self,
        mapping: &mut CpuMapping,
        bytes: &mut [u8],
    ) -> Result<(), ServiceError<Error>> {
        let mut guard = self.operation().map_err(ServiceError::Unavailable)?;
        self.read_with_operation(mapping, bytes, &mut guard)
    }
    /// The checks [`Self::read_with_operation`] and [`Self::copy_with_operation`] share: the mapping is this
    /// workspace's, pinned and at least `len` bytes long, `guard` holds this GPU, the window needs no recovery,
    /// and the BAR0 window register (`0x1700`) as read now is what the window expects.
    fn operation_window(
        &mut self,
        mapping: &CpuMapping,
        len: usize,
        guard: &mut LockedGpuRegisters,
    ) -> Result<&mut Workspace, ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.work_mut().map_err(err)?;
        if w.retired
            || mapping.owner != w.id
            || mapping.pin.is_none()
            || len as u64 > mapping.range.end - mapping.range.start
            || !guard.matches_gpu(w.gpu.as_ref().ok_or(err(Error::State))?)
        {
            return Err(err(Error::Input));
        }
        if w.window.recovery_required() {
            return Err(err(Error::State));
        }
        let raw = guard.read(0x1700).map_err(|e| err(Error::Kernel(e)))?;
        w.window
            .observe_window(raw)
            .map_err(|e| err(Error::Window(e)))?;
        Ok(w)
    }
    /// Reuse the exact retained same-GPU operation guard, without recursive
    /// mutex acquisition. Partial reads retain mapping and window recovery.
    pub fn read_with_operation(
        &mut self,
        mapping: &mut CpuMapping,
        bytes: &mut [u8],
        guard: &mut LockedGpuRegisters,
    ) -> Result<(), ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.operation_window(mapping, bytes.len(), guard)?;
        let mut io = RegisterIo { guard, last: None };
        w.window
            .read(&mut io, mapping.range.start, bytes)
            .map_err(|e| err(io.last.map(Error::Kernel).unwrap_or(Error::Window(e))))
    }
    /// Copy using an existing exact same-GPU operation guard. No lock is taken.
    pub fn copy_with_operation(
        &mut self,
        mapping: &mut CpuMapping,
        source: &[u8],
        guard: &mut LockedGpuRegisters,
    ) -> Result<(), ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.operation_window(mapping, source.len(), guard)?;
        let mut io = RegisterIo { guard, last: None };
        w.window
            .write(&mut io, mapping.range.start, source)
            .map_err(|e| err(io.last.map(Error::Kernel).unwrap_or(Error::Window(e))))
    }
    pub fn pin_for_gpu(&mut self, descriptor: &Descriptor) -> Result<GpuPin, Error> {
        let w = self.work_mut()?;
        if descriptor.owner != w.id || descriptor.mapped || w.retired {
            return Err(Error::Input);
        }
        if w.window.recovery_required() || w.probe.recovery_required() {
            return Err(Error::State);
        }
        w.gpu
            .as_ref()
            .ok_or(Error::State)?
            .identity()
            .map_err(Error::Kernel)?;
        let pin = w
            .heap
            .as_mut()
            .ok_or(Error::State)?
            .pin(descriptor.backing.as_ref().ok_or(Error::State)?)
            .map_err(Error::Memory)?;
        Ok(GpuPin {
            owner: w.id,
            id: descriptor.id,
            pin: Some(pin),
        })
    }
    /// # Safety
    /// Actual engine/VA/firmware consumers no longer reference this allocation.
    /// A completion flag alone is insufficient for retiring its descriptor.
    pub unsafe fn unpin_after_gpu_quiescence(
        &mut self,
        descriptor: &Descriptor,
        pin: &mut GpuPin,
    ) -> Result<(), Error> {
        let w = self.work_mut()?;
        if descriptor.owner != w.id || pin.owner != w.id || pin.id != descriptor.id {
            return Err(Error::Input);
        }
        let token = pin.pin.take().ok_or(Error::State)?;
        if let Err((e, token)) = w.heap.as_mut().ok_or(Error::State)?.unpin(token) {
            pin.pin = Some(token);
            return Err(Error::Memory(e));
        }
        Ok(())
    }
    /// Retry selector/window restoration only; it never releases physical ranges.
    pub fn recover(&mut self) -> Result<(), Error> {
        let w = self.work_mut()?;
        if !w.probe.recovery_required() && !w.window.recovery_required() {
            return Ok(());
        }
        // SAFETY: This `VramOwner` was admitted by `prepare_after_memory_init` in module context;
        // `recover` runs in sleepable context without holding this GPU's operation mutex, and
        // `guard` is dropped on this task before returning.
        let mut guard = unsafe { w.gpu.as_ref().ok_or(Error::State)?.lock_register_io() }
            .map_err(Error::Kernel)?;
        if w.window.recovery_required()
            && guard.read(0x1700).map_err(Error::Kernel)? & 0x03000000 != 0
        {
            return Err(Error::Input);
        }
        let mut io = RegisterIo {
            guard: &mut guard,
            last: None,
        };
        w.probe
            .recover(&mut io)
            .map_err(|e| io.last.map(Error::Kernel).unwrap_or(Error::Memory(e)))?;
        w.window
            .recover(&mut io)
            .map_err(|e| io.last.map(Error::Kernel).unwrap_or(Error::Window(e)))
    }
    /// # Safety
    /// Actual complete GPU/firmware/IRQ/worker quiescence and PCI shutdown are
    /// proven independently. No CPU/firmware window user survives. This only
    /// retires this owner for cleanup; it performs no reset and grants no new
    /// allocation, mapping or access. Every extant mapping/GPU pin still needs
    /// explicit release. In particular, GPU software removal alone is not proof.
    pub unsafe fn retire_after_gpu_quiescence(&mut self) -> Result<(), Error> {
        let w = self.work_mut()?;
        w.retired = true;
        w.probe = vram::Probe::new();
        w.window = pramin::Window::new();
        Ok(())
    }
    pub fn close(&mut self) -> Result<(), Error> {
        let Some(mut pointer) = self.pointer else {
            return Ok(());
        };
        self.recover()?;
        // SAFETY: `pointer` is the owned, initialized `Workspace` allocation, and `&mut self`
        // guarantees exclusive access until `nv_rs_clock_store_free` below.
        let w = unsafe { pointer.as_mut() };
        if w.heap.as_ref().is_some_and(|h| !h.empty()) {
            return Err(Error::State);
        }
        w.heap = None;
        if let Some(storage) = w.slots {
            // SAFETY: `w.heap` was cleared above so no reference borrows `storage`; `storage`
            // came from `nv_rs_clock_store_alloc` in `discover` and `w.slots` is cleared on 0.
            let code = unsafe { nv_rs_clock_store_free(storage.as_ptr().cast()) };
            if code != 0 {
                return Err(Error::Kernel(code));
            }
            w.slots = None;
        }
        let gpu = w.gpu.take().ok_or(Error::State)?;
        // SAFETY: `w` is no longer used past `w.gpu.take()`, `w.heap` and `w.slots` are
        // released, and `pointer` was allocated by `nv_rs_clock_store_alloc` in
        // `prepare_after_memory_init`.
        let code = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
        if code != 0 {
            // SAFETY: Freeing `pointer` failed so the allocation is still live and exclusively
            // owned by `self`; restore `gpu` so a later retry or Drop retains ownership.
            unsafe { pointer.as_mut() }.gpu = Some(gpu);
            return Err(Error::Kernel(code));
        }
        self.pointer = None;
        let mut gpu = gpu;
        // SAFETY: `gpu` was moved out of `Workspace` before freeing it and is dropped once
        // here after all workspace allocations have been released.
        unsafe { ManuallyDrop::drop(&mut gpu) };
        Ok(())
    }
}
impl VramIo for VramOwner {
    type Allocation = Descriptor;
    type Mapping = CpuMapping;
    type Unavailable = Error;
    fn create(&mut self, request: Request) -> Result<Descriptor, ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        if request.bytes == 0
            || request.alignment < 256
            || !request.alignment.is_power_of_two()
            || !request.contiguous
            || request.cache_type != 1
            || !matches!((request.usage, request.flags), (0x82, 0) | (0x16..=0x18, 4))
        {
            return Err(err(Error::Input));
        }
        let w = self.work_mut().map_err(err)?;
        if w.retired
            || w.heap.is_none()
            || w.window.recovery_required()
            || w.probe.recovery_required()
        {
            return Err(err(Error::State));
        }
        w.gpu
            .as_ref()
            .ok_or(err(Error::State))?
            .identity()
            .map_err(|e| err(Error::Kernel(e)))?;
        let id = w.next;
        w.next = w.next.checked_add(1).ok_or(err(Error::State))?;
        Ok(Descriptor {
            owner: w.id,
            id,
            request,
            backing: None,
            mapped: false,
        })
    }
    fn allocate(&mut self, d: &mut Descriptor) -> Result<(), ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.work_mut().map_err(err)?;
        if d.owner != w.id
            || w.retired
            || d.backing.is_some()
            || w.window.recovery_required()
            || w.probe.recovery_required()
        {
            return Err(err(Error::State));
        }
        w.gpu
            .as_ref()
            .ok_or(err(Error::State))?
            .identity()
            .map_err(|e| err(Error::Kernel(e)))?;
        d.backing = Some(
            w.heap
                .as_mut()
                .ok_or(err(Error::State))?
                .allocate(
                    u64::from(d.request.bytes)
                        .checked_add(4095)
                        .map(|v| v & !4095)
                        .ok_or(err(Error::Input))?,
                    u64::from(d.request.alignment).max(4096),
                )
                .map_err(|e| err(Error::Memory(e)))?,
        );
        Ok(())
    }
    fn map_cpu(&mut self, d: &mut Descriptor) -> Result<CpuMapping, ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let range = self.physical_range(d).map_err(err)?;
        let w = self.work_mut().map_err(err)?;
        if w.retired || d.mapped || w.window.recovery_required() {
            return Err(err(Error::State));
        }
        w.gpu
            .as_ref()
            .ok_or(err(Error::State))?
            .identity()
            .map_err(|e| err(Error::Kernel(e)))?;
        let heap = w.heap.as_mut().ok_or(err(Error::State))?;
        let backing = d.backing.as_ref().ok_or(err(Error::State))?;
        if heap.pin_count(backing).map_err(|e| err(Error::Memory(e)))? != 0 {
            return Err(err(Error::State));
        }
        let pin = heap.pin(backing).map_err(|e| err(Error::Memory(e)))?;
        d.mapped = true;
        Ok(CpuMapping {
            owner: w.id,
            id: d.id,
            range,
            pin: Some(pin),
        })
    }
    fn copy(&mut self, mapping: &mut CpuMapping, source: &[u8]) -> Result<(), ServiceError<Error>> {
        let mut guard = self.operation().map_err(ServiceError::Unavailable)?;
        self.copy_with_operation(mapping, source, &mut guard)
    }
    fn unmap_cpu(
        &mut self,
        d: &mut Descriptor,
        m: &mut CpuMapping,
        flags: u32,
    ) -> Result<(), ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.work_mut().map_err(err)?;
        if d.owner != w.id
            || m.owner != w.id
            || d.id != m.id
            || flags != 0x10
            || !d.mapped
            || w.window.recovery_required()
        {
            return Err(err(Error::State));
        }
        let pin = m.pin.take().ok_or(err(Error::State))?;
        if let Err((e, pin)) = w.heap.as_mut().ok_or(err(Error::State))?.unpin(pin) {
            m.pin = Some(pin);
            return Err(err(Error::Memory(e)));
        }
        d.mapped = false;
        Ok(())
    }
    fn release(&mut self, d: &mut Descriptor) -> Result<(), ServiceError<Error>> {
        let err = |e| ServiceError::Unavailable(e);
        let w = self.work_mut().map_err(err)?;
        if d.owner != w.id
            || d.mapped
            || w.window.recovery_required()
            || w.probe.recovery_required()
        {
            return Err(err(Error::State));
        }
        if let Some(a) = d.backing.as_ref() {
            w.heap
                .as_mut()
                .ok_or(err(Error::State))?
                .free(a)
                .map_err(|e| err(Error::Memory(e)))?;
            d.backing = None;
        }
        Ok(())
    }
}
impl Drop for VramOwner {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(feature = "codegen_audit")]
mod audit {
    use super::*;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_PREPARE: unsafe fn(GpuLease) -> Result<VramOwner, PrepareFailure> =
        VramOwner::prepare_after_memory_init;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_CLOSE: fn(&mut VramOwner) -> Result<(), Error> = VramOwner::close;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_CREATE: fn(
        &mut VramOwner,
        Request,
    ) -> Result<Descriptor, ServiceError<Error>> = VramOwner::create;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_ALLOCATE: fn(
        &mut VramOwner,
        &mut Descriptor,
    ) -> Result<(), ServiceError<Error>> = VramOwner::allocate;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_MAP: fn(
        &mut VramOwner,
        &mut Descriptor,
    ) -> Result<CpuMapping, ServiceError<Error>> = VramOwner::map_cpu;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_COPY: fn(
        &mut VramOwner,
        &mut CpuMapping,
        &[u8],
    ) -> Result<(), ServiceError<Error>> = VramOwner::copy;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_UNMAP: fn(
        &mut VramOwner,
        &mut Descriptor,
        &mut CpuMapping,
        u32,
    ) -> Result<(), ServiceError<Error>> = VramOwner::unmap_cpu;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_RELEASE: fn(
        &mut VramOwner,
        &mut Descriptor,
    ) -> Result<(), ServiceError<Error>> = VramOwner::release;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_READ: fn(
        &mut VramOwner,
        &mut CpuMapping,
        &mut [u8],
    ) -> Result<(), ServiceError<Error>> = VramOwner::read;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_READ_LOCKED: fn(
        &mut VramOwner,
        &mut CpuMapping,
        &mut [u8],
        &mut LockedGpuRegisters,
    ) -> Result<(), ServiceError<Error>> = VramOwner::read_with_operation;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_VRAM_COPY_LOCKED: fn(
        &mut VramOwner,
        &mut CpuMapping,
        &[u8],
        &mut LockedGpuRegisters,
    ) -> Result<(), ServiceError<Error>> = VramOwner::copy_with_operation;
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
        fn fixture_fault_size_lock() -> i32;
        fn fixture_fault_size_unlock();
        fn fixture_vram_enable(scrub: bool);
        fn fixture_vram_disable();
        fn fixture_vram_word(physical: u64) -> u32;
    }

    unsafe extern "C" fn fixture_gpu_owner_destroy(_owner: *mut c_void) {}
    unsafe extern "C" fn fixture_gpu_owner_retry(_owner: *mut c_void) {}
    unsafe extern "C" fn fixture_gpu_owner_lock(_owner: *mut c_void) -> i32 {
        // SAFETY: Serializes mock VRAM/PRAMIN register access in single-threaded kernel-unit tests.
        unsafe { fixture_fault_size_lock() }
    }
    unsafe extern "C" fn fixture_gpu_owner_unlock(_owner: *mut c_void) {
        // SAFETY: Pairs with `fixture_gpu_owner_lock`.
        unsafe { fixture_fault_size_unlock() }
    }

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
                fixture_vram_disable();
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

    fn valid_request(bytes: u32) -> Request {
        Request {
            bytes,
            alignment: 256,
            contiguous: true,
            cache_type: 1,
            flags: 0,
            usage: 0x82,
        }
    }

    #[test]
    fn prepare_rejects_context_alloc_vf_vpr_scrub_and_sys_pramin_window() {
        let _reset = FixtureReset::new();
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, 0);
        let gv100_vf = GpuFixture::new(0x1400_0000, 0x1db5, 1);

        // Non-process context returns Kernel(-11) with no workspace and GPU lease returned.
        // SAFETY: Simulates non-process context.
        unsafe { fixture_event_process(false) };
        // SAFETY: Valid mock GV100 lease; exercises non-process context rejection.
        let err = match unsafe { VramOwner::prepare_after_memory_init(gv100.lease()) } {
            Ok(_) => panic!("non-process context must fail"),
            Err(e) => e,
        };
        assert_eq!(err.error, Error::Kernel(-11));
        assert!(err.owner.is_none());
        assert!(err.gpu.is_some());
        drop(err.gpu);

        // CPU workspace OOM returns Kernel(-12) with GPU lease returned.
        // SAFETY: Restores process context and injects workspace alloc OOM.
        unsafe {
            fixture_event_process(true);
            fixture_fault_cpu_fail_alloc(true);
        }
        // SAFETY: Valid mock GV100 lease; exercises OOM rejection.
        let err = match unsafe { VramOwner::prepare_after_memory_init(gv100.lease()) } {
            Ok(_) => panic!("workspace OOM must fail"),
            Err(e) => e,
        };
        assert_eq!(err.error, Error::Kernel(-12));
        assert!(err.owner.is_none());
        assert!(err.gpu.is_some());
        drop(err.gpu);
        // SAFETY: Restores CPU allocator.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // VF GPU returns Profile(NOT_SUPPORTED) and cleans up workspace on close().
        // SAFETY: Enables mock VRAM model for register access during profile check.
        unsafe { fixture_vram_enable(false) };
        // SAFETY: Valid mock VF GV100 lease; exercises VF profile rejection.
        let err = match unsafe { VramOwner::prepare_after_memory_init(gv100_vf.lease()) } {
            Ok(_) => panic!("VF profile must fail"),
            Err(e) => e,
        };
        assert_eq!(err.error, Error::Profile(NvStatus::NOT_SUPPORTED));
        assert_eq!(err.owner.unwrap().close(), Ok(()));

        // Active VPR scrub returns Memory(VprScrubRequired).
        // SAFETY: Enables mock VRAM model with active VPR scrub bit set.
        unsafe { fixture_vram_enable(true) };
        // SAFETY: Valid mock GV100 lease; exercises VPR scrub rejection.
        let err = match unsafe { VramOwner::prepare_after_memory_init(gv100.lease()) } {
            Ok(_) => panic!("VPR scrub must fail"),
            Err(e) => e,
        };
        assert_eq!(err.error, Error::Memory(vram::Error::VprScrubRequired));
        assert_eq!(err.owner.unwrap().close(), Ok(()));
        // SAFETY: Disables VRAM model before testing non-FB PRAMIN window via MMIO table.
        unsafe {
            fixture_vram_disable();
            fixture_mmio_enable();
            fixture_mmio_set(0x1700, 0x0100_0000); // SYS coherent PRAMIN window
        }
        // SAFETY: Valid mock GV100 lease; exercises SYS PRAMIN window rejection.
        let err = match unsafe { VramOwner::prepare_after_memory_init(gv100.lease()) } {
            Ok(_) => panic!("SYS PRAMIN window must fail"),
            Err(e) => e,
        };
        assert_eq!(err.error, Error::Input);
        assert_eq!(err.owner.unwrap().close(), Ok(()));
        // SAFETY: Confirms zero leaked workspace/slot CPU allocations.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);
    }

    #[test]
    fn vram_owner_lifecycle_covers_alloc_pramin_io_gpu_pin_retire_and_close_retry() {
        let _reset = FixtureReset::new();
        // SAFETY: Enables 8 MiB mock VRAM + PRAMIN window model without VPR scrub.
        unsafe { fixture_vram_enable(false) };
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, 0);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, 0);
        let gv_lease = gv100.lease();
        let other_lease = other.lease();

        // SAFETY: Valid mock GV100 lease in host single-threaded context.
        let mut owner = match unsafe { VramOwner::prepare_after_memory_init(gv100.lease()) } {
            Ok(owner) => owner,
            Err(e) => panic!("prepare_after_memory_init failed: {:?}", e.error),
        };
        assert!(owner.matches_gpu(&gv_lease));
        assert!(!owner.matches_gpu(&other_lease));

        // Reject malformed VramIo::create requests.
        let bad_requests = [
            Request {
                bytes: 0,
                ..valid_request(256)
            },
            Request {
                alignment: 128,
                ..valid_request(256)
            },
            Request {
                alignment: 300,
                ..valid_request(256)
            },
            Request {
                contiguous: false,
                ..valid_request(256)
            },
            Request {
                cache_type: 0,
                ..valid_request(256)
            },
            Request {
                usage: 0x82,
                flags: 4,
                ..valid_request(256)
            },
        ];
        for bad in bad_requests {
            assert_eq!(
                owner.create(bad).err(),
                Some(ServiceError::Unavailable(Error::Input))
            );
        }

        // Create and allocate a 512-byte descriptor: backing rounds up to 4096, logical stays 512.
        let mut desc = owner.create(valid_request(512)).expect("create descriptor");
        assert_eq!(owner.allocate(&mut desc), Ok(()));
        assert_eq!(
            owner.allocate(&mut desc),
            Err(ServiceError::Unavailable(Error::State))
        );
        let backing = owner.physical_backing_range(&desc).expect("backing range");
        let logical = owner.physical_range(&desc).expect("logical range");
        assert_eq!(backing.end - backing.start, 4096);
        assert_eq!(backing.start & 4095, 0);
        assert_eq!(logical.start, backing.start);
        assert_eq!(logical.end - logical.start, 512);

        // Exclusive CPU mapping blocks duplicate map_cpu, pin_for_gpu, release, and close.
        let mut mapping = owner.map_cpu(&mut desc).expect("map_cpu");
        assert_eq!(
            owner.map_cpu(&mut desc).err(),
            Some(ServiceError::Unavailable(Error::State))
        );
        assert_eq!(owner.pin_for_gpu(&desc).err(), Some(Error::Input));
        assert_eq!(
            owner.release(&mut desc),
            Err(ServiceError::Unavailable(Error::State))
        );
        assert_eq!(owner.close(), Err(Error::State));

        // Copy and read through PRAMIN, and confirm physical VRAM word via fixture_vram_word.
        let mut payload = [0u8; 256];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3).wrapping_add(1);
        }
        assert_eq!(owner.copy(&mut mapping, &payload), Ok(()));
        // SAFETY: `logical.start` lies inside the 8 MiB mock VRAM backing.
        let first_word = unsafe { fixture_vram_word(logical.start) };
        assert_eq!(first_word, nv_rs_core::le::idx::u32(&payload, 0));
        let mut readback = [0u8; 256];
        assert_eq!(owner.read(&mut mapping, &mut readback), Ok(()));
        assert_eq!(readback, payload);

        // copy_with_operation / read_with_operation enforce same-GPU guard and mapping bounds.
        {
            // SAFETY: Acquires foreign-GPU operation guard in single-threaded host test.
            let mut foreign_guard = unsafe { other_lease.lock_register_io() }.unwrap();
            assert_eq!(
                owner.read_with_operation(&mut mapping, &mut readback, &mut foreign_guard),
                Err(ServiceError::Unavailable(Error::Input))
            );
        }
        {
            // SAFETY: Acquires same-GPU operation guard in single-threaded host test.
            let mut same_guard = unsafe { gv_lease.lock_register_io() }.unwrap();
            let oversized = [0u8; 513];
            assert_eq!(
                owner.copy_with_operation(&mut mapping, &oversized, &mut same_guard),
                Err(ServiceError::Unavailable(Error::Input))
            );
            let pattern = [0x5au8; 16];
            assert_eq!(
                owner.copy_with_operation(&mut mapping, &pattern, &mut same_guard),
                Ok(())
            );
            let mut check = [0u8; 16];
            assert_eq!(
                owner.read_with_operation(&mut mapping, &mut check, &mut same_guard),
                Ok(())
            );
            assert_eq!(check, pattern);
        }

        // Unmap enforces flags == 0x10.
        assert_eq!(
            owner.unmap_cpu(&mut desc, &mut mapping, 0),
            Err(ServiceError::Unavailable(Error::State))
        );
        assert_eq!(owner.unmap_cpu(&mut desc, &mut mapping, 0x10), Ok(()));

        // GPU pin blocks map_cpu until unpinned after quiescence.
        let mut gpu_pin = owner.pin_for_gpu(&desc).expect("pin_for_gpu");
        assert_eq!(
            owner.map_cpu(&mut desc).err(),
            Some(ServiceError::Unavailable(Error::State))
        );
        // SAFETY: Host mock has no hardware GPU consumers.
        assert_eq!(
            unsafe { owner.unpin_after_gpu_quiescence(&desc, &mut gpu_pin) },
            Ok(())
        );
        // Second unpin returns Error::State.
        // SAFETY: Exercises double-unpin rejection.
        assert_eq!(
            unsafe { owner.unpin_after_gpu_quiescence(&desc, &mut gpu_pin) },
            Err(Error::State)
        );

        // Retiring blocks new create()/pin_for_gpu() while allowing release() and close().
        // SAFETY: Host mock has no hardware GPU consumers.
        assert_eq!(unsafe { owner.retire_after_gpu_quiescence() }, Ok(()));
        assert_eq!(
            owner.create(valid_request(256)).err(),
            Some(ServiceError::Unavailable(Error::State))
        );
        assert_eq!(owner.pin_for_gpu(&desc).err(), Some(Error::Input));
        assert_eq!(owner.release(&mut desc), Ok(()));

        // Close retry: failing the first free (slots) retains both slots and Workspace; retry frees all.
        // SAFETY: Injects one failure in `nv_rs_clock_store_free`.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert!(matches!(owner.close(), Err(Error::Kernel(_))));
        // SAFETY: Confirms both `slots` and `Workspace` remain allocated before retry.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 2);
        assert!(owner.matches_gpu(&gv_lease));
        assert_eq!(owner.close(), Ok(()));
        assert!(!owner.matches_gpu(&gv_lease));
        assert_eq!(owner.close(), Ok(()));
        // SAFETY: Confirms zero leaked CPU allocations.
        assert_eq!(unsafe { fixture_fault_cpu_live() }, 0);
    }
}
