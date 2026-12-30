//! CPU-owned selected legacy LSF images. No original C++ owner/heap is used;
//! actual netlist, bootloader and signature inputs are supplied to a bounded
//! protocol plan, then copied into independent retained CPU allocations.
use core::{ffi::c_void, ptr::NonNull};
use nv_rs_core::gpu::lsf_image::{self, Layout, Plan};
unsafe extern "C" {
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
    fn nv_rs_clock_store_process_context() -> bool;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Context,
    Bounds,
    Allocation,
    Plan(lsf_image::Error),
    Cleanup(i32),
    State,
}
pub struct Failure {
    pub error: Error,
    pub retained: LsfImage,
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
    fn allocate(&mut self, bytes: usize) -> Result<(), Error> {
        // SAFETY: `initialize` verified sleepable process context; `nv_rs_clock_store_alloc`
        // returns `bytes` zeroed bytes or null (checked via `NonNull::new`).
        let pointer = NonNull::new(unsafe { nv_rs_clock_store_alloc(bytes) }.cast())
            .ok_or(Error::Allocation)?;
        self.pointer = Some(pointer);
        self.bytes = bytes;
        Ok(())
    }
    fn close(&mut self) -> Result<(), Error> {
        if let Some(pointer) = self.pointer {
            // SAFETY: `LsfImage::close` verified process context and `pointer` was returned by
            // `nv_rs_clock_store_alloc` and is cleared below on successful free.
            let code = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
            if code != 0 {
                return Err(Error::Cleanup(code));
            }
            self.pointer = None;
            self.bytes = 0;
        }
        Ok(())
    }
    fn bytes(&self) -> Result<&[u8], Error> {
        // SAFETY: `self.pointer` points to a live, zero-initialized allocation of `self.bytes`
        // bytes owned by `self` with no concurrent mutable borrow.
        Ok(unsafe {
            core::slice::from_raw_parts(self.pointer.ok_or(Error::State)?.as_ptr(), self.bytes)
        })
    }
    fn bytes_mut(&mut self) -> Result<&mut [u8], Error> {
        // SAFETY: `&mut self` grants exclusive access to the live, zero-initialized allocation
        // of `self.bytes` bytes at `self.pointer`.
        Ok(unsafe {
            core::slice::from_raw_parts_mut(self.pointer.ok_or(Error::State)?.as_ptr(), self.bytes)
        })
    }
}
pub struct LsfImage {
    image: Buffer,
    signature: Buffer,
    layout: Option<Layout>,
    complete: bool,
}
impl LsfImage {
    pub fn prepare(plan: &Plan<'_>, max_image_bytes: u32) -> Result<Self, Failure> {
        let mut owner = Self {
            image: Buffer::empty(),
            signature: Buffer::empty(),
            layout: None,
            complete: false,
        };
        let result = owner.initialize(plan, max_image_bytes);
        match result {
            Ok(()) => Ok(owner),
            Err(error) => {
                let _ = owner.close();
                Err(Failure {
                    error,
                    retained: owner,
                })
            }
        }
    }
    fn initialize(&mut self, plan: &Plan<'_>, max_bytes: u32) -> Result<(), Error> {
        // SAFETY: `nv_rs_clock_store_process_context` queries Linux task/sleepable context
        // with no pointer arguments.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(Error::Context);
        }
        let layout = plan.layout();
        if layout.total_bytes > max_bytes {
            return Err(Error::Bounds);
        }
        self.image.allocate(layout.total_bytes as usize)?;
        plan.assemble(self.image.bytes_mut()?)
            .map_err(Error::Plan)?;
        self.signature.allocate(192)?;
        for (destination, source) in self
            .signature
            .bytes_mut()?
            .iter_mut()
            .zip(plan.signature().bytes())
        {
            *destination = core::hint::black_box(*source);
        }
        self.layout = Some(layout);
        self.complete = true;
        Ok(())
    }
    pub fn bytes(&self) -> Result<&[u8], Error> {
        if !self.complete {
            return Err(Error::State);
        }
        self.image.bytes()
    }
    pub fn signature(&self) -> Result<&[u8], Error> {
        if !self.complete {
            return Err(Error::State);
        }
        self.signature.bytes()
    }
    pub fn layout(&self) -> Result<Layout, Error> {
        if !self.complete {
            return Err(Error::State);
        }
        self.layout.ok_or(Error::State)
    }
    pub fn close(&mut self) -> Result<(), Error> {
        // SAFETY: `nv_rs_clock_store_process_context` queries Linux task/sleepable context
        // with no pointer arguments.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(Error::Context);
        }
        self.complete = false;
        self.signature.close()?;
        self.image.close()?;
        self.layout = None;
        Ok(())
    }
}
impl Drop for LsfImage {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
#[cfg(feature = "codegen_audit")]
mod audit {
    use super::*;
    use nv_rs_core::gpu::lsf_entry::{self, Entry};
    fn headers<'a>(
        entry: &Entry<'a>,
        wpr: &mut [u8],
        lsb: &mut [u8],
        populate: bool,
    ) -> Result<(), lsf_entry::Error> {
        entry.write_headers(wpr, lsb, populate)
    }
    type HeaderWriter = fn(&Entry<'_>, &mut [u8], &mut [u8], bool) -> Result<(), lsf_entry::Error>;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_LSF_ENTRY_HEADERS: HeaderWriter = headers;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_LSF_BOOT_DESCRIPTOR: fn(
        &Plan<'_>,
        u64,
        u32,
        &mut [u8],
    ) -> Result<(), lsf_entry::Error> = lsf_entry::write_boot_descriptor;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_LSF_IMAGE_PREPARE: fn(&Plan<'_>, u32) -> Result<LsfImage, Failure> =
        LsfImage::prepare;
    #[unsafe(no_mangle)]
    pub static NV_RS_AUDIT_LSF_IMAGE_CLOSE: fn(&mut LsfImage) -> Result<(), Error> =
        LsfImage::close;
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use nv_rs_core::gpu::{
        gr_images::{Engine, Images, Segment},
        gr_netlist::Region,
        lsf_image::{Assets, Kind},
    };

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
    fn prepare_assembles_image_and_signature_and_handles_errors_and_close_retry() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_live = unsafe { fixture_fault_cpu_live() };

        let mut code = [0u8; 256];
        let mut data = [0u8; 256];
        let mut bl = [0u8; 256];
        for i in 0..256 {
            code[i] = (i as u8).wrapping_add(0x11);
            data[i] = (i as u8).wrapping_add(0x22);
            bl[i] = (i as u8).wrapping_add(0x33);
        }
        let mut metadata = [0u8; 24];
        // virtual_entry = word(0) << 8 = 0x100 >= code_bytes (256); declared bl size = 256 at +12.
        nv_rs_core::le::idx::put_u32(&mut metadata, 0, 1);
        nv_rs_core::le::idx::put_u32(&mut metadata, 12, 256);

        let mut sig = [0u8; 192];
        for (i, b) in sig.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3);
        }
        // falcon_id = 2 (FECS) at +72; depcount = 0 at +84.
        nv_rs_core::le::idx::put_u32(&mut sig, 72, 2);
        nv_rs_core::le::idx::put_u32(&mut sig, 84, 0);

        let fecs = Engine {
            instructions: Segment {
                region: Region {
                    id: 1,
                    offset: 0,
                    bytes: &code,
                },
                rounded_bytes: 256,
            },
            data: Segment {
                region: Region {
                    id: 0,
                    offset: 256,
                    bytes: &data,
                },
                rounded_bytes: 256,
            },
        };
        let gpccs = Engine {
            instructions: Segment {
                region: Region {
                    id: 3,
                    offset: 512,
                    bytes: &code,
                },
                rounded_bytes: 256,
            },
            data: Segment {
                region: Region {
                    id: 2,
                    offset: 768,
                    bytes: &data,
                },
                rounded_bytes: 256,
            },
        };
        let images = Images {
            fecs,
            gpccs,
            netlist_slot: 3,
        };
        let plan = Plan::selected_gv100(
            &images,
            Kind::Fecs,
            Assets {
                bootloader: &bl,
                metadata: &metadata,
                signature: &sig,
            },
            1,
            false,
        )
        .expect("valid GV100 FECS plan");
        assert_eq!(plan.layout().total_bytes, 768);

        // 1) Non-process context -> Error::Context.
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        match LsfImage::prepare(&plan, 1024) {
            Err(f) => {
                assert_eq!(f.error, Error::Context);
                assert_eq!(f.retained.bytes(), Err(Error::State));
                assert_eq!(f.retained.signature(), Err(Error::State));
                assert_eq!(f.retained.layout(), Err(Error::State));
            }
            Ok(_) => panic!("non-process prepare must fail"),
        }
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // 2) Bounds check (max_image_bytes < total_bytes) -> Error::Bounds.
        match LsfImage::prepare(&plan, 512) {
            Err(f) => assert_eq!(f.error, Error::Bounds),
            Ok(_) => panic!("oversized plan must fail"),
        }

        // 3) OOM -> Error::Allocation.
        // SAFETY: Configures mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        match LsfImage::prepare(&plan, 1024) {
            Err(f) => assert_eq!(f.error, Error::Allocation),
            Ok(_) => panic!("OOM must fail"),
        }
        // SAFETY: Restores mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // 4) Happy path: assembled bytes, signature, and layout match core Plan exactly.
        let mut expected = [0u8; 768];
        plan.assemble(&mut expected).expect("core assemble");
        let mut lsf = LsfImage::prepare(&plan, 768).ok().expect("prepare lsf");
        assert_eq!(lsf.layout(), Ok(plan.layout()));
        assert_eq!(lsf.bytes().expect("bytes"), &expected[..]);
        assert_eq!(lsf.signature().expect("signature"), &sig[..]);
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 2
        );

        // Non-process close refuses without clearing complete state.
        // SAFETY: Configures mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(lsf.close(), Err(Error::Context));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };
        assert_eq!(lsf.layout(), Ok(plan.layout()));

        // Transient free failure hides image/signature and retains buffers for retry.
        // SAFETY: Configures single-threaded mock CPU free failure counter.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(lsf.close(), Err(Error::Cleanup(-11)));
        assert_eq!(lsf.bytes(), Err(Error::State));
        assert_eq!(lsf.signature(), Err(Error::State));
        assert_eq!(lsf.layout(), Err(Error::State));
        assert_eq!(lsf.close(), Ok(()));
        assert_eq!(lsf.close(), Ok(()));

        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live
        );
    }
}

