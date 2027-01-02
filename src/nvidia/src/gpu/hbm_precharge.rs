//! The precharge time (RP) of the HBM2 on the 16 GB Tesla V100 boards. Their VBIOS sets 14 clocks;
//! stock raises it to 20 at every start (`_nv045929rm`), with the memory traffic stopped by the PMU.

use crate::gpu::bar0_poll::is_pri_fault_word;

/// `NV_PFB_FBPA_CONFIG0`, all partitions: RP is in bits 30:24.
pub const FBPA_CONFIG0: u32 = 0x9a_0290;
/// The precharge time stock wants, in memory clocks.
pub const STOCK_RP: u32 = 20;

/// RP in a word read from [`FBPA_CONFIG0`].
pub const fn precharge(config0: u32) -> u32 {
    config0 >> 24 & 0x7f
}

/// The boards whose RP stock sets: the three 16 GB ones.
pub const fn stock_sets_precharge(device_id: u16) -> bool {
    matches!(device_id, 0x1db1 | 0x1db2 | 0x1db4)
}

/// RP is not 20 yet (stock's test). A failed read, which stock does not look for, says no
/// (stock divergence SD-193).
pub const fn needs_stock_precharge(config0: u32) -> bool {
    !is_pri_fault_word(config0) && precharge(config0) != STOCK_RP
}

/// The memory clock may be changed: the last request to the PMU, if one was needed, was answered with
/// success, and RP reads as stock's.
pub const fn precharge_confirmed(answered: bool, config0: u32) -> bool {
    answered && !is_pri_fault_word(config0) && precharge(config0) == STOCK_RP
}

/// Bytes of the variables of [`PRECHARGE_SEQUENCE`]: the ten that stock reserves for every script
/// (`_nv056273rm`) and one for each time stamp.
pub const PRECHARGE_VARIABLE_BYTES: u8 = 12 * 4;
/// Stock's PMU sequence for a board without a display object. An instruction is its opcode, its
/// length in words in bits 23:16, and its arguments. The PMU skips opcode 0x43 unless the memory is
/// stopped.
pub const PRECHARGE_SEQUENCE: [u32; 14] = [
    0x0002_0034, // time stamp into variable 10
    10,
    0x0003_0020, // stop the memory traffic
    1,
    0,
    0x0002_0043, // RP, in all partitions
    STOCK_RP,
    0x0003_0020, // let it go on
    0,
    0,
    0x0002_0034, // time stamp into variable 11
    11,
    0x0002_0016, // end
    0,
];

/// stock divergence SD-5459. Experimental V100 DBI workaround. Preserve the precharge
/// script's traffic stop, resume, timestamp slots and termination.
/// The tested VBIOS has these addresses at offsets 0x8fad and 0x8a22.
/// Their DBI roles are inferred from paired readback and data tests.
pub const V100_MR: u32 = 0x009a_0300;
pub const V100_FBIO: u32 = 0x009a_0594;
/// In the decoded GV100 PMU image from 580.178.04, the three-word
/// 0x21 path at 0xdbde passes its operands to 0xe019. Opcode 0x2e at
/// 0xdc00 passes the delay to 0x1b07. Both 1000 counts are experimental.
/// We have no stock trace of this pair or a specified minimum delay.
pub const V100_DBI_SEQUENCE: [u32; 22] = [
    0x0002_0034,
    10,
    0x0003_0020,
    1,
    0,
    0x0003_0021,
    V100_MR,
    0,
    0x0002_002e,
    1000,
    0x0003_0021,
    V100_FBIO,
    0,
    0x0002_002e,
    1000,
    0x0003_0020,
    0,
    0,
    0x0002_0034,
    11,
    0x0002_0016,
    0,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v100_dbi_writes_only_the_two_observed_words_while_stopped() {
        let s = V100_DBI_SEQUENCE;
        assert_eq!(&s[..5], &PRECHARGE_SEQUENCE[..5]);
        assert_eq!(&s[5..10], &[0x30021, 0x9a0300, 0, 0x2002e, 1000]);
        assert_eq!(&s[10..15], &[0x30021, 0x9a0594, 0, 0x2002e, 1000]);
        assert_eq!(&s[15..], &PRECHARGE_SEQUENCE[7..]);
    }

    /// `CONFIG0` as read on a Tesla V100 PCIe (VBIOS value and after stock) and on a Quadro GV100.
    #[test]
    fn only_a_16_gb_tesla_with_its_vbios_precharge_needs_the_sequence() {
        assert_eq!(precharge(0x0e40_f72d), 14);
        assert_eq!(precharge(0x1440_f72d), 20);
        for device_id in [0x1db1, 0x1db2, 0x1db4] {
            assert!(stock_sets_precharge(device_id));
        }
        for device_id in [0x1db0, 0x1db3, 0x1db5, 0x1db6, 0x1dba] {
            assert!(!stock_sets_precharge(device_id));
        }
        assert!(needs_stock_precharge(0x0e40_f72d));
        assert!(!needs_stock_precharge(0x1440_f72d));
        assert!(!needs_stock_precharge(0xbadf_1100));
    }

    #[test]
    fn a_missing_answer_an_old_value_or_a_failed_read_confirms_nothing() {
        assert!(precharge_confirmed(true, 0x1440_f72d));
        assert!(!precharge_confirmed(false, 0x1440_f72d));
        for config0 in [0x0e40_f72d, 0xbadf_1100, u32::MAX] {
            assert!(!precharge_confirmed(true, config0));
        }
    }

    /// The instructions follow each other without a gap, and RP is set while the memory is stopped.
    #[test]
    fn the_sequence_sets_the_precharge_between_stop_and_go() {
        let (mut at, mut stopped, mut rp, mut stamps) = (0, false, None, 0);
        while at < PRECHARGE_SEQUENCE.len() {
            let word = PRECHARGE_SEQUENCE[at];
            let argument = PRECHARGE_SEQUENCE[at + 1];
            match word & 0xffff {
                0x34 => {
                    assert_eq!(argument, 10 + stamps);
                    assert!(argument * 4 < u32::from(PRECHARGE_VARIABLE_BYTES));
                    stamps += 1;
                }
                0x20 => stopped = argument == 1,
                0x43 => {
                    assert!(stopped);
                    rp = Some(argument);
                }
                0x16 => assert_eq!(at + 2, PRECHARGE_SEQUENCE.len()),
                other => panic!("opcode {other:#x}"),
            }
            at += (word >> 16) as usize;
        }
        assert_eq!((stopped, rp, stamps), (false, Some(20), 2));
        assert_eq!(at, PRECHARGE_SEQUENCE.len());
    }
}
