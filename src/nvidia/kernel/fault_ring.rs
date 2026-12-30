//! Selected GV100 coherent non-replayable fault-buffer backing.
//! This prepares real Linux DMA memory; it does not program the fault-buffer
//! registers, register an IRQ, or prove completion of channel recovery.
use crate::dma::LinuxDma;
use core::mem::ManuallyDrop;
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    dma::{Backend, BackendError, Backing as DmaBacking, DeviceMapping},
    mmu::fault_ring::{Backing, Packet},
};

const INVALID_STATE: NvStatus = NvStatus(0x40);

/// The actual IRQ-source owner and register-access authority. No acknowledgement
/// or GET publication has a success default. It must retain GPU/module authority
/// until explicitly returned by close_after_quiescence. Calls run in serialized
/// process/threaded-IRQ context, never the hardirq top half.
pub trait FaultRegisters {
    fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus>;
    fn publish_get(&mut self, index: u32) -> Result<(), NvStatus>;
}
/// Exact selected GV100 PF HAL: +0x2a8 is original040647's empty
/// implementation, not an omitted source acknowledgement. +0x230 is040984.
/// `I` retains the real register/GPU/module authority (e.g. LockedGpuRegisters).
pub struct Gv100Registers<I> {
    io: I,
    get: u32,
}
impl<I> Gv100Registers<I> {
    pub fn new(
        io: I,
        fb_delta: u32,
        variant: nv_rs_core::gpu::RuntimeVariant,
    ) -> Result<Self, (NvStatus, I)> {
        if variant != nv_rs_core::gpu::RuntimeVariant::PfMonolithic {
            return Err((NvStatus::NOT_SUPPORTED, io));
        }
        let Some(get) = fb_delta.checked_add(0x100e2c) else {
            return Err((NvStatus::INVALID_ARGUMENT, io));
        };
        if get & 3 != 0 {
            return Err((NvStatus::INVALID_ARGUMENT, io));
        }
        Ok(Self { io, get })
    }
    pub fn into_io(self) -> I {
        self.io
    }
}
impl<I: nv_rs_core::gpu::registers::RegisterIo> FaultRegisters for Gv100Registers<I> {
    fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn publish_get(&mut self, index: u32) -> Result<(), NvStatus> {
        self.io.write32(self.get, index & 0x3fff_ffff)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    State,
    Dma(BackendError),
}
/// Owns the coherent allocation/mapping and the interrupt/register owner. There
/// is intentionally no freeing Drop: loss of an active owner retains every DMA
/// resource and the register owner's module/GPU pins rather than freeing live
/// device memory. Explicit close remains required even before activation.
pub struct LinuxFaultRing<R> {
    dma: LinuxDma,
    backing: Option<DmaBacking>,
    mapping: Option<DeviceMapping>,
    registers: Option<ManuallyDrop<R>>,
    entries: u32,
    active: bool,
    readable: Option<u32>,
    acquired: bool,
    closed: bool,
    retiring: bool,
}
impl<R> LinuxFaultRing<R> {
    /// Initialize stable caller-owned storage before allocating DMA. The slot
    /// contains a valid owner even when this returns an error; the caller must
    /// retain it and explicitly close it. No existing value may occupy `slot`.
    ///
    /// # Safety
    /// `slot` is aligned, writable, exclusive storage for Self. Its enclosing
    /// module/GPU owner outlives every cleanup attempt and hardware reference.
    pub(super) unsafe fn prepare_in_place(
        slot: *mut Self,
        dma: LinuxDma,
        entries: u32,
    ) -> Result<(), Error> {
        // SAFETY: caller upholds `prepare_in_place`'s safety contract (`slot` is aligned,
        // writable, exclusive storage for `Self`); every field is initialized via raw writes
        // before creating `&mut Self` in `(*slot).allocate()`.
        unsafe {
            core::ptr::addr_of_mut!((*slot).dma).write(dma);
            core::ptr::addr_of_mut!((*slot).backing).write(None);
            core::ptr::addr_of_mut!((*slot).mapping).write(None);
            core::ptr::addr_of_mut!((*slot).registers).write(None);
            core::ptr::addr_of_mut!((*slot).entries).write(entries);
            core::ptr::addr_of_mut!((*slot).active).write(false);
            core::ptr::addr_of_mut!((*slot).readable).write(None);
            core::ptr::addr_of_mut!((*slot).acquired).write(false);
            core::ptr::addr_of_mut!((*slot).closed).write(false);
            core::ptr::addr_of_mut!((*slot).retiring).write(false);
            if entries == 0 || entries > (16 * 1024 * 1024 / 32) {
                return Err(Error::Invalid);
            }
            (*slot).allocate()
        }
    }
    /// `dma` must already have its enclosing module/GPU owner held by the caller.
    /// On failure the returned owner retains even partially allocated resources.
    #[allow(clippy::result_large_err)] // no allocator; ownership must survive errors
    pub fn prepare(dma: LinuxDma, entries: u32) -> Result<Self, (Error, Self)> {
        let mut slot = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `slot` provides aligned, writable, exclusive storage for `Self` and `dma`'s
        // module/GPU owner is retained by the caller.
        let result = unsafe { Self::prepare_in_place(slot.as_mut_ptr(), dma, entries) };
        // SAFETY: `prepare_in_place` initializes every field of `Self` unconditionally,
        // including on error paths.
        let owner = unsafe { slot.assume_init() };
        match result {
            Ok(()) => Ok(owner),
            Err(error) => Err((error, owner)),
        }
    }
    fn allocate(&mut self) -> Result<(), Error> {
        // Original040715 rounds the descriptor to whole4KiB GPU pages.
        // Own the padding too before a PTE can cover the final packet page.
        let bytes = (u64::from(self.entries) * 32 + 4095) & !4095;
        let b = self.dma.allocate(bytes, 4096).map_err(Error::Dma)?;
        self.backing = Some(b);
        // LinuxDma's C allocator zeroes the entire backing before this mapping
        // is made available. It is genuinely coherent, not a cached CPU buffer.
        if !b.coherent {
            return Err(Error::Invalid);
        }
        self.mapping = Some(self.dma.map(&b).map_err(Error::Dma)?);
        Ok(())
    }
    pub fn dma_address(&self) -> Result<u64, Error> {
        if self.closed {
            return Err(Error::State);
        }
        self.mapping.map(|m| m.address).ok_or(Error::State)
    }
    pub(super) fn flush_unpublished_cpu_writes(&mut self) -> Result<(), Error> {
        self.unpublished_extent()?;
        self.dma
            .flush_backing(self.backing.as_ref().ok_or(Error::State)?)
            .map_err(Error::Dma)
    }
    pub(super) fn logical_bytes(&self) -> u64 {
        u64::from(self.entries) * 32
    }
    pub(super) fn unpublished_extent(&self) -> Result<(u64, u64), Error> {
        if self.active || self.retiring || self.closed {
            return Err(Error::State);
        }
        let (backing, mapping) = self
            .backing
            .as_ref()
            .zip(self.mapping.as_ref())
            .ok_or(Error::State)?;
        if !backing.coherent || mapping.bytes != backing.bytes || backing.bytes & 4095 != 0 {
            return Err(Error::Invalid);
        }
        Ok((mapping.address, backing.bytes))
    }
    /// # Safety
    /// The selected GV100 PF/nonpolling/no-client-shadow ring is programmed with
    /// this exact address/entry count. Its sole producer writes payload before
    /// valid bit31 in DWORD7, and never reuses a valid entry until GET advances.
    /// Caller owns actual cached GET/wrap state, serializes all fault operations,
    /// retains GPU/FIFO access locks, and transfers its real IRQ/register/module
    /// authority in `registers`. IRQ handling must not race activation/removal.
    /// No allocation or zeroing is performed after the producer becomes active.
    pub unsafe fn activate(&mut self, registers: R) -> Result<(), (Error, R)> {
        if self.closed || self.active || self.retiring || self.mapping.is_none() {
            return Err((Error::State, registers));
        }
        self.registers = Some(ManuallyDrop::new(registers));
        self.active = true;
        Ok(())
    }
    /// Close an owner which has never been activated. Failure retains its state.
    pub fn close_unpublished(&mut self) -> Result<(), Error> {
        if self.active || self.registers.is_some() {
            return Err(Error::State);
        }
        self.cleanup()
    }
    /// # Safety
    /// First disable the fault producer and IRQ source, synchronize its hardirq,
    /// threaded and deferred handlers, remove every hardware reference to this
    /// allocation and prove all outstanding device writes completed. A barrier,
    /// GET==PUT, PCI removal flag or failed mask does not satisfy these conditions.
    /// Copied/failed fault packets must remain owned by the enclosing Ring owner.
    /// Retry after failure under the same quiescence; no reactivation is permitted.
    pub unsafe fn close_after_quiescence(&mut self) -> Result<Option<R>, Error> {
        self.active = false;
        self.retiring = true;
        self.readable = None;
        self.cleanup()?;
        Ok(self.registers.take().map(ManuallyDrop::into_inner))
    }
    fn cleanup(&mut self) -> Result<(), Error> {
        if self.closed {
            return Err(Error::State);
        }
        if let Some(m) = self.mapping {
            self.dma
                .unmap(self.backing.as_ref().ok_or(Error::State)?, &m)
                .map_err(Error::Dma)?;
            self.mapping = None;
        }
        if let Some(b) = self.backing {
            self.dma.release(&b).map_err(Error::Dma)?;
            self.backing = None;
        }
        self.dma.close_in_place().map_err(Error::Dma)?;
        self.closed = true;
        Ok(())
    }
    fn offset(&self, index: u32, word: u32) -> Result<u64, NvStatus> {
        if !self.active || self.closed || index >= self.entries || word >= 8 {
            return Err(INVALID_STATE);
        }
        Ok(u64::from(index) * 32 + u64::from(word) * 4)
    }
    fn read_word(&mut self, index: u32, word: u32) -> Result<u32, NvStatus> {
        let offset = self.offset(index, word)?;
        let (b, m) = self
            .backing
            .as_ref()
            .zip(self.mapping.as_ref())
            .ok_or(INVALID_STATE)?;
        // SAFETY: `offset` is bounds-checked within `entries * 32` while `self.active && !self.closed`,
        // `(b, m)` is a live coherent DMA mapping, and `activate`'s safety contract guarantees
        // producer ownership until the valid bit is set and consumer ownership until GET advances.
        unsafe { self.dma.read_shared_word(b, m, offset) }
            .map(u32::from_le)
            .map_err(|_| INVALID_STATE)
    }
}
impl<R: FaultRegisters> Backing for LinuxFaultRing<R> {
    fn entries(&self) -> u32 {
        self.entries
    }
    fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
        if !self.active {
            return Err(INVALID_STATE);
        }
        self.registers
            .as_mut()
            .ok_or(INVALID_STATE)?
            .clear_nonreplayable_interrupt()
    }
    fn header(&mut self, index: u32) -> Result<u32, NvStatus> {
        self.readable = None;
        self.acquired = false;
        let h = self.read_word(index, 7)?;
        if h & 0x8000_0000 != 0 {
            self.readable = Some(index);
        }
        Ok(h)
    }
    fn acquire_payload(&mut self, index: u32) -> Result<(), NvStatus> {
        if self.readable != Some(index) {
            return Err(INVALID_STATE);
        }
        let offset = self.offset(index, 0)?;
        let (b, m) = self
            .backing
            .as_ref()
            .zip(self.mapping.as_ref())
            .ok_or(INVALID_STATE)?;
        self.dma
            .sync_for_cpu(b, m, offset, 32)
            .map_err(|_| INVALID_STATE)?;
        self.acquired = true;
        Ok(())
    }
    fn packet(&mut self, index: u32) -> Result<Packet, NvStatus> {
        if self.readable != Some(index) || !self.acquired {
            return Err(INVALID_STATE);
        }
        let mut p = Packet::default();
        for (word, value) in p.0.iter_mut().enumerate() {
            *value = self.read_word(index, word as u32)?;
        }
        Ok(p)
    }
    fn clear_packet(&mut self, index: u32) -> Result<(), NvStatus> {
        // Original040712 clears the complete 32-byte packet, not merely valid.
        // Even a direct Backing caller must first establish consumer ownership.
        if self.header(index)? & 0x8000_0000 == 0 {
            return Err(INVALID_STATE);
        }
        self.acquire_payload(index)?;
        for word in 0..8 {
            let offset = self.offset(index, word)?;
            let (b, m) = self
                .backing
                .as_ref()
                .zip(self.mapping.as_ref())
                .ok_or(INVALID_STATE)?;
            // SAFETY: `header` observed the valid bit and `acquire_payload` synced the 32-byte
            // entry for CPU ownership; `offset` is bounds-checked within the live coherent mapping
            // `(b, m)` and the producer does not touch this slot until GET advances.
            unsafe { self.dma.write_shared_word(b, m, offset, 0) }.map_err(|_| INVALID_STATE)?;
        }
        self.readable = None;
        self.acquired = false;
        Ok(())
    }
    fn release_writes(&mut self) -> Result<(), NvStatus> {
        if !self.active {
            return Err(INVALID_STATE);
        }
        let (b, m) = self
            .backing
            .as_ref()
            .zip(self.mapping.as_ref())
            .ok_or(INVALID_STATE)?;
        self.dma
            .sync_for_device(b, m, 0, b.bytes)
            .map_err(|_| INVALID_STATE)
    }
    fn publish_get(&mut self, index: u32) -> Result<(), NvStatus> {
        self.offset(index, 0)?;
        self.registers
            .as_mut()
            .ok_or(INVALID_STATE)?
            .publish_get(index)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use nv_rs_core::gpu::{registers::RegisterIo, RuntimeVariant};
    use std::{cell::Cell, rc::Rc, vec::Vec};

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_live_dma() -> u32;
        fn fixture_dma_sync_cpu_count() -> u32;
        fn fixture_fail_context_closes(count: u32);
        fn fixture_fail_unmaps(count: u32);
    }

    struct MockRegIo {
        writes: Vec<(u32, u32)>,
        fail_write: Option<NvStatus>,
    }

    impl MockRegIo {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                fail_write: None,
            }
        }
    }

    impl RegisterIo for MockRegIo {
        fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            match self.fail_write {
                Some(status) => Err(status),
                None => Ok(()),
            }
        }
    }

    struct TrackedRegs {
        drops: Rc<Cell<u32>>,
        clears: u32,
        published: Vec<u32>,
        fail_clear: Option<NvStatus>,
        fail_publish: Option<NvStatus>,
    }

    impl TrackedRegs {
        fn new(drops: Rc<Cell<u32>>) -> Self {
            Self {
                drops,
                clears: 0,
                published: Vec::new(),
                fail_clear: None,
                fail_publish: None,
            }
        }
    }

    impl Drop for TrackedRegs {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    impl FaultRegisters for TrackedRegs {
        fn clear_nonreplayable_interrupt(&mut self) -> Result<(), NvStatus> {
            self.clears += 1;
            match self.fail_clear {
                Some(status) => Err(status),
                None => Ok(()),
            }
        }
        fn publish_get(&mut self, index: u32) -> Result<(), NvStatus> {
            self.published.push(index);
            match self.fail_publish {
                Some(status) => Err(status),
                None => Ok(()),
            }
        }
    }

    fn open_test_dma() -> (*mut c_void, LinuxDma) {
        // SAFETY: `fixture_pci_create` allocates a valid host-mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());
        // SAFETY: `pci` is a live mock PCI lease with a 40-bit DMA mask configured by the fixture.
        let dma = unsafe { LinuxDma::from_owned_pci(pci, 40) }.expect("open mock dma");
        (pci, dma)
    }

    #[test]
    fn gv100_registers_validates_variant_alignment_overflow_and_masks_get() {
        for variant in [RuntimeVariant::Vf, RuntimeVariant::PfKernelOnly] {
            let io = MockRegIo::new();
            let (status, returned) = match Gv100Registers::new(io, 0, variant) {
                Ok(_) => panic!("non-PF-monolithic variant must fail"),
                Err(err) => err,
            };
            assert_eq!(status, NvStatus::NOT_SUPPORTED);
            assert!(returned.writes.is_empty());
        }

        for bad_delta in [u32::MAX, 0xffff_f000, 1, 2, 3, 0x1001] {
            let io = MockRegIo::new();
            let (status, returned) =
                match Gv100Registers::new(io, bad_delta, RuntimeVariant::PfMonolithic) {
                    Ok(_) => panic!("bad fb_delta {bad_delta:#x} must fail"),
                    Err(err) => err,
                };
            assert_eq!(status, NvStatus::INVALID_ARGUMENT);
            assert!(returned.writes.is_empty());
        }

        let mut regs = Gv100Registers::new(MockRegIo::new(), 0x1000, RuntimeVariant::PfMonolithic)
            .ok()
            .expect("aligned PfMonolithic");
        assert_eq!(regs.clear_nonreplayable_interrupt(), Ok(()));
        assert!(regs.io.writes.is_empty());

        // Top two bits of index are masked off when publishing GET.
        assert_eq!(regs.publish_get(0xc000_0042), Ok(()));
        assert_eq!(regs.publish_get(0xffff_ffff), Ok(()));
        assert_eq!(regs.io.writes, [(0x101e2c, 0x42), (0x101e2c, 0x3fff_ffff)]);

        regs.io.fail_write = Some(INVALID_STATE);
        assert_eq!(regs.publish_get(0x7), Err(INVALID_STATE));
        let io = regs.into_io();
        assert_eq!(
            io.writes,
            [(0x101e2c, 0x42), (0x101e2c, 0x3fff_ffff), (0x101e2c, 0x7)]
        );
    }

    #[test]
    fn prepare_rejects_out_of_range_entries_and_rounds_unpublished_extent() {
        let max_entries = 16 * 1024 * 1024 / 32;
        for bad_entries in [0u32, max_entries + 1] {
            let (pci, dma) = open_test_dma();
            let (err, mut ring) = match LinuxFaultRing::<TrackedRegs>::prepare(dma, bad_entries) {
                Ok(_) => panic!("invalid entry count {bad_entries} must fail"),
                Err(pair) => pair,
            };
            assert_eq!(err, Error::Invalid);
            assert_eq!(ring.dma_address(), Err(Error::State));
            assert_eq!(ring.unpublished_extent(), Err(Error::State));
            assert_eq!(ring.flush_unpublished_cpu_writes(), Err(Error::State));
            let drops = Rc::new(Cell::new(0));
            // SAFETY: single-threaded host unit test with no hardware producer/IRQ; `activate`
            // validates ring state before exposing backing memory.
            let activate_err = unsafe { ring.activate(TrackedRegs::new(drops.clone())) };
            match activate_err {
                Err((Error::State, regs)) => {
                    assert_eq!(drops.get(), 0);
                    drop(regs);
                    assert_eq!(drops.get(), 1);
                }
                _ => panic!("activate must reject unallocated ring"),
            }
            assert_eq!(ring.close_unpublished(), Ok(()));
            assert_eq!(ring.close_unpublished(), Err(Error::State));
            assert_eq!(
                // SAFETY: `fixture_live_dma` reads a plain test counter.
                unsafe { fixture_live_dma() },
                0
            );
            // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
            let closed = unsafe { fixture_pci_close(pci) };
            assert_eq!(closed, 0);
        }

        // Exact max_entries (16 MiB) is accepted and preserves logical/backing extents.
        let (pci_max, dma_max) = open_test_dma();
        let mut ring_max = LinuxFaultRing::<TrackedRegs>::prepare(dma_max, max_entries)
            .ok()
            .expect("prepare max_entries");
        assert_eq!(ring_max.logical_bytes(), 16 * 1024 * 1024);
        let addr_max = ring_max.dma_address().expect("dma_address_max");
        assert_eq!(
            ring_max.unpublished_extent(),
            Ok((addr_max, 16 * 1024 * 1024))
        );
        assert_eq!(ring_max.close_unpublished(), Ok(()));
        // SAFETY: `pci_max` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        let closed_max = unsafe { fixture_pci_close(pci_max) };
        assert_eq!(closed_max, 0);

        // 1 entry = 32 bytes logical -> rounded up to 4096 bytes DMA backing.
        let (pci, dma) = open_test_dma();
        let mut ring = LinuxFaultRing::<TrackedRegs>::prepare(dma, 1)
            .ok()
            .expect("prepare 1 entry");
        assert_eq!(ring.logical_bytes(), 32);
        let addr = ring.dma_address().expect("dma_address");
        assert_eq!(ring.unpublished_extent(), Ok((addr, 4096)));
        assert_eq!(ring.flush_unpublished_cpu_writes(), Ok(()));
        assert_eq!(ring.close_unpublished(), Ok(()));
        assert_eq!(ring.dma_address(), Err(Error::State));
        assert_eq!(ring.unpublished_extent(), Err(Error::State));
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        let closed = unsafe { fixture_pci_close(pci) };
        assert_eq!(closed, 0);

        // 129 entries = 4128 bytes logical -> rounded up to 8192 bytes DMA backing.
        let (pci2, dma2) = open_test_dma();
        let mut ring2 = LinuxFaultRing::<TrackedRegs>::prepare(dma2, 129)
            .ok()
            .expect("prepare 129 entries");
        assert_eq!(ring2.logical_bytes(), 129 * 32);
        let addr2 = ring2.dma_address().expect("dma_address2");
        assert_eq!(ring2.unpublished_extent(), Ok((addr2, 8192)));
        assert_eq!(ring2.close_unpublished(), Ok(()));
        // SAFETY: `pci2` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        let closed2 = unsafe { fixture_pci_close(pci2) };
        assert_eq!(closed2, 0);
    }

    #[test]
    fn active_backing_protocol_enforces_order_and_clears_entire_packet() {
        let (pci, dma) = open_test_dma();
        let mut ring = LinuxFaultRing::<TrackedRegs>::prepare(dma, 4)
            .ok()
            .expect("prepare 4 entries");
        assert_eq!(ring.entries(), 4);

        // Before activation, every Backing operation fails with INVALID_STATE.
        assert_eq!(ring.clear_nonreplayable_interrupt(), Err(INVALID_STATE));
        assert_eq!(ring.header(0), Err(INVALID_STATE));
        assert_eq!(ring.acquire_payload(0), Err(INVALID_STATE));
        assert_eq!(ring.packet(0), Err(INVALID_STATE));
        assert_eq!(ring.clear_packet(0), Err(INVALID_STATE));
        assert_eq!(ring.release_writes(), Err(INVALID_STATE));
        assert_eq!(ring.publish_get(0), Err(INVALID_STATE));

        let drops = Rc::new(Cell::new(0));
        // SAFETY: unit test drives the mock DMA ring sequentially with no concurrent hardware producer.
        unsafe { ring.activate(TrackedRegs::new(drops.clone())) }
            .ok()
            .expect("activate");
        assert_eq!(ring.unpublished_extent(), Err(Error::State));
        assert_eq!(ring.flush_unpublished_cpu_writes(), Err(Error::State));
        assert_eq!(ring.close_unpublished(), Err(Error::State));

        // Double activation returns the second register owner untouched.
        let drops2 = Rc::new(Cell::new(0));
        // SAFETY: single-threaded host unit test with no hardware producer/IRQ; `activate` checks
        // ring state before modifying ownership or exposing backing memory.
        let double_activate = unsafe { ring.activate(TrackedRegs::new(drops2.clone())) };
        match double_activate {
            Err((Error::State, regs2)) => {
                assert_eq!(drops.get(), 0);
                assert_eq!(drops2.get(), 0);
                drop(regs2);
                assert_eq!(drops2.get(), 1);
            }
            _ => panic!("second activate must fail"),
        }

        // Out-of-range slot index is rejected.
        assert_eq!(ring.header(4), Err(INVALID_STATE));
        assert_eq!(ring.clear_packet(4), Err(INVALID_STATE));
        assert_eq!(ring.publish_get(4), Err(INVALID_STATE));

        // Zeroed slot has valid bit clear -> acquire/packet/clear all reject.
        assert_eq!(ring.header(1), Ok(0));
        assert_eq!(ring.acquire_payload(1), Err(INVALID_STATE));
        assert_eq!(ring.packet(1), Err(INVALID_STATE));
        assert_eq!(ring.clear_packet(1), Err(INVALID_STATE));

        // Populate slot 2 with a complete valid packet (bit 31 set in word 7).
        let expected = [
            0x1111_0001u32,
            0x2222_0002,
            0x3333_0003,
            0x4444_0004,
            0x5555_0005,
            0x6666_0006,
            0x7777_0007,
            0x8000_0008,
        ];
        {
            let b = ring.backing.expect("backing");
            let m = ring.mapping.expect("mapping");
            for (word, &val) in expected.iter().enumerate() {
                let off = 2u64 * 32 + (word as u64) * 4;
                // SAFETY: `off` is within slot 2 of the live mock coherent DMA mapping and no
                // hardware producer runs during this unit test.
                unsafe { ring.dma.write_shared_word(&b, &m, off, val.to_le()) }
                    .expect("seed packet word");
            }
        }

        assert_eq!(ring.header(2), Ok(expected[7]));
        // Packet read requires acquire_payload on the same index first and performs a CPU sync.
        assert_eq!(ring.packet(2), Err(INVALID_STATE));
        assert_eq!(ring.acquire_payload(1), Err(INVALID_STATE));
        // SAFETY: `fixture_dma_sync_cpu_count` reads a plain single-threaded test counter.
        let syncs_before = unsafe { fixture_dma_sync_cpu_count() };
        assert_eq!(ring.acquire_payload(2), Ok(()));
        // SAFETY: `fixture_dma_sync_cpu_count` reads a plain single-threaded test counter.
        let syncs_after = unsafe { fixture_dma_sync_cpu_count() };
        assert_eq!(syncs_after, syncs_before + 1);
        assert_eq!(ring.packet(1), Err(INVALID_STATE));
        assert_eq!(ring.packet(2), Ok(Packet(expected)));

        // clear_packet zeroes all 8 words and clears readable/acquired state.
        assert_eq!(ring.clear_packet(2), Ok(()));
        assert_eq!(ring.packet(2), Err(INVALID_STATE));
        assert_eq!(ring.acquire_payload(2), Err(INVALID_STATE));
        for word in 0..8 {
            assert_eq!(ring.read_word(2, word), Ok(0));
        }

        assert_eq!(ring.release_writes(), Ok(()));
        assert_eq!(ring.clear_nonreplayable_interrupt(), Ok(()));
        assert_eq!(ring.publish_get(2), Ok(()));

        // Propagate register errors from FaultRegisters.
        {
            let regs = ring.registers.as_mut().expect("active regs");
            regs.fail_clear = Some(NvStatus(0x3f));
            regs.fail_publish = Some(INVALID_STATE);
        }
        assert_eq!(ring.clear_nonreplayable_interrupt(), Err(NvStatus(0x3f)));
        assert_eq!(ring.publish_get(3), Err(INVALID_STATE));

        // Quiescence close retries cleanly after a transient DMA unmap failure (leaving
        // `mapping` still `Some` so the `retiring` guard alone blocks reactivation) and then
        // after a transient DMA context close failure.
        // SAFETY: `fixture_fail_unmaps` configures the single-threaded mock DMA fixture.
        unsafe { fixture_fail_unmaps(1) };
        // SAFETY: no producer or IRQ runs in this unit test.
        let unmap_fail = unsafe { ring.close_after_quiescence() };
        assert!(matches!(unmap_fail, Err(Error::Dma(_))));
        assert!(ring.mapping.is_some());
        assert_eq!(drops.get(), 0);
        assert_eq!(ring.header(0), Err(INVALID_STATE));

        // Reactivation is permanently forbidden once retiring even while `mapping` is still `Some`.
        let drops3 = Rc::new(Cell::new(0));
        // SAFETY: single-threaded host unit test with no hardware producer/IRQ; `activate` checks
        // ring state before modifying ownership or exposing backing memory.
        let reactivate = unsafe { ring.activate(TrackedRegs::new(drops3.clone())) };
        match reactivate {
            Err((Error::State, regs3)) => drop(regs3),
            _ => panic!("retiring ring must refuse reactivation while mapping is retained"),
        }
        assert_eq!(drops3.get(), 1);

        // Next retry unmaps+releases but hits a transient context-close failure, retaining regs.
        // SAFETY: `fixture_fail_context_closes` configures the single-threaded mock DMA fixture.
        unsafe { fixture_fail_context_closes(1) };
        // SAFETY: no producer or IRQ runs in this unit test.
        let first_close = unsafe { ring.close_after_quiescence() };
        assert!(matches!(first_close, Err(Error::Dma(_))));
        assert!(ring.mapping.is_none());
        assert_eq!(drops.get(), 0);

        // Retry succeeds and returns the retained register owner.
        // SAFETY: single-threaded host unit test; no concurrent producer or IRQ accesses the mock
        // DMA ring while quiescence close completes.
        let returned = unsafe { ring.close_after_quiescence() }
            .expect("retry close")
            .expect("returned regs");
        assert_eq!(returned.clears, 2);
        assert_eq!(returned.published, [2, 3]);
        assert_eq!(drops.get(), 0);
        drop(returned);
        assert_eq!(drops.get(), 1);

        // Second quiescence close after closed returns Error::State.
        // SAFETY: single-threaded host unit test with no concurrent producer/IRQ;
        // `close_after_quiescence` checks ring state before touching hardware or DMA.
        let second_close = unsafe { ring.close_after_quiescence() };
        assert!(matches!(second_close, Err(Error::State)));
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        let closed = unsafe { fixture_pci_close(pci) };
        assert_eq!(closed, 0);
    }
}
