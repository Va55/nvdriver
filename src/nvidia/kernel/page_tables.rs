//! Actual coherent backing for unpublished 49-bit4KiB page-table trees.
//! No root programming or TLB completion is implemented by this wrapper.
use crate::dma::LinuxDma;
use nv_rs_core::{
    dma::Manager,
    mmu::{
        table_store::{self, TablePins, TableStore},
        Architecture, Pte,
    },
};
pub struct UnpublishedRoot<const N: usize> {
    tree: TableStore<LinuxDma, N>,
    closed: bool,
}
pub struct BuildFailure<const N: usize> {
    pub error: table_store::Error,
    pub root: UnpublishedRoot<N>,
}
pub struct CloseFailure<const N: usize> {
    pub error: table_store::Error,
    pub root: UnpublishedRoot<N>,
}
impl<const N: usize> UnpublishedRoot<N> {
    /// Construct directly into caller storage before initialize to avoid a large
    /// Result owner on small kernel stacks.
    #[inline(always)]
    pub fn uninitialized(
        manager: Manager<LinuxDma, N>,
        arch: Architecture,
        ats_enabled: bool,
    ) -> Self {
        Self {
            tree: TableStore::new_with_ats(manager, arch, ats_enabled),
            closed: false,
        }
    }
    pub fn initialize(&mut self) -> Result<(), table_store::Error> {
        if self.closed {
            return Err(table_store::Error::Busy);
        }
        self.tree.initialize()
    }
    pub fn drain_and_close(&mut self) -> Result<(), table_store::Error> {
        if self.closed {
            return Err(table_store::Error::Busy);
        }
        self.tree.drain()?;
        self.tree
            .backend_mut_if_empty()?
            .close_in_place()
            .map_err(|e| table_store::Error::Dma(nv_rs_core::dma::Error::Backend(e)))?;
        self.closed = true;
        Ok(())
    }
    /// Manager owns a LinuxDma context constructed from a valid owned PCI lease.
    /// Failure returns the root owner for retryable cleanup; nothing is leaked.
    #[allow(clippy::result_large_err)] // Failure returns the actual owned tree for retryable cleanup.
    pub fn build(
        manager: Manager<LinuxDma, N>,
        arch: Architecture,
        ats_enabled: bool,
    ) -> Result<Self, BuildFailure<N>> {
        let mut root = Self::uninitialized(manager, arch, ats_enabled);
        if let Err(error) = root.tree.set_ats_enabled(ats_enabled) {
            return Err(BuildFailure { error, root });
        }
        match root.tree.initialize() {
            Ok(()) => Ok(root),
            Err(error) => Err(BuildFailure { error, root }),
        }
    }
    pub fn dma_address(&self) -> Result<u64, table_store::Error> {
        self.tree.unpublished_root_address()
    }
    pub fn map_4k(&mut self, va: u64, pte: Pte) -> Result<(), table_store::Error> {
        self.tree.map_4k(va, pte)
    }
    pub fn sparsify_4k(&mut self, va: u64) -> Result<(), table_store::Error> {
        self.tree.sparsify_4k(va)
    }
    pub fn unmap_4k(&mut self, va: u64) -> Result<(), table_store::Error> {
        self.tree.unmap_4k(va)
    }
    pub fn inspect_4k(&mut self, va: u64) -> Result<[u64; 5], table_store::Error> {
        self.tree.inspect_4k(va)
    }
    pub fn inspect_addresses_4k(&mut self, va: u64) -> Result<[u64; 5], table_store::Error> {
        self.tree.inspect_addresses_4k(va)
    }
    pub fn recover(&mut self) -> Result<(), table_store::Error> {
        self.tree.recover()
    }
    pub fn freeze_retaining(
        &mut self,
        pins: &mut Option<TablePins<N>>,
    ) -> Result<(), table_store::Error> {
        if self.closed {
            return Err(table_store::Error::Busy);
        }
        self.tree.freeze_retaining(pins)
    }
    pub fn freeze(&mut self) -> Result<TablePins<N>, table_store::PinFailure<N>> {
        self.tree.freeze()
    }
    /// # Safety
    /// All GPU root references, page walks and in-flight work must be removed and
    /// completed before releasing these pins. A CPU fence alone is insufficient.
    pub unsafe fn thaw_after_gpu_quiescence(
        &mut self,
        pins: TablePins<N>,
    ) -> Result<(), table_store::PinFailure<N>> {
        self.tree.thaw(pins)
    }
    pub fn state(&self) -> table_store::State {
        self.tree.state()
    }
    pub fn table_count(&self) -> usize {
        self.tree.table_count()
    }
    #[allow(clippy::result_large_err)] // Keep the owning tree; no allocator is required for error paths.
    pub fn close(self) -> Result<LinuxDma, CloseFailure<N>> {
        match self.tree.shutdown() {
            Ok(b) => Ok(b),
            Err(e) => Err(CloseFailure {
                error: e.error,
                root: Self {
                    tree: e.store,
                    closed: false,
                },
            }),
        }
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use nv_rs_core::{
        dma::Constraints,
        mmu::{Aperture, Protection},
    };

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_live_dma() -> u32;
        fn fixture_fail_context_closes(count: u32);
    }

    struct FixtureReset;
    impl Drop for FixtureReset {
        fn drop(&mut self) {
            // SAFETY: Resets single-threaded mock DMA close failure counter after each test.
            unsafe { fixture_fail_context_closes(0) };
        }
    }

    fn open_manager<const N: usize>() -> (*mut c_void, Manager<LinuxDma, N>) {
        // SAFETY: `fixture_pci_create` allocates a live host-mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());
        // SAFETY: `pci` is a live mock PCI lease with 40-bit DMA mask.
        let dma = unsafe { LinuxDma::from_owned_pci(pci, 40) }.expect("open mock dma");
        let manager = Manager::new(
            dma,
            Constraints {
                dma_bits: 40,
                max_segment_bytes: 1 << 30,
                segment_boundary_mask: u64::MAX,
            },
        )
        .expect("manager");
        (pci, manager)
    }

    #[test]
    fn build_map_sparsify_unmap_freeze_thaw_and_consuming_close() {
        let _reset = FixtureReset;
        let (pci, manager) = open_manager::<8>();
        let mut root = UnpublishedRoot::build(manager, Architecture::Volta, false)
            .ok()
            .expect("build Volta root");
        assert_eq!(root.state(), table_store::State::Editable);
        assert_eq!(root.table_count(), 1);
        let root_addr = root.dma_address().expect("dma_address");
        assert_ne!(root_addr, 0);

        let va = 0x0040_8000u64;
        let pte = Pte {
            address: 0x0002_0000_0000,
            aperture: Aperture::SystemCoherent,
            protection: Protection::ReadWrite,
            cached: true,
            access_counters_disabled: false,
        };
        assert_eq!(root.map_4k(va, pte), Ok(()));
        assert_eq!(root.table_count(), 5);

        let entries = root.inspect_4k(va).expect("inspect_4k mapped");
        assert!(entries.iter().all(|&entry| entry != 0));
        let addrs = root
            .inspect_addresses_4k(va)
            .expect("inspect_addresses_4k");
        assert_eq!(addrs[0], root_addr);
        assert!(addrs.iter().all(|&addr| addr != 0));

        // Unmap clears the leaf PTE; sparsify writes a distinct non-zero sparse PTE.
        assert_eq!(root.unmap_4k(va), Ok(()));
        assert_eq!(root.inspect_4k(va).expect("inspect unmapped")[4], 0);
        assert_eq!(root.sparsify_4k(va), Ok(()));
        let sparse_pte = root.inspect_4k(va).expect("inspect sparse")[4];
        assert_ne!(sparse_pte, 0);
        assert_ne!(sparse_pte, entries[4]);

        // Freeze blocks edits and consuming close() returns CloseFailure retaining the root.
        let pins = root.freeze().ok().expect("freeze");
        assert_eq!(root.state(), table_store::State::Frozen);
        assert!(root.map_4k(va, pte).is_err());
        let mut root = match root.close() {
            Err(fail) => fail.root,
            Ok(_) => panic!("close must fail while frozen"),
        };
        assert_eq!(root.state(), table_store::State::Frozen);

        // SAFETY: No hardware GPU page walker runs during this mock unit test.
        assert!(unsafe { root.thaw_after_gpu_quiescence(pins) }.is_ok());
        assert_eq!(root.state(), table_store::State::Editable);

        // Consuming close returns the owned LinuxDma backend with all DMA tables released.
        let mut dma = root.close().ok().expect("consuming close");
        assert_eq!(dma.close_in_place(), Ok(()));
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }

    #[test]
    fn uninitialized_freeze_retaining_drain_and_close_retry_and_post_close_busy() {
        let _reset = FixtureReset;
        // Build failure on unsupported architecture retains owner for clean drain_and_close.
        let (pci_bad, manager_bad) = open_manager::<8>();
        let mut failed = match UnpublishedRoot::build(manager_bad, Architecture::Maxwell, false) {
            Err(f) => {
                assert_eq!(f.error, table_store::Error::UnsupportedArchitecture);
                f.root
            }
            Ok(_) => panic!("Maxwell must fail build"),
        };
        assert_eq!(failed.drain_and_close(), Ok(()));
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci_bad` was allocated by `fixture_pci_create` and DMA context is closed.
        assert_eq!(unsafe { fixture_pci_close(pci_bad) }, 0);

        // Uninitialized -> initialize -> freeze_retaining -> thaw -> drain_and_close retry.
        let (pci, manager) = open_manager::<8>();
        let mut root = UnpublishedRoot::uninitialized(manager, Architecture::Volta, false);
        assert_eq!(root.initialize(), Ok(()));
        let mut pins = None;
        assert_eq!(root.freeze_retaining(&mut pins), Ok(()));
        let pins = pins.expect("retained pins");
        assert_eq!(root.state(), table_store::State::Frozen);
        // SAFETY: No hardware GPU page walker runs during this mock unit test.
        assert!(unsafe { root.thaw_after_gpu_quiescence(pins) }.is_ok());

        // Transient DMA context close failure leaves closed=false so retry completes cleanup.
        // SAFETY: Configures single-threaded mock DMA close failure counter.
        unsafe { fixture_fail_context_closes(1) };
        assert!(matches!(root.drain_and_close(), Err(table_store::Error::Dma(_))));

        assert_eq!(root.drain_and_close(), Ok(()));
        assert_eq!(root.drain_and_close(), Err(table_store::Error::Busy));
        assert_eq!(root.initialize(), Err(table_store::Error::Busy));
        let mut extra_pins = None;
        assert_eq!(
            root.freeze_retaining(&mut extra_pins),
            Err(table_store::Error::Busy)
        );
        assert!(extra_pins.is_none());
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }
}

