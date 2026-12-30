//! Concrete Linux-owned SYS-coherent USERD/runlist backing for one channel.
//! No GR/FIFO initialization, BAR2 method mapping or readiness is fabricated.
use crate::{dma::LinuxDma, gpu::GpuLease};
use core::{ffi::c_void, mem::ManuallyDrop};
use nv_rs_core::{
    dma::{self, Constraints, Handle, Manager, Pin, PinKind},
    fifo::{self, RunlistChannel},
    mmu::ramin::Aperture,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Lifetime(i32),
    Dma(dma::Error),
    Backend(dma::BackendError),
    Encoding(fifo::Error),
    State,
}
pub struct Failure {
    pub error: Error,
    pub owner: FifoMemory,
}
pub struct FifoMemory {
    pool: Option<Manager<LinuxDma, 2>>,
    unmanaged: Option<LinuxDma>,
    handles: [Option<Handle>; 2],
    pins: [Option<Pin>; 2],
    configured: bool,
    closing: bool,
    closed: bool,
    entries: u32,
    // Last: retained module/GPU lifetime even if an explicit close is omitted.
    lease: Option<ManuallyDrop<GpuLease>>,
}
impl FifoMemory {
    /// # Safety
    /// pci is the actual driver-owned PCI lease matching this GpuLease, and
    /// creation is serialized with lookup/removal. CPU DMA preparation does not
    /// grant initialized FIFO/GR authority or authorize physical submission.
    #[allow(clippy::result_large_err)] // retain complete OS/GPU cleanup ownership
    pub unsafe fn prepare(lease: GpuLease, pci: *mut c_void, bits: u8) -> Result<Self, Failure> {
        // SAFETY: caller upholds `prepare`'s safety contract (`pci` matches `lease`, serialized
        // with lookup/removal); `lease.matches_pci(pci)` confirms ownership, `lock_register_io`
        // serializes this GPU's operation mutex in sleepable non-recursive context and drops
        // `_operation` before returning, and `LinuxDma::from_owned_pci` binds to the owned `pci`.
        unsafe {
            let mut owner = Self {
                pool: None,
                unmanaged: None,
                handles: [None; 2],
                pins: [None, None],
                configured: false,
                closing: false,
                closed: false,
                entries: 0,
                lease: Some(ManuallyDrop::new(lease)),
            };
            let result = (|| {
                let lease = owner.lease.as_ref().ok_or(Error::State)?;
                if !lease.matches_pci(pci) {
                    return Err(Error::Lifetime(-22));
                }
                lease.identity().map_err(Error::Lifetime)?;
                let _operation = lease.lock_register_io().map_err(Error::Lifetime)?;
                if bits == 0 || bits > 40 {
                    return Err(Error::Lifetime(-22));
                }
                let backend =
                    LinuxDma::from_owned_pci(pci, u32::from(bits)).map_err(Error::Backend)?;
                match Manager::new_retaining(
                    backend,
                    Constraints {
                        dma_bits: bits,
                        max_segment_bytes: 4096,
                        segment_boundary_mask: u64::MAX,
                    },
                ) {
                    Ok(pool) => owner.pool = Some(pool),
                    Err((error, backend)) => {
                        owner.unmanaged = Some(backend);
                        return Err(Error::Dma(error));
                    }
                }
                let pool = owner.pool.as_mut().ok_or(Error::State)?;
                for slot in &mut owner.handles {
                    match pool.allocate(4096, 4096) {
                        Ok(handle) => *slot = Some(handle),
                        Err(failure) => {
                            *slot = failure.retained;
                            return Err(Error::Dma(failure.error));
                        }
                    }
                }
                pool.write_cpu(
                    owner.handles[0].ok_or(Error::State)?,
                    0,
                    &[0; fifo::USERD_BYTES],
                )
                .map_err(Error::Dma)?;
                Ok(())
            })();
            match result {
                Ok(()) => Ok(owner),
                Err(error) => Err(Failure { error, owner }),
            }
        }
    }
    pub fn matches_gpu(&self, gpu: &GpuLease) -> bool {
        !self.closed
            && !self.closing
            && self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.same_owner(gpu))
    }
    fn active(&self) -> Result<(), Error> {
        if self.closed || self.closing {
            return Err(Error::State);
        }
        self.lease
            .as_ref()
            .ok_or(Error::State)?
            .identity()
            .map_err(Error::Lifetime)?;
        Ok(())
    }
    fn address(&self, index: usize) -> Result<u64, Error> {
        self.active()?;
        let info = self
            .pool
            .as_ref()
            .ok_or(Error::State)?
            .info(self.handles[index].ok_or(Error::State)?)
            .map_err(Error::Dma)?;
        if !info.usable || !info.backing.coherent {
            return Err(Error::State);
        }
        Ok(info.mapping.ok_or(Error::State)?.address)
    }
    pub fn userd_address(&self) -> Result<u64, Error> {
        self.address(0)
    }
    pub fn runlist_address(&self) -> Result<u64, Error> {
        self.address(1)
    }
    /// Initialize both real pages before any pin/publication. The USERD address
    /// and aperture always come from this owner's actual DMA mapping. The caller
    /// retains its actual instance/TSG/channel-ID owner separately.
    pub fn configure(
        &mut self,
        mut channel: RunlistChannel,
        gpfifo_entries: u32,
    ) -> Result<(), Error> {
        self.active()?;
        if self.pins.iter().any(Option::is_some) || !gpfifo_entries.is_power_of_two() {
            return Err(Error::State);
        }
        channel.userd_address = self.userd_address()?;
        channel.userd_aperture = Aperture::SystemCoherent;
        let words = fifo::single_channel_runlist(channel).map_err(Error::Encoding)?;
        let mut bytes = [0u8; 32];
        for (word, slot) in words.iter().zip(bytes.as_chunks_mut::<4>().0.iter_mut()) {
            nv_rs_core::le::idx::put_u32(slot, 0, *word);
        }
        let lease = self.lease.as_ref().ok_or(Error::State)?;
        // SAFETY: `lease` is this owner's live `GpuLease`; `lock_register_io` acquires this GPU's
        // sleepable operation mutex non-recursively and drops `_operation` on the acquiring task.
        let _operation = unsafe { lease.lock_register_io() }.map_err(Error::Lifetime)?;
        self.configured = false;
        let pool = self.pool.as_mut().ok_or(Error::State)?;
        let userd = self.handles[0].ok_or(Error::State)?;
        let runlist = self.handles[1].ok_or(Error::State)?;
        pool.write_cpu(userd, 0, &[0; fifo::USERD_BYTES])
            .map_err(Error::Dma)?;
        pool.write_cpu(runlist, 0, &bytes).map_err(Error::Dma)?;
        pool.flush_system_memory(userd).map_err(Error::Dma)?;
        pool.flush_system_memory(runlist).map_err(Error::Dma)?;
        self.entries = gpfifo_entries;
        self.configured = true;
        Ok(())
    }
    pub fn freeze(&mut self) -> Result<(), Error> {
        self.active()?;
        if !self.configured {
            return Err(Error::State);
        }
        let pool = self.pool.as_mut().ok_or(Error::State)?;
        for index in 0..2 {
            if self.pins[index].is_none() {
                self.pins[index] = Some(
                    pool.pin(self.handles[index].ok_or(Error::State)?, PinKind::InFlight)
                        .map_err(Error::Dma)?,
                );
            }
        }
        Ok(())
    }
    pub fn frozen(&self) -> bool {
        self.pins.iter().all(Option::is_some)
    }
    pub fn read_unpublished_runlist(&mut self, output: &mut [u8; 32]) -> Result<(), Error> {
        self.active()?;
        self.pool
            .as_mut()
            .ok_or(Error::State)?
            .read_cpu(self.handles[1].ok_or(Error::State)?, 0, output)
            .map_err(Error::Dma)
    }
    /// # Safety
    /// The channel is owned/initialized and GPU GET writes obey the GV100 USERD
    /// coherent32-bit protocol. Reading GET is not compute/engine completion.
    pub unsafe fn read_gp_get(&self) -> Result<u32, Error> {
        // SAFETY: `self.active()` and `self.frozen()` ensure the coherent USERD mapping is pinned
        // and live; `lock_register_io` acquires this GPU's operation mutex and drops `_operation`
        // before returning; caller upholds `read_gp_get`'s USERD protocol safety contract.
        unsafe {
            self.active()?;
            if !self.frozen() {
                return Err(Error::State);
            }
            let _operation = self
                .lease
                .as_ref()
                .ok_or(Error::State)?
                .lock_register_io()
                .map_err(Error::Lifetime)?;
            let pool = self.pool.as_ref().ok_or(Error::State)?;
            let info = pool
                .info(self.handles[0].ok_or(Error::State)?)
                .map_err(Error::Dma)?;
            pool.backend()
                .read_shared_word(
                    &info.backing,
                    &info.mapping.ok_or(Error::State)?,
                    fifo::USERD_GP_GET,
                )
                .map_err(Error::Backend)
        }
    }
    /// # Safety
    /// Caller owns the producer lock, has checked ring capacity against actual
    /// GET and published all GPFIFO/pushbuffer writes. GPU never writes GP_PUT.
    /// Doorbell submission remains a separate owned hardware operation.
    pub unsafe fn write_gp_put(&self, value: u32) -> Result<(), Error> {
        // SAFETY: `self.active()`, `self.frozen()`, and `value < self.entries` ensure the pinned
        // coherent USERD mapping is live and `value` is in range; `lock_register_io` acquires this
        // GPU's operation mutex and drops `_operation` before returning; caller upholds
        // `write_gp_put`'s producer-lock and GPFIFO publication contract.
        unsafe {
            self.active()?;
            if !self.frozen() || value >= self.entries {
                return Err(Error::State);
            }
            let _operation = self
                .lease
                .as_ref()
                .ok_or(Error::State)?
                .lock_register_io()
                .map_err(Error::Lifetime)?;
            let pool = self.pool.as_ref().ok_or(Error::State)?;
            let info = pool
                .info(self.handles[0].ok_or(Error::State)?)
                .map_err(Error::Dma)?;
            pool.backend()
                .write_shared_word(
                    &info.backing,
                    &info.mapping.ok_or(Error::State)?,
                    fifo::USERD_GP_PUT,
                    value,
                )
                .map_err(Error::Backend)?;
            pool.backend()
                .flush_backing(&info.backing)
                .map_err(Error::Backend)
        }
    }
    /// # Safety
    /// The channel/runlist/instance, all engine/context fetches and IRQ/deferred
    /// work are drained; no GPU can reference either page. Not just a semaphore.
    pub unsafe fn thaw_after_quiescence(&mut self) -> Result<(), Error> {
        let pool = self.pool.as_mut().ok_or(Error::State)?;
        for pin in &mut self.pins {
            if let Some(value) = pin.take() {
                if let Err(failure) = pool.unpin(value) {
                    *pin = Some(failure.pin);
                    return Err(Error::Dma(failure.error));
                }
            }
        }
        Ok(())
    }
    /// Close failure retains every outstanding mapping plus its module/GPU pin.
    /// Removal permits cleanup but never substitutes for producer quiescence.
    pub fn close(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if self.pins.iter().any(Option::is_some) {
            return Err(Error::State);
        }
        self.closing = true;
        if let Some(pool) = self.pool.as_mut() {
            pool.release_all().map_err(Error::Dma)?;
            pool.backend_mut_if_empty()
                .map_err(Error::Dma)?
                .close_in_place()
                .map_err(Error::Backend)?;
            self.pool = None;
        }
        if let Some(backend) = self.unmanaged.as_mut() {
            backend.close_in_place().map_err(Error::Backend)?;
            self.unmanaged = None;
        }
        if let Some(mut lease) = self.lease.take() {
            // SAFETY: all DMA mappings and backends above have been released (`self.pool` and
            // `self.unmanaged` are `None`), and `self.lease.take()` ensures `lease` is dropped once.
            unsafe { ManuallyDrop::drop(&mut lease) }
        }
        self.closed = true;
        Ok(())
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::mem::MaybeUninit;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
        fn fixture_fail_nth_dma(n: u32);
        fn fixture_fail_context_closes(count: u32);
        fn fixture_live_dma() -> u32;
        fn fixture_small_vm_produce(address: u64, index: u32, value: u32) -> i32;
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
        disable_mmio: bool,
    }

    impl GpuFixture {
        fn new(boot_family: u32, device: u16, init_mmio: bool) -> Self {
            // SAFETY: Single-threaded host test allocates fresh PCI and pinned `KernelGpu`
            // storage with matching `ProbeInfo`.
            unsafe {
                if init_mmio {
                    fixture_mmio_enable();
                }
                let boot0 = boot_family | 0xa1;
                fixture_mmio_set(0, boot0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: boot_family,
                };
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        storage.cast(),
                        storage.cast(),
                        Some(fixture_gpu_owner_destroy),
                        Some(fixture_gpu_owner_retry),
                        Some(fixture_gpu_owner_lock),
                        Some(fixture_gpu_owner_unlock),
                    ),
                    0
                );
                Self {
                    pci,
                    raw: storage.cast(),
                    disable_mmio: init_mmio,
                }
            }
        }

        fn lease(&self) -> GpuLease {
            // SAFETY: `self.raw` remains prepared and pinned for the lifetime of `GpuFixture`.
            unsafe { GpuLease::acquire_pinned(self.raw).unwrap() }
        }
    }

    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: Releases the mock GPU and PCI storage once all leases are dropped; skips
            // double-panic during unwinding.
            unsafe {
                fixture_fail_nth_dma(0);
                fixture_fail_context_closes(0);
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                let rc = fixture_pci_close(self.pci);
                if rc == 0 {
                    drop(Box::from_raw(self.raw.cast::<MaybeUninit<KernelGpu>>()));
                } else if !std::thread::panicking() {
                    panic!("fixture_pci_close failed with {rc}");
                }
                if self.disable_mmio {
                    fixture_mmio_disable();
                }
            }
        }
    }

    #[test]
    fn prepare_rejects_foreign_pci_invalid_bits_dma_failure_and_removed_gpu() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);

        // Foreign PCI pointer -> Lifetime(-22) with closable owner.
        // SAFETY: Tests foreign PCI rejection against live mock GPU lease.
        let mut foreign = match unsafe { FifoMemory::prepare(gv100.lease(), other.pci, 40) } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Lifetime(-22));
                failure.owner
            }
            Ok(_) => panic!("foreign PCI must be rejected"),
        };
        assert_eq!(foreign.close(), Ok(()));

        // Invalid DMA bit widths (0 and 41) -> Lifetime(-22).
        for bad_bits in [0u8, 41u8] {
            // SAFETY: Tests invalid DMA width rejection on live mock GPU lease.
            let mut bad = match unsafe { FifoMemory::prepare(gv100.lease(), gv100.pci, bad_bits) } {
                Err(failure) => {
                    assert_eq!(failure.error, Error::Lifetime(-22));
                    failure.owner
                }
                Ok(_) => panic!("bits={bad_bits} must be rejected"),
            };
            assert_eq!(bad.close(), Ok(()));
        }

        // Conflicting DMA width (40 vs already-acquired 32-bit mask) -> Backend(-16).
        // SAFETY: Tests DMA width conflict against the 32-bit mask held by `nv_rs_gpu_prepare_owned`.
        let mut mismatch = match unsafe { FifoMemory::prepare(gv100.lease(), gv100.pci, 40) } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Backend(dma::BackendError(-16)));
                failure.owner
            }
            Ok(_) => panic!("mismatched DMA width must be rejected"),
        };
        assert_eq!(mismatch.close(), Ok(()));

        // Failure on the second page allocation retains the first page until explicit close().
        // SAFETY: Arms single-threaded DMA mock to fail the 2nd allocation.
        unsafe { fixture_fail_nth_dma(2) };
        // SAFETY: Tests partial DMA failure cleanup path on live mock GPU lease.
        let mut partial = match unsafe { FifoMemory::prepare(gv100.lease(), gv100.pci, 32) } {
            Err(failure) => {
                assert!(matches!(failure.error, Error::Dma(_)));
                failure.owner
            }
            Ok(_) => panic!("injected 2nd DMA allocation failure must error"),
        };
        // SAFETY: Reads mock live allocation counter before and after explicit close.
        assert_eq!(unsafe { fixture_live_dma() }, 1);
        assert_eq!(partial.close(), Ok(()));
        // SAFETY: Confirms explicit close released the retained partial DMA page.
        assert_eq!(unsafe { fixture_live_dma() }, 0);

        // Removed GPU -> Lifetime(-19).
        let other_lease = other.lease();
        // SAFETY: Marks `other` GPU removed before calling `prepare`.
        unsafe { gpu::nv_rs_gpu_mark_removed(other.raw) };
        // SAFETY: Tests removed GPU rejection on `other`.
        let mut removed = match unsafe { FifoMemory::prepare(other_lease, other.pci, 32) } {
            Err(failure) => {
                assert_eq!(failure.error, Error::Lifetime(-19));
                failure.owner
            }
            Ok(_) => panic!("removed GPU must be rejected"),
        };
        assert_eq!(removed.close(), Ok(()));
    }

    #[test]
    fn configure_freeze_gp_ring_and_close_retry_enforce_state_invariants() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);
        let gv_lease = gv100.lease();
        let other_lease = other.lease();

        // SAFETY: Test owns mock GV100 GPU lease and matching PCI handle.
        let mut mem = match unsafe { FifoMemory::prepare(gv100.lease(), gv100.pci, 32) } {
            Ok(mem) => mem,
            Err(failure) => panic!("prepare failed: {:?}", failure.error),
        };
        assert!(mem.matches_gpu(&gv_lease));
        assert!(!mem.matches_gpu(&other_lease));

        let userd_addr = mem.userd_address().unwrap();
        let runlist_addr = mem.runlist_address().unwrap();
        assert!(userd_addr != 0 && userd_addr & 4095 == 0);
        assert!(runlist_addr != 0 && runlist_addr & 4095 == 0);
        assert_ne!(userd_addr, runlist_addr);

        // Unconfigured memory rejects freeze and GP_GET/GP_PUT access.
        assert!(!mem.frozen());
        assert_eq!(mem.freeze(), Err(Error::State));
        // SAFETY: Verifies unfrozen USERD rejects read_gp_get/write_gp_put.
        unsafe {
            assert_eq!(mem.read_gp_get(), Err(Error::State));
            assert_eq!(mem.write_gp_put(0), Err(Error::State));
        }

        let channel = RunlistChannel {
            tsg: 1,
            channel: 2,
            runqueue: 0,
            instance_address: 0x10000,
            instance_aperture: Aperture::SystemCoherent,
            // Deliberately bogus: `configure` must substitute its own coherent USERD mapping.
            userd_address: 0,
            userd_aperture: Aperture::SystemNoncoherent,
            timeslice_scale: 3,
            timeslice_timeout: 128,
        };
        // Non-power-of-two GPFIFO entry count is rejected.
        assert_eq!(mem.configure(channel, 3), Err(Error::State));
        assert_eq!(mem.configure(channel, 16), Ok(()));
        // Configured but unfrozen memory still rejects an in-range GP_PUT write.
        // SAFETY: Verifies unfrozen USERD rejects an in-range write_gp_put independently of bounds.
        assert_eq!(unsafe { mem.write_gp_put(7) }, Err(Error::State));

        // Verify the unpublished runlist page matches single_channel_runlist with real USERD.
        let mut actual_runlist = [0u8; 32];
        assert_eq!(mem.read_unpublished_runlist(&mut actual_runlist), Ok(()));
        let mut expected_channel = channel;
        expected_channel.userd_address = userd_addr;
        expected_channel.userd_aperture = Aperture::SystemCoherent;
        let expected_words = fifo::single_channel_runlist(expected_channel).unwrap();
        let mut expected_runlist = [0u8; 32];
        for (word, slot) in expected_words
            .iter()
            .zip(expected_runlist.as_chunks_mut::<4>().0.iter_mut())
        {
            nv_rs_core::le::idx::put_u32(slot, 0, *word);
        }
        assert_eq!(actual_runlist, expected_runlist);

        // Freeze pins both pages, blocks reconfiguration/close, and enables GP_GET/GP_PUT.
        assert_eq!(mem.freeze(), Ok(()));
        assert!(mem.frozen());
        assert_eq!(mem.freeze(), Ok(())); // idempotent while frozen
        assert_eq!(mem.configure(channel, 16), Err(Error::State));
        assert_eq!(mem.close(), Err(Error::State));

        // SAFETY: USERD is frozen and coherent; verifies initial GP_GET == 0 and device write.
        unsafe {
            assert_eq!(mem.read_gp_get(), Ok(0));
            assert_eq!(
                fixture_small_vm_produce(userd_addr, (fifo::USERD_GP_GET / 4) as u32, 11),
                0
            );
            assert_eq!(mem.read_gp_get(), Ok(11));
            assert_eq!(mem.write_gp_put(16), Err(Error::State));
            assert_eq!(mem.write_gp_put(7), Ok(()));
        }

        // Thaw unpins both pages and re-blocks GP_GET/GP_PUT.
        // SAFETY: No GPU hardware exists in host mock; backing is quiescent.
        assert_eq!(unsafe { mem.thaw_after_quiescence() }, Ok(()));
        assert!(!mem.frozen());
        // SAFETY: Verifies thawed USERD rejects read_gp_get and in-range write_gp_put again.
        unsafe {
            assert_eq!(mem.read_gp_get(), Err(Error::State));
            assert_eq!(mem.write_gp_put(7), Err(Error::State));
        }
        // Confirm `write_gp_put(7)` actually persisted at `USERD_GP_PUT` in the USERD page.
        let mut gp_put_bytes = [0u8; 4];
        mem.pool
            .as_mut()
            .unwrap()
            .read_cpu(
                mem.handles[0].unwrap(),
                fifo::USERD_GP_PUT,
                &mut gp_put_bytes,
            )
            .unwrap();
        assert_eq!(nv_rs_core::le::idx::u32(&gp_put_bytes, 0), 7);

        // Close failure retains backend for retry; second close completes and third is idempotent.
        // SAFETY: Injects one DMA context close failure.
        unsafe { fixture_fail_context_closes(1) };
        assert!(matches!(mem.close(), Err(Error::Backend(_))));
        assert!(!mem.matches_gpu(&gv_lease));
        assert_eq!(mem.close(), Ok(()));
        assert_eq!(mem.close(), Ok(()));
        // SAFETY: Confirms all DMA pages were released.
        assert_eq!(unsafe { fixture_live_dma() }, 0);
    }
}
