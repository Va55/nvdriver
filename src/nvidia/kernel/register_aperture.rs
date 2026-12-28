//! Retained CPU register-aperture object, no GPU back-reference lease or MMIO.
use core::{
    ffi::c_void,
    num::{NonZeroU32, NonZeroU64},
    ptr::NonNull,
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::register_aperture::PrimaryImage;
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
}
pub(super) enum CreateError {
    Backend(i32),
    Executed(NvStatus),
}
pub(super) struct RegisterAperture {
    pointer: Option<NonNull<u8>>,
    logical: NonZeroU64,
}
impl RegisterAperture {
    pub(super) fn primary(
        logical: NonZeroU64,
        gpu: NonZeroU64,
        mapping: NonZeroU64,
        length: NonZeroU32,
    ) -> Result<Self, CreateError> {
        // SAFETY: `nv_rs_clock_store_process_context` checks kernel context flags with no pointer
        // arguments or lock preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(CreateError::Backend(-11));
        }
        let plan = PrimaryImage::new(logical, gpu, mapping, length)
            .map_err(|_| CreateError::Backend(-22))?;
        // SAFETY: Process context was verified above; `nv_rs_clock_store_alloc(0x88)` returns
        // either null or a uniquely owned zero-initialized `kvzalloc` allocation of 0x88 bytes.
        let pointer = NonNull::new(unsafe { nv_rs_clock_store_alloc(0x88) }.cast::<u8>())
            .ok_or(CreateError::Executed(NvStatus(0x51)))?;
        plan.write(|offset, value| {
            // SAFETY: `PrimaryImage::write` emits 8-byte-stepped offsets in `0..0x88`
            // (`offset + 8 <= 0x88`), within the exclusively owned 0x88-byte allocation above.
            unsafe {
                pointer
                    .as_ptr()
                    .add(offset)
                    .cast::<u64>()
                    .write_unaligned(value);
            }
        });
        Ok(Self {
            pointer: Some(pointer),
            logical,
        })
    }
    pub(super) fn logical_base(&self) -> NonZeroU64 {
        self.logical
    }
    pub(super) fn close(&mut self) -> Result<(), i32> {
        if let Some(pointer) = self.pointer {
            // SAFETY: `pointer` was returned by `nv_rs_clock_store_alloc` and is freed at most
            // once; `nv_rs_clock_store_free` refuses non-process context without freeing, and
            // `self.pointer` is cleared immediately on success.
            let error = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
            if error != 0 {
                return Err(error);
            }
            self.pointer = None;
        }
        Ok(())
    }
}
impl Drop for RegisterAperture {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn fixture_fault_cpu_fail_alloc(fail: bool);
        fn fixture_fault_cpu_fail_free(count: u32);
        fn fixture_fault_cpu_live() -> u32;
        fn fixture_event_process(value: bool);
    }

    struct FixtureReset;
    impl Drop for FixtureReset {
        fn drop(&mut self) {
            // SAFETY: Restores single-threaded mock fixture toggles after each test.
            unsafe {
                fixture_event_process(true);
                fixture_fault_cpu_fail_alloc(false);
                fixture_fault_cpu_fail_free(0);
            }
        }
    }

    #[test]
    fn primary_writes_expected_image_handles_errors_and_retries_close() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_live = unsafe { fixture_fault_cpu_live() };
        let logical = NonZeroU64::new(0x1_0002_0000).unwrap();
        let gpu = NonZeroU64::new(0x1_0000_0000).unwrap();
        let mapping = NonZeroU64::new(0x2_0000_0000).unwrap();
        let length = NonZeroU32::new(0x100_0000).unwrap();

        // Non-process context -> Backend(-11).
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert!(matches!(
            RegisterAperture::primary(logical, gpu, mapping, length),
            Err(CreateError::Backend(-11))
        ));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Address + 0x88 overflow -> Backend(-22).
        let high_logical = NonZeroU64::new(u64::MAX - 0x40).unwrap();
        assert!(matches!(
            RegisterAperture::primary(high_logical, gpu, mapping, length),
            Err(CreateError::Backend(-22))
        ));

        // Allocation failure -> Executed(NvStatus(0x51)).
        // SAFETY: Configures mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        assert!(matches!(
            RegisterAperture::primary(logical, gpu, mapping, length),
            Err(CreateError::Executed(NvStatus(0x51)))
        ));
        // SAFETY: Restores mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // Happy path: verify logical_base and every 8-byte word written by PrimaryImage.
        let mut ap = RegisterAperture::primary(logical, gpu, mapping, length)
            .ok()
            .expect("create primary aperture");
        assert_eq!(ap.logical_base(), logical);
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 1
        );

        let expected_plan = PrimaryImage::new(logical, gpu, mapping, length).expect("plan");
        let ptr = ap.pointer.expect("live allocation");
        expected_plan.write(|offset, expected_word| {
            // SAFETY: `ptr` is the live 0x88-byte allocation owned by `ap` and `offset + 8 <= 0x88`.
            let actual_word = unsafe { ptr.as_ptr().add(offset).cast::<u64>().read_unaligned() };
            assert_eq!(actual_word, expected_word, "mismatch at offset {offset:#x}");
        });

        // Transient free failure retains pointer; retry succeeds and second close is idempotent.
        // SAFETY: Configures single-threaded mock CPU free failure counter.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(ap.close(), Err(-11));
        assert!(ap.pointer.is_some());
        assert_eq!(ap.close(), Ok(()));
        assert!(ap.pointer.is_none());
        assert_eq!(ap.close(), Ok(()));

        // Drop closes an unclosed aperture cleanly.
        {
            let ap2 = RegisterAperture::primary(logical, gpu, mapping, length)
                .ok()
                .expect("create second aperture");
            assert_eq!(ap2.logical_base(), logical);
        }
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live
        );
    }
}

