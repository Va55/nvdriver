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
