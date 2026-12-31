//! Tesla P100 (GP100) board IDs and per-board capability flags.
//!
//! Scope: pure classification of the three Tesla P100 PCI device IDs. This
//! module performs no hardware access and changes no runtime gate.
//!
//! Evidence:
//! - Record names, memory sizes and device IDs come from the stock 580.178.04
//!   `rm_get_device_name` table (`hardware::device_name_vectors`, lines
//!   602-604, and `hardware::generated`): `10de:15f7`
//!   "Tesla P100-PCIE-12GB" (12 GiB), `10de:15f8` "Tesla P100-PCIE-16GB"
//!   (16 GiB) and `10de:15f9` "Tesla P100-SXM2-16GB" (16 GiB).
//! - [`Board::has_recorded_tables`] follows the existing 15f8-only gates in
//!   master: `rmapi::gpu::is_gp100_recorded_board` (recorded clock, P-state
//!   and power answers), `gpu::gp100_nonstall::pci_present_mask`,
//!   `rmapi::nvml_ctrl::pwr_limits_for_board` and
//!   `gpu::gp100_cold_post::P100_PCI_ID`. The 15f7 and 15f9 boards keep the
//!   merge-base/generic answers.
//! - [`Board::nvlink_present`] and [`Board::sxm2`] are true only for the SXM2
//!   module (15f9), the GP100 board with NVLink. This flag is board capability,
//!   not the current master link reply: `rmapi::gpu_tests` (`#286`) records
//!   15f8 as having no enabled link and leaves the generic six-link reply for
//!   15f7 (not observed) as well as 15f9. `rmapi::gpu` also records 15f8 as the
//!   board where stock enables no NVLink link, and
//!   `docs/FIELD-REPORT-tesla-p100-stock-baseline.md` separates "P100 SXM2 with
//!   NVLink" from the 12 GB PCIe board.
//! - [`Board::pcie_12gb`] is true only for the 12 GB PCIe board (15f7), as its
//!   record name states.

/// NVIDIA's PCI vendor ID (`10de`).
pub const NVIDIA_VENDOR_ID: u16 = 0x10de;

/// One of the three Tesla P100 (GP100) boards with a distinct PCI device ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    /// `10de:15f7`: Tesla P100-PCIE-12GB.
    Pcie12Gb,
    /// `10de:15f8`: Tesla P100-PCIE-16GB.
    Pcie16Gb,
    /// `10de:15f9`: Tesla P100-SXM2-16GB.
    Sxm216Gb,
}

impl Board {
    /// All three boards, in PCI device ID order.
    pub const ALL: [Self; 3] = [Self::Pcie12Gb, Self::Pcie16Gb, Self::Sxm216Gb];

    /// Name in the stock 580.178.04 `rm_get_device_name` table.
    pub const fn record_name(self) -> &'static str {
        match self {
            Self::Pcie12Gb => "Tesla P100-PCIE-12GB",
            Self::Pcie16Gb => "Tesla P100-PCIE-16GB",
            Self::Sxm216Gb => "Tesla P100-SXM2-16GB",
        }
    }

    /// Board memory in GiB.
    pub const fn memory_gib(self) -> u8 {
        match self {
            Self::Pcie12Gb => 12,
            Self::Pcie16Gb | Self::Sxm216Gb => 16,
        }
    }

    /// PCI device ID; the vendor is [`NVIDIA_VENDOR_ID`].
    pub const fn pci_device_id(self) -> u16 {
        match self {
            Self::Pcie12Gb => 0x15f7,
            Self::Pcie16Gb => 0x15f8,
            Self::Sxm216Gb => 0x15f9,
        }
    }

    /// PCI `(device << 16) | vendor` ID, as stored in `GpuFacts::pci_device_id`.
    pub const fn pci_id(self) -> u32 {
        (self.pci_device_id() as u32) << 16 | NVIDIA_VENDOR_ID as u32
    }

    /// True only for 15f8, the board the recorded-table gates accept.
    pub const fn has_recorded_tables(self) -> bool {
        matches!(self, Self::Pcie16Gb)
    }

    /// True only for the SXM2 module (15f9), the GP100 board with NVLink.
    ///
    /// This is board capability, not the current master link reply: master also
    /// answers six links for the unobserved 15f7 (`rmapi/gpu_tests.rs`, `#286`).
    pub const fn nvlink_present(self) -> bool {
        self.sxm2()
    }

    /// True only for the SXM2 module (15f9).
    pub const fn sxm2(self) -> bool {
        matches!(self, Self::Sxm216Gb)
    }

    /// True only for the 12 GB PCIe board (15f7).
    pub const fn pcie_12gb(self) -> bool {
        matches!(self, Self::Pcie12Gb)
    }
}

/// Classifies a PCI `(vendor_id, device_id)` pair as a Tesla P100 board.
///
/// Returns `None` for a vendor other than NVIDIA (`10de`) and for unknown
/// device IDs, including other GP100 boards such as the Quadro GP100 (`15f0`).
pub const fn classify(vendor_id: u16, device_id: u16) -> Option<Board> {
    if vendor_id != NVIDIA_VENDOR_ID {
        return None;
    }
    match device_id {
        0x15f7 => Some(Board::Pcie12Gb),
        0x15f8 => Some(Board::Pcie16Gb),
        0x15f9 => Some(Board::Sxm216Gb),
        _ => None,
    }
}

/// Classifies a PCI ID packed as `device << 16 | vendor`.
pub const fn classify_pci_id(pci_id: u32) -> Option<Board> {
    classify(pci_id as u16, (pci_id >> 16) as u16)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn the_three_tesla_p100_ids_map_to_their_boards() {
        let expected = [
            (0x15f7, Board::Pcie12Gb, "Tesla P100-PCIE-12GB", 12),
            (0x15f8, Board::Pcie16Gb, "Tesla P100-PCIE-16GB", 16),
            (0x15f9, Board::Sxm216Gb, "Tesla P100-SXM2-16GB", 16),
        ];
        for (device, board, name, gib) in expected {
            assert_eq!(classify(NVIDIA_VENDOR_ID, device), Some(board));
            assert_eq!(board.pci_device_id(), device);
            assert_eq!(board.record_name(), name);
            assert_eq!(board.memory_gib(), gib);
            assert_eq!(
                board.pci_id(),
                (u32::from(device) << 16) | u32::from(NVIDIA_VENDOR_ID)
            );
            assert_eq!(classify_pci_id(board.pci_id()), Some(board));
        }
        assert_eq!(Board::ALL.len(), expected.len());
    }

    #[test]
    fn record_names_match_the_stock_device_name_table() {
        for board in Board::ALL {
            assert_eq!(
                board.record_name(),
                crate::hardware::device_name(board.pci_device_id(), 0xffff, 0xffff),
                "{board:?}"
            );
        }
    }

    #[test]
    fn non_nvidia_vendors_are_rejected() {
        for vendor in [0x0000, 0x1022, 0x10dd, 0x10df, 0xffff] {
            for device in [0x15f7, 0x15f8, 0x15f9] {
                assert_eq!(
                    classify(vendor, device),
                    None,
                    "{vendor:#06x}:{device:#06x}"
                );
                let packed = (u32::from(device) << 16) | u32::from(vendor);
                assert_eq!(classify_pci_id(packed), None, "{packed:#010x}");
            }
        }
        for device in [0x15f7u32, 0x15f8, 0x15f9] {
            assert_eq!(classify_pci_id(device << 16), None);
        }
    }

    #[test]
    fn unknown_nvidia_device_ids_are_rejected() {
        for device in [0x0000, 0x15f0, 0x15f6, 0x15fa, 0x1b06, 0xffff] {
            assert_eq!(classify(NVIDIA_VENDOR_ID, device), None, "{device:#06x}");
            let packed = (u32::from(device) << 16) | u32::from(NVIDIA_VENDOR_ID);
            assert_eq!(classify_pci_id(packed), None, "{packed:#010x}");
        }
        // The swapped vendor/device packing is not a board ID either.
        assert_eq!(classify_pci_id(0x10de_15f7), None);
        assert_eq!(classify_pci_id(0x10de_15f8), None);
        assert_eq!(classify_pci_id(0x10de_15f9), None);
    }

    #[test]
    fn each_board_has_the_expected_capability_flags() {
        let expected = [
            (Board::Pcie12Gb, false, false, false, true),
            (Board::Pcie16Gb, true, false, false, false),
            (Board::Sxm216Gb, false, true, true, false),
        ];
        for (board, recorded, nvlink, sxm2, pcie_12gb) in expected {
            assert_eq!(
                (
                    board.has_recorded_tables(),
                    board.nvlink_present(),
                    board.sxm2(),
                    board.pcie_12gb(),
                ),
                (recorded, nvlink, sxm2, pcie_12gb),
                "{board:?}"
            );
        }
    }

    #[test]
    fn capability_flag_invariants_hold_for_every_board() {
        let count = |f: fn(Board) -> bool| Board::ALL.iter().filter(|&&b| f(b)).count();
        assert_eq!(count(Board::has_recorded_tables), 1);
        assert_eq!(count(Board::nvlink_present), 1);
        assert_eq!(count(Board::sxm2), 1);
        assert_eq!(count(Board::pcie_12gb), 1);
        for board in Board::ALL {
            assert_eq!(board.nvlink_present(), board.sxm2(), "{board:?}");
            assert!(!(board.sxm2() && board.pcie_12gb()), "{board:?}");
            assert!(
                !(board.has_recorded_tables() && board.pcie_12gb()),
                "{board:?}"
            );
            assert!(!(board.has_recorded_tables() && board.sxm2()), "{board:?}");
        }
        let mut devices = Board::ALL.map(Board::pci_device_id);
        devices.sort_unstable();
        assert_eq!(devices, [0x15f7, 0x15f8, 0x15f9]);
        let mut names = Board::ALL.map(Board::record_name);
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "Tesla P100-PCIE-12GB",
                "Tesla P100-PCIE-16GB",
                "Tesla P100-SXM2-16GB"
            ]
        );
    }
}
