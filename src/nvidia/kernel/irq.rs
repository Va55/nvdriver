//! Owning Linux interrupt registration. The adapter never acknowledges GPU
//! sources: verified HAL callbacks must do that and obey IRQ-context rules.
use super::pci::LinuxPci;
use crate::{gpu::LockedGpuRegisters, scheduling::LinuxScheduling, software_manager};
#[cfg(all(test, not(nv_rs_edu_guest)))]
use core::sync::atomic::Ordering;
use core::{
    ffi::{c_char, c_void, CStr},
    ptr::{self, NonNull},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{gv100::load::access::PciAddress, msix};
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IrqCallbacks {
    pub mask: unsafe extern "C" fn(*mut c_void) -> i32,
    pub unmask: unsafe extern "C" fn(*mut c_void) -> i32,
    pub top: unsafe extern "C" fn(*mut c_void, u32) -> u32,
    pub thread: unsafe extern "C" fn(*mut c_void, u32),
}
pub const MSIX: u32 = 1;
pub const MSI: u32 = 2;
pub const INTX: u32 = 4;
pub const NONE: u32 = 0;
pub const HANDLED: u32 = 1;
pub const WAKE_THREAD: u32 = 2;
unsafe extern "C" {
    fn nv_rs_registry_msi_options(
        global: *mut *const c_char,
        per_device: *mut *const c_char,
    ) -> u32;
    fn nv_rs_irq_prepare(
        pci: *mut c_void,
        allowed: u32,
        max: u32,
        ops: *const IrqCallbacks,
        context: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_prepare_cold_pci(
        pci: *mut c_void,
        msi_config: u32,
        admitted_msix_vectors: u32,
        msi_capable: bool,
        legacy_irq_present: bool,
        ops: *const IrqCallbacks,
        context: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_cold_capabilities(
        pci: *mut c_void,
        query_msix: bool,
        msix_vectors: *mut u32,
        msi_capable: *mut bool,
        legacy_irq_present: *mut bool,
    ) -> i32;
    fn nv_rs_irq_register_cold_pci(
        pci: *mut c_void,
        msi_config: u32,
        admitted_msix_vectors: u32,
        msi_capable: bool,
        legacy_irq_present: bool,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_irq_bind(irq: *mut c_void, ops: *const IrqCallbacks, context: *mut c_void) -> i32;
    fn nv_rs_irq_msix_boot_timeout(pci: *mut c_void, progress: u8);
    fn nv_rs_irq_arm(irq: *mut c_void) -> i32;
    fn nv_rs_irq_quiesce(irq: *mut c_void) -> i32;
    #[cfg(nv_rs_edu_guest)]
    fn nv_rs_irq_close(irq: *mut c_void) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_irq_close_notify(irq: *mut c_void, retire: extern "C" fn(*mut c_void)) -> i32;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_irq_clear_all_bank_fail_closed(irq: *mut c_void);
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_irq_is_all_bank_fail_closed(irq: *mut c_void) -> bool;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_deferred_irq_lock() -> usize;
    #[cfg(not(nv_rs_edu_guest))]
    fn nv_rs_deferred_irq_unlock(flags: usize);
    fn nv_rs_irq_vectors(irq: *const c_void) -> u32;
    fn nv_rs_irq_mode(irq: *const c_void) -> u32;
    #[cfg(all(test, not(nv_rs_edu_guest)))]
    fn nv_rs_test_irq_alloc() -> *mut c_void;
    #[cfg(all(test, not(nv_rs_edu_guest)))]
    fn nv_rs_test_irq_free_raw(ptr: *mut c_void);
}

/// Clears the C IRQ owner's `all_bank_fail_closed` latch once all PMC banks
/// have been verified masked.
///
/// # Safety
/// `irq` must be null or a live C `struct nv_rs_irq *` owner.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn clear_all_bank_fail_closed(irq: *mut c_void) {
    if !irq.is_null() {
        // SAFETY: Caller guarantees `irq` is a live C `nv_rs_irq` owner.
        unsafe { nv_rs_irq_clear_all_bank_fail_closed(irq) };
    }
}

/// Returns whether the C IRQ owner currently has `all_bank_fail_closed` latched.
///
/// # Safety
/// `irq` must be null or a live C `struct nv_rs_irq *` owner.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn is_all_bank_fail_closed(irq: *mut c_void) -> bool {
    if irq.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `irq` is a live C `nv_rs_irq` owner.
    unsafe { nv_rs_irq_is_all_bank_fail_closed(irq) }
}
/// Inputs from registry policy, physical PCI capabilities and RM admission.
pub struct ColdPciPolicy {
    msi_config: u32,
    admitted_msix_vectors: u32,
    msi_capable: bool,
    legacy_irq_present: bool,
}
struct MsixIo<'a> {
    guard: &'a mut LockedGpuRegisters,
    pci: *mut c_void,
}

/// Pre-RM Linux registration with no attached interrupt producer.
pub(crate) struct ColdRegistration(LinuxIrq);

impl ColdRegistration {
    /// # Safety
    /// The caller admitted the GV100/Pascal physical profile and retains D0 and
    /// the device-open gate. No producer can enable sources until HAL binding.
    /// Does not reclaim full deferred-close tables while `LockedGpuRegisters` is
    /// held; callers that want table-full reclamation must call
    /// [`reserve_deferred_close_slot`] before acquiring `LockedGpuRegisters` and
    /// pass the slot to [`Self::register_with_slot`].
    pub(crate) unsafe fn register(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        #[cfg(not(nv_rs_edu_guest))]
        let reserved = ReservedDeferredSlot::try_claim(guard.pci_token()).ok_or(-16)?;
        // SAFETY: Caller upholds `ColdRegistration::register`'s `# Safety` contract.
        #[cfg(not(nv_rs_edu_guest))]
        unsafe {
            Self::register_with_slot(guard, reserved)
        }
        // SAFETY: Caller upholds `ColdRegistration::register`'s `# Safety` contract.
        #[cfg(nv_rs_edu_guest)]
        unsafe {
            Self::register_inner(guard)
        }
    }

    unsafe fn register_raw_cold_pci(
        guard: &mut LockedGpuRegisters,
    ) -> Result<(*mut c_void, NonNull<c_void>), i32> {
        // SAFETY: Caller upholds `ColdRegistration::register`'s `# Safety` contract;
        // `raw` out-pointer is valid on stack.
        unsafe {
            let policy = ColdPciPolicy::resolve(guard)?;
            let pci = guard.pci_token();
            let mut raw = ptr::null_mut();
            let status = nv_rs_irq_register_cold_pci(
                pci,
                policy.msi_config,
                policy.admitted_msix_vectors,
                policy.msi_capable,
                policy.legacy_irq_present,
                &mut raw,
            );
            if status != 0 {
                return Err(status);
            }
            let raw = NonNull::new(raw).ok_or(-5)?;
            Ok((pci, raw))
        }
    }

    /// Registers a cold PCI IRQ owner using a deferred-close slot pre-reserved
    /// outside `LockedGpuRegisters` via [`reserve_deferred_close_slot`].
    ///
    /// # Safety
    /// Same admission, D0, and device-open-gate invariants as [`Self::register`];
    /// `reserved` must have been reserved for `guard.pci_token()`.
    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) unsafe fn register_with_slot(
        guard: &mut LockedGpuRegisters,
        reserved: ReservedDeferredSlot,
    ) -> Result<Self, i32> {
        use nv_rs_core::gpu::gv100::stall::{mask_before_registration, ColdMaskError};
        mask_before_registration(guard).map_err(|error| match error {
            ColdMaskError::Access(NvStatus(0xf)) => -19,
            ColdMaskError::Access(_) => -5,
            ColdMaskError::StillEnabled { .. } => -16,
        })?;
        // SAFETY: Caller upholds `ColdRegistration::register_with_slot`'s `# Safety` contract.
        let (pci, raw) = unsafe { Self::register_raw_cold_pci(guard)? };
        Ok(Self(LinuxIrq {
            owner: Some(LiveIrqOwner {
                raw,
                pci,
                reserved_slot: reserved.into_index(),
            }),
        }))
    }

    #[cfg(nv_rs_edu_guest)]
    unsafe fn register_inner(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        // SAFETY: Caller upholds `ColdRegistration::register`'s `# Safety` contract.
        let (_pci, raw) = unsafe { Self::register_raw_cold_pci(guard)? };
        Ok(Self(LinuxIrq {
            owner: Some(LiveIrqOwner { raw }),
        }))
    }

    pub(crate) fn raw_ptr(&self) -> *mut c_void {
        self.0
            .owner
            .as_ref()
            .map_or(ptr::null_mut(), |owner| owner.raw.as_ptr())
    }

    /// # Safety
    /// The real chip callbacks own mask, unmask, dispatch and lifetime.
    /// Keep their context until the returned registration is closed.
    pub(crate) unsafe fn bind(
        self,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<LinuxIrq, (i32, Self)> {
        // SAFETY: `self.0.pointer()` yields a live cold IRQ handle; caller guarantees `ops` and
        // `context` satisfy the `ColdRegistration::bind` lifetime and synchronization contract.
        unsafe {
            let raw = match self.0.pointer() {
                Ok(raw) => raw,
                Err(error) => return Err((error, self)),
            };
            let status = nv_rs_irq_bind(raw.as_ptr(), ops, context.as_ptr());
            if status != 0 {
                return Err((status, self));
            }
            Ok(self.0)
        }
    }

    pub(crate) fn mode(&self) -> u32 {
        self.0.mode()
    }
}

impl msix::Io for MsixIo<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.guard.read(offset).map_err(|_| NvStatus(0xffff))
    }

    fn delay_1ms(&mut self) -> Result<(), NvStatus> {
        let _executed = LinuxScheduling.delay_us(1000)?;
        Ok(())
    }

    fn boot_timeout(&mut self, progress: u8) -> Result<(), NvStatus> {
        // SAFETY: `self.pci` is the live PCI token borrowed from `self.guard` for the duration of `MsixIo`.
        unsafe { nv_rs_irq_msix_boot_timeout(self.pci, progress) };
        Ok(())
    }
}

/// Borrows the read-only module load parameters `NVreg_EnableMSI`, `NVreg_RegistryDwords`,
/// and `NVreg_RegistryDwordsPerDevice` for the lifetime of the loaded module.
pub(crate) fn module_registry_options() -> (u32, &'static [u8], &'static [u8]) {
    let mut global = ptr::null();
    let mut per_device = ptr::null();
    // SAFETY: `nv_rs_registry_msi_options` reads read-only module parameters and writes
    // pointers to static NUL-terminated strings (or NULL) valid while the module is loaded.
    let parameter = unsafe { nv_rs_registry_msi_options(&mut global, &mut per_device) };
    let global = if global.is_null() {
        &[]
    } else {
        // SAFETY: non-null pointer from `nv_rs_registry_msi_options` is a valid NUL-terminated
        // module parameter string for the lifetime of the loaded module.
        unsafe { CStr::from_ptr(global).to_bytes() }
    };
    let per_device = if per_device.is_null() {
        &[]
    } else {
        // SAFETY: non-null pointer from `nv_rs_registry_msi_options` is a valid NUL-terminated
        // module parameter string for the lifetime of the loaded module.
        unsafe { CStr::from_ptr(per_device).to_bytes() }
    };
    (parameter, global, per_device)
}

impl ColdPciPolicy {
    /// Read Linux PCI capabilities, then apply the original cold MSI-X gate.
    /// Probe facts and the load-time EnableMSI policy come from this adapter.
    /// # Safety
    /// Keep this device powered in D0 and admit the selected BAR registers for
    /// process-context reads before calling.
    pub unsafe fn resolve(guard: &mut LockedGpuRegisters) -> Result<Self, i32> {
        let pci = guard.pci_token();
        let (identity, boot) = guard.probe_inputs()?;
        let (parameter, global, per_device) = module_registry_options();
        let msi_config = msix::startup_msi(
            parameter,
            global,
            per_device,
            PciAddress {
                domain: identity.domain,
                bus: identity.bus,
                slot: identity.slot,
                function: identity.function,
            },
        );
        let mut policy = Self {
            msi_config,
            admitted_msix_vectors: 0,
            msi_capable: false,
            legacy_irq_present: false,
        };
        let mut msix_vectors = 0;
        // SAFETY: `pci` is a live PCI token held by `guard` in D0 and all out-pointers are valid stack locals.
        let status = unsafe {
            nv_rs_irq_cold_capabilities(
                pci,
                msi_config == 1,
                &mut msix_vectors,
                &mut policy.msi_capable,
                &mut policy.legacy_irq_present,
            )
        };
        if status != 0 {
            return Err(status);
        }
        if msi_config == 1 && msix_vectors != 0 {
            let hypervisor_type = software_manager::with(|manager| Ok(manager.hypervisor_type))?;
            if msix::admit(&mut MsixIo { guard, pci }, boot, hypervisor_type).map_err(|_| -5)? {
                policy.admitted_msix_vectors = msix_vectors;
            }
        }
        Ok(policy)
    }

    #[cfg(nv_rs_edu_guest)]
    pub(crate) fn msi_config(&self) -> u32 {
        self.msi_config
    }
}

struct LiveIrqOwner {
    raw: NonNull<c_void>,
    #[cfg(not(nv_rs_edu_guest))]
    pci: *mut c_void,
    #[cfg(not(nv_rs_edu_guest))]
    reserved_slot: usize,
}

#[must_use = "IRQ registrations must be quiesced and successfully closed"]
pub struct LinuxIrq {
    owner: Option<LiveIrqOwner>,
}
impl LinuxIrq {
    #[cfg(all(test, not(nv_rs_edu_guest)))]
    pub(crate) unsafe fn try_from_test_raw(
        pci: *mut c_void,
        raw: *mut c_void,
    ) -> Result<Self, i32> {
        let Some(raw) = NonNull::new(raw) else {
            return Err(-22);
        };
        let reserved = ReservedDeferredSlot::try_claim(pci).ok_or(-16)?;
        Ok(Self {
            owner: Some(LiveIrqOwner {
                raw,
                pci,
                reserved_slot: reserved.into_index(),
            }),
        })
    }

    #[cfg(all(test, not(nv_rs_edu_guest)))]
    pub(crate) unsafe fn from_test_raw(pci: *mut c_void, raw: *mut c_void) -> Self {
        // SAFETY: caller upholds `try_from_test_raw` preconditions.
        unsafe { Self::try_from_test_raw(pci, raw) }
            .expect("deferred cold IRQ slot must be available for test registration")
    }

    /// Shared slot-reservation, raw-pointer validation, and `LiveIrqOwner`
    /// construction for `prepare` and `prepare_cold_pci`.
    /// # Safety
    /// Caller upholds `prepare` / `prepare_cold_pci`'s `# Safety` contract and
    /// guarantees `prepare_fn` writes a newly owned `struct nv_rs_irq *` on `0`.
    unsafe fn finish_prepare(
        pci: &LinuxPci,
        prepare_fn: impl FnOnce(*mut *mut c_void) -> i32,
    ) -> Result<Self, i32> {
        #[cfg(nv_rs_edu_guest)]
        let _ = pci;
        #[cfg(not(nv_rs_edu_guest))]
        let reserved = ReservedDeferredSlot::try_claim(pci.lease_pointer()).ok_or(-16)?;
        let mut raw = core::ptr::null_mut();
        let status = prepare_fn(&mut raw);
        if status != 0 {
            return Err(status);
        }
        let raw = NonNull::new(raw).ok_or(-5)?;
        Ok(Self {
            owner: Some(LiveIrqOwner {
                raw,
                #[cfg(not(nv_rs_edu_guest))]
                pci: pci.lease_pointer(),
                #[cfg(not(nv_rs_edu_guest))]
                reserved_slot: reserved.into_index(),
            }),
        })
    }

    /// # Safety
    /// The callback context and callback code must belong to this module and
    /// remain valid for its entire lifetime, including leaked registrations if
    /// shutdown masking fails. Mask must flush/verify hardware masking; unmask
    /// must not enable a source before the handler can service it. Top must not
    /// sleep. Thread and top callbacks must serialize their own mutable state.
    /// A real chip HAL must prove the requested vector capabilities. PCI remove
    /// must close this registration before marking the PCI lease removed. Do not
    /// return a failed module initialization while a live registration remains;
    /// module pins cannot rescue code unloaded after a failed init routine.
    pub unsafe fn prepare(
        pci: &LinuxPci,
        allowed: u32,
        max: u32,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<Self, i32> {
        // SAFETY: Caller upholds `LinuxIrq::prepare`'s `# Safety` contract; `raw`
        // out-pointer is valid on stack and `pci` lease stays live across the call.
        unsafe {
            Self::finish_prepare(pci, |raw| {
                nv_rs_irq_prepare(
                    pci.lease_pointer(),
                    allowed,
                    max,
                    ops,
                    context.as_ptr(),
                    raw,
                )
            })
        }
    }
    /// Prepare interrupts for a new, nonpersistent PCI adapter startup.
    /// # Safety
    /// Same callback, owner, removal and HAL admission requirements as prepare.
    /// Policy must come from this device and the actual startup registry view.
    pub unsafe fn prepare_cold_pci(
        pci: &LinuxPci,
        policy: ColdPciPolicy,
        ops: &IrqCallbacks,
        context: NonNull<c_void>,
    ) -> Result<Self, i32> {
        // SAFETY: Caller upholds `LinuxIrq::prepare_cold_pci`'s `# Safety` contract;
        // `raw` out-pointer is valid on stack and `pci` lease stays live across the call.
        unsafe {
            Self::finish_prepare(pci, |raw| {
                nv_rs_irq_prepare_cold_pci(
                    pci.lease_pointer(),
                    policy.msi_config,
                    policy.admitted_msix_vectors,
                    policy.msi_capable,
                    policy.legacy_irq_present,
                    ops,
                    context.as_ptr(),
                    raw,
                )
            })
        }
    }

    fn pointer(&self) -> Result<NonNull<c_void>, i32> {
        self.owner.as_ref().map(|owner| owner.raw).ok_or(-19)
    }
    pub fn arm(&mut self) -> Result<(), i32> {
        // SAFETY: `self.pointer()?` returns the live C IRQ handle owned by `self`.
        let status = unsafe { nv_rs_irq_arm(self.pointer()?.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    pub fn quiesce(&mut self) -> Result<(), i32> {
        // SAFETY: `self.pointer()?` returns the live C IRQ handle owned by `self`.
        let status = unsafe { nv_rs_irq_quiesce(self.pointer()?.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    /// Failed close preserves the registration and all leases, allowing retry.
    pub fn close(&mut self) -> Result<(), i32> {
        let Some(owner) = self.owner.as_ref() else {
            return Err(-19);
        };
        let raw = owner.raw;
        #[cfg(not(nv_rs_edu_guest))]
        let pci = owner.pci;
        // SAFETY: `raw` is owned by `self` and `pci` is its live PCI token.
        unsafe {
            #[cfg(not(nv_rs_edu_guest))]
            Self::close_raw(raw, pci)?;
            #[cfg(nv_rs_edu_guest)]
            Self::close_raw(raw)?;
        }
        let closed = self.owner.take();
        #[cfg(not(nv_rs_edu_guest))]
        if let Some(owner) = closed {
            release_reserved_deferred_slot(owner.reserved_slot);
        }
        #[cfg(nv_rs_edu_guest)]
        let _ = closed;
        Ok(())
    }

    unsafe fn close_raw(
        raw: NonNull<c_void>,
        #[cfg(not(nv_rs_edu_guest))] pci: *mut c_void,
    ) -> Result<(), i32> {
        #[cfg(not(nv_rs_edu_guest))]
        extern "C" fn retire(owner: *mut c_void) {
            crate::ga10x_events::gv100_owner_closed(owner);
            crate::rmapi_node::on_irq_owner_closed(owner);
        }
        #[cfg(not(nv_rs_edu_guest))]
        // SAFETY: `raw` is exclusively owned by the caller and `retire` is a valid C callback.
        let mut status = unsafe { nv_rs_irq_close_notify(raw.as_ptr(), retire) };
        #[cfg(not(nv_rs_edu_guest))]
        if status == -5 && !pci.is_null() {
            // Two fail-closed recovery cases for a live PCI owner:
            // 1. Unbound fail-closed cold owner (`ops.mask == NULL`): binding
            //    `COLD_TEARDOWN_IRQ_OPS` verifies all-bank PMC masking under
            //    `owner->transition`; on success clear `all_bank_fail_closed` and
            //    re-run `nv_rs_irq_close_notify`. If binding fails with a transient
            //    `-EIO` inside `cold_teardown_mask` while still unbound, keep
            //    `all_bank_fail_closed` latched for retry instead of clearing it.
            // 2. Bound owner (`nv_rs_irq_bind` returns `-EBUSY` = `-16`) whose
            //    `all_bank_fail_closed` latch is set: verify all-bank PMC masking
            //    directly, clear `all_bank_fail_closed` only once verified, and
            //    retry `nv_rs_irq_close_notify`.
            // SAFETY: `raw` is exclusively owned by the caller and `pci` is its live PCI token.
            let bind_rc = unsafe { nv_rs_irq_bind(raw.as_ptr(), &COLD_TEARDOWN_IRQ_OPS, pci) };
            if bind_rc == 0 {
                // SAFETY: `cold_teardown_mask` just verified all PMC banks are masked.
                unsafe { clear_all_bank_fail_closed(raw.as_ptr()) };
                // SAFETY: `raw` is live and `retire` is a valid C callback.
                status = unsafe { nv_rs_irq_close_notify(raw.as_ptr(), retire) };
            } else if bind_rc == -16 {
                // SAFETY: `raw` is exclusively owned by the caller while in `close_raw`.
                let all_bank_latched = unsafe { is_all_bank_fail_closed(raw.as_ptr()) };
                if all_bank_latched && crate::rmapi_engine::mask_all_pmc_irqs_on_pci(pci) == 0 {
                    // SAFETY: All PMC banks just verified masked; clear latch and retry close.
                    unsafe { clear_all_bank_fail_closed(raw.as_ptr()) };
                    // SAFETY: `raw` is live and `retire` is a valid C callback.
                    status = unsafe { nv_rs_irq_close_notify(raw.as_ptr(), retire) };
                }
            }
        }
        #[cfg(nv_rs_edu_guest)]
        // SAFETY: `raw` is exclusively owned by the caller while in `close_raw`.
        let status = unsafe { nv_rs_irq_close(raw.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(status)
        }
    }
    pub fn vectors(&self) -> u32 {
        self.owner.as_ref().map_or(0, |owner| {
            // SAFETY: `owner.raw` is a live C IRQ owner while stored in `self.owner`.
            unsafe { nv_rs_irq_vectors(owner.raw.as_ptr()) }
        })
    }
    pub fn mode(&self) -> u32 {
        self.owner.as_ref().map_or(0, |owner| {
            // SAFETY: `owner.raw` is a live C IRQ owner while stored in `self.owner`.
            unsafe { nv_rs_irq_mode(owner.raw.as_ptr()) }
        })
    }
}
impl Drop for LinuxIrq {
    fn drop(&mut self) {
        if self.owner.is_some() && self.close().is_err() {
            // On failed masking C retains the handlers, module and PCI references;
            // move `owner` directly into its exclusively reserved deferred-close slot
            // so background reclaim, subsequent first-open recovery, and shutdown can
            // retry closing the registration without ever dropping the C pointer.
            #[cfg(not(nv_rs_edu_guest))]
            if let Some(owner) = self.owner.take() {
                defer_failed_irq_close(owner.pci, owner.raw, owner.reserved_slot);
            }
        }
    }
}

#[cfg(not(nv_rs_edu_guest))]
unsafe extern "C" fn cold_teardown_mask(pci: *mut c_void) -> i32 {
    crate::rmapi_engine::mask_all_pmc_irqs_on_pci(pci)
}
#[cfg(not(nv_rs_edu_guest))]
unsafe extern "C" fn cold_teardown_unmask(_pci: *mut c_void) -> i32 {
    -95
}
#[cfg(not(nv_rs_edu_guest))]
unsafe extern "C" fn cold_teardown_top(_pci: *mut c_void, _vec: u32) -> u32 {
    NONE
}
#[cfg(not(nv_rs_edu_guest))]
unsafe extern "C" fn cold_teardown_thread(_pci: *mut c_void, _vec: u32) {}
#[cfg(not(nv_rs_edu_guest))]
static COLD_TEARDOWN_IRQ_OPS: IrqCallbacks = IrqCallbacks {
    mask: cold_teardown_mask,
    unmask: cold_teardown_unmask,
    top: cold_teardown_top,
    thread: cold_teardown_thread,
};

#[cfg(not(nv_rs_edu_guest))]
const MAX_DEFERRED_COLD_IRQ_CLOSES: usize = 32;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_EMPTY: u8 = 0;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_RESERVED: u8 = 1;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_OWNED: u8 = 2;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_CLOSING: u8 = 3;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_DMA_WAIT_RETAIN: u8 = 4;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_DMA_PENDING: u8 = 5;
#[cfg(not(nv_rs_edu_guest))]
const DEFERRED_SLOT_DMA_RETIRING: u8 = 6;

#[cfg(not(nv_rs_edu_guest))]
#[derive(Clone, Copy)]
struct DeferredColdIrqSlot {
    state: u8,
    dma_retaining: bool,
    dma_retained: bool,
    pci: *mut c_void,
    raw: *mut c_void,
}

#[cfg(not(nv_rs_edu_guest))]
impl DeferredColdIrqSlot {
    const fn new() -> Self {
        Self {
            state: DEFERRED_SLOT_EMPTY,
            dma_retaining: false,
            dma_retained: false,
            pci: ptr::null_mut(),
            raw: ptr::null_mut(),
        }
    }

    fn clear(&mut self) {
        self.state = DEFERRED_SLOT_EMPTY;
        self.dma_retaining = false;
        self.dma_retained = false;
        self.pci = ptr::null_mut();
        self.raw = ptr::null_mut();
    }

    fn is_pending_close(&self) -> bool {
        matches!(self.state, DEFERRED_SLOT_OWNED | DEFERRED_SLOT_CLOSING)
    }

    fn has_dma_retention(&self) -> bool {
        self.dma_retaining
            || self.dma_retained
            || matches!(
                self.state,
                DEFERRED_SLOT_DMA_WAIT_RETAIN
                    | DEFERRED_SLOT_DMA_PENDING
                    | DEFERRED_SLOT_DMA_RETIRING
            )
    }
}

#[cfg(not(nv_rs_edu_guest))]
static mut DEFERRED_COLD_IRQ_CLOSES: [DeferredColdIrqSlot; MAX_DEFERRED_COLD_IRQ_CLOSES] =
    [DeferredColdIrqSlot::new(); MAX_DEFERRED_COLD_IRQ_CLOSES];

/// Preemption-safe spinlock guard serializing all metadata transitions in
/// [`DEFERRED_COLD_IRQ_CLOSES`]. Never held across `LinuxIrq::close_raw`,
/// `retain_dma`, or `retire` callbacks, eliminating both priority-inversion
/// busy-spins and lock-order inversions.
#[cfg(not(nv_rs_edu_guest))]
struct DeferredTableGuard(usize);

#[cfg(not(nv_rs_edu_guest))]
impl DeferredTableGuard {
    fn lock() -> Self {
        // SAFETY: `nv_rs_deferred_irq_lock` acquires a dedicated leaf spinlock with
        // interrupts/preemption disabled and returns the saved IRQ flags.
        Self(unsafe { nv_rs_deferred_irq_lock() })
    }

    fn slots_mut(&mut self) -> &mut [DeferredColdIrqSlot; MAX_DEFERRED_COLD_IRQ_CLOSES] {
        // SAFETY: `self` holds `nv_rs_deferred_irq_table_lock`, granting exclusive
        // mutable access to `DEFERRED_COLD_IRQ_CLOSES` for the lifetime of `&mut self`.
        unsafe { &mut *ptr::addr_of_mut!(DEFERRED_COLD_IRQ_CLOSES) }
    }
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for DeferredTableGuard {
    fn drop(&mut self) {
        // SAFETY: Matches `nv_rs_deferred_irq_lock()` in `DeferredTableGuard::lock()`.
        unsafe { nv_rs_deferred_irq_unlock(self.0) };
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) struct ReservedDeferredSlot(usize);

#[cfg(not(nv_rs_edu_guest))]
impl ReservedDeferredSlot {
    fn try_claim(pci: *mut c_void) -> Option<Self> {
        let mut guard = DeferredTableGuard::lock();
        let slots = guard.slots_mut();
        for (idx, slot) in slots.iter_mut().enumerate() {
            if slot.state == DEFERRED_SLOT_EMPTY {
                slot.clear();
                slot.state = DEFERRED_SLOT_RESERVED;
                slot.pci = pci;
                return Some(Self(idx));
            }
        }
        None
    }

    fn into_index(self) -> usize {
        let idx = self.0;
        core::mem::forget(self);
        idx
    }
}

/// Reserves a deferred-close + removed-PCI DMA-retention slot for `pci` before
/// entering `LockedGpuRegisters`. Because removed-PCI DMA retention stays pinned
/// in the same 32-slot pool (`DEFERRED_SLOT_DMA_PENDING`) until DMA drain retires,
/// admitting a cold IRQ owner automatically guarantees removed-PCI retention
/// capacity for that owner. If all 32 slots are occupied, runs one reclamation
/// pass OUTSIDE `LockedGpuRegisters` and `RmapiNodeLockGuard` before returning
/// `Err(-16)` (`-EBUSY`).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn reserve_deferred_close_slot(pci: *mut c_void) -> Result<ReservedDeferredSlot, i32> {
    if let Some(slot) = ReservedDeferredSlot::try_claim(pci) {
        return Ok(slot);
    }
    let _ = retry_all_deferred_cold_irq_closes();
    #[cfg(not(test))]
    let _ = crate::rmapi_node::retire_deferred_irq_removed_pcis();
    ReservedDeferredSlot::try_claim(pci).ok_or(-16)
}

/// Records a removed `pci` whose DMA unmap must stay deferred while a pending
/// deferred cold IRQ close still references `pci` (even when `gpu_registry`
/// already dropped `pci` or no `LiveEngine` was ever activated). Attaches
/// directly onto `pci`'s own pre-reserved deferred-close slot under the table
/// spinlock, invokes `retain_dma` outside the spinlock (at most once per `pci`),
/// and transitions `DMA_WAIT_RETAIN -> DMA_PENDING` if the close completed while
/// `retain_dma` was running (zero busy-spinning, zero premature DMA unmap).
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn defer_removed_pci_for_cold_irq(
    pci: *mut c_void,
    retain_dma: impl FnOnce(),
) -> bool {
    if pci.is_null() {
        return false;
    }
    let slot_idx = {
        let mut guard = DeferredTableGuard::lock();
        let slots = guard.slots_mut();
        if slots.iter().any(|s| s.pci == pci && s.has_dma_retention()) {
            return true;
        }
        let mut chosen = None;
        for (idx, slot) in slots.iter_mut().enumerate() {
            if slot.pci == pci && slot.is_pending_close() {
                slot.dma_retaining = true;
                chosen = Some(idx);
                break;
            }
        }
        chosen
    };
    let Some(idx) = slot_idx else {
        return false;
    };
    // Invoke `retain_dma` outside the spinlock (sleepable `nv_rs_pci_retain_removed_dma`).
    retain_dma();
    let mut need_reclaim = false;
    {
        let mut guard = DeferredTableGuard::lock();
        let slot = &mut guard.slots_mut()[idx];
        slot.dma_retaining = false;
        slot.dma_retained = true;
        if slot.state == DEFERRED_SLOT_DMA_WAIT_RETAIN {
            slot.state = DEFERRED_SLOT_DMA_PENDING;
            need_reclaim = true;
        }
    }
    if need_reclaim {
        crate::uvm_interface_ffi::queue_backing_reclaim();
    }
    true
}

/// Retires any removed `pci` previously deferred by [`defer_removed_pci_for_cold_irq`]
/// once all pending deferred cold IRQ closes for that `pci` have completed.
/// Keeps the slot occupied (`DEFERRED_SLOT_DMA_PENDING`) until `retire(pci)`
/// succeeds so cold IRQ admission cannot outrun removed-PCI DMA retention capacity.
/// Returns `true` if any retained removed `pci` still remains pending.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn retire_removed_pcis_for_closed_irqs(mut retire: impl FnMut(*mut c_void) -> bool) -> bool {
    let mut pending = false;
    for idx in 0..MAX_DEFERRED_COLD_IRQ_CLOSES {
        let target_pci = {
            let mut guard = DeferredTableGuard::lock();
            let slots = guard.slots_mut();
            let slot = slots[idx];
            match slot.state {
                DEFERRED_SLOT_DMA_PENDING => {
                    let pci = slot.pci;
                    if !pci.is_null()
                        && slots.iter().any(|other| other.pci == pci && other.is_pending_close())
                    {
                        pending = true;
                        None
                    } else {
                        slots[idx].state = DEFERRED_SLOT_DMA_RETIRING;
                        Some(pci)
                    }
                }
                DEFERRED_SLOT_DMA_WAIT_RETAIN | DEFERRED_SLOT_DMA_RETIRING => {
                    pending = true;
                    None
                }
                _ => {
                    if slot.dma_retaining || slot.dma_retained {
                        pending = true;
                    }
                    None
                }
            }
        };
        let Some(pci) = target_pci else {
            continue;
        };
        let done = if pci.is_null() { true } else { retire(pci) };
        let mut guard = DeferredTableGuard::lock();
        let slot = &mut guard.slots_mut()[idx];
        if done {
            slot.clear();
        } else {
            slot.state = DEFERRED_SLOT_DMA_PENDING;
            pending = true;
        }
    }
    pending
}

#[cfg(not(nv_rs_edu_guest))]
impl Drop for ReservedDeferredSlot {
    fn drop(&mut self) {
        release_reserved_deferred_slot(self.0);
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn release_reserved_deferred_slot(idx: usize) {
    let mut guard = DeferredTableGuard::lock();
    if let Some(slot) = guard.slots_mut().get_mut(idx)
        && slot.state == DEFERRED_SLOT_RESERVED
    {
        slot.clear();
    }
}

#[cfg(not(nv_rs_edu_guest))]
fn defer_failed_irq_close(pci: *mut c_void, raw: NonNull<c_void>, reserved_slot: usize) {
    // Every live `LinuxIrq` exclusively owns its `DEFERRED_SLOT_RESERVED` entry;
    // under the table spinlock, store into `reserved_slot` (or fall back to any
    // `DEFERRED_SLOT_EMPTY` entry if defensive checks ever diverge) so `raw` is
    // never leaked.
    {
        let mut guard = DeferredTableGuard::lock();
        let slots = guard.slots_mut();
        let target_idx = if slots
            .get(reserved_slot)
            .is_some_and(|s| s.state == DEFERRED_SLOT_RESERVED)
        {
            Some(reserved_slot)
        } else {
            debug_assert!(
                false,
                "reserved deferred cold IRQ slot {reserved_slot} was not in RESERVED state"
            );
            slots.iter().position(|s| s.state == DEFERRED_SLOT_EMPTY)
        };
        if let Some(idx) = target_idx {
            let slot = &mut slots[idx];
            slot.clear();
            slot.pci = pci;
            slot.raw = raw.as_ptr();
            slot.state = DEFERRED_SLOT_OWNED;
        }
    }
    crate::uvm_interface_ffi::queue_backing_reclaim();
}

#[cfg(not(nv_rs_edu_guest))]
fn retry_deferred_irq_closes_inner(filter_pci: Option<*mut c_void>) -> bool {
    let mut pending = false;
    for idx in 0..MAX_DEFERRED_COLD_IRQ_CLOSES {
        let claimed = {
            let mut guard = DeferredTableGuard::lock();
            let slot = &mut guard.slots_mut()[idx];
            match slot.state {
                DEFERRED_SLOT_OWNED if filter_pci.is_none_or(|t| t == slot.pci) => {
                    slot.state = DEFERRED_SLOT_CLOSING;
                    Some((slot.pci, slot.raw))
                }
                DEFERRED_SLOT_CLOSING if filter_pci.is_none_or(|t| t == slot.pci) => {
                    pending = true;
                    None
                }
                _ => None,
            }
        };
        let Some((slot_pci, raw_ptr)) = claimed else {
            continue;
        };
        let closed = match NonNull::new(raw_ptr) {
            Some(raw) => {
                // SAFETY: `DEFERRED_SLOT_CLOSING` grants exclusive ownership of `raw`,
                // which was stored from a valid `LinuxIrq` pointer on deferred drop.
                unsafe { LinuxIrq::close_raw(raw, slot_pci).is_ok() }
            }
            None => true,
        };
        let mut guard = DeferredTableGuard::lock();
        let slot = &mut guard.slots_mut()[idx];
        if closed {
            slot.raw = ptr::null_mut();
            if slot.dma_retaining {
                slot.state = DEFERRED_SLOT_DMA_WAIT_RETAIN;
            } else if slot.dma_retained {
                slot.state = DEFERRED_SLOT_DMA_PENDING;
            } else {
                slot.clear();
            }
        } else {
            slot.state = DEFERRED_SLOT_OWNED;
            pending = true;
        }
    }
    pending
}

/// Retries closing all retained `LinuxIrq` registrations whose earlier drop failed masking.
/// Must be called without holding `LockedGpuRegisters` or `RmapiNodeLockGuard`.
/// Returns `true` if any deferred IRQ close remains unclosed.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn retry_all_deferred_cold_irq_closes() -> bool {
    retry_deferred_irq_closes_inner(None)
}

/// Retries closing any retained `LinuxIrq` registration for `pci`, returning `Err(-16)`
/// (`-EBUSY`) while an unclosed registration still owns vectors/handlers on `pci`.
/// Must be called without holding `LockedGpuRegisters` or `RmapiNodeLockGuard`.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn retry_deferred_cold_irq_closes_for_pci(pci: *mut c_void) -> Result<(), i32> {
    if pci.is_null() {
        return Ok(());
    }
    if retry_deferred_irq_closes_inner(Some(pci)) {
        Err(-16)
    } else {
        Ok(())
    }
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn has_deferred_cold_irq_closes_for_pci(pci: *mut c_void) -> bool {
    if pci.is_null() {
        return false;
    }
    let mut guard = DeferredTableGuard::lock();
    guard
        .slots_mut()
        .iter()
        .any(|slot| slot.pci == pci && slot.is_pending_close())
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
pub(crate) unsafe fn alloc_and_arm_flaky_test_irq(
    fail_flag: &core::sync::atomic::AtomicBool,
) -> *mut c_void {
    use core::sync::atomic::AtomicBool;
    unsafe extern "C" fn flaky_mask(ctx: *mut c_void) -> i32 {
        // SAFETY: `ctx` points to the caller's `AtomicBool` fail flag.
        let fail = unsafe { &*ctx.cast::<AtomicBool>() };
        if fail.load(Ordering::Acquire) {
            -5
        } else {
            0
        }
    }
    unsafe extern "C" fn ok_unmask(_ctx: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn ok_top(_ctx: *mut c_void, _vec: u32) -> u32 {
        NONE
    }
    unsafe extern "C" fn ok_thread(_ctx: *mut c_void, _vec: u32) {}
    static FLAKY_OPS: IrqCallbacks = IrqCallbacks {
        mask: flaky_mask,
        unmask: ok_unmask,
        top: ok_top,
        thread: ok_thread,
    };
    // SAFETY: host test IRQ slot simulator in `tests/kernel-unit/ffi.c`.
    let owner = unsafe { nv_rs_test_irq_alloc() };
    assert!(!owner.is_null());
    assert_eq!(
        // SAFETY: `owner` is freshly allocated and `fail_flag` outlives the IRQ owner.
        unsafe {
            nv_rs_irq_bind(
                owner,
                &FLAKY_OPS,
                (fail_flag as *const AtomicBool).cast_mut().cast::<c_void>(),
            )
        },
        0
    );
    // SAFETY: `owner` is bound above.
    assert_eq!(unsafe { nv_rs_irq_arm(owner) }, 0);
    owner
}

#[cfg(all(test, not(nv_rs_edu_guest)))]
mod deferred_slot_tests {
    use super::*;

    #[test]
    fn reserved_deferred_close_slot_prevents_table_overflow_and_preserves_unclosed_owner() {
        let _lock = crate::rmapi_node::lock_test_engine_pool();
        assert!(!retry_all_deferred_cold_irq_closes());
        let fake_pci = 0x5555_0000usize as *mut c_void;
        let other_pci = 0x6666_0000usize as *mut c_void;
        let mut guards = [const { None }; MAX_DEFERRED_COLD_IRQ_CLOSES];
        for slot in guards.iter_mut() {
            *slot = Some(
                reserve_deferred_close_slot(fake_pci)
                    .expect("all 32 deferred slots must be reservable"),
            );
        }
        // Table is full: a 33rd registration must be refused BEFORE creating a C IRQ owner!
        assert!(reserve_deferred_close_slot(other_pci).is_err());
        // Live reserved slots are NOT pending failed closes.
        assert!(!has_deferred_cold_irq_closes_for_pci(fake_pci));
        assert!(!has_deferred_cold_irq_closes_for_pci(other_pci));
        assert!(!retry_all_deferred_cold_irq_closes());

        // Drop all reservation guards: every slot returns cleanly to DEFERRED_SLOT_EMPTY.
        for slot in guards.iter_mut() {
            *slot = None;
        }
        // Verify pre-reserved handoff succeeds even when the other 31 slots are occupied.
        let mut others = [const { None }; MAX_DEFERRED_COLD_IRQ_CLOSES - 1];
        for slot in others.iter_mut() {
            *slot = Some(reserve_deferred_close_slot(other_pci).expect("reserve other slot"));
        }
        let target_slot = reserve_deferred_close_slot(fake_pci).expect("reserve 32nd slot");
        assert!(reserve_deferred_close_slot(other_pci).is_err());
        let raw = NonNull::new(0xdead_beefusize as *mut c_void).unwrap();
        let idx = target_slot.into_index();

        // While a slot is actively closing for fake_pci, the same-PCI fence
        // stays active while an unrelated PCI device is never blocked.
        {
            let mut table = DeferredTableGuard::lock();
            let slots = table.slots_mut();
            assert_eq!(slots[idx].state, DEFERRED_SLOT_RESERVED);
            slots[idx].state = DEFERRED_SLOT_CLOSING;
        }
        assert!(has_deferred_cold_irq_closes_for_pci(fake_pci));
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(fake_pci), Err(-16));
        assert!(!has_deferred_cold_irq_closes_for_pci(other_pci));
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(other_pci), Ok(()));
        assert!(retry_all_deferred_cold_irq_closes());

        // Restore RESERVED and exercise the normal defer_failed_irq_close handoff.
        {
            let mut table = DeferredTableGuard::lock();
            table.slots_mut()[idx].state = DEFERRED_SLOT_RESERVED;
        }
        defer_failed_irq_close(fake_pci, raw, idx);
        assert!(has_deferred_cold_irq_closes_for_pci(fake_pci));
        assert!(!has_deferred_cold_irq_closes_for_pci(other_pci));

        // Clean up the synthetic slot directly without invoking C close on the fake pointer.
        {
            let mut table = DeferredTableGuard::lock();
            table.slots_mut()[idx].clear();
        }
        for slot in others.iter_mut() {
            *slot = None;
        }
        assert!(!has_deferred_cold_irq_closes_for_pci(fake_pci));
    }

    #[test]
    fn deferred_close_slot_retries_flaky_irq_owner_until_close_succeeds() {
        use core::sync::atomic::AtomicBool;
        extern "C" fn noop_retire(_owner: *mut c_void) {}

        let _lock = crate::rmapi_node::lock_test_engine_pool();
        let fake_pci = 0x5555_1234usize as *mut c_void;
        let fail_flag = AtomicBool::new(false);
        // SAFETY: `fail_flag` outlives the allocated test IRQ owner closed below.
        let raw = unsafe { alloc_and_arm_flaky_test_irq(&fail_flag) };
        fail_flag.store(true, Ordering::Release);
        let slot = reserve_deferred_close_slot(fake_pci).expect("reserve deferred slot");
        // Initial close fails with `-5`; hand off to the reserved deferred close slot.
        // SAFETY: `raw` is a live test IRQ slot.
        assert_eq!(unsafe { nv_rs_irq_close_notify(raw, noop_retire) }, -5);
        defer_failed_irq_close(fake_pci, NonNull::new(raw).unwrap(), slot.into_index());
        assert!(has_deferred_cold_irq_closes_for_pci(fake_pci));
        // Retry while mask still fails: stays retained and returns `-EBUSY` (`-16`).
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(fake_pci), Err(-16));
        assert!(has_deferred_cold_irq_closes_for_pci(fake_pci));
        // Clear failure: retry closes the owner cleanly and vacates the slot.
        fail_flag.store(false, Ordering::Release);
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(fake_pci), Ok(()));
        assert!(!has_deferred_cold_irq_closes_for_pci(fake_pci));
    }

    #[test]
    fn deferred_cold_irq_table_full_rejects_without_leak_or_permanent_lockout() {
        use core::sync::atomic::AtomicBool;

        let _lock = crate::rmapi_node::lock_test_engine_pool();
        assert!(!retry_all_deferred_cold_irq_closes());
        let pci_a = 0x5555_2000usize as *mut c_void;
        let pci_b = 0x5555_3000usize as *mut c_void;
        let fail_flag = AtomicBool::new(false);

        // Fill all 32 deferred slots by dropping 32 live `LinuxIrq` owners while mask fails.
        let mut live = [const { None }; MAX_DEFERRED_COLD_IRQ_CLOSES];
        for entry in live.iter_mut() {
            // SAFETY: `fail_flag` outlives all 32 test IRQ owners drained below.
            let raw = unsafe { alloc_and_arm_flaky_test_irq(&fail_flag) };
            // SAFETY: `raw` is a live test IRQ slot.
            *entry = Some(unsafe { LinuxIrq::try_from_test_raw(pci_a, raw) }.expect("slot free"));
        }
        fail_flag.store(true, Ordering::Release);
        for entry in live.iter_mut() {
            drop(entry.take());
        }
        assert!(has_deferred_cold_irq_closes_for_pci(pci_a));
        assert!(!has_deferred_cold_irq_closes_for_pci(pci_b));

        // Verify `defer_removed_pci_for_cold_irq` retains `pci_a` even without a
        // `gpu_registry` entry or `LiveEngine`, deduplicates repeated calls, and
        // waits to retire `pci_a` until its deferred cold IRQ closes finish.
        let mut retain_calls = 0u32;
        assert!(defer_removed_pci_for_cold_irq(pci_a, || retain_calls += 1));
        assert!(defer_removed_pci_for_cold_irq(pci_a, || retain_calls += 1));
        assert!(!defer_removed_pci_for_cold_irq(pci_b, || retain_calls += 1));
        assert_eq!(retain_calls, 1);
        let mut retired_pci = ptr::null_mut();
        assert!(retire_removed_pcis_for_closed_irqs(|p| {
            retired_pci = p;
            true
        }));
        assert!(retired_pci.is_null());

        // All 32 slots are occupied by unclosed owners on `pci_a`: lock-free
        // `try_claim` (used inside `LockedGpuRegisters`) and `reserve_deferred_close_slot`
        // both return `-EBUSY` (`-16`) before ownership transfer, and `pci_b` is NOT
        // falsely marked as having pending closes on itself.
        let extra_fail = AtomicBool::new(false);
        // SAFETY: `extra_fail` outlives `extra_raw`.
        let extra_raw = unsafe { alloc_and_arm_flaky_test_irq(&extra_fail) };
        assert_eq!(
            // SAFETY: `extra_raw` is a live test IRQ slot; failure leaves ownership with caller.
            unsafe { LinuxIrq::try_from_test_raw(pci_b, extra_raw) }.err(),
            Some(-16)
        );
        assert_eq!(reserve_deferred_close_slot(pci_b).err(), Some(-16));
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(pci_b), Ok(()));

        // Once hardware recovers, lock-free `try_claim` (inside `LockedGpuRegisters`)
        // must NOT reclaim slots under lock; `reserve_deferred_close_slot` (outside
        // `LockedGpuRegisters`) reclaims recovered slots and succeeds cleanly!
        fail_flag.store(false, Ordering::Release);
        assert!(ReservedDeferredSlot::try_claim(pci_b).is_none());
        assert!(has_deferred_cold_irq_closes_for_pci(pci_a));
        let reclaimed_slot = reserve_deferred_close_slot(pci_b)
            .expect("outside-lock reserve_deferred_close_slot must reclaim recovered slots");
        assert!(!has_deferred_cold_irq_closes_for_pci(pci_a));
        // Now that `pci_a`'s deferred cold IRQ closes finished, `retire_removed_pcis_for_closed_irqs`
        // retires `pci_a` exactly once.
        assert!(!retire_removed_pcis_for_closed_irqs(|p| {
            retired_pci = p;
            true
        }));
        assert_eq!(retired_pci, pci_a);
        drop(reclaimed_slot);
        // SAFETY: `extra_raw` is still owned by the test until accepted here.
        let extra = unsafe { LinuxIrq::try_from_test_raw(pci_b, extra_raw) }
            .expect("slot is now free after outside-lock reclaim");
        drop(extra);
        assert!(!retry_all_deferred_cold_irq_closes());
        // Verify no dangling test IRQ handle remained unclosed.
        // SAFETY: `fail_flag` outlives `probe`, which is freed on the next line.
        let probe = unsafe { alloc_and_arm_flaky_test_irq(&fail_flag) };
        // SAFETY: `probe` was allocated by `alloc_and_arm_flaky_test_irq`.
        unsafe { nv_rs_test_irq_free_raw(probe) };
    }

    #[test]
    fn removed_pci_retention_capacity_is_reserved_and_never_unmaps_before_close() {
        use core::sync::atomic::AtomicBool;

        let _lock = crate::rmapi_node::lock_test_engine_pool();
        assert!(!retry_all_deferred_cold_irq_closes());
        assert!(!retire_removed_pcis_for_closed_irqs(|_| true));

        let pci_of = |i: usize| (0x6666_0000usize + (i + 1) * 0x100) as *mut c_void;
        let fail_others = AtomicBool::new(false);
        let fail_last = AtomicBool::new(false);

        // Admit 31 PCIs whose deferred closes will finish while DMA drain fails,
        // plus a 32nd PCI (`pci_31`) whose deferred close stays pending.
        let mut live_others = [const { None }; MAX_DEFERRED_COLD_IRQ_CLOSES - 1];
        for (i, entry) in live_others.iter_mut().enumerate() {
            // SAFETY: `fail_others` outlives all 31 test IRQ owners closed below.
            let raw = unsafe { alloc_and_arm_flaky_test_irq(&fail_others) };
            // SAFETY: `raw` is a live test IRQ slot.
            let irq = unsafe { LinuxIrq::try_from_test_raw(pci_of(i), raw) }
                .expect("slot free for removed PCI");
            *entry = Some(irq);
        }
        // SAFETY: `fail_last` outlives `last_raw` closed below.
        let last_raw = unsafe { alloc_and_arm_flaky_test_irq(&fail_last) };
        let pci_last = pci_of(MAX_DEFERRED_COLD_IRQ_CLOSES - 1);
        // SAFETY: `last_raw` is a live test IRQ slot.
        let live_last = unsafe { LinuxIrq::try_from_test_raw(pci_last, last_raw) }
            .expect("32nd slot free");

        // Fail masks and drop all 32 owners so every slot holds a pending close.
        fail_others.store(true, Ordering::Release);
        fail_last.store(true, Ordering::Release);
        for entry in live_others.iter_mut() {
            drop(entry.take());
        }
        drop(live_last);

        // Remove the first 31 PCIs while their closes are pending, then let their
        // IRQ closes complete while their DMA drains keep failing -> 31 slots stay
        // occupied in `DEFERRED_SLOT_DMA_PENDING`.
        let mut retain_count = 0u32;
        for i in 0..(MAX_DEFERRED_COLD_IRQ_CLOSES - 1) {
            assert!(defer_removed_pci_for_cold_irq(pci_of(i), || {
                retain_count += 1;
            }));
        }
        assert_eq!(retain_count, (MAX_DEFERRED_COLD_IRQ_CLOSES - 1) as u32);
        fail_others.store(false, Ordering::Release);
        assert!(retry_all_deferred_cold_irq_closes());
        assert!(retire_removed_pcis_for_closed_irqs(|_| false));
        for i in 0..(MAX_DEFERRED_COLD_IRQ_CLOSES - 1) {
            assert!(!has_deferred_cold_irq_closes_for_pci(pci_of(i)));
        }
        assert!(has_deferred_cold_irq_closes_for_pci(pci_last));

        // Remove the 32nd PCI (`pci_last`) while all 31 other entries are stuck in
        // `DMA_PENDING` and `pci_last`'s close is still pending: its own pre-reserved
        // slot retains DMA in-place, never returns `false`, and never retires early.
        let mut last_retained = 0u32;
        assert!(defer_removed_pci_for_cold_irq(pci_last, || {
            last_retained += 1;
        }));
        assert_eq!(last_retained, 1);
        let mut last_retired = false;
        assert!(retire_removed_pcis_for_closed_irqs(|p| {
            if p == pci_last {
                last_retired = true;
            }
            false
        }));
        assert!(!last_retired);

        // Now close `pci_last`'s IRQ while DMA drain still fails -> all 32 slots are
        // occupied by retained removed PCIs (`DEFERRED_SLOT_DMA_PENDING`).
        fail_last.store(false, Ordering::Release);
        assert_eq!(retry_deferred_cold_irq_closes_for_pci(pci_last), Ok(()));
        assert!(!has_deferred_cold_irq_closes_for_pci(pci_last));

        // With all 32 retained entries full, admitting a 33rd cold IRQ owner MUST
        // fail with `-EBUSY` (`-16`) rather than admitting an unretainable owner.
        let pci_extra = pci_of(MAX_DEFERRED_COLD_IRQ_CLOSES);
        assert_eq!(reserve_deferred_close_slot(pci_extra).err(), Some(-16));
        assert!(ReservedDeferredSlot::try_claim(pci_extra).is_none());

        // Once DMA drains recover, all 32 retained PCIs (including `pci_last`)
        // retire cleanly and vacate their slots for new registrations.
        let mut retired_total = 0u32;
        assert!(!retire_removed_pcis_for_closed_irqs(|p| {
            retired_total += 1;
            if p == pci_last {
                last_retired = true;
            }
            true
        }));
        assert_eq!(retired_total, MAX_DEFERRED_COLD_IRQ_CLOSES as u32);
        assert!(last_retired);
        let reclaimed = reserve_deferred_close_slot(pci_extra)
            .expect("slot must be available after all 32 retained PCIs retire");
        drop(reclaimed);
    }

    #[cfg(not(nv_rs_edu_guest))]
    #[test]
    fn close_finishing_during_in_flight_retain_dma_hands_off_without_spinning() {
        use core::sync::atomic::AtomicBool;

        let _lock = crate::rmapi_node::lock_test_engine_pool();
        assert!(!retry_all_deferred_cold_irq_closes());
        assert!(!retire_removed_pcis_for_closed_irqs(|_| true));

        let pci = 0x7777_1000usize as *mut c_void;
        let fail_mask = AtomicBool::new(false);
        // SAFETY: `fail_mask` outlives the IRQ owner drained below.
        let raw = unsafe { alloc_and_arm_flaky_test_irq(&fail_mask) };
        fail_mask.store(true, Ordering::Release);
        // SAFETY: `raw` is a live test IRQ slot.
        let irq = unsafe { LinuxIrq::try_from_test_raw(pci, raw) }.expect("slot available");
        drop(irq);
        assert!(has_deferred_cold_irq_closes_for_pci(pci));

        // Simulate IRQ close completing concurrently while `retain_dma` is in flight:
        // the close moves the slot to `DMA_WAIT_RETAIN` (without spinning or retiring early),
        // and when `retain_dma` returns the slot transitions cleanly to `DMA_PENDING`.
        let mut retired_during_retain = false;
        assert!(defer_removed_pci_for_cold_irq(pci, || {
            fail_mask.store(false, Ordering::Release);
            assert_eq!(retry_deferred_cold_irq_closes_for_pci(pci), Ok(()));
            assert!(!has_deferred_cold_irq_closes_for_pci(pci));
            assert!(retire_removed_pcis_for_closed_irqs(|_| {
                retired_during_retain = true;
                true
            }));
        }));
        assert!(!retired_during_retain);

        let mut retired_pci = ptr::null_mut();
        assert!(!retire_removed_pcis_for_closed_irqs(|p| {
            retired_pci = p;
            true
        }));
        assert_eq!(retired_pci, pci);
    }
}
