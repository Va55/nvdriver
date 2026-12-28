//! `NV0080_CTRL_CMD_GPU_GET_BRAND_CAPS` (`0x00800294`) of a GPU without GSP-RM.
//!
//! Stock 580.178.04 sets the brand once per GPU (`_nv030821rm`) and the control returns it
//! (`_nv022200rm`). `libnvidia-ml` makes `Product Brand` of `nvidia-smi -q` from it when the board is not a Tesla.

use crate::gpu::bar0_poll::is_pri_fault_word;

/// `NV0080_CTRL_GPU_GET_BRAND_CAPS_QUADRO`.
pub const QUADRO: u32 = 1;
/// `NV0080_CTRL_GPU_GET_BRAND_CAPS_NVS`.
pub const NVS: u32 = 2;
/// `NV0080_CTRL_GPU_GET_BRAND_CAPS_TITAN`.
pub const TITAN: u32 = 4;

/// The brand bits of a Maxwell, a Pascal or a GV100. `words` are the BAR0 registers `0x21510` (Tesla fuse, bit 0),
/// `0x214f8` (NVS fuse, bit 0), `0x22400` (Quadro, bit 16) and `0x21ed4` (Titan fuse of GV100, bit 0).
///
/// A word that could not be read (all ones or a PRI error) gives no brand, where stock uses the word as it is (stock
/// divergence SD-165): an unreadable `0x214f8` gives neither NVS nor Quadro, `0x22400` no Quadro, `0x21ed4` no Titan,
/// and `0x21510` neither NVS nor Quadro on a board that is not in the list of `_nv038618rm`.
///
/// Stock looks at the VBIOS too (OBJVBIOS+`0x534` bit 1) before it leaves a Tesla without the Quadro bit; this function
/// does not (stock divergence SD-165).
#[inline(never)]
pub fn from_attach(gv100: bool, pci_device_id: u32, pci_subsystem_id: u32, words: [u32; 4]) -> u32 {
    let [tesla, nvs, quadro, titan] = words;
    let bit = |word: u32, shift: u32| (!is_pri_fault_word(word)).then_some(word >> shift & 1 != 0);
    let device = pci_device_id >> 16;
    // The GPUs of `_nv038618rm`: these Teslas keep the Quadro bit.
    let virtual_workstation = match device {
        0x13bd => pci_subsystem_id >> 16 == 0x1160,
        0x1df6 => pci_subsystem_id >> 16 == 0x13d6,
        0x1db1 | 0x1db3..=0x1db6 => true,
        _ => false,
    };
    let professional = || {
        // `_nv030287rm`: the last 16 of each 64 device ids are professional boards.
        if device & 0x3f < 0x30 || !virtual_workstation && bit(tesla, 0)? {
            return None;
        }
        if bit(nvs, 0)? {
            return Some(NVS);
        }
        bit(quadro, 16)?.then_some(QUADRO)
    };
    // `_nv031107rm` on GV100, `_nv031106rm` on Pascal: TITAN X and TITAN Xp. Maxwell has no Titan bit (`_nv031104rm`).
    let titan = if gv100 {
        bit(titan, 0) == Some(true)
    } else {
        device & !2 == 0x1b00
    };
    professional().unwrap_or(0) | if titan { TITAN } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn pci_id(device: u16) -> u32 {
        (device as u32) << 16 | 0x10de
    }

    #[test]
    fn professional_nvs_quadro_and_consumer_gating() {
        // Consumer device (low 6 bits < 0x30) never gets NVS or Quadro even with fuses set.
        assert_eq!(from_attach(false, pci_id(0x1b06), 0, [0, 1, 1 << 16, 0]), 0);
        // Professional device (low 6 bits >= 0x30): NVS takes precedence over Quadro.
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [0, 1, 1 << 16, 0]),
            NVS
        );
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [0, 0, 1 << 16, 0]),
            QUADRO
        );
        assert_eq!(from_attach(false, pci_id(0x1bb0), 0, [0, 0, 0, 0]), 0);
        // Tesla fuse suppresses NVS/Quadro on non-virtual-workstation boards.
        assert_eq!(from_attach(false, pci_id(0x1bb0), 0, [1, 1, 1 << 16, 0]), 0);
    }

    #[test]
    fn virtual_workstation_allowlist_and_subsystems() {
        let quadro_tesla = [1, 0, 1 << 16, 0];
        // 0x13bd and 0x1df6 require exact upper-16 subsystem IDs.
        assert_eq!(
            from_attach(false, pci_id(0x13bd), 0x1160_10de, quadro_tesla),
            QUADRO
        );
        assert_eq!(
            from_attach(false, pci_id(0x13bd), 0x1161_10de, quadro_tesla),
            0
        );
        assert_eq!(
            from_attach(true, pci_id(0x1df6), 0x13d6_10de, quadro_tesla),
            QUADRO
        );
        assert_eq!(
            from_attach(true, pci_id(0x1df6), 0x13d7_10de, quadro_tesla),
            0
        );
        // GV100 allowlisted IDs keep Quadro regardless of subsystem; 0x1db2 is excluded.
        for dev in [0x1db1, 0x1db3, 0x1db4, 0x1db5, 0x1db6] {
            assert_eq!(from_attach(true, pci_id(dev), 0, quadro_tesla), QUADRO);
        }
        assert_eq!(from_attach(true, pci_id(0x1db2), 0, quadro_tesla), 0);
    }

    #[test]
    fn titan_detection_pascal_vs_gv100() {
        // Pascal TITAN X (0x1b00) and TITAN Xp (0x1b02) match by PCI ID, ignoring words[3].
        assert_eq!(from_attach(false, pci_id(0x1b00), 0, [0, 0, 0, 0]), TITAN);
        assert_eq!(from_attach(false, pci_id(0x1b02), 0, [0, 0, 0, 0]), TITAN);
        assert_eq!(from_attach(false, pci_id(0x1b04), 0, [0, 0, 0, 1]), 0);
        // GV100 uses fuse bit 0 of words[3] and can combine with Quadro.
        assert_eq!(from_attach(true, pci_id(0x1b00), 0, [0, 0, 0, 0]), 0);
        assert_eq!(from_attach(true, pci_id(0x1d81), 0, [0, 0, 0, 1]), TITAN);
        assert_eq!(
            from_attach(true, pci_id(0x1db4), 0, [1, 0, 1 << 16, 1]),
            QUADRO | TITAN
        );
    }

    #[test]
    fn pri_fault_words_suppress_affected_brand_bits() {
        let fault = 0xbadf_1201;
        // Unreadable Tesla fuse suppresses NVS/Quadro on non-vWS devices.
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [u32::MAX, 1, 1 << 16, 0]),
            0
        );
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [fault, 0, 1 << 16, 0]),
            0
        );
        // Unreadable Tesla word with bit 0 clear: must still suppress both NVS and Quadro.
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [0xbadf_1200, 0, 1 << 16, 0]),
            0
        );
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [0xbadf_1200, 1, 1 << 16, 0]),
            0
        );
        // On a vWS device, short-circuiting skips the Tesla fuse read.
        assert_eq!(
            from_attach(true, pci_id(0x1db4), 0, [fault, 0, 1 << 16, 0]),
            QUADRO
        );
        // Unreadable NVS fuse suppresses both NVS and Quadro.
        assert_eq!(
            from_attach(false, pci_id(0x1bb0), 0, [0, fault, 1 << 16, 0]),
            0
        );
        // Unreadable Quadro word suppresses Quadro, while readable NVS still wins.
        assert_eq!(from_attach(false, pci_id(0x1bb0), 0, [0, 0, fault, 0]), 0);
        assert_eq!(from_attach(false, pci_id(0x1bb0), 0, [0, 1, fault, 0]), NVS);
        // Unreadable Titan word on GV100 suppresses Titan without losing Quadro.
        assert_eq!(
            from_attach(true, pci_id(0x1db4), 0, [1, 0, 1 << 16, u32::MAX]),
            QUADRO
        );
        assert_eq!(
            from_attach(true, pci_id(0x1db4), 0, [1, 0, 1 << 16, fault]),
            QUADRO
        );
    }
}
