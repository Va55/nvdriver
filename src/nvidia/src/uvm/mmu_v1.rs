//! Exact Maxwell (GM10x/GM20x) 2-level 40-bit MMU V1 page-table entry encoders and geometry,
//! matching NVIDIA 580.178.04 `nvidia-uvm/uvm_maxwell_mmu.c` and `hwref/maxwell/gm107/dev_mmu.h`
//! bit-for-bit.
//!
//! Layout (`uvm_maxwell_mmu.c:25-35`):
//! - 64 KiB big page: Depth 0 = PDE (`39:26`, 14 bits), Depth 1 = PTE Big (`25:16`, 10 bits) / PTE 4K (`25:12`, 14 bits)
//! - 128 KiB big page: Depth 0 = PDE (`39:27`, 13 bits), Depth 1 = PTE Big (`26:17`, 10 bits) / PTE 4K (`26:12`, 15 bits)

use super::va_space::Protection;

pub const PAGE_4K: u64 = 1 << 12;
pub const PAGE_64K: u64 = 1 << 16;
pub const PAGE_128K: u64 = 1 << 17;
pub const NUM_VA_BITS: u32 = 40;
/// Exclusive upper bound of a 40-bit Maxwell MMU v1 system-memory physical address (28-bit 4 KiB frame).
pub const MAX_SYSMEM_PHYS: u64 = 1u64 << 40;
/// Exclusive upper bound of a 37-bit Maxwell MMU v1 video/peer physical address (25-bit 4 KiB frame).
pub const MAX_VIDMEM_PHYS: u64 = 1u64 << 37;

/// Whether `phys` is 4 KiB-aligned and fits the Maxwell MMU v1 frame field for its aperture
/// (`< 1 << 37` for video/peer, `< 1 << 40` for system memory).
#[inline]
pub const fn phys_in_range(phys: u64, is_video_or_peer: bool) -> bool {
    let limit = if is_video_or_peer {
        MAX_VIDMEM_PHYS
    } else {
        MAX_SYSMEM_PHYS
    };
    (phys & (PAGE_4K - 1)) == 0 && phys < limit
}

/// Whether a table of `bytes` at `phys` in system memory lies in Maxwell's 40-bit range as a whole. A PDE
/// holds only the start of its table ([`phys_in_range`]), so the GPU would walk past the limit unnoticed.
#[inline]
pub const fn sysmem_table_in_range(phys: u64, bytes: u32) -> bool {
    phys_in_range(phys, false)
        && match phys.checked_add(bytes as u64) {
            Some(end) => end <= MAX_SYSMEM_PHYS,
            None => false,
        }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aperture {
    Video,
    Peer(u8),
    SystemCoherent,
}

/// `NV_MMU_PDE_*` (64-bit packed dual PDE: low u32 = BIG, high u32 = SMALL).
pub const PDE_APERTURE_BIG_VIDEO: u64 = 1;
pub const PDE_APERTURE_BIG_SYS_COHERENT: u64 = 2;
pub const PDE_APERTURE_SMALL_VIDEO: u64 = 1 << 32;
pub const PDE_APERTURE_SMALL_SYS_COHERENT: u64 = 2 << 32;
pub const PDE_VOL_SMALL_TRUE: u64 = 1 << 34;
pub const PDE_VOL_BIG_TRUE: u64 = 1 << 35;

/// `NV_MMU_PTE_*` (64-bit Maxwell MMU V1 PTE).
pub const PTE_VALID_TRUE: u64 = 1 << 0;
pub const PTE_PRIVILEGE_TRUE: u64 = 1 << 1;
pub const PTE_READ_ONLY_TRUE: u64 = 1 << 2;
pub const PTE_VOL_TRUE: u64 = 1 << 32;
pub const PTE_APERTURE_VIDEO: u64 = 0 << 33;
pub const PTE_APERTURE_PEER: u64 = 1 << 33;
pub const PTE_APERTURE_SYS_COHERENT: u64 = 2 << 33;
pub const PTE_APERTURE_SYS_NON_COHERENT: u64 = 3 << 33;
pub const PTE_WRITE_DISABLE_TRUE: u64 = 1 << 63;

pub const PTE_KIND_PITCH: u64 = 0x00;
pub const PTE_KIND_SMSKED_MESSAGE: u64 = 0xca;
pub const PTE_KIND_GENERIC_16BX2: u64 = 0xfe;

/// Exact `index_bits_maxwell_64` / `index_bits_maxwell_128`.
#[inline]
pub const fn index_bits(depth: u32, page_size: u64, big_128k: bool) -> u32 {
    match (depth, big_128k) {
        (0, false) => 14,
        (0, true) => 13,
        (1, false) => {
            if page_size == PAGE_4K {
                14
            } else {
                10
            }
        }
        (1, true) => {
            if page_size == PAGE_4K {
                15
            } else {
                10
            }
        }
        _ => 0,
    }
}

/// Number of PDE entries in a Maxwell MMU v1 page directory (`16384` for 64 KiB big-page mode,
/// `8192` for 128 KiB big-page mode).
#[inline]
pub const fn dir_slots(big_128k: bool) -> usize {
    1 << index_bits(0, PAGE_4K, big_128k)
}

/// Number of 4 KiB PTE entries in a Maxwell MMU v1 small page table (`16384` for 64 KiB big-page
/// mode, `32768` for 128 KiB big-page mode).
#[inline]
pub const fn small_pt_slots(big_128k: bool) -> usize {
    1 << index_bits(1, PAGE_4K, big_128k)
}

/// Byte size of the Maxwell MMU v1 root page directory (`128 KiB` for 64 KiB big-page mode,
/// `64 KiB` for 128 KiB big-page mode).
#[inline]
pub const fn pdb_bytes(big_128k: bool) -> u32 {
    (dir_slots(big_128k) * 8) as u32
}

/// Byte size of a Maxwell MMU v1 4 KiB small page table (`128 KiB` for 64 KiB big-page mode,
/// `256 KiB` for 128 KiB big-page mode).
#[inline]
pub const fn small_pt_bytes(big_128k: bool) -> u32 {
    (small_pt_slots(big_128k) * 8) as u32
}

/// Extracts `(pde_index, pte_4k_index)` for a Maxwell MMU v1 virtual address, delegating to
/// [`crate::gpu::legacy_hal::mmu_v1::walk_index_4k`]. `None` when `va` is past the 40 bits the tables cover.
#[inline]
pub const fn va_indices_4k(va: u64, big_128k: bool) -> Option<(u16, u16)> {
    if (va >> NUM_VA_BITS) != 0 {
        return None;
    }
    let shift = if big_128k { 17 } else { 16 };
    match crate::gpu::legacy_hal::mmu_v1::walk_index_4k(va, shift) {
        Some((pde, pte)) => Some((pde as u16, pte as u16)),
        None => None,
    }
}

/// Checked [`make_pde`]: returns `None` if either target address is misaligned or exceeds the
/// Maxwell MMU v1 frame width (`< 1 << 37` for video memory, `< 1 << 40` for system memory).
#[inline]
pub const fn try_make_pde(big: Option<(u64, bool)>, small: Option<(u64, bool)>) -> Option<u64> {
    if let Some((phys, is_video)) = big {
        if !phys_in_range(phys, is_video) {
            return None;
        }
    }
    if let Some((phys, is_video)) = small {
        if !phys_in_range(phys, is_video) {
            return None;
        }
    }
    Some(make_pde(big, small))
}

/// Exact `make_pde_maxwell` (`uvm_maxwell_mmu.c:64-124`).
#[inline]
pub const fn make_pde(big: Option<(u64, bool)>, small: Option<(u64, bool)>) -> u64 {
    let mut pde = 0u64; // SIZE_FULL = 0
    if let Some((phys, is_video)) = big {
        pde |= pde_half_bits(phys, is_video, false);
    }
    if let Some((phys, is_video)) = small {
        pde |= pde_half_bits(phys, is_video, true);
    }
    pde
}

/// Shared Ver1 PDE half packing (`phys >> 12` masked to 25 VID / 28 SYS frame
/// bits, aperture, `VOL`): formula is identical in 580 `make_pde_maxwell` and
/// 470 `big_half_pde_kepler`/`small_half_pde_kepler` for VID/SYS present halves.
pub(crate) const fn pde_half_bits(phys: u64, is_video: bool, small: bool) -> u64 {
    let shifted = phys >> 12;
    if small {
        if is_video {
            PDE_VOL_SMALL_TRUE | PDE_APERTURE_SMALL_VIDEO | ((shifted & 0x01ff_ffff) << 36)
        } else {
            PDE_VOL_SMALL_TRUE | PDE_APERTURE_SMALL_SYS_COHERENT | ((shifted & 0x0fff_ffff) << 36)
        }
    } else if is_video {
        PDE_VOL_BIG_TRUE | PDE_APERTURE_BIG_VIDEO | ((shifted & 0x01ff_ffff) << 4)
    } else {
        PDE_VOL_BIG_TRUE | PDE_APERTURE_BIG_SYS_COHERENT | ((shifted & 0x0fff_ffff) << 4)
    }
}

/// Checked [`make_pte_kind`]: returns `None` if `phys` is misaligned or exceeds the Maxwell
/// MMU v1 frame width (`< 1 << 37` for video/peer, `< 1 << 40` for system memory) or `peer_id > 7`.
#[inline]
pub const fn try_make_pte_kind(
    aperture: Aperture,
    phys: u64,
    prot: Protection,
    cached: bool,
    kind: u64,
) -> Option<u64> {
    let is_video_or_peer = match aperture {
        Aperture::Video => true,
        Aperture::Peer(id) => {
            if id > 7 {
                return None;
            }
            true
        }
        Aperture::SystemCoherent => false,
    };
    if !phys_in_range(phys, is_video_or_peer) {
        return None;
    }
    Some(make_pte_kind(aperture, phys, prot, cached, kind))
}

/// Exact `make_pte_maxwell` (`uvm_maxwell_mmu.c:213-287`) with explicit `NV_MMU_PTE_KIND_*`.
#[inline]
pub const fn make_pte_kind(
    aperture: Aperture,
    phys: u64,
    prot: Protection,
    cached: bool,
    kind: u64,
) -> u64 {
    let shifted = phys >> 12;
    let read_only = matches!(prot, Protection::ReadOnly);
    let pte = match aperture {
        Aperture::SystemCoherent => assemble_pte(
            shifted,
            0x0fff_ffff,
            PTE_APERTURE_SYS_COHERENT,
            read_only,
            cached,
        ),
        Aperture::Video => {
            assemble_pte(shifted, 0x01ff_ffff, PTE_APERTURE_VIDEO, read_only, cached)
        }
        Aperture::Peer(id) => assemble_pte(
            shifted,
            0x01ff_ffff,
            PTE_APERTURE_PEER | (((id as u64) & 0x7) << 29),
            read_only,
            cached,
        ),
    };
    pte | ((kind & 0xff) << 36)
}

/// Shared Ver1 valid-PTE bit packing (VALID, READ_ONLY/WRITE_DISABLE, frame,
/// aperture/peer bits, VOL, KIND=PITCH): identical in 580 Maxwell and 470
/// Kepler once each caller applies its own aperture/width policy.
pub(crate) const fn assemble_pte(
    frame: u64,
    frame_mask: u64,
    aperture_and_peer_bits: u64,
    read_only: bool,
    cached: bool,
) -> u64 {
    let mut pte = PTE_VALID_TRUE | ((frame & frame_mask) << 4) | aperture_and_peer_bits;
    if read_only {
        pte |= PTE_READ_ONLY_TRUE | PTE_WRITE_DISABLE_TRUE;
    }
    if !cached {
        pte |= PTE_VOL_TRUE;
    }
    pte
}

/// Exact `make_pte_maxwell` (`uvm_maxwell_mmu.c:213-287`) with `NV_MMU_PTE_KIND_PITCH`.
#[inline]
pub const fn make_pte(aperture: Aperture, phys: u64, prot: Protection, cached: bool) -> u64 {
    make_pte_kind(aperture, phys, prot, cached, PTE_KIND_PITCH)
}

/// Checked [`make_pte_sys_non_coherent_kind`]: returns `None` if `phys` is misaligned or `>= 1 << 40`.
#[inline]
pub const fn try_make_pte_sys_non_coherent_kind(
    phys: u64,
    prot: Protection,
    cached: bool,
    kind: u64,
) -> Option<u64> {
    if !phys_in_range(phys, false) {
        return None;
    }
    Some(make_pte_sys_non_coherent_kind(phys, prot, cached, kind))
}

/// Exact Maxwell MMU v1 PTE for `NV_MMU_PTE_APERTURE_SYSTEM_NON_COHERENT_MEMORY` (`aperture = 3`).
#[inline]
pub const fn make_pte_sys_non_coherent_kind(
    phys: u64,
    prot: Protection,
    cached: bool,
    kind: u64,
) -> u64 {
    let pte = assemble_pte(
        phys >> 12,
        0x0fff_ffff,
        PTE_APERTURE_SYS_NON_COHERENT,
        matches!(prot, Protection::ReadOnly),
        cached,
    );
    pte | ((kind & 0xff) << 36)
}

/// Checked [`channel_resource_pte`]: returns `None` if `phys` is misaligned or exceeds its aperture width.
#[inline]
pub const fn try_channel_resource_pte(id: u32, phys: u64, is_video: bool) -> Option<u64> {
    if !phys_in_range(phys, is_video) {
        return None;
    }
    Some(channel_resource_pte(id, phys, is_video))
}

/// Maxwell MMU v1 PTE for one 4 KiB page of a `UVM_REGISTER_CHANNEL` context buffer,
/// matching [`super::mmu_v2::channel_resource_pte`] (privileged, cached, pitch; read-only
/// for PRIV_ACCESS_MAP ids 10 and 11).
#[inline]
pub const fn channel_resource_pte(id: u32, phys: u64, is_video: bool) -> u64 {
    let prot = if matches!(id, 10 | 11) {
        Protection::ReadOnly
    } else {
        Protection::ReadWriteAtomic
    };
    let aperture = if is_video {
        Aperture::Video
    } else {
        Aperture::SystemCoherent
    };
    make_pte_kind(aperture, phys, prot, true, PTE_KIND_PITCH) | PTE_PRIVILEGE_TRUE
}

/// Exact `make_sked_reflected_pte_maxwell` (`uvm_maxwell_mmu.c:289-297`).
#[inline]
pub const fn make_sked_reflected_pte() -> u64 {
    PTE_VALID_TRUE | (PTE_KIND_SMSKED_MESSAGE << 36)
}

/// Exact `unmapped_pte_maxwell` (`uvm_maxwell_mmu.c:198-211`).
#[inline]
pub const fn unmapped_pte(page_size: u64) -> u64 {
    if page_size == PAGE_4K {
        0
    } else {
        PTE_PRIVILEGE_TRUE
    }
}

/// Exact `poisoned_pte_maxwell` (`uvm_maxwell_mmu.c:299-315`).
#[inline]
pub const fn poisoned_pte() -> u64 {
    const POISON_ADDR: u64 = 0x1bad000000;
    make_pte(Aperture::Video, POISON_ADDR, Protection::ReadOnly, false) | PTE_PRIVILEGE_TRUE
}

/// The MMU v1 form of a leaf 4 KiB PTE in the Pascal/Volta MMU v2 format
/// ([`super::mmu_v2::make_pte_4k_kind`] and friends), mirroring [`super::mmu_v3::from_v2_pte`]:
/// preserves aperture (video, peer, system coherent, system non-coherent), physical address,
/// read-only protection, caching, privilege, and 8-bit kind. MMU v1 has no `ATOMIC_DISABLE` bit.
///
/// An invalid entry (`PTE_VALID_TRUE == 0`) or a system-memory address above MMU v1's 40-bit
/// limit (`>= 1 << 40`) becomes `0` so an access faults instead of aliasing a lower physical page.
#[inline]
pub const fn from_v2_pte(v2: u64) -> u64 {
    use super::mmu_v2;
    if v2 & mmu_v2::PTE_VALID_TRUE == 0 {
        return 0;
    }
    let kind = v2 >> 56;
    if kind == PTE_KIND_SMSKED_MESSAGE {
        return make_sked_reflected_pte();
    }
    let cached = v2 & mmu_v2::PTE_VOL_TRUE == 0;
    let prot = if v2 & mmu_v2::PTE_READ_ONLY_TRUE != 0 {
        Protection::ReadOnly
    } else {
        Protection::ReadWrite
    };
    let priv_bit = if v2 & mmu_v2::PTE_PRIVILEGE_TRUE != 0 {
        PTE_PRIVILEGE_TRUE
    } else {
        0
    };
    let aperture = (v2 >> 1) & 0x3;
    let pte = if aperture < 2 {
        let phys = ((v2 >> 8) & 0x01ff_ffff) << 12;
        let aper = if aperture == 1 {
            Aperture::Peer(((v2 >> 33) & 0x7) as u8)
        } else {
            Aperture::Video
        };
        make_pte_kind(aper, phys, prot, cached, kind)
    } else {
        let page = (v2 >> 8) & 0x3fff_ffff_ffff;
        if page >> 28 != 0 {
            return 0;
        }
        let phys = page << 12;
        if aperture == 2 {
            make_pte_kind(Aperture::SystemCoherent, phys, prot, cached, kind)
        } else {
            make_pte_sys_non_coherent_kind(phys, prot, cached, kind)
        }
    };
    pte | priv_bit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_maxwell_mmu_v1_encodings() {
        assert_eq!(make_sked_reflected_pte(), 0x0000_0ca0_0000_0001);
        assert_eq!(unmapped_pte(PAGE_4K), 0);
        assert_eq!(unmapped_pte(PAGE_64K), 0x2);
        assert_eq!(poisoned_pte(), 0x8000_0001_1bad_0007);

        let sys = make_pte(
            Aperture::SystemCoherent,
            0x1_2345_6000,
            Protection::ReadWriteAtomic,
            false,
        );
        assert_eq!(sys, 0x0000_0005_0123_4561);

        let vid_ro = make_pte(Aperture::Video, 0x0_7fdf_0000, Protection::ReadOnly, true);
        assert_eq!(vid_ro, 0x8000_0000_007f_df05);

        let peer = make_pte(
            Aperture::Peer(3),
            0x0_8000_1000,
            Protection::ReadWrite,
            true,
        );
        assert_eq!(peer, 0x0000_0002_6080_0011);

        let pde = make_pde(Some((0x0_7ffe_0000, true)), Some((0x1_0000_1000, false)));
        assert_eq!(pde, 0x0100_001e_007f_fe01);

        assert_eq!(dir_slots(false), 16384);
        assert_eq!(small_pt_slots(false), 16384);
        assert_eq!(pdb_bytes(false), 128 * 1024);
        assert_eq!(small_pt_bytes(false), 128 * 1024);
        assert_eq!(dir_slots(true), 8192);
        assert_eq!(small_pt_slots(true), 32768);
        assert_eq!(pdb_bytes(true), 64 * 1024);
        assert_eq!(small_pt_bytes(true), 256 * 1024);

        let va = 0x0000_00f0_0100_6000u64;
        assert_eq!(va_indices_4k(va, false), Some((0x3c00, 0x1006)));
        assert_eq!(va_indices_4k(va, true), Some((0x1e00, 0x1006)));
        for big_128k in [false, true] {
            assert!(va_indices_4k((1 << NUM_VA_BITS) - PAGE_4K, big_128k).is_some());
            assert_eq!(va_indices_4k(1 << NUM_VA_BITS, big_128k), None);
        }

        let kind_pte = make_pte_kind(
            Aperture::Video,
            0x0_7fdf_0000,
            Protection::ReadWrite,
            true,
            PTE_KIND_GENERIC_16BX2,
        );
        assert_eq!(kind_pte, 0x0000_0fe0_007f_df01);

        let nc_pte = make_pte_sys_non_coherent_kind(
            0x1_2345_6000,
            Protection::ReadWrite,
            false,
            PTE_KIND_PITCH,
        );
        assert_eq!(nc_pte, 0x0000_0007_0123_4561);
        let nc_ro = make_pte_sys_non_coherent_kind(
            MAX_SYSMEM_PHYS - PAGE_4K,
            Protection::ReadOnly,
            true,
            PTE_KIND_GENERIC_16BX2,
        );
        assert_eq!(nc_ro, 0x8000_0fe6_ffff_fff5);

        let ctx_pte = channel_resource_pte(0, 0x0_8000_0000, true);
        assert_eq!(ctx_pte, 0x0000_0000_0080_0003);
        let priv_ro = channel_resource_pte(10, 0x0_8000_0000, true);
        assert_eq!(priv_ro, 0x8000_0000_0080_0007);
    }

    #[test]
    fn checked_encoders_reject_overflow_and_misaligned_addresses() {
        assert!(try_make_pde(None, Some((MAX_SYSMEM_PHYS - PAGE_4K, false))).is_some());
        assert_eq!(try_make_pde(None, Some((MAX_SYSMEM_PHYS, false))), None);
        assert_eq!(try_make_pde(Some((MAX_VIDMEM_PHYS, true)), None), None);
        assert_eq!(try_make_pde(None, Some((0x1001, false))), None);

        for bytes in [pdb_bytes(true), small_pt_bytes(false), small_pt_bytes(true)] {
            let last = MAX_SYSMEM_PHYS - bytes as u64;
            assert!(sysmem_table_in_range(last, bytes));
            assert!(!sysmem_table_in_range(last + PAGE_4K, bytes));
            assert!(!sysmem_table_in_range(MAX_SYSMEM_PHYS - PAGE_4K, bytes));
            assert!(!sysmem_table_in_range(MAX_SYSMEM_PHYS, bytes));
            assert!(!sysmem_table_in_range(!(PAGE_4K - 1), bytes));
            assert!(!sysmem_table_in_range(last - 8, bytes));
        }

        assert!(try_make_pte_kind(
            Aperture::SystemCoherent,
            MAX_SYSMEM_PHYS - PAGE_4K,
            Protection::ReadWriteAtomic,
            false,
            PTE_KIND_PITCH,
        )
        .is_some());
        assert_eq!(
            try_make_pte_kind(
                Aperture::SystemCoherent,
                MAX_SYSMEM_PHYS,
                Protection::ReadWriteAtomic,
                false,
                PTE_KIND_PITCH,
            ),
            None
        );
        assert!(try_make_pte_kind(
            Aperture::Video,
            MAX_VIDMEM_PHYS - PAGE_4K,
            Protection::ReadWrite,
            true,
            PTE_KIND_PITCH,
        )
        .is_some());
        assert_eq!(
            try_make_pte_kind(
                Aperture::Video,
                MAX_VIDMEM_PHYS,
                Protection::ReadWrite,
                true,
                PTE_KIND_PITCH,
            ),
            None
        );
        assert_eq!(
            try_make_pte_kind(
                Aperture::Peer(8),
                0x1000,
                Protection::ReadWrite,
                false,
                PTE_KIND_PITCH,
            ),
            None
        );
        assert_eq!(
            try_make_pte_sys_non_coherent_kind(
                MAX_SYSMEM_PHYS,
                Protection::ReadWrite,
                false,
                PTE_KIND_PITCH,
            ),
            None
        );
        assert_eq!(try_channel_resource_pte(0, MAX_VIDMEM_PHYS, true), None);
        assert_eq!(try_channel_resource_pte(0, MAX_SYSMEM_PHYS, false), None);
    }

    #[test]
    fn from_v2_pte_equals_the_v1_encoders() {
        use crate::uvm::mmu_v2;
        for kind in [PTE_KIND_PITCH, PTE_KIND_GENERIC_16BX2] {
            for prot in [
                Protection::ReadOnly,
                Protection::ReadWrite,
                Protection::ReadWriteAtomic,
            ] {
                for cached in [false, true] {
                    let pa = 0x0_7fdf_0000;
                    let v2 = mmu_v2::make_pte_4k_kind(pa, true, prot, cached, kind);
                    let v1 = make_pte_kind(Aperture::Video, pa, prot, cached, kind);
                    assert_eq!(from_v2_pte(v2), v1);

                    let pa = 0x7f_2345_6000; // system memory above 37-bit vidmem width
                    let v2 = mmu_v2::make_pte_4k_kind(pa, false, prot, cached, kind);
                    let v1 = make_pte_kind(Aperture::SystemCoherent, pa, prot, cached, kind);
                    assert_eq!(from_v2_pte(v2), v1);

                    let v2 = mmu_v2::make_pte_sys_non_coherent_4k_kind(pa, prot, cached, kind);
                    let v1 = make_pte_sys_non_coherent_kind(pa, prot, cached, kind);
                    assert_eq!(from_v2_pte(v2), v1);

                    let pa = 0x0_8000_1000;
                    let v2 = mmu_v2::make_pte_peer_4k_kind(pa, 5, prot, cached, kind);
                    let v1 = make_pte_kind(Aperture::Peer(5), pa, prot, cached, kind);
                    assert_eq!(from_v2_pte(v2), v1);
                }
            }
        }

        // Privileged channel resource PTEs round-trip bit-for-bit.
        for is_video in [true, false] {
            for id in [0, 10, 11] {
                let pa = 0x0_8000_0000;
                let v2 = mmu_v2::channel_resource_pte(id, pa, is_video);
                let v1 = channel_resource_pte(id, pa, is_video);
                assert_eq!(from_v2_pte(v2), v1);
            }
        }

        // SKED reflected PTE and invalid entries.
        assert_eq!(
            from_v2_pte(mmu_v2::make_sked_reflected_pte()),
            make_sked_reflected_pte()
        );
        assert_eq!(from_v2_pte(0), 0);
        assert_eq!(from_v2_pte(PTE_KIND_SMSKED_MESSAGE << 56), 0);

        // System memory at the end of MMU v1's 40-bit range, and one page above it.
        let last_sys = MAX_SYSMEM_PHYS - PAGE_4K;
        let v2_ok = mmu_v2::make_pte_4k(last_sys, false, Protection::ReadWrite, true);
        let v1_ok = make_pte(
            Aperture::SystemCoherent,
            last_sys,
            Protection::ReadWrite,
            true,
        );
        assert_eq!(from_v2_pte(v2_ok), v1_ok);

        let v2_hi = mmu_v2::make_pte_4k(MAX_SYSMEM_PHYS, false, Protection::ReadWrite, true);
        assert_eq!(from_v2_pte(v2_hi), 0);
        let v2_nc_hi = mmu_v2::make_pte_sys_non_coherent_4k_kind(
            MAX_SYSMEM_PHYS,
            Protection::ReadWrite,
            true,
            PTE_KIND_PITCH,
        );
        assert_eq!(from_v2_pte(v2_nc_hi), 0);
    }
}
