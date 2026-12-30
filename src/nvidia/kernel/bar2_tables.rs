//! Real coherent Linux DMA page pool for the scalable shared BAR2 hierarchy.
//! Construction is unpublished; every OS allocation/mapping survives failed
//! transactions/cleanup. Enclosing canonical owner retains the actual GPU lease.
use crate::dma::LinuxDma;
use core::{
    ffi::c_void,
    mem,
    ptr::{self, NonNull},
    slice,
};
use nv_rs_core::{
    dma::{Backend, BackendError, Backing, DeviceMapping},
    mmu::{
        arena_tables::{self, AllocationFailure, CpuPage, EditSlot, NewSlot, NodeSlot, Pool, Tree},
        Architecture, Pte,
    },
};
unsafe extern "C" {
    fn nv_rs_clock_store_alloc(bytes: usize) -> *mut c_void;
    fn nv_rs_clock_store_free(p: *mut c_void) -> i32;
    fn nv_rs_clock_store_process_context() -> bool;
}
pub struct Page {
    backing: Option<Backing>,
    mapping: Option<DeviceMapping>,
}
pub struct LinuxPool {
    dma: LinuxDma,
}
impl Pool for LinuxPool {
    type Page = Page;
    fn allocate(&mut self) -> Result<Page, AllocationFailure<Page>> {
        let backing = self
            .dma
            .allocate(4096, 4096)
            .map_err(|error| AllocationFailure {
                error,
                retained: None,
            })?;
        let mut page = Page {
            backing: Some(backing),
            mapping: None,
        };
        match self.dma.map(&backing) {
            Ok(mapping) => {
                page.mapping = Some(mapping);
                Ok(page)
            }
            Err(error) => Err(AllocationFailure {
                error,
                retained: Some(page),
            }),
        }
    }
    fn release(&mut self, page: &mut Page) -> Result<(), BackendError> {
        if let Some(mapping) = page.mapping {
            let backing = page.backing.as_ref().ok_or(BackendError(-22))?;
            self.dma.unmap(backing, &mapping)?;
            page.mapping = None;
        }
        if let Some(backing) = page.backing {
            self.dma.release(&backing)?;
            page.backing = None;
        }
        Ok(())
    }
    fn address(&self, page: &Page) -> Result<u64, BackendError> {
        page.mapping.map(|m| m.address).ok_or(BackendError(-22))
    }
    fn read(
        &mut self,
        page: CpuPage<'_, Page>,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), BackendError> {
        // SAFETY: `CpuPage` is minted only by `arena_tables::Tree` while the page tree is
        // unpublished or thawed, so no GPU walker can concurrently write this DMA backing.
        unsafe {
            self.dma.read_backing(
                page.page().backing.as_ref().ok_or(BackendError(-22))?,
                offset,
                bytes,
            )
        }
    }
    fn write(
        &mut self,
        page: CpuPage<'_, Page>,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), BackendError> {
        // SAFETY: `CpuPage` is minted only by `arena_tables::Tree` while the page tree is
        // unpublished or thawed, so no GPU walker can concurrently read or write this backing.
        unsafe {
            self.dma.write_backing(
                page.page().backing.as_ref().ok_or(BackendError(-22))?,
                offset,
                bytes,
            )
        }
    }
    fn flush(&mut self, page: CpuPage<'_, Page>) -> Result<(), BackendError> {
        let page = page.page();
        let backing = page.backing.as_ref().ok_or(BackendError(-22))?;
        let mapping = page.mapping.as_ref().ok_or(BackendError(-22))?;
        self.dma.sync_for_device(backing, mapping, 0, 4096)?;
        self.dma.flush_backing(backing)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Memory(i32),
    Backend(BackendError),
    Tree(arena_tables::Error),
}
struct Workspace {
    tree: Option<Tree<'static, LinuxPool>>,
    nodes: Option<NonNull<NodeSlot<Page>>>,
    count: usize,
    edits: Option<NonNull<[EditSlot; 5]>>,
    new_nodes: Option<NonNull<[NewSlot; 5]>>,
    pending: Option<LinuxPool>,
}
pub struct LinuxArena {
    pointer: Option<NonNull<Workspace>>,
}
pub struct Failure {
    pub error: Error,
    pub owner: Option<LinuxArena>,
}
impl LinuxArena {
    /// # Safety
    /// Actual driver-owned PCI lease, module pin, per-device DMA-mask agreement,
    /// process context and removal/operation serialization are retained by the
    /// enclosing canonical BAR2 owner. No original-driver-owned GPU is admitted.
    pub unsafe fn prepare(
        pci: *mut c_void,
        bits: u32,
        count: usize,
        arch: Architecture,
        ats: bool,
    ) -> Result<Self, Failure> {
        // SAFETY: Caller upholds `prepare`'s `# Safety` contract (owned PCI lease, module pin,
        // DMA-mask agreement, process context). Process context and `count` are validated before
        // allocating `Workspace` and initializing every field via raw pointers before `build`.
        unsafe {
            if !nv_rs_clock_store_process_context() || !(5..=4096).contains(&count) {
                return Err(Failure {
                    error: Error::State,
                    owner: None,
                });
            }
            let Some(pointer) = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<Workspace>()).cast::<Workspace>(),
            ) else {
                return Err(Failure {
                    error: Error::Memory(-12),
                    owner: None,
                });
            };
            let raw = pointer.as_ptr();
            ptr::addr_of_mut!((*raw).tree).write(None);
            ptr::addr_of_mut!((*raw).nodes).write(None);
            ptr::addr_of_mut!((*raw).count).write(count);
            ptr::addr_of_mut!((*raw).edits).write(None);
            ptr::addr_of_mut!((*raw).new_nodes).write(None);
            ptr::addr_of_mut!((*raw).pending).write(None);
            let mut owner = Self {
                pointer: Some(pointer),
            };
            if let Err(error) = owner.build(pci, bits, arch, ats) {
                return Err(Failure {
                    error,
                    owner: Some(owner),
                });
            }
            Ok(owner)
        }
    }
    fn work(&self) -> Result<&Workspace, Error> {
        // SAFETY: `self.pointer` is an owned, fully initialized `Workspace` allocation that
        // remains live until `close` clears it, and `&self` prevents mutable aliasing.
        Ok(unsafe { self.pointer.ok_or(Error::State)?.as_ref() })
    }
    fn work_mut(&mut self) -> Result<&mut Workspace, Error> {
        // SAFETY: `self.pointer` is an owned, fully initialized `Workspace` allocation that
        // remains live until `close` clears it, and `&mut self` guarantees exclusive access.
        Ok(unsafe { self.pointer.as_mut().ok_or(Error::State)?.as_mut() })
    }
    unsafe fn build(
        &mut self,
        pci: *mut c_void,
        bits: u32,
        arch: Architecture,
        ats: bool,
    ) -> Result<(), Error> {
        // SAFETY: Called only from `prepare` in verified process context with caller's owned
        // PCI/DMA-mask contract; `nodes`, `edits`, and `new_nodes` are initialized slot-by-slot
        // before being borrowed by `w.tree` (which is dropped in `close` before they are freed).
        unsafe {
            let w = self.work_mut()?;
            let bytes = mem::size_of::<NodeSlot<Page>>()
                .checked_mul(w.count)
                .ok_or(Error::State)?;
            let nodes = NonNull::new(nv_rs_clock_store_alloc(bytes).cast::<NodeSlot<Page>>())
                .ok_or(Error::Memory(-12))?;
            w.nodes = Some(nodes);
            for i in 0..w.count {
                nodes
                    .as_ptr()
                    .add(i)
                    .write(core::hint::black_box(NodeSlot::empty()));
            }
            let mut edits = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<[EditSlot; 5]>()).cast::<[EditSlot; 5]>(),
            )
            .ok_or(Error::Memory(-12))?;
            w.edits = Some(edits);
            for i in 0..5 {
                edits
                    .as_ptr()
                    .cast::<EditSlot>()
                    .add(i)
                    .write(core::hint::black_box(EditSlot::empty()));
            }
            let mut new_nodes = NonNull::new(
                nv_rs_clock_store_alloc(mem::size_of::<[NewSlot; 5]>()).cast::<[NewSlot; 5]>(),
            )
            .ok_or(Error::Memory(-12))?;
            w.new_nodes = Some(new_nodes);
            for i in 0..5 {
                new_nodes
                    .as_ptr()
                    .cast::<NewSlot>()
                    .add(i)
                    .write(core::hint::black_box(NewSlot::empty()));
            }
            let pool = LinuxPool {
                dma: LinuxDma::from_owned_pci(pci, bits).map_err(Error::Backend)?,
            };
            let tree = match Tree::new(
                pool,
                slice::from_raw_parts_mut(nodes.as_ptr(), w.count),
                edits.as_mut(),
                new_nodes.as_mut(),
                arch,
                ats,
            ) {
                Ok(t) => t,
                Err(f) => {
                    w.pending = Some(f.pool);
                    return Err(Error::Tree(f.error));
                }
            };
            w.tree = Some(tree);
            w.tree
                .as_mut()
                .ok_or(Error::State)?
                .initialize()
                .map_err(Error::Tree)
        }
    }
    pub fn state(&self) -> Result<arena_tables::State, Error> {
        Ok(self.work()?.tree.as_ref().ok_or(Error::State)?.state())
    }
    pub fn root_address(&self) -> Result<u64, Error> {
        self.work()?
            .tree
            .as_ref()
            .ok_or(Error::State)?
            .root_address()
            .map_err(Error::Tree)
    }
    pub fn table_count(&self) -> Result<usize, Error> {
        Ok(self
            .work()?
            .tree
            .as_ref()
            .ok_or(Error::State)?
            .table_count())
    }
    pub fn map_4k(&mut self, va: u64, pte: Pte) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .map_4k(va, pte)
            .map_err(Error::Tree)
    }
    pub fn sparsify_4k(&mut self, va: u64) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .sparsify_4k(va)
            .map_err(Error::Tree)
    }
    pub fn restore_sparse_4k(&mut self, va: u64) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .unmap_to_sparse_4k(va)
            .map_err(Error::Tree)
    }
    pub fn recover(&mut self) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .recover()
            .map_err(Error::Tree)
    }
    pub fn inspect_4k(&mut self, va: u64) -> Result<[u64; 5], Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .inspect_4k(va)
            .map_err(Error::Tree)
    }
    pub fn inspect_addresses_4k(&self, va: u64) -> Result<[u64; 5], Error> {
        self.work()?
            .tree
            .as_ref()
            .ok_or(Error::State)?
            .inspect_addresses_4k(va)
            .map_err(Error::Tree)
    }
    pub fn freeze(&mut self) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .freeze()
            .map_err(Error::Tree)
    }
    /// # Safety
    /// Actual removal/completion of every root/pagewalk/translation and all BAR2
    /// consumers is proven; a bind ACK/semaphore/software removal is insufficient.
    pub unsafe fn thaw_after_gpu_quiescence(&mut self) -> Result<(), Error> {
        self.work_mut()?
            .tree
            .as_mut()
            .ok_or(Error::State)?
            .thaw()
            .map_err(Error::Tree)
    }
    pub fn close(&mut self) -> Result<(), Error> {
        let Some(mut pointer) = self.pointer else {
            return Ok(());
        };
        // SAFETY: `pointer` is the owned, initialized `Workspace` allocation, and `&mut self`
        // guarantees exclusive access until `nv_rs_clock_store_free` below.
        let w = unsafe { pointer.as_mut() };
        if let Some(tree) = w.tree.as_mut() {
            tree.drain().map_err(Error::Tree)?;
            tree.pool_mut_if_empty()
                .map_err(Error::Tree)?
                .dma
                .close_in_place()
                .map_err(Error::Backend)?;
        }
        w.tree = None;
        if let Some(pool) = w.pending.as_mut() {
            pool.dma.close_in_place().map_err(Error::Backend)?;
        }
        w.pending = None;
        if let Some(p) = w.nodes {
            // SAFETY: `w.tree` was drained and dropped above so no reference borrows `p`;
            // `p` came from `nv_rs_clock_store_alloc` in `build`, and `w.nodes` is cleared on 0.
            let code = unsafe { nv_rs_clock_store_free(p.as_ptr().cast()) };
            if code != 0 {
                return Err(Error::Memory(code));
            }
            w.nodes = None;
        }
        if let Some(p) = w.edits {
            // SAFETY: `w.tree` was dropped above so no reference borrows `p`; `p` came from
            // `nv_rs_clock_store_alloc` in `build`, and `w.edits` is cleared on 0.
            let code = unsafe { nv_rs_clock_store_free(p.as_ptr().cast()) };
            if code != 0 {
                return Err(Error::Memory(code));
            }
            w.edits = None;
        }
        if let Some(p) = w.new_nodes {
            // SAFETY: `w.tree` was dropped above so no reference borrows `p`; `p` came from
            // `nv_rs_clock_store_alloc` in `build`, and `w.new_nodes` is cleared on 0.
            let code = unsafe { nv_rs_clock_store_free(p.as_ptr().cast()) };
            if code != 0 {
                return Err(Error::Memory(code));
            }
            w.new_nodes = None;
        }
        // SAFETY: `w` is no longer accessed, all child buffers were released above, `pointer`
        // came from `nv_rs_clock_store_alloc` in `prepare`, and `self.pointer` is cleared on 0.
        let code = unsafe { nv_rs_clock_store_free(pointer.as_ptr().cast()) };
        if code != 0 {
            return Err(Error::Memory(code));
        }
        self.pointer = None;
        Ok(())
    }
}
impl Drop for LinuxArena {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use nv_rs_core::mmu::{Aperture, Protection};

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_live_dma() -> u32;
        fn fixture_fail_context_closes(count: u32);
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
                fixture_fail_context_closes(0);
            }
        }
    }

    #[test]
    fn prepare_rejects_invalid_context_counts_oom_and_cleans_partial_workspace() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_cpu = unsafe { fixture_fault_cpu_live() };
        // SAFETY: `fixture_pci_create` allocates a mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());

        // Non-process context is rejected before any allocation.
        // SAFETY: Configures single-threaded mock process-context flag.
        unsafe { fixture_event_process(false) };
        // SAFETY: Testing pre-allocation refusal in non-process context.
        let fail_ctx = unsafe { LinuxArena::prepare(pci, 40, 16, Architecture::Volta, false) };
        match fail_ctx {
            Err(f) => {
                assert_eq!(f.error, Error::State);
                assert!(f.owner.is_none());
            }
            Ok(_) => panic!("non-process context must fail"),
        }
        // SAFETY: Restores mock process-context flag.
        unsafe { fixture_event_process(true) };

        // Out-of-range node counts (below 5 or above 4096) are rejected.
        for bad_count in [0usize, 4, 4097] {
            // SAFETY: Testing pre-allocation node-count validation.
            let res =
                unsafe { LinuxArena::prepare(pci, 40, bad_count, Architecture::Volta, false) };
            match res {
                Err(f) => {
                    assert_eq!(f.error, Error::State);
                    assert!(f.owner.is_none());
                }
                Ok(_) => panic!("count {bad_count} must fail"),
            }
        }

        // Workspace OOM returns Error::Memory(-12) with no owner.
        // SAFETY: Configures mock CPU allocation failure toggle.
        unsafe { fixture_fault_cpu_fail_alloc(true) };
        // SAFETY: Testing OOM refusal during Workspace allocation.
        let fail_oom = unsafe { LinuxArena::prepare(pci, 40, 16, Architecture::Volta, false) };
        match fail_oom {
            Err(f) => {
                assert_eq!(f.error, Error::Memory(-12));
                assert!(f.owner.is_none());
            }
            Ok(_) => panic!("OOM must fail"),
        }
        // SAFETY: Restores mock CPU allocation toggle.
        unsafe { fixture_fault_cpu_fail_alloc(false) };

        // Null PCI fails inside build() after allocating Workspace/nodes/edits/new_nodes;
        // explicit close() on the returned partial owner releases every allocation.
        // SAFETY: Null PCI triggers LinuxDma::from_owned_pci(-EINVAL) without touching hardware.
        let fail_pci = unsafe {
            LinuxArena::prepare(core::ptr::null_mut(), 40, 16, Architecture::Volta, false)
        };
        let mut partial = match fail_pci {
            Err(f) => {
                assert_eq!(f.error, Error::Backend(BackendError(-22)));
                f.owner.expect("partial workspace owner")
            }
            Ok(_) => panic!("null pci must fail"),
        };
        assert_eq!(partial.state(), Err(Error::State));
        assert_eq!(partial.close(), Ok(()));
        assert_eq!(partial.close(), Ok(()));

        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_cpu
        );
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and has no live DMA contexts.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }

    #[test]
    fn arena_map_sparsify_freeze_thaw_and_close_retry_lifecycle() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
        let base_cpu = unsafe { fixture_fault_cpu_live() };
        // SAFETY: `fixture_pci_create` allocates a mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());

        // SAFETY: `pci` is a live mock PCI lease with 40-bit DMA mask in process context.
        let mut arena = unsafe { LinuxArena::prepare(pci, 40, 16, Architecture::Volta, false) }
            .ok()
            .expect("prepare arena");
        assert_eq!(arena.state(), Ok(arena_tables::State::Editable));
        let root = arena.root_address().expect("root_address");
        assert_ne!(root, 0);
        assert_eq!(arena.table_count(), Ok(1));

        let va = 0x0020_4000u64;
        let pte = Pte {
            address: 0x0001_0000_0000,
            aperture: Aperture::SystemCoherent,
            protection: Protection::ReadWrite,
            cached: true,
            access_counters_disabled: false,
        };
        assert_eq!(arena.map_4k(va, pte), Ok(()));
        assert_eq!(arena.table_count(), Ok(5));

        let entries = arena.inspect_4k(va).expect("inspect_4k mapped");
        assert!(entries.iter().all(|&entry| entry != 0));
        let addrs = arena.inspect_addresses_4k(va).expect("inspect_addresses_4k");
        assert_eq!(addrs[0], root);
        assert!(addrs.iter().all(|&addr| addr != 0));

        // Transition mapped entry to sparse and verify leaf PTE changes.
        assert_eq!(arena.restore_sparse_4k(va), Ok(()));
        let sparse_entries = arena.inspect_4k(va).expect("inspect_4k sparse");
        assert_ne!(sparse_entries[4], entries[4]);

        // Sparsify a second VA in the same leaf table (no new table pages needed).
        let va2 = va + 4096;
        assert_eq!(arena.sparsify_4k(va2), Ok(()));
        assert_eq!(arena.table_count(), Ok(5));
        let va2_entries = arena.inspect_4k(va2).expect("inspect_4k va2");
        assert_eq!(va2_entries[4], sparse_entries[4]);

        // Freeze blocks edits and close until quiescence thaw.
        assert_eq!(arena.freeze(), Ok(()));
        assert_eq!(arena.state(), Ok(arena_tables::State::Frozen));
        assert!(matches!(arena.map_4k(va, pte), Err(Error::Tree(_))));
        assert!(matches!(arena.close(), Err(Error::Tree(_))));

        // SAFETY: No hardware GPU page walker runs during this mock unit test.
        assert_eq!(unsafe { arena.thaw_after_gpu_quiescence() }, Ok(()));
        assert_eq!(arena.state(), Ok(arena_tables::State::Editable));

        // Transient DMA context close failure leaves Workspace alive for retry.
        // SAFETY: Configures single-threaded mock DMA close failure counter.
        unsafe { fixture_fail_context_closes(1) };
        assert!(matches!(arena.close(), Err(Error::Backend(_))));

        // Transient CPU free failure retains remaining Workspace buffers for retry.
        // SAFETY: Configures single-threaded mock CPU free failure counter.
        unsafe { fixture_fault_cpu_fail_free(1) };
        assert_eq!(arena.close(), Err(Error::Memory(-11)));

        // Final close succeeds and is idempotent; post-close accessors fail with Error::State.
        assert_eq!(arena.close(), Ok(()));
        assert_eq!(arena.close(), Ok(()));
        assert_eq!(arena.state(), Err(Error::State));
        assert_eq!(arena.root_address(), Err(Error::State));
        assert_eq!(arena.table_count(), Err(Error::State));
        assert_eq!(arena.recover(), Err(Error::State));

        assert_eq!(
            // SAFETY: `fixture_fault_cpu_live` reads a plain test counter.
            unsafe { fixture_fault_cpu_live() },
            base_cpu
        );
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }
}

