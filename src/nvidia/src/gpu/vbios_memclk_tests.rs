//! Expected words are what stock 580.178.04 wrote (`memprog-captures.json` of vbios-lab 0.10.3, values only) and
//! what two cards held. The images are made here: the timing dwords are the recorded register values, and the other
//! table bytes are those that give the recorded words. Every byte that no rule reads holds a filler.

extern crate std;
use std::vec::Vec;

use super::*;
use crate::le;

/// The timing registers of dwords 0 to 10 (`memprog.py`).
const DWORDS: [u32; 11] = [
    0x290, 0x294, 0x298, 0x29c, 0x2a0, 0x2a4, 0x2a8, 0x2ac, 0x2cc, 0x2e8, 0x248,
];
/// The timing registers of dwords 13 to 16 on Pascal.
const MORE: [u32; 4] = [0x390, 0x394, 0x508, 0x2f4];
pub(super) const INFO: usize = 0x400;
pub(super) const CLOCK: usize = 0x800;
pub(super) const TWEAK: usize = 0x1000;
const PLL: usize = 0x1800;
/// The Memory Clock Table: header, row without strap entries, strap entry.
pub(super) const HEADER: usize = 0x1a;
const BASE: usize = 20;
const STRAP: usize = 11;

/// One PLL of the PLL Info Table: id, reference MHz, VCO and input range in MHz, then M, N and P ranges.
pub(super) struct Pll(u8, u16, [u16; 4], [u8; 6]);

/// The limits of the fixtures in `test_memprog.py` of vbios-lab. No recording holds them, and those of the GTX
/// 1070, 1070 Ti and 1080 Ti boards are not known: the P40's give their recorded words.
pub(super) const PASCAL: [Pll; 2] = [
    Pll(0x0c, 27, [800, 1620, 12, 38], [1, 255, 28, 255, 1, 31]),
    Pll(0x04, 250, [2500, 5000, 250, 300], [1, 255, 8, 255, 1, 2]),
];
pub(super) const GM107: [Pll; 2] = [
    Pll(0x0c, 27, [800, 1600, 25, 50], [1, 255, 8, 255, 1, 63]),
    Pll(0x04, 200, [1500, 3000, 100, 250], [1, 255, 8, 255, 1, 63]),
];

pub(super) struct Script {
    name: &'static str,
    mhz: u32,
    /// What the recorded PLL coefficients give.
    khz: u32,
    /// The spread amount: not recorded, the one value that gives the recorded spread words.
    amount: u8,
    words: &'static [(u32, u32)],
}

pub(super) struct Board {
    pub(super) chip: u32,
    pub(super) strap: u32,
    /// The memory type and byte 3 of the information entry (`memprog.md`: 2 on the P40, else 3).
    pub(super) kind: u8,
    pub(super) info3: u8,
    /// The clock limit of the information entry (`memprog.md`: only the GTX 1070 has one).
    pub(super) limit: u16,
    pub(super) pll: &'static [Pll; 2],
    pub(super) scripts: &'static [Script],
}

#[rustfmt::skip]
const RECORDED: [Board; 5] = [
    // nvdriver #530, public stock trace, PMU scripts.
    Board {
        chip: 0x132,
        strap: 0,
        kind: 3,
        info3: 2,
        limit: 0,
        pll: &PASCAL,
        scripts: &[
            Script {
                name: "P40 UP",
                mhz: 3615,
                khz: 3615300,
                amount: 40,
                words: &[
                    (0x132024, 0x00053301), (0x132030, 0x00000004), (0x132034, 0xf9690000), (0x9a0248, 0x982644a6),
                    (0x9a0290, 0x1b72d154), (0x9a0294, 0x29274298), (0x9a0298, 0x881b0a00), (0x9a029c, 0x230040ec),
                    (0x9a02a0, 0xd5840032), (0x9a02a8, 0x0200860f), (0x9a02cc, 0x16133900), (0x9a0300, 0x0000071d),
                    (0x9a0330, 0x00100024), (0x9a0344, 0x00600228), (0x9a0354, 0x00800003), (0x9a0d40, 0x0001e020),
                    (0x9a0338, 0x00300103),
                ],
            },
            Script {
                name: "P40 DOWN",
                mhz: 405,
                khz: 405000,
                amount: 50,
                words: &[
                    (0x132024, 0x00043b01), (0x132030, 0x10000006), (0x132034, 0x06671000), (0x9a0248, 0x041455a6),
                    (0x9a0290, 0x0410190c), (0x9a0294, 0x24310289), (0x9a0298, 0x88050411), (0x9a029c, 0x220018ec),
                    (0x9a02a0, 0xd3618032), (0x9a02a8, 0x0200860b), (0x9a02cc, 0x0a033900), (0x9a0300, 0x00000125),
                    (0x9a0330, 0x00100030), (0x9a0344, 0x00600008), (0x9a0354, 0x00800000), (0x9a0d40, 0x0001e000),
                    (0x9a0338, 0x00300023),
                ],
            },
        ],
    },
    // stock 580.178.04 trace of our own board; image of the same VBIOS version.
    Board {
        chip: 0x117,
        strap: 6,
        kind: 3,
        info3: 3,
        limit: 0,
        pll: &GM107,
        scripts: &[
            Script {
                name: "GTX 750 Ti script 1",
                mhz: 2700,
                khz: 2700000,
                amount: 40,
                words: &[
                    (0x10f248, 0x0c1c44af), (0x10f290, 0x11547c3b), (0x10f294, 0x20d50294), (0x10f298, 0x8c140800),
                    (0x10f29c, 0x230031cc), (0x10f2a0, 0x43630033), (0x10f2a4, 0xa6f270f2), (0x10f2a8, 0x0000860f),
                    (0x10f2cc, 0x110e3400), (0x10f2e8, 0x00000007), (0x10f300, 0x0000007d), (0x10f330, 0x00100014),
                    (0x10f344, 0x00600dd8), (0x10f354, 0x00800002), (0x132004, 0x00011901), (0x132024, 0x000e3701),
                    (0x132034, 0x08d51000), (0x10f338, 0x00300100),
                ],
            },
            Script {
                name: "GTX 750 Ti script 2",
                mhz: 405,
                khz: 405000,
                amount: 50,
                words: &[
                    (0x10f248, 0x0d0844d4), (0x10f290, 0x040e1409), (0x10f294, 0x2431028b), (0x10f298, 0x77040311),
                    (0x10f29c, 0x2300134a), (0x10f2a0, 0x43610033), (0x10f2a4, 0xa6b270c2), (0x10f2a8, 0x0000860b),
                    (0x10f2cc, 0x0f073900), (0x10f2e8, 0x00000006), (0x10f300, 0x00000035), (0x10f330, 0x00100010),
                    (0x10f344, 0x00600008), (0x10f354, 0x00800000), (0x132024, 0x00032c01), (0x132034, 0x08cd1000),
                    (0x10f338, 0x00300120),
                ],
            },
        ],
    },
    // nvdriver #554 at abae3075, gp104_mclk.rs.
    Board {
        chip: 0x134,
        strap: 0,
        kind: 3,
        info3: 3,
        limit: 0,
        pll: &PASCAL,
        scripts: &[
            Script {
                name: "GTX 1070 Ti SEQ_P8_TO_P0",
                mhz: 4004,
                khz: 4006800,
                amount: 40,
                words: &[
                    (0x132004, 0x00010e01), (0x132024, 0x00053401), (0x132030, 0x10000004), (0x132034, 0x09381000),
                    (0x9a0248, 0x992844a7), (0x9a0290, 0x1c78dc58), (0x9a0294, 0x29278299), (0x9a0298, 0x881c0a00),
                    (0x9a029c, 0x230040ec), (0x9a02a0, 0xd5840032), (0x9a02a8, 0x0200860f), (0x9a02cc, 0x17143900),
                    (0x9a0300, 0x00000825), (0x9a0330, 0x00100014), (0x9a0344, 0x00600118), (0x9a0354, 0x00800003),
                    (0x9a0d40, 0x0001e020), (0x9a0338, 0x00300103),
                ],
            },
            Script {
                name: "GTX 1070 Ti SEQ_P2_TO_P5_A",
                mhz: 810,
                khz: 810000,
                amount: 50,
                words: &[
                    (0x132024, 0x00023b01), (0x132030, 0x10000006), (0x132034, 0x06671000), (0x9a0248, 0x061455a8),
                    (0x9a0290, 0x071c2d15), (0x9a0294, 0x2431c28c), (0x9a0298, 0x88070611), (0x9a029c, 0x220018ac),
                    (0x9a02a0, 0xd3618032), (0x9a02a8, 0x0100860b), (0x9a02cc, 0x08053900), (0x9a0300, 0x0000033d),
                    (0x9a0330, 0x00100030), (0x9a0344, 0x00600008), (0x9a0354, 0x00800000), (0x9a0d40, 0x0001e000),
                    (0x9a0338, 0x00300123),
                ],
            },
            Script {
                name: "GTX 1070 Ti SEQ_P5_TO_P8",
                mhz: 405,
                khz: 405000,
                amount: 50,
                words: &[
                    (0x132024, 0x00043b01), (0x9a0248, 0x041455a6), (0x9a0290, 0x0410190c), (0x9a0294, 0x24310289),
                    (0x9a0298, 0x88050411), (0x9a029c, 0x220018ec), (0x9a02a8, 0x0200860b), (0x9a02cc, 0x0a023900),
                    (0x9a0300, 0x00000125), (0x9a0338, 0x00300023),
                ],
            },
            Script {
                name: "GTX 1070 Ti SEQ_COLD_P8_TO_P0",
                mhz: 4004,
                khz: 4006800,
                amount: 40,
                words: &[
                    (0x132004, 0x00010e01), (0x132024, 0x00053401), (0x132030, 0x10000004), (0x132034, 0x09381000),
                    (0x9a0248, 0x992844a7), (0x9a0290, 0x1c78dc58), (0x9a0294, 0x29278299), (0x9a0298, 0x881c0a00),
                    (0x9a029c, 0x230040ec), (0x9a02a0, 0xd5840032), (0x9a02a8, 0x0200860f), (0x9a02cc, 0x17143900),
                    (0x9a0300, 0x00000825), (0x9a0330, 0x00100014), (0x9a0344, 0x00600118), (0x9a0354, 0x00800003),
                    (0x9a0d40, 0x0001e020), (0x9a0338, 0x00300103),
                ],
            },
        ],
    },
    // GTX 1070 branch of nvdriver #1483 at e3a6d9df, gp104_mclk.rs.
    Board {
        chip: 0x134,
        strap: 1,
        kind: 3,
        info3: 3,
        limit: 3800,
        pll: &PASCAL,
        scripts: &[
            Script {
                name: "GTX 1070 SEQ_1070_P8_TO_P0",
                mhz: 4004,
                khz: 4006800,
                amount: 40,
                words: &[
                    (0x132004, 0x00010e01), (0x132024, 0x00053401), (0x132030, 0x10000004), (0x132034, 0x09381000),
                    (0x9a0248, 0x14144444), (0x9a0290, 0x1e64dc50), (0x9a0294, 0x29878297), (0x9a0298, 0x88200b00),
                    (0x9a029c, 0x230040aa), (0x9a02a0, 0xd5840032), (0x9a02a8, 0x0100860f), (0x9a02cc, 0x0a083900),
                    (0x9a0300, 0x00000c15), (0x9a0330, 0x00100014), (0x9a0354, 0x00800003), (0x9a0d40, 0x0001e020),
                    (0x9a0338, 0x00300d03),
                ],
            },
            Script {
                name: "GTX 1070 SEQ_1070_P0_TO_P8",
                mhz: 405,
                khz: 405000,
                amount: 50,
                words: &[
                    (0x132024, 0x00043b01), (0x132030, 0x10000006), (0x132034, 0x06671000), (0x9a0248, 0x041455a6),
                    (0x9a0290, 0x0410190c), (0x9a0294, 0x24310289), (0x9a0298, 0x88050411), (0x9a029c, 0x220018ec),
                    (0x9a02a0, 0xd3618032), (0x9a02a8, 0x0200860b), (0x9a02cc, 0x0a023900), (0x9a0300, 0x00000125),
                    (0x9a0330, 0x00100030), (0x9a0354, 0x00800000), (0x9a0d40, 0x0001e000), (0x9a0338, 0x00300023),
                ],
            },
        ],
    },
    // nvdriver #554 at abae3075, gp10x_mclk_p0.rs.
    Board {
        chip: 0x132,
        strap: 2,
        kind: 8,
        info3: 3,
        limit: 0,
        pll: &PASCAL,
        scripts: &[
            Script {
                name: "GTX 1080 Ti build_seq2_p8_to_p0",
                mhz: 5505,
                khz: 5508000,
                amount: 10,
                words: &[
                    (0x132004, 0x00011401), (0x132024, 0x00053201), (0x132030, 0x10000001), (0x132034, 0x0e5f1000),
                    (0x9a0248, 0x1c144444), (0x9a0290, 0x15469838), (0x9a0294, 0x3115c393), (0x9a0298, 0x55160800),
                    (0x9a029c, 0x2200314a), (0x9a02a0, 0x6d830032), (0x9a02a4, 0x747270b2), (0x9a02a8, 0x51000608),
                    (0x9a02cc, 0x0a063400), (0x9a02e8, 0x00000007), (0x9a0330, 0x00100094), (0x9a0354, 0x00800622),
                    (0x9a0d40, 0x0001e020), (0x9a0338, 0x00300103), (0x9a0300, 0x00000177), (0x9a0340, 0x005008c0),
                    (0x9a0390, 0x2a80052b), (0x9a0394, 0x00003848), (0x9a0508, 0x80000001),
                ],
            },
            Script {
                name: "GTX 1080 Ti build_seq3_p0_to_p5",
                mhz: 810,
                khz: 810000,
                amount: 50,
                words: &[
                    (0x132024, 0x00023b01), (0x132030, 0x10000006), (0x132034, 0x06671000), (0x9a0248, 0x09144444),
                    (0x9a0290, 0x07162d12), (0x9a0294, 0x2411c289), (0x9a0298, 0xaa070411), (0x9a029c, 0x2200194a),
                    (0x9a02a0, 0xd3618032), (0x9a02a4, 0xa6b270a2), (0x9a02a8, 0x0100860b), (0x9a02cc, 0x0a023900),
                    (0x9a02e8, 0x00000006), (0x9a0330, 0x00100030), (0x9a0354, 0x00800400), (0x9a0d40, 0x0001e000),
                    (0x9a0338, 0x00300123), (0x9a0300, 0x00000325), (0x9a0340, 0x005002c0), (0x9a0390, 0x0000092a),
                    (0x9a0394, 0x00003041), (0x9a0508, 0x8000000a),
                ],
            },
            Script {
                name: "GTX 1080 Ti build_seq4_p5_to_p8",
                mhz: 405,
                khz: 405000,
                amount: 50,
                words: &[
                    (0x132024, 0x00043b01), (0x9a0248, 0x05144444), (0x9a0290, 0x040c170a), (0x9a0294, 0x24110289),
                    (0x9a0298, 0xaa040311), (0x9a02cc, 0x0a013900), (0x9a0338, 0x00300023), (0x9a0300, 0x00000025),
                    (0x9a0340, 0x00500180),
                ],
            },
        ],
    },
];

/// LabDennis, nvdriver #3027 / #5106: the registers of a Quadro K2200 (10de:13ba, VBIOS 82.07.A4.00.01) in P0,
/// read from the card. From the card: the words. Made here: the clock table row, strap group 3, byte 3 of the
/// information entry, bits 7:6 of timing byte 46, the spread amount and the PLL limits. 0x132030: the card value
/// is known for bits 31:16 only.
#[rustfmt::skip]
const K2200: Board = Board {
    chip: 0x117,
    strap: 4,
    kind: 3,
    info3: 2,
    limit: 0,
    pll: &GM107,
    scripts: &[Script {
        name: "K2200 P0",
        mhz: 2505,
        khz: 2505600,
        amount: 40,
        words: &[
            (0x10f248, 0x0d0a44d4), (0x10f290, 0x144a7e37), (0x10f294, 0x24f50292), (0x10f298, 0x8c130800),
            (0x10f29c, 0x220032ef), (0x10f2a0, 0x43630033), (0x10f2a4, 0xa6f270c2), (0x10f2a8, 0x0000860f),
            (0x10f2ac, 0x0034bc00), (0x10f2cc, 0x0d073400), (0x10f2e8, 0x00000007), (0x10f300, 0x00000f6d),
            (0x10f354, 0x00000000), (0x10f344, 0x00000000), (0x10fd40, 0x00000020), (0x10f330, 0x00000024),
            (0x132024, 0x000f3901), (0x132030, 0x10000000), (0x132034, 0x08941000), (0x132004, 0x00011801),
        ],
    }],
};

/// forkymcforkface, nvdriver #5106 (comment 8247725506): the registers of a Tesla P4 (10de:1bb3, VBIOS
/// 86.04.55.00.01) under stock 580.178.04 in P0 and P8. From the card: the words and the strap. Made here: the
/// clock table rows, the strap group, byte 3 of the information entry, the spread amounts and the PLL limits.
#[rustfmt::skip]
const P4: Board = Board {
    chip: 0x134,
    strap: 0,
    kind: 3,
    info3: 3,
    limit: 0,
    pll: &PASCAL,
    scripts: &[
        Script {
            name: "Tesla P4 P0",
            mhz: 3003,
            khz: 2999700,
            amount: 40,
            words: &[
                (0x9a0248, 0x943055a5), (0x9a0290, 0x1a6cae50), (0x9a0294, 0x2126c297), (0x9a0298, 0x881a0a00),
                (0x9a029c, 0x220050ec), (0x9a02a0, 0xd5850032), (0x9a02a4, 0xa6b270e2), (0x9a02a8, 0x0200860f),
                (0x9a02ac, 0x0034bc00), (0x9a02cc, 0x15123900), (0x9a02e8, 0x00000006), (0x9a0300, 0x00000615),
                (0x9a0330, 0x00100014), (0x9a0338, 0x00300103), (0x9a0344, 0x00600118), (0x9a0354, 0x00800003),
                (0x9a0d40, 0x0001e020), (0x132004, 0x00010b01), (0x132024, 0x00053201), (0x132030, 0x00000004),
                (0x132034, 0xf98a0000),
            ],
        },
        Script {
            name: "Tesla P4 P8",
            mhz: 405,
            khz: 405000,
            amount: 50,
            words: &[
                (0x9a0248, 0x041455a6), (0x9a0290, 0x0410190c), (0x9a0294, 0x24310289), (0x9a0298, 0x88050411),
                (0x9a029c, 0x220018ec), (0x9a02a0, 0xd3618032), (0x9a02a4, 0xa6b270e2), (0x9a02a8, 0x0200860b),
                (0x9a02ac, 0x0034bc00), (0x9a02cc, 0x0a023900), (0x9a02e8, 0x00000006), (0x9a0300, 0x00000125),
                (0x9a0330, 0x00100030), (0x9a0338, 0x00300023), (0x9a0344, 0x00600008), (0x9a0354, 0x00800000),
                (0x9a0d40, 0x0001e000), (0x132024, 0x00043b01), (0x132030, 0x10000006), (0x132034, 0x06671000),
            ],
        },
    ],
};

/// Where the parts of a made image are: rows of the clock table, one per clock, in the order given.
pub(super) struct Rom {
    pub(super) bytes: Vec<u8>,
    /// The strap entries per clock row, and the one that the board's strap selects.
    straps: usize,
    group: usize,
}

impl Rom {
    pub(super) fn put(&mut self, at: usize, bytes: &[u8]) {
        for (to, byte) in self.bytes[at..].iter_mut().zip(bytes) {
            *to = *byte;
        }
    }

    pub(super) fn put16(&mut self, at: usize, value: u16) {
        self.put(at, &value.to_le_bytes());
    }

    fn row(&self, row: usize) -> usize {
        CLOCK + HEADER + row * (BASE + self.straps * STRAP)
    }

    fn strap_entry(&self, row: usize) -> usize {
        self.row(row) + BASE + self.group * STRAP
    }

    /// The timing row of clock row `row`; row 0 of the Memory Tweak Table is a decoy.
    fn timing(&self, row: usize) -> usize {
        TWEAK + 6 + (row + 1) * (0x44 + 12)
    }

    fn info_entry(&self, entry: usize) -> usize {
        INFO + 7 + entry * 9
    }

    fn set_row(&mut self, row: usize, min: u16, max: u16, amount: u8) {
        let at = self.row(row);
        // Bits 15:14 of both clocks are no part of them.
        self.put16(at, min | 0x8000);
        self.put16(at + 2, if max == 0 { 0 } else { max | 0x4000 });
        self.put(at + 8, &[0x40]);
        self.put(at + 17, &[0x2b, amount]); // spread on and down
        self.put(self.strap_entry(row), &[row as u8 + 1]);
    }

    /// BIT with tokens M (version 2), P (version 2) and C (version 1), and the tables of `board` with `rows` clock
    /// rows of which `group` of `straps` strap entries is the board's.
    pub(super) fn new(board: &Board, rows: usize, straps: usize, group: usize) -> Self {
        // Bit 6 of the filler is clear, so that a flag read at a wrong offset is off.
        let bytes = (0..0x2000usize)
            .map(|i| (i * 37 + 11) as u8 & 0xbf)
            .collect();
        let mut rom = Self {
            bytes,
            straps,
            group,
        };
        rom.put(0x100, b"\xff\xb8BIT\0\0\x01\x0c\x08\x03\0");
        rom.put(0x10c, &[b'M', 2, 13, 0, 0x00, 0x02, 0, 0]);
        rom.put(0x114, &[b'P', 2, 12, 0, 0x40, 0x02, 0, 0]);
        rom.put(0x11c, &[b'C', 1, 14, 0, 0x60, 0x02, 0, 0]);
        let sum = rom.bytes[0x100..0x10c]
            .iter()
            .fold(0u8, |a, b| a.wrapping_add(*b));
        rom.bytes[0x10b] = 0u8.wrapping_sub(sum);
        rom.put16(0x36, 0); // no DCB
        rom.put16(0x201, 0x300); // strap translation table
        rom.put16(0x203, INFO as u16);
        rom.put(0x244, &(CLOCK as u32).to_le_bytes());
        rom.put(0x248, &(TWEAK as u32).to_le_bytes());
        rom.put16(0x268, PLL as u16);

        // Entries 0 to 2 are of another strap, skipped, and of a higher slot; 3 counts; 4 is a second one of its slot.
        rom.put(INFO, &[0x10, 7, 9, 5, 0x08]);
        let strap = board.strap as u8;
        let entries = [
            (strap ^ 1, board.kind, 0, 1),
            (strap, 15, 0, 1),
            (strap, board.kind, 2, 1),
            (strap, board.kind, 1, group as u8),
            (strap, board.kind, 1, group as u8),
        ];
        for (i, (strap, kind, slot, group)) in entries.into_iter().enumerate() {
            let at = rom.info_entry(i);
            let extra = 0xa0 | slot | strap & 0x10 | (group & 0x10) << 2;
            rom.put(at, &[strap << 4 | kind, 0x50 | group & 15]);
            rom.put(
                at + 3,
                &[if i == 3 { board.info3 } else { board.info3 ^ 1 }, extra],
            );
            rom.put16(at + 5, if i == 3 { board.limit | 0xe000 } else { 100 });
        }

        rom.put(
            CLOCK,
            &[
                0x11,
                HEADER as u8,
                BASE as u8,
                STRAP as u8,
                straps as u8,
                rows as u8,
            ],
        );
        for row in 0..rows {
            for k in 0..straps {
                let at = rom.row(row) + BASE + k * STRAP;
                rom.put(at, &[0]);
            }
        }
        rom.put(TWEAK, &[0x20, 6, 0x44, 12, 1, rows as u8 + 1]);
        rom.put(PLL, &[0x40, 6, 17, 3, 14]);
        let decoy = Pll(0x01, 100, [1, 2, 3, 4], [1; 6]);
        for (i, pll) in [&decoy, &board.pll[0], &board.pll[1]]
            .into_iter()
            .enumerate()
        {
            let (entry, record) = (PLL + 6 + i * 17, 0x1900 + i * 0x20);
            rom.put(entry, &[pll.0]);
            rom.put16(entry + 1, record as u16);
            rom.put16(entry + 9, pll.1);
            for (j, clock) in pll.2.into_iter().enumerate() {
                rom.put16(record + 2 * j, clock);
            }
            rom.put(record + 8, &pll.3);
        }
        rom
    }

    /// The image of a board: a clock row per recorded clock, the highest first.
    fn board(board: &Board) -> Self {
        let mut clocks: Vec<u32> = board.scripts.iter().map(|s| s.mhz).collect();
        clocks.sort_unstable_by(|a, b| b.cmp(a));
        clocks.dedup();
        let mut rom = Self::new(board, clocks.len(), 5, 3);
        let fbpa = if board.chip < 0x130 {
            0x10_f000
        } else {
            0x9a_0000
        };
        for (row, &mhz) in clocks.iter().enumerate() {
            for script in board.scripts.iter().filter(|s| s.mhz == mhz) {
                rom.set_row(row, 100, mhz as u16, script.amount);
                let (timing, strap) = (rom.timing(row), rom.strap_entry(row));
                for &(address, value) in script.words {
                    if let Some(i) = DWORDS.iter().position(|&o| fbpa + o == address) {
                        // The fixed bits of GDDR5X are wrong in the timing entry, and come from bit 7 of row byte 17.
                        let fixed = match address & 0xfff {
                            0x2a0 if board.kind == 8 => 0xf800_0000,
                            0x2a8 if board.kind == 8 => 0xc000_8000,
                            _ => 0,
                        };
                        if fixed == 0xf800_0000 && value >> 27 == 13 {
                            let at = rom.row(row) + 17;
                            rom.bytes[at] |= 0x80;
                        }
                        rom.put(timing + 4 * i, &(value ^ fixed).to_le_bytes());
                    } else if let Some(i) = MORE.iter().position(|&o| fbpa + o == address) {
                        rom.put(timing + 4 * (13 + i), &value.to_le_bytes());
                    } else if address == fbpa + 0x330 {
                        // The pair of bits of byte 46 that does not count holds another value.
                        let (high, low) = ((value >> 4 & 3) as u8, (value & 15) as u8);
                        let (at, other) = if board.info3 & 7 == 2 { (6, 4) } else { (4, 6) };
                        let byte46 = high << at | (high ^ 1) << other | 0x0c | low >> 2;
                        rom.put(timing + 45, &[!byte46, byte46, 0xfc | low & 3]);
                    } else if address == fbpa + 0x344 {
                        rom.put(strap + 6, &[(value >> 4) as u8]);
                    } else if address == fbpa + 0xd40 {
                        rom.put(strap + 8, &[0x9f | ((value >> 5 & 1) as u8) << 6]);
                    }
                }
            }
        }
        rom
    }

    fn run(&self, chip: u32, strap: u32, mhz: u32) -> Result<MemClockWords, Refusal> {
        let read = |at: u32| le::get::u32(&self.bytes, at as usize);
        let mut image = VbiosImage::open(read, false)?;
        let chip = BootId::from_pmc_boot(0, chip << 20);
        let mut words = MemClockWords::EMPTY;
        memory_clock_words(&mut image, chip, strap, mhz, &mut words).map(|()| words)
    }
}

fn value(words: &MemClockWords, address: u32) -> Option<u32> {
    words
        .words()
        .iter()
        .find(|w| w.address == address)
        .map(|w| w.value)
}

/// The address and mask of the words from the timing entry and the PLL limits. The bits of control registers have
/// their own test.
fn form(fbpa: u32, gddr5x: bool, dram: bool) -> Vec<(u32, u32)> {
    let mut form: Vec<(u32, u32)> = DWORDS.iter().map(|&o| (fbpa + o, u32::MAX)).collect();
    form.extend([
        (fbpa + 0x300, 0xfff),
        (fbpa + 0x354, 3),
        (fbpa + 0x344, 0xff0),
        (fbpa + 0xd40, 0x20),
        (fbpa + 0x330, 0x3f),
        (fbpa + 0x338, 0xc00),
        (0x13_2024, u32::MAX),
        (0x13_2030, u32::MAX),
        (0x13_2034, u32::MAX),
    ]);
    if gddr5x {
        form.push((fbpa + 0x340, 0xfc0));
    }
    if fbpa == 0x9a_0000 {
        form.extend(MORE.map(|o| (fbpa + o, u32::MAX)));
    }
    if dram {
        form.push((0x13_2004, 0x103f_ffff));
    }
    form
}

/// Compares the words of every script; returns how many recorded values there were. `known` gives the bits of a
/// value that are known.
fn compare(board: &Board, known: fn(u32) -> u32) -> usize {
    let rom = Rom::board(board);
    let mut compared = 0;
    for script in board.scripts {
        let name = script.name;
        let words = rom.run(board.chip, board.strap, script.mhz).expect(name);
        assert_eq!(words.memory_khz, script.khz, "{name}");
        let fbpa = if board.chip < 0x130 {
            0x10_f000
        } else {
            0x9a_0000
        };
        // The DRAM PLL is used above the VCO maximum of the reference PLL, 1620 or 1600 MHz.
        let form = form(fbpa, board.kind == 8, script.mhz > 1620);
        for &(address, mask) in &form {
            let word = words.words().iter().find(|w| w.address == address);
            let has = word.map_or(0, |w| w.mask & mask);
            // These bits are there only if a row of the board has strap byte 6.
            if has != 0 || address != fbpa + 0x344 {
                assert_eq!(has, mask, "{name}: {address:#x}");
            }
        }
        let dram = words.words().iter().any(|w| w.address == 0x13_2004);
        assert_eq!(dram, script.mhz > 1620, "{name}");
        for &(address, recorded) in script.words {
            let (_, mask) = form.iter().find(|w| w.0 == address).expect(name);
            let mask = mask & known(address);
            let got = value(&words, address).expect(name);
            assert_eq!(got & mask, recorded & mask, "{name}: {address:#x}");
            compared += 1;
        }
    }
    compared
}

#[test]
fn words_of_the_13_recorded_scripts() {
    assert_eq!(RECORDED.iter().map(|b| b.scripts.len()).sum::<usize>(), 13);
    let compared: usize = RECORDED.iter().map(|b| compare(b, |_| u32::MAX)).sum();
    assert_eq!(compared, 219);
}

#[test]
fn words_read_from_a_k2200() {
    let known = |address| {
        if address == 0x13_2030 {
            0xffff_0000
        } else {
            u32::MAX
        }
    };
    assert_eq!(compare(&K2200, known), 20);
}

#[test]
fn words_read_from_a_tesla_p4() {
    assert_eq!(compare(&P4, |_| u32::MAX), 41);
}

const P40: &Board = &RECORDED[0];

/// A P40 image with these clock rows (minimum, maximum), each with its row number in MR6.
fn rows(rows: &[(u16, u16)]) -> Rom {
    let mut rom = Rom::new(P40, rows.len(), 5, 3);
    for (row, &(min, max)) in rows.iter().enumerate() {
        rom.set_row(row, min, max, 40);
        let strap = rom.strap_entry(row);
        rom.put(strap + 6, &[row as u8]);
    }
    rom
}

#[test]
fn the_row_is_chosen_by_its_maximum() {
    // Out of order, an unused row, two rows of one maximum at the top and in the middle; the minimum is 900 everywhere.
    let rom = rows(&[
        (900, 810),
        (900, 1500),
        (900, 405),
        (900, 0),
        (900, 810),
        (900, 1500),
    ]);
    let row = |mhz| value(&rom.run(0x132, 0, mhz).unwrap(), 0x9a_0344).map(|v| v >> 4);
    for (mhz, expected) in [
        (100, 2),
        (405, 2),
        (406, 0),
        (810, 0),
        (811, 1),
        (1500, 1),
        (1501, 5),
        (1600, 5),
    ] {
        assert_eq!(row(mhz), Some(expected), "{mhz}");
    }
    assert_eq!(rows(&[(0, 0)]).run(0x132, 0, 405), Err(Refusal::NoClockRow));
}

/// [`rows`] gives strap byte 6 the number of the row.
#[test]
fn strap_byte_6_counts_if_a_row_has_it() {
    let bits = |rom: Rom| {
        let words = rom.run(0x132, 0, 405).unwrap();
        let word = words.words().iter().find(|w| w.address == 0x9a_0344);
        word.map_or(0, |w| w.mask) & 0xff0
    };
    assert_eq!(bits(rows(&[(0, 405)])), 0);
    assert_eq!(bits(rows(&[(0, 405), (0, 810)])), 0xff0);
}

#[test]
fn the_strap_selects_the_entries() {
    let rom = Rom::board(P40);
    assert_eq!(rom.run(0x132, 3, 405), Err(Refusal::NoStrapEntry));
    assert_eq!(rom.run(0x132, 32, 405), Err(Refusal::StrapRange));
    assert_eq!(rom.run(0x117, 16, 405), Err(Refusal::StrapRange));
    assert_eq!(rom.run(0x132, 0, 0), Err(Refusal::ClockRange));
    for chip in [0x108, 0x12b, 0x130, 0x13b, 0x140] {
        assert_eq!(rom.run(chip, 0, 405), Err(Refusal::Chip), "{chip:#x}");
    }
    let chips = [
        0x117, 0x118, 0x120, 0x124, 0x126, 0x132, 0x134, 0x136, 0x137, 0x138,
    ];
    for chip in chips {
        let words = rom.run(chip, 0, 405).unwrap();
        let fbpa = if chip < 0x130 { 0x10_f000 } else { 0x9a_0000 };
        assert_eq!(words.words()[0].address, fbpa + 0x290, "{chip:#x}");
    }
    let strap = |chip: u32| family(BootId::from_pmc_boot(0, chip << 20)).unwrap();
    let maxwell = strap(0x117);
    let pascal = strap(0x132);
    assert_eq!(
        (
            maxwell.strap_register,
            maxwell.strap_shift,
            maxwell.strap_mask
        ),
        (0x10_1000, 2, 15)
    );
    assert_eq!(
        (pascal.strap_register, pascal.strap_shift, pascal.strap_mask),
        (0x10_ebb0, 0, 31)
    );

    // Bit 4 of the strap and of the group are bits 4 and 6 of byte 4.
    let board = Board {
        strap: 0x16,
        ..*P40
    };
    let mut wide = Rom::new(&board, 1, 20, 0x12);
    wide.set_row(0, 100, 405, 50);
    let strap = wide.strap_entry(0);
    wide.put(strap + 6, &[0x5a]);
    assert_eq!(
        value(&wide.run(0x132, 0x16, 405).unwrap(), 0x9a_0344),
        Some(0x5a0)
    );
    assert_eq!(wide.run(0x132, 6, 405), Err(Refusal::NoStrapEntry));
}

#[test]
fn without_an_information_table_the_strap_is_translated_or_taken_as_it_is() {
    // MR1 then has four bits and there is no clock limit.
    let check = |rom: &Rom, strap: u32| {
        let words = rom.run(0x132, strap, 405).unwrap();
        let mask = |address| {
            let word = words.words().iter().find(|w| w.address == address);
            word.map(|w| w.mask)
        };
        assert_eq!(mask(0x9a_0330), Some(0x8f)); // bit 7 is of the strap entry
        assert_eq!(mask(0x9a_0338), Some(0x100)); // bit 8 is of the clock row
        value(&words, 0x9a_0248)
    };
    let expected = value(&Rom::board(P40).run(0x132, 0, 405).unwrap(), 0x9a_0248);
    let mut rom = Rom::board(P40);
    rom.put16(0x203, 0); // no information table
    rom.put(0x300 + 2, &[3]);
    assert_eq!(check(&rom, 2), expected);
    assert_eq!(rom.run(0x132, 16, 405), Err(Refusal::StrapBeyondTable));
    // BIT 'M' version 1 holds the translation table at +3.
    let mut old = Rom::board(P40);
    old.put(0x10c, &[b'M', 1, 5, 0]);
    old.put16(0x203, 0x300);
    old.put(0x300 + 2, &[3]);
    assert_eq!(check(&old, 2), expected);
    rom.put16(0x201, 0); // nor a translation table
    assert_eq!(check(&rom, 3), expected);
}

#[test]
fn bit_c_version_2_holds_the_pll_table_pointer_at_its_start() {
    let mut rom = Rom::board(P40);
    let expected = rom.run(0x132, 0, 405);
    rom.put(0x11c, &[b'C', 2, 24, 0]);
    rom.put(0x260, &(PLL as u32).to_le_bytes());
    assert!(expected.is_ok());
    assert_eq!(rom.run(0x132, 0, 405), expected);
}

#[test]
fn the_clock_limit_counts_above_itself_only() {
    let board = Board { limit: 405, ..*P40 };
    let rom = Rom::board(&board);
    let limit = |mhz| value(&rom.run(0x132, 0, mhz).unwrap(), 0x9a_0338);
    assert_eq!((limit(405), limit(406)), (Some(0), Some(0xc00)));
}

/// Stock 580.178.04, run offline with the VBIOS of a Tesla P40 and memory strap 1 (limit 3800 MHz), writes `0x000040ec` at
/// 3615 MHz, `0x000018ec` at 501 MHz and `0x220018ec` at 500 and 405 MHz. With strap 0 (no limit) the first word is
/// `0x230040ec`, as in the recording.
#[test]
fn the_clock_limit_fixes_the_top_byte_of_a_timing_word() {
    let word = |board: &Board, limit, mhz| {
        let rom = Rom::board(&Board { limit, ..*board });
        let words = rom.run(board.chip, board.strap, mhz).unwrap();
        value(&words, 0x9a_029c).or(value(&words, 0x10_f29c))
    };
    assert_eq!(word(P40, 3800, 3615), Some(0x0000_40ec));
    assert_eq!(word(P40, 3615, 3615), Some(0x0000_40ec));
    assert_eq!(word(P40, 3614, 3615), Some(0x2300_40ec));
    assert_eq!(word(P40, 0, 3615), Some(0x2300_40ec));
    assert_eq!(word(P40, 3800, 405), Some(0x2200_18ec));
    // The row of 405 MHz, with a maximum that covers the first clock above 500 MHz.
    let at = |mhz| {
        let mut rom = Rom::board(&Board {
            limit: 3800,
            ..*P40
        });
        rom.set_row(1, 100, 600, 0);
        value(&rom.run(0x132, 0, mhz).unwrap(), 0x9a_029c)
    };
    assert_eq!((at(500), at(501)), (Some(0x2200_18ec), Some(0x0000_18ec)));

    // The same run for our GTX 750 Ti at 2700 MHz, with a limit put into the driver's copy of the memory entry.
    let gm107 = RECORDED.iter().find(|board| board.chip == 0x117).unwrap();
    assert_eq!(word(gm107, 3800, 2700), Some(0x2200_31cc));
    assert_eq!(word(gm107, 0, 2700), Some(0x2300_31cc));
}

/// Two stock words that the captures lack: `test_gm107_stock_words` and `test_spread_without_width` of
/// `test_memprog.py`. The first is a GTX 750 Ti whose spread step is 1.
#[test]
fn spread_words_of_the_reference_tests() {
    let rom = Rom::board(&RECORDED[1]);
    for mhz in [405, 2700] {
        assert_eq!(
            value(&rom.run(0x117, 6, mhz).unwrap(), 0x13_2030),
            Some(0x1000_1009),
            "{mhz}"
        );
    }
    let setting = Setting {
        m: 1,
        n: 0x34,
        p: 1,
        q: 0x34 << 13 | 0x1555,
    };
    assert_eq!(spread(setting, 0x555, 0, true, 27_000), (1, 0x0555_0555));
}

#[test]
fn spread_bits_of_the_clock_row() {
    let mut rom = Rom::board(P40);
    let ends = |rom: &Rom| value(&rom.run(0x132, 0, 405).unwrap(), 0x13_2034).unwrap();
    let down = ends(&rom); // recorded: 0x06671000, upper limit = SDM
    rom.put(rom.row(1) + 17, &[0xa9]); // spread on, centred: the upper limit moves up as far as the lower one is down
    assert_eq!(ends(&rom) & 0xffff, 2 * (down & 0xffff) - (down >> 16));
    rom.put(rom.row(1) + 17, &[0xaa]); // off
    let off = rom.run(0x132, 0, 405).unwrap();
    assert_eq!(
        (value(&off, 0x13_2030), value(&off, 0x13_2034)),
        (Some(0x1000_0000), Some(0))
    );
}

#[test]
fn what_the_tables_do_not_allow_is_refused() {
    type Change = fn(&mut Rom);
    use Refusal::*;
    let version = VbiosError::Version;
    // Row 0 is 3615 MHz, row 1 is 405 MHz.
    let cases: &[(Change, u32, Refusal)] = &[
        (|r| r.put(0x10c, b"X"), 405, MemoryToken(VbiosError::Absent)),
        (|r| r.put(0x10e, &[12]), 405, MemoryToken(version)),
        (|r| r.put(INFO, &[0x20]), 405, InfoTable(version)),
        (|r| r.put(INFO + 2, &[6]), 405, InfoTable(version)),
        (|r| r.put(INFO + 2, &[13]), 405, InfoTable(version)),
        (|r| r.put(INFO + 3, &[0]), 405, InfoTable(version)),
        (|r| r.put(INFO + 4, &[4]), 405, SelectionMode),
        (|r| r.put(r.info_entry(4) + 1, &[2]), 405, StrapGroups),
        (|r| r.put(r.info_entry(2), &[0x06]), 405, MemoryType),
        (|r| r.put(CLOCK, &[0x10]), 405, ClockTable(version)),
        (|r| r.put(CLOCK + 1, &[0x19]), 405, ClockTable(version)),
        (|r| r.put(CLOCK + 2, &[18]), 405, ClockTable(version)),
        (|r| r.put(TWEAK, &[0x10]), 405, TweakTable(version)),
        (|r| r.put(TWEAK + 2, &[0x34]), 405, TweakTable(version)),
        (|r| r.put(TWEAK + 3, &[11]), 405, TweakTable(version)),
        (|r| r.put(CLOCK + 3, &[8]), 405, StrapIndex),
        (|r| r.put(CLOCK + 4, &[3]), 405, StrapIndex),
        (|r| r.put(r.strap_entry(1), &[0xff]), 405, NoTiming),
        // An all-zero timing entry, as in a GTX 1050 Ti image with strap 2, where stock 580.178.04 builds no script.
        (|r| r.put(r.timing(1), &[0; 48]), 405, NoTiming),
        (|r| r.put(r.strap_entry(1), &[3]), 405, TimingIndex),
        (|r| r.put(0x11c, b"X"), 405, PllPointer(VbiosError::Absent)),
        (|r| r.put(0x11d, &[3]), 405, PllPointer(VbiosError::Absent)),
        (|r| r.put16(0x268, 0), 405, PllPointer(VbiosError::Absent)),
        (|r| r.put(PLL, &[0x30]), 405, PllTable(version)),
        (|r| r.put(PLL + 6 + 17, &[0x07]), 405, PllEntry(0x0c)),
        (|r| r.put(PLL + 6 + 34, &[0x07]), 405, PllEntry(0x04)),
        (
            |r| r.put16(PLL + 6 + 17 + 9, 0),
            405,
            NoReferenceClock(0x0c),
        ),
        (|r| r.put(r.row(1) + 8, &[0xbf]), 405, IntegerPll),
        (|_| {}, 1621, BetweenPlls),
        (|_| {}, 2499, BetweenPlls),
        // N of the DRAM PLL and of the reference PLL from 255 to 8, P of the reference PLL from 63 to 1.
        (|r| r.put(0x1940 + 10, &[255, 8]), 3615, NoDramSetting),
        (|r| r.put(0x1920 + 10, &[255, 8]), 405, NoReferenceSetting),
        (|r| r.put(0x1920 + 12, &[63, 1]), 405, NoReferenceSetting),
        // P from 2 to 1: P = 2 would give 405 MHz.
        (|r| r.put(0x1920 + 12, &[2, 1]), 405, NoReferenceSetting),
        // P from 64 up, with a VCO high enough for it.
        (
            |r| {
                r.put16(0x1920 + 2, 0xffff);
                r.put(0x1920 + 12, &[64, 255]);
            },
            100,
            PllDivider,
        ),
        // Every M and N of the reference PLL at every P, and no DRAM PLL input that they could give.
        (
            |r| {
                r.put(0x1920 + 4, &[0, 0, 0xff, 0xff, 1, 255, 0, 255, 1, 255]);
                r.put16(0x1940 + 4, 0xffff);
            },
            3615,
            SearchLimit,
        ),
    ];
    let board = Rom::board(P40);
    for (i, &(change, mhz, expected)) in cases.iter().enumerate() {
        let mut rom = Rom {
            bytes: board.bytes.clone(),
            ..board
        };
        change(&mut rom);
        assert_eq!(rom.run(0x132, 0, mhz), Err(expected), "case {i}");
    }
}

/// Stock 580.178.04, executed offline with the P40's VBIOS and each of these P limits of the DRAM PLL in it, takes
/// M 1, N 13 and P 1 for 3615 MHz each time. The word of the reference PLL is that of the recording (`P40 UP`).
#[test]
fn the_p_limits_of_the_dram_pll_do_not_count() {
    let mut rom = Rom::board(P40);
    let expected = rom.run(0x132, 0, 3615).unwrap();
    assert_eq!(value(&expected, 0x13_2004), Some(0x0001_0d01));
    assert_eq!(value(&expected, 0x13_2024), Some(0x0005_3301));
    for limits in [[1, 2], [2, 3], [3, 1]] {
        rom.put(0x1940 + 12, &limits);
        assert_eq!(rom.run(0x132, 0, 3615).as_ref(), Ok(&expected));
    }
}

#[test]
fn a_refusal_leaves_the_words_as_they_were() {
    let mut rom = Rom::board(P40);
    let before = rom.run(0x132, 0, 405).unwrap();
    // The last thing that is computed: the PLL.
    rom.put(0x1940 + 10, &[255, 8]);
    let bytes = rom.bytes;
    let mut image = VbiosImage::open(|at| le::get::u32(&bytes, at as usize), false).unwrap();
    let chip = BootId::from_pmc_boot(0, 0x132 << 20);
    let mut words = before;
    let result = memory_clock_words(&mut image, chip, 0, 3615, &mut words);
    assert_eq!((result, &words), (Err(Refusal::NoDramSetting), &before));
}

#[test]
fn cut_and_changed_images_do_not_panic() {
    let board = Rom::board(P40);
    for end in (0..board.bytes.len()).step_by(3) {
        let rom = Rom {
            bytes: board.bytes[..end].to_vec(),
            ..board
        };
        let _ = rom.run(0x132, 0, 3615);
    }
    // xorshift64 with a fixed seed: up to four bytes of the headers and first rows of the tables.
    let mut state = 0x6d65_6d63_6c6b_0001u64;
    let mut next = move |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    let parts = [
        0x100, 0x200, 0x240, INFO, CLOCK, TWEAK, PLL, 0x1900, 0x1920, 0x1940,
    ];
    let mut answered = 0;
    for _ in 0..1500 {
        let mut rom = Rom {
            bytes: board.bytes.clone(),
            ..board
        };
        for _ in 0..1 + next(4) {
            let at = parts[next(parts.len())] + next(0x40);
            rom.put(at, &[[0, 1, 0xff, next(256) as u8][next(4)]]);
        }
        answered += usize::from(rom.run(0x132, 0, [405, 3615, 20_000][next(3)]).is_ok());
    }
    assert!(answered > 100, "{answered}");
}

/// The voltage lines of a GTX 1080 Ti (nvdriver `gp10x_mclk_p0.rs`): 0xd638 is 0x6000 in P0 and 0x3000 in P5. The
/// entry of pin 10 is made here from these two values.
#[test]
fn voltage_lines_of_the_gpio_table() {
    let lines = |rom: &Rom, mhz| {
        let words = rom.run(0x132, 0, mhz).unwrap();
        [0xd630, 0xd638].map(|address| value(&words, address))
    };
    let mut rom = Rom::board(P40);
    for (row, byte) in [0, 0x0c].into_iter().enumerate() {
        rom.put(rom.strap_entry(row) + 2, &[byte]);
    }
    assert_eq!(lines(&rom, 405), [None, None]); // no DCB
    rom.put16(0x36, 0x1c00);
    rom.put(
        0x1c00,
        &[0x41, 27, 0, 8, 0, 0, 0xcb, 0xbd, 0xdc, 0x4e, 0, 0],
    );
    assert_eq!(lines(&rom, 405), [None, None]); // no GPIO table
    rom.put16(0x1c0a, 0x1c40);
    // FBVDDQ on pin 8, an unused entry, FBVREF on pin 10 and a second entry that does not count.
    rom.put(0x1c40, &[0x41, 6, 4, 5, 0, 0]);
    rom.put(0x1c46, &[8, 0x18, 0, 0, 0x9f, 10, 0xff, 0, 0, 0xff]);
    rom.put(0x1c50, &[10, 0x2e, 0, 0, 0x1f, 10, 0x2e, 0, 0, 0xef]);
    assert_eq!(lines(&rom, 3615), [Some(0x0000), Some(0x2000)]);
    assert_eq!(lines(&rom, 405), [Some(0x3000), Some(0x3000)]);
    // Stock with a GTX 750 Ti image that has both lines: FBVDDQ goes to "on" whatever the bit of the row is.
    let words = rom.run(0x117, 0, 405).unwrap();
    assert_eq!(
        [0xd630, 0xd638].map(|a| value(&words, a)),
        [Some(0x0000), Some(0x3000)]
    );
    // The same bit in all rows: FBVDDQ stays. No row with the bit: FBVREF stays.
    rom.put(rom.strap_entry(0) + 2, &[0x04]);
    assert_eq!(lines(&rom, 405), [None, Some(0x3000)]);
    rom.put(rom.strap_entry(1) + 2, &[0]);
    assert_eq!(lines(&rom, 405), [Some(0x0000), None]);
    // The 4.0 table has the states in bits 27 to 30, and no pin with output 1.
    rom.put(0x1c40, &[0x40, 6, 3, 4, 0, 0]);
    rom.put(0x1c46, &[8, 0x18, 1, 0, 8, 0x18, 0, 0x28, 10, 0x2e, 0, 0]);
    assert_eq!(lines(&rom, 405), [Some(0x3000), None]);
    rom.put(0x1c40, &[0x30]);
    let refusal = Refusal::GpioTable(VbiosError::Version);
    assert_eq!(rom.run(0x132, 0, 405), Err(refusal));
}

#[test]
fn extra_training_is_a_bit_of_the_strap_entry() {
    let mut rom = Rom::board(P40);
    let extra = |rom: &Rom, chip| rom.run(chip, 0, 405).unwrap().extra_training;
    for (byte, expected) in [(0x10, true), (0xef, false)] {
        rom.put(rom.strap_entry(1) + 8, &[byte]);
        assert_eq!([0x132, 0x117].map(|chip| extra(&rom, chip)), [expected; 2]);
    }
}

/// What stock 580.178.04 wrote in a switch that it built offline from the VBIOS of a GTX 1050 Ti (GP107). The other
/// Pascal chips give 3499.2 MHz for 3504 MHz.
#[test]
fn gp107_sets_the_reference_pll_to_the_exact_clock() {
    let rom = Rom::board(P40);
    for (mhz, expected) in [
        (3003, [0x0005_3201, 0x01c7_0004, 0xfb4f_01c7]),
        (3100, [0x0006_3901, 0xfd09_1009, 0xf5b0_fd09]),
        (3504, [0x0005_3601, 0xf25f_1009, 0xeb74_f25f]),
        (4004, [0x0005_3401, 0x0ed1_0004, 0x080a_0ed1]),
    ] {
        for chip in [0x137, 0x138] {
            let words = rom.run(chip, 0, mhz).unwrap();
            let pll = [0x13_2024, 0x13_2030, 0x13_2034].map(|a| value(&words, a).unwrap());
            assert_eq!(pll, expected, "{mhz}");
            assert!(words.memory_khz.abs_diff(mhz * 1000) < 100, "{mhz}");
        }
    }
    assert_eq!(rom.run(0x132, 0, 3504).unwrap().memory_khz, 3_499_200);
}
