//! Shared MMU v2/v3 dynamic BAR1 hardware page-table manager (`580.178.04` parity).
//!
//! Used by both classic Volta (`LiveEngine` on 256 MiB BAR1 Quadro GV100 / TITAN V) and
//! non-ReBAR GSP-RM GPUs (`Ga10xGpu` on 256 MiB BAR1 TU106 / GA10x / AD10x / GH100 / GB20x).
//!
//! Hardware specifics (PRAMIN vs BAR1 WC page-table access, VRAM page allocator, and
//! per-chip BAR1 TLB invalidation) are supplied through [`DynBar1Io`], keeping a single
//! verified implementation of `PDE1 -> PDE0 -> PT64K/PT4K` updates (MMU v2 and MMU v3),
//! refcounted VA management, rollback, quarantine/retry, and teardown.

use crate::kernel_vec::KernelVec;
use nv_rs_abi::NvStatus;
use nv_rs_core::mmu::bar1_dynamic::{
    decode_dir_pde_for, dir_pde_for, dual_pde_words_for, huge_pde_words_for,
    is_empty_or_sparse_pde1_for, leaf_pte_for, Bar1Chunk, Bar1PageSize, Bar1PteOp,
    DynamicBar1Allocator, BAR1_PAGE_2M, BAR1_PAGE_4K, BAR1_PAGE_64K, BAR1_SPARSE_ENTRY,
};
use nv_rs_core::rmapi::memory::Extent;
use nv_rs_core::rmapi::slab::DynVec;
use nv_rs_core::rmapi::status;

/// Hardware I/O contract for [`DynamicBar1Hw`].
pub(crate) trait DynBar1Io {
    /// True when the GPU's MMIO/VRAM access path is live and safe to touch.
    fn hw_live(&self) -> bool;
    /// Reads one 64-bit page-table entry from VRAM at `phys`, failing closed on bus loss.
    fn read64_checked(&self, phys: u64) -> Result<u64, NvStatus>;
    /// Writes one 64-bit page-table entry to VRAM at `phys`.
    /// On error returns `(status, may_have_stored)`.
    fn write64_checked(&self, phys: u64, value: u64) -> Result<(), (NvStatus, bool)>;
    /// Allocates one 4 KiB-aligned 4 KiB VRAM page for a BAR1 directory or page table.
    fn alloc_pt_page(&mut self) -> Option<u64>;
    /// Returns a 4 KiB VRAM page allocated by [`Self::alloc_pt_page`] on unpublished setup
    /// rollback or clean teardown after hardware restore and BAR1 TLB invalidation.
    fn free_pt_page(&mut self, phys: u64);
    /// Flushes posted page-table writes and invalidates the BAR1 TLB for `pde3`.
    fn invalidate_bar1(&self, pde3: u64) -> Result<(), NvStatus>;
}

/// One 512 MiB `PDE1[dir_idx]` -> `PDE0` directory managed by dynamic BAR1.
#[derive(Clone, Copy)]
pub(crate) struct DynBar1Dir {
    pub(crate) dir_idx: u32,
    pub(crate) pde0_phys: u64,
    pub(crate) owned_pde0: bool,
    pub(crate) pde1_linked: bool,
}

/// Cached 64 KiB / 4 KiB page tables and active group masks for one 2 MiB `PDE0` slot.
#[derive(Clone, Copy)]
pub(crate) struct DynBar1Slot {
    pub(crate) slot_key: u32,
    pub(crate) pt64k_phys: u64,
    pub(crate) pt4k_phys: u64,
    pub(crate) big_groups: u32,
    pub(crate) small_groups: u32,
    pub(crate) huge_active: bool,
    pub(crate) touched: bool,
}

/// Runtime hardware state for MMU v2 dynamic BAR1 (`kbusInitBar1_GM107` /
/// `kbusMapFbAperture_GM107` / `kbusUnmapFbAperture_GM107`).
///
/// Valid all-zero so heap-zeroed containers such as `Ga10xGpu` need no separate constructor.
pub(crate) struct DynamicBar1Hw {
    pub(crate) pde3: u64,
    pub(crate) pde1: u64,
    pub(crate) v3: bool,
    pub(crate) alloc: DynamicBar1Allocator<crate::rmapi_node::kernel_alloc::KernelAlloc>,
    pub(crate) dirs: KernelVec<DynBar1Dir>,
    pub(crate) slots: KernelVec<DynBar1Slot>,
    pt64k_slab_pages: KernelVec<u64>,
    pt64k_slab_page: u64,
    pt64k_slab_next: u8,
    scratch_chunks: DynVec<Bar1Chunk, crate::rmapi_node::kernel_alloc::KernelAlloc>,
    scratch_ops: DynVec<Bar1PteOp, crate::rmapi_node::kernel_alloc::KernelAlloc>,
    scratch_unmap: DynVec<Bar1PteOp, crate::rmapi_node::kernel_alloc::KernelAlloc>,
    /// Persistent quarantine for unmap ops whose hardware re-sparsification or BAR1 TLB
    /// invalidation failed; retried until cleanup + invalidation succeed before freeing VA.
    pub(crate) pending_unmap_ops: KernelVec<Bar1PteOp>,
}

impl DynamicBar1Hw {
    pub(crate) const fn new() -> Self {
        Self {
            pde3: 0,
            pde1: 0,
            v3: false,
            alloc: DynamicBar1Allocator::new(),
            dirs: KernelVec::new(),
            slots: KernelVec::new(),
            pt64k_slab_pages: KernelVec::new(),
            pt64k_slab_page: 0,
            pt64k_slab_next: 16,
            scratch_chunks: DynVec::new(),
            scratch_ops: DynVec::new(),
            scratch_unmap: DynVec::new(),
            pending_unmap_ops: KernelVec::new(),
        }
    }

    /// Initializes the dynamic BAR1 allocator over `[va_start, align_down(aperture - 4 KiB, 64 KiB))`
    /// under an existing MMU v2 BAR1 root (`pde3`, `pde1`).
    #[inline(never)]
    pub(crate) fn init_range(
        &mut self,
        pde3: u64,
        pde1: u64,
        va_start: u64,
        aperture: u64,
        force_64k: bool,
    ) -> Result<(), NvStatus> {
        self.init_range_versioned(pde3, pde1, va_start, aperture, force_64k, false)
    }

    /// Initializes the dynamic BAR1 allocator over `[va_start, align_down(aperture - 4 KiB, 64 KiB))`
    /// under an existing MMU v2 (`v3 == false`) or MMU v3 (`v3 == true`) BAR1 root (`pde3`, `pde1`).
    #[inline(never)]
    pub(crate) fn init_range_versioned(
        &mut self,
        pde3: u64,
        pde1: u64,
        va_start: u64,
        aperture: u64,
        force_64k: bool,
        v3: bool,
    ) -> Result<(), NvStatus> {
        self.clear_and_free();
        if pde3 == 0 || pde1 == 0 {
            return Err(status::INVALID_STATE);
        }
        self.alloc.init_range(va_start, aperture, force_64k)?;
        self.pde3 = pde3;
        self.pde1 = pde1;
        self.v3 = v3;
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn clear_and_free(&mut self) {
        self.pde3 = 0;
        self.pde1 = 0;
        self.v3 = false;
        self.alloc.clear_and_free();
        self.dirs.clear_and_free();
        self.slots.clear_and_free();
        self.pt64k_slab_pages.clear_and_free();
        self.pt64k_slab_page = 0;
        self.pt64k_slab_next = 16;
        self.scratch_chunks.clear_and_free();
        self.scratch_ops.clear_and_free();
        self.scratch_unmap.clear_and_free();
        self.pending_unmap_ops.clear_and_free();
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.alloc.is_active() && self.pde3 != 0
    }

    #[inline]
    pub(crate) fn va_start(&self) -> u64 {
        self.alloc.va_start()
    }

    #[inline]
    pub(crate) fn va_end(&self) -> u64 {
        self.alloc.va_end()
    }

    /// True when any live or unretired-quarantined dynamic BAR1 hardware translation still
    /// references VRAM that must remain pinned against reallocation and scrubbing.
    #[inline]
    pub(crate) fn has_pinned_vram(&self) -> bool {
        self.alloc.active_span_count() != 0 || !self.pending_unmap_ops.is_empty()
    }

    /// Visits every VRAM physical range `(base, bytes)` currently referenced by a live or
    /// unretired-quarantined dynamic BAR1 hardware translation.
    pub(crate) fn visit_pinned_vram(&self, mut visit: impl FnMut(u64, u64) -> bool) -> bool {
        if !self.alloc.visit_active_vram_ranges(&mut visit) {
            return false;
        }
        for op in self.pending_unmap_ops.as_slice() {
            if op.mapped_bytes != 0 && !visit(op.vram_phys_aligned, op.mapped_bytes) {
                return false;
            }
        }
        true
    }

    pub(crate) fn stats(&self) -> Option<(u64, u64)> {
        if !self.is_active() {
            return None;
        }
        Some((
            self.alloc.avail_bytes(),
            self.alloc.max_contiguous_avail_bytes(),
        ))
    }

    #[inline(never)]
    pub(crate) fn ensure_dir(
        &mut self,
        io: &mut impl DynBar1Io,
        dir_idx: u32,
    ) -> Result<u64, NvStatus> {
        if dir_idx >= 512 {
            return Err(status::INVALID_ADDRESS);
        }
        let pde1_entry_addr = self.pde1 + u64::from(dir_idx) * 8;
        let cached = self
            .dirs
            .as_slice()
            .iter()
            .enumerate()
            .find(|(_, d)| d.dir_idx == dir_idx)
            .map(|(idx, d)| (idx, d.pde0_phys, d.pde1_linked));
        if let Some((idx, pde0_phys, pde1_linked)) = cached {
            if pde1_linked {
                return Ok(pde0_phys);
            }
            // Previous PDE1 link write failed with `may_have_stored`; establish/repair
            // the PDE1 link via a checked write before allowing leaf PTEs under this PDE0.
            io.write64_checked(pde1_entry_addr, dir_pde_for(pde0_phys, self.v3))
                .map_err(|(st, _)| st)?;
            self.dirs.as_mut_slice()[idx].pde1_linked = true;
            return Ok(pde0_phys);
        }
        let existing = io.read64_checked(pde1_entry_addr)?;
        if let Some(addr) = decode_dir_pde_for(existing, self.v3) {
            // Reuse a pre-allocated `PDE0` (`bar1_setup::Space::init` or `ga10x_mem::bar1_identity`).
            self.dirs
                .push(DynBar1Dir {
                    dir_idx,
                    pde0_phys: addr,
                    owned_pde0: false,
                    pde1_linked: true,
                })
                .ok_or(status::NO_MEMORY)?;
            return Ok(addr);
        }
        // Only allocate a new `PDE0` when `PDE1[dir_idx]` is empty/invalid or sparse.
        if !is_empty_or_sparse_pde1_for(existing, self.v3) {
            return Err(status::INVALID_STATE);
        }
        if !self.dirs.reserve_total(self.dirs.len().saturating_add(1)) {
            return Err(status::NO_MEMORY);
        }
        let pde0 = io.alloc_pt_page().ok_or(status::NO_MEMORY)?;
        for s in 0..256u64 {
            if let Err((st, _)) = io.write64_checked(pde0 + s * 16, BAR1_SPARSE_ENTRY) {
                io.free_pt_page(pde0);
                return Err(st);
            }
            if let Err((st, _)) = io.write64_checked(pde0 + s * 16 + 8, 0) {
                io.free_pt_page(pde0);
                return Err(st);
            }
        }
        // Record `owned_pde0 = true, pde1_linked = false` BEFORE writing `PDE1` so even a
        // torn write (`may_have_stored`) is restored to `SPARSE` on teardown/restore.
        let Some(dir_slot) = self.dirs.push(DynBar1Dir {
            dir_idx,
            pde0_phys: pde0,
            owned_pde0: true,
            pde1_linked: false,
        }) else {
            io.free_pt_page(pde0);
            return Err(status::NO_MEMORY);
        };
        if let Err((st, may_have_stored)) =
            io.write64_checked(pde1_entry_addr, dir_pde_for(pde0, self.v3))
        {
            if !may_have_stored {
                let _ = self.dirs.pop_owned();
                io.free_pt_page(pde0);
            }
            return Err(st);
        }
        self.dirs.as_mut_slice()[dir_slot].pde1_linked = true;
        Ok(pde0)
    }

    fn find_dir_pde0(&self, dir_idx: u32) -> Option<u64> {
        for d in self.dirs.as_slice() {
            if d.dir_idx == dir_idx {
                return Some(d.pde0_phys);
            }
        }
        None
    }

    fn find_slot(&self, slot_key: u32) -> Option<usize> {
        for (i, s) in self.slots.as_slice().iter().enumerate() {
            if s.slot_key == slot_key {
                return Some(i);
            }
        }
        None
    }

    #[inline(never)]
    fn ensure_slot(&mut self, slot_key: u32) -> Result<usize, NvStatus> {
        if let Some(idx) = self.find_slot(slot_key) {
            return Ok(idx);
        }
        self.slots
            .push(DynBar1Slot {
                slot_key,
                pt64k_phys: 0,
                pt4k_phys: 0,
                big_groups: 0,
                small_groups: 0,
                huge_active: false,
                touched: false,
            })
            .ok_or(status::NO_MEMORY)
    }

    #[inline(never)]
    fn ensure_pt64k(&mut self, io: &mut impl DynBar1Io, slot_idx: usize) -> Result<u64, NvStatus> {
        let existing = self.slots.as_slice()[slot_idx].pt64k_phys;
        if existing != 0 {
            return Ok(existing);
        }
        let small_groups = self.slots.as_slice()[slot_idx].small_groups;
        let saved_page = self.pt64k_slab_page;
        let saved_next = self.pt64k_slab_next;
        let allocated_new_page = saved_next >= 16 || saved_page == 0;
        let (slab_page, chunk_idx) = if allocated_new_page {
            if !self
                .pt64k_slab_pages
                .reserve_total(self.pt64k_slab_pages.len().saturating_add(1))
            {
                return Err(status::NO_MEMORY);
            }
            let page = io.alloc_pt_page().ok_or(status::NO_MEMORY)?;
            (page, 0u8)
        } else {
            (saved_page, saved_next)
        };
        let pt64k = slab_page + u64::from(chunk_idx) * 256;
        // Preserve fall-through (`0`, NOT `SPARSE`) for any 64 KiB group already mapped in `pt4k`.
        for g in 0..32u32 {
            let entry = if (small_groups >> g) & 1 != 0 {
                0
            } else {
                BAR1_SPARSE_ENTRY
            };
            if let Err((st, _)) = io.write64_checked(pt64k + u64::from(g) * 8, entry) {
                if allocated_new_page {
                    io.free_pt_page(slab_page);
                }
                return Err(st);
            }
        }
        if allocated_new_page {
            let _ = self.pt64k_slab_pages.push(slab_page);
        }
        self.pt64k_slab_page = slab_page;
        self.pt64k_slab_next = chunk_idx + 1;
        self.slots.as_mut_slice()[slot_idx].pt64k_phys = pt64k;
        Ok(pt64k)
    }

    #[inline(never)]
    fn ensure_pt4k(&mut self, io: &mut impl DynBar1Io, slot_idx: usize) -> Result<u64, NvStatus> {
        let existing = self.slots.as_slice()[slot_idx].pt4k_phys;
        if existing != 0 {
            return Ok(existing);
        }
        let pt4k = io.alloc_pt_page().ok_or(status::NO_MEMORY)?;
        for i in 0..512u64 {
            if let Err((st, _)) = io.write64_checked(pt4k + i * 8, BAR1_SPARSE_ENTRY) {
                io.free_pt_page(pt4k);
                return Err(st);
            }
        }
        self.slots.as_mut_slice()[slot_idx].pt4k_phys = pt4k;
        Ok(pt4k)
    }

    #[inline(never)]
    fn write_pde0(
        io: &impl DynBar1Io,
        pde0_phys: u64,
        slot_in_dir: u64,
        lo: u64,
        hi: u64,
    ) -> Result<(), NvStatus> {
        let addr = pde0_phys + slot_in_dir * 16;
        if lo == BAR1_SPARSE_ENTRY && hi == 0 {
            // Tearing down to SPARSE: write low half (`SPARSE = 8`) BEFORE clearing high half
            // so a `pt4k`-only slot never passes through a transient `(0, 0)` INVALID-PDE window.
            io.write64_checked(addr, lo).map_err(|(st, _)| st)?;
            io.write64_checked(addr + 8, hi).map_err(|(st, _)| st)
        } else {
            // Installing/updating: write high half (`pt4k`) before low half (`pt64k` / huge PTE).
            io.write64_checked(addr + 8, hi).map_err(|(st, _)| st)?;
            io.write64_checked(addr, lo).map_err(|(st, _)| st)
        }
    }

    #[inline(never)]
    fn install_op(&mut self, io: &mut impl DynBar1Io, op: Bar1PteOp) -> Result<(), NvStatus> {
        match op.page_size {
            Bar1PageSize::M2 => {
                let mut va = op.bar1_va;
                let mut phys = op.vram_phys_aligned;
                let end = op.bar1_va.saturating_add(op.mapped_bytes);
                while va < end {
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    let pde0_phys = self.ensure_dir(io, dir_idx)?;
                    let s_idx = self.ensure_slot(slot_key)?;
                    let slot = self.slots.as_slice()[s_idx];
                    if slot.big_groups != 0 || slot.small_groups != 0 || slot.huge_active {
                        return Err(status::INVALID_STATE);
                    }
                    // Mark `touched` before writing hardware so a torn write is always restored.
                    self.slots.as_mut_slice()[s_idx].touched = true;
                    let (lo, hi) = huge_pde_words_for(phys, op.read_only, self.v3);
                    Self::write_pde0(io, pde0_phys, slot_in_dir, lo, hi)?;
                    self.slots.as_mut_slice()[s_idx].huge_active = true;
                    va += BAR1_PAGE_2M;
                    phys += BAR1_PAGE_2M;
                }
            }
            Bar1PageSize::K64 => {
                let mut va = op.bar1_va;
                let mut phys = op.vram_phys_aligned;
                let end = op.bar1_va.saturating_add(op.mapped_bytes);
                while va < end {
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    let grp = ((va >> 16) & 0x1f) as u32;
                    let pde0_phys = self.ensure_dir(io, dir_idx)?;
                    let s_idx = self.ensure_slot(slot_key)?;
                    if self.slots.as_slice()[s_idx].huge_active {
                        return Err(status::INVALID_STATE);
                    }
                    let pt64k = self.ensure_pt64k(io, s_idx)?;
                    io.write64_checked(
                        pt64k + u64::from(grp) * 8,
                        leaf_pte_for(phys, op.read_only, self.v3),
                    )
                        .map_err(|(st, _)| st)?;
                    let (pt4k_opt, new_big) = {
                        let s = &mut self.slots.as_mut_slice()[s_idx];
                        s.big_groups |= 1u32 << grp;
                        s.touched = true;
                        ((s.small_groups != 0).then_some(s.pt4k_phys), s.big_groups)
                    };
                    let (lo, hi) =
                        dual_pde_words_for((new_big != 0).then_some(pt64k), pt4k_opt, self.v3);
                    Self::write_pde0(io, pde0_phys, slot_in_dir, lo, hi)?;
                    va += BAR1_PAGE_64K;
                    phys += BAR1_PAGE_64K;
                }
            }
            Bar1PageSize::K4 => {
                let pages = op.mapped_bytes.div_ceil(BAR1_PAGE_4K);
                if pages == 0 {
                    return Err(status::INVALID_ARGUMENT);
                }
                let num_groups = op.va_bytes >> 16;
                let mut grp_off = 0u64;
                while grp_off < num_groups {
                    let va = op.bar1_va + (grp_off << 16);
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    let grp = ((va >> 16) & 0x1f) as u32;
                    let pde0_phys = self.ensure_dir(io, dir_idx)?;
                    let s_idx = self.ensure_slot(slot_key)?;
                    if self.slots.as_slice()[s_idx].huge_active {
                        return Err(status::INVALID_STATE);
                    }
                    let pt4k = self.ensure_pt4k(io, s_idx)?;
                    // Match stock `bar1_setup::Space::map_small`: entries past the descriptor's
                    // last 4 KiB page repeat from its first page via modulo-page indexing.
                    for p in 0..16u64 {
                        let page = ((grp_off << 4) + p) % pages;
                        let pte = leaf_pte_for(
                            op.vram_phys_aligned + page * BAR1_PAGE_4K,
                            op.read_only,
                            self.v3,
                        );
                        io.write64_checked(pt4k + (u64::from(grp) * 16 + p) * 8, pte)
                            .map_err(|(st, _)| st)?;
                    }
                    let (pt64k_phys, pt64k_opt) = {
                        let s = &mut self.slots.as_mut_slice()[s_idx];
                        s.small_groups |= 1u32 << grp;
                        s.touched = true;
                        (s.pt64k_phys, (s.big_groups != 0).then_some(s.pt64k_phys))
                    };
                    let (lo, hi) = dual_pde_words_for(pt64k_opt, Some(pt4k), self.v3);
                    // Link `pt4k` into `PDE0.hi` BEFORE clearing `pt64k[grp]` to `0` (fall-through).
                    Self::write_pde0(io, pde0_phys, slot_in_dir, lo, hi)?;
                    if pt64k_phys != 0 {
                        io.write64_checked(pt64k_phys + u64::from(grp) * 8, 0)
                            .map_err(|(st, _)| st)?;
                    }
                    grp_off += 1;
                }
            }
        }
        Ok(())
    }

    /// Re-sparsifies hardware PTEs/PDE0 for `op`. Returns `true` ONLY when every write
    /// succeeded; any failed slot stays quarantined (bits retained) so its BAR1 VA cannot
    /// be recycled while live hardware PTEs might still reference old VRAM.
    #[inline(never)]
    fn unmap_op(&mut self, io: &impl DynBar1Io, op: Bar1PteOp) -> bool {
        let mut all_ok = true;
        match op.page_size {
            Bar1PageSize::M2 => {
                let mut va = op.bar1_va;
                let end = op.bar1_va.saturating_add(op.va_bytes);
                while va < end {
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    if let (Some(pde0_phys), Some(s_idx)) =
                        (self.find_dir_pde0(dir_idx), self.find_slot(slot_key))
                    {
                        let s = self.slots.as_slice()[s_idx];
                        if s.big_groups == 0 && s.small_groups == 0 {
                            if Self::write_pde0(io, pde0_phys, slot_in_dir, BAR1_SPARSE_ENTRY, 0)
                                .is_ok()
                            {
                                self.slots.as_mut_slice()[s_idx].huge_active = false;
                            } else {
                                all_ok = false;
                            }
                        }
                    }
                    va += BAR1_PAGE_2M;
                }
            }
            Bar1PageSize::K64 => {
                let mut va = op.bar1_va;
                let end = op.bar1_va.saturating_add(op.va_bytes);
                while va < end {
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    let grp = ((va >> 16) & 0x1f) as u32;
                    if let Some(s_idx) = self.find_slot(slot_key) {
                        let s = self.slots.as_slice()[s_idx];
                        if s.huge_active {
                            va += BAR1_PAGE_64K;
                            continue;
                        }
                        let next_big = s.big_groups & !(1u32 << grp);
                        let mut grp_ok = true;
                        if s.pt64k_phys != 0
                            && io
                                .write64_checked(
                                    s.pt64k_phys + u64::from(grp) * 8,
                                    BAR1_SPARSE_ENTRY,
                                )
                                .is_err()
                        {
                            grp_ok = false;
                        }
                        if let Some(pde0_phys) = self.find_dir_pde0(dir_idx) {
                            let (lo, hi) = if next_big == 0 && s.small_groups == 0 {
                                (BAR1_SPARSE_ENTRY, 0)
                            } else {
                                dual_pde_words_for(
                                    (next_big != 0).then_some(s.pt64k_phys),
                                    (s.small_groups != 0).then_some(s.pt4k_phys),
                                    self.v3,
                                )
                            };
                            if Self::write_pde0(io, pde0_phys, slot_in_dir, lo, hi).is_err() {
                                grp_ok = false;
                            }
                        }
                        if grp_ok {
                            self.slots.as_mut_slice()[s_idx].big_groups = next_big;
                        } else {
                            all_ok = false;
                        }
                    }
                    va += BAR1_PAGE_64K;
                }
            }
            Bar1PageSize::K4 => {
                let mut va = op.bar1_va;
                let end = op.bar1_va.saturating_add(op.va_bytes);
                while va < end {
                    let slot_key = (va >> 21) as u32;
                    let dir_idx = slot_key >> 8;
                    let slot_in_dir = u64::from(slot_key & 0xff);
                    let grp = ((va >> 16) & 0x1f) as u32;
                    if let Some(s_idx) = self.find_slot(slot_key) {
                        let s = self.slots.as_slice()[s_idx];
                        if s.huge_active {
                            va += BAR1_PAGE_64K;
                            continue;
                        }
                        let next_small = s.small_groups & !(1u32 << grp);
                        let mut grp_ok = true;
                        if s.pt4k_phys != 0 {
                            for p in 0..16u64 {
                                if io
                                    .write64_checked(
                                        s.pt4k_phys + (u64::from(grp) * 16 + p) * 8,
                                        BAR1_SPARSE_ENTRY,
                                    )
                                    .is_err()
                                {
                                    grp_ok = false;
                                }
                            }
                        }
                        if s.pt64k_phys != 0
                            && io
                                .write64_checked(
                                    s.pt64k_phys + u64::from(grp) * 8,
                                    BAR1_SPARSE_ENTRY,
                                )
                                .is_err()
                        {
                            grp_ok = false;
                        }
                        if let Some(pde0_phys) = self.find_dir_pde0(dir_idx) {
                            let (lo, hi) = if s.big_groups == 0 && next_small == 0 {
                                (BAR1_SPARSE_ENTRY, 0)
                            } else {
                                dual_pde_words_for(
                                    (s.big_groups != 0).then_some(s.pt64k_phys),
                                    (next_small != 0).then_some(s.pt4k_phys),
                                    self.v3,
                                )
                            };
                            if Self::write_pde0(io, pde0_phys, slot_in_dir, lo, hi).is_err() {
                                grp_ok = false;
                            }
                        }
                        if grp_ok {
                            self.slots.as_mut_slice()[s_idx].small_groups = next_small;
                        } else {
                            all_ok = false;
                        }
                    }
                    va += BAR1_PAGE_64K;
                }
            }
        }
        all_ok
    }

    #[inline(never)]
    fn drain_pending_unmaps_hw(&mut self, io: &impl DynBar1Io) {
        if self.pde3 == 0 || !io.hw_live() {
            return;
        }
        let pending_count = self.pending_unmap_ops.len();
        if pending_count == 0 {
            return;
        }
        let mut all_hw_ok = true;
        for i in 0..pending_count {
            let op = self.pending_unmap_ops.as_slice()[i];
            if !self.unmap_op(io, op) {
                all_hw_ok = false;
            }
        }
        if all_hw_ok && io.invalidate_bar1(self.pde3).is_ok() {
            self.alloc
                .finish_unmap_va(self.pending_unmap_ops.as_slice());
            self.pending_unmap_ops.clear();
        }
    }

    #[inline(never)]
    pub(crate) fn retry_pending_unmaps(&mut self, io: &impl DynBar1Io) {
        if !self.is_active() || !io.hw_live() {
            return;
        }
        self.drain_pending_unmaps_hw(io);
    }

    #[inline(never)]
    fn quarantine_scratch_unmap(&mut self) {
        for &op in self.scratch_unmap.as_slice() {
            let _ = self.pending_unmap_ops.push(op);
        }
    }

    #[inline(never)]
    fn rollback_va(&mut self, cookie: u64, out_extents: &mut KernelVec<Extent>) {
        // Allocation-free rollback for reservations that have not touched hardware PTEs.
        self.alloc.rollback_uninstalled(cookie);
        out_extents.clear();
    }

    #[inline(never)]
    fn rollback_hw(
        &mut self,
        io: &impl DynBar1Io,
        cookie: u64,
        undo_count: usize,
        out_extents: &mut KernelVec<Extent>,
    ) {
        let mut all_hw_ok = true;
        for j in 0..undo_count {
            let undo = self.scratch_ops.as_slice()[j];
            if !self.unmap_op(io, undo) {
                all_hw_ok = false;
            }
        }
        let inv_ok = io.invalidate_bar1(self.pde3).is_ok();
        let _ = self.alloc.begin_unmap(cookie, &mut self.scratch_unmap);
        if all_hw_ok && inv_ok {
            self.alloc.finish_unmap_va(self.scratch_unmap.as_slice());
        } else {
            self.quarantine_scratch_unmap();
        }
        out_extents.clear();
    }

    /// Maps one or more contiguous VRAM `(phys, len)` extents into dynamic BAR1 VA space,
    /// writing the resulting BAR1 aperture `Extent` chunks to `out_extents` and returning the
    /// immutable `bar1_cookie`.
    #[inline(never)]
    pub(crate) fn map(
        &mut self,
        io: &mut impl DynBar1Io,
        extents: &[(u64, u64)],
        read_only: bool,
        allow_discontig: bool,
        out_extents: &mut KernelVec<Extent>,
    ) -> Result<u64, NvStatus> {
        self.map_with_on_hw_failure(io, extents, read_only, allow_discontig, out_extents, |_| {})
    }

    /// Same as [`Self::map`], but invokes `on_hw_failure(io)` immediately before
    /// `rollback_hw` runs on an `install_op` or `invalidate_bar1` error so callers can
    /// snapshot live hardware registers before rollback overwrites `VF_MMU_INVALIDATE`.
    #[inline(never)]
    pub(crate) fn map_with_on_hw_failure<I: DynBar1Io>(
        &mut self,
        io: &mut I,
        extents: &[(u64, u64)],
        read_only: bool,
        allow_discontig: bool,
        out_extents: &mut KernelVec<Extent>,
        on_hw_failure: impl FnOnce(&I),
    ) -> Result<u64, NvStatus> {
        out_extents.clear();
        if !self.is_active() || !io.hw_live() {
            return Err(status::NOT_SUPPORTED);
        }
        self.retry_pending_unmaps(io);
        let cookie = self.alloc.reserve(
            extents,
            read_only,
            allow_discontig,
            &mut self.scratch_chunks,
            &mut self.scratch_ops,
        )?;
        let chunk_count = self.scratch_chunks.len();
        let quarantine_need = self
            .pending_unmap_ops
            .len()
            .saturating_add(self.alloc.active_span_count());
        // Pre-reserve unmap scratch and quarantine capacity upfront so hardware rollback or
        // later unmap quarantine can never OOM.
        if !self.scratch_unmap.reserve_total(chunk_count)
            || !self.pending_unmap_ops.reserve_total(quarantine_need)
        {
            self.rollback_va(cookie, out_extents);
            return Err(status::NO_MEMORY);
        }
        for i in 0..chunk_count {
            let c = self.scratch_chunks.as_slice()[i];
            let Some(last) = c.bar1_offset.checked_add(c.length.saturating_sub(1)) else {
                self.rollback_va(cookie, out_extents);
                return Err(status::INVALID_ADDRESS);
            };
            if out_extents
                .push(Extent {
                    base: c.bar1_offset,
                    last,
                })
                .is_none()
            {
                self.rollback_va(cookie, out_extents);
                return Err(status::NO_MEMORY);
            }
        }
        let op_count = self.scratch_ops.len();
        if op_count != 0 {
            for i in 0..op_count {
                let op = self.scratch_ops.as_slice()[i];
                if let Err(err) = self.install_op(io, op) {
                    on_hw_failure(io);
                    self.rollback_hw(io, cookie, i + 1, out_extents);
                    return Err(err);
                }
            }
            if let Err(err) = io.invalidate_bar1(self.pde3) {
                on_hw_failure(io);
                self.rollback_hw(io, cookie, op_count, out_extents);
                return Err(err);
            }
        }
        Ok(cookie)
    }

    /// Unmaps `cookie` from dynamic BAR1: decrements refcounts, re-sparsifies any spans whose
    /// refcount reached zero, flushes + invalidates BAR1 TLBs, and returns VA ranges only after
    /// both hardware re-sparsification and TLB invalidation succeed. Any failed unmap/invalidation
    /// — or an unmap arriving while hardware is offline — is retained in `pending_unmap_ops` and
    /// retried once hardware is accessible again.
    #[inline(never)]
    pub(crate) fn unmap(&mut self, io: &impl DynBar1Io, cookie: u64) {
        if !self.is_active() || cookie == 0 {
            return;
        }
        let hw_live = io.hw_live();
        if hw_live {
            self.retry_pending_unmaps(io);
        }
        let found = matches!(
            self.alloc.begin_unmap(cookie, &mut self.scratch_unmap),
            Ok(true)
        );
        if !found {
            return;
        }
        let unmap_count = self.scratch_unmap.len();
        if unmap_count == 0 {
            return;
        }
        if !hw_live {
            self.quarantine_scratch_unmap();
            return;
        }
        let mut all_hw_ok = true;
        for i in 0..unmap_count {
            let op = self.scratch_unmap.as_slice()[i];
            if !self.unmap_op(io, op) {
                all_hw_ok = false;
            }
        }
        if all_hw_ok && io.invalidate_bar1(self.pde3).is_ok() {
            self.alloc.finish_unmap_va(self.scratch_unmap.as_slice());
        } else {
            self.quarantine_scratch_unmap();
        }
    }

    #[inline(never)]
    fn restore_hw_tables(&mut self, io: &impl DynBar1Io) -> Result<(), NvStatus> {
        if io.hw_live() && self.pde3 != 0 && !self.pending_unmap_ops.is_empty() {
            self.drain_pending_unmaps_hw(io);
        }
        if self.alloc.active_span_count() != 0 {
            return Err(status::IN_USE);
        }
        if !self.pending_unmap_ops.is_empty() {
            return Err(status::INVALID_STATE);
        }
        let pde3 = self.pde3;
        let pde1 = self.pde1;
        let mut any = false;
        let mut first_err: Option<NvStatus> = None;
        if pde3 != 0 && pde1 != 0 {
            if !io.hw_live() {
                return Err(status::INVALID_STATE);
            }
            let slot_count = self.slots.len();
            for i in 0..slot_count {
                let s = self.slots.as_slice()[i];
                if !s.touched {
                    continue;
                }
                let dir_idx = s.slot_key >> 8;
                let slot_in_dir = u64::from(s.slot_key & 0xff);
                for d in self.dirs.as_slice() {
                    if d.dir_idx == dir_idx && !d.owned_pde0 {
                        if let Err(err) =
                            Self::write_pde0(io, d.pde0_phys, slot_in_dir, BAR1_SPARSE_ENTRY, 0)
                        {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                        any = true;
                        break;
                    }
                }
            }
            let dir_count = self.dirs.len();
            for i in 0..dir_count {
                let d = self.dirs.as_slice()[i];
                if d.owned_pde0 {
                    if let Err((err, _)) =
                        io.write64_checked(pde1 + u64::from(d.dir_idx) * 8, BAR1_SPARSE_ENTRY)
                    {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    any = true;
                }
            }
            if any {
                if let Err(err) = io.invalidate_bar1(pde3) {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Restores every `PDE0` slot / `PDE1` entry touched by dynamic BAR1 back to `SPARSE (8)`
    /// and clears host state once hardware restore + TLB invalidation succeed.
    ///
    /// Refuses while any caller still holds a live cookie or any quarantined unmap remains
    /// unretired (preserving GV100 retained-recovery retry semantics).
    #[inline(never)]
    pub(crate) fn restore(&mut self, io: &impl DynBar1Io) -> Result<(), NvStatus> {
        self.restore_hw_tables(io)?;
        self.clear_and_free();
        Ok(())
    }

    /// Frees every dynamic BAR1 `PT4K`, `PT64K` slab, and owned `PDE0` page tracked in `self`
    /// and clears host-side vectors.
    ///
    /// Private to ensure every caller first succeeds [`Self::restore_hw_tables`], guaranteeing
    /// all parent `PDE1`/`PDE0` links are replaced with `BAR1_SPARSE_ENTRY` and BAR1-TLB-invalidated
    /// before any tracked page returns to the VRAM pool.
    #[inline(never)]
    fn free_tracked_pt_pages_and_clear(&mut self, io: &mut impl DynBar1Io) {
        for s in self.slots.as_slice() {
            if s.pt4k_phys != 0 {
                io.free_pt_page(s.pt4k_phys);
            }
        }
        for &page in self.pt64k_slab_pages.as_slice() {
            if page != 0 {
                io.free_pt_page(page);
            }
        }
        for d in self.dirs.as_slice() {
            if d.owned_pde0 && d.pde0_phys != 0 {
                io.free_pt_page(d.pde0_phys);
            }
        }
        self.clear_and_free();
    }

    /// Disables dynamic BAR1 allocation (`is_active() == false`) while retaining tracked
    /// hardware page-table ownership (`pde3`, `pde1`, `dirs`, `slots`, `pt64k_slab_pages`,
    /// `pending_unmap_ops`) so a later [`Self::teardown_and_free`] can still retry unlinking
    /// parent `PDE1`/`PDE0` entries, invalidate the BAR1 TLB, and reclaim the pages once
    /// hardware allows.
    #[inline(never)]
    pub(crate) fn deactivate_retaining_pt_pages(&mut self) {
        self.alloc.clear_and_free();
    }

    /// Attempts hardware restore + BAR1 TLB invalidation; on success frees all tracked PT
    /// pages and clears host state, returning `true`. On failure retains tracked PT page
    /// addresses without freeing them so parent `PDE1`/`PDE0` links can be safely removed
    /// and reclaimed by a subsequent [`Self::teardown_and_free`].
    #[inline(never)]
    pub(crate) fn teardown_if_restored(&mut self, io: &mut impl DynBar1Io) -> bool {
        if self.pde3 == 0 {
            if self.dirs.is_empty()
                && self.slots.is_empty()
                && self.pt64k_slab_pages.is_empty()
                && self.pending_unmap_ops.is_empty()
            {
                self.clear_and_free();
                return true;
            }
            return false;
        }
        if self.restore_hw_tables(io).is_ok() {
            self.free_tracked_pt_pages_and_clear(io);
            true
        } else {
            false
        }
    }

    /// Tears down dynamic BAR1 at GPU unload or setup rollback: when `hw_live` is true and
    /// hardware restore + BAR1 TLB invalidation succeed, frees all dynamic BAR1 `PT4K`,
    /// `PT64K` slab, and owned `PDE0` pages back through `io.free_pt_page`; always releases
    /// host-side vectors.
    #[inline(never)]
    pub(crate) fn teardown_and_free(&mut self, io: &mut impl DynBar1Io, hw_live: bool) {
        if hw_live && self.teardown_if_restored(io) {
            return;
        }
        self.clear_and_free();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate alloc;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use nv_rs_core::mmu::bar1_dynamic::{huge_pde_words, leaf_pte};
    use nv_rs_core::mmu::bar2_setup::directory_pointer;

    struct CellMockBar1Io {
        live: bool,
        fail_writes: bool,
        fail_inv: bool,
        mem: core::cell::RefCell<BTreeMap<u64, u64>>,
        next_page: u64,
        allocated_pages: Vec<u64>,
        freed_pages: Vec<u64>,
        invalidations: core::cell::RefCell<Vec<u64>>,
    }

    impl CellMockBar1Io {
        fn new(pde1: u64, pde0: u64, static_slots: u64) -> Self {
            let mut mem = BTreeMap::new();
            // Link PDE1[0] -> pde0 (MMU v2 VID_MEM directory pointer)
            mem.insert(pde1, directory_pointer(pde0));
            // Populate [0..static_slots) with 1:1 2 MiB huge PTEs and [static_slots..256) with SPARSE
            for s in 0..256u64 {
                if s < static_slots {
                    let (lo, hi) = huge_pde_words(s << 21, false);
                    mem.insert(pde0 + s * 16, lo);
                    mem.insert(pde0 + s * 16 + 8, hi);
                } else {
                    mem.insert(pde0 + s * 16, BAR1_SPARSE_ENTRY);
                    mem.insert(pde0 + s * 16 + 8, 0);
                }
            }
            Self {
                live: true,
                fail_writes: false,
                fail_inv: false,
                mem: core::cell::RefCell::new(mem),
                next_page: 0x0500_0000,
                allocated_pages: Vec::new(),
                freed_pages: Vec::new(),
                invalidations: core::cell::RefCell::new(Vec::new()),
            }
        }

        fn rd(&self, addr: u64) -> u64 {
            self.mem.borrow().get(&addr).copied().unwrap_or(0)
        }
    }

    impl DynBar1Io for CellMockBar1Io {
        fn hw_live(&self) -> bool {
            self.live
        }

        fn read64_checked(&self, phys: u64) -> Result<u64, NvStatus> {
            if !self.live {
                return Err(status::INVALID_STATE);
            }
            Ok(self.rd(phys))
        }

        fn write64_checked(&self, phys: u64, value: u64) -> Result<(), (NvStatus, bool)> {
            if !self.live || self.fail_writes {
                return Err((status::INVALID_STATE, false));
            }
            self.mem.borrow_mut().insert(phys, value);
            Ok(())
        }

        fn alloc_pt_page(&mut self) -> Option<u64> {
            let p = self.next_page;
            self.next_page += 0x1000;
            self.allocated_pages.push(p);
            Some(p)
        }

        fn free_pt_page(&mut self, phys: u64) {
            self.freed_pages.push(phys);
        }

        fn invalidate_bar1(&self, pde3: u64) -> Result<(), NvStatus> {
            if !self.live || self.fail_inv {
                return Err(status::TIMEOUT);
            }
            self.invalidations.borrow_mut().push(pde3);
            Ok(())
        }
    }

    #[test]
    fn tu106_hybrid_dynamic_bar1_maps_high_vram_preserves_static_prefix_and_frees_pts() {
        const PDE3: u64 = 0x1_fc00_0000;
        const PDE1: u64 = 0x061f_c000;
        const PDE0: u64 = 0x061f_e000;
        const STATIC_END: u64 = 0x06a0_0000; // 106 MiB = 53 * 2 MiB static slots
        const APERTURE: u64 = 0x1000_0000; // 256 MiB PCI BAR1

        let mut io = CellMockBar1Io::new(PDE1, PDE0, STATIC_END >> 21);
        let mut hw = DynamicBar1Hw::new();
        hw.init_range(PDE3, PDE1, STATIC_END, APERTURE, true)
            .expect("init TU106 hybrid dynamic BAR1");
        assert!(hw.is_active());
        assert_eq!(hw.va_start(), STATIC_END);
        assert_eq!(hw.va_end(), 0x0fff_0000);

        let initial_avail = hw.stats().unwrap().0;
        assert_eq!(initial_avail, 0x0fff_0000 - STATIC_END);

        // 1. Map 256 KiB crossing the 256 MiB static boundary (`0x0ffe_0000..0x1002_0000`),
        //    plus 12 KiB unaligned at 7.5 GiB (`0x1_e000_1000..0x1_e000_4000`).
        let mut ext = KernelVec::new();
        let c_cross = hw
            .map(&mut io, &[(0x0ffe_0000, 0x4_0000)], false, false, &mut ext)
            .expect("map crossing 256 MiB");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.as_slice()[0].base, STATIC_END);
        assert_eq!(ext.as_slice()[0].last, STATIC_END + 0x4_0000 - 1);

        let c_small = hw
            .map(&mut io, &[(0x1_e000_1000, 0x3000)], true, false, &mut ext)
            .expect("map 4K at 7.5 GiB");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.as_slice()[0].base, STATIC_END + 0x4_0000);
        assert_eq!(ext.as_slice()[0].last, STATIC_END + 0x4_0000 + 0x3000 - 1);

        // Static prefix PDE0 slots [0..53) must remain untouched 1:1 huge PTEs.
        for s in 0..(STATIC_END >> 21) {
            let (want_lo, want_hi) = huge_pde_words(s << 21, false);
            assert_eq!(io.rd(PDE0 + s * 16), want_lo);
            assert_eq!(io.rd(PDE0 + s * 16 + 8), want_hi);
        }

        // PDE0 slot 53 holds dual PDE pointing to both pt64k (groups 0..4) and pt4k (group 4).
        let slot53 = hw.slots.as_slice()[0];
        assert_eq!(slot53.slot_key, 53);
        assert_ne!(slot53.pt64k_phys, 0);
        assert_ne!(slot53.pt4k_phys, 0);
        assert_eq!(io.rd(slot53.pt64k_phys), leaf_pte(0x0ffe_0000, false));
        assert_eq!(io.rd(slot53.pt64k_phys + 24), leaf_pte(0x1001_0000, false));
        // Group 4 fell through from pt64k (0) to pt4k (read-only 4 KiB modulo-3 pages).
        assert_eq!(io.rd(slot53.pt64k_phys + 32), 0);
        assert_eq!(
            io.rd(slot53.pt4k_phys + 4 * 16 * 8),
            leaf_pte(0x1_e000_1000, true)
        );
        assert_eq!(
            io.rd(slot53.pt4k_phys + (4 * 16 + 3) * 8),
            leaf_pte(0x1_e000_1000, true)
        );
        assert!(hw.has_pinned_vram());
        assert_eq!(io.invalidations.borrow().as_slice(), &[PDE3, PDE3]);

        // 2. Simulate bus failure during unmap -> quarantined, pinned VRAM stays protected,
        //    then retry recovers VA and re-sparsifies PDE0[53].
        io.fail_inv = true;
        hw.unmap(&io, c_small);
        assert!(hw.has_pinned_vram());
        assert_eq!(hw.pending_unmap_ops.len(), 1);

        io.fail_inv = false;
        hw.unmap(&io, c_cross);
        assert!(!hw.has_pinned_vram());
        assert!(hw.pending_unmap_ops.is_empty());
        assert_eq!(hw.stats().unwrap().0, initial_avail);
        assert_eq!(io.rd(PDE0 + 53 * 16), BAR1_SPARSE_ENTRY);
        assert_eq!(io.rd(PDE0 + 53 * 16 + 8), 0);

        // 3. Clean teardown frees every allocated pt64k slab page and pt4k page back to IO.
        let mut want_freed = io.allocated_pages.clone();
        want_freed.sort();
        hw.teardown_and_free(&mut io, true);
        assert!(!hw.is_active());
        let mut got_freed = io.freed_pages.clone();
        got_freed.sort();
        assert_eq!(got_freed, want_freed);
        ext.clear_and_free();
    }

    #[test]
    fn small_bar1_below_client_heap_maps_client_pages_above_the_static_prefix() {
        const PDE3: u64 = 0x1_fc00_0000;
        const PDE1: u64 = 0x061f_c000;
        const PDE0: u64 = 0x061f_e000;
        const STATIC_END: u64 = 2 << 20; // minimum static prefix only
        const APERTURE: u64 = 64 << 20; // CMP 50HX 64 MiB PCI BAR1

        let mut io = CellMockBar1Io::new(PDE1, PDE0, STATIC_END >> 21);
        let mut hw = DynamicBar1Hw::new();
        hw.init_range(PDE3, PDE1, STATIC_END, APERTURE, true)
            .expect("init small-BAR1 dynamic BAR1");
        assert!(hw.is_active());
        assert_eq!(hw.va_start(), STATIC_END);
        assert_eq!(hw.va_end(), 0x03ff_0000);

        // First client page of the CMP 50HX heap (0x4a6_0000, above the 64 MiB BAR1): mapped
        // into dynamic VA space directly above the static prefix.
        let mut ext = KernelVec::new();
        let c = hw
            .map(&mut io, &[(0x4a6_0000, BAR1_PAGE_64K)], false, false, &mut ext)
            .expect("map client page below BAR1");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.as_slice()[0].base, STATIC_END);
        assert_eq!(ext.as_slice()[0].last, STATIC_END + BAR1_PAGE_64K - 1);

        // Slot 0 (the single static 2 MiB PD0 entry) stays untouched 1:1; slot 1 holds PT64K.
        let (want_lo, want_hi) = huge_pde_words(0, false);
        assert_eq!(io.rd(PDE0), want_lo);
        assert_eq!(io.rd(PDE0 + 8), want_hi);
        let slot1 = hw.slots.as_slice()[0];
        assert_eq!(slot1.slot_key, 1);
        assert_ne!(slot1.pt64k_phys, 0);
        assert_eq!(io.rd(slot1.pt64k_phys), leaf_pte(0x4a6_0000, false));
        assert!(hw.has_pinned_vram());

        hw.unmap(&io, c);
        assert!(!hw.has_pinned_vram());
        assert_eq!(io.rd(PDE0 + 16), BAR1_SPARSE_ENTRY);
        assert_eq!(io.rd(PDE0 + 24), 0);
        let mut want_freed = io.allocated_pages.clone();
        want_freed.sort();
        hw.teardown_and_free(&mut io, true);
        let mut got_freed = io.freed_pages.clone();
        got_freed.sort();
        assert_eq!(got_freed, want_freed);
        ext.clear_and_free();
    }

    #[test]
    fn teardown_if_restored_retains_owned_pde0_until_parent_links_removed() {
        const PDE3: u64 = 0x0100_0000;
        const PDE1: u64 = 0x0100_2000;
        const PDE0: u64 = 0x0100_4000;
        // Start dynamic arena at 512 MiB (dir_idx = 1) where PD1[1] is sparse so mapping
        // allocates both an owned PDE0 page linked from PD1[1] and a PT64K slab page.
        const DYN_START: u64 = 512 << 20;
        const DYN_END: u64 = 768 << 20;

        let mut io = CellMockBar1Io::new(PDE1, PDE0, 53);
        io.mem.borrow_mut().insert(PDE1 + 8, BAR1_SPARSE_ENTRY);
        let mut hw = DynamicBar1Hw::new();
        hw.init_range(PDE3, PDE1, DYN_START, DYN_END, true)
            .expect("init_range");

        let mut ext = KernelVec::new();
        let c = hw
            .map(
                &mut io,
                &[(0x1000_0000, BAR1_PAGE_64K)],
                false,
                false,
                &mut ext,
            )
            .expect("map");
        assert!(io.allocated_pages.len() >= 2);
        assert_ne!(io.rd(PDE1 + 8), BAR1_SPARSE_ENTRY);

        // Unmap fails invalidation -> pending_unmap_ops stays non-empty, so teardown_if_restored
        // returns false before unlinking PD1[1] and MUST NOT free owned PDE0 or PT64K pages.
        io.fail_inv = true;
        hw.unmap(&io, c);
        assert!(hw.has_pinned_vram());
        assert!(!hw.teardown_if_restored(&mut io));
        assert!(io.freed_pages.is_empty());
        assert_ne!(io.rd(PDE1 + 8), BAR1_SPARSE_ENTRY);

        // Deactivate allocator while retaining PT ownership: runtime sees dynamic BAR1 inactive
        // and retry_pending_unmaps is a no-op (never disturbs restored static PD0 entries).
        hw.deactivate_retaining_pt_pages();
        assert!(!hw.is_active());
        assert!(hw.has_pinned_vram());
        io.fail_inv = false;
        hw.retry_pending_unmaps(&io);
        assert!(hw.has_pinned_vram());
        assert!(io.freed_pages.is_empty());

        // Later GPU teardown retries pending unmaps, replaces PD1[1] with BAR1_SPARSE_ENTRY,
        // invalidates BAR1 TLB, and frees every retained owned PDE0 + PT64K page.
        hw.teardown_and_free(&mut io, true);
        assert!(!hw.is_active());
        assert!(!hw.has_pinned_vram());
        assert_eq!(io.rd(PDE1 + 8), BAR1_SPARSE_ENTRY);
        let mut want = io.allocated_pages.clone();
        want.sort();
        let mut got = io.freed_pages.clone();
        got.sort();
        assert_eq!(got, want);
        ext.clear_and_free();
    }

    struct SnapshotMockBar1Io {
        inner: CellMockBar1Io,
        fail_first_inv: bool,
        fail_first_write: bool,
        write_calls: core::cell::Cell<u32>,
        inv_calls: core::cell::Cell<u32>,
        inv_reg: core::cell::Cell<u32>,
        events: core::cell::RefCell<Vec<&'static str>>,
    }

    impl SnapshotMockBar1Io {
        fn new(pde1: u64, pde0: u64, static_slots: u64) -> Self {
            Self {
                inner: CellMockBar1Io::new(pde1, pde0, static_slots),
                fail_first_inv: false,
                fail_first_write: false,
                write_calls: core::cell::Cell::new(0),
                inv_calls: core::cell::Cell::new(0),
                inv_reg: core::cell::Cell::new(0),
                events: core::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl DynBar1Io for SnapshotMockBar1Io {
        fn hw_live(&self) -> bool {
            self.inner.hw_live()
        }

        fn read64_checked(&self, phys: u64) -> Result<u64, NvStatus> {
            self.inner.read64_checked(phys)
        }

        fn write64_checked(&self, phys: u64, value: u64) -> Result<(), (NvStatus, bool)> {
            let n = self.write_calls.get();
            self.write_calls.set(n + 1);
            if self.fail_first_write && n == 0 {
                self.inv_reg.set(0xDEAD_0002);
                self.events.borrow_mut().push("write_err");
                return Err((status::INVALID_STATE, false));
            }
            self.inner.write64_checked(phys, value)
        }

        fn alloc_pt_page(&mut self) -> Option<u64> {
            self.inner.alloc_pt_page()
        }

        fn free_pt_page(&mut self, phys: u64) {
            self.inner.free_pt_page(phys);
        }

        fn invalidate_bar1(&self, pde3: u64) -> Result<(), NvStatus> {
            let n = self.inv_calls.get();
            self.inv_calls.set(n + 1);
            if self.fail_first_inv && n == 0 {
                self.inv_reg.set(0xDEAD_0001);
                self.events.borrow_mut().push("inv_err");
                return Err(status::TIMEOUT);
            }
            self.inv_reg.set(0);
            self.events.borrow_mut().push("inv_ok");
            self.inner.invalidate_bar1(pde3)
        }
    }

    #[test]
    fn map_with_on_hw_failure_runs_before_rollback_on_invalidate_error() {
        const PDE3: u64 = 0x1_fc00_0000;
        const PDE1: u64 = 0x061f_c000;
        const PDE0: u64 = 0x061f_e000;
        const STATIC_END: u64 = 2 << 20;
        const APERTURE: u64 = 64 << 20;
        const PROBE_PHYS: u64 = 0x4a6_0000;

        let mut io = SnapshotMockBar1Io::new(PDE1, PDE0, STATIC_END >> 21);
        io.fail_first_inv = true;
        let mut hw = DynamicBar1Hw::new();
        hw.init_range(PDE3, PDE1, STATIC_END, APERTURE, true)
            .expect("init_range");

        let mut ext = KernelVec::new();
        let mut seen_inv = None;
        let mut seen_pte = None;
        let res = hw.map_with_on_hw_failure(
            &mut io,
            &[(PROBE_PHYS, BAR1_PAGE_64K)],
            false,
            false,
            &mut ext,
            |io| {
                io.events.borrow_mut().push("on_hw_failure");
                seen_inv = Some(io.inv_reg.get());
                seen_pte = io.inner.allocated_pages.iter().find_map(|&p| {
                    let v = io.inner.rd(p);
                    (v == leaf_pte(PROBE_PHYS, false)).then_some(v)
                });
            },
        );
        assert_eq!(res, Err(status::TIMEOUT));
        assert_eq!(seen_inv, Some(0xDEAD_0001));
        assert_eq!(seen_pte, Some(leaf_pte(PROBE_PHYS, false)));
        assert_eq!(*io.events.borrow(), ["inv_err", "on_hw_failure", "inv_ok"]);
        assert_eq!(io.inv_reg.get(), 0);
        assert_eq!(io.inner.rd(PDE0 + 16), BAR1_SPARSE_ENTRY);
        assert!(!hw.has_pinned_vram());
        hw.teardown_and_free(&mut io, true);
        ext.clear_and_free();
    }

    #[test]
    fn map_with_on_hw_failure_runs_before_rollback_on_install_error_and_skips_on_success() {
        const PDE3: u64 = 0x1_fc00_0000;
        const PDE1: u64 = 0x061f_c000;
        const PDE0: u64 = 0x061f_e000;
        const STATIC_END: u64 = 2 << 20;
        const APERTURE: u64 = 64 << 20;
        const PROBE_PHYS: u64 = 0x4a6_0000;

        let mut io = SnapshotMockBar1Io::new(PDE1, PDE0, STATIC_END >> 21);
        io.fail_first_write = true;
        let mut hw = DynamicBar1Hw::new();
        hw.init_range(PDE3, PDE1, STATIC_END, APERTURE, true)
            .expect("init_range");

        let mut ext = KernelVec::new();
        let mut seen_inv = None;
        let res = hw.map_with_on_hw_failure(
            &mut io,
            &[(PROBE_PHYS, BAR1_PAGE_64K)],
            false,
            false,
            &mut ext,
            |io| {
                io.events.borrow_mut().push("on_hw_failure");
                seen_inv = Some(io.inv_reg.get());
            },
        );
        assert_eq!(res, Err(status::INVALID_STATE));
        assert_eq!(seen_inv, Some(0xDEAD_0002));
        assert_eq!(
            *io.events.borrow(),
            ["write_err", "on_hw_failure", "inv_ok"]
        );
        assert_eq!(io.inv_reg.get(), 0);
        assert!(!hw.has_pinned_vram());

        io.events.borrow_mut().clear();
        let cookie = hw
            .map_with_on_hw_failure(
                &mut io,
                &[(PROBE_PHYS, BAR1_PAGE_64K)],
                false,
                false,
                &mut ext,
                |_| panic!("success must not invoke on_hw_failure"),
            )
            .expect("map succeeds once writes recover");
        assert_eq!(*io.events.borrow(), ["inv_ok"]);
        hw.unmap(&io, cookie);
        hw.teardown_and_free(&mut io, true);
        ext.clear_and_free();
    }

    #[test]
    fn gb205_mmu_v3_hybrid_dynamic_bar1_maps_high_vram_preserves_doorbell_and_tears_down() {
        use nv_rs_core::uvm::mmu_v3;

        const PDE4: u64 = 0x2_ed38_5000;
        const PDE1: u64 = 0x2_e71f_d000;
        const PDE0: u64 = 0x2_e71f_c000;
        const DOORBELL_PT: u64 = 0x2_e71f_b000;
        const STATIC_END: u64 = 0x06a0_0000; // 106 MiB = 53 * 2 MiB static slots
        const VRAM_USABLE: u64 = 0x0fe0_0000; // 254 MiB (below 2 MiB v3 doorbell at 0x0fe0_0000)
        const DOORBELL_SLOT: u64 = VRAM_USABLE >> 21; // slot 127

        let mut mem = BTreeMap::new();
        mem.insert(PDE1, mmu_v3::make_single_pde(Some((PDE0, true)), false));
        for s in 0..127u64 {
            if s < (STATIC_END >> 21) {
                let (lo, hi) = huge_pde_words_for(s << 21, false, true);
                mem.insert(PDE0 + s * 16, lo);
                mem.insert(PDE0 + s * 16 + 8, hi);
            } else {
                mem.insert(PDE0 + s * 16, BAR1_SPARSE_ENTRY);
                mem.insert(PDE0 + s * 16 + 8, 0);
            }
        }
        let [db_lo, db_hi] = mmu_v3::make_dual_pde(None, Some((DOORBELL_PT, true)), false);
        mem.insert(PDE0 + DOORBELL_SLOT * 16, db_lo);
        mem.insert(PDE0 + DOORBELL_SLOT * 16 + 8, db_hi);

        let mut io = CellMockBar1Io {
            mem: RefCell::new(mem),
            next_page: 0x2_e710_0000,
            allocated_pages: Vec::new(),
            freed_pages: Vec::new(),
            invalidations: RefCell::new(Vec::new()),
            live: true,
            fail_writes: false,
            fail_inv: false,
        };
        let mut hw = DynamicBar1Hw::new();
        hw.init_range_versioned(PDE4, PDE1, STATIC_END, VRAM_USABLE, true, true)
            .expect("v3 init_range_versioned");
        assert!(hw.v3);
        assert_eq!(hw.va_start(), STATIC_END);
        assert_eq!(hw.va_end(), 0x0fdf_0000);

        let mut ext = KernelVec::new();
        // 1. 256 KiB high-VRAM mapping above 256 MiB -> 4x 64 KiB MMU v3 PTEs in slot 53.
        let c_big = hw
            .map(&mut io, &[(0x2_4000_0000, 0x4_0000)], false, false, &mut ext)
            .expect("v3 64K high-VRAM map");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.as_slice()[0].base, STATIC_END);
        assert_eq!(ext.as_slice()[0].last, STATIC_END + 0x4_0000 - 1);

        // 2. 4 KiB read-only mapping in the same 2 MiB slot 53 -> 4K + 64K coexistence.
        let c_small = hw
            .map(&mut io, &[(0x2_e000_1000, 0x1000)], true, false, &mut ext)
            .expect("v3 4K read-only map");
        assert_eq!(ext.len(), 1);
        assert_eq!(ext.as_slice()[0].base, STATIC_END + 0x4_0000);

        let slot53 = hw.slots.as_slice()[0];
        assert_eq!(slot53.slot_key, 53);
        assert_ne!(slot53.pt64k_phys, 0);
        assert_ne!(slot53.pt4k_phys, 0);

        // Verify MMU v3 dual PDE0 encoding (big 64K + small 4K both VID_MEM, ATS not allowed).
        let [want_lo, want_hi] = mmu_v3::make_dual_pde(
            Some((slot53.pt64k_phys, true)),
            Some((slot53.pt4k_phys, true)),
            false,
        );
        assert_eq!(io.rd(PDE0 + 53 * 16), want_lo);
        assert_eq!(io.rd(PDE0 + 53 * 16 + 8), want_hi);

        // Verify 64K leaf PTEs, 4K fall-through (0) at pt64k[4], and 4K RO leaf PTEs.
        assert_eq!(
            io.rd(slot53.pt64k_phys),
            mmu_v3::make_rm_pte(0x2_4000_0000, false, 0, false, false)
        );
        assert_eq!(
            io.rd(slot53.pt64k_phys + 24),
            mmu_v3::make_rm_pte(0x2_4003_0000, false, 0, false, false)
        );
        assert_eq!(io.rd(slot53.pt64k_phys + 32), 0);
        assert_eq!(
            io.rd(slot53.pt4k_phys + 4 * 16 * 8),
            mmu_v3::make_rm_pte(0x2_e000_1000, false, 0, false, true)
        );

        // Static prefix [0, 53) and v3 doorbell slot 127 are completely untouched.
        for s in 0..53u64 {
            let (lo, hi) = huge_pde_words_for(s << 21, false, true);
            assert_eq!(io.rd(PDE0 + s * 16), lo);
            assert_eq!(io.rd(PDE0 + s * 16 + 8), hi);
        }
        assert_eq!(io.rd(PDE0 + DOORBELL_SLOT * 16), db_lo);
        assert_eq!(io.rd(PDE0 + DOORBELL_SLOT * 16 + 8), db_hi);

        // Unmap both and verify slot 53 returns to stock v3 sparse dual PDE (0x8, 0).
        hw.unmap(&io, c_big);
        hw.unmap(&io, c_small);
        assert_eq!(io.rd(PDE0 + 53 * 16), BAR1_SPARSE_ENTRY);
        assert_eq!(io.rd(PDE0 + 53 * 16 + 8), 0);
        assert_eq!(io.rd(PDE0 + DOORBELL_SLOT * 16), db_lo);
        assert_eq!(io.rd(PDE0 + DOORBELL_SLOT * 16 + 8), db_hi);

        hw.teardown_and_free(&mut io, true);
        assert_eq!(io.allocated_pages.len(), io.freed_pages.len());
        assert_eq!(io.rd(PDE1), mmu_v3::make_single_pde(Some((PDE0, true)), false));
        ext.clear_and_free();
    }

    #[test]
    fn teardown_if_restored_returns_true_when_uninitialized_without_hw_state() {
        let mut io = CellMockBar1Io::new(0x1000, 0x2000, 1);
        let mut hw = DynamicBar1Hw::new();
        assert!(hw.teardown_if_restored(&mut io));
        assert!(io.invalidations.borrow().is_empty());
    }
}
