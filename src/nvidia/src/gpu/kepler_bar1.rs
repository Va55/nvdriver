//! Offline Kepler (`GK104`) BAR1 / PRAMIN / MMU-v1 VRAM allocator, table layout,
//! and BAR1 write/readback self-test helpers.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Reuses [`crate::gpu::legacy_hal::mmu_v1`] for PDE/PTE encoding and
//! [`crate::gpu::bar0_poll::is_pri_error_word`] for PRI-fault detection.
//! Hardware identity, VRAM sizing, thermal sensors, and fan PWM live in existing
//! upstream modules (`hardware.rs`, `thermal_power.rs`, `fan_cooler.rs`) and are
//! intentionally not duplicated here.
//!
//! Note on MMU-v1 big-page mode: GK104 selects 64 KiB vs 128 KiB big pages
//! globally via `NV_PFB_PRI_MMU_CTRL` bit 0 (`0x100c80`), **not** via instance
//! block `+0x200` bit 11 (which is GM20x+ only; see `legacy_hal.rs`).

use crate::gpu::bar0_poll::is_pri_error_word;
use crate::gpu::legacy_hal::mmu_v1::{
    self, PdeAperture, PdeMultiParams, PdeSize, PteAperture, PteParams,
};

/// Kepler `GK104` MMU / PRAMIN / BAR1 / BAR2 BAR0 register offsets.
pub const NV_PBUS_BAR0_WINDOW: u32 = 0x0000_1700;
pub const NV_PBUS_BAR1_BLOCK: u32 = 0x0000_1704;
/// Maxwell+ only (`GM107+`); unmapped on GK104 (reads `0xbad0_011f`).
pub const NV_PBUS_BIND_STATUS: u32 = 0x0000_1710;
pub const NV_PBUS_BAR2_BLOCK: u32 = 0x0000_1714;
pub const NV_PFIFO_INTR_0: u32 = 0x0000_2100;
pub const NV_PFIFO_INTR_0_MMU_FAULT: u32 = 1 << 28;
pub const NV_UFLUSH_FB_FLUSH: u32 = 0x0007_0000;
pub const NV_PRAMIN_BASE: u32 = 0x0070_0000;
pub const NV_RAMIN_PAGE_DIR_BASE_LO: u32 = 0x0200;
pub const NV_RAMIN_PAGE_DIR_BASE_HI: u32 = 0x0204;
pub const NV_RAMIN_ADR_LIMIT_LO: u32 = 0x0208;
pub const NV_RAMIN_ADR_LIMIT_HI: u32 = 0x020c;
pub const NV_PBUS_BAR1_BLOCK_VIRTUAL: u32 = 1 << 31;
pub const NV_PBUS_BIND_STATUS_BAR1_BUSY: u32 = 0x03;
pub const NV_PFB_MMU_INVALIDATE_ALL: u32 = 0x8000_0003;

/// Returns `true` if `raw` is a valid BAR0 register reading (neither bus-loss
/// `u32::MAX` nor a PRI error word `0xbad0_0000..=0xbadf_ffff`).
#[inline]
pub const fn bar0_value_valid(raw: u32) -> bool {
    raw != u32::MAX && !is_pri_error_word(raw)
}

/// Encodes the Kepler `NV_PBUS_BAR1_BLOCK` (`0x1704`) / `NV_PBUS_BAR2_BLOCK` (`0x1714`)
/// word for a 4 KiB-aligned VRAM instance block in virtual mode.
#[inline]
pub const fn encode_bar_block_vram(inst_phys: u64) -> u32 {
    NV_PBUS_BAR1_BLOCK_VIRTUAL | (((inst_phys >> 12) as u32) & 0x0fff_ffff)
}

/// Encodes a valid 4 KiB pitch video-memory MMU-v1 PTE for `phys`.
pub fn encode_small_vram_pte(phys: u64) -> u64 {
    mmu_v1::encode_pte(PteParams {
        valid: true,
        privilege: false,
        read_only: false,
        encrypted: false,
        phys_addr: phys,
        peer_id: 0,
        volatile: true,
        aperture: PteAperture::VideoMemory,
        lock: false,
        kind: mmu_v1::NV_MMU_PTE_KIND_PITCH,
        comptagline: 0,
        read_disable: false,
        write_disable: false,
    })
}

/// Simple `#![no_std]` bump allocator for Kepler VRAM instance blocks, page tables,
/// and scratch buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerVramAllocator {
    cursor: u64,
    limit: u64,
}

impl KeplerVramAllocator {
    pub const fn new(base: u64, size: u64) -> Self {
        Self {
            cursor: base,
            limit: base.saturating_add(size),
        }
    }

    /// Allocates `size` bytes aligned up to `align` (power of two, minimum 4096).
    pub fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        if !align.is_power_of_two() || size == 0 {
            return None;
        }
        let align = align.max(4096);
        let aligned = self.cursor.checked_add(align - 1)? & !(align - 1);
        let end = aligned.checked_add(size)?;
        if end > self.limit {
            return None;
        }
        self.cursor = end;
        Some(aligned)
    }
}

/// Result of the Kepler 2-level MMU-v1 + BAR1 VRAM write/readback self-test.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeplerBar1SelfTestResult {
    pub words_tested: u32,
    pub bar1_to_bar1_mismatches: u32,
    pub bar1_to_pramin_mismatches: u32,
    pub pramin_to_bar1_mismatches: u32,
    pub mmu_fault_before: u32,
    pub mmu_fault_after: u32,
    pub bind_timed_out: bool,
    pub tlb_timed_out: bool,
    pub restore_failed: bool,
    pub setup_failed: bool,
    pub write_failed: bool,
    pub data_phys: u64,
}

impl KeplerBar1SelfTestResult {
    pub const fn passed(&self) -> bool {
        self.words_tested > 0
            && self.bar1_to_bar1_mismatches == 0
            && self.bar1_to_pramin_mismatches == 0
            && self.pramin_to_bar1_mismatches == 0
            && !self.setup_failed
            && !self.write_failed
            && !self.bind_timed_out
            && !self.tlb_timed_out
            && !self.restore_failed
            && (self.mmu_fault_after & NV_PFIFO_INTR_0_MMU_FAULT) == 0
    }
}

fn wait_fb_flush(
    bar0_rd: &mut impl FnMut(u32) -> Option<u32>,
    bar0_wr: &mut impl FnMut(u32, u32) -> bool,
) -> bool {
    if !bar0_wr(NV_UFLUSH_FB_FLUSH, 1) {
        return false;
    }
    for _ in 0..4096 {
        match bar0_rd(NV_UFLUSH_FB_FLUSH) {
            Some(v) if !bar0_value_valid(v) => return false,
            Some(v) if (v & 1) == 0 => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

fn wait_mmu_fifo_empty(bar0_rd: &mut impl FnMut(u32) -> Option<u32>) -> bool {
    for _ in 0..10_000 {
        match bar0_rd(mmu_v1::NV_PFB_PRI_MMU_CTRL) {
            Some(v) if !bar0_value_valid(v) => return false,
            Some(v) if (v & mmu_v1::MMU_CTRL_PRI_FIFO_EMPTY) != 0 => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

/// Runs the Kepler 2-level MMU-v1 + BAR1 write/readback self-test:
/// 1. Allocates a 4 KiB instance block, 4 KiB PDE directory, 16 KiB small PT
///    (`PdeSize::Eighth`), and 4 KiB VRAM test page inside a single 64 KiB PRAMIN
///    window near top of VRAM.
/// 2. Programs PDE[0] -> PTE[0] -> `data_phys` via PRAMIN (`0x1700`/`0x700000`).
/// 3. Binds `NV_PBUS_BAR1_BLOCK` (`0x1704`), invalidates MMU TLB
///    (`0x100cb8`/`0x100cbc`/`0x100c80`), and flushes FB (`0x70000`).
/// 4. Writes 64 words via BAR1, verifies via BAR1 and PRAMIN; writes inverted
///    pattern via PRAMIN, verifies via BAR1; checks `NV_PFIFO_INTR_0` for zero
///    MMU faults.
/// 5. Always restores the original `BAR1_BLOCK` and `BAR0_WINDOW` and invalidates
///    TLB on exit.
pub fn run_kepler_bar1_selftest(
    vram_bytes: u64,
    bar1_bytes: u64,
    mut bar0_rd: impl FnMut(u32) -> Option<u32>,
    mut bar0_wr: impl FnMut(u32, u32) -> bool,
    mut bar1_rd: impl FnMut(u64) -> Option<u32>,
    mut bar1_wr: impl FnMut(u64, u32) -> bool,
) -> Option<KeplerBar1SelfTestResult> {
    if vram_bytes < (16u64 << 20) || bar1_bytes < 4096 {
        return None;
    }
    // Place all 4 structures inside one 64 KiB-aligned region at `vram_bytes - 2 MiB`.
    let base = (vram_bytes - (2u64 << 20)) & !0xffffu64;
    let mut alloc = KeplerVramAllocator::new(base, 64 * 1024);
    let inst_phys = alloc.alloc(4096, 4096)?;
    let pdb_phys = alloc.alloc(4096, 4096)?;
    let pt_phys = alloc.alloc(16 * 1024, 4096)?;
    let data_phys = alloc.alloc(4096, 4096)?;

    let saved_window = bar0_rd(NV_PBUS_BAR0_WINDOW).filter(|&v| bar0_value_valid(v))?;
    let saved_bar1_block = bar0_rd(NV_PBUS_BAR1_BLOCK).filter(|&v| bar0_value_valid(v))?;
    let mmu_fault_before = bar0_rd(NV_PFIFO_INTR_0)
        .filter(|&v| bar0_value_valid(v))
        .unwrap_or(0)
        & NV_PFIFO_INTR_0_MMU_FAULT;

    let mut result = KeplerBar1SelfTestResult {
        words_tested: 64,
        mmu_fault_before,
        data_phys,
        ..KeplerBar1SelfTestResult::default()
    };

    // Point PRAMIN (0x700000..0x7fffff) at our 64 KiB VRAM window (VID_MEM = target 0).
    let window_val = ((base >> 16) as u32) & 0x00ff_ffff;
    if !bar0_wr(NV_PBUS_BAR0_WINDOW, window_val) || bar0_rd(NV_PBUS_BAR0_WINDOW) != Some(window_val)
    {
        result.setup_failed = true;
        result.mmu_fault_after = match bar0_rd(NV_PFIFO_INTR_0) {
            Some(v) if bar0_value_valid(v) => v & NV_PFIFO_INTR_0_MMU_FAULT,
            _ => NV_PFIFO_INTR_0_MMU_FAULT,
        };
        let window_restored = bar0_wr(NV_PBUS_BAR0_WINDOW, saved_window)
            && bar0_rd(NV_PBUS_BAR0_WINDOW) == Some(saved_window);
        result.restore_failed = !window_restored;
        return Some(result);
    }

    let pramin_off =
        |phys: u64, byte_off: u32| -> u32 { NV_PRAMIN_BASE + ((phys - base) as u32) + byte_off };

    let setup_ok = (|| -> bool {
        // Zero instance block (first 0x220 bytes), PDE[0..4], and PTE[0..4].
        for off in (0..0x220u32).step_by(4) {
            if !bar0_wr(pramin_off(inst_phys, off), 0) {
                return false;
            }
        }
        for off in (0..32u32).step_by(4) {
            if !bar0_wr(pramin_off(pdb_phys, off), 0) || !bar0_wr(pramin_off(pt_phys, off), 0) {
                return false;
            }
        }

        // Write Kepler 2-level MMU-v1 PDE[0] (PdeSize::Eighth, small PT in VID_MEM).
        let pde0 = mmu_v1::encode_pde_multi(PdeMultiParams {
            aperture_big: PdeAperture::Invalid,
            size: PdeSize::Eighth,
            addr_big: 0,
            vol_big: false,
            aperture_small: PdeAperture::VideoMemory,
            vol_small: false,
            addr_small: pt_phys,
        });
        if !bar0_wr(pramin_off(pdb_phys, 0), pde0 as u32)
            || !bar0_wr(pramin_off(pdb_phys, 4), pte_hi(pde0))
        {
            return false;
        }

        // Write PTE[0] -> data_phys (4 KiB pitch, VID_MEM).
        let pte0 = encode_small_vram_pte(data_phys);
        if !bar0_wr(pramin_off(pt_phys, 0), pte0 as u32)
            || !bar0_wr(pramin_off(pt_phys, 4), pte_hi(pte0))
        {
            return false;
        }

        // Populate BAR1 instance block (+0x200..+0x20c). Do NOT set bit 11 (GM20x+ only).
        let va_limit = bar1_bytes.saturating_sub(1);
        let pdb_lo = (pdb_phys as u32) & 0xffff_f000;
        let pdb_hi = ((pdb_phys >> 32) as u32) & 0xff;
        let lim_lo = ((va_limit as u32) & 0xffff_f000) | 0x0fff;
        let lim_hi = ((va_limit >> 32) as u32) & 0xff;
        bar0_wr(pramin_off(inst_phys, NV_RAMIN_PAGE_DIR_BASE_LO), pdb_lo)
            && bar0_wr(pramin_off(inst_phys, NV_RAMIN_PAGE_DIR_BASE_HI), pdb_hi)
            && bar0_wr(pramin_off(inst_phys, NV_RAMIN_ADR_LIMIT_LO), lim_lo)
            && bar0_wr(pramin_off(inst_phys, NV_RAMIN_ADR_LIMIT_HI), lim_hi)
            && wait_fb_flush(&mut bar0_rd, &mut bar0_wr)
    })();

    if setup_ok {
        // Bind BAR1 to inst_phys. On GK104, 0x1710 (NV_PBUS_BIND_STATUS) is unmapped
        // (reads 0xbad0_011f; introduced in GM107). A posted readback of 0x1704 plus
        // NV_PFB_PRI_MMU_INVALIDATE synchronizes the bind on Kepler; bus loss (u32::MAX)
        // or None is still a failure.
        // stock divergence SD-5410: stock waits on the bind status; this posted readback
        // stands in for that wait on GK104.
        let bar1_block_val = encode_bar_block_vram(inst_phys);
        let mut bind_timed_out = !bar0_wr(NV_PBUS_BAR1_BLOCK, bar1_block_val)
            || bar0_rd(NV_PBUS_BAR1_BLOCK) != Some(bar1_block_val);
        if !bind_timed_out {
            match bar0_rd(NV_PBUS_BIND_STATUS) {
                None | Some(u32::MAX) => bind_timed_out = true,
                Some(v) if is_pri_error_word(v) => {
                    // Expected unmapped register on GK104 (`0xbad0_011f`).
                }
                Some(_) => {
                    bind_timed_out = true;
                    for _ in 0..10_000 {
                        match bar0_rd(NV_PBUS_BIND_STATUS) {
                            Some(v) if !bar0_value_valid(v) => break,
                            Some(v) if (v & NV_PBUS_BIND_STATUS_BAR1_BUSY) == 0 => {
                                bind_timed_out = false;
                                break;
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                }
            }
        }
        result.bind_timed_out = bind_timed_out;

        // Invalidate all PDBs (`NV_PFB_MMU_INVALIDATE_ALL` sets `ALL_PDB`, so per
        // `mmu::kepler_tlb::invalidate_trace` the `0x100cb8` PDB write is omitted).
        // stock divergence SD-5410b: 580 `legacy_hal::mmu_v1` writes `0x100cb8`,
        // while 470.256.02 `_nv021829rm` (and this path) skip it when `ALL_PDB` is set.
        let mut tlb_space = false;
        for _ in 0..10_000 {
            match bar0_rd(mmu_v1::NV_PFB_PRI_MMU_CTRL) {
                Some(v) if !bar0_value_valid(v) => break,
                Some(v) if ((v >> 16) & 0xff) != 0 => {
                    tlb_space = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        let tlb_timed_out = !(tlb_space
            && bar0_wr(mmu_v1::NV_PFB_PRI_MMU_INVALIDATE, NV_PFB_MMU_INVALIDATE_ALL)
            && wait_mmu_fifo_empty(&mut bar0_rd));
        result.tlb_timed_out = tlb_timed_out;

        if !bind_timed_out && !tlb_timed_out {
            // Phase 1: write 64 words through BAR1, read back via BAR1 and PRAMIN.
            for i in 0..64u32 {
                let pat = 0xa55a_0000u32 ^ i.wrapping_mul(0x0101_0101);
                if !bar1_wr(u64::from(i * 4), pat) {
                    result.write_failed = true;
                }
            }
            if wait_fb_flush(&mut bar0_rd, &mut bar0_wr) {
                for i in 0..64u32 {
                    let pat = 0xa55a_0000u32 ^ i.wrapping_mul(0x0101_0101);
                    if bar1_rd(u64::from(i * 4)) != Some(pat) {
                        result.bar1_to_bar1_mismatches += 1;
                    }
                    if bar0_rd(pramin_off(data_phys, i * 4)) != Some(pat) {
                        result.bar1_to_pramin_mismatches += 1;
                    }
                }
            } else {
                result.tlb_timed_out = true;
            }

            // Phase 2: write inverted pattern via PRAMIN, flush, read back via BAR1.
            for i in 0..64u32 {
                let pat = !(0xa55a_0000u32 ^ i.wrapping_mul(0x0101_0101));
                if !bar0_wr(pramin_off(data_phys, i * 4), pat) {
                    result.write_failed = true;
                }
            }
            if wait_fb_flush(&mut bar0_rd, &mut bar0_wr) {
                for i in 0..64u32 {
                    let pat = !(0xa55a_0000u32 ^ i.wrapping_mul(0x0101_0101));
                    if bar1_rd(u64::from(i * 4)) != Some(pat) {
                        result.pramin_to_bar1_mismatches += 1;
                    }
                }
            } else {
                result.tlb_timed_out = true;
            }
        }
    } else {
        result.setup_failed = true;
    }

    result.mmu_fault_after = match bar0_rd(NV_PFIFO_INTR_0) {
        Some(v) if bar0_value_valid(v) => v & NV_PFIFO_INTR_0_MMU_FAULT,
        _ => NV_PFIFO_INTR_0_MMU_FAULT,
    };

    // Always restore BAR1_BLOCK, BAR0_WINDOW, and invalidate TLB on exit, and
    // record any restore failure so `passed()` stays false.
    let bar1_restored = bar0_wr(NV_PBUS_BAR1_BLOCK, saved_bar1_block)
        && bar0_rd(NV_PBUS_BAR1_BLOCK) == Some(saved_bar1_block);
    // Wait for the restored bind to clear BUSY. Only a GK104 PRI-error read (unmapped
    // register) is accepted without a wait; bus loss, None, or a stuck BUSY is a failure.
    let mut bind_restore_ok = bar1_restored;
    if bar1_restored {
        match bar0_rd(NV_PBUS_BIND_STATUS) {
            Some(v) if is_pri_error_word(v) => {
                // Expected unmapped register on GK104 (`0xbad0_011f`).
            }
            Some(v) if bar0_value_valid(v) => {
                bind_restore_ok = false;
                for _ in 0..10_000 {
                    match bar0_rd(NV_PBUS_BIND_STATUS) {
                        Some(v) if !bar0_value_valid(v) => break,
                        Some(v) if (v & NV_PBUS_BIND_STATUS_BAR1_BUSY) == 0 => {
                            bind_restore_ok = true;
                            break;
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
            _ => bind_restore_ok = false,
        }
    }
    let tlb_restored = bar0_wr(mmu_v1::NV_PFB_PRI_MMU_INVALIDATE, NV_PFB_MMU_INVALIDATE_ALL)
        && wait_mmu_fifo_empty(&mut bar0_rd);
    let window_restored = bar0_wr(NV_PBUS_BAR0_WINDOW, saved_window)
        && bar0_rd(NV_PBUS_BAR0_WINDOW) == Some(saved_window);
    result.restore_failed = !bar1_restored || !bind_restore_ok || !tlb_restored || !window_restored;

    Some(result)
}

#[inline]
const fn pte_hi(entry: u64) -> u32 {
    (entry >> 32) as u32
}

/// Compute's BAR1 address space (USERD at VA 2 MiB), optionally with an identity
/// map of the display's VRAM range so the display can keep writing through BAR1
/// while compute holds it.
pub mod bar1_tables {
    use super::{encode_small_vram_pte, PdeSize};

    pub const PAGE: u64 = 0x1000;
    /// The page directory is four pages whatever it holds.
    pub const PDB_PAGES: u64 = 4;
    /// Identity range, VA = VRAM: the display's VRAM (16 MiB up to the heap).
    pub const IDENTITY_START: u64 = 16 << 20;
    pub const IDENTITY_END: u64 = 64 << 20;

    /// Where the pieces of one allocation sit, as byte offsets from its start.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TableLayout {
        pub pt_offset: u64,
        pub instance_offset: u64,
        /// Bytes to allocate (tables plus the instance page) and to zero.
        pub total: u64,
        pub pde_size: PdeSize,
    }

    /// Page-table pages in the allocation: 32 for identity, else 4.
    pub const fn pt_page_count(identity: bool) -> u64 {
        if identity {
            32
        } else {
            4
        }
    }

    pub const fn layout(identity: bool) -> TableLayout {
        let pt_pages = pt_page_count(identity);
        TableLayout {
            pt_offset: PDB_PAGES * PAGE,
            instance_offset: (PDB_PAGES + pt_pages) * PAGE,
            total: (PDB_PAGES + pt_pages + 1) * PAGE,
            pde_size: if identity {
                PdeSize::Full
            } else {
                PdeSize::Eighth
            },
        }
    }

    /// VA span the page tables of `layout(identity)` can map (512 PTEs per page).
    pub const fn coverage(identity: bool) -> u64 {
        pt_page_count(identity) * (PAGE / 8) * PAGE
    }

    /// Whether the USERD range fits inside the page tables of `layout(identity)`.
    pub const fn covers(userd_va: u64, userd_bytes: u64, identity: bool) -> bool {
        userd_va.saturating_add(userd_bytes) <= coverage(identity)
    }

    /// The address-space limit written to the instance block (`+0x208`), or `None`
    /// if the range does not fit the page tables or is empty (no last byte).
    pub const fn limit(userd_va: u64, userd_bytes: u64, identity: bool) -> Option<u64> {
        if !covers(userd_va, userd_bytes, identity) {
            return None;
        }
        let end = userd_va + userd_bytes;
        let end = if identity && end < IDENTITY_END {
            IDENTITY_END
        } else {
            end
        };
        end.checked_sub(1)
    }

    /// Index in the 4 KiB page table of the page at `va` (within its 64 MiB PDE).
    /// Callers must check [`covers`] first: an index past the table's PTEs would
    /// write outside the allocation.
    pub const fn pte_index(va: u64) -> u64 {
        (va & ((64 << 20) - 1)) / PAGE
    }

    /// PTE for one 4 KiB page of video memory at `phys`.
    pub fn pte(phys: u64) -> u64 {
        encode_small_vram_pte(phys)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::gpu::legacy_hal::mmu_v1;

        #[test]
        fn layouts_have_expected_page_counts() {
            let small = layout(false);
            assert_eq!((small.total, small.instance_offset), (9 * PAGE, 8 * PAGE));
            assert_eq!(small.pde_size, PdeSize::Eighth);
            let big = layout(true);
            assert_eq!(big.pt_offset, 4 * PAGE);
            assert_eq!((big.instance_offset, big.total), (36 * PAGE, 37 * PAGE));
            assert_eq!(big.pde_size, PdeSize::Full);
            assert_eq!((big.instance_offset - big.pt_offset) / 8 * PAGE, 64 << 20);
        }

        #[test]
        fn limit_covers_identity_range_and_userd() {
            let userd = (0x20_0000, 0x10_0000);
            assert_eq!(limit(userd.0, userd.1, false), Some(0x2f_ffff));
            assert_eq!(limit(userd.0, userd.1, true), Some((64 << 20) - 1));
            assert_eq!(limit(0x20_0000, 0x80_0000, true), Some((64 << 20) - 1));
        }

        #[test]
        fn limit_rejects_ranges_past_the_page_tables() {
            // Non-identity tables map 8 MiB; 2 MiB + 8 MiB is past the end.
            assert_eq!(coverage(false), 8 << 20);
            assert_eq!(limit(0x20_0000, 0x60_0000, false), Some((8 << 20) - 1));
            assert_eq!(limit(0x20_0000, 0x80_0000, false), None);
            assert!(!covers(IDENTITY_END, 1, true));
            assert_eq!(limit(IDENTITY_END, PAGE, true), None);
        }

        #[test]
        fn limit_rejects_empty_range() {
            assert_eq!(limit(0, 0, false), None);
            assert_eq!(limit(0, 0, true), Some((64 << 20) - 1));
        }

        #[test]
        fn pte_indices_put_userd_and_display_range_in_one_table() {
            assert_eq!(pte_index(0x20_0000), 512);
            assert_eq!(pte_index(IDENTITY_START), 4096);
            assert_eq!(pte_index(IDENTITY_END - PAGE), 16383);
            assert_eq!((IDENTITY_END - IDENTITY_START) / PAGE, 12_288);
        }

        #[test]
        fn pte_encodes_phys_page() {
            let raw = pte(IDENTITY_START + 5 * PAGE);
            let decoded = mmu_v1::decode_pte(raw);
            assert!(decoded.valid);
            assert_eq!(decoded.phys_addr, IDENTITY_START + 5 * PAGE);
            assert_ne!(pte(0x20_0000), pte(0x20_1000));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::collections::BTreeMap;

    #[test]
    fn allocator_aligns_and_bounds_checks() {
        let mut alloc = KeplerVramAllocator::new(0x1000_0000, 0x8000);
        assert_eq!(alloc.alloc(0, 4096), None);
        assert_eq!(alloc.alloc(4096, 3000), None);
        assert_eq!(alloc.alloc(128, 128), Some(0x1000_0000));
        assert_eq!(alloc.alloc(4096, 4096), Some(0x1000_1000));
        assert_eq!(alloc.alloc(0x8000, 4096), None);
    }

    #[test]
    fn bar_block_encoding_sets_virtual_bit_and_page_frame() {
        assert_eq!(encode_bar_block_vram(0x1_0000_0000), 0x8010_0000);
        assert_eq!(encode_bar_block_vram(0x0020_1000), 0x8000_0201);
        assert!(!bar0_value_valid(u32::MAX));
        assert!(!bar0_value_valid(0xbad0_011f));
        assert!(bar0_value_valid(0));
    }

    #[test]
    fn selftest_passes_and_restores_saved_registers() {
        use core::cell::RefCell;

        let regs: RefCell<BTreeMap<u32, u32>> = RefCell::new(BTreeMap::new());
        let vram: RefCell<BTreeMap<u64, u32>> = RefCell::new(BTreeMap::new());
        {
            let mut r = regs.borrow_mut();
            r.insert(NV_PBUS_BAR0_WINDOW, 0x0000_00aa);
            r.insert(NV_PBUS_BAR1_BLOCK, 0x8000_0055);
            r.insert(NV_PBUS_BIND_STATUS, 0xbad0_011f); // GK104 unmapped
            r.insert(
                mmu_v1::NV_PFB_PRI_MMU_CTRL,
                0x0001_0000 | mmu_v1::MMU_CTRL_PRI_FIFO_EMPTY,
            );
            r.insert(NV_UFLUSH_FB_FLUSH, 0);
            r.insert(NV_PFIFO_INTR_0, 0);
        }

        let base = ((64u64 << 20) - (2u64 << 20)) & !0xffffu64;
        let data_phys = base + 4096 + 4096 + 16 * 1024;
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow()
                        .get(&(win + u64::from(r - NV_PRAMIN_BASE)))
                        .copied()
                } else {
                    regs.borrow().get(&r).copied()
                }
            },
            |r, v| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow_mut()
                        .insert(win + u64::from(r - NV_PRAMIN_BASE), v);
                } else if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |off| vram.borrow().get(&(data_phys + off)).copied(),
            |off, v| {
                vram.borrow_mut().insert(data_phys + off, v);
                true
            },
        )
        .expect("selftest completed");

        assert!(res.passed(), "{res:?}");
        assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
        assert_eq!(regs.borrow()[&NV_PBUS_BAR1_BLOCK], 0x8000_0055);
        // Instance block +0x200 must NOT set GM20x+ bit 11.
        let inst_pdb_lo = vram.borrow()[&(base + NV_RAMIN_PAGE_DIR_BASE_LO as u64)];
        assert_eq!(inst_pdb_lo & (1 << 11), 0);
    }

    #[test]
    fn selftest_fails_closed_on_pri_fault_in_mmu_ctrl() {
        use core::cell::RefCell;

        let regs: RefCell<BTreeMap<u32, u32>> = RefCell::new(BTreeMap::new());
        {
            let mut r = regs.borrow_mut();
            r.insert(NV_PBUS_BAR0_WINDOW, 0x0000_00aa);
            r.insert(NV_PBUS_BAR1_BLOCK, 0x8000_0055);
            r.insert(NV_PBUS_BIND_STATUS, 0xbad0_011f);
            r.insert(mmu_v1::NV_PFB_PRI_MMU_CTRL, 0xbadf_5000);
            r.insert(NV_UFLUSH_FB_FLUSH, 0);
            r.insert(NV_PFIFO_INTR_0, 0);
        }

        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |_| Some(0),
            |_, _| true,
        )
        .expect("selftest returns timeout result");

        assert!(!res.passed());
        assert!(res.tlb_timed_out);
        assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
        assert_eq!(regs.borrow()[&NV_PBUS_BAR1_BLOCK], 0x8000_0055);
    }

    #[test]
    fn selftest_rejects_bus_loss_and_restore_failures() {
        use core::cell::RefCell;

        let make_regs = || {
            let regs: RefCell<BTreeMap<u32, u32>> = RefCell::new(BTreeMap::new());
            let mut r = regs.borrow_mut();
            r.insert(NV_PBUS_BAR0_WINDOW, 0x0000_00aa);
            r.insert(NV_PBUS_BAR1_BLOCK, 0x8000_0055);
            r.insert(NV_PBUS_BIND_STATUS, 0xbad0_011f);
            r.insert(
                mmu_v1::NV_PFB_PRI_MMU_CTRL,
                0x0001_0000 | mmu_v1::MMU_CTRL_PRI_FIFO_EMPTY,
            );
            r.insert(NV_UFLUSH_FB_FLUSH, 0);
            r.insert(NV_PFIFO_INTR_0, 0);
            drop(r);
            regs
        };

        // Bus loss (u32::MAX) on NV_PBUS_BIND_STATUS must fail, not mimic unmapped GK104.
        let regs = make_regs();
        regs.borrow_mut().insert(NV_PBUS_BIND_STATUS, u32::MAX);
        let vram: RefCell<BTreeMap<u64, u32>> = RefCell::new(BTreeMap::new());
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow()
                        .get(&(win + u64::from(r - NV_PRAMIN_BASE)))
                        .copied()
                } else {
                    regs.borrow().get(&r).copied()
                }
            },
            |r, v| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow_mut()
                        .insert(win + u64::from(r - NV_PRAMIN_BASE), v);
                } else if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |_| Some(0),
            |_, _| true,
        )
        .expect("selftest completes");
        assert!(res.bind_timed_out);
        assert!(!res.passed());

        // Rejecting BAR1_BLOCK restore must fail passed() while still restoring BAR0_WINDOW.
        let regs = make_regs();
        let vram: RefCell<BTreeMap<u64, u32>> = RefCell::new(BTreeMap::new());
        let base = ((64u64 << 20) - (2u64 << 20)) & !0xffffu64;
        let data_phys = base + 4096 + 4096 + 16 * 1024;
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow()
                        .get(&(win + u64::from(r - NV_PRAMIN_BASE)))
                        .copied()
                } else {
                    regs.borrow().get(&r).copied()
                }
            },
            |r, v| {
                if r == NV_PBUS_BAR1_BLOCK && v == 0x8000_0055 {
                    return false;
                }
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    let win = u64::from(regs.borrow()[&NV_PBUS_BAR0_WINDOW] & 0x00ff_ffff) << 16;
                    vram.borrow_mut()
                        .insert(win + u64::from(r - NV_PRAMIN_BASE), v);
                } else if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |off| vram.borrow().get(&(data_phys + off)).copied(),
            |off, v| {
                vram.borrow_mut().insert(data_phys + off, v);
                true
            },
        )
        .expect("selftest completes");
        assert!(res.restore_failed);
        assert!(!res.passed());
        assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
    }

    /// Registers for a GK104 that binds and flushes cleanly.
    fn gk104_regs() -> core::cell::RefCell<BTreeMap<u32, u32>> {
        let regs = core::cell::RefCell::new(BTreeMap::new());
        {
            let mut r = regs.borrow_mut();
            r.insert(NV_PBUS_BAR0_WINDOW, 0x0000_00aa);
            r.insert(NV_PBUS_BAR1_BLOCK, 0x8000_0055);
            r.insert(NV_PBUS_BIND_STATUS, 0xbad0_011f);
            r.insert(
                mmu_v1::NV_PFB_PRI_MMU_CTRL,
                0x0001_0000 | mmu_v1::MMU_CTRL_PRI_FIFO_EMPTY,
            );
            r.insert(NV_UFLUSH_FB_FLUSH, 0);
            r.insert(NV_PFIFO_INTR_0, 0);
        }
        regs
    }

    #[test]
    fn selftest_fails_when_setup_write_is_rejected() {
        let regs = gk104_regs();
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                    return false;
                }
                regs.borrow_mut().insert(r, v);
                true
            },
            |_| Some(0),
            |_, _| true,
        )
        .expect("selftest completes");

        assert!(res.setup_failed);
        assert!(!res.passed());
        assert_eq!(regs.borrow()[&NV_PBUS_BAR1_BLOCK], 0x8000_0055);
    }

    #[test]
    fn selftest_fails_when_pattern_write_is_rejected() {
        let regs = gk104_regs();
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |_| Some(0),
            |_, _| false,
        )
        .expect("selftest completes");

        assert!(res.write_failed);
        assert!(!res.setup_failed);
        assert!(!res.passed());
    }

    #[test]
    fn selftest_fails_when_final_tlb_invalidate_is_rejected() {
        use core::cell::Cell;

        let regs = gk104_regs();
        // Reject only the cleanup invalidate, which comes after BAR1_BLOCK is restored.
        let restored = Cell::new(false);
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_PBUS_BAR1_BLOCK && v == 0x8000_0055 {
                    restored.set(true);
                }
                if r == mmu_v1::NV_PFB_PRI_MMU_INVALIDATE && restored.get() {
                    return false;
                }
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |_| Some(0),
            |_, _| true,
        )
        .expect("selftest completes");

        assert!(!res.tlb_timed_out);
        assert!(res.restore_failed);
        assert!(!res.passed());
        assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
    }

    #[test]
    fn selftest_fails_when_final_tlb_invalidate_does_not_complete() {
        use core::cell::Cell;

        for stalled_ctrl in [Some(0x0001_0000), Some(0xbad0_011f), None] {
            let regs = gk104_regs();
            let vram = core::cell::RefCell::new(BTreeMap::<u64, u32>::new());
            let data_phys = ((64u64 << 20) - 64 * 1024) + 0x7000;
            let bar1_restored = Cell::new(false);
            let cleanup_invalidate_seen = Cell::new(false);
            let res = run_kepler_bar1_selftest(
                64u64 << 20,
                64 * 1024,
                |r| {
                    if r == mmu_v1::NV_PFB_PRI_MMU_CTRL && cleanup_invalidate_seen.get() {
                        return stalled_ctrl;
                    }
                    regs.borrow().get(&r).copied()
                },
                |r, v| {
                    if r == NV_PBUS_BAR1_BLOCK && v == 0x8000_0055 {
                        bar1_restored.set(true);
                    }
                    if r == mmu_v1::NV_PFB_PRI_MMU_INVALIDATE && bar1_restored.get() {
                        cleanup_invalidate_seen.set(true);
                    }
                    if r == NV_UFLUSH_FB_FLUSH {
                        regs.borrow_mut().insert(r, 0);
                    } else {
                        regs.borrow_mut().insert(r, v);
                    }
                    true
                },
                |off| vram.borrow().get(&(data_phys + off)).copied(),
                |off, v| {
                    vram.borrow_mut().insert(data_phys + off, v);
                    true
                },
            )
            .expect("selftest completes");

            assert!(cleanup_invalidate_seen.get());
            assert!(!res.tlb_timed_out);
            assert!(res.restore_failed);
            assert!(!res.passed());
            // BAR0 window restore must still run after cleanup TLB failure.
            assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
        }
    }

    #[test]
    fn selftest_fails_when_bar0_window_restore_readback_mismatches() {
        let regs = gk104_regs();
        let vram = core::cell::RefCell::new(BTreeMap::<u64, u32>::new());
        let data_phys = ((64u64 << 20) - 64 * 1024) + 0x7000;
        let mut drop_window_restore = false;
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_PBUS_BAR0_WINDOW && v == 0x0000_00aa && drop_window_restore {
                    // Simulate a lost write: claim acceptance while leaving stale test window.
                    return true;
                }
                if r == NV_PBUS_BAR0_WINDOW && v != 0x0000_00aa {
                    drop_window_restore = true;
                }
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |off| vram.borrow().get(&(data_phys + off)).copied(),
            |off, v| {
                vram.borrow_mut().insert(data_phys + off, v);
                true
            },
        )
        .expect("selftest completes");

        assert!(res.restore_failed);
        assert!(!res.passed());
        assert_ne!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
    }

    #[test]
    fn selftest_fails_when_bar1_block_restore_readback_mismatches() {
        let regs = gk104_regs();
        let vram = core::cell::RefCell::new(BTreeMap::<u64, u32>::new());
        let data_phys = ((64u64 << 20) - 64 * 1024) + 0x7000;
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_PBUS_BAR1_BLOCK && v == 0x8000_0055 {
                    // Simulate a lost restore: claim acceptance, keep the bound block.
                    return true;
                }
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |off| vram.borrow().get(&(data_phys + off)).copied(),
            |off, v| {
                vram.borrow_mut().insert(data_phys + off, v);
                true
            },
        )
        .expect("selftest completes");

        assert!(res.restore_failed);
        assert!(!res.passed());
        assert_ne!(regs.borrow()[&NV_PBUS_BAR1_BLOCK], 0x8000_0055);
    }

    #[test]
    fn selftest_fails_when_bind_status_stays_busy_on_restore() {
        // Once BAR1_BLOCK is restored, BIND_STATUS is held BUSY (or reads bus loss).
        for stuck in [NV_PBUS_BIND_STATUS_BAR1_BUSY, u32::MAX] {
            let regs = gk104_regs();
            let vram = core::cell::RefCell::new(BTreeMap::<u64, u32>::new());
            let data_phys = ((64u64 << 20) - 64 * 1024) + 0x7000;
            let res = run_kepler_bar1_selftest(
                64u64 << 20,
                64 * 1024,
                |r| regs.borrow().get(&r).copied(),
                |r, v| {
                    if r == NV_PBUS_BAR1_BLOCK && v == 0x8000_0055 {
                        regs.borrow_mut().insert(NV_PBUS_BIND_STATUS, stuck);
                    }
                    if r == NV_UFLUSH_FB_FLUSH {
                        regs.borrow_mut().insert(r, 0);
                    } else {
                        regs.borrow_mut().insert(r, v);
                    }
                    true
                },
                |off| vram.borrow().get(&(data_phys + off)).copied(),
                |off, v| {
                    vram.borrow_mut().insert(data_phys + off, v);
                    true
                },
            )
            .expect("selftest completes");

            assert!(!res.tlb_timed_out);
            assert!(!res.bind_timed_out);
            assert!(res.restore_failed, "stuck {stuck:#x}");
            assert!(!res.passed());
            assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
        }
    }

    #[test]
    fn selftest_aborts_before_pramin_when_bar0_window_setup_write_is_lost() {
        use core::cell::Cell;

        for lose_restore in [false, true] {
            let regs = gk104_regs();
            let pramin_written = Cell::new(false);
            let res = run_kepler_bar1_selftest(
                64u64 << 20,
                64 * 1024,
                |r| regs.borrow().get(&r).copied(),
                |r, v| {
                    if (NV_PRAMIN_BASE..NV_PRAMIN_BASE + 0x10_0000).contains(&r) {
                        pramin_written.set(true);
                    }
                    if r == NV_PBUS_BAR0_WINDOW && v != 0x0000_00aa {
                        // Simulate lost setup write: accept write but leave a different valid value.
                        if lose_restore {
                            regs.borrow_mut().insert(r, 0x0000_03e1);
                        }
                        return true;
                    }
                    if r == NV_PBUS_BAR0_WINDOW && v == 0x0000_00aa && lose_restore {
                        // Simulate lost restore write: accept write while leaving stale window.
                        return true;
                    }
                    regs.borrow_mut().insert(r, v);
                    true
                },
                |_| Some(0),
                |_, _| true,
            )
            .expect("selftest reports setup and restore status");

            assert!(res.setup_failed);
            assert!(!pramin_written.get());
            assert!(!res.passed());
            assert_eq!(res.restore_failed, lose_restore);
            if lose_restore {
                assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_03e1);
            } else {
                assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
            }
        }
    }

    #[test]
    fn selftest_skips_bar1_accesses_when_bind_readback_mismatches() {
        use core::cell::Cell;

        let regs = gk104_regs();
        let bar1_accessed = Cell::new(false);
        let res = run_kepler_bar1_selftest(
            64u64 << 20,
            64 * 1024,
            |r| regs.borrow().get(&r).copied(),
            |r, v| {
                if r == NV_PBUS_BAR1_BLOCK && v != 0x8000_0055 {
                    // Simulate lost bind write: accept write but keep stale BAR1_BLOCK.
                    return true;
                }
                if r == NV_UFLUSH_FB_FLUSH {
                    regs.borrow_mut().insert(r, 0);
                } else {
                    regs.borrow_mut().insert(r, v);
                }
                true
            },
            |_| {
                bar1_accessed.set(true);
                Some(0)
            },
            |_, _| {
                bar1_accessed.set(true);
                true
            },
        )
        .expect("selftest completes cleanup");

        assert!(res.bind_timed_out);
        assert!(!bar1_accessed.get());
        assert!(!res.passed());
        assert_eq!(regs.borrow()[&NV_PBUS_BAR1_BLOCK], 0x8000_0055);
        assert_eq!(regs.borrow()[&NV_PBUS_BAR0_WINDOW], 0x0000_00aa);
    }
}
