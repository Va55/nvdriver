//! Actual constructed SYS OBJPFM/NBSI owner for early engine registry reads.
//! Per-GPU table-init invalidates this prefix; no absent-hardware inference.
use crate::{pf_software::PfSoftware, registry::NbsiRegistry};
use core::{
    ffi::c_void,
    mem,
    num::NonZeroU64,
    ptr::{self, NonNull},
    sync::atomic::{AtomicU32, AtomicU8, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::mmu::{
    init::{Key, RegistryRead},
    nbsi_prefix,
};
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
}
struct Stored {
    references: AtomicU32,
    logical: NonZeroU64,
    image: [u8; nbsi_prefix::BYTES],
    phases: [AtomicU8; 32],
}
pub struct SystemPlatform {
    pointer: Option<NonNull<Stored>>,
}
pub struct PlatformReference {
    pointer: NonNull<Stored>,
}
// Image is immutable; only counts and per-GPU monotonic phase gates change.
unsafe impl Send for PlatformReference {}
unsafe impl Sync for PlatformReference {}
impl SystemPlatform {
    pub fn construct(logical: NonZeroU64) -> Result<Self, i32> {
        // SAFETY: `nv_rs_clock_store_process_context` is a read-only kernel context check
        // with no pointer arguments or preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        let pointer = NonNull::new(
            // SAFETY: Process context was verified above; `nv_rs_clock_store_alloc` returns
            // either null or a freshly allocated `size_of::<Stored>()` kernel buffer.
            unsafe { nv_rs_clock_store_alloc(mem::size_of::<Stored>()) }.cast::<Stored>(),
        )
        .ok_or(-12)?;
        // SAFETY: `pointer` is exclusively owned, non-null, and sized for `Stored`. Every byte
        // is zeroed and every field (`references`, `logical`, `phases`, `image`) is initialized
        // via raw pointers before any shared `&Stored` reference is created.
        unsafe {
            let raw = pointer.as_ptr();
            // Field initialization avoids a large temporary kernel-stack object.
            for offset in 0..mem::size_of::<Stored>() {
                raw.cast::<u8>().add(offset).write(core::hint::black_box(0));
            }
            ptr::addr_of_mut!((*raw).references).write(AtomicU32::new(1));
            ptr::addr_of_mut!((*raw).logical).write(logical);
            for index in 0..32 {
                ptr::addr_of_mut!((*raw).phases)
                    .cast::<AtomicU8>()
                    .add(index)
                    .write(AtomicU8::new(0));
            }
            nbsi_prefix::initialize(&mut *ptr::addr_of_mut!((*raw).image));
        }
        Ok(Self {
            pointer: Some(pointer),
        })
    }
    pub fn reference(&self) -> Result<PlatformReference, i32> {
        let pointer = self.pointer.ok_or(-19)?;
        // SAFETY: While `self.pointer` is `Some`, this `SystemPlatform` owns a live reference
        // count on the initialized `Stored` allocation, so `pointer.as_ref()` is valid.
        unsafe {
            pointer
                .as_ref()
                .references
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    if n > 0 {
                        n.checked_add(1)
                    } else {
                        None
                    }
                })
        }
        .map_err(|_| -75)?;
        Ok(PlatformReference { pointer })
    }
    /// Caller holds the actual system/per-GPU initialization serialization. Call
    /// BEFORE any ACPI/ROM table discovery or driver-table publication. There is
    /// no reset-to-prefix operation after errors: actual later state is required.
    pub fn begin_table_initialization(&mut self, index: u32) -> Result<(), i32> {
        let pointer = self.pointer.ok_or(-19)?;
        // SAFETY: While `self.pointer` is `Some`, this `SystemPlatform` holds a live reference
        // count on the initialized `Stored` allocation; `phases` elements are atomic.
        let phase = unsafe { pointer.as_ref().phases.get(index as usize) }.ok_or(-22)?;
        phase
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| -16)?;
        Ok(())
    }
    pub fn close(&mut self) -> Result<(), i32> {
        crate::system_os::release(&mut self.pointer, |stored| &stored.references)
    }
}
impl PlatformReference {
    pub fn logical_base(&self) -> NonZeroU64 {
        // SAFETY: This `PlatformReference` holds a live reference count on the initialized
        // `Stored` allocation (which `SystemPlatform::close` only frees when `references == 1`),
        // and `logical` is immutable after construction.
        unsafe { self.pointer.as_ref().logical }
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        // SAFETY: This `PlatformReference` holds a live reference count on the initialized
        // `Stored` allocation; `try_update` only increments while `n > 1` (owner + at least one
        // reference still live).
        unsafe {
            self.pointer
                .as_ref()
                .references
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    if n > 1 {
                        n.checked_add(1)
                    } else {
                        None
                    }
                })
        }
        .map_err(|_| -75)?;
        Ok(Self {
            pointer: self.pointer,
        })
    }
    pub fn with_initial_image<R>(&self, read: impl FnOnce(&[u8; nbsi_prefix::BYTES]) -> R) -> R {
        // SAFETY: This `PlatformReference` holds a live reference count on the initialized
        // `Stored` allocation, and `image` is immutable after construction.
        read(unsafe { &self.pointer.as_ref().image })
    }
}
impl PlatformReference {
    pub fn read_initial(&self, parent: &PfSoftware, key: &[u8]) -> Result<RegistryRead, NvStatus> {
        self.read_initial_leaf(parent, key, true)
    }
    /// Constructed-table029338 leaf for the actual string wrapper046529.
    /// That wrapper has no DWORD's90b PM rejection. The caller still executes
    /// its real string buffer/length validation before entering this leaf.
    pub fn read_initial_string(
        &self,
        parent: &PfSoftware,
        key: &[u8],
    ) -> Result<RegistryRead, NvStatus> {
        self.read_initial_leaf(parent, key, false)
    }
    fn read_initial_leaf(
        &self,
        parent: &PfSoftware,
        key: &[u8],
        check_pm: bool,
    ) -> Result<RegistryRead, NvStatus> {
        let (index, pm) = parent
            .with_image(|image| {
                (
                    nv_rs_core::le::idx::u32(image, 0xc9c),
                    image[0x90b] != 0,
                )
            })
            .map_err(|_| NvStatus(0x40))?;
        // The actual system OBJPFM is global, shared by all constructed GPU parents.
        // SAFETY: This `PlatformReference` holds a live reference count on the initialized
        // `Stored` allocation; `image` is immutable and `phases` are accessed atomically.
        let stored = unsafe { self.pointer.as_ref() };
        if index < 32 && stored.phases[index as usize].load(Ordering::Acquire) != 0 {
            return Err(NvStatus(0x40));
        }
        let result = nbsi_prefix::read_initial(&stored.image, index, pm && check_pm, key)?;
        if index < 32 && stored.phases[index as usize].load(Ordering::Acquire) != 0 {
            return Err(NvStatus(0x40));
        }
        Ok(result)
    }
}
impl NbsiRegistry for PlatformReference {
    fn read_nbsi(&mut self, parent: &PfSoftware, key: Key) -> Result<RegistryRead, NvStatus> {
        self.read_initial(parent, key.name().as_bytes())
    }
}
impl crate::registry::NbsiStringRegistry for PlatformReference {
    fn read_string_nbsi(
        &mut self,
        parent: &PfSoftware,
        key: &core::ffi::CStr,
        buffer: &mut [u8],
        bytes: &mut u32,
    ) -> Result<NvStatus, NvStatus> {
        //046529 permits zero requested bytes; its constructed-table leaf does
        // not touch destination/length. Bounds remain a Rust ownership guard.
        if *bytes as usize > buffer.len() {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.read_initial_string(parent, key.to_bytes())
            .map(|read| read.status)
    }
}
impl Drop for PlatformReference {
    fn drop(&mut self) {
        // SAFETY: This `PlatformReference` holds a live reference count on `Stored` (so
        // `SystemPlatform::close` cannot free it while this reference exists); decrementing with
        // `Release` synchronizes with `SystemPlatform::close`'s final acquire fence.
        let old = unsafe {
            self.pointer
                .as_ref()
                .references
                .fetch_sub(1, Ordering::Release)
        };
        debug_assert!(old > 1);
    }
}
impl Drop for SystemPlatform {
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
    fn construct_refs_table_init_phases_and_close_retry() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_live = unsafe { fixture_fault_cpu_live() };
        let logical = NonZeroU64::new(0x5_0000_0000).unwrap();

        // Non-process context -> -EAGAIN (-11).
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(SystemPlatform::construct(logical).err(), Some(-11));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Allocation failure -> -ENOMEM (-12).
        // SAFETY: Configures mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        assert_eq!(SystemPlatform::construct(logical).err(), Some(-12));
        // SAFETY: Restores mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        let mut plat = SystemPlatform::construct(logical).expect("construct platform");
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 1
        );

        let r1 = plat.reference().expect("first reference");
        assert_eq!(r1.logical_base(), logical);
        let r2 = r1.try_clone().expect("cloned reference");
        assert_eq!(r2.logical_base(), logical);

        // Verify constructed NBSI prefix image matches nbsi_prefix::initialize byte-for-byte.
        let mut expected_img = [0u8; nbsi_prefix::BYTES];
        nbsi_prefix::initialize(&mut expected_img);
        assert!(r1.with_initial_image(|img| img == &expected_img));

        // begin_table_initialization: out-of-range -> -EINVAL (-22); duplicate -> -EBUSY (-16).
        assert_eq!(plat.begin_table_initialization(32), Err(-22));
        assert_eq!(plat.begin_table_initialization(0), Ok(()));
        assert_eq!(plat.begin_table_initialization(0), Err(-16));
        assert_eq!(plat.begin_table_initialization(31), Ok(()));
        assert_eq!(plat.begin_table_initialization(31), Err(-16));

        // Close fails with -EBUSY (-16) while external references remain alive.
        assert_eq!(plat.close(), Err(-16));
        drop(r1);
        assert_eq!(plat.close(), Err(-16));
        drop(r2);

        // Non-process close refuses with -EAGAIN (-11); transient free failure retains storage.
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(plat.close(), Err(-11));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // SAFETY: Configures single-threaded mock CPU free failure counter.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(plat.close(), Err(-11));
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 1
        );

        // Retry succeeds; post-close accessors fail with -ENODEV (-19) and close is idempotent.
        assert_eq!(plat.close(), Ok(()));
        assert_eq!(plat.close(), Ok(()));
        assert_eq!(plat.reference().err(), Some(-19));
        assert_eq!(plat.begin_table_initialization(1), Err(-19));

        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live
        );
    }
}

