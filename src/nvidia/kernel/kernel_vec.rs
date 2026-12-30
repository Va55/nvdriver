//! Reusable `no_std` growable kernel slab (`KernelVec<T>`) backed by a kernel
//! [`Heap`]: `nv_rs_uvm_kvzalloc` / `nv_rs_uvm_kvfree` unless named otherwise.
//!
//! Elements are copied by [`copy_elements`], whose volatile stores keep LLVM from
//! emitting `memcpy`/`memmove` calls in `nvidia_rs.ko`. [`KernelVec::push_zeroed_with`]
//! zeroes with volatile stores, to avoid one of `memset`.
use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{self, MaybeUninit};
use core::{ptr, slice};

unsafe extern "C" {
    fn nv_rs_uvm_kvzalloc(size: usize) -> *mut c_void;
    fn nv_rs_uvm_kvfree(ptr: *mut c_void);
}

/// The kernel allocator a [`KernelVec`] grows in.
///
/// # Safety
/// [`KernelVec`] builds typed slices over what [`Heap::alloc`] returns and
/// copies into it unchecked, and [`AutoKernelVec`] may be dropped on another
/// thread than the one that allocated. An implementation must guarantee:
/// - `alloc(bytes)` returns null or a block of `bytes` zero-filled bytes,
///   aligned to at least 8 bytes, that nothing else uses until it is passed
///   to [`Heap::free`] of the same heap;
/// - `free` releases such a block from any thread.
///
/// [`KernelVec`] still refuses a block that is not aligned for its `T`.
pub unsafe trait Heap {
    /// Capacity of the first allocation.
    const INITIAL_CAP: usize;
    /// Zeroed memory of `bytes` bytes, or null.
    fn alloc(bytes: usize) -> *mut c_void;
    /// # Safety
    /// `pointer` came from [`Heap::alloc`] of the same heap and is not used again.
    unsafe fn free(pointer: *mut c_void);
}

/// `nv_rs_uvm_kvzalloc` / `nv_rs_uvm_kvfree`.
pub struct UvmHeap;
// SAFETY: `kvzalloc(GFP_KERNEL)` returns exclusive zeroed memory or NULL,
// aligned to at least `ARCH_KMALLOC_MINALIGN` (8) or a page; `kvfree` takes it
// from any thread.
unsafe impl Heap for UvmHeap {
    const INITIAL_CAP: usize = 8;
    #[inline]
    fn alloc(bytes: usize) -> *mut c_void {
        // SAFETY: returns zeroed `kvzalloc` memory or NULL on OOM.
        unsafe { nv_rs_uvm_kvzalloc(bytes) }
    }
    #[inline]
    unsafe fn free(pointer: *mut c_void) {
        // SAFETY: Caller upholds `Heap::free` (`pointer` came from `UvmHeap::alloc` /
        // `nv_rs_uvm_kvzalloc` and is not used again).
        unsafe { nv_rs_uvm_kvfree(pointer) }
    }
}

/// Copies `count` elements with their padding, in words of the alignment of `T` (at most 8 bytes).
///
/// The stores are volatile, because LLVM turns a loop of plain ones into a call of `memcpy`, which
/// the kernel object must not contain. The words are `MaybeUninit`, because padding is not
/// initialized. A copy of such a word preserves each of its bytes, initialized or not, and the
/// provenance of a pointer, since the integers have no padding (`MaybeUninit`, "Validity").
///
/// # Safety
/// `src` must be valid for reads and `dst` for writes of `count` elements. Both must be aligned
/// for `T`, and they must not overlap.
#[inline(always)]
unsafe fn copy_elements<T>(dst: *mut T, src: *const T, count: usize) {
    #[inline(always)]
    unsafe fn copy_words<T, W>(dst: *mut T, src: *const T, count: usize) {
        let dst = dst.cast::<MaybeUninit<W>>();
        let src = src.cast::<MaybeUninit<W>>();
        for i in 0..count * (mem::size_of::<T>() / mem::size_of::<W>()) {
            // SAFETY: word `i` is inside the elements, and `W` needs no more alignment than `T`.
            unsafe { ptr::write_volatile(dst.add(i), ptr::read(src.add(i))) };
        }
    }
    // The size of a type is a multiple of its alignment, so whole words cover it.
    // SAFETY: the caller's guarantees.
    unsafe {
        match mem::align_of::<T>() {
            1 => copy_words::<T, u8>(dst, src, count),
            2 => copy_words::<T, u16>(dst, src, count),
            4 => copy_words::<T, u32>(dst, src, count),
            _ => copy_words::<T, u64>(dst, src, count),
        }
    }
}

/// Growable kernel-heap array with zero static BSS footprint.
pub struct KernelVec<T, H: Heap = UvmHeap> {
    ptr: *mut T,
    len: usize,
    cap: usize,
    heap: PhantomData<H>,
}

impl<T> KernelVec<T> {
    pub const fn new() -> Self {
        Self::empty()
    }
}

impl<T, H: Heap> KernelVec<T, H> {
    pub const fn empty() -> Self {
        Self {
            ptr: ptr::null_mut(),
            len: 0,
            cap: 0,
            heap: PhantomData,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    #[allow(dead_code)]
    pub fn cap(&self) -> usize {
        self.cap
    }

    #[inline]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[T] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` points to `self.cap >= self.len` initialized elements
            // allocated via `H::alloc`.
            unsafe { slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        if self.ptr.is_null() || self.len == 0 {
            &mut []
        } else {
            // SAFETY: exclusive `&mut self`; `self.ptr` holds `self.len` initialized elements.
            unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    #[inline]
    pub fn iter(&self) -> slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    #[inline]
    pub fn iter_mut(&mut self) -> slice::IterMut<'_, T> {
        self.as_mut_slice().iter_mut()
    }

    /// Grows the backing buffer until `self.cap >= required`, doubling capacity each step
    /// (starting from `H::INITIAL_CAP`) and copying existing elements.
    /// Returns `false` if allocation fails, `size_of::<T>() == 0`, or size arithmetic overflows.
    #[inline(never)]
    fn grow_to(&mut self, required: usize) -> bool {
        if self.cap >= required {
            return true;
        }
        let elem_size = mem::size_of::<T>();
        if elem_size == 0 {
            return false;
        }
        let mut new_cap = if self.cap == 0 {
            H::INITIAL_CAP
        } else {
            self.cap
        };
        while new_cap < required {
            new_cap = match new_cap.checked_mul(2) {
                Some(c) => c,
                None => required,
            };
        }
        let Some(new_bytes) = new_cap.checked_mul(elem_size) else {
            return false;
        };
        let new_raw = H::alloc(new_bytes);
        if new_raw.is_null() {
            return false;
        }
        if !new_raw.cast::<T>().is_aligned() {
            // SAFETY: `new_raw` came from `H::alloc` and is not used again.
            unsafe { H::free(new_raw) };
            return false;
        }
        if !self.ptr.is_null() && self.len > 0 {
            // SAFETY: the old block holds `self.len` elements, and the new one has room for more
            // and is aligned for `T`; allocations are disjoint.
            unsafe { copy_elements(new_raw.cast::<T>(), self.ptr, self.len) };
        }
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `H::alloc`.
            unsafe { H::free(self.ptr.cast()) };
        }
        self.ptr = new_raw.cast::<T>();
        self.cap = new_cap;
        true
    }

    /// Ensures capacity for at least one additional element, doubling capacity on growth.
    /// Returns `false` if allocation fails or overflows.
    #[inline(never)]
    pub fn reserve_one(&mut self) -> bool {
        #[cfg(test)]
        test_oom::RESERVE_ONE_CALLS.with(|n| n.set(n.get() + 1));
        let Some(required) = self.len.checked_add(1) else {
            return false;
        };
        self.grow_to(required)
    }

    /// Ensures capacity for at least `additional` more elements beyond `self.len`.
    /// Returns `false` if allocation fails or overflows.
    #[inline(never)]
    #[allow(dead_code)]
    pub fn reserve(&mut self, additional: usize) -> bool {
        let Some(required) = self.len.checked_add(additional) else {
            return false;
        };
        self.grow_to(required)
    }

    /// Appends `value` to the end of the slab, growing if needed, and returns its index.
    ///
    /// While there is room, an element that fits in two registers is stored without a call. The copy
    /// of a larger one stays out of the callers.
    #[inline(always)]
    pub fn push(&mut self, value: T) -> Option<usize> {
        if mem::size_of::<T>() <= 2 * mem::size_of::<usize>() && self.len < self.cap {
            // SAFETY: just checked.
            Some(unsafe { self.append(value) })
        } else {
            self.push_slow(value)
        }
    }

    #[inline(never)]
    fn push_slow(&mut self, value: T) -> Option<usize> {
        // Large elements come here even with space. Keep their copy out
        // of the caller and enter the growth path only for a full slab.
        if self.len >= self.cap && !self.reserve_one() {
            return None;
        }
        // SAFETY: len < cap on entry or reserve_one made room.
        Some(unsafe { self.append(value) })
    }

    /// # Safety
    /// `self.len < self.cap`.
    #[inline(always)]
    unsafe fn append(&mut self, value: T) -> usize {
        let idx = self.len;
        // SAFETY: `idx < self.cap`, so the slot is inside the allocation, and `value` is a live
        // local outside of it.
        unsafe { copy_elements(self.ptr.add(idx), &value, 1) };
        mem::forget(value);
        self.len = idx + 1;
        idx
    }

    /// Reserves one slot and runs `init` to initialize it in place before incrementing `len`,
    /// avoiding large stack temporaries and LLVM `memset`/`memcpy` libcalls.
    ///
    /// # Safety
    /// `init` must fully initialize the `T` at the provided pointer before returning.
    #[inline(never)]
    #[allow(dead_code)]
    pub unsafe fn push_with(&mut self, init: impl FnOnce(*mut T)) -> Option<usize> {
        if !self.reserve_one() {
            return None;
        }
        let idx = self.len;
        // SAFETY: `idx < self.cap` and `self.ptr` is valid for `self.cap` elements.
        let dst = unsafe { self.ptr.add(idx) };
        init(dst);
        self.len += 1;
        Some(idx)
    }

    /// Appends a new element initialized in place on volatile-zeroed backing storage (no
    /// by-value stack copy, so large structs never lower to `memcpy`/`memset` in kernel objects).
    ///
    /// # Safety
    /// `init` must leave a valid, initialized `T` in the passed `MaybeUninit<T>` slot before
    /// returning (zero-initialization alone is only valid for types whose all-zero bit pattern is
    /// a valid `T`).
    #[inline(never)]
    #[allow(dead_code)]
    pub unsafe fn push_zeroed_with(
        &mut self,
        init: impl FnOnce(&mut MaybeUninit<T>),
    ) -> Option<usize> {
        if !self.reserve_one() {
            return None;
        }
        let idx = self.len;
        let elem_size = mem::size_of::<T>();
        // SAFETY: `idx < self.cap` and `self.ptr` is valid for `self.cap` elements.
        let dst = unsafe { self.ptr.add(idx) }.cast::<u8>();
        for i in 0..elem_size {
            // SAFETY: writing zero to every byte of the freshly reserved slot.
            unsafe {
                ptr::write_volatile(dst.add(i), 0);
            }
        }
        // SAFETY: `self.ptr.add(idx)` is properly aligned and exclusive for `MaybeUninit<T>`.
        let slot = unsafe { &mut *self.ptr.add(idx).cast::<MaybeUninit<T>>() };
        init(slot);
        self.len += 1;
        Some(idx)
    }

    /// Resets the logical length to 0 while keeping the allocated backing buffer and capacity.
    /// Caller is responsible for releasing any resources owned by elements first.
    #[inline]
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Frees the backing kernel allocation and resets length/capacity to 0.
    /// Caller is responsible for releasing any resources owned by elements first.
    pub fn clear_and_free(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `H::alloc`.
            unsafe { H::free(self.ptr.cast()) };
        }
        self.ptr = ptr::null_mut();
        self.len = 0;
        self.cap = 0;
    }

    /// Reallocates backing storage to `new_cap` zero-initialized slots and populates it via
    /// `fill(old_slice, new_slice) -> Option<new_len>`. On allocation failure or `None`,
    /// preserves the existing buffer untouched and returns `false`.
    ///
    /// # Safety
    /// The all-zero byte pattern must represent a valid initialized `T` (e.g. POD slot structs),
    /// and `T` must not require `Drop` on discarded elements.
    #[inline(never)]
    pub unsafe fn reallocate_zeroed_with(
        &mut self,
        new_cap: usize,
        fill: impl FnOnce(&[T], &mut [T]) -> Option<usize>,
    ) -> bool {
        let elem_size = mem::size_of::<T>();
        if new_cap == 0 || elem_size == 0 {
            return false;
        }
        let Some(new_bytes) = new_cap.checked_mul(elem_size) else {
            return false;
        };
        let new_raw = H::alloc(new_bytes);
        if new_raw.is_null() {
            return false;
        }
        struct RawGuard<H: Heap>(*mut c_void, PhantomData<H>);
        impl<H: Heap> Drop for RawGuard<H> {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` came from `H::alloc` and was not transferred to `self`.
                    unsafe { H::free(self.0) };
                }
            }
        }
        let mut guard = RawGuard::<H>(new_raw, PhantomData);
        if !guard.0.cast::<T>().is_aligned() {
            return false;
        }
        // SAFETY: `H::alloc` returns `new_bytes` zeroed bytes aligned for `T`, and caller
        // guarantees all-zero bytes are a valid initialized `T`.
        let new_slice = unsafe { slice::from_raw_parts_mut(guard.0.cast::<T>(), new_cap) };
        let Some(new_len) = fill(self.as_slice(), new_slice) else {
            return false;
        };
        let committed = mem::replace(&mut guard.0, ptr::null_mut());
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `H::alloc`.
            unsafe { H::free(self.ptr.cast()) };
        }
        self.ptr = committed.cast::<T>();
        self.len = new_len.min(new_cap);
        self.cap = new_cap;
        true
    }

    /// Resets `len` to 0 while keeping the allocated buffer for reuse.
    #[inline]
    pub fn clear_len(&mut self) {
        self.len = 0;
    }

    /// Ensures capacity for at least `min_cap` elements without modifying `len`.
    #[inline(never)]
    pub fn reserve_total(&mut self, min_cap: usize) -> bool {
        self.grow_to(min_cap)
    }

    #[inline(never)]
    pub fn retain_unordered(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        for i in (0..self.len).rev() {
            // SAFETY: `i < self.len <= self.cap`, so `self.ptr.add(i)` is within the live allocation.
            let entry = unsafe { self.ptr.add(i) };
            // SAFETY: `entry` points to an initialized element and `&mut self` guarantees exclusivity.
            if unsafe { keep(&mut *entry) } {
                continue;
            }
            self.len -= 1;
            // SAFETY: `self.len` was just decremented from `<= self.cap`, so this slot is in bounds.
            let removed = unsafe { self.ptr.add(self.len) };
            if entry != removed {
                let entry = entry.cast::<MaybeUninit<u8>>();
                let removed = removed.cast::<MaybeUninit<u8>>();
                for byte in 0..mem::size_of::<T>() {
                    // SAFETY: `entry` and `removed` are distinct initialized `T` slots inside
                    // `self.ptr[..self.cap]`; swapping `MaybeUninit<u8>` bytes preserves validity,
                    // padding, and pointer provenance while avoiding `memcpy`/`memmove`.
                    unsafe {
                        let saved = ptr::read_volatile(entry.add(byte));
                        ptr::write_volatile(entry.add(byte), ptr::read_volatile(removed.add(byte)));
                        ptr::write_volatile(removed.add(byte), saved);
                    }
                }
            }
            // SAFETY: `removed` holds the evicted initialized element (either originally at the
            // tail or swapped there from `entry`), and `self.len` was already decremented.
            unsafe { ptr::drop_in_place(removed) };
        }
    }

    /// Pops and returns the last element.
    #[inline(never)]
    pub fn pop_owned(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let idx = self.len - 1;
        let mut out = MaybeUninit::<T>::uninit();
        // SAFETY: `idx < self.len <= self.cap`, and `out` is a local outside of the allocation.
        unsafe { copy_elements(out.as_mut_ptr(), self.ptr.add(idx), 1) };
        self.len = idx;
        // SAFETY: the initialized element at `idx` was copied whole.
        Some(unsafe { out.assume_init() })
    }
}

impl<T: Copy, H: Heap> KernelVec<T, H> {
    /// Pops and returns the last element, if non-empty.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        self.pop_owned()
    }

    /// Retains only elements satisfying `keep`, preserving order in-place without
    /// reallocating or emitting `memcpy`/`memmove` relocations.
    #[inline(never)]
    pub fn retain<F: FnMut(&T) -> bool>(&mut self, mut keep: F) {
        if self.ptr.is_null() || self.len == 0 {
            return;
        }
        let elem_size = mem::size_of::<T>();
        if elem_size == 0 {
            return;
        }
        let mut write = 0usize;
        for read in 0..self.len {
            // SAFETY: `read < self.len <= self.cap` and `self.ptr` is valid.
            let keep_elem = unsafe { keep(&*self.ptr.add(read)) };
            if keep_elem {
                if write != read {
                    // SAFETY: `write < read < self.len <= self.cap`, so source and destination
                    // slots are disjoint within `self.ptr[..self.cap]`.
                    unsafe { copy_elements(self.ptr.add(write), self.ptr.add(read), 1) };
                }
                write += 1;
            }
        }
        self.len = write;
    }
}

/// Scope-guarded [`KernelVec`] that frees its kernel allocation when dropped.
pub struct AutoKernelVec<T, H: Heap = UvmHeap>(pub KernelVec<T, H>);

// SAFETY: the vector owns its allocation alone, as `Vec<T>` does; elements
// are reached only through `&self`/`&mut self`, and the `Heap` contract lets
// any thread free the block.
unsafe impl<T: Send, H: Heap> Send for AutoKernelVec<T, H> {}
unsafe impl<T: Sync, H: Heap> Sync for AutoKernelVec<T, H> {}

impl<T> AutoKernelVec<T> {
    pub const fn new() -> Self {
        Self::empty()
    }
}

impl<T, H: Heap> AutoKernelVec<T, H> {
    pub const fn empty() -> Self {
        Self(KernelVec::empty())
    }

    pub fn clear(&mut self) {
        let len = mem::take(&mut self.0.len);
        if len != 0 && mem::needs_drop::<T>() {
            // SAFETY: `len != 0` guarantees `self.0.ptr` is non-null and holds `len` initialized
            // elements; `self.0.len` was already zeroed above so elements are dropped at most once.
            unsafe { ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.0.ptr, len)) };
        }
    }
}

impl<T, H: Heap> Drop for AutoKernelVec<T, H> {
    fn drop(&mut self) {
        self.clear();
        self.0.clear_and_free();
    }
}

/// Types for which the all-zero bit pattern is a valid value.
///
/// # Safety
/// Every field must accept zero bytes (integers, `bool`, nullable pointers).
pub unsafe trait Zeroable {}
// SAFETY: every bit pattern is a valid `usize`.
unsafe impl Zeroable for usize {}

impl<T: Zeroable> KernelVec<T> {
    /// Allocates `count` zeroed elements. Returns `None` on zero length, overflow, or OOM.
    #[inline(never)]
    pub fn new_zeroed(count: usize) -> Option<Self> {
        if count == 0 {
            return None;
        }
        // `kvzalloc` aligns to at least 8 bytes.
        const { assert!(mem::align_of::<T>() <= 8) };
        let bytes = count.checked_mul(mem::size_of::<T>())?;
        // Zeroed memory or NULL on OOM, and zero is a valid `T`.
        let raw = UvmHeap::alloc(bytes);
        if raw.is_null() {
            return None;
        }
        Some(Self {
            ptr: raw.cast::<T>(),
            len: count,
            cap: count,
            heap: PhantomData,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_oom {
    use core::cell::Cell;

    std::thread_local! {
        static FAIL_REMAINING: Cell<Option<usize>> = const { Cell::new(None) };
        static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
        static FREE_COUNT: Cell<usize> = const { Cell::new(0) };
        static ALLOC_ATTEMPTS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static RESERVE_ONE_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn reset_attempts() {
        ALLOC_ATTEMPTS.with(|cell| cell.set(0));
    }

    pub(crate) fn attempts() -> usize {
        ALLOC_ATTEMPTS.with(Cell::get)
    }

    pub(crate) fn should_fail() -> bool {
        ALLOC_ATTEMPTS.with(|cell| cell.set(cell.get() + 1));
        FAIL_REMAINING.with(|cell| cell.get() == Some(0))
    }

    pub(crate) fn record_success() {
        FAIL_REMAINING.with(|cell| cell.set(cell.get().map(|remaining| remaining - 1)));
        ALLOC_COUNT.with(|cell| cell.set(cell.get().saturating_add(1)));
    }

    pub(crate) fn record_free() {
        FREE_COUNT.with(|cell| cell.set(cell.get().saturating_add(1)));
    }

    pub(crate) fn alloc_free_counts() -> (usize, usize) {
        (
            ALLOC_COUNT.with(|cell| cell.get()),
            FREE_COUNT.with(|cell| cell.get()),
        )
    }

    pub(crate) struct FailAfterGuard(Option<usize>);

    impl FailAfterGuard {
        /// Fails all `nv_rs_uvm_kvzalloc` calls on the current thread after `succeed_count`
        /// allocations succeed, restoring the prior state on drop.
        pub(crate) fn fail_after(succeed_count: usize) -> Self {
            let prev = FAIL_REMAINING.with(|cell| cell.replace(Some(succeed_count)));
            Self(prev)
        }
    }

    impl Drop for FailAfterGuard {
        fn drop(&mut self) {
            FAIL_REMAINING.with(|cell| cell.set(self.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{Layout, alloc_zeroed, dealloc};

    const HDR: usize = mem::size_of::<usize>() * 2;
    const INITIAL_CAP: usize = UvmHeap::INITIAL_CAP;

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_uvm_kvzalloc(size: usize) -> *mut c_void {
        if size == 0 {
            return ptr::null_mut();
        }
        let Some(total) = size.checked_add(HDR) else {
            return ptr::null_mut();
        };
        let Ok(layout) = Layout::from_size_align(total, 16) else {
            return ptr::null_mut();
        };
        if test_oom::should_fail() {
            return ptr::null_mut();
        }
        let raw = unsafe { alloc_zeroed(layout) };
        if raw.is_null() {
            return ptr::null_mut();
        }
        test_oom::record_success();
        unsafe {
            *(raw.cast::<usize>()) = total;
            raw.add(HDR).cast::<c_void>()
        }
    }

    #[unsafe(no_mangle)]
    extern "C" fn nv_rs_uvm_kvfree(p: *mut c_void) {
        if p.is_null() {
            return;
        }
        test_oom::record_free();
        unsafe {
            let base = p.cast::<u8>().sub(HDR);
            let total = *(base.cast::<usize>());
            let layout = Layout::from_size_align_unchecked(total, 16);
            dealloc(base, layout);
        }
    }

    #[test]
    fn new_zeroed_gives_zeroes_or_nothing() {
        let mut v = KernelVec::<usize>::new_zeroed(5).unwrap();
        assert_eq!((v.as_slice(), v.cap()), (&[0usize; 5][..], 5));
        v.clear_and_free();
        assert!(KernelVec::<usize>::new_zeroed(0).is_none());
        // the byte count does not fit
        assert!(KernelVec::<usize>::new_zeroed(usize::MAX / mem::size_of::<usize>() + 2).is_none());
        let _oom = test_oom::FailAfterGuard::fail_after(0);
        assert!(KernelVec::<usize>::new_zeroed(5).is_none());
    }

    #[test]
    fn reserve_grows_when_spare_capacity_is_smaller_than_additional() {
        let mut v: KernelVec<(u64, u64)> = KernelVec::new();
        assert!(v.reserve(1));
        assert_eq!(v.len(), 0);
        assert_eq!(v.cap(), INITIAL_CAP);

        // Regression for PRRT_kwDOV-kH5s7AV85H: `0 < cap - len < additional` (`len=0, cap=8, add=9`)
        // previously looped forever because `reserve_one` returned early when `len < cap`.
        assert!(v.reserve(INITIAL_CAP + 1));
        assert!(v.cap() >= INITIAL_CAP + 1);
        assert_eq!(v.len(), 0);

        for i in 0..(INITIAL_CAP as u64 + 2) {
            assert_eq!(v.push((i + 1, i + 100)), Some(i as usize));
        }
        assert_eq!(v.len(), INITIAL_CAP + 2);
        let cap_before_clear = v.cap();
        assert!(v.reserve(cap_before_clear));
        assert!(v.cap() >= v.len() + cap_before_clear);
        for (i, &(a, b)) in v.as_slice().iter().enumerate() {
            assert_eq!((a, b), (i as u64 + 1, i as u64 + 100));
        }

        // `clear` keeps reserved capacity; overflow returns `false`.
        let cap_kept = v.cap();
        v.clear();
        assert_eq!(v.len(), 0);
        assert_eq!(v.cap(), cap_kept);
        assert!(!v.reserve(usize::MAX));

        v.clear_and_free();
        assert_eq!(v.len(), 0);
        assert_eq!(v.cap(), 0);
    }

    #[test]
    fn auto_vec_clear_drops_entries_and_keeps_capacity() {
        struct Tracked<'a>(&'a std::cell::Cell<u8>);

        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = std::cell::Cell::new(0);
        let mut entries = AutoKernelVec::new();
        assert_eq!(entries.0.push(Tracked(&drops)), Some(0));
        let cap = entries.0.cap();

        entries.clear();
        assert_eq!(drops.get(), 1);
        assert!(entries.0.is_empty());
        assert_eq!(entries.0.cap(), cap);

        assert_eq!(entries.0.push(Tracked(&drops)), Some(0));
        drop(entries);
        assert_eq!(drops.get(), 2);
    }

    /// [`UvmHeap`] with 16 guard bytes behind each block, checked when it is freed.
    struct GuardedHeap;
    const GUARD: [u8; 16] = [0xa5; 16];
    // SAFETY: a `UvmHeap` block, of which the first 16 bytes and the last 16 are not given out.
    unsafe impl Heap for GuardedHeap {
        const INITIAL_CAP: usize = 4;
        fn alloc(bytes: usize) -> *mut c_void {
            let block = UvmHeap::alloc(bytes + 32).cast::<u8>();
            assert!(!block.is_null());
            // SAFETY: the block has room for the size (16 bytes), the `bytes` to give out and the
            // guard, and `UvmHeap` aligns it for a `usize`.
            unsafe {
                block.cast::<usize>().write(bytes);
                block
                    .add(16 + bytes)
                    .cast::<[u8; 16]>()
                    .write_unaligned(GUARD);
                block.add(16).cast()
            }
        }
        unsafe fn free(pointer: *mut c_void) {
            // SAFETY: the caller passes a pointer that `alloc` returned, once. So the block begins 16
            // bytes before it, with the size, and the guard follows the `bytes`.
            unsafe {
                let block = pointer.cast::<u8>().sub(16);
                let bytes = block.cast::<usize>().read();
                assert_eq!(
                    block.add(16 + bytes).cast::<[u8; 16]>().read_unaligned(),
                    GUARD
                );
                UvmHeap::free(block.cast());
            }
        }
    }

    /// Every way an element is copied gives what `Vec` gives, and writes nothing behind the block.
    #[track_caller]
    fn matches_vec<T: Copy + PartialEq + core::fmt::Debug>(
        size_align: (usize, usize),
        element: fn(u8) -> T,
    ) {
        assert_eq!((mem::size_of::<T>(), mem::align_of::<T>()), size_align);
        let mut entries = AutoKernelVec::<T, GuardedHeap>::empty();
        let mut model = std::vec::Vec::new();
        for i in 1..=65 {
            assert_eq!(entries.0.push(element(i)), Some(model.len()));
            model.push(element(i));
            assert_eq!(entries.0.as_slice(), model);
        }
        assert_eq!(entries.0.pop_owned(), model.pop());
        let keep = || {
            let mut visited = 0;
            move |_: &T| {
                visited += 1;
                visited % 3 != 1
            }
        };
        entries.0.retain(keep());
        model.retain(keep());
        assert_eq!(entries.0.as_slice(), model);
        while let Some(last) = model.pop() {
            assert_eq!(entries.0.pop_owned(), Some(last));
        }
        assert_eq!(entries.0.pop_owned(), None);
    }

    #[test]
    fn elements_of_every_layout_are_copied_whole() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[repr(C)]
        struct Padded<A, B>(A, B, A);
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[repr(C, align(16))]
        struct Aligned(u64, u8);

        matches_vec((1, 1), |i| i);
        matches_vec((3, 1), |i| [i, !i, 7]);
        matches_vec((200, 1), |i| [i; 200]);
        matches_vec((2, 2), |i| u16::from(i) << 7);
        matches_vec((6, 2), |i| Padded(i, u16::from(i) << 7, !i));
        matches_vec((4, 4), |i| u32::from(i) << 23);
        matches_vec((12, 4), |i| Padded(i, u32::from(i) << 23, !i));
        matches_vec((300, 4), |i| [u32::from(i) << 23; 75]);
        matches_vec((8, 8), |i| u64::from(i) << 55);
        matches_vec((16, 8), |i| (u64::from(i) << 55, !u64::from(i)));
        matches_vec((16, 8), |i| (i % 2 == 0).then_some(u64::from(i) << 55));
        matches_vec((24, 8), |i| Padded(i, u64::from(i) << 55, !i));
        matches_vec((40, 8), |i| [u64::from(i) << 55, 1, 2, 3, !u64::from(i)]);
        matches_vec((400, 8), |i| [u64::from(i) << 55; 50]);
        matches_vec((16, 16), |i| Aligned(u64::from(i) << 55, i));
        matches_vec((48, 16), |i| Padded(i, Aligned(u64::from(i) << 55, i), !i));
    }

    /// A refused element is dropped and the list stays as it was, for an element that `push` stores
    /// without a call and for a larger one.
    #[test]
    fn a_refused_push_drops_the_element_and_keeps_the_list() {
        fn check<const WORDS: usize>() {
            let alive = std::rc::Rc::new(());
            let mut entries = AutoKernelVec::new();
            {
                let _oom = test_oom::FailAfterGuard::fail_after(1);
                for i in 0..INITIAL_CAP {
                    assert_eq!(entries.0.push((alive.clone(), [i; WORDS])), Some(i));
                }
                assert_eq!(entries.0.push((alive.clone(), [99; WORDS])), None);
            }
            assert_eq!(
                (entries.0.len(), entries.0.cap()),
                (INITIAL_CAP, INITIAL_CAP)
            );
            assert_eq!(std::rc::Rc::strong_count(&alive), INITIAL_CAP + 1);
            assert_eq!(
                entries.0.push((alive.clone(), [INITIAL_CAP; WORDS])),
                Some(INITIAL_CAP)
            );
            assert!(
                entries
                    .0
                    .iter()
                    .enumerate()
                    .all(|(i, (_, words))| *words == [i; WORDS])
            );
            drop(entries);
            assert_eq!(std::rc::Rc::strong_count(&alive), 1);
        }
        check::<1>();
        check::<4>();
        assert_eq!(KernelVec::<()>::new().push(()), None);
    }

    #[test]
    fn retain_unordered_removes_last() {
        let mut entries = AutoKernelVec::new();
        for value in [1, 2, 3] {
            assert!(entries.0.push(value).is_some());
        }
        entries.0.retain_unordered(|value| *value != 3);
        assert_eq!(entries.0.as_slice(), &[1, 2]);
    }

    #[test]
    fn retain_unordered_removes_none_then_all() {
        let mut entries = AutoKernelVec::new();
        for value in [1, 2, 3] {
            assert!(entries.0.push(value).is_some());
        }
        let cap = entries.0.cap();
        entries.0.retain_unordered(|_| true);
        assert_eq!(entries.0.as_slice(), &[1, 2, 3]);
        entries.0.retain_unordered(|_| false);
        assert!(entries.0.is_empty());
        assert_eq!(entries.0.cap(), cap);
    }

    #[test]
    fn retain_unordered_drops_each_element_once() {
        struct Tracked<'a> {
            id: usize,
            drops: &'a std::cell::Cell<u8>,
        }

        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.drops.set(self.drops.get() + 1);
            }
        }

        let drops = [const { std::cell::Cell::new(0) }; 5];
        {
            let mut entries = AutoKernelVec::new();
            for (id, drops) in drops.iter().enumerate() {
                assert!(entries.0.push(Tracked { id, drops }).is_some());
            }
            entries.0.retain_unordered(|entry| entry.id % 2 == 1);
            assert_eq!(entries.0.len(), 2);
            assert!(entries.0.as_slice().iter().any(|entry| entry.id == 1));
            assert!(entries.0.as_slice().iter().any(|entry| entry.id == 3));
            assert_eq!(drops.each_ref().map(std::cell::Cell::get), [1, 0, 1, 0, 1]);
        }
        assert_eq!(drops.each_ref().map(std::cell::Cell::get), [1, 1, 1, 1, 1]);
    }

    #[test]
    fn failed_allocation_does_not_consume_the_success_allowance() {
        let _oom = test_oom::FailAfterGuard::fail_after(1);
        let mut entries = AutoKernelVec::<u8>::new();
        assert!(!entries.0.reserve(usize::MAX));
        assert!(!entries.0.reserve(isize::MAX as usize));
        assert!(entries.0.reserve(1));
        assert!(!entries.0.reserve(INITIAL_CAP + 1));
    }

    #[test]
    fn retain_compacts_in_place_without_reallocation() {
        let mut v: KernelVec<(u64, u64)> = KernelVec::new();
        for i in 0..6u64 {
            assert_eq!(v.push((i, i * 10)), Some(i as usize));
        }
        let cap_before = v.cap();
        {
            let _oom = test_oom::FailAfterGuard::fail_after(0);
            v.retain(|&(k, _)| k % 2 == 1);
        }
        assert_eq!(v.cap(), cap_before);
        assert_eq!(v.as_slice(), &[(1, 10), (3, 30), (5, 50)]);
        v.retain(|_| false);
        assert!(v.is_empty());
        assert_eq!(v.cap(), cap_before);
        v.clear_and_free();
    }

    #[test]
    fn reallocate_zeroed_with_shrinks_and_preserves_old_buffer_on_oom() {
        let mut v: KernelVec<u64> = KernelVec::new();
        for i in 0..64u64 {
            assert!(v.push(i + 1).is_some());
        }
        assert_eq!(v.cap(), 64);

        // OOM during reallocation leaves existing storage untouched.
        {
            let _oom = test_oom::FailAfterGuard::fail_after(0);
            // SAFETY: `u64` is a POD integer where all-zero bytes are valid and discarding
            // replaced elements without running `Drop` is sound.
            let ok = unsafe {
                v.reallocate_zeroed_with(16, |_old, _new| {
                    panic!("fill must not run on OOM");
                })
            };
            assert!(!ok);
        }
        assert_eq!(v.cap(), 64);
        assert_eq!(v.len(), 64);
        assert_eq!(v.as_slice()[63], 64);

        // Returning None from fill frees the new allocation and leaves old storage intact.
        // SAFETY: `u64` is valid when zero-initialized and has no `Drop`.
        let cancelled = unsafe { v.reallocate_zeroed_with(16, |_old, _new| None) };
        assert!(!cancelled);
        assert_eq!(v.cap(), 64);
        assert_eq!(v.len(), 64);

        // Successful shrink replaces the backing slab cleanly.
        // SAFETY: `u64` is valid when zero-initialized and discarding old elements without
        // running `Drop` is sound.
        let shrunk = unsafe {
            v.reallocate_zeroed_with(16, |old, new| {
                new[0] = old[0];
                new[1] = old[63];
                Some(2)
            })
        };
        assert!(shrunk);
        assert_eq!(v.cap(), 16);
        assert_eq!(v.as_slice(), &[1, 64]);
        v.clear_and_free();
    }

    #[test]
    fn reallocate_zeroed_with_frees_replacement_buffer_if_fill_panics() {
        std::thread_local! {
            static LIVE_ALLOCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        struct CountingHeap;
        // SAFETY: delegates directly to `UvmHeap`, preserving zeroed allocation and alignment contracts.
        unsafe impl Heap for CountingHeap {
            const INITIAL_CAP: usize = 8;
            fn alloc(bytes: usize) -> *mut c_void {
                let p = UvmHeap::alloc(bytes);
                if !p.is_null() {
                    LIVE_ALLOCS.with(|c| c.set(c.get() + 1));
                }
                p
            }
            unsafe fn free(ptr: *mut c_void) {
                if !ptr.is_null() {
                    LIVE_ALLOCS.with(|c| c.set(c.get() - 1));
                }
                // SAFETY: `ptr` was allocated via `CountingHeap::alloc` -> `UvmHeap::alloc`.
                unsafe { UvmHeap::free(ptr) };
            }
        }

        LIVE_ALLOCS.with(|c| c.set(0));
        let mut v: KernelVec<u64, CountingHeap> = KernelVec::empty();
        for i in 0..16u64 {
            assert!(v.push(i + 1).is_some());
        }
        assert_eq!(LIVE_ALLOCS.with(|c| c.get()), 1);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `u64` is valid when zero-initialized and has no `Drop`.
            let _ = unsafe {
                v.reallocate_zeroed_with(8, |_old, _new| -> Option<usize> {
                    panic!("simulated unwind in fill");
                })
            };
        }));
        assert!(panicked.is_err());
        assert_eq!(
            LIVE_ALLOCS.with(|c| c.get()),
            1,
            "replacement buffer must be freed when fill unwinds"
        );
        assert_eq!(v.len(), 16);
        assert_eq!(v.cap(), 16);
        assert_eq!(v.as_slice()[15], 16);

        v.clear_and_free();
        assert_eq!(LIVE_ALLOCS.with(|c| c.get()), 0);
    }
}
