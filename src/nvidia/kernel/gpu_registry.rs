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
