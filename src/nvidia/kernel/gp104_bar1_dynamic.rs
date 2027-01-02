//! Pascal GP104 dynamic BAR1 hardware I/O adapter (`DynBar1Io`).
//!
//! Standalone building block for Milestone 5 C1 (Tesla P4 256 MiB BAR1 / 8 GiB VRAM).
//! Purely generic over [`Gp104Bar1Bus`] so all PRAMIN save/restore, `may_have_stored`
//! tracking, PRI-fault rejection, and Pascal MMU v2 PDB/TLB invalidation logic is
//! unit-testable with zero raw PCI pointers. Wired into `rmapi_engine.rs` for non-HSHUB Pascal.

use crate::bar1_dynamic_hw::DynBar1Io;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::bar0_poll::is_pri_fault_word;
use nv_rs_core::mmu::bar1_dynamic::{
    force_64k_for_aperture, should_use_dynamic_bar1, BAR1_MAILBOX_RESERVED, BAR1_PAGE_2M,
    BAR1_TOP_GUARD, BAR1_VA_GRANULE,
};
use nv_rs_core::rmapi::status;

/// `NV_PBUS_BAR0_WINDOW` (`0x1700`): selects the active 64 KiB PRAMIN VRAM window.
pub(crate) const PRAMIN_WIN_REG: u32 = 0x1700;
/// `NV_PRAMIN_DATA008` (`0x70_0000`): 1 MiB BAR0 aperture alias backed by `PRAMIN_WIN_REG`.
pub(crate) const PRAMIN_BASE: u32 = 0x70_0000;
/// `NV_UFLUSH_FB_FLUSH` (`0x7_0000`): flushes posted PRAMIN/BAR0 writes to VRAM.
pub(crate) const BUS_FLUSH_REG: u32 = 0x7_0000;
pub(crate) const BUS_FLUSH_TRIGGER: u32 = 1;
pub(crate) const BUS_FLUSH_PENDING_MASK: u32 = 3;
/// `NV_PFB_PRI_MMU_CTRL` (`0x10_0c80`): MMU invalidate FIFO space (`23:16`) and global ACK (`15`).
pub(crate) const MMU_CONTROL_REG: u32 = 0x10_0c80;
pub(crate) const MMU_CONTROL_QUEUE_MASK: u32 = 0x00ff_0000;
pub(crate) const MMU_CONTROL_ACK_BIT: u32 = 0x8000;
/// `NV_PFB_PRI_MMU_INVALIDATE_PDB` (`0x10_0cb8`).
pub(crate) const MMU_INVALIDATE_PDB_REG: u32 = 0x10_0cb8;
/// `NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB` (`0x10_0cec`).
pub(crate) const MMU_INVALIDATE_UPPER_REG: u32 = 0x10_0cec;
/// `NV_PFB_PRI_MMU_INVALIDATE` (`0x10_0cbc`).
pub(crate) const MMU_INVALIDATE_REG: u32 = 0x10_0cbc;
/// `NV_PFB_PRI_MMU_INVALIDATE` trigger for BAR1 PDB invalidation with `SYS_MEMBAR_TRUE`
/// (matches `bar1_bringup` and `invalidate_gv100_bar1_pci`).
pub(crate) const MMU_INVALIDATE_BAR1_TRIGGER: u32 = 0x8000_00c5;
/// Bounded poll limit matching `wait_gv100_mmu_pci`.
pub(crate) const MMU_WAIT_POLLS: u32 = 10_000;

/// Reserved floor at the bottom of GP104 BAR1 VA space (2 MiB).
///
/// Reserves `[0, 0x20_0000)` above the 512 KiB mailbox (`BAR1_MAILBOX_RESERVED`) so
/// dynamic BAR1 allocations stay 2 MiB-aligned and clear of low static/USERD mappings.
pub(crate) const GP104_BAR1_RESERVED_BASE: u64 = BAR1_PAGE_2M;

/// Validated dynamic BAR1 VA window plan for a Pascal GP104 aperture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gp104Bar1Plan {
    pub(crate) va_start: u64,
    pub(crate) va_end: u64,
    pub(crate) aperture_bytes: u64,
    pub(crate) force_64k: bool,
}

impl Gp104Bar1Plan {
    /// Computes the dynamic BAR1 VA range `[reserved_floor, align_down(aperture - 4 KiB, 64 KiB))`.
    ///
    /// Fails closed if `reserved_floor` is below `BAR1_MAILBOX_RESERVED`, if either boundary is
    /// misaligned to `BAR1_VA_GRANULE` / `BAR1_PAGE_2M`, or if `aperture_bytes` cannot fit a
    /// non-empty guarded range above `reserved_floor`.
    pub(crate) fn new(aperture_bytes: u64, reserved_floor: u64) -> Result<Self, NvStatus> {
        if reserved_floor < BAR1_MAILBOX_RESERVED
            || !reserved_floor.is_multiple_of(BAR1_VA_GRANULE)
            || !reserved_floor.is_multiple_of(BAR1_PAGE_2M)
            || !aperture_bytes.is_multiple_of(BAR1_VA_GRANULE)
            || !aperture_bytes.is_multiple_of(BAR1_PAGE_2M)
        {
            return Err(status::INVALID_ARGUMENT);
        }
        let guarded = aperture_bytes
            .checked_sub(BAR1_TOP_GUARD)
            .ok_or(status::INVALID_ARGUMENT)?;
        let va_end = guarded & !(BAR1_VA_GRANULE - 1);
        if va_end <= reserved_floor {
            return Err(status::INVALID_ARGUMENT);
        }
        let _ = va_end
            .checked_sub(reserved_floor)
            .ok_or(status::INVALID_ARGUMENT)?;
        Ok(Self {
            va_start: reserved_floor,
            va_end,
            aperture_bytes,
            force_64k: force_64k_for_aperture(aperture_bytes),
        })
    }

    /// Returns whether dynamic BAR1 should be enabled for `aperture_bytes` and `video_last`.
    pub(crate) const fn should_enable(aperture_bytes: u64, video_last: u64) -> bool {
        should_use_dynamic_bar1(aperture_bytes, video_last)
    }

    /// Usable dynamic BAR1 VA bytes (`va_end - va_start`).
    pub(crate) const fn dynamic_bytes(&self) -> Option<u64> {
        self.va_end.checked_sub(self.va_start)
    }
}

/// Minimal MMIO/VRAM bus contract required by [`Gp104Bar1Io`].
pub(crate) trait Gp104Bar1Bus {
    /// True when the GPU's MMIO/VRAM path is live and safe to touch.
    fn hw_live(&self) -> bool;
    /// Reads one 32-bit BAR0 register, failing closed on bus/transport error.
    fn read32_checked(&self, offset: u32) -> Result<u32, NvStatus>;
    /// Writes one 32-bit BAR0 register, failing closed on bus/transport error.
    fn write32_checked(&self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// Allocates one 4 KiB-aligned 4 KiB VRAM page for a BAR1 directory or page table.
    fn alloc_pt_page(&mut self) -> Option<u64>;
    /// Releases one 4 KiB VRAM page allocated by [`Self::alloc_pt_page`].
    fn free_pt_page(&mut self, phys: u64);
}

/// Pascal GP104 [`DynBar1Io`] implementation backed by PRAMIN and `NV_PFB_PRI_MMU_INVALIDATE`.
pub(crate) struct Gp104Bar1Io<B> {
    bus: B,
}

impl<B: Gp104Bar1Bus> Gp104Bar1Io<B> {
    pub(crate) const fn new(bus: B) -> Self {
        Self { bus }
    }

    #[cfg(test)]
    pub(crate) fn bus(&self) -> &B {
        &self.bus
    }

    #[inline]
    const fn mmu_entry_half_all_ones(val: u64) -> bool {
        (val as u32) == u32::MAX || ((val >> 32) as u32) == u32::MAX
    }

    #[inline]
    fn encode_vram_pdb_words(pdb: u64) -> Result<(u32, u32), NvStatus> {
        if pdb == 0 {
            return Err(status::INVALID_STATE);
        }
        let pdb_lo = (((pdb >> 12) as u32) & 0x0fff_ffff) << 4;
        let pdb_hi = ((pdb >> 40) as u32) & 0xf_ffff;
        Ok((pdb_lo, pdb_hi))
    }

    fn wait_mmu_bits(&self, mask: u32) -> Result<(), NvStatus> {
        for _ in 0..MMU_WAIT_POLLS {
            let state = self.bus.read32_checked(MMU_CONTROL_REG)?;
            if is_pri_fault_word(state) {
                return Err(status::INVALID_STATE);
            }
            if state & mask != 0 {
                return Ok(());
            }
        }
        Err(status::TIMEOUT)
    }

    fn flush_pramin_posted_writes(&self) -> Result<(), NvStatus> {
        self.bus.write32_checked(BUS_FLUSH_REG, BUS_FLUSH_TRIGGER)?;
        for _ in 0..MMU_WAIT_POLLS {
            let state = self.bus.read32_checked(BUS_FLUSH_REG)?;
            if is_pri_fault_word(state) {
                return Err(status::INVALID_STATE);
            }
            if state & BUS_FLUSH_PENDING_MASK == 0 {
                return Ok(());
            }
        }
        Err(status::TIMEOUT)
    }
}

impl<B: Gp104Bar1Bus> DynBar1Io for Gp104Bar1Io<B> {
    fn hw_live(&self) -> bool {
        self.bus.hw_live()
    }

    fn read64_checked(&self, phys: u64) -> Result<u64, NvStatus> {
        if !self.bus.hw_live() {
            return Err(status::INVALID_STATE);
        }
        let phys_hi = phys.checked_add(4).ok_or(status::INVALID_ADDRESS)?;
        let saved = self.bus.read32_checked(PRAMIN_WIN_REG)?;
        if is_pri_fault_word(saved) {
            return Err(status::INVALID_STATE);
        }
        let win_lo = (phys >> 16) as u32;
        let win_hi = (phys_hi >> 16) as u32;
        let res = (|| {
            self.bus.write32_checked(PRAMIN_WIN_REG, win_lo)?;
            let lo = self
                .bus
                .read32_checked(PRAMIN_BASE + (phys as u32 & 0xffff))?;
            if win_hi != win_lo {
                self.bus.write32_checked(PRAMIN_WIN_REG, win_hi)?;
            }
            let hi = self
                .bus
                .read32_checked(PRAMIN_BASE + (phys_hi as u32 & 0xffff))?;
            Ok((lo, hi))
        })();
        let restore = self.bus.write32_checked(PRAMIN_WIN_REG, saved);
        let (lo, hi) = res?;
        restore?;
        if is_pri_fault_word(lo) || is_pri_fault_word(hi) {
            return Err(status::INVALID_STATE);
        }
        let val = u64::from(lo) | (u64::from(hi) << 32);
        if Self::mmu_entry_half_all_ones(val) {
            return Err(status::INVALID_STATE);
        }
        Ok(val)
    }

    fn write64_checked(&self, phys: u64, value: u64) -> Result<(), (NvStatus, bool)> {
        if !self.bus.hw_live() {
            return Err((status::INVALID_STATE, false));
        }
        let phys_hi = phys.checked_add(4).ok_or((status::INVALID_ADDRESS, false))?;
        let saved = self
            .bus
            .read32_checked(PRAMIN_WIN_REG)
            .map_err(|st| (st, false))?;
        if is_pri_fault_word(saved) {
            return Err((status::INVALID_STATE, false));
        }
        let win_lo = (phys >> 16) as u32;
        let win_hi = (phys_hi >> 16) as u32;
        let mut may_have_stored = false;
        let res = (|| {
            self.bus.write32_checked(PRAMIN_WIN_REG, win_lo)?;
            may_have_stored = true;
            self.bus
                .write32_checked(PRAMIN_BASE + (phys as u32 & 0xffff), value as u32)?;
            if win_hi != win_lo {
                self.bus.write32_checked(PRAMIN_WIN_REG, win_hi)?;
            }
            self.bus
                .write32_checked(PRAMIN_BASE + (phys_hi as u32 & 0xffff), (value >> 32) as u32)
        })();
        let restore = self.bus.write32_checked(PRAMIN_WIN_REG, saved);
        if let Err(st) = res {
            return Err((st, may_have_stored));
        }
        restore.map_err(|st| (st, true))
    }

    fn alloc_pt_page(&mut self) -> Option<u64> {
        self.bus.alloc_pt_page()
    }

    fn free_pt_page(&mut self, phys: u64) {
        self.bus.free_pt_page(phys);
    }

    fn invalidate_bar1(&self, pde3: u64) -> Result<(), NvStatus> {
        if !self.bus.hw_live() {
            return Err(status::INVALID_STATE);
        }
        let (pdb_lo, pdb_hi) = Self::encode_vram_pdb_words(pde3)?;
        self.flush_pramin_posted_writes()?;
        self.wait_mmu_bits(MMU_CONTROL_QUEUE_MASK)?;
        self.bus.write32_checked(MMU_INVALIDATE_PDB_REG, pdb_lo)?;
        self.bus.write32_checked(MMU_INVALIDATE_UPPER_REG, pdb_hi)?;
        self.bus
            .write32_checked(MMU_INVALIDATE_REG, MMU_INVALIDATE_BAR1_TRIGGER)?;
        self.wait_mmu_bits(MMU_CONTROL_ACK_BIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct MockState {
        live: bool,
        regs: BTreeMap<u32, u32>,
        vram: BTreeMap<u32, u32>,
        ops: Vec<(char, u32, u32)>,
        fail_read_at: Option<u32>,
        fail_write_at: Option<u32>,
        fail_write_nth: Option<usize>,
        write_count: usize,
        mmu_polls: Vec<u32>,
        mmu_poll_idx: usize,
        next_page: u64,
        freed_pages: Vec<u64>,
    }

    impl MockState {
        fn new() -> Self {
            let mut regs = BTreeMap::new();
            regs.insert(PRAMIN_WIN_REG, 0x0000_0042);
            regs.insert(MMU_CONTROL_REG, 0x0008_8001);
            Self {
                live: true,
                regs,
                vram: BTreeMap::new(),
                ops: Vec::new(),
                fail_read_at: None,
                fail_write_at: None,
                fail_write_nth: None,
                write_count: 0,
                mmu_polls: Vec::new(),
                mmu_poll_idx: 0,
                next_page: 0x100_0000,
                freed_pages: Vec::new(),
            }
        }
    }

    struct MockBus {
        state: RefCell<MockState>,
    }

    impl MockBus {
        fn new(state: MockState) -> Self {
            Self {
                state: RefCell::new(state),
            }
        }
    }

    impl Gp104Bar1Bus for MockBus {
        fn hw_live(&self) -> bool {
            self.state.borrow().live
        }

        fn read32_checked(&self, offset: u32) -> Result<u32, NvStatus> {
            let mut s = self.state.borrow_mut();
            if s.fail_read_at == Some(offset) {
                s.ops.push(('R', offset, 0));
                return Err(status::INVALID_STATE);
            }
            let val = if offset == MMU_CONTROL_REG && s.mmu_poll_idx < s.mmu_polls.len() {
                let v = s.mmu_polls[s.mmu_poll_idx];
                s.mmu_poll_idx += 1;
                v
            } else if offset >= PRAMIN_BASE && offset < PRAMIN_BASE + 0x1_0000 {
                let win = *s.regs.get(&PRAMIN_WIN_REG).unwrap_or(&0);
                let addr = (win << 16) | (offset - PRAMIN_BASE);
                *s.vram.get(&addr).unwrap_or(&0)
            } else {
                *s.regs.get(&offset).unwrap_or(&0)
            };
            s.ops.push(('r', offset, val));
            Ok(val)
        }

        fn write32_checked(&self, offset: u32, value: u32) -> Result<(), NvStatus> {
            let mut s = self.state.borrow_mut();
            let nth = s.write_count;
            s.write_count += 1;
            if s.fail_write_nth == Some(nth) || s.fail_write_at == Some(offset) {
                s.ops.push(('W', offset, value));
                return Err(status::INVALID_STATE);
            }
            if offset >= PRAMIN_BASE && offset < PRAMIN_BASE + 0x1_0000 {
                let win = *s.regs.get(&PRAMIN_WIN_REG).unwrap_or(&0);
                let addr = (win << 16) | (offset - PRAMIN_BASE);
                s.vram.insert(addr, value);
            } else if offset == BUS_FLUSH_REG && (value & BUS_FLUSH_TRIGGER) != 0 {
                // Model hardware completing the flush request by clearing the trigger bit,
                // unless a test pre-seeded BUS_FLUSH_REG (e.g. PRI fault or stuck timeout).
                s.regs
                    .entry(BUS_FLUSH_REG)
                    .or_insert(value & !BUS_FLUSH_TRIGGER);
            } else {
                s.regs.insert(offset, value);
            }
            s.ops.push(('w', offset, value));
            Ok(())
        }

        fn alloc_pt_page(&mut self) -> Option<u64> {
            let mut s = self.state.borrow_mut();
            let page = s.next_page;
            s.next_page += 0x1000;
            Some(page)
        }

        fn free_pt_page(&mut self, phys: u64) {
            self.state.borrow_mut().freed_pages.push(phys);
        }
    }

    #[test]
    fn plan_normal_p4_aperture_and_rejections() {
        let p4_aperture = 0x1000_0000; // 256 MiB Tesla P4 BAR1
        let plan = Gp104Bar1Plan::new(p4_aperture, GP104_BAR1_RESERVED_BASE).unwrap();
        assert_eq!(plan.va_start, 0x20_0000);
        assert_eq!(plan.va_end, 0x0fff_0000);
        assert_eq!(plan.dynamic_bytes(), Some(0x0fdf_0000));
        assert!(plan.force_64k);
        assert!(Gp104Bar1Plan::should_enable(p4_aperture, 0x1_ffff_ffff));

        // Too-small aperture (== reserved floor) fails closed.
        assert_eq!(
            Gp104Bar1Plan::new(GP104_BAR1_RESERVED_BASE, GP104_BAR1_RESERVED_BASE),
            Err(status::INVALID_ARGUMENT)
        );
        // Misaligned aperture or floor fails closed.
        assert_eq!(
            Gp104Bar1Plan::new(p4_aperture + BAR1_VA_GRANULE, GP104_BAR1_RESERVED_BASE),
            Err(status::INVALID_ARGUMENT)
        );
        assert_eq!(
            Gp104Bar1Plan::new(p4_aperture, BAR1_MAILBOX_RESERVED),
            Err(status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn read64_same_and_cross_window_and_restores_window() {
        let mut st = MockState::new();
        st.vram.insert(0x0010_0008, 0x1122_3344);
        st.vram.insert(0x0010_000c, 0x5566_7788);
        st.vram.insert(0x0010_fffc, 0xaabb_ccdd);
        st.vram.insert(0x0011_0000, 0x0102_0304);
        let io = Gp104Bar1Io::new(MockBus::new(st));

        assert_eq!(io.read64_checked(0x0010_0008), Ok(0x5566_7788_1122_3344));
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        assert_eq!(io.read64_checked(0x0010_fffc), Ok(0x0102_0304_aabb_ccdd));
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);
    }

    #[test]
    fn read64_rejects_bad_saved_window_and_pri_fault_and_restores() {
        let mut st = MockState::new();
        st.regs.insert(PRAMIN_WIN_REG, u32::MAX);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.read64_checked(0x1000), Err(status::INVALID_STATE));
        assert!(io.bus().state.borrow().ops.iter().all(|&(k, _, _)| k != 'w'));

        let mut st = MockState::new();
        st.vram.insert(0x0010_0008, 0xbadf_5000);
        st.vram.insert(0x0010_000c, 0x0000_0001);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.read64_checked(0x0010_0008), Err(status::INVALID_STATE));
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        let mut st = MockState::new();
        st.vram.insert(0x0010_0008, 0x1234_5678);
        st.vram.insert(0x0010_000c, u32::MAX);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.read64_checked(0x0010_0008), Err(status::INVALID_STATE));
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        let mut st = MockState::new();
        st.fail_read_at = Some(PRAMIN_BASE + 8);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.read64_checked(0x0010_0008), Err(status::INVALID_STATE));
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);
    }

    #[test]
    fn write64_same_and_cross_window_and_may_have_stored() {
        let io = Gp104Bar1Io::new(MockBus::new(MockState::new()));
        assert_eq!(io.write64_checked(0x0012_0010, 0x0102_0304_0506_0708), Ok(()));
        assert_eq!(io.bus().state.borrow().vram[&0x0012_0010], 0x0506_0708);
        assert_eq!(io.bus().state.borrow().vram[&0x0012_0014], 0x0102_0304);
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        assert_eq!(io.write64_checked(0x0012_fffc, 0xdead_beef_cafe_babe), Ok(()));
        assert_eq!(io.bus().state.borrow().vram[&0x0012_fffc], 0xcafe_babe);
        assert_eq!(io.bus().state.borrow().vram[&0x0013_0000], 0xdead_beef);
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        // Fail before window select completes => may_have_stored == false, window restored.
        let mut st = MockState::new();
        st.fail_write_nth = Some(0);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(
            io.write64_checked(0x0012_0010, 0x1111_2222_3333_4444),
            Err((status::INVALID_STATE, false))
        );
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);

        // Fail on first VRAM store => may_have_stored == true, window restored.
        let mut st = MockState::new();
        st.fail_write_at = Some(PRAMIN_BASE + 0x10);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(
            io.write64_checked(0x0012_0010, 0x1111_2222_3333_4444),
            Err((status::INVALID_STATE, true))
        );
        assert_eq!(io.bus().state.borrow().regs[&PRAMIN_WIN_REG], 0x42);
    }

    #[test]
    fn invalidate_bar1_sequence_timeout_and_pri_fault() {
        let mut st = MockState::new();
        st.mmu_polls = std::vec![0x0000_0001, 0x0004_0001, 0x0000_0001, 0x0000_8001];
        let io = Gp104Bar1Io::new(MockBus::new(st));
        let pde3 = 0x0000_01ff_ffff_e000u64; // > 40-bit high PDB word exercised
        assert_eq!(io.invalidate_bar1(pde3), Ok(()));
        let ops = io.bus().state.borrow().ops.clone();
        let writes: Vec<(u32, u32)> = ops
            .iter()
            .filter(|&&(k, _, _)| k == 'w')
            .map(|&(_, off, val)| (off, val))
            .collect();
        assert_eq!(
            writes,
            std::vec![
                (BUS_FLUSH_REG, BUS_FLUSH_TRIGGER),
                (MMU_INVALIDATE_PDB_REG, 0xffff_ffe0),
                (MMU_INVALIDATE_UPPER_REG, 0x1),
                (MMU_INVALIDATE_REG, MMU_INVALIDATE_BAR1_TRIGGER),
            ]
        );
        // Posted write flush writes and polls BUS_FLUSH_REG before polling MMU_CONTROL_REG.
        assert_eq!(ops[0], ('w', BUS_FLUSH_REG, BUS_FLUSH_TRIGGER));
        assert_eq!(ops[1], ('r', BUS_FLUSH_REG, 0));

        // Zero PDB fails closed without issuing MMIO writes.
        assert_eq!(io.invalidate_bar1(0), Err(status::INVALID_STATE));

        // PRI fault and timeout on BUS_FLUSH_REG fail closed before MMU writes.
        let mut st = MockState::new();
        st.regs.insert(BUS_FLUSH_REG, 0xbad0_0001);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.invalidate_bar1(0x1000), Err(status::INVALID_STATE));
        assert!(io
            .bus()
            .state
            .borrow()
            .ops
            .iter()
            .all(|&(_, off, _)| off == BUS_FLUSH_REG));

        let mut st = MockState::new();
        st.regs.insert(BUS_FLUSH_REG, 1);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.invalidate_bar1(0x1000), Err(status::TIMEOUT));
        assert!(io
            .bus()
            .state
            .borrow()
            .ops
            .iter()
            .all(|&(_, off, _)| off == BUS_FLUSH_REG));

        // Timeout fails closed.
        let mut st = MockState::new();
        st.regs.insert(MMU_CONTROL_REG, 0x0000_0001);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.invalidate_bar1(0x1000), Err(status::TIMEOUT));

        // PRI fault on MMU_CONTROL_REG fails closed.
        let mut st = MockState::new();
        st.regs.insert(MMU_CONTROL_REG, 0xbad0_0001);
        let io = Gp104Bar1Io::new(MockBus::new(st));
        assert_eq!(io.invalidate_bar1(0x1000), Err(status::INVALID_STATE));

        // Page allocation delegation and hw_live() == false fail-closed.
        let mut st = MockState::new();
        st.live = false;
        let mut io = Gp104Bar1Io::new(MockBus::new(st));
        assert!(!io.hw_live());
        assert_eq!(io.read64_checked(0x1000), Err(status::INVALID_STATE));
        assert_eq!(io.write64_checked(0x1000, 1), Err((status::INVALID_STATE, false)));
        assert_eq!(io.invalidate_bar1(0x1000), Err(status::INVALID_STATE));
        let page = io.alloc_pt_page().unwrap();
        io.free_pt_page(page);
        assert_eq!(io.bus().state.borrow().freed_pages, std::vec![page]);
    }
}
