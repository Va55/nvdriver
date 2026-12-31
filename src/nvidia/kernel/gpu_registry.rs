//! Driver-owned prepared-GPU lookup, not CUDA inventory or hardware readiness.
//! The driver base keeps storage alive while published. Retirement unpublishes
//! before that base may be released; lookups acquire a real GPU/module lease
//! while still holding the IRQ-saving registry lock.
use crate::gpu::{self, GpuLease, KernelGpu};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    ptr,
    sync::atomic::{compiler_fence, Ordering},
};

// Matching580 nvlimits.h NV_MAX_DEVICES and nv-gpu-info.h NV_MAX_GPUS.
pub const MAX_GPUS: usize = 32;
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    index: u32,
    reserved: u32,
    generation: u64,
}
impl Key {
    pub const fn invalid() -> Self {
        Self {
            index: u32::MAX,
            reserved: 0,
            generation: 0,
        }
    }
    pub fn index(self) -> u32 {
        self.index
    }
    pub fn generation(self) -> u64 {
        self.generation
    }
    fn valid(self) -> bool {
        self.index < MAX_GPUS as u32 && self.reserved == 0 && self.generation != 0
    }
}
#[derive(Clone, Copy)]
struct Slot {
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    generation: u64,
}
impl Slot {
    const EMPTY: Self = Self {
        gpu: ptr::null_mut(),
        pci: ptr::null_mut(),
        generation: 0,
    };
}
struct State {
    slots: [Slot; MAX_GPUS],
    next_generation: u64,
}
struct Global(UnsafeCell<State>);
// All metadata accesses use the same actual C IRQ-saving spinlock. Pointers
// never escape unleased; the published driver base pins their allocations.
unsafe impl Sync for Global {}
static REGISTRY: Global = Global(UnsafeCell::new(State {
    slots: [Slot::EMPTY; MAX_GPUS],
    next_generation: 1,
}));
unsafe extern "C" {
    fn nv_rs_gpu_registry_lock() -> usize;
    fn nv_rs_gpu_registry_unlock(flags: usize);
}
struct Locked {
    flags: usize,
}
impl Locked {
    fn acquire() -> Self {
        // SAFETY: `nv_rs_gpu_registry_lock` disables local IRQs and acquires the global C
        // GPU-registry spinlock, returning saved IRQ flags for the paired unlock.
        let flags = unsafe { nv_rs_gpu_registry_lock() };
        compiler_fence(Ordering::Acquire);
        Self { flags }
    }
    fn state(&mut self) -> &mut State {
        // SAFETY: `&mut self` proves this task holds the exclusive GPU-registry spinlock,
        // so mutable access to `REGISTRY` cannot alias any other holder.
        unsafe { &mut *REGISTRY.0.get() }
    }
}
impl Drop for Locked {
    fn drop(&mut self) {
        compiler_fence(Ordering::Release);
        // SAFETY: `Locked` is created only by `Locked::acquire` and dropped once on the
        // acquiring CPU with the exact saved `flags` returned by `nv_rs_gpu_registry_lock`.
        unsafe { nv_rs_gpu_registry_unlock(self.flags) }
    }
}
/// Snapshot of prepared instance keys, including not-yet-initialized GPUs.
/// Every use must acquire/revalidate its key; this is not an ABI GPU_ID list.
pub fn keys() -> [Option<Key>; MAX_GPUS] {
    let mut lock = Locked::acquire();
    let mut out = [None; MAX_GPUS];
    for (index, slot) in lock.state().slots.iter().enumerate() {
        if !slot.gpu.is_null() {
            out[index] = Some(Key {
                index: index as u32,
                reserved: 0,
                generation: slot.generation,
            });
        }
    }
    out
}
pub fn key_for(lease: &GpuLease) -> Result<Key, i32> {
    let mut lock = Locked::acquire();
    lease.identity()?;
    lock.state()
        .slots
        .iter()
        .enumerate()
        .find(|(_, s)| !s.gpu.is_null() && lease.matches_storage(s.gpu))
        .map(|(index, s)| Key {
            index: index as u32,
            reserved: 0,
            generation: s.generation,
        })
        .ok_or(-19)
}

#[cfg(not(nv_rs_edu_guest))]
pub(crate) fn generation_for_pci(pci: *mut c_void) -> Option<u64> {
    Locked::acquire()
        .state()
        .slots
        .iter()
        .find(|slot| !slot.gpu.is_null() && slot.pci == pci)
        .map(|slot| slot.generation)
}

/// Acquires a pinned [`GpuLease`] for the live GPU matching `generation`, if still registered.
///
/// # Safety
/// Caller obeys [`acquire`]'s sleepable-context drop contract and holds no lock that
/// `GpuLease::drop` can acquire.
#[cfg(not(nv_rs_edu_guest))]
pub(crate) unsafe fn acquire_by_generation(generation: u64) -> Option<GpuLease> {
    if generation == 0 {
        return None;
    }
    let mut lock = Locked::acquire();
    let slot = lock
        .state()
        .slots
        .iter()
        .find(|slot| !slot.gpu.is_null() && slot.generation == generation)?;
    // SAFETY: `Locked` keeps `slot.gpu` valid while `acquire_pinned` increments its refcount.
    unsafe { GpuLease::acquire_pinned(slot.gpu).ok() }
}

/// # Safety
/// Caller executes in an active module context and obeys GpuLease's final-Drop
/// context contract. In IRQ context a separately retained registration owner
/// must outlive this lease, or the lease must transfer to joined deferred work;
/// a final IRQ-context DMA cleanup is not supported. No hardware-ready guarantee
/// or GPU operation lock is granted. Never hold this registry lock across IO.
pub unsafe fn acquire(key: Key) -> Result<GpuLease, i32> {
    // SAFETY: `Locked::acquire` keeps `slot.gpu` live and prevents retirement while
    // `GpuLease::acquire_pinned` takes a pin; caller upholds `acquire`'s context/drop contract.
    unsafe {
        if !key.valid() {
            return Err(-22);
        }
        let mut lock = Locked::acquire();
        let slot = &lock.state().slots[key.index as usize];
        if slot.gpu.is_null() || slot.generation != key.generation {
            return Err(-19);
        }
        GpuLease::acquire_pinned(slot.gpu)
    }
}
/// # Safety
/// Exclusive probe owns the managed GPU's driver base and its same PCI lease.
/// Keep the base until retirement has returned. Pointers are trusted kernel
/// storage, not user input. out is independent writable Key storage, disjoint
/// from GPU/PCI/registry memory. Publishing is lifetime registration only.
/// Failure preserves out, including an existing retirement credential.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_publish(
    gpu: *mut KernelGpu,
    pci: *mut c_void,
    out: *mut Key,
) -> i32 {
    // SAFETY: caller upholds `nv_rs_gpu_registry_publish`'s pointer ownership and alignment
    // contract (null and alignment of `out` are also validated below), `GpuLease::acquire_pinned`
    // pins `gpu` while checking PCI/identity, and `Locked::acquire` serializes slot publication.
    unsafe {
        if gpu.is_null()
            || pci.is_null()
            || out.is_null()
            || !(out as usize).is_multiple_of(core::mem::align_of::<Key>())
        {
            return -22;
        }
        let lease = match GpuLease::acquire_pinned(gpu) {
            Ok(l) => l,
            Err(e) => return e,
        };
        if !lease.matches_pci(pci) {
            return -18;
        }
        let mut lock = Locked::acquire();
        if let Err(e) = lease.identity() {
            return e;
        }
        let state = lock.state();
        if state
            .slots
            .iter()
            .any(|s| s.gpu == gpu || (!s.gpu.is_null() && s.pci == pci))
        {
            return -17;
        }
        let Some(index) = state.slots.iter().position(|s| s.gpu.is_null()) else {
            return -28;
        };
        let generation = state.next_generation;
        let Some(next) = generation.checked_add(1) else {
            return -75;
        };
        state.next_generation = next;
        state.slots[index] = Slot {
            gpu,
            pci,
            generation,
        };
        ptr::write(
            out,
            Key {
                index: index as u32,
                reserved: 0,
                generation,
            },
        );
        0
    }
}
/// True when `generation` is currently published in the live PCI GPU registry.
pub(crate) fn is_generation_live(generation: u64) -> bool {
    if generation == 0 {
        return false;
    }
    let mut lock = Locked::acquire();
    lock.state()
        .slots
        .iter()
        .any(|s| !s.gpu.is_null() && s.generation == generation)
}

/// Returns the live registration generation for the first active PCI slot matching `pred`.
#[allow(dead_code)]
pub(crate) fn find_live_generation(mut pred: impl FnMut(*mut c_void) -> bool) -> Option<u64> {
    let mut lock = Locked::acquire();
    lock.state()
        .slots
        .iter()
        .find(|s| !s.gpu.is_null() && !s.pci.is_null() && pred(s.pci))
        .map(|s| s.generation)
}

/// # Safety
/// Caller retains the managed driver base and passes a valid, readable pointer
/// to initialized `Key` storage in `key` (or null, which is rejected).
/// Hardware/IRQ/deferred users must be quiesced before base release, as for
/// owner_remove. This makes the GPU removed and unpublishes its key under one
/// registry lock; it does not free the base.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_gpu_registry_retire(gpu: *mut KernelGpu, key: *const Key) -> i32 {
    // SAFETY: caller upholds `nv_rs_gpu_registry_retire`'s contract (`gpu` is a live driver
    // base and non-null `key` points to readable `Key` storage; nullness and alignment are
    // checked below); `Locked::acquire` serializes slot removal and `nv_rs_gpu_mark_removed`.
    unsafe {
        if gpu.is_null()
            || key.is_null()
            || !(key as usize).is_multiple_of(core::mem::align_of::<Key>())
        {
            return -22;
        }
        let key = ptr::read(key);
        if !key.valid() {
            return -22;
        }
        let mut lock = Locked::acquire();
        let slot = &mut lock.state().slots[key.index as usize];
        if slot.gpu != gpu || slot.generation != key.generation {
            return -19;
        }
        gpu::nv_rs_gpu_mark_removed(gpu);
        *slot = Slot::EMPTY;
        0
    }
}
const _: () = assert!(core::mem::size_of::<Key>() == 16);

#[cfg(all(test, feature = "host", not(nv_rs_edu_guest)))]
pub(crate) use tests::with_test_published_gpu;

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{
        nv_rs_gpu_mark_removed, nv_rs_gpu_prepare_owned, nv_rs_gpu_release_driver,
        nv_rs_gpu_set_probe_identity, ProbeInfo,
    };
    use core::mem::MaybeUninit;
    use std::boxed::Box;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
    }

    unsafe extern "C" fn noop_owner(_owner: *mut c_void) {}

    struct MockGpu {
        pci: *mut c_void,
        storage: Option<Box<MaybeUninit<KernelGpu>>>,
        published_key: Option<Key>,
        removed: bool,
    }

    #[cfg(not(nv_rs_edu_guest))]
    pub(crate) fn with_test_published_gpu(run: impl FnOnce(*mut c_void, u64)) {
        let mut gpu = MockGpu::new(0x7c);
        let key = gpu.publish().unwrap();
        run(gpu.pci, key.generation());
    }

    impl MockGpu {
        fn new(bus: u32) -> Self {
            // SAFETY: Creates an isolated mock PCI device for unit tests.
            let pci = unsafe { fixture_pci_create() };
            assert!(!pci.is_null());
            let mut storage = Box::new(MaybeUninit::<KernelGpu>::uninit());
            let info = ProbeInfo {
                vendor: 0x10de,
                device: 0x1db5,
                subvendor: 0x10de,
                subdevice: 0x1249,
                boot0: 0x1400_00a1,
                boot1: 0,
                boot42: 0x1400_00a1,
            };
            // SAFETY: `storage` is pinned in a Box for the lifetime of `MockGpu`; `pci` is valid.
            let rc = unsafe {
                nv_rs_gpu_prepare_owned(
                    pci,
                    &info,
                    storage.as_mut_ptr(),
                    pci,
                    Some(noop_owner),
                    Some(noop_owner),
                    Some(fixture_gpu_owner_lock),
                    Some(fixture_gpu_owner_unlock),
                )
            };
            assert_eq!(rc, 0, "nv_rs_gpu_prepare_owned failed: {rc}");
            // SAFETY: `storage` was initialized by `nv_rs_gpu_prepare_owned` above.
            unsafe { nv_rs_gpu_set_probe_identity(storage.as_mut_ptr(), 0, bus, 0, 0, 0) };
            Self {
                pci,
                storage: Some(storage),
                published_key: None,
                removed: false,
            }
        }

        fn gpu_ptr(&mut self) -> *mut KernelGpu {
            self.storage
                .as_mut()
                .expect("MockGpu storage live")
                .as_mut_ptr()
        }

        fn lease(&mut self) -> GpuLease {
            // SAFETY: `storage` holds a prepared `KernelGpu` alive for `self`.
            unsafe { GpuLease::acquire_pinned(self.gpu_ptr()) }.expect("acquire mock GPU lease")
        }

        fn publish(&mut self) -> Result<Key, i32> {
            let mut key = Key::invalid();
            // SAFETY: `storage` and `pci` are owned by `self` and `key` is aligned stack storage.
            let rc = unsafe { nv_rs_gpu_registry_publish(self.gpu_ptr(), self.pci, &mut key) };
            if rc == 0 {
                self.published_key = Some(key);
                Ok(key)
            } else {
                Err(rc)
            }
        }

        fn retire(&mut self, key: Key) -> i32 {
            // SAFETY: `storage` is live and `key` is aligned stack storage.
            let rc = unsafe { nv_rs_gpu_registry_retire(self.gpu_ptr(), &key) };
            if rc == 0 {
                self.published_key = None;
                self.removed = true;
            }
            rc
        }
    }

    impl Drop for MockGpu {
        fn drop(&mut self) {
            if let Some(key) = self.published_key.take() {
                // SAFETY: Retires any published slot so global `REGISTRY` stays clean on panic.
                let retire_rc = unsafe { nv_rs_gpu_registry_retire(self.gpu_ptr(), &key) };
                if retire_rc != 0 {
                    // Keep backing storage alive if the registry still holds a reference.
                    if let Some(storage) = self.storage.take() {
                        core::mem::forget(storage);
                    }
                    if !std::thread::panicking() {
                        panic!("nv_rs_gpu_registry_retire failed in Drop: {retire_rc}");
                    }
                    return;
                }
                self.removed = true;
            }
            if !self.removed {
                self.removed = true;
                // SAFETY: Marks `KernelGpu` removed before releasing its PCI backing.
                unsafe { nv_rs_gpu_mark_removed(self.gpu_ptr()) };
            }
            // SAFETY: Releases the single driver reference acquired by `nv_rs_gpu_prepare_owned`,
            // marks the PCI fixture removed, and closes it with no remaining references.
            let close_rc = unsafe {
                nv_rs_gpu_release_driver(self.gpu_ptr());
                fixture_pci_remove(self.pci);
                fixture_pci_close(self.pci)
            };
            if close_rc != 0 {
                if let Some(storage) = self.storage.take() {
                    core::mem::forget(storage);
                }
                if !std::thread::panicking() {
                    panic!("fixture_pci_close failed: {close_rc}");
                }
            }
        }
    }

    #[test]
    fn publish_retire_and_acquire_validate_pointers_alignment_and_pci_identity() {
        assert_eq!(Key::invalid().index(), u32::MAX);
        assert_eq!(Key::invalid().generation(), 0);
        // SAFETY: Rejects invalid key before touching any slot.
        assert_eq!(unsafe { acquire(Key::invalid()).err() }, Some(-22));
        assert!(!is_generation_live(0));

        let mut gpu_a = MockGpu::new(0x41);
        let gpu_b = MockGpu::new(0x42);
        let sentinel_before = Key {
            index: 7,
            reserved: 0x55aa_1234,
            generation: 99,
        };
        let mut sentinel = sentinel_before;
        let mut aligned_buf = [Key::invalid(); 2];
        // Offset a `Key`-aligned mutable buffer by one byte so both pointers are guaranteed misaligned.
        let unaligned_key_mut = aligned_buf
            .as_mut_ptr()
            .cast::<u8>()
            .wrapping_add(1)
            .cast::<Key>();
        let unaligned_key_const = unaligned_key_mut.cast_const();
        assert!(!unaligned_key_mut.is_aligned());

        // SAFETY: Exercises null/misaligned pointer rejection paths; invalid pointers are never dereferenced.
        unsafe {
            assert_eq!(
                nv_rs_gpu_registry_publish(ptr::null_mut(), gpu_a.pci, &mut sentinel),
                -22
            );
            assert_eq!(
                nv_rs_gpu_registry_publish(gpu_a.gpu_ptr(), ptr::null_mut(), &mut sentinel),
                -22
            );
            assert_eq!(
                nv_rs_gpu_registry_publish(gpu_a.gpu_ptr(), gpu_a.pci, ptr::null_mut()),
                -22
            );
            assert_eq!(
                nv_rs_gpu_registry_publish(gpu_a.gpu_ptr(), gpu_a.pci, unaligned_key_mut),
                -22
            );
            // Mismatched PCI token returns -18 and preserves `out`.
            assert_eq!(
                nv_rs_gpu_registry_publish(gpu_a.gpu_ptr(), gpu_b.pci, &mut sentinel),
                -18
            );
            assert_eq!(sentinel, sentinel_before);

            // Retire pointer/key validation.
            assert_eq!(nv_rs_gpu_registry_retire(ptr::null_mut(), &sentinel), -22);
            assert_eq!(nv_rs_gpu_registry_retire(gpu_a.gpu_ptr(), ptr::null()), -22);
            assert_eq!(
                nv_rs_gpu_registry_retire(gpu_a.gpu_ptr(), unaligned_key_const),
                -22
            );
            let invalid = Key::invalid();
            assert_eq!(nv_rs_gpu_registry_retire(gpu_a.gpu_ptr(), &invalid), -22);
            // Non-zero reserved field is rejected with -22.
            assert_eq!(nv_rs_gpu_registry_retire(gpu_a.gpu_ptr(), &sentinel), -22);
            // Valid-looking key for unpublished slot returns -19.
            let unpublished = Key {
                index: 7,
                reserved: 0,
                generation: 99,
            };
            assert_eq!(
                nv_rs_gpu_registry_retire(gpu_a.gpu_ptr(), &unpublished),
                -19
            );
        }
    }

    #[test]
    fn publish_lookup_acquire_retire_and_generation_reuse_lifecycle() {
        let mut gpu_a = MockGpu::new(0x43);
        let mut gpu_b = MockGpu::new(0x44);

        let lease_unpub = gpu_a.lease();
        assert_eq!(key_for(&lease_unpub), Err(-19));

        let key_a = gpu_a.publish().expect("publish gpu_a");
        assert!(key_a.index() < MAX_GPUS as u32);
        assert!(key_a.generation() > 0);

        // Duplicate publish of the same GPU returns -17 and preserves `out`.
        let dup_before = Key {
            index: 3,
            reserved: 0x1122_3344,
            generation: 123,
        };
        let mut dup_out = dup_before;
        // SAFETY: `gpu_a` and `dup_out` are valid aligned pointers; duplicate publish fails with -17.
        assert_eq!(
            unsafe { nv_rs_gpu_registry_publish(gpu_a.gpu_ptr(), gpu_a.pci, &mut dup_out) },
            -17
        );
        assert_eq!(dup_out, dup_before);

        // Lookups find the published slot and generation.
        assert_eq!(keys()[key_a.index() as usize], Some(key_a));
        assert_eq!(key_for(&lease_unpub), Ok(key_a));
        assert_eq!(generation_for_pci(gpu_a.pci), Some(key_a.generation()));
        assert!(is_generation_live(key_a.generation()));
        assert_eq!(
            find_live_generation(|p| p == gpu_a.pci),
            Some(key_a.generation())
        );

        // Acquiring by key yields a live lease matching gpu_a.
        // SAFETY: Host test context satisfies `acquire` contract; lease is dropped before `gpu_a`.
        let acquired = unsafe { acquire(key_a) }.expect("acquire published gpu_a");
        assert!(acquired.matches_pci(gpu_a.pci));
        assert_eq!(key_for(&acquired), Ok(key_a));

        // Retiring with a foreign GPU pointer fails with -19 and leaves gpu_a live.
        // SAFETY: `gpu_b` is live storage and `key_a` is aligned stack storage.
        assert_eq!(
            unsafe { nv_rs_gpu_registry_retire(gpu_b.gpu_ptr(), &key_a) },
            -19
        );
        assert!(is_generation_live(key_a.generation()));

        // Retiring gpu_a marks it removed, clears the slot, and invalidates key_a.
        assert_eq!(gpu_a.retire(key_a), 0);
        assert_eq!(keys()[key_a.index() as usize], None);
        assert_eq!(generation_for_pci(gpu_a.pci), None);
        assert!(!is_generation_live(key_a.generation()));
        assert_eq!(acquired.identity().err(), Some(-19));
        // SAFETY: Acquiring a retired key fails with -19.
        assert_eq!(unsafe { acquire(key_a).err() }, Some(-19));
        // Second retire on the same key returns -19.
        assert_eq!(gpu_a.retire(key_a), -19);
        drop(acquired);
        drop(lease_unpub);

        // Publishing gpu_b reuses the retired slot and advances generation strictly past key_a;
        // stale key_a must fail against the reused occupied slot.
        let key_b = gpu_b.publish().expect("publish gpu_b");
        assert_eq!(key_b.index(), key_a.index());
        assert!(key_b.generation() > key_a.generation());
        // SAFETY: Single-threaded host test owns all published `MockGpu` storage; `acquire` checks
        // slot generation before returning a lease.
        let stale_acquire = unsafe { acquire(key_a) };
        assert_eq!(stale_acquire.err(), Some(-19));
        assert_eq!(gpu_b.retire(key_b), 0);
    }
}
