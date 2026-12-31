//! GV100 replayable MMU fault buffer ring parser, coalescer, hardware register
//! controller, and fault-service replay state machine.
//!
//! Matches NVIDIA 580.178.04:
//! - `hwref/volta/gv100/dev_fb.h`: `NV_PFB_PRI_MMU_FAULT_BUFFER_*(1)` (`0x100e38..0x100e48`)
//! - `hwref/volta/gv100/dev_fault.h`: `NV_PFAULT_FAULT_TYPE_*`
//! - `hwref/pascal/gp100/dev_fb.h`: `NV_PFB_PRI_MMU_INVALIDATE_*` (`0x100cbc`)
//! - `clc369.h` & `uvm_volta_fault_buffer.c`: 32-byte `NVC369_BUF_ENTRY`, two-step `GET` write
//! - `uvm_gpu_replayable_faults.c`: pending check, batch fetch, duplicate coalescing, replay.
use crate::gpu::registers::RegisterIo;
use crate::uvm::fault_packet::{AccessType, FaultPacket, InstAperture};
use crate::uvm::gp100_fault_ring;
use crate::uvm::status::INVALID_STATE;
use nv_rs_abi::NvStatus;

/// Hardware queue index for the GV100 replayable fault buffer (`0` = non-replayable, `1` = replayable).
pub const FAULT_BUFFER_REPLAYABLE_INDEX: u32 = 1;
/// Stride in bytes between fault buffer 0 and fault buffer 1 registers (`20 = 0x14`).
pub const FAULT_BUFFER_STRIDE: u32 = 20;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_LO(1)` (`0x100e24 + 20`).
pub const FAULT_BUFFER_LO: u32 = 0x0010_0e38;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_HI(1)` (`0x100e28 + 20`).
pub const FAULT_BUFFER_HI: u32 = 0x0010_0e3c;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e2c + 20`).
pub const FAULT_BUFFER_GET: u32 = 0x0010_0e40;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` (`0x100e30 + 20`).
pub const FAULT_BUFFER_PUT: u32 = 0x0010_0e44;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_SIZE(1)` (`0x100e34 + 20`).
pub const FAULT_BUFFER_SIZE: u32 = 0x0010_0e48;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_LO` bitfields (`hwref/volta/gv100/dev_fb.h:31-39`).
pub const LO_ADDR_MODE_VIRTUAL: u32 = 0;
pub const LO_ADDR_MODE_PHYSICAL: u32 = 1 << 0;
pub const LO_PHYS_APERTURE_LOCAL: u32 = 0 << 1;
pub const LO_PHYS_APERTURE_SYS_COH: u32 = 2 << 1;
pub const LO_PHYS_APERTURE_SYS_NCOH: u32 = 3 << 1;
pub const LO_PHYS_VOL: u32 = 1 << 3;

/// `GET`/`PUT`/`SIZE` pointer/count field mask (`bits 19:0`).
pub const PTR_MASK: u32 = 0x000f_ffff;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET_GETPTR_CORRUPTED_CLEAR` (`bit 30`).
pub const GET_GETPTR_CORRUPTED_CLEAR: u32 = 1 << 30;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_GET_OVERFLOW_CLEAR` (`bit 31`).
pub const GET_OVERFLOW_CLEAR: u32 = 1 << 31;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT_GETPTR_CORRUPTED` (`bit 30`).
pub const PUT_GETPTR_CORRUPTED: u32 = 1 << 30;
/// `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT_OVERFLOW` (`bit 31`).
pub const PUT_OVERFLOW: u32 = 1 << 31;

/// `NV_PFB_PRI_MMU_FAULT_BUFFER_SIZE` control bits (`hwref/volta/gv100/dev_fb.h:69-77`).
pub const SIZE_OVERFLOW_INTR_ENABLE: u32 = 1 << 29;
pub const SIZE_SET_DEFAULT: u32 = 1 << 30;
pub const SIZE_ENABLE: u32 = 1 << 31;

/// HUB MMU interrupt status / enable set / enable clear registers (`_nv040801rm`).
pub const HUB_INTR_STATUS: u32 = 0x0010_0a20;
pub const HUB_INTR_EN_SET: u32 = 0x0010_0a2c;
pub const HUB_INTR_EN_CLEAR: u32 = 0x0010_0a34;
/// Replayable fault interrupt bit in HUB MMU interrupt enable (`1 << 27` = `0x0800_0000`,
/// verified bit-for-bit against `_nv040801rm` `kmmufaultbufferGetRegisterMappings_GV100`).
pub const HUB_INTR_REPLAYABLE: u32 = 1 << 27;
/// `NV_PFB_PRI_MMU_FAULT_STATUS` (`0x100cf8`, `_nv040800rm` / `_nv040801rm`).
pub const MMU_FAULT_STATUS: u32 = 0x0010_0cf8;
/// `NV_PMC_INTR_0` HUB/MMU fault bit (`bit 9`).
pub const PMC_BIT_HUB: u32 = 1 << 9;

/// Architecture-parameterized MMU fault buffer BAR0 register mapping matching
/// `_nv040800rm` (Pascal), `_nv040801rm` (Volta/Turing/Ampere GA100), and
/// `_nv040802rm` (Ampere GA102+/Ada/Hopper/Blackwell).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultBufferRegMap {
    pub get: u32,
    pub put: u32,
    /// Status of the ring on Pascal, or 0 where `PUT` carries the overflow flag. NVIDIA's open
    /// `nv_uvm_types.h` lists it as `pFaultBufferInfo`, between `pFaultBufferPut` and `pPmcIntr`.
    pub info: u32,
    pub intr_status: u32,
    pub intr_en_set: u32,
    pub intr_en_clear: u32,
    pub replayable_mask: u32,
    pub fault_status: u32,
}

impl FaultBufferRegMap {
    /// Pascal GP100 register mapping (`_nv040800rm`).
    pub const fn gp100() -> Self {
        Self {
            get: 0x0000_2a7c,
            put: 0x0000_2a80,
            info: 0x0000_2a84,
            intr_status: 0x0000_0100,
            intr_en_set: 0x0000_0160,
            intr_en_clear: 0x0000_0180,
            replayable_mask: 0x0000_0200,
            fault_status: MMU_FAULT_STATUS,
        }
    }

    /// Volta GV100 / Turing / Ampere GA100 register mapping (`_nv040801rm`).
    pub const fn gv100(buffer_index: u32, gmmu_base: u32) -> Result<Self, NvStatus> {
        if buffer_index > 1 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let stride = buffer_index * FAULT_BUFFER_STRIDE;
        Ok(Self {
            get: gmmu_base.wrapping_add(0x0010_0e2c + stride),
            put: gmmu_base.wrapping_add(0x0010_0e30 + stride),
            info: 0,
            intr_status: gmmu_base.wrapping_add(HUB_INTR_STATUS),
            intr_en_set: gmmu_base.wrapping_add(HUB_INTR_EN_SET),
            intr_en_clear: gmmu_base.wrapping_add(HUB_INTR_EN_CLEAR),
            replayable_mask: if buffer_index == 1 {
                HUB_INTR_REPLAYABLE
            } else {
                0
            },
            fault_status: if buffer_index == 1 {
                MMU_FAULT_STATUS
            } else {
                0
            },
        })
    }

    /// Ampere GA102+ / Ada / Hopper / Blackwell VF-window register mapping (`_nv040802rm`).
    pub const fn gh100(
        buffer_index: u32,
        vf_base: u32,
        intr_vector: u32,
    ) -> Result<Self, NvStatus> {
        if buffer_index > 1 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let word_off = (intr_vector >> 5) * 4;
        Ok(Self {
            get: vf_base.wrapping_add(0x0000_3008 + buffer_index * 0x20),
            put: vf_base.wrapping_add(0x0000_300c + buffer_index * 0x20),
            info: 0,
            intr_status: vf_base.wrapping_add(0x0000_1000 + word_off),
            intr_en_set: vf_base.wrapping_add(0x0000_1200 + word_off),
            intr_en_clear: vf_base.wrapping_add(0x0000_1400 + word_off),
            replayable_mask: if buffer_index == 1 {
                1u32 << (intr_vector & 0x1f)
            } else {
                0
            },
            fault_status: if buffer_index == 1 {
                vf_base.wrapping_add(0x0000_3070)
            } else {
                0
            },
        })
    }
}

/// GV100 MMU TLB invalidate & replay registers (`hwref/pascal/gp100/dev_fb.h`).
pub const MMU_INVALIDATE_STATUS: u32 = 0x0010_0c80;
pub const MMU_INVALIDATE_PDB: u32 = 0x0010_0cb8;
pub const MMU_INVALIDATE: u32 = 0x0010_0cbc;
pub const MMU_INVALIDATE_UPPER: u32 = 0x0010_0cec;
pub const FB_FLUSH_REG: u32 = 0x0007_0000;

/// Exact `NV_PFB_PRI_MMU_INVALIDATE_REPLAY_*` values (bits `5:3` of `0x100cbc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ReplayType {
    None = 0,
    Start = 1,
    StartAckAll = 2,
    CancelTargeted = 3,
    CancelGlobal = 4,
}

/// Encodes `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`) per `hwref/pascal/gp100/dev_fb.h:29-65`.
#[inline]
pub const fn encode_mmu_invalidate(
    all_va: bool,
    all_pdb: bool,
    replay: ReplayType,
    sys_membar: bool,
    ack_globally: bool,
) -> u32 {
    (1u32 << 31)
        | (if all_va { 1 } else { 0 })
        | (if all_pdb { 1 << 1 } else { 0 })
        | ((replay as u32) << 3)
        | (if sys_membar { 1 << 6 } else { 0 })
        | (if ack_globally { 1 << 7 } else { 0 })
}

/// Decoded `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` register snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PutStatus {
    pub index: u32,
    pub getptr_corrupted: bool,
    pub overflow: bool,
}

/// Fatal fault type (`PDE_SIZE`) that `invalidate_unread_ring_inst` stamps on a scrubbed packet.
const SCRUBBED_FAULT_TYPE: u8 = 1;

/// Returns `true` if `fault_type` (`NV_PFAULT_FAULT_TYPE_*`, `hwref/volta/gv100/dev_fault.h:68-83`)
/// is a fatal MMU fault that cannot be resolved by mapping a page.
///
/// Serviceable types: `0` (PDE), `2` (PTE), `6` (RO_VIOLATION), `7` (WO_VIOLATION),
/// `15` (ATOMIC_VIOLATION). All others are fatal.
#[inline]
pub const fn is_fatal_fault_type(fault_type: u8) -> bool {
    !matches!(fault_type, 0 | 2 | 6 | 7 | 15)
}

/// Returns the UVM access-type intrusiveness rank (`uvm_gpu_replayable_faults.c:831`):
/// `AtomicStrong > AtomicWeak > Write > Read > Prefetch`.
#[inline]
pub const fn access_intrusiveness(access: AccessType) -> u8 {
    match access {
        AccessType::Prefetch => 0,
        AccessType::Read => 1,
        AccessType::Write => 2,
        AccessType::AtomicWeak => 3,
        AccessType::AtomicStrong => 4,
        AccessType::Unknown(_) => 0,
    }
}

/// Bitmask bit for `AccessType` inside `CoalescedFault::access_type_mask`.
#[inline]
pub const fn access_type_mask_bit(access: AccessType) -> u8 {
    match access {
        AccessType::Prefetch => 1 << 0,
        AccessType::Read => 1 << 1,
        AccessType::Write => 1 << 2,
        AccessType::AtomicWeak => 1 << 3,
        AccessType::AtomicStrong => 1 << 4,
        AccessType::Unknown(_) => 1 << 5,
    }
}

/// Enables the GV100 hardware replayable fault buffer (`queue 1`, `0x100e38..0x100e48`)
/// pointing directly at a 4 KiB-aligned coherent physical sysmem ring of `max_entries`
/// 32-byte `NVC369_BUF_ENTRY` packets.
///
/// Sequence:
/// 1. Disable `FAULT_BUFFER_SIZE(1)` first so address/size changes happen quiescently.
/// 2. Program `LO(1)` with `ADDR_MODE_PHYSICAL | PHYS_APERTURE_SYS_COH | PHYS_VOL` (`0x0d`)
///    and `HI(1)` with upper 32 bits.
/// 3. Reset `GET(1)` to `0` using the two-step write (index first, then clear `OVERFLOW` +
///    `GETPTR_CORRUPTED`).
/// 4. Write `SIZE(1)` with `max_entries | OVERFLOW_INTR_ENABLE | ENABLE` (`SET_DEFAULT = 0`).
/// 5. Read back `SIZE(1)` to flush, and optionally enable `HUB_INTR_REPLAYABLE` in `0x100a2c`.
fn enable_replayable_fault_buffer(
    io: &mut impl RegisterIo,
    phys_addr: u64,
    max_entries: u32,
    enable_hub_intr: bool,
) -> Result<u32, NvStatus> {
    // 1. Ensure disabled before reprogramming base address and size.
    io.write32(FAULT_BUFFER_SIZE, 0)?;
    let _ = io.read32(FAULT_BUFFER_SIZE)?;

    // 2. Physical coherent volatile sysmem ring base.
    let lo = ((phys_addr as u32) & 0xffff_f000)
        | LO_ADDR_MODE_PHYSICAL
        | LO_PHYS_APERTURE_SYS_COH
        | LO_PHYS_VOL;
    let hi = (phys_addr >> 32) as u32;
    io.write32(FAULT_BUFFER_LO, lo)?;
    io.write32(FAULT_BUFFER_HI, hi)?;

    // 3. Reset GET pointer and clear any latched overflow/corrupt flags.
    write_get(io, 0, true)?;

    // 4. Enable with explicit entry count (SET_DEFAULT = 0).
    let size_val = (max_entries & PTR_MASK) | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE;
    io.write32(FAULT_BUFFER_SIZE, size_val)?;
    let readback = io.read32(FAULT_BUFFER_SIZE)?;

    // 5. Optionally enable HUB replayable fault interrupt routing to NV_PMC_INTR_0 bit 9.
    if enable_hub_intr {
        io.write32(HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE)?;
    }

    Ok(readback)
}

/// Disables the GV100 hardware replayable fault buffer (`queue 1`) and masks its HUB interrupt.
/// Fails when the buffer does not read as disabled. All ones (a lost card) and a PRI error have the
/// enable bit set too.
fn disable_replayable_fault_buffer(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE)?;
    io.write32(FAULT_BUFFER_SIZE, 0)?;
    if io.read32(FAULT_BUFFER_SIZE)? & SIZE_ENABLE != 0 {
        return Err(INVALID_STATE);
    }
    Ok(())
}

/// Reads `NV_PFB_PRI_MMU_FAULT_BUFFER_PUT(1)` (`0x100e44`).
pub fn read_put(io: &mut impl RegisterIo) -> Result<PutStatus, NvStatus> {
    let raw = io.read32(FAULT_BUFFER_PUT)?;
    Ok(PutStatus {
        index: raw & PTR_MASK,
        getptr_corrupted: (raw & PUT_GETPTR_CORRUPTED) != 0,
        overflow: (raw & PUT_OVERFLOW) != 0,
    })
}

/// Reads `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e40`).
pub fn read_get(io: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    Ok(io.read32(FAULT_BUFFER_GET)? & PTR_MASK)
}

/// Writes `NV_PFB_PRI_MMU_FAULT_BUFFER_GET(1)` (`0x100e40`) using the exact two-step
/// sequence from `uvm_volta_fault_buffer.c:57-86`:
/// 1. Write `index` alone so HW observes free space in the ring first.
/// 2. If `clear_flags` is true, write `index | GETPTR_CORRUPTED_CLEAR | OVERFLOW_CLEAR`
///    so clearing overflow cannot race with an arriving fault on the same cycle.
pub fn write_get(io: &mut impl RegisterIo, index: u32, clear_flags: bool) -> Result<(), NvStatus> {
    let ptr = index & PTR_MASK;
    io.write32(FAULT_BUFFER_GET, ptr)?;
    if clear_flags {
        io.write32(
            FAULT_BUFFER_GET,
            ptr | GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR,
        )?;
    }
    Ok(())
}

/// Issues a GV100 MMU TLB invalidate and/or fault replay (`0x100c80` -> `0x100cb8`/`0x100cec`
/// -> `0x100cbc` -> ACK poll -> `0x70000` FB flush).
///
/// - When `pdb_phys` is `Some(pdb)`: invalidates that sysmem PDB (`APERTURE = SYS_MEM = 1`,
///   `ALL_VA = true`, `ALL_PDB = false`) and issues `replay`.
/// - When `pdb_phys` is `None`: sets `ALL_VA = true, ALL_PDB = true` (global invalidate + replay).
pub fn issue_mmu_replay(
    io: &mut impl RegisterIo,
    pdb_phys: Option<u64>,
    replay: ReplayType,
) -> Result<(), NvStatus> {
    issue_mmu_invalidate(io, pdb_phys, replay)?;
    fb_flush(io)
}

/// Steps 1-4 of [`issue_mmu_replay`]: the invalidate with `replay`, done once the global ACK was seen. A cancel has
/// taken effect then: stock's cancel ends when the invalidate completed (`kgmmuFaultCancelIssueInvalidate_GP100` ->
/// `kgmmuCommitTlbInvalidate`, open-gpu-kernel-modules 580.178.04), whatever the FB flush after it returns.
fn issue_mmu_invalidate(
    io: &mut impl RegisterIo,
    pdb_phys: Option<u64>,
    replay: ReplayType,
) -> Result<(), NvStatus> {
    // 1. Wait for MMU invalidate FIFO space (`0x100c80 & 0x00ff_0000 != 0`).
    let mut fifo_ready = false;
    for _ in 0..10_000 {
        if (io.read32(MMU_INVALIDATE_STATUS)? & 0x00ff_0000) != 0 {
            fifo_ready = true;
            break;
        }
    }
    if !fifo_ready {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }

    // 2. Program PDB address (or 0 for ALL_PDB).
    let all_pdb = match pdb_phys {
        Some(pdb) => {
            let lo = (((pdb >> 12) as u32) << 4) | 0x2;
            let hi = ((pdb >> 40) & 0x000f_ffff) as u32;
            io.write32(MMU_INVALIDATE_PDB, lo)?;
            io.write32(MMU_INVALIDATE_UPPER, hi)?;
            false
        }
        None => {
            io.write32(MMU_INVALIDATE_PDB, 0)?;
            io.write32(MMU_INVALIDATE_UPPER, 0)?;
            true
        }
    };

    // 3. Trigger invalidate + replay with SYS_MEMBAR and global ACK.
    let trigger = encode_mmu_invalidate(true, all_pdb, replay, true, true);
    io.write32(MMU_INVALIDATE, trigger)?;

    // 4. Wait for global ACK (`0x100c80 & 0x8000 != 0`).
    let mut acked = false;
    for _ in 0..10_000 {
        if (io.read32(MMU_INVALIDATE_STATUS)? & 0x8000) != 0 {
            acked = true;
            break;
        }
    }
    if !acked {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }
    Ok(())
}

/// Step 5 of [`issue_mmu_replay`].
fn fb_flush(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    // 5. FB flush (`0x70000 = 1`, poll `& 3 == 0`).
    io.write32(FB_FLUSH_REG, 1)?;
    let mut flushed = false;
    for _ in 0..10_000 {
        if (io.read32(FB_FLUSH_REG)? & 3) == 0 {
            flushed = true;
            break;
        }
    }
    if !flushed {
        return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
    }

    Ok(())
}

/// One coalesced replayable fault entry representing one or more hardware faults on
/// the same `(inst_ptr, page_va)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoalescedFault {
    pub inst_aperture: InstAperture,
    pub inst_ptr: u64,
    pub page_va: u64,
    pub fault_type: u8,
    pub access_type: AccessType,
    pub access_type_mask: u8,
    pub engine_id: u16,
    pub client_id: u8,
    pub gpc_id: u8,
    pub is_fatal: bool,
    pub num_instances: u32,
}

impl CoalescedFault {
    pub const fn empty() -> Self {
        Self {
            inst_aperture: InstAperture::Video,
            inst_ptr: 0,
            page_va: 0,
            fault_type: 0,
            access_type: AccessType::Read,
            access_type_mask: 0,
            engine_id: 0,
            client_id: 0,
            gpc_id: 0,
            is_fatal: false,
            num_instances: 0,
        }
    }

    const fn from_packet(pkt: &FaultPacket) -> Self {
        Self {
            inst_aperture: pkt.inst_aperture,
            inst_ptr: pkt.inst_ptr,
            page_va: pkt.fault_addr & !0xfff,
            fault_type: pkt.fault_type,
            access_type: pkt.access_type,
            access_type_mask: access_type_mask_bit(pkt.access_type),
            engine_id: pkt.engine_id,
            client_id: pkt.client_id,
            gpc_id: pkt.gpc_id,
            is_fatal: is_fatal_fault_type(pkt.fault_type),
            num_instances: 1,
        }
    }
}

/// Summary of one `fetch_and_coalesce` pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchSummary {
    pub raw_fetched: u32,
    pub coalesced_count: usize,
    pub overflow_seen: bool,
    pub getptr_corrupted_seen: bool,
}

/// Action returned by the page mapper for a single coalesced fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultMapResult {
    /// Page was newly mapped into the GPU page table for `pdb_phys`.
    Mapped { pdb_phys: u64 },
    /// Page was already mapped (e.g. duplicate fault before previous replay landed).
    AlreadyMapped { pdb_phys: u64 },
    /// Fault cannot be serviced (unmapped address or fatal fault) and must be cancelled.
    Cancel,
}

/// Fault servicing strategy for ATS / unified-memory (`ZERO_FB`) GPUs.
///
/// Matches `uvm_ats_faults.c` (`service_ats_requests`): on integrated /
/// unified-memory GPUs (e.g. GB10 / DGX Spark) where residency is a CPU NUMA
/// node, populating the range in place preserves 2 MiB transparent huge pages
/// (THP) via `handle_mm_fault()` instead of splitting to 4 KiB order-0 pages
/// through `migrate_vma`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtsServiceMode {
    /// Populate the faulting range in place, preserving 2 MiB THP PMDs.
    PopulateInPlaceThp,
    /// Use the standard pageable migration path (discrete GPUs, non-CPU
    /// residency, or access-counter servicing).
    MigratePageable,
}

/// Selects the ATS fault-servicing mode for a single request.
#[inline]
pub const fn select_ats_service_mode(
    is_fault_service: bool,
    is_integrated_gpu: bool,
    residency_is_cpu: bool,
) -> AtsServiceMode {
    if is_fault_service && is_integrated_gpu && residency_is_cpu {
        AtsServiceMode::PopulateInPlaceThp
    } else {
        AtsServiceMode::MigratePageable
    }
}

/// Returns the 2 MiB-aligned base VA if `va` falls within a full 2 MiB-aligned
/// sub-range of `[range_base, range_base + range_pages * 4096)`, allowing a
/// single 2 MiB PMD/PDE0 mapping instead of 512 × 4 KiB PTEs.
#[inline]
pub const fn coalesce_2m_pmd_base(va: u64, range_base: u64, range_pages: u32) -> Option<u64> {
    const PAGE_4K: u64 = 4096;
    const PAGE_2M: u64 = 2 * 1024 * 1024;
    let range_end = range_base.saturating_add((range_pages as u64).saturating_mul(PAGE_4K));
    if va < range_base || va >= range_end {
        return None;
    }
    let aligned_va = va & !(PAGE_2M - 1);
    let aligned_end = aligned_va.saturating_add(PAGE_2M);
    if aligned_va >= range_base && aligned_end <= range_end {
        Some(aligned_va)
    } else {
        None
    }
}

/// Callback trait connecting `ReplayableFaultRing` to the UVM page-table tree.
pub trait FaultPageMapper {
    fn set_faulting_gpu(&mut self, _gpu_id: u32) {}
    fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult;
}

/// Compact identity of a cancelled replayable MMU fault awaiting RC recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CancelledFault {
    pub inst_ptr: u64,
    pub page_va: u64,
}

impl CancelledFault {
    pub const fn empty() -> Self {
        Self {
            inst_ptr: 0,
            page_va: 0,
        }
    }

    const fn to_coalesced(self) -> CoalescedFault {
        let mut fault = CoalescedFault::empty();
        fault.inst_ptr = self.inst_ptr;
        fault.page_va = self.page_va;
        fault.is_fatal = true;
        fault
    }
}

/// Capacity of the per-engine cancelled-fault recovery queue (`16 × 16 B = 256 B`).
/// `service_batch` caps hardware fetches to remaining queue capacity so no fault-buffer
/// entry is ever consumed without space to retain its recovery identity.
pub const MAX_QUEUED_CANCELLED_FAULTS: usize = 16;

/// Outcome of one `service_batch` pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceSummary {
    pub raw_fetched: u32,
    pub coalesced_count: u32,
    pub pages_mapped: u32,
    pub already_mapped: u32,
    pub cancelled: u32,
    pub replay_issued: ReplayType,
    pub first_cancelled: Option<CoalescedFault>,
}

/// Which registers and packets the ring has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RingModel {
    /// `0x100e38..0x100e48`, class `0xc369`.
    Gv100,
    /// `0x2a70..0x2a84`, class `0xb069` ([`gp100_fault_ring`]).
    Gp100,
}

/// [`ReplayableFaultRing::acked_cancel`]: a cancel the MMU acknowledged whose FB flush failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AckedCancel {
    /// The identities, after the ready ones, that waited for it then.
    covered: u8,
    /// The first identity it cancelled (`pending_first_cancelled`) was not in the queue then (a full queue held it
    /// only there), so only resync can hand it on.
    first_unqueued: bool,
}

/// Stateful replayable fault buffer ring consumer: GV100's ring after `enable`, Pascal's after
/// `enable_gp100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayableFaultRing {
    model: RingModel,
    pub enabled: bool,
    /// See [`Self::off_unconfirmed`].
    off_unconfirmed: bool,
    pub max_entries: u32,
    pub cached_get: u32,
    pub cached_put: u32,
    pub total_fetched: u64,
    pub total_coalesced: u64,
    pub total_pages_mapped: u64,
    pub total_replays: u64,
    pub total_cancels: u64,
    pub overflow_count: u64,
    /// Retained replay work when `issue_mmu_replay` times out after faults were
    /// already consumed from the hardware ring, so subsequent passes retry instead
    /// of dropping unreplayed or uncancelled faults.
    pub pending_replay_start: bool,
    pub pending_replay_pdb: Option<u64>,
    pub pending_replay_multi_pdb: bool,
    pub pending_cancel_global: bool,
    pub pending_cancel_count: u32,
    pub pending_first_cancelled: Option<CoalescedFault>,
    /// The owed cancel was acknowledged (it took effect) and only the FB flush after it failed. Those identities are
    /// handed to RC recovery even when the ring is given back before the flush is retried ([`Self::resync`]);
    /// identities queued later were not covered by it.
    acked_cancel: Option<AckedCancel>,
    /// Retained hardware `GET(1)` write when a checked BAR0 `write_get` fails after ring
    /// slots were already consumed (`VALID` cleared); retried before the next pass finishes
    /// so fetched fatal/serviceable entries are never dropped.
    pub pending_get_sync: bool,
    /// A give-back ([`Self::resync`]) whose register reads failed: the ring is serviced only once the hardware GET and
    /// PUT were read, retried before each pass.
    pub needs_resync: bool,
    /// The GET the hardware is known to hold: read at enable and resync, or last written. While a GET write is owed
    /// ([`Self::pending_get_sync`]) it is where the hardware still points, the oldest slot this servicer consumed
    /// without publishing; a give-back that finds GET there keeps the write.
    pub hw_get: u32,
    /// Per-engine ring queue of distinct cancelled fault identities retained until RC
    /// recovery consumes them: indices `0..cancelled_ready_len` have completed hardware
    /// `REPLAY_CANCEL_GLOBAL`; `cancelled_ready_len..cancelled_len` await cancel flush.
    cancelled_queue: [CancelledFault; MAX_QUEUED_CANCELLED_FAULTS],
    cancelled_head: u8,
    cancelled_len: u8,
    cancelled_ready_len: u8,
}

impl Default for ReplayableFaultRing {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayableFaultRing {
    pub const fn new() -> Self {
        Self {
            model: RingModel::Gv100,
            enabled: false,
            off_unconfirmed: false,
            max_entries: 0,
            cached_get: 0,
            cached_put: 0,
            total_fetched: 0,
            total_coalesced: 0,
            total_pages_mapped: 0,
            total_replays: 0,
            total_cancels: 0,
            overflow_count: 0,
            pending_replay_start: false,
            pending_replay_pdb: None,
            pending_replay_multi_pdb: false,
            pending_cancel_global: false,
            pending_cancel_count: 0,
            pending_first_cancelled: None,
            acked_cancel: None,
            pending_get_sync: false,
            needs_resync: false,
            hw_get: 0,
            cancelled_queue: [CancelledFault::empty(); MAX_QUEUED_CANCELLED_FAULTS],
            cancelled_head: 0,
            cancelled_len: 0,
            cancelled_ready_len: 0,
        }
    }

    fn record_pending_replay_pdb(&mut self, pdb_phys: Option<u64>, multi_pdb: bool) {
        if multi_pdb || pdb_phys.is_none() {
            self.pending_replay_multi_pdb = true;
            self.pending_replay_pdb = None;
        } else if let Some(pdb) = pdb_phys {
            if !self.pending_replay_multi_pdb {
                match self.pending_replay_pdb {
                    None => self.pending_replay_pdb = Some(pdb),
                    Some(prev) if prev != pdb => {
                        self.pending_replay_multi_pdb = true;
                        self.pending_replay_pdb = None;
                    }
                    _ => {}
                }
            }
        }
    }

    fn clear_pending_replay_start(&mut self) {
        self.pending_replay_start = false;
        self.pending_replay_pdb = None;
        self.pending_replay_multi_pdb = false;
    }

    pub fn clear_pending_cancel(&mut self) {
        self.pending_cancel_global = false;
        self.pending_cancel_count = 0;
        self.pending_first_cancelled = None;
        self.acked_cancel = None;
        self.cancelled_head = 0;
        self.cancelled_len = 0;
        self.cancelled_ready_len = 0;
    }

    /// Resets all software state to match [`Self::new`] in place, avoiding large
    /// aggregate zero-stores that LLVM can lower to `memset`/`memcpy` in kernel builds.
    pub fn reset(&mut self) {
        self.enabled = false;
        self.max_entries = 0;
        self.cached_get = 0;
        self.cached_put = 0;
        self.total_fetched = 0;
        self.total_coalesced = 0;
        self.total_pages_mapped = 0;
        self.total_replays = 0;
        self.total_cancels = 0;
        self.overflow_count = 0;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
        self.pending_get_sync = false;
        for slot in &mut self.cancelled_queue {
            slot.inst_ptr = core::hint::black_box(0);
            slot.page_va = core::hint::black_box(0);
        }
    }

    /// Remaining free slots in the cancelled-fault recovery queue.
    #[inline]
    pub fn free_cancel_slots(&self) -> usize {
        MAX_QUEUED_CANCELLED_FAULTS.saturating_sub(usize::from(self.cancelled_len))
    }

    /// True when at least one already-cancelled fault identity is queued for RC recovery.
    #[inline]
    pub fn has_ready_cancelled(&self) -> bool {
        self.cancelled_ready_len > 0
    }

    fn contains_cancelled(&self, fault: &CoalescedFault, limit: usize) -> bool {
        let head = usize::from(self.cancelled_head);
        for offset in 0..limit {
            let slot = self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS];
            if slot.inst_ptr == fault.inst_ptr && slot.page_va == fault.page_va {
                return true;
            }
        }
        false
    }

    fn enqueue_cancelled(&mut self, fault: &CoalescedFault) -> bool {
        let len = usize::from(self.cancelled_len);
        if self.contains_cancelled(fault, len) {
            return true;
        }
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        let head = usize::from(self.cancelled_head);
        let tail = (head + len) % MAX_QUEUED_CANCELLED_FAULTS;
        self.cancelled_queue[tail] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.cancelled_len = (len + 1) as u8;
        true
    }

    /// Whether a cancelled fault of a channel that `is_member` accepts still waits for its recovery.
    /// One whose cancel the GPU did not confirm does not count: its recovery may never come.
    pub fn has_cancelled(&self, is_member: &dyn Fn(u64) -> bool) -> bool {
        let head = usize::from(self.cancelled_head);
        (0..usize::from(self.cancelled_ready_len))
            .map(|offset| {
                self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS].inst_ptr
            })
            .any(|inst| inst != 0 && is_member(inst))
    }

    /// Scrubs any queued or pending cancelled fault referencing `inst_ptr` before that
    /// channel's instance block is returned to the free pool. Preserves `page_va` with
    /// `inst_ptr = 0` so the fault is still reported as unattributable instead of being
    /// silently dropped or misattributed to a successor channel reusing the instance block.
    pub fn invalidate_cancelled_inst(&mut self, inst_ptr: u64) {
        if inst_ptr == 0 {
            return;
        }
        let len = usize::from(self.cancelled_len);
        let head = usize::from(self.cancelled_head);
        for offset in 0..len {
            let slot = &mut self.cancelled_queue[(head + offset) % MAX_QUEUED_CANCELLED_FAULTS];
            if slot.inst_ptr == inst_ptr {
                slot.inst_ptr = 0;
            }
        }
        if let Some(ref mut first) = self.pending_first_cancelled
            && first.inst_ptr == inst_ptr
        {
            first.inst_ptr = 0;
        }
    }

    /// Scrubs unread valid hardware ring entries referencing `inst_ptr` before that channel's
    /// instance block is returned to the free pool. Preserves `VALID`, aperture bits, and
    /// `fault_addr` while clearing the instance address to `0` AND marking `fault_type` fatal
    /// (`1 = PDE_SIZE`) so a retired channel's delayed nonfatal packet can never enter
    /// `FaultPageMapper` and modify another client's GPU page tables; instead
    /// `service_batch_with_cancel_delivery` consumes it without a cancel or a report.
    pub fn invalidate_unread_ring_inst(&self, ring: &mut [[u32; 8]], inst_ptr: u64) {
        if inst_ptr == 0 || !self.enabled || self.max_entries == 0 {
            return;
        }
        let limit = (self.max_entries as usize).min(ring.len());
        for slot in &mut ring[..limit] {
            if !FaultPacket::is_valid_raw(slot) {
                continue;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            let w0 = slot[0];
            let w1 = slot[1];
            let pkt_inst = (u64::from(w1) << 32) | u64::from(w0 & !0xfff);
            if pkt_inst == inst_ptr {
                slot[0] = w0 & 0xfff;
                slot[1] = 0;
                // Mark fatal (`is_fatal_fault_type(SCRUBBED_FAULT_TYPE) == true`) while
                // preserving VALID (bit 31) and all other packet metadata bits.
                slot[7] = (slot[7] & !0x1f) | SCRUBBED_FAULT_TYPE as u32;
            }
        }
    }

    /// Before the channel of `inst_ptr` starts again after a confirmed stop. Its unread packets are from
    /// before, and the GPU has no fault of it left to replay or cancel. Queues each fatal one without its
    /// channel, so that it is reported as unattributable, then scrubs them all. `unqueued` gets a fatal packet
    /// for which the queue has no room, once for packets of one page in a row. Returns how many of the others
    /// there are: they ask for a page that the stopped run no longer needs.
    pub fn end_unread_ring_inst(
        &mut self,
        ring: &mut [[u32; 8]],
        inst_ptr: u64,
        mut unqueued: impl FnMut(&[u32; 8]),
    ) -> u32 {
        if inst_ptr == 0 || !self.enabled {
            return 0;
        }
        let mut dropped = 0;
        let mut last = None;
        let limit = (self.max_entries as usize).min(ring.len());
        for slot in &ring[..limit] {
            if !FaultPacket::is_valid_raw(slot) {
                continue;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            let instance = (u64::from(slot[1]) << 32) | u64::from(slot[0] & !0xfff);
            if instance == inst_ptr {
                let mut fault = CoalescedFault::empty();
                fault.page_va = (u64::from(slot[3]) << 32) | u64::from(slot[2] & !0xfff);
                if !is_fatal_fault_type((slot[7] & 0x1f) as u8) {
                    dropped += 1;
                } else if !self.requeue_ready_cancelled(fault)
                    && last.replace(fault.page_va) != Some(fault.page_va)
                {
                    unqueued(slot);
                }
            }
        }
        self.invalidate_unread_ring_inst(ring, inst_ptr);
        dropped
    }

    /// The oldest identity whose cancel completed, for RC recovery. It is the owed cancel's first one too when the same
    /// fault came back before this (the queue holds an identity once): RC recovery gets it once, not again from
    /// [`Self::pending_first_cancelled`] when that cancel's flush completes or the ring is given back.
    fn pop_ready_cancelled(&mut self) -> Option<CoalescedFault> {
        if self.cancelled_ready_len == 0 || self.cancelled_len == 0 {
            return None;
        }
        let head = usize::from(self.cancelled_head);
        let entry = self.cancelled_queue[head];
        self.cancelled_head = ((head + 1) % MAX_QUEUED_CANCELLED_FAULTS) as u8;
        self.cancelled_len -= 1;
        self.cancelled_ready_len -= 1;
        if self
            .pending_first_cancelled
            .is_some_and(|f| f.inst_ptr == entry.inst_ptr && f.page_va == entry.page_va)
        {
            self.pending_first_cancelled = None;
        }
        Some(entry.to_coalesced())
    }

    /// Re-inserts a ready cancelled fault at the front of the queue (for example when RC
    /// recovery could not quiesce the GPU's IRQ line and requested a retry on the next tick).
    pub fn requeue_ready_cancelled(&mut self, fault: CoalescedFault) -> bool {
        let ready = usize::from(self.cancelled_ready_len);
        if self.contains_cancelled(&fault, ready) {
            return true;
        }
        let len = usize::from(self.cancelled_len);
        if len >= MAX_QUEUED_CANCELLED_FAULTS {
            return false;
        }
        let head = usize::from(self.cancelled_head);
        let new_head = (head + MAX_QUEUED_CANCELLED_FAULTS - 1) % MAX_QUEUED_CANCELLED_FAULTS;
        self.cancelled_head = new_head as u8;
        self.cancelled_queue[new_head] = CancelledFault {
            inst_ptr: fault.inst_ptr,
            page_va: fault.page_va,
        };
        self.cancelled_len = (len + 1) as u8;
        self.cancelled_ready_len = self.cancelled_ready_len.saturating_add(1);
        true
    }

    /// Issues the replay still owed (`pending_replay_start`), if any: [`ReplayType::Start`] when it went out.
    fn issue_pending_replay(&mut self, io: &mut impl RegisterIo) -> Result<ReplayType, NvStatus> {
        if !self.pending_replay_start {
            return Ok(ReplayType::None);
        }
        // Pascal's MMU drops a replay that names a PDB outside its PDB_ID cache (NVIDIA's
        // `uvm_pascal_host.c`), so it gets one for all PDBs, as in nouveau's
        // `gp100_vmm_fault_replay`. That also needs no aperture for a PDB in video memory.
        let target_pdb = if self.pending_replay_multi_pdb || self.model == RingModel::Gp100 {
            None
        } else {
            self.pending_replay_pdb
        };
        issue_mmu_replay(io, target_pdb, ReplayType::Start)?;
        self.clear_pending_replay_start();
        self.total_replays = self.total_replays.saturating_add(1);
        Ok(ReplayType::Start)
    }

    /// Retries any retained MMU replay/cancel operations from a prior timeout,
    /// returning `(replay_issued, cancelled_count, first_cancelled)` once completed.
    /// When `deliver_cancelled` is `false`, newly flushed cancelled identities remain
    /// ready in the queue without being popped.
    fn flush_pending_replays(
        &mut self,
        io: &mut impl RegisterIo,
        deliver_cancelled: bool,
    ) -> Result<(ReplayType, u32, Option<CoalescedFault>), NvStatus> {
        let mut issued = self.issue_pending_replay(io)?;
        let mut cancelled = 0u32;
        let mut first_cancelled = None;
        if self.pending_cancel_global {
            issue_mmu_invalidate(io, None, ReplayType::CancelGlobal)?;
            let queued = usize::from(self.cancelled_len);
            self.acked_cancel = Some(AckedCancel {
                covered: self.cancelled_len - self.cancelled_ready_len,
                first_unqueued: self
                    .pending_first_cancelled
                    .is_some_and(|f| !self.contains_cancelled(&f, queued)),
            });
            fb_flush(io)?;
            self.acked_cancel = None;
            cancelled = self.pending_cancel_count;
            let fallback_first = self.pending_first_cancelled.take();
            self.pending_cancel_global = false;
            self.pending_cancel_count = 0;
            self.cancelled_ready_len = self.cancelled_len;
            if deliver_cancelled {
                first_cancelled = self.pop_ready_cancelled().or(fallback_first);
            }
            self.total_cancels = self.total_cancels.saturating_add(1);
            if issued == ReplayType::None {
                issued = ReplayType::CancelGlobal;
            }
        }
        Ok((issued, cancelled, first_cancelled))
    }

    /// Flushes pending MMU replay/cancel work and, when `deliver_cancelled` is `true`,
    /// pops one ready cancelled identity. If a newer replay/cancel flush fails while an
    /// earlier already-flushed cancellation is ready, delivers that ready identity instead
    /// of withholding it behind the newer error (retaining the pending flush for retry).
    fn finish_service_flush(
        &mut self,
        io: &mut impl RegisterIo,
        deliver_cancelled: bool,
    ) -> Result<(ReplayType, u32, Option<CoalescedFault>), NvStatus> {
        let mut get_sync_err: Option<NvStatus> = None;
        if self.pending_get_sync {
            match self.write_get(io, self.cached_get) {
                Ok(()) => {
                    self.pending_get_sync = false;
                    self.hw_get = self.cached_get;
                }
                Err(err) => get_sync_err = Some(err),
            }
        }
        let replays_before = self.total_replays;
        let (replay_issued, cancelled, flushed_cancelled) =
            if self.pending_replay_start || self.pending_cancel_global {
                match self.flush_pending_replays(io, deliver_cancelled) {
                    Ok(res) => res,
                    Err(err) => {
                        if deliver_cancelled && self.has_ready_cancelled() {
                            let issued = if self.total_replays != replays_before {
                                ReplayType::Start
                            } else {
                                ReplayType::None
                            };
                            return Ok((issued, 0, self.pop_ready_cancelled()));
                        }
                        return Err(err);
                    }
                }
            } else {
                (ReplayType::None, 0, None)
            };
        let first_cancelled = flushed_cancelled.or_else(|| {
            if deliver_cancelled {
                self.pop_ready_cancelled()
            } else {
                None
            }
        });
        if let Some(err) = get_sync_err
            && first_cancelled.is_none()
            && replay_issued == ReplayType::None
        {
            return Err(err);
        }
        Ok((replay_issued, cancelled, first_cancelled))
    }

    /// A hardware disable failed or was deferred. The ring is not in
    /// use, but the hardware may still write to its memory, which must stay until a `disable` succeeds.
    /// Until then the ring does not start again.
    pub const fn off_unconfirmed(&self) -> bool {
        self.off_unconfirmed
    }

    /// Stops software servicing while PCI access is blocked. Keep the allocation until
    /// hardware disable succeeds or DMA is permanently contained.
    pub fn defer_disable(&mut self) {
        self.off_unconfirmed |= core::mem::take(&mut self.enabled);
    }

    /// The device was removed and can do no DMA any more, so nobody writes to the ring.
    pub fn device_removed(&mut self) {
        self.enabled = false;
        self.off_unconfirmed = false;
    }

    /// Initializes the ring software state and enables the hardware fault buffer. After an error it is
    /// disabled again, unless [`Self::off_unconfirmed`] says otherwise.
    pub fn enable(
        &mut self,
        io: &mut impl RegisterIo,
        phys_addr: u64,
        max_entries: u32,
        enable_hub_intr: bool,
    ) -> Result<u32, NvStatus> {
        if (phys_addr & 0xfff) != 0 || max_entries == 0 || max_entries > PTR_MASK {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.select(RingModel::Gv100)?;
        let started = enable_replayable_fault_buffer(io, phys_addr, max_entries, enable_hub_intr)
            .and_then(|rb| Ok((rb, read_get(io)?, read_put(io)?.index)));
        let (rb, get, put) = self.undo_failed(io, started)?;
        self.start(max_entries, get, put);
        Ok(rb)
    }

    /// Like [`Self::enable`] for Pascal's ring. `bar2_va` is the ring's address in BAR2 and
    /// `ring_entries` its size, which must be [`gp100_fault_ring::hardware_entries`].
    pub fn enable_gp100(
        &mut self,
        io: &mut impl RegisterIo,
        bar2_va: u64,
        ring_entries: u32,
        enable_intr: bool,
    ) -> Result<(), NvStatus> {
        gp100_fault_ring::check(io, bar2_va, ring_entries)?;
        self.select(RingModel::Gp100)?;
        let started = gp100_fault_ring::start(io, bar2_va, ring_entries, enable_intr);
        let index = self.undo_failed(io, started)?;
        self.start(ring_entries, index, index);
        Ok(())
    }

    /// Sets the registers of a start that comes next, and of the `disable` that undoes it.
    fn select(&mut self, model: RingModel) -> Result<(), NvStatus> {
        if self.off_unconfirmed {
            return Err(INVALID_STATE);
        }
        self.model = model;
        Ok(())
    }

    fn undo_failed<T>(
        &mut self,
        io: &mut impl RegisterIo,
        started: Result<T, NvStatus>,
    ) -> Result<T, NvStatus> {
        if started.is_err() {
            // `off_unconfirmed` keeps the result.
            let _ = self.disable(io);
        }
        started
    }

    fn start(&mut self, max_entries: u32, get: u32, put: u32) {
        self.enabled = true;
        self.max_entries = max_entries;
        self.cached_get = get;
        self.cached_put = put;
        self.hw_get = get;
        self.pending_get_sync = false;
        self.needs_resync = false;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
    }

    fn read_put(&self, io: &mut impl RegisterIo) -> Result<PutStatus, NvStatus> {
        match self.model {
            RingModel::Gv100 => read_put(io),
            RingModel::Gp100 => gp100_fault_ring::read_put(io, self.max_entries),
        }
    }

    fn write_get(&self, io: &mut impl RegisterIo, index: u32) -> Result<(), NvStatus> {
        match self.model {
            RingModel::Gv100 => write_get(io, index, true),
            RingModel::Gp100 => gp100_fault_ring::write_get(io, index),
        }
    }

    /// Hands the ring to another servicer (stock nvidia-uvm.ko's `nvUvmInterfaceOwnPageFaultIntr(TRUE)`, which then
    /// reads GET and PUT, `uvm_gpu_replayable_faults.c:128-129`). The GET this servicer owes for packets it consumed
    /// is written first, so the other servicer starts behind no slot whose `VALID` was cleared here, and a replay
    /// still owed is issued (it only retries stalled accesses, which then fault into the other servicer's ring). A
    /// cancel still owed is not issued: `REPLAY_CANCEL_GLOBAL` names no PDB and no address, so at the take it could
    /// cancel faults the other servicer has to answer. It waits for [`Self::resync`], which turns it into a replay;
    /// its identities stay queued for RC recovery, and its faults stay stalled until the replay or the other
    /// servicer's next one. While an earlier give-back is still unsettled ([`Self::needs_resync`]) nothing is done: the
    /// GET and the replay owed are from before that earlier hand-over, and the other servicer may have moved GET since.
    ///
    /// Fails, with the ring still this servicer's, when the owed GET cannot be written: stock nvidia-uvm.ko reads GET
    /// after the take (`fault_buffer_reinit_replayable_faults`, `uvm_gpu_replayable_faults.c:218`) and its fetch spins
    /// on an entry that is not valid (`fetch_fault_buffer_entries`, `:877`), so it would wait forever at a slot whose
    /// `VALID` was cleared here. It fails the same way when the owed replay cannot be issued, after the GET went out:
    /// the accesses it was for faulted into this servicer's ring, which consumed their packets, so they stay stalled
    /// until a replay, and the other servicer receives the ring and its cursors but not that obligation. The replay
    /// stays owed and the next pass here issues it. The caller refuses the take, which stock handles
    /// (`uvm_gpu_replayable_faults.c:188-193`).
    pub fn hand_over(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if !self.enabled || self.max_entries == 0 || self.needs_resync {
            return Ok(());
        }
        if self.pending_get_sync {
            self.write_get(io, self.cached_get)?;
            self.pending_get_sync = false;
            self.hw_get = self.cached_get;
        }
        self.issue_pending_replay(io)?;
        Ok(())
    }

    /// Takes the ring back after another servicer had it (stock nvidia-uvm.ko between
    /// `nvUvmInterfaceOwnPageFaultIntr(TRUE)` and `(FALSE)`): GET and PUT are read again as
    /// stock's `fault_buffer_init_replayable_faults` reads them when it starts servicing
    /// (`uvm_gpu_replayable_faults.c:128-129`). A read that fails, an all-ones word (a GPU off the bus) or a cursor
    /// outside the ring keeps the resync owed ([`Self::needs_resync`]) and the ring is not serviced until it succeeds.
    /// The packets the other servicer consumed are behind the hardware GET and are not read again. A GET write still
    /// owed is kept only when GET is where this servicer left it ([`Self::hw_get`]); otherwise the other servicer moved
    /// past it and the write would move GET back. A cancel left from before the hand-over ([`Self::hand_over`] leaves
    /// every owed cancel) is not issued: a global cancel now would hit whatever faults the other servicer left
    /// stalled. A replay is issued in its place
    /// (it only retries stalled accesses): a fault it was for that is still stalled faults again and is serviced here,
    /// and cancelled with the faults of this ownership if it is still fatal. The identities that waited for the
    /// abandoned cancel are dropped, not handed to RC recovery: RC is told only of a cancel the hardware completed
    /// (it then skips its own MMU cancel), and an access still fatal reaches it again through that later cancel.
    /// Identities whose cancel completed before the hand-over stay queued for RC recovery, and so do those of a cancel
    /// the MMU acknowledged whose FB flush failed ([`Self::acked_cancel`]): it took effect, so the accesses it removed
    /// fault no more and only RC can report them; identities queued after it are dropped as above.
    pub fn resync(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        if !self.enabled || self.max_entries == 0 {
            self.needs_resync = false;
            return Ok(());
        }
        self.needs_resync = true;
        let (get, put) = self.read_cursors(io)?;
        if !(self.pending_get_sync && get == self.hw_get) {
            self.cached_get = get;
            self.pending_get_sync = false;
        }
        self.hw_get = get;
        self.cached_put = put;
        if self.pending_cancel_global {
            // an acknowledged cancel took effect: what waited for it then goes to RC recovery, as a completed cancel's
            // identities do; the rest is dropped
            let fallback_first = self.pending_first_cancelled.take();
            let acked = self.acked_cancel.take();
            if let Some(a) = acked {
                let waiting = self.cancelled_len - self.cancelled_ready_len;
                self.cancelled_ready_len += a.covered.min(waiting);
            }
            self.cancelled_len = self.cancelled_ready_len;
            // the identity a full queue held only here, as `flush_pending_replays` delivers it: not one the queue held
            // at the acknowledgement, which may have gone to RC recovery since (the fallback itself is delivered only
            // by a flush that completed, which clears it)
            if let Some(first) = fallback_first.filter(|_| {
                acked.is_some_and(|a| a.first_unqueued) && self.cancelled_ready_len == 0
            }) {
                self.requeue_ready_cancelled(first);
            }
            self.pending_cancel_global = false;
            self.pending_cancel_count = 0;
            self.record_pending_replay_pdb(None, true);
            self.pending_replay_start = true;
        }
        self.needs_resync = false;
        Ok(())
    }

    /// A pass that cannot read the ring (a resync still owed) still hands RC recovery one identity whose cancel the
    /// hardware already completed; it touches no register.
    pub fn take_ready_cancelled(&mut self, deliver_cancelled: bool) -> Option<ServiceSummary> {
        if !deliver_cancelled {
            return None;
        }
        let first_cancelled = self.pop_ready_cancelled()?;
        Some(ServiceSummary {
            raw_fetched: 0,
            coalesced_count: 0,
            pages_mapped: 0,
            already_mapped: 0,
            cancelled: 0,
            replay_issued: ReplayType::None,
            first_cancelled: Some(first_cancelled),
        })
    }

    /// GET and PUT as [`Self::resync`] reads them, without the flags, which stay for the next fetch: on GV100 an
    /// all-ones word (a GPU off the bus) is refused, on Pascal a PRI error; a cursor outside the ring is refused on
    /// both.
    fn read_cursors(&self, io: &mut impl RegisterIo) -> Result<(u32, u32), NvStatus> {
        match self.model {
            RingModel::Gv100 => {
                let raw_get = io.read32(FAULT_BUFFER_GET)?;
                let raw_put = io.read32(FAULT_BUFFER_PUT)?;
                let get = raw_get & PTR_MASK;
                let put = raw_put & PTR_MASK;
                if raw_get == u32::MAX
                    || raw_put == u32::MAX
                    || get >= self.max_entries
                    || put >= self.max_entries
                {
                    return Err(INVALID_STATE);
                }
                Ok((get, put))
            }
            RingModel::Gp100 => gp100_fault_ring::read_cursors(io, self.max_entries),
        }
    }

    /// Disables the hardware fault buffer and resets software enable state. When this fails, the
    /// hardware may still write to the ring ([`Self::off_unconfirmed`]).
    pub fn disable(&mut self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        self.enabled = false;
        self.pending_get_sync = false;
        self.needs_resync = false;
        self.clear_pending_replay_start();
        self.clear_pending_cancel();
        let disabled = match self.model {
            RingModel::Gv100 => disable_replayable_fault_buffer(io),
            RingModel::Gp100 => gp100_fault_ring::disable(io),
        };
        self.off_unconfirmed = disabled.is_err();
        disabled
    }

    /// Checks whether replayable faults are pending (`uvm_parent_gpu_replayable_faults_pending`,
    /// `uvm_gpu_replayable_faults.c:318-342`):
    /// 0. Retained unreplayed/uncancelled work or deferred GET sync from a prior BAR0 error
    /// 1. Fast path 1: `cached_get != cached_put`
    /// 2. Fast path 2: `VALID` bit set on `ring[cached_get]`
    /// 3. Slow path: read hardware `PUT(1)` over BAR0 and update `cached_put`.
    pub fn has_pending_faults(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &[[u32; 8]],
    ) -> Result<bool, NvStatus> {
        if !self.enabled || self.max_entries == 0 || (self.max_entries as usize) > ring.len() {
            return Ok(false);
        }
        if self.pending_get_sync
            || self.pending_replay_start
            || self.pending_cancel_global
            || self.cancelled_ready_len > 0
        {
            return Ok(true);
        }
        if self.cached_get != self.cached_put {
            return Ok(true);
        }
        let idx = self.cached_get as usize;
        if idx < ring.len() && FaultPacket::is_valid_raw(&ring[idx]) {
            return Ok(true);
        }
        let put = self.read_put(io)?;
        if put.overflow {
            self.overflow_count = self.overflow_count.saturating_add(1);
        }
        self.cached_put = put.index % self.max_entries;
        Ok(self.cached_get != self.cached_put)
    }

    /// Fetches up to `out_batch.len()` coalesced faults (or at most `max_raw` raw entries)
    /// from the hardware ring, clears each entry's `VALID` bit, coalesces duplicates on
    /// `(inst_ptr, page_va)` keeping the most intrusive access type, and updates hardware `GET(1)`.
    pub fn fetch_and_coalesce(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        out_batch: &mut [CoalescedFault],
        max_raw: u32,
    ) -> Result<FetchSummary, NvStatus> {
        self.fetch_and_coalesce_inner(io, ring, out_batch, max_raw, false)
    }

    fn fetch_and_coalesce_inner(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        out_batch: &mut [CoalescedFault],
        max_raw: u32,
        defer_get_write_err: bool,
    ) -> Result<FetchSummary, NvStatus> {
        if !self.enabled
            || self.max_entries == 0
            || (self.max_entries as usize) > ring.len()
            || out_batch.is_empty()
        {
            return Ok(FetchSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                overflow_seen: false,
                getptr_corrupted_seen: false,
            });
        }

        let mut overflow_seen = false;
        let mut getptr_corrupted_seen = false;

        if self.cached_get == self.cached_put {
            let put = self.read_put(io)?;
            overflow_seen = put.overflow;
            getptr_corrupted_seen = put.getptr_corrupted;
            if overflow_seen {
                self.overflow_count = self.overflow_count.saturating_add(1);
            }
            self.cached_put = put.index % self.max_entries;
        }

        let mut get = self.cached_get;
        let put = self.cached_put;
        let mut raw_fetched = 0u32;
        let mut coalesced_count = 0usize;

        while get != put && raw_fetched < max_raw {
            let slot = &mut ring[get as usize];
            if !FaultPacket::is_valid_raw(slot) {
                // Hardware may still be completing the PCIe write for this slot.
                // Match `FAULT_FETCH_MODE_BATCH_READY`: stop and service what we have.
                break;
            }
            let pkt = match self.model {
                RingModel::Gv100 => FaultPacket::decode(slot),
                RingModel::Gp100 => FaultPacket::decode_b069(slot),
            };
            FaultPacket::clear_valid_raw(slot);

            let candidate = CoalescedFault::from_packet(&pkt);
            let mut merged = false;
            if !candidate.is_fatal {
                for existing in out_batch[..coalesced_count].iter_mut() {
                    if (existing.page_va == candidate.page_va)
                        & (existing.inst_ptr == candidate.inst_ptr)
                        & !existing.is_fatal
                    {
                        existing.access_type_mask |= candidate.access_type_mask;
                        existing.num_instances = existing.num_instances.saturating_add(1);
                        if access_intrusiveness(candidate.access_type)
                            > access_intrusiveness(existing.access_type)
                        {
                            existing.access_type = candidate.access_type;
                        }
                        merged = true;
                        break;
                    }
                }
            }

            if !merged {
                if coalesced_count >= out_batch.len() {
                    // Restore VALID bit is not possible cleanly; instead we check capacity
                    // before consuming if out_batch is full — wait: check before decoding below.
                    break;
                }
                out_batch[coalesced_count] = candidate;
                coalesced_count += 1;
            }

            raw_fetched += 1;
            get += 1;
            if get >= self.max_entries {
                get = 0;
            }

            // If `out_batch` is now completely full, stop fetching so the next entry
            // stays unread with its VALID bit intact for the next pass.
            if coalesced_count == out_batch.len() {
                break;
            }
        }

        if raw_fetched > 0 || overflow_seen || getptr_corrupted_seen {
            self.cached_get = get;
            if let Err(err) = self.write_get(io, get) {
                self.pending_get_sync = true;
                if !defer_get_write_err || raw_fetched == 0 {
                    return Err(err);
                }
            } else {
                self.pending_get_sync = false;
                self.hw_get = get;
            }
        }

        self.total_fetched = self.total_fetched.saturating_add(u64::from(raw_fetched));
        self.total_coalesced = self.total_coalesced.saturating_add(coalesced_count as u64);

        Ok(FetchSummary {
            raw_fetched,
            coalesced_count,
            overflow_seen,
            getptr_corrupted_seen,
        })
    }

    /// End-to-end fault service pass:
    /// 1. Fetches & coalesces a batch of replayable faults from the hardware ring.
    /// 2. Maps each serviceable faulting page via `mapper`.
    /// 3. Flushes the GPU TLB and issues `REPLAY_START` (`0x100cbc`) — or
    ///    `REPLAY_CANCEL_GLOBAL` if any unserviceable/fatal fault must be cancelled.
    pub fn service_batch(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        scratch: &mut [CoalescedFault],
        mapper: &mut impl FaultPageMapper,
    ) -> Result<ServiceSummary, NvStatus> {
        self.service_batch_with_cancel_delivery(io, ring, scratch, mapper, true)
    }

    /// Like [`Self::service_batch`], but only pops one ready cancelled fault into
    /// `ServiceSummary::first_cancelled` when `deliver_cancelled` is `true`. Engines called
    /// with `deliver_cancelled == false` still fetch, map, and replay new faults whenever
    /// their cancelled-fault queue has spare capacity, keeping multi-GPU progress independent
    /// of another GPU's cancellation backlog.
    pub fn service_batch_with_cancel_delivery(
        &mut self,
        io: &mut impl RegisterIo,
        ring: &mut [[u32; 8]],
        scratch: &mut [CoalescedFault],
        mapper: &mut impl FaultPageMapper,
        deliver_cancelled: bool,
    ) -> Result<ServiceSummary, NvStatus> {
        // Never consume more distinct hardware faults than remaining cancelled-queue slots so
        // every cancelled fault identity is guaranteed to reach RC recovery even if every entry
        // in the batch cancels or the hardware cancel flush times out.
        let free_slots = self.free_cancel_slots();
        let fetched = if free_slots == 0 {
            FetchSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                overflow_seen: false,
                getptr_corrupted_seen: false,
            }
        } else {
            let fetch_cap = scratch.len().min(free_slots);
            let max_raw = (fetch_cap as u32).saturating_mul(8).max(16);
            match self.fetch_and_coalesce_inner(io, ring, &mut scratch[..fetch_cap], max_raw, true)
            {
                Ok(summary) => summary,
                Err(err) => {
                    // Deliver any already-flushed ready cancelled fault even when the next
                    // hardware PUT/GET BAR0 access fails, keeping all unfinished MMU work intact.
                    if deliver_cancelled && self.has_ready_cancelled() {
                        return Ok(ServiceSummary {
                            raw_fetched: 0,
                            coalesced_count: 0,
                            pages_mapped: 0,
                            already_mapped: 0,
                            cancelled: 0,
                            replay_issued: ReplayType::None,
                            first_cancelled: self.pop_ready_cancelled(),
                        });
                    }
                    return Err(err);
                }
            }
        };
        if fetched.raw_fetched == 0 {
            let (replay_issued, cancelled, first_cancelled) =
                self.finish_service_flush(io, deliver_cancelled)?;
            return Ok(ServiceSummary {
                raw_fetched: 0,
                coalesced_count: 0,
                pages_mapped: 0,
                already_mapped: 0,
                cancelled,
                replay_issued,
                first_cancelled,
            });
        }

        let mut pages_mapped = 0u32;
        let mut already_mapped = 0u32;
        let mut cancelled = 0u32;
        let mut first_cancelled: Option<CoalescedFault> = None;
        let mut single_pdb: Option<u64> = None;
        let mut multi_pdb = false;

        for fault in &scratch[..fetched.coalesced_count] {
            // An entry scrubbed by `invalidate_unread_ring_inst`: its channel is gone, so the GPU
            // has no fault left to cancel for it. `REPLAY_CANCEL_GLOBAL` has no target and would
            // cancel the serviceable faults of every other context instead. A fatal packet with
            // instance 0 and another fault type did not come from the scrub: it is cancelled.
            if fault.inst_ptr == 0 && fault.fault_type == SCRUBBED_FAULT_TYPE {
                continue;
            }
            if fault.is_fatal {
                cancelled += 1;
                if first_cancelled.is_none() {
                    first_cancelled = Some(*fault);
                }
                let _ = self.enqueue_cancelled(fault);
                continue;
            }
            match mapper.map_fault_page(fault) {
                FaultMapResult::Mapped { pdb_phys } => {
                    pages_mapped += 1;
                    if pdb_phys == 0 {
                        multi_pdb = true;
                    } else {
                        match single_pdb {
                            None => single_pdb = Some(pdb_phys),
                            Some(prev) if prev != pdb_phys => multi_pdb = true,
                            _ => {}
                        }
                    }
                }
                FaultMapResult::AlreadyMapped { pdb_phys } => {
                    already_mapped += 1;
                    if pdb_phys == 0 {
                        multi_pdb = true;
                    } else {
                        match single_pdb {
                            None => single_pdb = Some(pdb_phys),
                            Some(prev) if prev != pdb_phys => multi_pdb = true,
                            _ => {}
                        }
                    }
                }
                FaultMapResult::Cancel => {
                    cancelled += 1;
                    if first_cancelled.is_none() {
                        first_cancelled = Some(*fault);
                    }
                    let _ = self.enqueue_cancelled(fault);
                }
            }
        }

        self.total_pages_mapped = self
            .total_pages_mapped
            .saturating_add(u64::from(pages_mapped));

        // Record required MMU replay/cancel work BEFORE issuing hardware writes so a
        // FIFO, ACK, or FB-flush timeout retains all unfinished replay/cancel steps and
        // every cancelled fault identity for retry on the next pass.
        if cancelled > 0 {
            self.pending_cancel_global = true;
            self.pending_cancel_count = self.pending_cancel_count.saturating_add(cancelled);
            if self.pending_first_cancelled.is_none() {
                self.pending_first_cancelled = first_cancelled;
            }
        }
        if !(cancelled > 0 && pages_mapped == 0 && already_mapped == 0) {
            self.pending_replay_start = true;
            let target_pdb = if multi_pdb { None } else { single_pdb };
            self.record_pending_replay_pdb(target_pdb, multi_pdb);
        }
        let (replay_issued, cancelled, first_cancelled) =
            self.finish_service_flush(io, deliver_cancelled)?;

        Ok(ServiceSummary {
            raw_fetched: fetched.raw_fetched,
            coalesced_count: fetched.coalesced_count as u32,
            pages_mapped,
            already_mapped,
            cancelled,
            replay_issued,
            first_cancelled,
        })
    }
}

/// Targeted per-channel RC fault cancel matching 580.178.04 `_nv040663rm`:
/// writes `NV_PFB_PRI_MMU_INVALIDATE_PDB` (`0x100cb8`) + `UPPER_PDB` (`0x100cec`) for the
/// faulting channel's instance block / PDB, then writes `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`)
/// with `REPLAY_CANCEL_TARGETED` (`3 << 3`) and `ALL_VA = 0` (bit 1 cleared) and polls
/// `NV_PFB_PRI_MMU_CTRL` (`0x100c80`) bit 15 (`0x8000`) until complete.
pub fn issue_mmu_cancel_targeted<R: RegisterIo>(
    io: &mut R,
    pdb_phys: u64,
    in_sysmem: bool,
) -> Result<(), NvStatus> {
    let aperture_bit: u32 = if in_sysmem { 1 << 1 } else { 0 };
    let lo = ((pdb_phys >> 12) as u32) << 4 | aperture_bit;
    let hi = (pdb_phys >> 40) as u32;
    io.write32(0x0010_0cb8, lo)?;
    io.write32(0x0010_0cec, hi)?;
    // ALL_PDB=0, ALL_VA=0 (targeted), REPLAY_CANCEL_TARGETED (3 << 3), TRIGGER (1 << 31).
    let trigger: u32 = (1 << 31) | (3 << 3) | (1 << 6) | (1 << 7);
    io.write32(0x0010_0cbc, trigger)?;
    for _ in 0..100_000 {
        if (io.read32(0x0010_0c80)? & 0x8000) != 0 {
            return Ok(());
        }
    }
    Err(NvStatus(0x65)) // NV_ERR_TIMEOUT
}

/// Non-replayable MMU fault queue 0 BAR0 registers (`NV_PFB_PRI_MMU_FAULT_BUFFER_*(0)`,
/// `hwref/volta/gv100/dev_fb.h:29-65`: `0x100e24..0x100e34`).
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_LO: u32 = 0x0010_0e24;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_HI: u32 = 0x0010_0e28;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET: u32 = 0x0010_0e2c;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT: u32 = 0x0010_0e30;
pub const NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_SIZE: u32 = 0x0010_0e34;

/// `NV_PFAULT_FAULT_TYPE_POISONED` (`0x0e`, `hwref/{volta,turing,ampere,hopper}/dev_fault.h`)
/// — ECC poison consumption fault.
pub const FAULT_TYPE_POISONED: u8 = 0x0e;

/// Summary of draining non-replayable fault queue 0 (`0x100e24..0x100e34`) and classifying
/// ECC poison faults through `EccPoisonController` (Xid 94 contained vs Xid 95 uncontained).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonReplayableDrainSummary {
    pub drained: u32,
    pub poison_contained_xid94: u32,
    pub poison_uncontained_xid95: u32,
}

/// Drains pending entries from non-replayable fault queue 0 (`0x100e2c`/`0x100e30`) and
/// feeds any `FAULT_TYPE_POISONED` (`0x0e`) packets into `poison` for Xid 94/95 containment.
pub fn drain_non_replayable_fault_queue<R: RegisterIo>(
    io: &mut R,
    ring_bytes: &[u8],
    ring_entries: u32,
    poison: &mut crate::gpu::ecc_poison::EccPoisonController,
) -> Result<NonReplayableDrainSummary, NvStatus> {
    use crate::gpu::ecc_poison::{ContainmentVerdict, PoisonSource};
    if ring_entries == 0 || ring_bytes.len() < (ring_entries as usize) * 32 {
        return Err(NvStatus(0x1f));
    }
    let mut get = io.read32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET)? & 0x000f_ffff;
    let put = io.read32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT)? & 0x000f_ffff;
    let mut summary = NonReplayableDrainSummary {
        drained: 0,
        poison_contained_xid94: 0,
        poison_uncontained_xid95: 0,
    };
    while get != put && summary.drained < ring_entries {
        let idx = (get % ring_entries) as usize;
        let off = idx * 32;
        let w0 = crate::le::idx::u32(ring_bytes, off);
        let w2 = crate::le::idx::u32(ring_bytes, off + 8);
        let w3 = crate::le::idx::u32(ring_bytes, off + 12);
        let w7 = crate::le::idx::u32(ring_bytes, off + 28);
        let fault_type = (w7 & 0x1f) as u8;
        if fault_type == FAULT_TYPE_POISONED {
            let addr = ((u64::from(w3) << 32) | u64::from(w2)) & !0xfff;
            let chid_hint = (w0 >> 12) & 0xfff;
            match poison.handle_poison_event(PoisonSource::FbDram, Some(chid_hint), addr) {
                ContainmentVerdict::ContainedXid94 { .. } => {
                    summary.poison_contained_xid94 += 1;
                }
                ContainmentVerdict::UncontainedXid95 { .. } => {
                    summary.poison_uncontained_xid95 += 1;
                }
            }
        }
        get = (get + 1) % ring_entries;
        summary.drained += 1;
    }
    if summary.drained > 0 {
        io.write32(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET, get)?;
    }
    Ok(summary)
}

/// Which managed range a replayable fault maps. `candidates` are `(range, owner)`
/// of the ranges that cover the fault's VA and have a page tree on the faulting GPU, in table
/// order. `faulting` is the owner of the page tree of the faulting channel, found from the
/// fault's instance pointer, or `None` when it names no known tree. A known owner takes only a
/// range of its own (or of owner 0, as the tree test does). An unknown owner takes a range only
/// when all candidates have one owner: two processes may use the same VA.
pub fn pick_fault_range<T>(
    candidates: impl IntoIterator<Item = (T, usize)>,
    faulting: Option<usize>,
) -> Option<T> {
    let mut first: Option<(T, usize)> = None;
    for (range, owner) in candidates {
        match (faulting, &first) {
            (Some(own), _) if owner == own || owner == 0 => return Some(range),
            (Some(_), _) => {}
            (None, None) => first = Some((range, owner)),
            (None, Some((_, seen))) if *seen != owner => return None,
            (None, Some(_)) => {}
        }
    }
    first.map(|(range, _)| range)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct MockGpu {
        writes: Vec<(u32, u32)>,
        put: u32,
        get: u32,
        size: u32,
        inv_status: u32,
        fb_flush: u32,
        fail_get_read: bool,
        /// What `SIZE` reads as, whatever was written.
        size_reads: Option<u32>,
    }

    impl MockGpu {
        fn new() -> Self {
            Self {
                writes: Vec::new(),
                put: 0,
                get: 0,
                size: 0,
                inv_status: 0x0020_8001, // FIFO space + ACK ready
                fb_flush: 0,
                fail_get_read: false,
                size_reads: None,
            }
        }
    }

    impl RegisterIo for MockGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                FAULT_BUFFER_GET if self.fail_get_read => return Err(INVALID_STATE),
                FAULT_BUFFER_GET => self.get,
                FAULT_BUFFER_PUT => self.put,
                FAULT_BUFFER_SIZE => self.size_reads.unwrap_or(self.size),
                MMU_INVALIDATE_STATUS => self.inv_status,
                FB_FLUSH_REG => self.fb_flush,
                _ => 0,
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            match offset {
                FAULT_BUFFER_GET => {
                    self.get = value & PTR_MASK;
                    if (value & GET_OVERFLOW_CLEAR) != 0 {
                        self.put &= !PUT_OVERFLOW;
                    }
                    if (value & GET_GETPTR_CORRUPTED_CLEAR) != 0 {
                        self.put &= !PUT_GETPTR_CORRUPTED;
                    }
                }
                FAULT_BUFFER_SIZE => self.size = value,
                _ => {}
            }
            Ok(())
        }
    }

    fn make_pkt(
        inst_ptr: u64,
        fault_addr: u64,
        fault_type: u8,
        raw_access: u8,
        valid: bool,
    ) -> [u32; 8] {
        let mut w = [0u32; 8];
        w[0] = (inst_ptr as u32) & !0xfff;
        w[1] = (inst_ptr >> 32) as u32;
        w[2] = (fault_addr as u32) & !0xfff;
        w[3] = (fault_addr >> 32) as u32;
        w[4] = 0x1111_2222;
        w[5] = 0x0000_0001;
        w[6] = 0; // Volta GR subcontext 0
        w[7] = u32::from(fault_type & 0x1f)
            | (1 << 7) // replayable
            | (u32::from(raw_access & 0xf) << 16)
            | (1 << 30) // replayable_en
            | (if valid { 1 << 31 } else { 0 });
        w
    }

    #[test]
    fn encode_invalidate_matches_gv100_hwref() {
        // Normal TLB flush: TRIGGER | ALL_VA | ALL_PDB | SYS_MEMBAR | ACK_GLOBALLY
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::None, true, true),
            0x8000_00c3
        );
        // REPLAY_START: 1 << 3 = 0x08
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::Start, true, true),
            0x8000_00cb
        );
        // REPLAY_START_ACK_ALL: 2 << 3 = 0x10
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::StartAckAll, true, true),
            0x8000_00d3
        );
        // REPLAY_CANCEL_GLOBAL: 4 << 3 = 0x20
        assert_eq!(
            encode_mmu_invalidate(true, true, ReplayType::CancelGlobal, true, true),
            0x8000_00e3
        );
        // Per-PDB REPLAY_START (ALL_PDB = false)
        assert_eq!(
            encode_mmu_invalidate(true, false, ReplayType::Start, true, true),
            0x8000_00c9
        );
    }

    #[test]
    fn enable_and_disable_program_exact_gv100_registers() {
        let mut gpu = MockGpu::new();
        let mut ring = ReplayableFaultRing::new();

        // Reject unaligned physical address or zero entries.
        assert_eq!(
            ring.enable(&mut gpu, 0x1234_5001, 128, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            ring.enable(&mut gpu, 0x1234_5000, 0, true),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let rb = ring
            .enable(&mut gpu, 0x0000_0001_2345_6000, 128, true)
            .unwrap();
        assert_eq!(rb, 128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE);
        assert!(ring.enabled);
        assert_eq!(ring.max_entries, 128);
        assert_eq!(
            gpu.writes,
            std::vec![
                (FAULT_BUFFER_SIZE, 0),
                (FAULT_BUFFER_LO, 0x2345_600d),
                (FAULT_BUFFER_HI, 0x0000_0001),
                (FAULT_BUFFER_GET, 0),
                (
                    FAULT_BUFFER_GET,
                    GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR
                ),
                (
                    FAULT_BUFFER_SIZE,
                    128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE
                ),
                (HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE),
            ]
        );

        gpu.writes.clear();
        ring.disable(&mut gpu).unwrap();
        assert!(!ring.enabled);
        assert_eq!(
            gpu.writes,
            std::vec![
                (HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE),
                (FAULT_BUFFER_SIZE, 0),
            ]
        );
    }

    #[test]
    fn a_start_that_fails_turns_the_gv100_ring_off_again() {
        let mut gpu = MockGpu::new();
        gpu.fail_get_read = true;
        let mut ring = ReplayableFaultRing::new();
        let start = |ring: &mut ReplayableFaultRing, gpu: &mut MockGpu| {
            gpu.writes.clear();
            ring.enable(gpu, 0x1000, 128, true)
        };
        assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
        assert_eq!(
            gpu.writes[5..],
            [
                (
                    FAULT_BUFFER_SIZE,
                    128 | SIZE_OVERFLOW_INTR_ENABLE | SIZE_ENABLE
                ),
                (HUB_INTR_EN_SET, HUB_INTR_REPLAYABLE),
                (HUB_INTR_EN_CLEAR, HUB_INTR_REPLAYABLE),
                (FAULT_BUFFER_SIZE, 0),
            ]
        );
        assert!(!ring.enabled && !ring.off_unconfirmed());

        // The ring stays on, a PRI error, a lost card: nothing starts it again until it is off.
        for size in [128 | SIZE_ENABLE, 0xbadf_1100, u32::MAX] {
            gpu.size_reads = Some(size);
            assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
            assert!(!ring.enabled && ring.off_unconfirmed());
            assert_eq!(start(&mut ring, &mut gpu), Err(INVALID_STATE));
            assert!(gpu.writes.is_empty());
            assert_eq!(ring.disable(&mut gpu), Err(INVALID_STATE));
            gpu.size_reads = None;
            assert_eq!(ring.disable(&mut gpu), Ok(()));
            assert!(!ring.off_unconfirmed());
        }
        gpu.fail_get_read = false;
        assert!(start(&mut ring, &mut gpu).is_ok());
    }

    #[test]
    fn ring_wraparound_valid_clear_and_coalescing() {
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x4000_0000, 4, false).unwrap();
        // Start near end of 4-entry ring so wraparound is exercised: get=3, put=2 (3 entries: 3, 0, 1)
        ring_state.cached_get = 3;
        ring_state.cached_put = 3;
        gpu.put = 2 | PUT_OVERFLOW;

        let mut buf = [[0u32; 8]; 4];
        // Slot 3: read fault on (inst=0x7_fdf0_0000, va=0x7f00_0000_1000)
        buf[3] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_1000, 2, 0x0, true);
        // Slot 0: atomic strong fault on SAME (inst, va) -> should coalesce & upgrade access_type!
        buf[0] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_1000, 2, 0x2, true);
        // Slot 1: write fault on DIFFERENT page va=0x7f00_0000_2000 -> distinct coalesced entry
        buf[1] = make_pkt(0x7_fdf0_0000, 0x7f00_0000_2000, 2, 0x1, true);

        assert!(ring_state.has_pending_faults(&mut gpu, &buf).unwrap());
        gpu.writes.clear();

        let mut batch = [CoalescedFault::empty(); 8];
        let summary = ring_state
            .fetch_and_coalesce(&mut gpu, &mut buf, &mut batch, 16)
            .unwrap();
        assert_eq!(summary.raw_fetched, 3);
        assert_eq!(summary.coalesced_count, 2);
        assert_eq!(ring_state.cached_get, 2);
        // All consumed entries must have VALID cleared.
        assert!(!FaultPacket::is_valid_raw(&buf[3]));
        assert!(!FaultPacket::is_valid_raw(&buf[0]));
        assert!(!FaultPacket::is_valid_raw(&buf[1]));

        // First coalesced entry upgraded from Read -> AtomicStrong with both bits in mask.
        assert_eq!(batch[0].page_va, 0x7f00_0000_1000);
        assert_eq!(batch[0].access_type, AccessType::AtomicStrong);
        assert_eq!(batch[0].num_instances, 2);
        assert_eq!(
            batch[0].access_type_mask,
            access_type_mask_bit(AccessType::Read) | access_type_mask_bit(AccessType::AtomicStrong)
        );
        assert_eq!(batch[1].page_va, 0x7f00_0000_2000);
        assert_eq!(batch[1].access_type, AccessType::Write);
        assert_eq!(batch[1].num_instances, 1);

        // Two-step GET write: index=2 first, then index=2 | CORRUPT_CLEAR | OVERFLOW_CLEAR.
        assert_eq!(
            gpu.writes,
            std::vec![
                (FAULT_BUFFER_GET, 2),
                (
                    FAULT_BUFFER_GET,
                    2 | GET_GETPTR_CORRUPTED_CLEAR | GET_OVERFLOW_CLEAR
                ),
            ]
        );
        assert_eq!(gpu.put & PUT_OVERFLOW, 0);
    }

    #[test]
    fn fault_coalescing_requires_both_keys_and_excludes_fatal_entries() {
        let mut gpu = MockGpu::new();
        let mut state = ReplayableFaultRing::new();
        state.enabled = true;
        state.max_entries = 16;
        state.cached_put = 8;
        let mut ring = [[0; 8]; 16];
        let inst = 0x100000;
        let va = 0x200000;
        ring[0] = make_pkt(inst, va, 1, 0, true);
        ring[1] = make_pkt(inst, va, 2, 0, true);
        ring[2] = make_pkt(inst + 4096, va, 2, 1, true);
        ring[3] = make_pkt(inst, va + 4096, 2, 1, true);
        ring[4] = make_pkt(inst, va, 2, 2, true);
        ring[5] = make_pkt(inst, va, 1, 0, true);
        ring[6] = make_pkt(inst + 4096, va, 2, 0, true);
        ring[7] = make_pkt(inst, va + 4096, 2, 0, true);
        let mut batch = [CoalescedFault::empty(); 8];
        let summary = state
            .fetch_and_coalesce(&mut gpu, &mut ring, &mut batch, 16)
            .unwrap();
        assert_eq!(summary.raw_fetched, 8);
        assert_eq!(summary.coalesced_count, 5);
        assert_eq!(state.cached_get, 8);
        assert_eq!(
            batch[..5]
                .iter()
                .map(|f| (f.inst_ptr, f.page_va, f.is_fatal, f.num_instances))
                .collect::<Vec<_>>(),
            std::vec![
                (inst, va, true, 1),
                (inst, va, false, 2),
                (inst + 4096, va, false, 2),
                (inst, va + 4096, false, 2),
                (inst, va, true, 1)
            ]
        );
        assert_eq!(batch[1].access_type, AccessType::AtomicStrong);
        assert!(ring[..8].iter().all(|p| !FaultPacket::is_valid_raw(p)));
    }

    #[test]
    fn service_batch_maps_page_flushes_tlb_and_issues_replay_start() {
        struct TestMapper {
            mapped_vas: Vec<u64>,
        }
        impl FaultPageMapper for TestMapper {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == 0x7f00_0001_0000 {
                    self.mapped_vas.push(fault.page_va);
                    FaultMapResult::Mapped {
                        pdb_phys: 0x0000_0001_a000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        buf[0] = make_pkt(0x7_fdf0_1000, 0x7f00_0001_0000, 2, 0x1, true);
        buf[1] = make_pkt(0x7_fdf0_1000, 0x7f00_0001_0000, 2, 0x1, true);
        gpu.put = 2;
        gpu.writes.clear();

        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = TestMapper {
            mapped_vas: Vec::new(),
        };
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(out.raw_fetched, 2);
        assert_eq!(out.coalesced_count, 1);
        assert_eq!(out.pages_mapped, 1);
        assert_eq!(out.cancelled, 0);
        assert_eq!(out.replay_issued, ReplayType::Start);
        assert_eq!(mapper.mapped_vas, std::vec![0x7f00_0001_0000]);

        // Verify exact PDB + REPLAY_START (0x8000_00c9 for per-PDB) + FB flush sequence.
        assert!(gpu.writes.contains(&(MMU_INVALIDATE, 0x8000_00c9)));
        assert!(gpu.writes.contains(&(FB_FLUSH_REG, 1)));
    }

    #[test]
    fn service_batch_cancels_fatal_fault_globally() {
        struct RejectMapper;
        impl FaultPageMapper for RejectMapper {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        // fault_type = 3 (VA_LIMIT_VIOLATION -> fatal)
        buf[0] = make_pkt(0x7_fdf0_1000, 0xdead_beef_0000, 3, 0x0, true);
        gpu.put = 1;
        gpu.writes.clear();

        let mut scratch = [CoalescedFault::empty(); 8];
        let mut mapper = RejectMapper;
        let out = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(out.raw_fetched, 1);
        assert_eq!(out.cancelled, 1);
        assert_eq!(out.replay_issued, ReplayType::CancelGlobal);
        assert!(gpu.writes.contains(&(MMU_INVALIDATE, 0x8000_00e3)));
    }

    #[test]
    fn fault_type_classification_matches_gv100_dev_fault() {
        for ft in [0u8, 2, 6, 7, 15] {
            assert!(!is_fatal_fault_type(ft), "ft={ft} should be serviceable");
        }
        for ft in [1u8, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14] {
            assert!(is_fatal_fault_type(ft), "ft={ft} should be fatal");
        }
    }

    #[test]
    fn fault_buffer_reg_map_matches_nv040800_nv040801_nv040802() {
        let p = FaultBufferRegMap::gp100();
        assert_eq!(p.get, 0x2a7c);
        assert_eq!(p.put, 0x2a80);
        assert_eq!(p.info, 0x2a84);
        assert_eq!(p.replayable_mask, 0x200);
        assert_eq!(p.fault_status, 0x10_0cf8);

        let v0 = FaultBufferRegMap::gv100(0, 0).unwrap();
        assert_eq!(v0.get, 0x10_0e2c);
        assert_eq!(v0.put, 0x10_0e30);
        assert_eq!(v0.replayable_mask, 0);
        let v1 = FaultBufferRegMap::gv100(1, 0).unwrap();
        assert_eq!(v1.get, 0x10_0e40);
        assert_eq!(v1.put, 0x10_0e44);
        assert_eq!(v1.intr_status, 0x10_0a20);
        assert_eq!(v1.intr_en_set, 0x10_0a2c);
        assert_eq!(v1.intr_en_clear, 0x10_0a34);
        assert_eq!(v1.replayable_mask, 0x0800_0000);
        assert_eq!(v1.fault_status, 0x10_0cf8);
        assert_eq!(
            FaultBufferRegMap::gv100(2, 0),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        let h1 = FaultBufferRegMap::gh100(1, 0x00b8_0000, 0x45).unwrap();
        assert_eq!(h1.get, 0x00b8_3028);
        assert_eq!(h1.put, 0x00b8_302c);
        assert_eq!(h1.intr_status, 0x00b8_1008);
        assert_eq!(h1.intr_en_set, 0x00b8_1208);
        assert_eq!(h1.intr_en_clear, 0x00b8_1408);
        assert_eq!(h1.replayable_mask, 1u32 << 5);
        assert_eq!(h1.fault_status, 0x00b8_3070);
        assert_eq!(
            FaultBufferRegMap::gh100(2, 0, 0),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn ats_thp_in_place_fault_policy_and_2m_coalescing() {
        // Integrated ZERO_FB GPU (e.g. GB10 / DGX Spark) with CPU residency populates in place.
        assert_eq!(
            select_ats_service_mode(true, true, true),
            AtsServiceMode::PopulateInPlaceThp
        );
        // Access-counter servicing, discrete GPUs, or GPU residency keep migrate_vma path.
        assert_eq!(
            select_ats_service_mode(false, true, true),
            AtsServiceMode::MigratePageable
        );
        assert_eq!(
            select_ats_service_mode(true, false, true),
            AtsServiceMode::MigratePageable
        );
        assert_eq!(
            select_ats_service_mode(true, true, false),
            AtsServiceMode::MigratePageable
        );

        // 2 MiB PMD coalescing checks.
        let base = 0x7f00_0020_0000u64;
        assert_eq!(coalesce_2m_pmd_base(base + 0x123000, base, 512), Some(base));
        assert_eq!(coalesce_2m_pmd_base(base + 0x1000, base, 511), None);
        assert_eq!(coalesce_2m_pmd_base(base + 0x20_0000, base, 512), None);
        assert_eq!(
            coalesce_2m_pmd_base(base + 0x1000, base + 0x1000, 512),
            None
        );
    }

    #[test]
    fn targeted_rc_cancel_and_non_replayable_poison_drain_match_580_rea() {
        struct MapIo(std::collections::BTreeMap<u32, u32>);
        impl RegisterIo for MapIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(*self.0.get(&offset).unwrap_or(&0))
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.0.insert(offset, value);
                Ok(())
            }
        }
        let mut io = MapIo(std::collections::BTreeMap::new());
        io.0.insert(0x0010_0c80, 0x8000);
        issue_mmu_cancel_targeted(&mut io, 0x0000_0012_3456_7000, false).unwrap();
        assert_eq!(
            *io.0.get(&0x0010_0cb8).unwrap(),
            ((0x0000_0012_3456_7000u64 >> 12) as u32) << 4
        );
        // Bit 1 (ALL_VA) must be 0 for targeted cancel, REPLAY_CANCEL_TARGETED = 3 << 3.
        let inv = *io.0.get(&0x0010_0cbc).unwrap();
        assert_eq!(inv & (1 << 1), 0);
        assert_eq!((inv >> 3) & 0x7, 3);

        // Drain 1 non-replayable ECC poison packet (NV_PFAULT_FAULT_TYPE_POISONED = 0x0e) -> Xid 94.
        assert_eq!(
            NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_LO + FAULT_BUFFER_STRIDE,
            FAULT_BUFFER_LO
        );
        assert_eq!(
            NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_HI + FAULT_BUFFER_STRIDE,
            FAULT_BUFFER_HI
        );
        assert_eq!(FAULT_TYPE_POISONED, 0x0e);
        let mut ring = [0u8; 64];
        ring[0..4].copy_from_slice(&(5u32 << 12).to_le_bytes()); // chid hint 5
        ring[8..12].copy_from_slice(&0x0002_3000u32.to_le_bytes());
        ring[28..32].copy_from_slice(&(FAULT_TYPE_POISONED as u32).to_le_bytes());
        io.0.insert(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET, 0);
        io.0.insert(NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_PUT, 1);
        let mut poison = crate::gpu::ecc_poison::EccPoisonController::new(true);
        let sum = drain_non_replayable_fault_queue(&mut io, &ring, 2, &mut poison).unwrap();
        assert_eq!(sum.drained, 1);
        assert_eq!(sum.poison_contained_xid94, 1);
        assert_eq!(sum.poison_uncontained_xid95, 0);
        assert_eq!(
            *io.0.get(&NV_PFB_PRI_MMU_NON_REPLAYABLE_FAULT_GET).unwrap(),
            1
        );
    }

    #[test]
    fn issue_mmu_replay_returns_timeout_on_stalled_fifo_ack_or_fb_flush() {
        // 1. FIFO space never becomes available.
        let mut gpu = MockGpu::new();
        gpu.inv_status = 0x0000_8000;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );

        // 2. Global ACK bit never asserts.
        gpu.inv_status = 0x0020_0000;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );

        // 3. FB flush never drains.
        gpu.inv_status = 0x0020_8000;
        gpu.fb_flush = 1;
        assert_eq!(
            issue_mmu_replay(&mut gpu, None, ReplayType::Start),
            Err(NvStatus(0x65))
        );
    }

    #[test]
    fn replay_timeout_retains_pending_work_and_preserves_partial_progress() {
        struct MixedMapper;
        impl FaultPageMapper for MixedMapper {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == 0x7000_0000 {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x0000_0001_0000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        // Case 1: FIFO timeout before REPLAY_START retains pending_replay_start and retries cleanly.
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state
            .enable(&mut gpu, 0x0000_0001_2000_0000, 8, true)
            .unwrap();
        let mut ring = [[0u32; 8]; 8];
        let mut scratch = [CoalescedFault::empty(); 8];
        ring[0] = make_pkt(0x10_0000, 0x7000_0000, 2, 0x0, true);
        gpu.put = 1;
        // Stall FIFO space so REPLAY_START times out after GET advanced.
        gpu.inv_status = 0x0000_8000;
        let mut mapper = MixedMapper;
        assert_eq!(
            ring_state.service_batch(&mut gpu, &mut ring, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        assert!(ring_state.pending_replay_start);
        assert_eq!(ring_state.total_replays, 0);
        // Even with empty ring (GET == PUT), has_pending_faults must stay true.
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &ring), Ok(true));
        // Once FIFO recovers, next service_batch retries REPLAY_START and clears pending state.
        gpu.inv_status = 0x0020_8000;
        let sum = ring_state
            .service_batch(&mut gpu, &mut ring, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(sum.replay_issued, ReplayType::Start);
        assert!(!ring_state.pending_replay_start);
        assert_eq!(ring_state.total_replays, 1);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &ring), Ok(false));

        // Case 2: Mixed batch where Start succeeds and follow-up CancelGlobal times out:
        // partial progress (Start) is preserved and only CancelGlobal is retried.
        struct FailSecondReplayIo {
            inner: MockGpu,
            triggers_seen: u32,
            fail_second: bool,
        }
        impl RegisterIo for FailSecondReplayIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == MMU_INVALIDATE_STATUS && self.fail_second && self.triggers_seen >= 1 {
                    return Ok(0x0000_8000); // FIFO stalled for second replay
                }
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == MMU_INVALIDATE {
                    self.triggers_seen += 1;
                }
                self.inner.write32(offset, value)
            }
        }
        let mut io2 = FailSecondReplayIo {
            inner: MockGpu::new(),
            triggers_seen: 0,
            fail_second: true,
        };
        let mut ring_state2 = ReplayableFaultRing::new();
        ring_state2
            .enable(&mut io2, 0x0000_0001_2000_0000, 8, true)
            .unwrap();
        let mut ring2 = [[0u32; 8]; 8];
        ring2[0] = make_pkt(0x10_0000, 0x7000_0000, 2, 0x0, true); // mapped
        ring2[1] = make_pkt(0x10_0000, 0x8000_0000, 2, 0x0, true); // cancelled
        io2.inner.put = 2;
        assert_eq!(
            ring_state2.service_batch(&mut io2, &mut ring2, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        // Start succeeded (total_replays == 1, pending_replay_start == false), only CancelGlobal pending.
        assert_eq!(ring_state2.total_replays, 1);
        assert_eq!(ring_state2.total_cancels, 0);
        assert!(!ring_state2.pending_replay_start);
        assert!(ring_state2.pending_cancel_global);
        assert_eq!(ring_state2.pending_cancel_count, 1);
        assert_eq!(
            ring_state2
                .pending_first_cancelled
                .map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x8000_0000))
        );
        assert_eq!(ring_state2.has_pending_faults(&mut io2, &ring2), Ok(true));
        // Unblock FIFO -> empty-ring retry issues ONLY CancelGlobal and delivers the retained
        // fatal-fault identity + cancel count so RC recovery can notify the faulting channel.
        io2.fail_second = false;
        let sum2 = ring_state2
            .service_batch(&mut io2, &mut ring2, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(sum2.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(sum2.cancelled, 1);
        assert_eq!(
            sum2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x8000_0000))
        );
        assert_eq!(ring_state2.total_replays, 1);
        assert_eq!(ring_state2.total_cancels, 1);
        assert_eq!(io2.triggers_seen, 2);
        assert!(!ring_state2.pending_cancel_global);
        assert_eq!(ring_state2.pending_cancel_count, 0);
        assert!(ring_state2.pending_first_cancelled.is_none());
        assert_eq!(ring_state2.has_pending_faults(&mut io2, &ring2), Ok(false));
    }

    /// Two processes map managed memory at the same VA on one GPU. A fault of A's
    /// channel must take A's range, not the first one in the table.
    #[test]
    fn a_fault_takes_the_range_of_its_own_channel() {
        const A: usize = 0xa000;
        const B: usize = 0xb000;
        let both = [(1u32, B), (2, A)];
        assert_eq!(pick_fault_range(both, Some(A)), Some(2));
        assert_eq!(pick_fault_range(both, Some(B)), Some(1));
        // A has no range at this VA: the fault is not B's to service.
        assert_eq!(pick_fault_range([(1u32, B)], Some(A)), None);
        // owner 0 matches any owner
        assert_eq!(pick_fault_range([(1u32, B), (3, 0)], Some(A)), Some(3));
        // unknown channel: one owner is safe, two is not
        assert_eq!(pick_fault_range([(1u32, B)], None), Some(1));
        assert_eq!(pick_fault_range([(1u32, B), (4, B)], None), Some(1));
        assert_eq!(pick_fault_range(both, None), None);
        assert_eq!(
            pick_fault_range(core::iter::empty::<(u32, usize)>(), None),
            None
        );
    }

    #[test]
    fn service_batch_retains_all_cancelled_channels_across_retry_and_backpressure() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        // Case 1: Two distinct channels cancel in one batch, and CancelGlobal times out once.
        // Both identities must survive the timeout and drain one by one with only ONE hardware
        // REPLAY_CANCEL_GLOBAL after recovery.
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 32, false).unwrap();
        let mut buf = [[0u32; 8]; 32];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0x0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0x0, true);
        gpu.put = 2;
        gpu.inv_status = 0x0000_8000; // FIFO stalled -> CancelGlobal times out

        let mut scratch = [CoalescedFault::empty(); 32];
        let mut mapper = RejectAll;
        assert_eq!(
            ring_state.service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper),
            Err(NvStatus(0x65))
        );
        assert!(ring_state.pending_cancel_global);
        assert_eq!(ring_state.pending_cancel_count, 2);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        gpu.inv_status = 0x0020_8000;
        gpu.writes.clear();
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s1.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(s1.cancelled, 2);
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s2.replay_issued, ReplayType::None);
        assert_eq!(s2.cancelled, 0);
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
        assert_eq!(
            gpu.writes
                .iter()
                .filter(|&&(reg, val)| reg == MMU_INVALIDATE && val == 0x8000_00e3)
                .count(),
            1
        );

        // Case 2: More distinct faulting channels than queue capacity (20 > 16).
        // Backpressure stops fetching at 16 so the remaining 4 stay untouched in the hardware
        // ring until recovery drains slots — all 20 distinct identities reach recovery.
        let mut gpu2 = MockGpu::new();
        let mut ring2 = ReplayableFaultRing::new();
        ring2.enable(&mut gpu2, 0x6000_0000, 32, false).unwrap();
        let mut buf2 = [[0u32; 8]; 32];
        for (i, slot) in buf2.iter_mut().enumerate().take(20) {
            *slot = make_pkt(
                ((i + 1) as u64) << 16,
                0x9000_0000 + ((i as u64) << 12),
                1,
                0,
                true,
            );
        }
        gpu2.put = 20;

        let mut recovered = std::vec::Vec::new();
        while ring2.has_pending_faults(&mut gpu2, &buf2).unwrap() {
            let s = ring2
                .service_batch(&mut gpu2, &mut buf2, &mut scratch, &mut mapper)
                .unwrap();
            if let Some(f) = s.first_cancelled {
                recovered.push(f.inst_ptr);
            }
        }
        let expected: std::vec::Vec<u64> = (1..=20u64).map(|i| i << 16).collect();
        assert_eq!(recovered, expected);
    }

    #[test]
    fn cancelled_queue_dedup_includes_page_va_and_invalidation_preserves_va() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        // Same channel, two distinct fault addresses + one exact duplicate + a second channel.
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x10_0000, 0x7000_1000, 1, 0, true);
        buf[2] = make_pkt(0x10_0000, 0x7000_1000, 1, 0, true);
        buf[3] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.put = 4;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );

        // Freeing channel 0x10_0000 invalidates its remaining queued entry's inst_ptr -> 0
        // while preserving page_va and leaving channel 0x20_0000 untouched.
        ring_state.invalidate_cancelled_inst(0x10_0000);
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0, 0x7000_1000))
        );
        let s3 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
    }

    #[test]
    fn non_delivering_pass_still_maps_new_faults_while_keeping_ready_cancelled() {
        struct MapAddr {
            ok_va: u64,
        }
        impl FaultPageMapper for MapAddr {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                if fault.page_va == self.ok_va {
                    FaultMapResult::Mapped {
                        pdb_phys: 0x3000_0000,
                    }
                } else {
                    FaultMapResult::Cancel
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = MapAddr { ok_va: 0x9000_0000 };
        // Non-delivering pass cancels and flushes buf[0], keeping it ready in the queue.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.cancelled, 1);
        assert!(s1.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // New serviceable fault arrives while buf[0] is still queued as ready.
        // A second non-delivering pass MUST still fetch, map, and replay the serviceable fault.
        buf[1] = make_pkt(0x30_0000, 0x9000_0000, 2, 0, true);
        gpu.put = 2;
        let s2 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s2.raw_fetched, 1);
        assert_eq!(s2.pages_mapped, 1);
        assert_eq!(s2.replay_issued, ReplayType::Start);
        assert!(s2.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // Next delivering pass drains the queued cancelled identity cleanly.
        let s3 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(!ring_state.has_ready_cancelled());
    }

    #[test]
    fn ready_cancelled_delivery_is_not_blocked_by_later_flush_error() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        // Pass 1 (non-delivering): A completes CancelGlobal and sits ready in the queue.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.cancelled, 1);
        assert!(s1.first_cancelled.is_none());
        assert!(ring_state.has_ready_cancelled());

        // Pass 2 (delivering): new fault B arrives while hardware FIFO is stalled so B's
        // CancelGlobal times out. Already-ready A must STILL be delivered while B remains
        // retained for retry on the next pass.
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.put = 2;
        gpu.inv_status = 0x0000_8000; // FIFO stalled -> CancelGlobal times out
        let s2 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());

        // Once no already-ready identity remains, a still-stalled flush surfaces the error.
        assert_eq!(
            ring_state.service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                true
            ),
            Err(NvStatus(0x65))
        );

        // When hardware recovers, B flushes and delivers cleanly.
        gpu.inv_status = 0x0020_8000;
        let s3 = ring_state
            .service_batch_with_cancel_delivery(&mut gpu, &mut buf, &mut scratch, &mut mapper, true)
            .unwrap();
        assert_eq!(s3.replay_issued, ReplayType::CancelGlobal);
        assert_eq!(
            s3.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
    }

    #[test]
    fn invalidate_unread_ring_inst_scrubs_backpressured_packet_attribution() {
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 32, false).unwrap();
        let mut buf = [[0u32; 8]; 32];
        let total = MAX_QUEUED_CANCELLED_FAULTS + 2;
        for (i, slot) in buf.iter_mut().enumerate().take(total) {
            *slot = make_pkt(
                0x10_0000 + ((i as u64) << 12),
                0x7000_0000 + ((i as u64) << 12),
                1,
                0,
                true,
            );
        }
        gpu.put = total as u32;

        let mut scratch = [CoalescedFault::empty(); 32];
        let mut mapper = RejectAll;
        // First pass consumes MAX_QUEUED_CANCELLED_FAULTS entries and leaves entries 16 & 17
        // unread in the hardware ring under backpressure.
        let s1 = ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut mapper,
                false,
            )
            .unwrap();
        assert_eq!(s1.raw_fetched, MAX_QUEUED_CANCELLED_FAULTS as u32);
        assert_eq!(ring_state.free_cancel_slots(), 0);

        // Channel 16 retires while its packet is still unread in the hardware ring.
        let retired_inst = 0x10_0000 + ((MAX_QUEUED_CANCELLED_FAULTS as u64) << 12);
        let retired_va = 0x7000_0000 + ((MAX_QUEUED_CANCELLED_FAULTS as u64) << 12);
        let live_inst = 0x10_0000 + (((MAX_QUEUED_CANCELLED_FAULTS + 1) as u64) << 12);
        let live_va = 0x7000_0000 + (((MAX_QUEUED_CANCELLED_FAULTS + 1) as u64) << 12);
        ring_state.invalidate_cancelled_inst(retired_inst);
        ring_state.invalidate_unread_ring_inst(&mut buf, retired_inst);

        // Drain the other 17 cancelled identities; the scrubbed packet of retired channel 16 is
        // consumed without a report, while unread live channel 17 keeps its full inst_ptr.
        let mut drained = std::vec::Vec::new();
        while ring_state.has_pending_faults(&mut gpu, &buf).unwrap() {
            let s = ring_state
                .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
                .unwrap();
            if let Some(f) = s.first_cancelled {
                drained.push((f.inst_ptr, f.page_va));
            }
        }
        assert_eq!(drained.len(), total - 1);
        assert!(!drained.iter().any(|&(_, va)| va == retired_va));
        assert!(!drained.iter().any(|&(inst, _)| inst == retired_inst));
        assert!(drained.contains(&(live_inst, live_va)));
    }

    #[test]
    fn invalidate_unread_ring_inst_marks_nonfatal_packet_fatal_so_mapper_is_never_called() {
        struct PanicOnRetiredVa {
            forbidden_va: u64,
            mapped_calls: u32,
        }
        impl FaultPageMapper for PanicOnRetiredVa {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                assert_ne!(
                    fault.page_va, self.forbidden_va,
                    "scrubbed packet from a retired channel must never reach FaultPageMapper"
                );
                self.mapped_calls += 1;
                FaultMapResult::Mapped {
                    pdb_phys: 0x3000_0000,
                }
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        let retired_inst = 0x10_0000;
        let retired_va = 0x7000_0000;
        let other_inst = 0x20_0000;
        let other_va = 0x8000_0000;
        // Both entries are nonfatal (fault_type = 2, PTE fault).
        buf[0] = make_pkt(retired_inst, retired_va, 2, 0, true);
        buf[1] = make_pkt(other_inst, other_va, 2, 0, true);
        gpu.put = 2;

        // Retire `retired_inst` before the batch is fetched.
        ring_state.invalidate_unread_ring_inst(&mut buf, retired_inst);

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = PanicOnRetiredVa {
            forbidden_va: retired_va,
            mapped_calls: 0,
        };
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(mapper.mapped_calls, 1);
        assert_eq!(s.pages_mapped, 1);
        assert_eq!(s.cancelled, 0);
        assert!(s.first_cancelled.is_none());
    }

    /// #2719: a crashed channel leaves many unread packets. Once its instance block is freed they
    /// must drain without `REPLAY_CANCEL_GLOBAL`, which would cancel the faults of other contexts.
    #[test]
    fn scrubbed_packets_drain_without_a_global_cancel() {
        struct MapAll;
        impl FaultPageMapper for MapAll {
            fn map_fault_page(&mut self, fault: &CoalescedFault) -> FaultMapResult {
                assert_ne!(fault.inst_ptr, 0);
                FaultMapResult::Mapped {
                    pdb_phys: 0x3000_0000,
                }
            }
        }

        const CRASHED: usize = 3 * MAX_QUEUED_CANCELLED_FAULTS;
        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 64, false).unwrap();
        let mut buf = [[0u32; 8]; 64];
        let crashed_inst = 0x10_0000;
        for (i, slot) in buf.iter_mut().enumerate().take(CRASHED) {
            *slot = make_pkt(crashed_inst, 0x7000_0000 + ((i as u64) << 12), 2, 0, true);
        }
        // Another context's serviceable fault is behind them.
        buf[CRASHED] = make_pkt(0x20_0000, 0x8000_0000, 2, 0, true);
        gpu.put = CRASHED as u32 + 1;
        ring_state.invalidate_unread_ring_inst(&mut buf, crashed_inst);

        let mut scratch = [CoalescedFault::empty(); 32];
        let (mut raw, mut mapped) = (0, 0);
        while ring_state.has_pending_faults(&mut gpu, &buf).unwrap() {
            let s = ring_state
                .service_batch(&mut gpu, &mut buf, &mut scratch, &mut MapAll)
                .unwrap();
            assert_ne!(s.raw_fetched, 0);
            assert_eq!(s.cancelled, 0);
            assert!(s.first_cancelled.is_none());
            assert_eq!(s.replay_issued, ReplayType::Start);
            raw += s.raw_fetched;
            mapped += s.pages_mapped;
        }
        assert_eq!(raw, CRASHED as u32 + 1);
        assert_eq!(mapped, 1);
        assert_eq!(ring_state.total_cancels, 0);
    }

    #[test]
    fn unscrubbed_fatal_packet_with_instance_zero_is_still_cancelled() {
        struct NoMap;
        impl FaultPageMapper for NoMap {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                panic!("a fatal packet must not reach the mapper");
            }
        }

        let mut gpu = MockGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 8, false).unwrap();
        let mut buf = [[0u32; 8]; 8];
        // fault_type = 3 (VA_LIMIT_VIOLATION), which the scrub never writes.
        buf[0] = make_pkt(0, 0x7000_0000, 3, 0, true);
        gpu.put = 1;

        let mut scratch = [CoalescedFault::empty(); 8];
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut NoMap)
            .unwrap();
        assert_eq!(s.cancelled, 1);
        assert_eq!(s.first_cancelled.map(|f| f.page_va), Some(0x7000_0000));
        assert_eq!(s.replay_issued, ReplayType::CancelGlobal);
    }

    #[test]
    fn write_get_failure_retains_fetched_cancelled_identities_and_retries_get_sync() {
        struct FailGetWriteGpu {
            inner: MockGpu,
            fail_get_writes: u32,
        }
        impl RegisterIo for FailGetWriteGpu {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.inner.read32(offset)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                if offset == FAULT_BUFFER_GET && self.fail_get_writes > 0 {
                    self.fail_get_writes -= 1;
                    return Err(NvStatus(0x65));
                }
                self.inner.write32(offset, value)
            }
        }
        struct RejectAll;
        impl FaultPageMapper for RejectAll {
            fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
                FaultMapResult::Cancel
            }
        }

        let mut gpu = FailGetWriteGpu {
            inner: MockGpu::new(),
            fail_get_writes: 0,
        };
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        // Fail both the fetch write_get and the immediate retry inside finish_service_flush.
        gpu.fail_get_writes = 2;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(s1.raw_fetched, 2);
        assert_eq!(s1.cancelled, 2);
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_get_sync);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));

        // Next pass retries hardware GET sync and delivers the second retained identity.
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert!(!ring_state.pending_get_sync);
        assert_eq!(gpu.inner.get, 2);
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
    }

    /// [`MockGpu`] whose PUT reads fail while `fail_put_reads`.
    /// A GPU whose PUT reads or GET writes can be made to fail.
    struct FlakyCursorGpu {
        inner: MockGpu,
        fail_put_reads: bool,
        fail_get_writes: bool,
    }

    impl FlakyCursorGpu {
        fn new() -> Self {
            Self {
                inner: MockGpu::new(),
                fail_put_reads: false,
                fail_get_writes: false,
            }
        }
    }

    impl RegisterIo for FlakyCursorGpu {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == FAULT_BUFFER_PUT && self.fail_put_reads {
                return Err(NvStatus(0x65));
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if offset == FAULT_BUFFER_GET && self.fail_get_writes {
                return Err(NvStatus(0x65));
            }
            self.inner.write32(offset, value)
        }
    }

    /// Every fault cancelled.
    struct RejectAll;

    impl FaultPageMapper for RejectAll {
        fn map_fault_page(&mut self, _fault: &CoalescedFault) -> FaultMapResult {
            FaultMapResult::Cancel
        }
    }

    #[test]
    fn read_put_failure_still_delivers_ready_cancelled_and_preserves_unfinished_work() {
        let mut gpu = FlakyCursorGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;

        let mut scratch = [CoalescedFault::empty(); 16];
        let mut mapper = RejectAll;
        let s1 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s1.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert_eq!(ring_state.cached_get, ring_state.cached_put);
        assert!(ring_state.has_ready_cancelled());

        // Even if hardware PUT reads now fail AND pending_get_sync is set, the already-flushed
        // second cancelled identity is still delivered while unfinished MMU work stays retained.
        ring_state.pending_get_sync = true;
        gpu.fail_put_reads = true;
        let s2 = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut mapper)
            .unwrap();
        assert_eq!(
            s2.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert!(ring_state.pending_get_sync);
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(true));
    }

    /// A give-back whose PUT read fails keeps the resync owed; the one that succeeds takes the other servicer's
    /// cursors, and the cancelled identity this servicer queued before the handover is still owed to RC recovery.
    #[test]
    fn a_failed_resync_stays_owed_and_keeps_the_queued_cancels() {
        let mut gpu = FlakyCursorGpu::new();
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        let mut buf = [[0u32; 8]; 16];
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 16];
        ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(
            ring_state.has_ready_cancelled(),
            "the second identity waits for RC recovery"
        );
        // the other servicer consumed 2..5; the GPU wrote two more
        gpu.inner.get = 5;
        gpu.inner.put = 7;
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert!(ring_state.needs_resync);
        gpu.fail_put_reads = false;
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.needs_resync);
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (5, 7));
        assert!(ring_state.has_ready_cancelled());
    }

    /// Two packets consumed and cancelled here, the second identity still queued for RC recovery.
    fn ring_with_a_queued_cancel(
        gpu: &mut FlakyCursorGpu,
        buf: &mut [[u32; 8]; 16],
    ) -> ReplayableFaultRing {
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 16];
        ring_state
            .service_batch(gpu, buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(ring_state.has_ready_cancelled());
        ring_state
    }

    /// A give-back reading an all-ones word or a cursor outside the ring keeps the resync owed; GET 5 and PUT 7 then
    /// complete it.
    #[test]
    fn a_resync_refuses_cursors_that_are_not_in_the_ring() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        for (get, put) in [(u32::MAX, 7), (5, u32::MAX), (16, 7), (5, 16)] {
            gpu.inner.get = get;
            gpu.inner.put = put;
            assert!(ring_state.resync(&mut gpu).is_err());
            assert!(ring_state.needs_resync);
            assert_eq!((ring_state.cached_get, ring_state.cached_put), (2, 2));
        }
        gpu.inner.get = 5;
        gpu.inner.put = 7;
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.needs_resync);
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (5, 7));
    }

    /// While the resync is owed, a cancel the hardware already completed still goes to RC recovery, without a
    /// register access; with delivery off it stays queued.
    #[test]
    fn a_ready_cancel_is_delivered_while_the_resync_is_owed() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert_eq!(ring_state.take_ready_cancelled(false), None);
        gpu.inner.writes.clear();
        let summary = ring_state.take_ready_cancelled(true).unwrap();
        assert_eq!(
            summary.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
        assert_eq!(summary.replay_issued, ReplayType::None);
        assert!(gpu.inner.writes.is_empty());
        assert_eq!(ring_state.take_ready_cancelled(true), None);
    }

    /// The hand-over writes the GET still owed. When even that fails, a give-back that finds GET where this servicer
    /// left it keeps the write (the slots behind it were consumed here); one that finds GET moved takes the other
    /// servicer's. Nothing has to be read at the hand-over for that.
    #[test]
    fn an_owed_get_write_is_kept_only_while_get_has_not_moved() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_a_queued_cancel(&mut gpu, &mut buf);
        // the GET write of that pass did not commit: the hardware still points at slot 0
        gpu.inner.get = 0;
        ring_state.hw_get = 0;
        ring_state.pending_get_sync = true;
        let owed = ring_state;
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!((gpu.inner.get, ring_state.hw_get), (2, 2));
        assert!(!ring_state.pending_get_sync);

        for (moved_to, kept) in [(0, true), (4, false)] {
            let mut ring_state = owed;
            gpu.inner.get = 0;
            gpu.inner.put = 4;
            gpu.fail_get_writes = true;
            assert!(
                ring_state.hand_over(&mut gpu).is_err(),
                "the take is refused"
            );
            assert!(ring_state.pending_get_sync);
            gpu.fail_get_writes = false;
            gpu.inner.get = moved_to;
            ring_state.resync(&mut gpu).unwrap();
            assert_eq!(ring_state.pending_get_sync, kept);
            assert_eq!(ring_state.cached_get, if kept { 2 } else { 4 });
            assert_eq!(ring_state.hw_get, moved_to);
        }
    }

    /// Counts the `REPLAY_CANCEL_GLOBAL` commands written.
    fn cancels(gpu: &FlakyCursorGpu) -> usize {
        gpu.inner
            .writes
            .iter()
            .filter(|&&(reg, val)| reg == MMU_INVALIDATE && val == 0x8000_00e3)
            .count()
    }

    /// Two packets consumed and found fatal here, and their cancel timed out: it is still owed, the identities wait
    /// for it.
    fn ring_with_an_owed_cancel(
        gpu: &mut FlakyCursorGpu,
        buf: &mut [[u32; 8]; 16],
    ) -> ReplayableFaultRing {
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        gpu.inner.inv_status = 0x0000_8000; // FIFO stalled: the cancel times out
        let mut scratch = [CoalescedFault::empty(); 16];
        assert!(ring_state
            .service_batch(gpu, buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.inv_status = 0x0020_8001;
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());
        ring_state
    }

    /// The hand-over issues no cancel still owed, even with the MMU ready for it: a global cancel at the take could
    /// hit faults the other servicer has to answer. It is not issued after the give-back either: a replay goes in its
    /// place, and its identities are dropped, since RC recovery is told only of a completed cancel. The accesses
    /// that are still fatal fault again, and those are cancelled here and then go to RC recovery.
    #[test]
    fn a_cancel_left_from_before_the_hand_over_becomes_a_replay() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());
        gpu.inner.writes.clear();
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.pending_cancel_global);
        assert!(ring_state.pending_replay_start);
        let mut scratch = [CoalescedFault::empty(); 16];
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(s.replay_issued, ReplayType::Start);
        assert!(s.first_cancelled.is_none(), "no cancel completed for them");
        assert!(!ring_state.has_ready_cancelled());
        assert!(ring_state.take_ready_cancelled(true).is_none());
        assert_eq!(ring_state.has_pending_faults(&mut gpu, &buf), Ok(false));
        assert_eq!(cancels(&gpu), 0);

        // the replay finds the second access still fatal: it faults again, is cancelled here, and only then is it
        // handed to RC recovery
        let at = ring_state.cached_get as usize;
        buf[at] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = ring_state.cached_get + 1;
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(cancels(&gpu), 1);
        assert_eq!(
            s.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x20_0000, 0x8000_0000))
        );
    }

    /// A cancel the MMU acknowledged took effect even though the FB flush after it failed: at the give-back its
    /// identities go to RC recovery (the accesses it removed fault no more, nothing else would report them), and it is
    /// not issued again. An identity queued after the acknowledgement was not covered by it and is dropped.
    #[test]
    fn an_acknowledged_cancel_whose_flush_failed_hands_rc_its_identities() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x20_0000, 0x8000_0000, 1, 0, true);
        gpu.inner.put = 2;
        gpu.inner.fb_flush = 1; // acknowledged, then the flush never drains
        let mut scratch = [CoalescedFault::empty(); 16];
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        assert_eq!(cancels(&gpu), 1);
        assert!(ring_state.pending_cancel_global);
        assert!(!ring_state.has_ready_cancelled());

        // a later fatal fault whose cancel does not reach the MMU
        gpu.inner.fb_flush = 0;
        gpu.inner.inv_status = 0x0000_8000;
        let at = ring_state.cached_get as usize;
        buf[at] = make_pkt(0x30_0000, 0x9000_0000, 1, 0, true);
        gpu.inner.put = ring_state.cached_get + 1;
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.inv_status = 0x0020_8001;

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        ring_state.resync(&mut gpu).unwrap();
        assert_eq!(
            cancels(&gpu),
            0,
            "not issued again after the ownership changed"
        );
        assert!(!ring_state.pending_cancel_global);
        let mut handed = Vec::new();
        while let Some(s) = ring_state.take_ready_cancelled(true) {
            let f = s.first_cancelled.unwrap();
            handed.push((f.inst_ptr, f.page_va));
        }
        assert_eq!(handed, [(0x10_0000, 0x7000_0000), (0x20_0000, 0x8000_0000)]);
        assert_eq!(ring_state.free_cancel_slots(), MAX_QUEUED_CANCELLED_FAULTS);
    }

    /// An identity the queue held when the cancel was acknowledged, and that RC recovery got while the FB flush after
    /// it was failing, is not handed on a second time, neither at the give-back, however often the flush failed before
    /// it, nor by a flush that completes: only an identity no queue slot held then is restored there.
    #[test]
    fn a_delivered_identity_is_not_restored_after_an_acknowledged_cancel() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ReplayableFaultRing::new();
        ring_state.enable(&mut gpu, 0x5000_0000, 16, false).unwrap();
        buf[0] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        buf[1] = make_pkt(0x10_0000, 0x7000_0000, 1, 0, true);
        gpu.inner.put = 2;
        let mut scratch = [CoalescedFault::empty(); 1];
        // the first packet is cancelled and its identity kept ready, not delivered
        ring_state
            .service_batch_with_cancel_delivery(
                &mut gpu,
                &mut buf,
                &mut scratch,
                &mut RejectAll,
                false,
            )
            .unwrap();
        assert!(ring_state.has_ready_cancelled());

        // the second has the same identity: the queue holds it already; its cancel is acknowledged, the flush fails,
        // and the ready identity goes to RC recovery
        gpu.inner.fb_flush = 1;
        let s = ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert_eq!(
            s.first_cancelled.map(|f| (f.inst_ptr, f.page_va)),
            Some((0x10_0000, 0x7000_0000))
        );
        assert!(ring_state.pending_cancel_global);

        // the flush completes: the cancel is done, with no identity left to hand on
        let mut completed = ring_state;
        gpu.inner.fb_flush = 0;
        let s = completed
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .unwrap();
        assert!(!completed.pending_cancel_global && s.first_cancelled.is_none());

        // or it fails again, with the identity in no queue slot any more, and the ring is given back
        gpu.inner.fb_flush = 1;
        assert!(ring_state
            .service_batch(&mut gpu, &mut buf, &mut scratch, &mut RejectAll)
            .is_err());
        gpu.inner.fb_flush = 0;
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        ring_state.resync(&mut gpu).unwrap();
        assert!(!ring_state.pending_cancel_global);
        assert!(
            ring_state.take_ready_cancelled(true).is_none(),
            "delivered once already"
        );
        assert_eq!(ring_state.free_cancel_slots(), MAX_QUEUED_CANCELLED_FAULTS);
    }

    /// The hand-over issues a replay still owed, and only that: the cancel owed with it waits for the give-back.
    #[test]
    fn the_hand_over_issues_an_owed_replay_but_not_the_owed_cancel() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        ring_state.record_pending_replay_pdb(None, true);
        ring_state.pending_replay_start = true;
        let replays = ring_state.total_replays;

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(ring_state.total_replays, replays + 1);
        assert!(!ring_state.pending_replay_start);
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_cancel_global);

        // a replay that cannot be issued refuses the take, like an owed GET, and stays owed
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut stalled = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        stalled.record_pending_replay_pdb(None, true);
        stalled.pending_replay_start = true;
        gpu.inner.inv_status = 0x0000_8000;
        assert!(stalled.hand_over(&mut gpu).is_err());
        assert!(stalled.pending_replay_start && stalled.pending_cancel_global);
        // once the MMU takes it again, the next take issues it and goes through
        gpu.inner.inv_status = 0x0020_8001;
        assert_eq!(stalled.hand_over(&mut gpu), Ok(()));
        assert!(!stalled.pending_replay_start && stalled.pending_cancel_global);
    }

    /// A second take while the first give-back is still unsettled writes no GET and issues no cancel: both are from
    /// before the first hand-over. The give-back that then succeeds takes the GET stock moved to, and the owed cancel
    /// becomes a replay. (The kernel refuses a first take whose GET write fails, so a GET is not owed across a
    /// hand-over there; the ring keeps the guard on its own.)
    #[test]
    fn a_take_before_the_give_back_settled_issues_nothing_owed() {
        let mut gpu = FlakyCursorGpu::new();
        let mut buf = [[0u32; 8]; 16];
        let mut ring_state = ring_with_an_owed_cancel(&mut gpu, &mut buf);
        // the GET write did not commit either
        let consumed_to = ring_state.cached_get;
        gpu.inner.get = 0;
        ring_state.hw_get = 0;
        ring_state.pending_get_sync = true;

        gpu.fail_get_writes = true;
        gpu.inner.inv_status = 0x0000_8000;
        assert!(ring_state.hand_over(&mut gpu).is_err());
        assert!(ring_state.pending_get_sync && ring_state.pending_cancel_global);
        // stock serviced the ring up to 3; the give-back cannot read PUT
        gpu.fail_get_writes = false;
        gpu.inner.inv_status = 0x0020_8001;
        gpu.inner.get = 3;
        gpu.inner.put = 4;
        gpu.fail_put_reads = true;
        assert!(ring_state.resync(&mut gpu).is_err());
        assert!(ring_state.needs_resync);

        gpu.inner.writes.clear();
        assert_eq!(ring_state.hand_over(&mut gpu), Ok(()));
        assert_eq!(gpu.inner.get, 3, "GET is not moved back");
        assert_eq!(cancels(&gpu), 0);
        assert!(ring_state.pending_get_sync && ring_state.pending_cancel_global);
        assert_eq!(ring_state.cached_get, consumed_to);

        gpu.fail_put_reads = false;
        ring_state.resync(&mut gpu).unwrap();
        assert_eq!((ring_state.cached_get, ring_state.cached_put), (3, 4));
        assert!(!ring_state.pending_get_sync && !ring_state.pending_cancel_global);
        assert!(ring_state.pending_replay_start);
        assert!(
            !ring_state.has_ready_cancelled(),
            "the abandoned cancel's identities are dropped"
        );
        assert_eq!(cancels(&gpu), 0);
    }
}
