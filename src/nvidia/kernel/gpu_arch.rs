//! Shared immutable CPU GpuArch owner and actual keyed Rust architecture cache.
//! Exclusive registry borrowing replaces the original GPUMGR child-list mutex;
//! the parent must retain/serialize that registry through all GPU attachments.
use core::{
    ffi::c_void,
    mem::{self, ManuallyDrop},
    num::NonZeroU64,
    ptr::NonNull,
    sync::atomic::{fence, AtomicU32, Ordering},
};
use nv_rs_core::gpu::{
    gpu_arch::{Architecture, Key},
    legacy_hal::LegacyHal,
};
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(pointer: *mut c_void) -> i32;
}
struct Inner {
    references: AtomicU32,
    base: NonZeroU64,
    key: Key,
    image: [u8; 0x98],
    hal: LegacyHal,
}
pub struct GpuArchOwner {
    inner: Option<NonNull<Inner>>,
}
// Only immutable canonical bytes and an atomic reference count are shared.
// No callback, parent GPU borrow, native function pointer or module pin exists.
unsafe impl Send for GpuArchOwner {}
unsafe impl Sync for GpuArchOwner {}
impl GpuArchOwner {
    fn create(base: NonZeroU64, key: Key) -> Result<Self, i32> {
        // SAFETY: `nv_rs_clock_store_process_context` is a read-only kernel context check
        // with no pointer arguments or preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        let image = Architecture::prepare_image(base, key).map_err(|_| -95)?;
        let hal = LegacyHal::gv100(
            NonZeroU64::new(base.get().checked_add(0x100).ok_or(-75)?).ok_or(-75)?,
        )
        .map_err(|_| -95)?;
        let pointer = NonNull::new(
            // SAFETY: Process context was verified above; `nv_rs_clock_store_alloc` returns
            // either null or a zeroed `size_of::<Inner>()` kernel allocation suitable for `Inner`.
            unsafe { nv_rs_clock_store_alloc(mem::size_of::<Inner>()) }.cast::<Inner>(),
        )
        .ok_or(-12)?;
        // SAFETY: `pointer` is a freshly allocated, exclusively owned `Inner` buffer from
        // `nv_rs_clock_store_alloc`. Every field is initialized via raw field pointers before
        // any `&Inner` reference is formed, and `image.write` writes only within the 0x98-byte
        // `image` array via unaligned 8-byte stores.
        unsafe {
            // Initialize each final field directly. No reference to uninitialized
            // Inner/image is formed, no padding is read, and no large aggregate
            // temporary is copied into the allocation.
            let raw = pointer.as_ptr();
            core::ptr::addr_of_mut!((*raw).references).write(AtomicU32::new(1));
            core::ptr::addr_of_mut!((*raw).base).write(base);
            core::ptr::addr_of_mut!((*raw).key).write(key);
            core::ptr::addr_of_mut!((*raw).hal).write(hal);
            let bytes = core::ptr::addr_of_mut!((*raw).image).cast::<u8>();
            image.write(|offset, word| {
                bytes
                    .add(offset)
                    .cast::<u64>()
                    .write_unaligned(u64::from_ne_bytes(word));
            });
        }
        Ok(Self {
            inner: Some(pointer),
        })
    }
    fn inner(&self) -> Result<&Inner, i32> {
        // SAFETY: While `self.inner` is `Some`, this `GpuArchOwner` holds a live reference
        // count on the fully initialized, immutable `Inner` allocation.
        Ok(unsafe { self.inner.ok_or(-19)?.as_ref() })
    }
    pub fn try_clone(&self) -> Result<Self, i32> {
        let inner = self.inner()?;
        inner
            .references
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                if n > 0 {
                    n.checked_add(1)
                } else {
                    None
                }
            })
            .map_err(|_| -75)?;
        Ok(Self { inner: self.inner })
    }
    pub fn logical_base(&self) -> Result<NonZeroU64, i32> {
        Ok(self.inner()?.base)
    }
    pub fn key(&self) -> Result<Key, i32> {
        Ok(self.inner()?.key)
    }
    pub fn with_legacy_hal<R>(&self, read: impl FnOnce(&LegacyHal) -> R) -> Result<R, i32> {
        Ok(read(&self.inner()?.hal))
    }
    pub fn method_value(&self, offset: u16) -> Result<u64, nv_rs_abi::NvStatus> {
        self.inner().map_err(|_| nv_rs_abi::NvStatus(0x40))?;
        Architecture::selected_method_value(offset)
    }
    pub fn with_image<R>(&self, read: impl FnOnce(&[u8; 0x98]) -> R) -> Result<R, i32> {
        Ok(read(&self.inner()?.image))
    }
    pub fn close(&mut self) -> Result<(), i32> {
        let Some(pointer) = self.inner else {
            return Ok(());
        };
        // SAFETY: `nv_rs_clock_store_process_context` is a read-only kernel context check
        // with no pointer arguments or preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(-11);
        }
        // SAFETY: `self.inner` holds a live reference count on the initialized `Inner`
        // allocation, so `pointer` remains valid through the atomic decrement below.
        let inner = unsafe { pointer.as_ref() };
        let previous = inner.references.fetch_sub(1, Ordering::Release);
        if previous == 1 {
            fence(Ordering::Acquire);
            // SAFETY: The acquire fence synchronizes with all prior releases, `previous == 1`
            // proves this is the final reference, process context was checked above, and
            // `pointer` came from `nv_rs_clock_store_alloc`. If freeing fails, the refcount is
            // restored to 1 and `self.inner` is retained.
            let error = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
            if error != 0 {
                inner.references.store(1, Ordering::Release);
                return Err(error);
            }
        }
        self.inner = None;
        Ok(())
    }
}
impl Drop for GpuArchOwner {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
pub struct ArchitectureRegistry<const N: usize> {
    namespace: NonZeroU64,
    slots: [Option<GpuArchOwner>; N],
    closed: bool,
}
impl<const N: usize> ArchitectureRegistry<N> {
    /// The module manager must not drop its cache base while a per-device
    /// constructor or graph still retains an architecture child.
    pub fn has_external_references(&self) -> Result<bool, i32> {
        for owner in self.slots.iter().flatten() {
            if owner.inner()?.references.load(Ordering::Acquire) != 1 {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub const fn new(namespace: NonZeroU64) -> Self {
        Self {
            namespace,
            slots: [const { None }; N],
            closed: false,
        }
    }
    /// Exact031399 keyed lookup/create. Caller supplies the independently
    /// decoded normal-PCI factors and holds the actual parent registry lock.
    pub fn get_or_create(&mut self, key: Key) -> Result<GpuArchOwner, i32> {
        if self.closed {
            return Err(-19);
        }
        for owner in self.slots.iter().flatten() {
            if owner.key()? == key {
                return owner.try_clone();
            }
        }
        let index = self.slots.iter().position(Option::is_none).ok_or(-28)?;
        let base = self
            .namespace
            .get()
            .checked_add((index as u64).checked_mul(0x1000).ok_or(-75)?)
            .and_then(NonZeroU64::new)
            .ok_or(-75)?;
        let mut owner = ManuallyDrop::new(GpuArchOwner::create(base, key)?);
        let result = owner.try_clone();
        match result {
            Ok(reference) => {
                // SAFETY: `owner` is moved out of `ManuallyDrop` exactly once into the empty
                // slot and is never accessed or dropped again in this function.
                self.slots[index] = Some(unsafe { ManuallyDrop::take(&mut owner) });
                Ok(reference)
            }
            Err(error) => {
                // SAFETY: `owner` was not stored in `self.slots` and is dropped exactly once
                // on this error path before returning.
                unsafe { ManuallyDrop::drop(&mut owner) };
                Err(error)
            }
        }
    }
    pub fn close(&mut self) -> Result<(), i32> {
        self.closed = true;
        for slot in &mut self.slots {
            if let Some(owner) = slot {
                owner.close()?;
                *slot = None;
            }
        }
        Ok(())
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

    const GV100: Key = Key {
        architecture: 0x14,
        implementation: 0,
        hidrev: 0,
        tegra_type: 0,
    };
    const GP106: Key = Key {
        architecture: 0x13,
        implementation: 6,
        hidrev: 0,
        tegra_type: 0,
    };

    #[test]
    fn registry_caches_keys_tracks_external_refs_and_matches_core_image() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_live = unsafe { fixture_fault_cpu_live() };
        let ns = NonZeroU64::new(0x1_0000_0000).unwrap();
        let mut reg = ArchitectureRegistry::<2>::new(ns);
        assert_eq!(reg.has_external_references(), Ok(false));

        let mut gv_a = reg.get_or_create(GV100).expect("create GV100");
        assert_eq!(gv_a.logical_base(), Ok(ns));
        assert_eq!(gv_a.key(), Ok(GV100));
        assert_eq!(reg.has_external_references(), Ok(true));

        // Second lookup for the same key returns a clone of the same cached allocation.
        let mut gv_b = reg.get_or_create(GV100).expect("cache hit GV100");
        assert_eq!(gv_b.logical_base(), Ok(ns));
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 1
        );

        // Verify constructed image matches Architecture::construct byte-for-byte.
        let expected = Architecture::construct(ns, GV100).expect("core image");
        let matches = gv_a
            .with_image(|img| img == expected.image())
            .expect("with_image");
        assert!(matches);
        let expected_hal =
            LegacyHal::gv100(NonZeroU64::new(ns.get() + 0x100).unwrap()).expect("expected hal");
        assert_eq!(
            gv_a.with_legacy_hal(|hal| (hal.logical_base(), hal.index())),
            Ok((expected_hal.logical_base(), expected_hal.index()))
        );
        assert_eq!(gv_a.method_value(0x68), Ok(0x2f));
        assert_eq!(gv_a.method_value(0x70), Ok(0));
        assert_eq!(gv_a.method_value(0x10), Err(nv_rs_abi::NvStatus::NOT_SUPPORTED));

        // Second distinct key takes slot 1 at namespace + 0x1000.
        let mut gp = reg.get_or_create(GP106).expect("create GP106");
        let slot1_base = NonZeroU64::new(ns.get() + 0x1000).unwrap();
        assert_eq!(gp.logical_base(), Ok(slot1_base));
        assert_eq!(gp.key(), Ok(GP106));
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 2
        );

        // Third distinct key exhausts the 2-slot registry with -ENOSPC (-28).
        let bogus = Key {
            architecture: 0x16,
            implementation: 0,
            hidrev: 0,
            tegra_type: 0,
        };
        assert_eq!(reg.get_or_create(bogus).err(), Some(-28));

        // Closing external clones drops external-ref status back to false while registry retains 1 ref.
        assert_eq!(gv_a.close(), Ok(()));
        assert_eq!(gv_a.close(), Ok(()));
        assert_eq!(gv_a.logical_base(), Err(-19));
        assert_eq!(gv_a.key(), Err(-19));
        assert_eq!(gv_a.try_clone().err(), Some(-19));
        assert_eq!(gv_a.with_image(|_| ()), Err(-19));
        assert_eq!(gv_a.with_legacy_hal(|_| ()), Err(-19));
        assert_eq!(gv_a.method_value(0x68), Err(nv_rs_abi::NvStatus(0x40)));
        assert_eq!(reg.has_external_references(), Ok(true));

        assert_eq!(gv_b.close(), Ok(()));
        assert_eq!(gp.close(), Ok(()));
        assert_eq!(reg.has_external_references(), Ok(false));

        assert_eq!(reg.close(), Ok(()));
        assert_eq!(reg.get_or_create(GV100).err(), Some(-19));
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live
        );
    }

    #[test]
    fn error_paths_and_close_retry_preserve_refcount_and_prevent_leaks() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_live = unsafe { fixture_fault_cpu_live() };
        let ns = NonZeroU64::new(0x2_0000_0000).unwrap();
        let mut reg = ArchitectureRegistry::<2>::new(ns);

        // Unsupported key -> -EOPNOTSUPP (-95).
        let unsupported = Key {
            architecture: 0x99,
            implementation: 0,
            hidrev: 0,
            tegra_type: 0,
        };
        assert_eq!(reg.get_or_create(unsupported).err(), Some(-95));

        // Non-process context -> -EAGAIN (-11).
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(reg.get_or_create(GV100).err(), Some(-11));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Allocation failure -> -ENOMEM (-12).
        // SAFETY: Configures mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        assert_eq!(reg.get_or_create(GV100).err(), Some(-12));
        // SAFETY: Restores mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // Namespace near u64::MAX:
        // - base + 0x98 overflow in Architecture::prepare_image -> -EOPNOTSUPP (-95)
        let mut reg_img_ovf =
            ArchitectureRegistry::<2>::new(NonZeroU64::new(u64::MAX - 0x80).unwrap());
        assert_eq!(reg_img_ovf.get_or_create(GV100).err(), Some(-95));
        // - base + 0x98 fits, base + 0x100 overflows in LegacyHal::gv100 -> -EOVERFLOW (-75)
        let mut reg_hal_ovf =
            ArchitectureRegistry::<2>::new(NonZeroU64::new(u64::MAX - 0xc0).unwrap());
        assert_eq!(reg_hal_ovf.get_or_create(GV100).err(), Some(-75));
        // - slot 0 succeeds, slot 1 overflows namespace + 0x1000 -> -EOVERFLOW (-75)
        let mut reg_slot_ovf =
            ArchitectureRegistry::<2>::new(NonZeroU64::new(u64::MAX - 0x800).unwrap());
        let mut slot0 = reg_slot_ovf.get_or_create(GV100).expect("slot 0 fits");
        assert_eq!(reg_slot_ovf.get_or_create(GP106).err(), Some(-75));
        assert_eq!(slot0.close(), Ok(()));
        assert_eq!(reg_slot_ovf.close(), Ok(()));

        // External handle survives registry close, refuses non-process close, and retries
        // cleanly after a transient free failure without corrupting refcount.
        let mut ext = reg.get_or_create(GV100).expect("create GV100");
        assert_eq!(reg.close(), Ok(()));
        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live + 1
        );
        assert_eq!(ext.key(), Ok(GV100));

        // Non-process close leaves the owner intact.
        // SAFETY: Configures mock process-context flag.
        unsafe { fixture_event_process(false) };
        assert_eq!(ext.close(), Err(-11));
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };
        assert_eq!(ext.key(), Ok(GV100));

        // Transient free failure restores refcount to 1 so try_clone and retry close work.
        // SAFETY: Configures single-threaded mock CPU free failure counter.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(ext.close(), Err(-11));
        let mut cloned = ext.try_clone().expect("refcount restored to 1");
        assert_eq!(cloned.close(), Ok(()));
        assert_eq!(ext.close(), Ok(()));

        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_live
        );
    }
}

