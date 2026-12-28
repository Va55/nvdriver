//! Module-wide ordinary RM thread registry. GPU operations use scoped borrows
//! and may call back into the software manager after the admission lock drops.
use crate::{software_manager::Lock, thread_state::Registry};
use core::{
    cell::UnsafeCell,
    num::NonZeroU32,
    sync::atomic::{AtomicUsize, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{thread_timeout::Database, timeout::config};

unsafe extern "C" {
    fn nv_rs_thread_cpu_id_limit() -> u32;
}

struct Slot(UnsafeCell<Option<Registry>>);
// The manager mutex protects publication and acquisition. Borrowers retain the
// published registry at a stable address until their final release decrement.
unsafe impl Sync for Slot {}
static REGISTRY: Slot = Slot(UnsafeCell::new(None));
static BORROWERS: AtomicUsize = AtomicUsize::new(0);

pub fn initialize() -> Result<(), i32> {
    let _lock = Lock::acquire()?;
    let slot = REGISTRY.0.get();
    // SAFETY: `_lock` holds the module-lifetime mutex, preventing concurrent mutation of
    // `REGISTRY`; reading via a shared reference is sound even if active borrowers exist.
    if unsafe { &*slot }.is_some() {
        return Ok(());
    }
    // SAFETY: `nv_rs_thread_cpu_id_limit` returns the kernel CPU ID bound with no pointer args.
    let cpus = NonZeroU32::new(unsafe { nv_rs_thread_cpu_id_limit() }).ok_or(-22)?;
    let mut database = Database {
        setup_flags: 0,
        timeout_flags: 0,
        compute_ms: 0,
        non_compute_ms: 0,
        compute_gpu_mask: 0,
    };
    // Original Linux startup 049808 -> 059486(0x87). GPU initialization later
    // publishes the actual timeout mode and intervals to this same database.
    config::setup(&mut database, 0x87);
    let registry =
        Registry::new(database, cpus).map_err(
            |status| {
                if status == NvStatus(0x51) {
                    -12
                } else {
                    -22
                }
            },
        )?;
    // SAFETY: `_lock` is held and `slot` was observed as `None` above, so no borrowers exist
    // and writing `Some(registry)` has exclusive access to `REGISTRY`.
    unsafe { slot.write(Some(registry)) };
    Ok(())
}

struct Borrow;
impl Drop for Borrow {
    fn drop(&mut self) {
        BORROWERS.fetch_sub(1, Ordering::Release);
    }
}

/// Keeps the module-owned registry alive for the callback. The result type is
/// independent of the borrow lifetime, including any Entry created inside it.
pub fn with<R>(callback: impl FnOnce(&Registry) -> R) -> Result<R, i32> {
    let lock = Lock::acquire()?;
    // SAFETY: `lock` prevents `shutdown` from dropping `REGISTRY` until `_borrow` increments
    // `BORROWERS` below, keeping the shared `&Registry` valid for the duration of `callback`.
    let registry = unsafe { &*REGISTRY.0.get() }.as_ref().ok_or(-19)?;
    BORROWERS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            count.checked_add(1)
        })
        .map_err(|_| -75)?;
    let _borrow = Borrow;
    drop(lock);
    Ok(callback(registry))
}

pub fn shutdown() -> Result<(), i32> {
    let _lock = Lock::acquire()?;
    if BORROWERS.load(Ordering::Acquire) != 0 {
        return Err(-16);
    }
    // SAFETY: `_lock` excludes new borrows and the Acquire load of `BORROWERS == 0` synchronizes
    // with all prior `Borrow::drop` Release decrements, guaranteeing exclusive access to drop.
    unsafe { drop((&mut *REGISTRY.0.get()).take()) };
    Ok(())
}

/// Serializes the global timeout database read/modify/publish transaction
/// across GPU owners. The callback must not reenter the software manager.
pub fn with_configuration<R>(callback: impl FnOnce(&Registry) -> R) -> Result<R, i32> {
    let _lock = Lock::acquire()?;
    // SAFETY: `_lock` prevents concurrent `initialize`/`shutdown` mutations of `REGISTRY` for the
    // duration of `callback`, so taking a shared `&Registry` reference is sound.
    let registry = unsafe { &*REGISTRY.0.get() }.as_ref().ok_or(-19)?;
    Ok(callback(registry))
}
