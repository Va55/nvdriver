//! Owned ROM -> physically contiguous firmware copy using actual Linux services.
//! No final image-source or GPU readiness publication occurs here.
use crate::{
    gpu::GpuLease,
    rom::{OwnedCandidate, PromSnapshot},
};
use core::{ffi::c_void, mem::ManuallyDrop, ptr::NonNull};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::rom_fw::{Backend, CopyOwner, Create, Map, Outcome};
#[repr(C)]
struct RawSpec {
    bytes: u64,
    alignment: u64,
    address_space: u32,
    cpu_cache: u32,
    physically_contiguous: u32,
    reserved: u32,
    flags: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub bytes: u64,
    pub allocated_bytes: u64,
    pub dma_address: u64,
    pub cpu_cache: u32,
    pub address_space: u32,
    pub physically_contiguous: u32,
    pub tag: u32,
    pub copied: u32,
    pub reserved: u32,
}
unsafe extern "C" {
    fn nv_rs_rom_fw_create(
        pci: *mut c_void,
        bits: u32,
        alignment: u64,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_rom_fw_close(context: *mut c_void) -> i32;
    fn nv_rs_rom_fw_desc_create(context: *mut c_void, spec: *const RawSpec, token: *mut u64)
        -> i32;
    fn nv_rs_rom_fw_tag(context: *mut c_void, token: u64, tag: u32) -> i32;
    fn nv_rs_rom_fw_allocate(context: *mut c_void, token: u64) -> i32;
    fn nv_rs_rom_fw_map(
        context: *mut c_void,
        token: u64,
        offset: u64,
        bytes: u64,
        map_type: u32,
        flags: u32,
        cookie: *mut u64,
    ) -> i32;
    fn nv_rs_rom_fw_copy(
        context: *mut c_void,
        token: u64,
        cookie: u64,
        source: *const u8,
        bytes: u64,
    ) -> i32;
    fn nv_rs_rom_fw_unmap(context: *mut c_void, token: u64, cookie: u64) -> i32;
    fn nv_rs_rom_fw_free(context: *mut c_void, token: u64) -> i32;
    fn nv_rs_rom_fw_destroy(context: *mut c_void, token: u64) -> i32;
    fn nv_rs_rom_fw_info(context: *mut c_void, token: u64, out: *mut Info) -> i32;
}
fn status(code: i32) -> Result<(), NvStatus> {
    if code == 0 {
        Ok(())
    } else {
        Err(NvStatus(match code {
            -12 => 0x51,
            -22 => 0x1f,
            -95 => 0x56,
            _ => 0x40,
        }))
    }
}
struct LinuxBackend {
    context: Option<NonNull<c_void>>,
}
impl LinuxBackend {
    unsafe fn new(pci: *mut c_void, bits: u32, alignment: u64) -> Result<Self, i32> {
        // SAFETY: Called only from `Pipeline::prepare` with a live driver-owned PCI lease
        // verified against `gpu` and a valid aligned `&mut context` out-pointer.
        unsafe {
            let mut context = core::ptr::null_mut();
            let code = nv_rs_rom_fw_create(pci, bits, alignment, &mut context);
            if code != 0 {
                return Err(code);
            }
            Ok(Self {
                context: Some(NonNull::new(context).ok_or(-5)?),
            })
        }
    }
    fn raw(&self) -> Result<*mut c_void, NvStatus> {
        self.context.map(NonNull::as_ptr).ok_or(NvStatus(0x40))
    }
    fn close(&mut self) -> Result<(), i32> {
        let raw = self.context.ok_or(-22)?;
        // SAFETY: `raw` is the live `nv_rs_rom_fw_create` context owned by `self.context`,
        // and `self.context` is cleared immediately on `code == 0` so it is closed at most once.
        let code = unsafe { nv_rs_rom_fw_close(raw.as_ptr()) };
        if code != 0 {
            return Err(code);
        }
        self.context = None;
        Ok(())
    }
    fn info(&self, token: u64) -> Result<Info, i32> {
        let raw = self.context.ok_or(-19)?;
        let mut info = Info::default();
        // SAFETY: `raw` is the live owned context from `nv_rs_rom_fw_create`, and `&mut info`
        // is a valid aligned out-pointer.
        let code = unsafe { nv_rs_rom_fw_info(raw.as_ptr(), token, &mut info) };
        if code != 0 {
            return Err(code);
        }
        Ok(info)
    }
}
impl Backend for LinuxBackend {
    type Descriptor = u64;
    type Mapping = u64;
    fn create(&mut self, spec: Create) -> Result<u64, NvStatus> {
        let raw = RawSpec {
            bytes: spec.bytes,
            alignment: spec.alignment,
            address_space: spec.policy.address_space,
            cpu_cache: spec.policy.cpu_cache,
            physically_contiguous: u32::from(spec.physically_contiguous),
            reserved: 0,
            flags: spec.flags,
        };
        let mut token = 0;
        // SAFETY: `self.raw()?` is the live owned context, `&raw` is a valid `#[repr(C)]`
        // `RawSpec`, and `&mut token` is a valid aligned out-pointer.
        status(unsafe { nv_rs_rom_fw_desc_create(self.raw()?, &raw, &mut token) })?;
        if token == 0 {
            return Err(NvStatus(0x40));
        }
        Ok(token)
    }
    fn set_tag(&mut self, token: u64, tag: u32) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context; `nv_rs_rom_fw_tag` validates `token`.
        status(unsafe { nv_rs_rom_fw_tag(self.raw()?, token, tag) })
    }
    fn allocate(&mut self, token: u64) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context; `nv_rs_rom_fw_allocate` validates `token`.
        status(unsafe { nv_rs_rom_fw_allocate(self.raw()?, token) })
    }
    fn map_cpu(&mut self, token: u64, spec: Map) -> Result<u64, NvStatus> {
        let mut cookie = 0;
        // SAFETY: `self.raw()?` is the live owned context, and `&mut cookie` is a valid aligned
        // out-pointer; `nv_rs_rom_fw_map` validates `token` and range parameters.
        status(unsafe {
            nv_rs_rom_fw_map(
                self.raw()?,
                token,
                spec.offset,
                spec.bytes,
                spec.map_type,
                spec.flags,
                &mut cookie,
            )
        })?;
        if cookie == 0 {
            return Err(NvStatus(0x40));
        }
        Ok(cookie)
    }
    fn copy(&mut self, token: u64, cookie: u64, source: &[u8]) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context, and `source.as_ptr()` is valid for
        // `source.len()` readable bytes for the duration of this synchronous call.
        status(unsafe {
            nv_rs_rom_fw_copy(
                self.raw()?,
                token,
                cookie,
                source.as_ptr(),
                source.len() as u64,
            )
        })
    }
    fn unmap_cpu(&mut self, token: u64, cookie: u64) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context; C validates `token` and `cookie`.
        status(unsafe { nv_rs_rom_fw_unmap(self.raw()?, token, cookie) })
    }
    fn free(&mut self, token: u64) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context; C validates `token`.
        status(unsafe { nv_rs_rom_fw_free(self.raw()?, token) })
    }
    fn destroy(&mut self, token: u64) -> Result<(), NvStatus> {
        // SAFETY: `self.raw()?` is the live owned context; C validates `token`.
        status(unsafe { nv_rs_rom_fw_destroy(self.raw()?, token) })
    }
}
#[must_use = "retain the complete owner and retry close after any cleanup failure"]
pub struct Pipeline<I: OwnedCandidate = PromSnapshot> {
    image: Option<I>,
    gpu: Option<ManuallyDrop<GpuLease>>,
    copy: Option<CopyOwner<LinuxBackend>>,
    pending_backend: Option<LinuxBackend>,
    closed: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum FinishError {
    Unavailable(i32),
    Factory(NvStatus),
    Stage(nv_rs_core::gpu::rom_tail::Error),
    /// Removal can start while an operation is being drained. Preserve every
    /// committed cache/FW effect instead of losing the publication on error.
    Removed {
        error: i32,
        outcome: nv_rs_core::gpu::rom_tail::Outcome,
    },
}
pub struct PrepareFailure<I: OwnedCandidate = PromSnapshot> {
    pub error: i32,
    pub owner: Pipeline<I>,
}
impl<I: OwnedCandidate> Pipeline<I> {
    /// # Safety
    /// pci is a live driver-owned lease serialized with registry/removal, and
    /// bits/alignment are actual negotiated DMA/contiguous allocation policy.
    /// The input image's actual source/factory/module-context contract holds.
    /// Must run in sleepable process context with no spinlock or RCU read-side
    /// section held, without recursively holding the GPU operation mutex on
    /// this task, and respecting the registry/operation/PCI lock order.
    // Return the actual retained owner even on failure. Boxing would introduce
    // another allocation failure in kernel cleanup; the fixed return is bounded.
    #[allow(clippy::result_large_err)]
    pub unsafe fn prepare(
        image: I,
        pci: *mut c_void,
        bits: u32,
        alignment: u64,
    ) -> Result<Self, PrepareFailure<I>> {
        // SAFETY: Caller upholds `prepare`'s `# Safety` contract (live owned `pci` lease,
        // active module context, sleepable process context with no spinlock/RCU read-side
        // section or recursive GPU operation mutex, consistent lock order); `gpu.matches_pci(pci)`
        // is verified before `LinuxBackend::new`, and `_operation` is dropped on this task before
        // returning.
        unsafe {
            let mut owner = Self {
                image: Some(image),
                gpu: None,
                copy: None,
                pending_backend: None,
                closed: false,
            };
            let lease = match owner.image.as_ref().unwrap().clone_lifetime() {
                Ok(value) => value,
                Err(error) => return Err(PrepareFailure { error, owner }),
            };
            owner.gpu = Some(ManuallyDrop::new(lease));
            let error = (|| {
                let gpu = owner.gpu.as_ref().unwrap();
                if !gpu.matches_pci(pci) {
                    return Err(-22);
                }
                let _operation = gpu.lock_register_io()?;
                let backend = LinuxBackend::new(pci, bits, alignment)?;
                owner.copy = Some(CopyOwner::new(backend));
                gpu.identity()?;
                Ok(())
            })();
            match error {
                Ok(()) => Ok(owner),
                Err(error) => Err(PrepareFailure { error, owner }),
            }
        }
    }
    pub fn candidate(&self) -> Option<&I> {
        self.image.as_ref()
    }
    pub fn candidate_mut(&mut self) -> Result<&mut I, NvStatus> {
        if self.closed || self.copy.as_ref().is_some_and(|c| !c.is_empty()) {
            return Err(NvStatus(0x40));
        }
        self.image.as_mut().ok_or(NvStatus(0x40))
    }
    /// # Safety
    /// gpu_530c is actual owning constructor policy, not a user-selected route.
    /// This call only builds the FWcopy resource; winner/source/patch/cache and
    /// eventual device-consumer protocols remain mandatory before final use.
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding the GPU
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order.
    pub unsafe fn copy_image(&mut self, gpu_530c: u32) -> Result<Outcome, i32> {
        // SAFETY: Caller upholds `copy_image`'s `# Safety` contract (active module context,
        // sleepable process context with no spinlock/RCU read-side section or recursive GPU
        // operation mutex, consistent lock order); `_operation` is dropped before returning on
        // this task.
        unsafe {
            if self.closed {
                return Err(-19);
            }
            let gpu = self.gpu.as_ref().ok_or(-19)?;
            let _operation = gpu.lock_register_io()?;
            let image = self.image.as_ref().ok_or(-19)?.bytes()?;
            let copy = self.copy.as_mut().ok_or(-19)?;
            let outcome = copy.run(Some(image), gpu_530c);
            if let Err(error) = gpu.identity() {
                let _ = copy.cleanup();
                return Err(error);
            }
            Ok(outcome)
        }
    }
    /// Complete the recovered selected-candidate constructor tail.
    ///
    /// # Safety
    /// The source is the actual winner; runtime, GPU921 CPU-descriptor policy,
    /// source registry mode, GPU530c placement and metadata belong to this GPU.
    /// ShippedLinux executes the original NV56 no-write registry leaves; an
    /// optional observer is diagnostic only, never a substitute database.
    /// owner_key is the actual GPU+d70 cache owner identifier.
    /// register_routes implements the actual selected access route while this
    /// method's operation guard is held. Cache must be the serialized actual
    /// global owner and remain live until every published image is released.
    /// No final pf::Images token or hardware readiness is established here.
    /// Must run in an active module, sleepable process context with no spinlock
    /// or RCU read-side section held, without recursively holding the GPU
    /// operation mutex on this task, and respecting the registry/operation/PCI
    /// lock order.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn finish_selected_tail<
        const N: usize,
        S: nv_rs_core::gpu::rom_cache::Storage,
        R: nv_rs_core::gpu::rom_transform::Registers,
    >(
        &mut self,
        runtime: nv_rs_core::gpu::RuntimeVariant,
        packed_pci: u32,
        platform_92b: bool,
        state: &mut nv_rs_core::gpu::rom_tail::State<N>,
        register_routes: &mut R,
        registry: nv_rs_core::gpu::rom_tail::Registry<'_>,
        cache: &mut nv_rs_core::gpu::rom_cache::Cache<S>,
        owner_key: u64,
        gpu_530c: u32,
    ) -> Result<nv_rs_core::gpu::rom_tail::Outcome, FinishError> {
        // SAFETY: Caller upholds `finish_selected_tail`'s `# Safety` contract (active module
        // context, sleepable process context with no spinlock/RCU read-side section or recursive
        // GPU operation mutex, consistent lock order); `_operation` is dropped on this task before
        // returning.
        unsafe {
            if self.closed {
                return Err(FinishError::Unavailable(-19));
            }
            let gpu = self.gpu.as_ref().ok_or(FinishError::Unavailable(-19))?;
            let _operation = gpu.lock_register_io().map_err(FinishError::Unavailable)?;
            let (architecture, implementation) =
                gpu.identity().map_err(FinishError::Unavailable)?;
            let factory = nv_rs_core::gpu::rom_dcb_factory::Gv100PfFactory::select(
                architecture,
                implementation,
                runtime,
            )
            .map_err(FinishError::Factory)?;
            let image = self.image.as_mut().ok_or(FinishError::Unavailable(-19))?;
            let copy = self.copy.as_mut().ok_or(FinishError::Unavailable(-19))?;
            let result = image
                .with_tail_candidate(|backing, declared| {
                    nv_rs_core::gpu::rom_tail::finish_selected(
                        backing,
                        declared,
                        state,
                        factory,
                        packed_pci,
                        platform_92b,
                        register_routes,
                        registry,
                        cache,
                        owner_key,
                        copy,
                        gpu_530c,
                    )
                })
                .map_err(FinishError::Unavailable)?
                .map_err(FinishError::Stage)?;
            // Original frees its temporary buffer after every returned NVstatus,
            // even a cache owner-table failure that already published an image.
            // GPU clone and CopyOwner keep cleanup/module ownership independently.
            drop(self.image.take());
            if let Err(error) = gpu.identity() {
                return Err(FinishError::Removed {
                    error,
                    outcome: result,
                });
            }
            Ok(result)
        }
    }
    pub fn info(&self) -> Result<Info, i32> {
        if self.closed {
            return Err(-19);
        }
        self.gpu.as_ref().ok_or(-19)?.identity()?;
        let copy = self.copy.as_ref().ok_or(-19)?;
        copy.backend().info(copy.descriptor().ok_or(-22)?)
    }
    /// # Safety
    /// Every device consumer must have stopped before freeing this allocation.
    /// Retain self on error: WB restoration/pages/PCI/module remain owned.
    /// Must run in an active module, sleepable process context (as required by
    /// the `nv_rs_rom_fw_*` C adapter and final `GpuLease` drop).
    pub unsafe fn close(&mut self) -> Result<(), i32> {
        // SAFETY: Caller upholds `close`'s `# Safety` contract (device consumers stopped,
        // active module and sleepable process context); `gpu` is moved out via `take()` and
        // dropped at most once after `copy` and `pending_backend` have closed cleanly.
        unsafe {
            if self.closed {
                return Ok(());
            }
            if let Some(copy) = self.copy.as_mut() {
                copy.cleanup().map_err(|_| -16)?;
            }
            if let Some(copy) = self.copy.take() {
                self.pending_backend = Some(match copy.into_backend() {
                    Ok(value) => value,
                    Err(copy) => {
                        self.copy = Some(copy);
                        return Err(-16);
                    }
                });
            }
            if let Some(backend) = self.pending_backend.as_mut() {
                backend.close()?;
            }
            self.pending_backend = None;
            if let Some(mut gpu) = self.gpu.take() {
                ManuallyDrop::drop(&mut gpu);
            }
            self.closed = true;
            Ok(())
        }
    }
    pub fn into_candidate(mut self) -> Result<I, Self> {
        if self.closed && self.image.is_some() {
            Ok(self.image.take().unwrap())
        } else {
            Err(self)
        }
    }
}
const _: () = assert!(core::mem::size_of::<RawSpec>() == 40);
const _: () = assert!(core::mem::size_of::<Info>() == 48);
const _: () = assert!(core::mem::size_of::<PrepareFailure>() <= 256);
