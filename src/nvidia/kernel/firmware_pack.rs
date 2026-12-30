//! Owner of the packed firmware container loaded through the Linux firmware
//! loader. The container replaces the read-only data the original driver
//! carries: tools/extract_gv100_firmware.py copies the stored descriptor bytes
//! out of the user's own 580.178.04 driver. Loading proves only that the file
//! is present and well formed; the payloads remain packed and untrusted.
use core::{ffi::c_void, ptr::NonNull};
use nv_rs_core::gpu::firmware_pack::{self, Pack};

/// Path below the firmware search directories, NUL terminated.
const GV100: &[u8] = b"nvidia-rs/580.178.04/gv100.fw\0";
const GM20X: &[u8] = b"nvidia-rs/580.178.04/gm20x.fw\0";
const GP100: &[u8] = b"nvidia-rs/580.178.04/gp100.fw\0";
const GP10X: &[u8] = b"nvidia-rs/580.178.04/gp10x.fw\0";
const GP104_RUNTIME: &[u8] = b"nvidia-rs/580.178.04/gp104-runtime.fw\0";

unsafe extern "C" {
    fn nv_rs_firmware_request(
        pci: *mut c_void,
        name: *const u8,
        data: *mut *const u8,
        size: *mut usize,
        handle: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_firmware_release(handle: *mut c_void);
}

/// A file held by the Linux firmware loader until `nv_rs_firmware_release(handle)`.
pub(crate) struct Requested {
    pub handle: NonNull<c_void>,
    pub data: NonNull<u8>,
    pub size: usize,
}

/// Owner of one [`Requested`] file.
pub(crate) struct FirmwareFile(Requested);

impl FirmwareFile {
    /// # Safety
    /// Same requirements as [`request_cstr`].
    pub(crate) unsafe fn request(pci: *mut c_void, name: *const u8) -> Result<Self, RequestError> {
        // SAFETY: the caller's contract.
        unsafe { request_cstr(pci, name) }.map(Self)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the loader keeps the buffer alive and unchanged until the release in `drop`.
        unsafe { core::slice::from_raw_parts(self.0.data.as_ptr(), self.0.size) }
    }
}

impl Drop for FirmwareFile {
    fn drop(&mut self) {
        // SAFETY: the handle came from `request_cstr`, and this is its only owner.
        unsafe { nv_rs_firmware_release(self.0.handle.as_ptr()) };
    }
}

/// A failed request holds nothing; any returned handle was released.
pub(crate) use nv_rs_core::gpu::gsp_image::FirmwareRequestError as RequestError;

/// `nv_rs_firmware_request` for the NUL-terminated `name`.
/// # Safety
/// `pci` is the live adapter token of the calling owner, `name` points to a NUL-terminated
/// string, and the caller is in sleepable process context without spinlocks held.
#[inline(never)]
pub(crate) unsafe fn request_cstr(
    pci: *mut c_void,
    name: *const u8,
) -> Result<Requested, RequestError> {
    let mut data = core::ptr::null();
    let mut size = 0usize;
    let mut handle = core::ptr::null_mut();
    // SAFETY: Caller upholds `request_cstr` preconditions (`pci` live, `name` NUL-terminated,
    // sleepable context); `data`, `size`, and `handle` are valid stack out-pointers.
    let error = unsafe { nv_rs_firmware_request(pci, name, &mut data, &mut size, &mut handle) };
    if let (0, Some(handle), Some(data)) =
        (error, NonNull::new(handle), NonNull::new(data.cast_mut()))
    {
        return Ok(Requested { handle, data, size });
    }
    // Whatever the loader handed back on a failure is released, also with an
    // errno (the C loader sets no handle then; the GA10x path always did this).
    if !handle.is_null() {
        // SAFETY: `handle` is non-null and was just returned by `nv_rs_firmware_request`.
        unsafe { nv_rs_firmware_release(handle) };
    }
    Err(if error != 0 {
        RequestError::Loader(error)
    } else {
        RequestError::NoData
    })
}

/// [`request_cstr`] for a path given without its NUL (a driver profile's firmware name):
/// empty or 96 bytes and longer is `Loader(-EINVAL)`. The path is terminated in a stack buffer with
/// volatile stores, which keep the copy from becoming a `memcpy` call.
/// # Safety
/// Same requirements as [`request_cstr`].
#[inline(never)]
pub(crate) unsafe fn request_bytes(
    pci: *mut c_void,
    raw: &[u8],
) -> Result<Requested, RequestError> {
    if raw.is_empty() || raw.len() >= 96 {
        return Err(RequestError::Loader(-22));
    }
    let mut buf = core::mem::MaybeUninit::<[u8; 96]>::uninit();
    let dst = buf.as_mut_ptr().cast::<u8>();
    for (i, &b) in raw.iter().enumerate() {
        // SAFETY: `raw.len() < 96`, so `i < 95` is strictly within the 96-byte `buf` stack slot.
        unsafe { core::ptr::write_volatile(dst.add(i), b) };
    }
    // SAFETY: `raw.len() < 96`, so `dst.add(raw.len())` is within `buf` and NUL-terminates it.
    unsafe { core::ptr::write_volatile(dst.add(raw.len()), 0) };
    // SAFETY: `buf[..=raw.len()]` is now initialized and NUL-terminated; caller upholds `pci`
    // and sleepable-context preconditions.
    unsafe { request_cstr(pci, dst.cast_const()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The Linux firmware loader's errno; -2 when the file is not installed.
    Request(i32),
    Format(firmware_pack::Error),
}

impl Error {
    /// The errno of the request, -22 for a file that is no container.
    pub(crate) fn errno(self) -> i32 {
        match self {
            Self::Request(error) => error,
            Self::Format(_) => -22,
        }
    }
}

pub struct LoadedPack(FirmwareFile);

impl LoadedPack {
    /// Load and validate a named packed firmware container for this PCI function.
    /// # Safety
    /// `pci` is the live adapter token of the calling owner, `path_cstr` is NUL-terminated,
    /// and the caller is in sleepable process context without spinlocks held.
    pub unsafe fn request_named(pci: *mut c_void, path_cstr: &[u8]) -> Result<Self, Error> {
        // SAFETY: the caller's contract, which is the one of `request_cstr`.
        let file = unsafe { FirmwareFile::request(pci, path_cstr.as_ptr()) }
            .map_err(|e| Error::Request(e.errno()))?;
        // Validate once here; `pack` relies on it.
        Pack::parse(file.bytes()).map_err(Error::Format)?;
        Ok(Self(file))
    }

    /// Load and validate the GV100 container for this PCI function.
    /// # Safety
    /// `pci` is the live adapter token of the calling owner and the caller is
    /// in sleepable process context without spinlocks held.
    pub unsafe fn request_gv100(pci: *mut c_void) -> Result<Self, Error> {
        // SAFETY: Caller upholds the sleepable process-context and live `pci` contract of `request_named`.
        unsafe { Self::request_named(pci, GV100) }
    }

    /// Load and validate the Maxwell/Pascal pre-GSP container for `chip_id`.
    /// # Safety
    /// Same requirements as [`Self::request_gv100`].
    pub unsafe fn request_legacy(
        pci: *mut c_void,
        chip_id: nv_rs_core::gpu::legacy_hal::chip::ChipId,
    ) -> Result<Self, Error> {
        use nv_rs_core::gpu::legacy_hal::chip::ChipId;
        let path = match chip_id {
            // Kepler uses the 470 line; the 580.178.04 extractor ships no Kepler
            // pre-GSP pack. The boot path refuses Kepler before requesting any pack.
            ChipId::Gk104 | ChipId::Gk106 | ChipId::Gk107 => return Err(Error::Request(-95)),
            ChipId::Gm107 | ChipId::Gm108 | ChipId::Gm200 | ChipId::Gm204 | ChipId::Gm206 => GM20X,
            ChipId::Gp100 => GP100,
            ChipId::Gp102 | ChipId::Gp104 | ChipId::Gp106 | ChipId::Gp107 | ChipId::Gp108 => GP10X,
        };
        // SAFETY: Caller upholds the sleepable process-context and live `pci` contract of `request_named`.
        unsafe { Self::request_named(pci, path) }
    }

    /// Load and validate the GP104/GP106 runtime container (`gp104-runtime.fw`), if installed.
    /// # Safety
    /// Same requirements as [`Self::request_gv100`].
    pub unsafe fn request_gp104_runtime(pci: *mut c_void) -> Result<Self, Error> {
        // SAFETY: caller upholds the sleepable process-context and `pci` pointer contract of `request_named`.
        unsafe { Self::request_named(pci, GP104_RUNTIME) }
    }

    pub fn size(&self) -> usize {
        self.0.bytes().len()
    }

    pub fn pack(&self) -> Result<Pack<'_>, Error> {
        Pack::parse(self.0.bytes()).map_err(Error::Format)
    }
}

// Derived-from: #332 c299d891 (mstsirkin). Additive raw-firmware handle for the standalone gp107
// GR modules (`gp107_gr.rs` / `gp107_firmware.rs`), which are not on master yet. master's existing
// packed-container `LoadedPack` path is left untouched; this only reuses the `FirmwareFile`
// owner of the same loader to hold one uninterpreted firmware blob. No caller on master references it yet, hence the
// `dead_code` allow, matching the other not-yet-linked kernel modules in `kernel/lib.rs`.
/// One NUL-terminated firmware file held by the Linux loader until release, without parsing it as a
/// packed container. The handle ownership and the release stay in [`FirmwareFile`], which already
/// does exactly this (AGENTS.md §4); this wrapper only adds the NUL check.
#[allow(dead_code)]
pub(crate) struct FirmwareBytes(FirmwareFile);

#[allow(dead_code)]
impl FirmwareBytes {
    /// Request one NUL-terminated firmware file through Linux.
    /// # Safety
    /// The PCI token must belong to the live owner and the caller must be sleepable.
    pub(crate) unsafe fn request(pci: *mut c_void, name: &[u8]) -> Result<Self, i32> {
        if name.last() != Some(&0) {
            return Err(-22);
        }
        // SAFETY: the caller's contract, which is the one of `FirmwareFile::request`.
        unsafe { FirmwareFile::request(pci, name.as_ptr()) }
            .map(Self)
            .map_err(|error| error.errno())
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The loader stubs of `tests/kernel-unit/ffi.c`, linked by `tools/test_kernel_unit.sh`.
    unsafe extern "C" {
        fn fixture_firmware_set(data: *const u8, size: usize);
        safe fn fixture_firmware_held() -> u32;
    }

    /// A name without its terminating NUL is refused before the loader is ever called, so the guard
    /// is checkable without a live firmware request (`pci` is never dereferenced on this path).
    #[test]
    fn firmware_bytes_refuses_a_name_without_its_nul() {
        // SAFETY: `request` returns on the guard before using `pci` or calling the loader.
        let refused =
            unsafe { FirmwareBytes::request(core::ptr::null_mut(), b"nvidia-rs/gp10x.fw") };
        assert_eq!(refused.err(), Some(-22));
        // SAFETY: the stub answers -ENOENT with nothing installed.
        unsafe { fixture_firmware_set(core::ptr::null(), 0) };
    }

    /// The happy path: the loader's bytes are what `bytes` returns, and the file is released by
    /// `drop` — the release `FirmwareFile` owns, which `FirmwareBytes` no longer duplicates.
    #[test]
    fn firmware_bytes_holds_the_blob_until_it_is_dropped() {
        // A `static` (not a stack local) so a panicking assertion below cannot leave the
        // process-global fixture pointing at a dropped stack buffer (review 6533020849).
        static FIRMWARE: [u8; 5] = [1, 2, 3, 4, 5];
        // SAFETY: the stub keeps the pointer until the next call, which this test owns.
        unsafe { fixture_firmware_set(FIRMWARE.as_ptr(), FIRMWARE.len()) };
        let held = fixture_firmware_held();
        // SAFETY: the stub ignores `pci` and serves any NUL-terminated name.
        let blob = unsafe {
            FirmwareBytes::request(core::ptr::null_mut(), b"nvidia-rs/580.178.04/gp10x.fw\0")
        }
        .expect("the fixture serves a name with its NUL");
        assert_eq!(blob.bytes(), &FIRMWARE[..], "the blob comes back unchanged");
        assert_eq!(
            fixture_firmware_held(),
            held + 1,
            "the loader holds the file while the owner lives"
        );
        drop(blob);
        assert_eq!(
            fixture_firmware_held(),
            held,
            "`drop` released it exactly once"
        );
        // SAFETY: leaves nothing installed for the next test of the process.
        unsafe { fixture_firmware_set(core::ptr::null(), 0) };
    }

    /// A failed request gives the loader's errno back and holds nothing.
    #[test]
    fn firmware_bytes_propagates_the_loader_errno() {
        // SAFETY: no fixture file, so the stub answers -ENOENT.
        unsafe { fixture_firmware_set(core::ptr::null(), 0) };
        let held = fixture_firmware_held();
        // SAFETY: the stub ignores `pci`.
        let refused = unsafe {
            FirmwareBytes::request(core::ptr::null_mut(), b"nvidia-rs/580.178.04/absent.fw\0")
        };
        assert_eq!(
            refused.err(),
            Some(-2),
            "the loader's errno reaches the caller"
        );
        assert_eq!(
            fixture_firmware_held(),
            held,
            "a failed request holds nothing"
        );
    }
}
