//! Linux CPU-owned raw PROM snapshots. Never automatically published as VBIOS.
use crate::gpu::GpuLease;
use core::{ffi::c_void, ptr::NonNull};
use nv_rs_core::gpu::{rom::PromSelection, RuntimeVariant};
use nv_rs_core::gpu::{
    rom_bit, rom_dcb_factory, rom_descriptors, rom_patch, rom_transform, rom_validate,
};
unsafe extern "C" {
    fn nv_rs_rom_buffer_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_rom_buffer_free(buffer: *mut c_void);
}

/// Common ownership required by the source constructor and FW-copy pipeline.
///
/// # Safety
/// Storage must remain uniquely owned and valid through every borrowed slice;
/// its owning GPU/module lifetime must be retained until storage destruction.
/// Implementors expose no raw allocation ownership or mutable aliases.
pub unsafe trait OwnedCandidate {
    fn clone_lifetime(&self) -> Result<GpuLease, i32>;
    fn bytes(&self) -> Result<&[u8], i32>;
    fn with_tail_candidate<T>(
        &mut self,
        apply: impl FnOnce(&mut [u8], &mut usize) -> T,
    ) -> Result<T, i32>;
}

pub struct PromSnapshot {
    owner: GpuLease,
    buffer: NonNull<u8>,
    bytes: usize,
    capacity: usize,
    source: PromSelection,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ImageError {
    Unavailable(i32),
    Validation(rom_validate::SafetyError),
    Descriptors(rom_descriptors::Error),
    Transform(rom_transform::Error),
    Factory(nv_rs_abi::NvStatus),
}
struct ClampLength<'a> {
    target: &'a mut usize,
    value: usize,
    capacity: usize,
}
impl Drop for ClampLength<'_> {
    fn drop(&mut self) {
        *self.target = self.value.min(self.capacity);
    }
}

impl PromSnapshot {
    pub(super) fn clone_lifetime(&self) -> Result<GpuLease, i32> {
        self.owner.try_clone()
    }
    /// Mutable temporary backing remains owned until the selected tail returns.
    pub(super) fn with_tail_candidate<T>(
        &mut self,
        apply: impl FnOnce(&mut [u8], &mut usize) -> T,
    ) -> Result<T, i32> {
        self.owner.identity()?;
        let capacity = self.capacity;
        let backing =
            // SAFETY: `self.buffer` is an exclusively owned initialized ROM allocation of
            // `capacity` bytes valid for the lifetime of `&mut self`.
            unsafe { core::slice::from_raw_parts_mut(self.buffer.as_ptr(), capacity) };
        let mut len = ClampLength {
            value: self.bytes,
            target: &mut self.bytes,
            capacity,
        };
        Ok(apply(backing, &mut len.value))
    }
    /// Capture a raw prefix after the real factory has selected PROM acquisition.
    ///
    /// # Safety
    /// Caller must hold actual resolved PF-monolithic factory policy for this
    /// owning GPU, establish PROM access eligibility and choose this source at
    /// the original constructor stage. Boot identity alone cannot prove that.
    /// Caller must execute in sleepable context without holding spinlocks, RCU
    /// read locks, or this GPU's operation mutex (which `lock_register_io` acquires).
    /// The module execution-context contract of GpuLease applies through Drop.
    /// This does not perform VBIOS signature/checksum validation, normalization,
    /// source priority, or establish GPU readiness.
    pub unsafe fn capture_selected_prom(
        owner: &GpuLease,
        runtime: RuntimeVariant,
        bytes: usize,
    ) -> Result<Self, i32> {
        // SAFETY: `nv_rs_rom_buffer_alloc(bytes)` returns `bytes` initialized bytes or null
        // (checked via `NonNull::new`), `snapshot` owns `buffer` immediately so any error drops
        // it, caller upholds `capture_selected_prom`'s factory and sleepable/non-recursive
        // locking preconditions for `lock_register_io()`, and `registers` drops before return.
        unsafe {
            let (architecture, implementation) = owner.identity()?;
            let source =
                PromSelection::select(architecture, implementation, runtime).map_err(|_| -95)?;
            source
                .validate_length(bytes)
                .map_err(|status| if status.0 == 0x57 { -61 } else { -95 })?;
            let owner = owner.try_clone()?;
            let buffer = NonNull::new(nv_rs_rom_buffer_alloc(bytes).cast::<u8>()).ok_or(-12)?;
            // The unpublished snapshot owns allocation immediately: any subsequent
            // failure drops it and retains no partial bytes outside this function.
            let snapshot = Self {
                owner,
                buffer,
                bytes,
                capacity: bytes,
                source,
            };
            {
                let mut registers = snapshot.owner.lock_register_io()?;
                let destination = core::slice::from_raw_parts_mut(snapshot.buffer.as_ptr(), bytes);
                source
                    .capture(&mut registers, destination)
                    .map_err(|_| -5)?;
                // Check for removal before publication, while still holding the
                // operation mutex that removal drains before dropping PCI storage.
                snapshot.owner.identity()?;
            }
            Ok(snapshot)
        }
    }
    /// Historical immutable data, with availability checked at this call.
    /// Removal may begin after this check; storage remains owned by self.
    pub fn bytes(&self) -> Result<&[u8], i32> {
        self.owner.identity()?;
        // SAFETY: `self.buffer` is an owned initialized ROM allocation of `self.capacity` bytes,
        // every length mutation (`with_tail_candidate`, `transform_candidate`, `normalize_prefix`)
        // clamps `self.bytes` to `self.capacity` (via `ClampLength` on Drop/unwind or `.min()`),
        // and no mutable borrow exists while `&self` is held.
        Ok(unsafe { core::slice::from_raw_parts(self.buffer.as_ptr(), self.bytes) })
    }
    pub const fn source(&self) -> PromSelection {
        self.source
    }
    /// Run the original source-specific validator over owned CPU bytes.
    /// Its success does not select this source or complete the constructor.
    pub fn validate_image(
        &self,
        packed_pci: u32,
        source_flags: u32,
        platform_92b: bool,
        diagnostics: [u8; 88],
    ) -> Result<rom_validate::Validation, ImageError> {
        let bytes = self.bytes().map_err(ImageError::Unavailable)?;
        rom_validate::validate(bytes, packed_pci, source_flags, platform_92b, diagnostics)
            .map_err(ImageError::Validation)
    }
    /// Exact CPU prefix-strip stage. Preserve the original mutation and length
    /// change even when the final signature is rejected. No source publication.
    pub fn normalize_prefix(&mut self) -> Result<rom_descriptors::Normalized, ImageError> {
        self.owner.identity().map_err(ImageError::Unavailable)?;
        // SAFETY: `&mut self` grants exclusive access to the owned initialized ROM allocation
        // of `self.capacity` bytes at `self.buffer`, and every length mutation enforces
        // `self.bytes <= self.capacity` (via `ClampLength` on Drop/unwind or `.min()`).
        let bytes = unsafe { core::slice::from_raw_parts_mut(self.buffer.as_ptr(), self.bytes) };
        let result = rom_descriptors::normalize_prefix(bytes).map_err(ImageError::Validation)?;
        self.bytes = result.bytes.min(self.capacity);
        Ok(result)
    }
    /// Caller establishes actual GV100 CPU descriptor-path selection as
    /// documented by parse_owned_gv100. Success remains constructor metadata,
    /// not a ready or winning-source token.
    pub fn descriptors<const N: usize>(
        &self,
    ) -> Result<rom_descriptors::Descriptors<N>, ImageError> {
        rom_descriptors::parse_owned_gv100(self.bytes().map_err(ImageError::Unavailable)?)
            .map_err(ImageError::Descriptors)
    }
    /// BIT offset state belongs to the original image owner; retain the exact
    /// preexisting-offset input. Discovery success is not source publication.
    pub fn locate_bit(&self, existing: u32) -> Result<rom_bit::BitLocation, ImageError> {
        rom_bit::locate(self.bytes().map_err(ImageError::Unavailable)?, existing)
            .map_err(ImageError::Validation)
    }
    pub fn check_bit_versions(
        &self,
        offset: u32,
        read_disabled: bool,
    ) -> Result<nv_rs_abi::NvStatus, ImageError> {
        Ok(rom_bit::check_versions(
            self.bytes().map_err(ImageError::Unavailable)?,
            offset,
            read_disabled,
        ))
    }
    /// CPU replacement gate only. Actual owning metadata and selected DCB
    /// offset services are mandatory; no source/factory or readiness promotion.
    pub fn verify_replacement<S: rom_patch::OffsetLookup>(
        &self,
        packed_pci: u32,
        platform_92b: bool,
        dcb_12d: bool,
        state: &mut rom_patch::State,
        lookup: &mut S,
    ) -> Result<nv_rs_abi::NvStatus, ImageError> {
        rom_patch::verify_replacement(
            self.bytes().map_err(ImageError::Unavailable)?,
            packed_pci,
            platform_92b,
            dcb_12d,
            state,
            lookup,
        )
        .map_err(ImageError::Validation)
    }
    /// Apply the recovered byte transformation while retaining allocation and
    /// metadata even on staged error. No source or readiness promotion.
    ///
    /// # Safety
    /// Registers must implement the actual selected direct/indirect route for
    /// this GPU and hold its operation/access policy lock and lifetime guard
    /// throughout. The original source/factory transformation prerequisites
    /// must be established; a caller-supplied default register source is invalid.
    pub unsafe fn transform_candidate<R: rom_transform::Registers>(
        &mut self,
        bit_offset: u32,
        registers: &mut R,
    ) -> Result<nv_rs_abi::NvStatus, ImageError> {
        // SAFETY: `&mut self` grants exclusive access to the owned initialized ROM allocation
        // of `self.capacity` bytes at `self.buffer`; caller upholds `transform_candidate`'s
        // register-route and lock contract.
        unsafe {
            self.owner.identity().map_err(ImageError::Unavailable)?;
            let capacity = self.capacity;
            let data = core::slice::from_raw_parts_mut(self.buffer.as_ptr(), capacity);
            let mut len = ClampLength {
                value: self.bytes,
                target: &mut self.bytes,
                capacity,
            };
            rom_transform::transform(data, &mut len.value, bit_offset, registers)
                .map_err(ImageError::Transform)
        }
    }
    /// Complete recovered GV100 PF DCB selection, without caller-chosen routes.
    ///
    /// # Safety
    /// Runtime must be the actual owning factory's resolved mode; the metadata
    /// state must belong to this GPU's actual primary VBIOS/DCB objects. Stored
    /// boot identity alone does not establish their existence or source priority.
    pub unsafe fn verify_selected_dcb(
        &self,
        runtime: RuntimeVariant,
        packed_pci: u32,
        platform_92b: bool,
        state: &mut rom_patch::State,
    ) -> Result<nv_rs_abi::NvStatus, ImageError> {
        let (architecture, implementation) =
            self.owner.identity().map_err(ImageError::Unavailable)?;
        let factory =
            rom_dcb_factory::Gv100PfFactory::select(architecture, implementation, runtime)
                .map_err(ImageError::Factory)?;
        factory
            .verify_replacement(
                self.bytes().map_err(ImageError::Unavailable)?,
                packed_pci,
                platform_92b,
                state,
            )
            .map_err(ImageError::Validation)
    }
}
unsafe impl OwnedCandidate for PromSnapshot {
    fn clone_lifetime(&self) -> Result<GpuLease, i32> {
        self.clone_lifetime()
    }
    fn bytes(&self) -> Result<&[u8], i32> {
        self.bytes()
    }
    fn with_tail_candidate<T>(
        &mut self,
        apply: impl FnOnce(&mut [u8], &mut usize) -> T,
    ) -> Result<T, i32> {
        self.with_tail_candidate(apply)
    }
}
impl Drop for PromSnapshot {
    fn drop(&mut self) {
        // SAFETY: `self.buffer` was allocated by `nv_rs_rom_buffer_alloc`, is owned exclusively
        // by `self`, and `Drop` runs at most once while `self.owner` still pins the module.
        unsafe { nv_rs_rom_buffer_free(self.buffer.as_ptr().cast()) }
        // owner drops afterwards, keeping module and GPU storage alive through
        // the allocation destructor. No PCI/ROM mapping escapes the snapshot.
    }
}
