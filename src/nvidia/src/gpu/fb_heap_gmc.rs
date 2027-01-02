//! The heap the 615.71.09 CPU-RM reports for a TU10x/TU11x or AD10x GPU run by GSP-RM (Linux, PMA): `NV2080_CTRL_FB_INFO_INDEX_
//! HEAP_SIZE` is `pmaGetTotalMemory` (mem_mgr_gm107.c `_fbGetFbInfos`), the sum of the PMA regions, and CUDA reports
//! that sum as the device's total memory.
//!
//! How the CPU-RM gets there from GSP-RM's region table (static info `fbRegionInfoParams`):
//! * `memmgrInitBaseFbRegions_FWCLIENT` (mem_mgr_gsp_client.c) copies the regions; one with `reserved != 0` is a
//!   reserved region as a whole (`bRsvdRegion`), the others make up `fbUsableMemSize`;
//! * `memmgrCalcReservedFbSpace` (mem_mgr.c) sizes the CPU-RM reserved heap with `memmgrCalcReservedFbSpaceHal_GM107`
//!   ([`reserved_heap`]) and books it on the fastest non-reserved, non-protected region large enough to hold it
//!   (`bPreferSlowRegion` is false on Linux, so the slow part joins the fast one);
//! * `memmgrRegionSetupCommon` (mem_mgr_regions.c) splits that block off the top of the region as an internal-heap
//!   region;
//! * `memmgrPmaRegisterRegions` (mem_mgr.c) registers every region that is neither reserved nor internal.
//!
//! [`reserved_heap`] holds the parts of `memmgrCalcReservedFbSpaceHal_GM107` that apply to a GSP client on Linux:
//! the circular buffer (1 MiB, fast), USERD (2 MiB, `memmgrGetUserdReservedFbSpace_GM107`), runlist entries
//! (4096 * 8 * 7 * 2, `_GM107`), small and big page PTEs for the whole usable FB (`!RMCFG_FEATURE_PLATFORM_GSP`;
//! 4 KiB pages, 64 KiB big pages: `kgmmuGetMaxBigPageSize_GM107` returns 128 KiB only with per-VA-space big pages,
//! which kern_gmmu.c `_kgmmuInitRegistryOverrides` leaves off without `RmDisableBigPagePerAddressSpace`, so it returns
//! `defaultBigPageSize`, 64 KiB on AD10x in g_kern_gmmu_nvoc.c), the maximum context size (`memmgrGetMaxContextSize_
//! AD102` -> `_GA100` -> `_TU102`, on Turing `_TU102` itself: 32 MiB with PMA plus 7 MiB for CeUtils; the GA100
//! 100 MiB applies to GSP-RM only; Turing adds [`TURING_CONTEXT_RESERVE`], GB20x [`GB20X_CLIENT_CONTEXT_RESERVE`]),
//! 1 MiB for UVM (`memmgrCalcReservedFbSpaceForUVM_GM107`), and the MMU fault buffers (0: both are in system memory
//! without confidential compute, `kgmmuFaultBufferGetAddressSpace`); no registry increase, no attribute buffer
//! (`memmgrGetGrHeapReservationSize_b2b553`), no fault method buffers (GSP-RM's). The sum is rounded up to 64 KiB.
//!
//! [`reserved_heap`] also takes the user register access map (`pGpu->userRegisterAccessMapSize`, what GSP-RM answers
//! to `NV2080_CTRL_CMD_INTERNAL_GPU_GET_USER_REGISTER_ACCESS_MAP`; 512 KiB on the RTX 4090 [O]).
//!
//! [`cpu_rm_reserved`] is the CPU-RM reserved memory (`memmgrPreInitReservedMemory_GM107`, sized for a GSP client):
//! display instance memory (0x10000 with a KernelDisplay), the BAR1 and BAR2 instance blocks
//! (`GF100_BUS_INSTANCEBLOCK_SIZE` each) and the BAR2 page directories and tables (`memmgrReserveBar2BackingStore`)
//! for the CPU-visible BAR2 aperture alone (`kbusSetBarsApertureSize_GM107`: `BUS_BAR2_APERTURE_MB`, 32 MiB without
//! `RMBar2ApertureSizeMB`; a FWCLIENT has no CPU-invisible part, `kbusGetVaLimitForBar2_FWCLIENT`), rounded up to
//! 64 KiB by `memmgrInitReservedMemory_GM107`. That function places it at the top of the last non-reserved,
//! non-protected region (`memmgrGetLastUsableFbRegion`; `bReservedMemAtBottom` is never set), 64 KiB aligned
//! downwards, as a region of its own (`CPU_RM_RESERVED`), and takes it off `fbUsableMemSize` before
//! `memmgrCalcReservedFbSpace` runs (`memmgrStateInitLocked_IMPL`). On the RTX 4090 it is 0x30000, as stock's
//! reservation table shows (`tools/probe_fb_stats.py`, `NV2080_CTRL_CMD_FB_STATS_GET`, `cpu.reserved` 196608) [O].
//!
//! The start of GSP-RM's usable region depends on what the CPU-RM sends GSP-RM: the UEFI console size
//! (`rm_get_uefi_console_size`, NVGMC_SI_CONSOLE_MEM_SIZE; 0x300000 for the RTX 4090's efifb console [O]) and
//! `NVGMC_SI_PLATFORM_FLAGS_RESERVE_ZERO_FB_ADDR_AS_REGION` (the AD10x HAL default); GSP-RM's usable region then
//! starts 0x3c0000 higher (stock 0x65a0000): under nvidia_rs the console size alone moved it to 0x64e0000, the flag
//! the last 0xc0000 [HW]. This shrinks `usable`.
//!
//! With these the stock parts are reproduced exactly: PTEs 0x3256000 for stock's usable size, circular buffer,
//! USERD, runlists, contexts, access map and UVM sum to 0x5e50000 after rounding, the stock reserved heap [O].

use crate::gpu::gsp_gmc::FbRegion;

const MIB: u64 = 1 << 20;
/// `memmgrGetMaxContextSize_GB202` adds 50 MiB on the default GSP client.
pub const GB20X_CLIENT_CONTEXT_RESERVE: u64 = 50 * MIB;
/// `memmgrGetMaxContextSize_GV100` (the base of `_TU102`) adds 120 MiB when GR context buffers cannot come from PMA
/// (`!ctxBufPoolIsSupported`): `PDB_PROP_GPU_MOVE_CTX_BUFFERS_TO_PMA` is `gpuIsCtxBufAllocInPmaSupported_HAL`, which
/// only GA100 and later implement, so on every Turing. Stock 620.73.04 on the RTX 2080 reserves 159 MiB of contexts
/// [O].
pub const TURING_CONTEXT_RESERVE: u64 = 120 * MIB;
const PAGE_64K: u64 = 0x1_0000;
/// `kgmmuGetMaxBigPageSize_GM107` -> `defaultBigPageSize` (AD10x, per-VA-space big pages off).
const BIG_PAGE: u64 = 0x1_0000;

const fn round_up(x: u64, a: u64) -> u64 {
    x.div_ceil(a) * a
}

/// The parts of the CPU-RM's reserved heap, as `memmgrCalcReservedFbSpaceHal_GM107` adds them up for a TU10x/TU11x or
/// AD10x GSP client on Linux. Its fault buffers and fault method buffers are 0 there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeapParts {
    /// circular buffer & fudge, the only fast part
    circular: u64,
    /// small and big page PTEs for the whole usable FB
    page_pte: u64,
    userd: u64,
    runlist: u64,
    context: u64,
    /// `memmgrCalcReservedFbSpaceForUVM_GM107`; stock logs no owner for it
    uvm: u64,
    /// added last, before the capping (`kgraphicsDoesUcodeSupportPrivAccessMap`: true on every GSP chip,
    /// g_kernel_graphics_nvoc.c)
    access_map: u64,
}

impl HeapParts {
    const fn of(usable: u64, access_map: u64, extra_context: u64) -> Self {
        Self {
            circular: MIB,
            page_pte: round_up(usable / 0x1000 * 8, 0x1000)
                + round_up(usable / BIG_PAGE * 8, 0x1000),
            userd: 2 * MIB,
            runlist: 4096 * 8 * 7 * 2,
            context: 32 * MIB + 7 * MIB + extra_context,
            uvm: MIB,
            access_map,
        }
    }
}

/// `memmgrCalcReservedFbSpaceHal_GM107` for a TU10x/TU11x or AD10x GSP client on Linux: the CPU-RM reserved heap
/// (fast + slow) for `usable` bytes of non-reserved video memory and a user register access map of `access_map`
/// bytes (`pGpu->userRegisterAccessMapSize`, 0 when GSP-RM reports none), capped at half of `usable`.
pub const fn reserved_heap(usable: u64, access_map: u64, extra_context: u64) -> u64 {
    let p = HeapParts::of(usable, access_map, extra_context);
    let fast = p.circular;
    let slow = p.page_pte + p.userd + p.runlist + p.context + p.uvm + p.access_map;
    let (fast, slow) = if fast + slow > usable / 2 {
        // `*rsvdFastSize * fbUsableMemSize / 2 / (*rsvdFastSize + *rsvdSlowSize)`, left to right
        let f = fast.saturating_mul(usable) / 2 / (fast + slow);
        (f, usable / 2 - f)
    } else {
        (fast, slow)
    };
    // !bPreferSlowRegion: everything in the fast region, rounded to 64 KiB
    round_up(fast + slow, PAGE_64K)
}

/// The `extra_context` of [`reserved_heap`] for the stock 620.85.02 Linux CPU-RM of a GPU of `family` with
/// implementation `boot42_impl` and `usable` bytes of video memory, where it is modeled: `memmgrGetMaxContextSize_GA100`
/// on Ampere (its 100 MiB is GSP-RM's alone, `RMCFG_FEATURE_PLATFORM_GSP`) and `_AD102` on Ada add nothing to
/// `_TU102`'s 32 MiB + 7 MiB on Linux; `_AD104` adds 10 MiB below 12 GiB (`fbUsableMemSize` rounded up to a GiB).
/// `None` elsewhere.
pub const fn stock_extra_context(
    family: crate::gpu::chip_arch::ArchFamily,
    boot42_impl: u8,
    usable: u64,
) -> Option<u64> {
    use crate::gpu::chip_arch::ArchFamily;
    match family {
        ArchFamily::Ampere => Some(0),
        ArchFamily::Ada if boot42_impl == 4 && round_up(usable, 1 << 30) >> 30 < 12 => {
            Some(10 * MIB)
        }
        ArchFamily::Ada => Some(0),
        _ => None,
    }
}

/// `userRegisterAccessMapSize` on Turing (`kgraphicsDoesUcodeSupportPrivAccessMap` is true for TU102..TU117 in
/// g_kernel_graphics_nvoc.c; the map is the 512 KiB size `memmgrCalcReservedFbSpaceHal_GM107` calls "fairly large").
pub const TURING_ACCESS_MAP: u64 = 0x8_0000;

/// `memmgrCalcReservedFbSpaceHal_GM107` on the 580 GSP client (CPU-RM, Linux) for a Turing GPU:
/// `memmgrGetMaxContextSize_TU102` reserves 120 MiB for GR contexts on top of PMA 32 MiB + CeUtils 7 MiB
/// (there is no context-buffer pool on this client).
pub const fn reserved_heap_turing(usable: u64, access_map: u64) -> u64 {
    reserved_heap(usable, access_map, 120 * MIB)
}

/// The heap size the 580 CPU-RM reports for a Turing GPU whose GSP-RM region table gives `usable` bytes
/// `[heap_base, heap_limit]`: `memmgrInitReservedMemory_GM107` first takes the CPU-RM reserved memory off
/// `fbUsableMemSize` (the 64 KiB-aligned carve from the top of the last usable region, at most 64 KiB larger than
/// the reservation), then `memmgrCalcReservedFbSpace` books [`reserved_heap_turing`] on the region that holds it.
/// Returns 0 for a usable range too small for the CPU-RM reserved memory; `display` gives a KernelDisplay and its
/// 64 KiB display instance memory in that reservation.
pub const fn turing_total_from_usable(usable: u64, display: bool) -> u64 {
    let cpu = cpu_rm_reserved(display, false);
    if usable <= cpu {
        return 0;
    }
    // cpu_rm_reserved is 64 KiB rounded, so the top-of-region carve is exactly that many bytes
    let usable = usable - cpu;
    let reserve = reserved_heap_turing(usable, TURING_ACCESS_MAP);
    if usable >= reserve {
        usable - reserve
    } else {
        usable
    }
}

/// Caps the client heap extent `[client_base, client_last]` to `total` bytes when its extent is larger, keeping the
/// stock CPU-RM's heap size (what CUDA calls total memory and `NV2080_CTRL_CMD_FB_GET_INFO_V2` reports as
/// `HEAP_SIZE`): the stock reserved heap is unavailable to clients, so the kernel-side pool and the unused part of
/// the reservation sit outside the client range instead of enlarging it. Returns `client_last` unchanged when there
/// is no stock total (`0`) or the client extent is already within it.
pub const fn cap_client_extent(client_base: u64, client_last: u64, total: u64) -> u64 {
    if total == 0 || client_last < client_base {
        return client_last;
    }
    let extent = client_last - client_base + 1;
    if extent > total {
        client_base + total - 1
    } else {
        client_last
    }
}

/// `GF100_BUS_INSTANCEBLOCK_SIZE`
const INSTANCE_BLOCK: u64 = 0x1000;
/// `RM_PAGE_SIZE`
const RM_PAGE: u64 = 0x1000;
/// `BUS_BAR2_APERTURE_MB`: a GSP client's CPU-visible BAR2 VA range, the whole BAR2 VA range of a FWCLIENT
const BAR2_APERTURE: u64 = 32 * MIB;
/// `kbusGetSizeOfBar2PageDirs_GM107` walks the directory levels from the root down to PD0, each entry's VA span
/// (`mmuFmtEntryVirtAddrMask + 1`) and size: MMU format version 2 (`kgmmuFmtInitLevels_GP10X`/`_GA10X`: PD3 [48:47],
/// PD2 [46:38], PD1 [37:29], PD0 [28:21] with dual 16-byte PDEs) and version 3 (`kgmmuFmtInitLevels_GH10X`: PD4 [56]
/// above them).
const BAR2_DIRS_V2: [(u32, u64); 4] = [(47, 8), (38, 8), (29, 8), (21, 16)];
const BAR2_DIRS_V3: [(u32, u64); 5] = [(56, 8), (47, 8), (38, 8), (29, 8), (21, 16)];
/// The 4 KiB page table level (`mmuFmtFindLevelWithPageShift(.., 12)`): [20:12], 8-byte PTEs.
const PT_SPAN_SHIFT: u32 = 21;
const PT_ENTRY: u64 = 8;

/// `_kbusGetSizeOfBar2PageDir_GM107` for the CPU-visible aperture `[0, BAR2_APERTURE - 1]`: the entries the range
/// needs (`NV_CEIL(vaLimit - vaBase, vaPerEntry)`, `vaLimit` inclusive), 4 KiB rounded.
const fn bar2_dir(span_shift: u32, entry: u64) -> u64 {
    round_up(
        (BAR2_APERTURE - 1).div_ceil(1 << span_shift) * entry,
        RM_PAGE,
    )
}

/// `kbusGetSizeOfBar2PageDirs_GM107` for a FWCLIENT (contiguous: no CPU-invisible part).
pub const fn bar2_page_dirs(mmu_v3: bool) -> u64 {
    let mut size = 0;
    let mut i = 0;
    if mmu_v3 {
        while i < BAR2_DIRS_V3.len() {
            size += bar2_dir(BAR2_DIRS_V3[i].0, BAR2_DIRS_V3[i].1);
            i += 1;
        }
    } else {
        while i < BAR2_DIRS_V2.len() {
            size += bar2_dir(BAR2_DIRS_V2[i].0, BAR2_DIRS_V2[i].1);
            i += 1;
        }
    }
    size
}

/// `kbusGetSizeOfBar2PageTables_GM107` for a FWCLIENT: `vaLimit` is the aperture size; whole 4 KiB-page tables
/// (`mmuFmtLevelSize`) when it spans at least one, else only the entries it needs.
pub const fn bar2_page_tables() -> u64 {
    let span = 1u64 << PT_SPAN_SHIFT;
    let floor = BAR2_APERTURE / span;
    if floor == 0 {
        BAR2_APERTURE.div_ceil(RM_PAGE) * PT_ENTRY
    } else {
        BAR2_APERTURE.div_ceil(span) * ((span / RM_PAGE) * PT_ENTRY)
    }
}

/// The CPU-RM reserved memory of a GSP client (`memmgrPreInitReservedMemory_GM107` with BAR instance blocks and
/// BAR2 page tables in video memory, the defaults without `RMInstLoc` overrides), rounded up to 64 KiB as
/// `memmgrInitReservedMemory_GM107` does. `display`: the GPU has a KernelDisplay.
pub const fn cpu_rm_reserved(display: bool, mmu_v3: bool) -> u64 {
    let mut a = if display { 0x1_0000 } else { 0 };
    // BAR1, then BAR2 instance block
    a = round_up(a, INSTANCE_BLOCK) + INSTANCE_BLOCK;
    a = round_up(a, INSTANCE_BLOCK) + INSTANCE_BLOCK;
    // memmgrReserveBar2BackingStore: page directories, then page tables, each 4 KiB aligned
    a = round_up(a, RM_PAGE) + bar2_page_dirs(mmu_v3);
    a = round_up(a, RM_PAGE) + bar2_page_tables();
    a = round_up(a, RM_PAGE);
    round_up(a, PAGE_64K)
}

/// The numbers of GSP-RM's region table that `pmaGetTotalMemory` depends on: the size of the non-reserved regions
/// (`fbUsableMemSize`), the last of them that is not protected (where the CPU-RM reserved memory goes) and the largest
/// of the others that may hold the reserved heap (not protected). Kept instead of the total because the access map
/// that the reserved heap includes is only known once GSP-RM answers controls. All zero: no usable region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PmaRegions {
    pub usable: u64,
    /// size of the last non-reserved, non-protected region (`memmgrGetLastUsableFbRegion`), 0 if there is none
    pub last: u64,
    /// end of that region (`limit + 1`)
    pub last_top: u64,
    /// size of the largest other non-reserved, non-protected region
    pub largest_other: u64,
}

/// The CPU-RM's own part of the usable video memory ([`PmaRegions::cpu_rm_cut`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuRmCut {
    /// `fbUsableMemSize` without the reserved memory, which the reserved heap is sized for
    pub usable: u64,
    /// the region `CPU_RM_RESERVED` (`memmgrInitReservedMemory_GM107`), 0 if it did not fit
    pub reserved: u64,
    /// the region `CPU_RM_RESERVED_HEAP` (`memmgrRegionSetupCommon`), 0 if no region holds it
    pub heap: u64,
}

impl PmaRegions {
    /// `None` without a usable region.
    pub fn of(regions: &[FbRegion]) -> Option<Self> {
        let mut pma = Self::default();
        for r in regions {
            pma.add_region(r.base, r.limit, r.reserved, r.protected)?;
        }
        (pma.usable != 0).then_some(pma)
    }

    /// The single non-reserved, non-protected region `[base, limit]` (inclusive): the 580 GSP-RM
    /// static-info heap of a Turing GPU, whose region table is not decoded (`pma` stays zero).
    pub const fn single_region(base: u64, limit: u64) -> Option<Self> {
        if limit <= base {
            return None;
        }
        let Some(size) = (limit - base).checked_add(1) else {
            return None;
        };
        let Some(top) = limit.checked_add(1) else {
            return None;
        };
        Some(Self {
            usable: size,
            last: size,
            last_top: top,
            largest_other: 0,
        })
    }

    /// Accumulates a region in GSP-RM table order.
    pub(crate) fn add_region(
        &mut self,
        base: u64,
        limit: u64,
        reserved: u64,
        protected: bool,
    ) -> Option<()> {
        if reserved != 0 || limit <= base {
            return Some(());
        }
        let size = (limit - base).checked_add(1)?;
        self.usable = self.usable.checked_add(size)?;
        if !protected {
            self.largest_other = self.largest_other.max(self.last);
            self.last = size;
            self.last_top = limit.saturating_add(1);
        }
        Some(())
    }

    /// What `memmgrInitReservedMemory_GM107` takes off the top of the last usable region for `reserved` bytes of
    /// CPU-RM reserved memory: from the 64 KiB-aligned base below the region's end up to the end. 0 when the region is
    /// missing or too small (stock then fails the region insert).
    pub const fn cpu_rm_carve(&self, reserved: u64) -> u64 {
        if reserved == 0 || self.last_top < reserved {
            return 0;
        }
        let base = (self.last_top - reserved) / PAGE_64K * PAGE_64K;
        let carve = self.last_top - base;
        if carve > self.last {
            0
        } else {
            carve
        }
    }

    /// `pmaGetTotalMemory` after the CPU-RM's region setup: the CPU-RM reserved memory comes off the last usable
    /// region and `fbUsableMemSize`; then the reserved heap, sized for what is left, which `memmgrCalcReservedFbSpace`
    /// books on the fastest non-reserved, non-protected region that holds it (so it is carved whenever the largest
    /// such region does); nothing is carved when none does. 0 without a region table.
    pub const fn total(&self, access_map: u64, cpu_rm_reserved: u64, extra_context: u64) -> u64 {
        let cut = self.cpu_rm_cut(access_map, cpu_rm_reserved, extra_context);
        // the heap's region can be up to a page larger than `usable` (the reserved memory comes off that page rounded)
        cut.usable.saturating_sub(cut.heap)
    }

    /// What the CPU-RM takes for itself off the usable regions; all zero without a region table.
    pub const fn cpu_rm_cut(
        &self,
        access_map: u64,
        cpu_rm_reserved: u64,
        extra_context: u64,
    ) -> CpuRmCut {
        if self.usable == 0 {
            return CpuRmCut {
                usable: 0,
                reserved: 0,
                heap: 0,
            };
        }
        let carve = self.cpu_rm_carve(cpu_rm_reserved);
        // `carve` is at most `last`, but rounded up to a page it can pass `usable` when region ends are not page
        // aligned (a table the RM does not build): nothing is left then, rather than an underflow in the kernel
        let usable = self
            .usable
            .saturating_sub(carve.div_ceil(RM_PAGE).saturating_mul(RM_PAGE));
        let last = self.last - carve;
        let largest = if last > self.largest_other {
            last
        } else {
            self.largest_other
        };
        let reserve = reserved_heap(usable, access_map, extra_context);
        CpuRmCut {
            usable,
            reserved: carve,
            heap: if largest >= reserve { reserve } else { 0 },
        }
    }

    /// Remove the CPU-RM's top carves from a matching single-region GSP reply (the decoded
    /// region table of 615+ and of the R580 GB20x path, or [`Self::single_region`] for the 580 Turing static-info
    /// heap).
    /// If the client heap reaches into the carve (e.g. a bottom-placed internal
    /// pool), keep the raw GSP bounds for UVM. In that case the region span and
    /// `HEAP_SIZE` can differ: the latter reports capacity, not an address bound.
    pub fn patch_single_region_reply(&self, reply: &mut [u8], pma_total: u64, client_last: u64) {
        use crate::le;

        // shortcut: the aggregate does not identify which region to carve on multi-region boards.
        if reply.len() != 0x388
            || le::u32(reply, 0) != 1
            || le::u64(reply, 0x18) != 0
            || reply[0x26] != 0
            || self.usable != self.last
            || pma_total == 0
            || pma_total >= self.usable
        {
            return;
        }
        let base = le::u64(reply, 8);
        let limit = le::u64(reply, 0x10);
        if limit.checked_add(1) == Some(self.last_top)
            && self.last_top.checked_sub(base) == Some(self.usable)
        {
            let carved_limit = limit - (self.usable - pma_total);
            // UVM uses this bound for addresses the client allocator can return.
            if client_last <= carved_limit {
                le::set::u64(reply, 0x10, carved_limit);
            }
        }
    }
}

/// `NV2080_FB_REGION_TAG_NONE` and `_GSP_CARVEOUT` (ctrl2080internal.h; the same in 615.71.09, 620 and 621).
const REGION_TAG_NONE: u32 = 0;
const REGION_TAG_GSP_CARVEOUT: u32 = 1;

/// The reserved regions of GSP-RM's region table (`reserved != 0`, `bRsvdRegion` on the CPU side), summed up as
/// `subdeviceCtrlCmdFbStatsGet_IMPL` does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReservedRegions {
    /// the sizes of all of them
    pub total: u64,
    /// the reserved size of the first region tagged `GSP_CARVEOUT`, 0 without one
    pub gsp_carveout: u64,
    /// the sizes of those without a tag
    pub untagged: u64,
}

impl ReservedRegions {
    pub fn of(regions: &[FbRegion]) -> Self {
        let mut sum = Self::default();
        for r in regions {
            if r.reserved == 0 || r.limit < r.base {
                continue;
            }
            let size = (r.limit - r.base).saturating_add(1);
            sum.total = sum.total.saturating_add(size);
            if r.tag == REGION_TAG_NONE {
                sum.untagged = sum.untagged.saturating_add(size);
            } else if r.tag == REGION_TAG_GSP_CARVEOUT && sum.gsp_carveout == 0 {
                sum.gsp_carveout = r.reserved;
            }
        }
        sum
    }
}

/// `NV2080_CTRL_CMD_FB_STATS_GET` (615+): `total`, `os`, `gspCarveout`, `miscReserved`, then the CPU-RM's and
/// GSP-RM's `NV2080_CTRL_CMD_RM_FB_STATS_ENTRY`.
pub const CMD_FB_STATS_GET: u32 = 0x2080_132f;
/// `NV2080_CTRL_CMD_GSP_FB_STATS_GET`: GSP-RM's entry, asked for by the CPU-RM (INTERNAL, ROUTE_TO_PHYSICAL).
pub const CMD_GSP_FB_STATS_GET: u32 = 0x2080_132a;
/// `NV2080_CTRL_CMD_FB_STATS_MAX_OWNER`, the same in 615.71.09, 620 and 621, as are the owner numbers below.
const FB_STATS_OWNERS: usize = 201;
const FB_STATS_OWNER_BYTES: usize = 24;
/// An entry: `reservedHeap`, `reservedHeapFree`, `reserved`, then `fbBlockInfo` (`allocSize`, `numBlocks`,
/// `rsvdSize` for each owner).
pub const FB_STATS_ENTRY_BYTES: usize = 24 + FB_STATS_OWNERS * FB_STATS_OWNER_BYTES;
const FB_STATS_CPU_ENTRY: usize = 32;
pub const FB_STATS_GSP_ENTRY: usize = FB_STATS_CPU_ENTRY + FB_STATS_ENTRY_BYTES;
pub const FB_STATS_BYTES: usize = FB_STATS_GSP_ENTRY + FB_STATS_ENTRY_BYTES;

/// `NV_FB_ALLOC_RM_INTERNAL_OWNER_*` less `__MIN` (g_mem_desc_nvoc.h); `fbBlockInfo` starts at 1.
mod owner {
    pub const CONTEXT_BUFFER: usize = 2;
    pub const CIRCULAR_BUFFER: usize = 5;
    pub const ACCESS_MAP: usize = 7;
    pub const USERD_BUFFER: usize = 17;
    pub const RUNLIST_ENTRIES: usize = 18;
    pub const PAGE_PTE: usize = 19;
    /// where stock counts a block whose descriptor has no valid owner
    pub const UNKNOWN: usize = super::FB_STATS_OWNERS;
}

/// The CPU side of an `FB_STATS_GET` answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FbStats {
    /// `fb_length` of the static info
    pub fb_length: u64,
    /// `vram_limit_mb` in bytes, 0 without one: caps the totals as it caps `RAM_SIZE` and `HEAP_SIZE`
    pub limit: u64,
    pub regions: ReservedRegions,
    pub cut: CpuRmCut,
    pub access_map: u64,
    pub extra_context: u64,
    /// bytes in use in the kernel-side area
    pub used: u64,
}

impl FbStats {
    /// Everything of `subdeviceCtrlCmdFbStatsGet_IMPL` (615.71.09 `mem_mgr_ctrl.c`) but `gspFbInfo`, which GSP-RM
    /// answers. `false`: a region stock looks up by its tag is missing (it returns `NV_ERR_GENERIC`), or `reply` is
    /// not an answer's size; nothing is written then.
    ///
    /// The reservations are stock's; the use is the kernel-side area's, which keeps no owner per buffer: it is one
    /// block of the unknown owner (stock divergence SD-177).
    #[inline(never)]
    pub fn write(&self, reply: &mut [u8]) -> bool {
        use crate::le::set;

        let cut = self.cut;
        if reply.len() != FB_STATS_BYTES
            || cut.reserved == 0
            || cut.heap == 0
            || self.regions.gsp_carveout == 0
        {
            return false;
        }
        let cap = |size: u64| {
            if self.limit == 0 {
                size
            } else {
                size.min(self.limit)
            }
        };
        // `fbTotalMemSizeMb` is `fb_length` rounded up to a MiB
        let total = round_up(self.fb_length, MIB);
        let os = total
            .saturating_sub(self.regions.total)
            .saturating_sub(cut.reserved)
            .saturating_sub(cut.heap);
        set::u64(reply, 0, cap(total));
        set::u64(reply, 8, cap(os));
        set::u64(reply, 16, self.regions.gsp_carveout);
        set::u64(reply, 24, self.regions.untagged);

        let entry = &mut reply[FB_STATS_CPU_ENTRY..FB_STATS_GSP_ENTRY];
        set::u64(entry, 0, cut.heap);
        set::u64(entry, 8, cut.heap.saturating_sub(self.used));
        set::u64(entry, 16, cut.reserved);
        let parts = HeapParts::of(cut.usable, self.access_map, self.extra_context);
        for index in 1..=FB_STATS_OWNERS {
            let reserved = match index {
                owner::CONTEXT_BUFFER => parts.context,
                owner::CIRCULAR_BUFFER => parts.circular,
                owner::ACCESS_MAP => parts.access_map,
                owner::USERD_BUFFER => parts.userd,
                owner::RUNLIST_ENTRIES => parts.runlist,
                owner::PAGE_PTE => parts.page_pte,
                _ => 0,
            };
            let used = if index == owner::UNKNOWN {
                self.used
            } else {
                0
            };
            let at = 24 + (index - 1) * FB_STATS_OWNER_BYTES;
            set::u64(entry, at, used);
            set::u32(entry, at + 8, u32::from(used != 0));
            set::u64(entry, at + 16, reserved);
        }
        true
    }
}

#[cfg(test)]
#[path = "fb_heap_gmc_tests.rs"]
mod tests;
