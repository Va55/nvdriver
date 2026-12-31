//! Expected words: stock 580.178.04 run offline with the VBIOS of each board [E], and the replies
//! recorded on a Tesla M10 [O]. The VBIOS here has only the table rows that the replies use.

extern crate std;

use super::*;
use crate::rmapi::nvml_ctrl::read_prom_gm107_clocks;
use std::vec::Vec;

const GM107: [u32; 2] = [0x110, 7];

/// P-state byte, MCLK, GPC2CLK minimum and limit, SYS2CLK minimum and limit (90 %), all MHz, and the
/// first and last step.
type State = (u8, u16, [u16; 2], [u16; 2], [u8; 2]);

/// The table rows of one board.
#[derive(Clone)]
pub(crate) struct Board {
    states: Vec<State>,
    /// MHz, stride, kind.
    steps: Vec<(u16, u8, u8)>,
    /// GPC2CLK in MHz, all in P0. Header bytes 15, 16 and 17 name rows 2, 0 and 1.
    virtual_mhz: [u16; 3],
}

const P8: State = (7, 405, [270, 810], [810, 810], [0, 0]);

/// The steps below 1 GHz, the same on all boards but the K2200.
const LOW_STEPS: [(u16, u8, u8); 6] = [
    (810, 1, 2),
    (540, 1, 2),
    (628, 26, 1),
    (648, 0, 2),
    (784, 26, 1),
    (810, 0, 2),
];

fn board(states: &[State], high: &[u16], virtual_mhz: [u16; 3]) -> Board {
    let high = high.iter().map(|&mhz| (mhz, 0, 1));
    Board {
        states: states.to_vec(),
        steps: LOW_STEPS.into_iter().chain(high).collect(),
        virtual_mhz,
    }
}

/// A GTX 750 Ti (10de:1380), with all its steps. The last one is an unused row.
pub(crate) fn gtx_750_ti() -> Board {
    const HIGH: [u16; 58] = [
        1098, 1124, 1150, 1176, 1202, 1229, 1255, 1281, 1307, 1333, 1359, 1385, 1411, 1438, 1464,
        1490, 1516, 1542, 1568, 1594, 1621, 1647, 1673, 1699, 1725, 1751, 1777, 1803, 1830, 1856,
        1882, 1908, 1934, 1960, 1986, 2012, 2039, 2065, 2091, 2117, 2143, 2169, 2195, 2221, 2248,
        2274, 2300, 2326, 2352, 2378, 2404, 2431, 2457, 2483, 2509, 2535, 2561, 2587,
    ];
    let p0 = (15, 2700, [270, 2613], [1080, 2613], [1, 63]);
    let mut ti = board(&[P8, p0], &HIGH, [2169, 2039, 2039]);
    ti.steps.push((0, 0, 0));
    ti
}

fn gtx_750() -> Board {
    let p0 = (15, 2505, [270, 2692], [1080, 2423], [1, 8]);
    board(&[P8, p0], &[2613, 2640, 2666], [2274, 2117, 2117])
}

fn quadro_k2200() -> Board {
    Board {
        states: [
            (7, 405, [810, 810], [810, 810], [0, 0]),
            (15, 2505, [1803, 2248], [1080, 2613], [1, 3]),
        ]
        .to_vec(),
        steps: [810, 1803, 2091, 2248, 2300]
            .map(|mhz| (mhz, 0, 1))
            .to_vec(),
        virtual_mhz: [2248, 2091, 2091],
    }
}

/// A GTX 950M (10de:139a), which has P5 (byte 10).
fn gtx_950m() -> Board {
    let p5 = (10, 800, [270, 2613], [810, 2613], [1, 8]);
    let p0 = (15, 1001, [270, 2613], [1080, 2613], [1, 8]);
    board(&[P8, p5, p0], &[2561, 2587, 2613], [2248, 1986, 1986])
}

/// The tables in the layout of the GM107 images.
fn rom(board: &Board) -> Vec<u8> {
    let mut rom = std::vec![0u8; 0x900];
    let mut write = |at: usize, bytes: &[u8]| rom[at..at + bytes.len()].copy_from_slice(bytes);
    // BIT with one token, 'P' version 2, and the four table pointers in its data.
    write(0x1b0, &[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 8, 1]);
    write(0x1bc, &[b'P', 2, 0x3c, 0, 0, 3]);
    for (slot, at) in [(0, 4), (0x30, 5), (0x34, 6), (0x38, 8)] {
        write(0x300 + slot, &[0, at]);
    }
    let rows = board.states.len() as u8;
    write(0x400, &[0x40, 0x21, 0x20, 4, 9, rows]);
    write(0x500, &[0x11, 6, 6, 6, 1, rows]);
    let steps = board.steps.len() as u8;
    // One more range: the unused row of the images.
    write(0x600, &[0x10, 7, 8, rows + 1, 5, steps]);
    for (i, &(pstate, mclk, gpc, sys, range)) in board.states.iter().enumerate() {
        let entry = 0x421 + i * (0x20 + 9 * 4);
        write(entry, &[pstate]);
        write(entry + 0x20 + 3 * 4, &mclk.to_le_bytes());
        let key = (u16::from(pstate) << 5).to_le_bytes();
        let row = 0x506 + i * 12;
        write(row, &key);
        write(row + 6, &[4, 90]);
        for (at, mhz) in [(2, gpc[0]), (4, gpc[1]), (8, sys[0]), (10, sys[1])] {
            write(row + at, &mhz.to_le_bytes());
        }
        write(0x607 + i * 8, &key);
        write(0x607 + i * 8 + 2, &range);
    }
    write(0x607 + board.states.len() * 8, &[0x10, 2]);
    for (i, &(mhz, stride, kind)) in board.steps.iter().enumerate() {
        let at = 0x607 + (board.states.len() + 1) * 8 + i * 5;
        write(at, &mhz.to_le_bytes());
        write(at + 2, &[stride, kind]);
    }
    write(0x800, &[0x10, 0x17, 5, 2, 1, 4]);
    write(0x806, &[0xff; 17]);
    write(0x80f, &[2, 0, 1]);
    for (i, mhz) in board.virtual_mhz.into_iter().enumerate() {
        write(0x817 + i * 7, &[15]);
        write(0x817 + i * 7 + 5, &mhz.to_le_bytes());
    }
    write(0x817 + 3 * 7, &[0xff]);
    let sum = rom[0x1b0..0x1bc]
        .iter()
        .fold(0u8, |sum, b| sum.wrapping_add(*b));
    rom[0x1bb] = 0u8.wrapping_sub(sum);
    rom
}

fn read_rom(chip: [u32; 2], rom: &[u8]) -> Option<Gm107Clocks> {
    let mut clocks = Gm107Clocks::EMPTY;
    let word = |at: usize| rom.get(at..at + 4).map_or(0, |b| get(b, 0));
    read_prom_gm107_clocks(chip, |at| Some(word(at as usize - 0x30_0000)), &mut clocks)
        .then_some(clocks)
}

pub(crate) fn read(board: &Board) -> Gm107Clocks {
    read_rom(GM107, &rom(board)).unwrap()
}

/// A request or a reply of `size` bytes: `(offset, word)`, all others 0.
fn words(size: usize, words: &[(usize, u32)]) -> Vec<u8> {
    let mut params = std::vec![0; size];
    for &(at, word) in words {
        put(&mut params, at, word);
    }
    params
}

const A06B: usize = 42_264;
const DOMAINS: [u32; 3] = [0x10, 0x1000, 0x8000];

fn ask_clocks(states: &[u32], domains: &[u32]) -> Vec<u8> {
    let mut ask = words(A06B, &[(4, states.len() as u32), (8, domains.len() as u32)]);
    for (i, &state) in states.iter().enumerate() {
        put(&mut ask, 0x10 + i * 0xa08, state);
        for (k, &domain) in domains.iter().enumerate() {
            put(&mut ask, 0x18 + i * 0xa08 + k * 0x2c, domain);
        }
    }
    ask
}

/// `0x2080a06b` for one P-state and the domains 0x10, 0x1000 and 0x8000: stock's reply.
#[rustfmt::skip]
const STOCK_A06B: [(fn() -> Board, u32, &[(usize, u32)]); 6] = [
    (gtx_750_ti, 0x1, &[
        (0, 1), (4, 1), (8, 3), (0x10, 1), (0x14, 1), (0x18, 0x10), (0x1c, 1), (0x20, 1),
        (0x24, 0x29_32e0), (0x3c, 0xffdc_fb28), (0x40, 0x29_32e0), (0x44, 0x1000), (0x48, 1),
        (0x4c, 2), (0x50, 0x41eb0), (0x54, 0x27_7978), (0x58, 1), (0x5c, 0xc042c),
        (0x60, 0x12_4f80), (0x68, 0xffe1_7b80), (0x6c, 0x1e_8480), (0x70, 0x8000), (0x78, 3),
        (0x7c, 0x10_7ac0), (0x80, 0x23_86ec),
    ]),
    (gtx_750_ti, 0x100, &[
        (4, 1), (8, 3), (0x10, 0x100), (0x18, 0x10), (0x20, 1), (0x24, 0x62e08),
        (0x3c, 0xfffb_5d7a), (0x40, 0x62e08), (0x44, 0x1000), (0x4c, 2), (0x50, 0x41eb0),
        (0x54, 0xc5c10), (0x58, 1), (0x5c, 0xc042c), (0x60, 0xc042c), (0x68, 0xfffb_e150),
        (0x6c, 0x41eb0), (0x70, 0x8000), (0x78, 3), (0x7c, 0xc5c10), (0x80, 0xc5c10),
    ]),
    (gtx_750, 0x1, &[
        (0, 1), (4, 1), (8, 3), (0x10, 1), (0x14, 1), (0x18, 0x10), (0x1c, 1), (0x20, 1),
        (0x24, 0x26_3928), (0x3c, 0xffdf_f4e0), (0x40, 0x26_3928), (0x44, 0x1000), (0x48, 1),
        (0x4c, 2), (0x50, 0x41eb0), (0x54, 0x28_ae10), (0x58, 1), (0x5c, 0xc042c),
        (0x60, 0x12_4f80), (0x68, 0xffe1_7b80), (0x6c, 0x1e_8480), (0x70, 0x8000), (0x78, 3),
        (0x7c, 0x10_7ac0), (0x80, 0x24_9ca8),
    ]),
    (gtx_750, 0x100, &[
        (4, 1), (8, 3), (0x10, 0x100), (0x18, 0x10), (0x20, 1), (0x24, 0x62e08),
        (0x3c, 0xfffb_5d7a), (0x40, 0x62e08), (0x44, 0x1000), (0x4c, 2), (0x50, 0x41eb0),
        (0x54, 0xc5c10), (0x58, 1), (0x5c, 0xc042c), (0x60, 0xc042c), (0x68, 0xfffb_e150),
        (0x6c, 0x41eb0), (0x70, 0x8000), (0x78, 3), (0x7c, 0xc5c10), (0x80, 0xc5c10),
    ]),
    (quadro_k2200, 0x1, &[
        (0, 1), (4, 1), (8, 3), (0x10, 1), (0x14, 1), (0x18, 0x10), (0x1c, 1), (0x20, 1),
        (0x24, 0x26_3928), (0x44, 0x1000), (0x48, 1), (0x4c, 2), (0x50, 0x1b_82f8),
        (0x54, 0x22_4d40), (0x58, 1), (0x5c, 0xf29d6), (0x60, 0x11_a49a), (0x70, 0x8000),
        (0x78, 3), (0x7c, 0x18_c2ac), (0x80, 0x1e_df20),
    ]),
    (quadro_k2200, 0x100, &[
        (4, 1), (8, 3), (0x10, 0x100), (0x18, 0x10), (0x20, 1), (0x24, 0x62e08), (0x44, 0x1000),
        (0x4c, 2), (0x50, 0xc5c10), (0x54, 0xc5c10), (0x58, 1), (0x5c, 0xc1c96), (0x60, 0xc1c96),
        (0x70, 0x8000), (0x78, 3), (0x7c, 0xc5c10), (0x80, 0xc5c10),
    ]),
];

/// `0x2080a026` for the same domains: stock's reply.
#[rustfmt::skip]
const STOCK_A026: [(fn() -> Board, &[(usize, u32)]); 9] = [
    (gtx_750_ti, &[
        (0, 0x200), (4, 2), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x1f_1cd8), (0x24, 0x10), (0x28, 1), (0x2c, 0x29_32e0), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1c_005c),
    ]),
    (gtx_750_ti, &[
        (0, 0x400), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x21_18a8), (0x24, 0x10), (0x28, 1), (0x2c, 0x29_32e0), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1d_c964),
    ]),
    (gtx_750_ti, &[
        (0, 0x800), (4, 1), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x1f_1cd8), (0x24, 0x10), (0x28, 1), (0x2c, 0x29_32e0), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1c_005c),
    ]),
    (gtx_750, &[
        (0, 0x200), (4, 2), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x20_4d88), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1d_1294),
    ]),
    (gtx_750, &[
        (0, 0x400), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x22_b2d0), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1f_3a88),
    ]),
    (gtx_750, &[
        (0, 0x800), (4, 1), (8, 0x30064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x20_4d88), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1d_1294),
    ]),
    (quadro_k2200, &[
        (0, 0x200), (4, 2), (8, 0x20064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x1f_e7f8), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1c_b72c),
    ]),
    (quadro_k2200, &[
        (0, 0x400), (8, 0x20064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x22_4d40), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1e_df20),
    ]),
    (quadro_k2200, &[
        (0, 0x800), (4, 1), (8, 0x20064), (0xc, 1), (0x10, 3), (0x14, 0x1000), (0x18, 1),
        (0x1c, 0x1f_e7f8), (0x24, 0x10), (0x28, 1), (0x2c, 0x26_3928), (0x34, 0x8000), (0x38, 5),
        (0x3c, 0x1c_b72c),
    ]),
];

/// Words of an entry of `0x2080a06b`, from the start of the reply, that are 0 in nvdriver: the offset
/// ranges of MCLK and of GPC2CLK, and the voltages of GPC2CLK.
const A06B_LEFT_OUT: [usize; 6] = [0x3c, 0x40, 0x68, 0x6c, 0x5c, 0x60];

#[test]
fn the_clocks_of_a_pstate_are_those_of_stock() {
    for (board, state, stock) in STOCK_A06B {
        let mut reply = ask_clocks(&[state], &DOMAINS);
        assert_eq!(pstate_clocks(&read(&board()), &mut reply), status::OK);
        let mut want = words(A06B, stock);
        for at in A06B_LEFT_OUT {
            put(&mut want, at, 0);
        }
        assert!(reply == want, "{state:#x} {:x?}", &stock[..12]);
    }
    // Both P-states in one request: stock's entries are those of the single requests.
    let mut reply = ask_clocks(&[1, 0x100], &DOMAINS);
    assert_eq!(pstate_clocks(&read(&gtx_750_ti()), &mut reply), status::OK);
    let mut want = words(A06B, STOCK_A06B[0].2);
    put(&mut want, 4, 2);
    for &(at, word) in STOCK_A06B[1].2.iter().filter(|(at, _)| *at >= 0x10) {
        put(&mut want, at + 0xa08, word);
    }
    for at in A06B_LEFT_OUT {
        put(&mut want, at, 0);
        put(&mut want, at + 0xa08, 0);
    }
    assert!(reply == want);
}

/// Stock, GTX 750 Ti: P5, a P-state that no board has, two bits, and each domain on its own.
#[test]
fn a_pstate_or_a_domain_that_stock_refuses_writes_nothing() {
    let ti = read(&gtx_750_ti());
    let refused = |states: &[u32], domains: &[u32]| {
        let mut reply = ask_clocks(states, domains);
        put(&mut reply, 0, 0x55);
        let want = reply.clone();
        let st = pstate_clocks(&ti, &mut reply);
        assert!(
            matches!(st, status::OK | status::INVALID_ARGUMENT),
            "{st:?}"
        );
        assert!(st == status::OK || reply == want);
        st == status::INVALID_ARGUMENT
    };
    for states in [&[0x20][..], &[2], &[0x101], &[1, 0x20]] {
        assert!(refused(states, &DOMAINS), "{states:x?}");
    }
    let taken: Vec<u32> = (0..32)
        .map(|bit| 1 << bit)
        .chain([0, 0x1010])
        .filter(|&domain| !refused(&[1], &[domain]))
        .collect();
    let stock = [0x10, 0x40, 0x1000, 0x4000, 0x8000, 0x1_0000, 0x8_0000, 0];
    assert_eq!(taken, stock);
    // Too many of a kind; the P-state is not looked at.
    for (at, count) in [(4, 0x11), (8, 0x21), (12, 0x21)] {
        let mut reply = words(A06B, &[(at, count)]);
        assert_eq!(pstate_clocks(&ti, &mut reply), status::INVALID_ARGUMENT);
    }
}

/// Stock clears the answer words that the caller filled, skips a P-state 0, and sets word 0 and the
/// word of the P-state only when P0 is asked with MCLK or GPC2CLK.
#[test]
fn old_words_of_the_caller_are_cleared() {
    let ti = read(&gtx_750_ti());
    let mut reply = ask_clocks(&[1], &[0x8000]);
    for at in [0, 0x14].into_iter().chain((0x1c..0x44).step_by(4)) {
        put(&mut reply, at, 7);
    }
    assert_eq!(pstate_clocks(&ti, &mut reply), status::OK);
    let mut want = ask_clocks(&[1], &[0x8000]);
    for (at, word) in [(0x20, 3), (0x24, 1_080_000), (0x28, 2_328_300)] {
        put(&mut want, at, word);
    }
    assert!(reply == want);

    let mut reply = ask_clocks(&[0, 0], &[0x1000]);
    put(&mut reply, 0x14, 7);
    let want = ask_clocks(&[0, 0], &[0x1000]);
    assert_eq!(pstate_clocks(&ti, &mut reply), status::OK);
    assert!(reply == want);
}

#[test]
fn the_clocks_of_a_virtual_pstate_are_those_of_stock() {
    for (board, stock) in STOCK_A026 {
        let clocks = read(&board());
        let mut reply = words(532, &[(0, stock[0].1), (16, 3)]);
        for (i, domain) in [0x1000, 0x10, 0x8000].into_iter().enumerate() {
            put(&mut reply, 20 + 16 * i, domain);
        }
        assert_eq!(virtual_pstate_info(&clocks, &mut reply), status::OK);
        // Left out of word 8: bits 5 and 6 (PCIe) and bits 16 to 19, which have no known source.
        let mut want = words(532, stock);
        put(&mut want, 8, 4);
        assert_eq!(reply, want);
    }
}

/// Stock, GTX 750 Ti: `(selector, row)`, and one domain at a time.
#[test]
fn virtual_pstates_and_domains_are_refused_as_on_stock() {
    let ti = read(&gtx_750_ti());
    let ask = |selector, row, domain| {
        let request = [
            (0, selector),
            (4, row),
            (8, u32::MAX),
            (16, 1),
            (20, domain),
            (32, 9),
        ];
        let mut reply = words(532, &request);
        let before = reply.clone();
        let st = virtual_pstate_info(&ti, &mut reply);
        assert!(st == status::OK || reply == before);
        // The caller's bits 28 and 29 of word 8 and the last word of an entry stay.
        assert!(st != status::OK || (get(&reply, 8), get(&reply, 32)) == (0x3000_0004, 9));
        (st, get(&reply, 4), get(&reply, 28))
    };
    for (row, khz) in [(0, 2_169_000), (1, 2_039_000), (2, 2_039_000)] {
        assert_eq!(ask(0, row, 0x1000), (status::OK, row, khz));
    }
    for (selector, row) in [(0, 3), (0, 0xff), (1, 0), (0x1000, 0), (0x1_0000, 0)] {
        assert_eq!(ask(selector, row, 0x1000).0, status::NOT_SUPPORTED);
    }
    for selector in [0x600, 0x100_0000] {
        assert_eq!(ask(selector, 0, 0x1000).0, status::INVALID_ARGUMENT);
    }
    let taken: Vec<u32> = (0..32)
        .map(|bit| 1 << bit)
        .chain([0, 0x1010])
        .filter(|&domain| ask(0x200, 0, domain).0 == status::OK)
        .collect();
    let stock = [
        0x10, 0x40, 0x1000, 0x2000, 0x4000, 0x8000, 0x1_0000, 0x8_0000, 0x10_0000,
    ];
    assert_eq!(taken, stock);
    let mut many = words(532, &[(0, 0x200), (16, 33)]);
    assert_eq!(
        virtual_pstate_info(&ti, &mut many),
        status::INVALID_ARGUMENT
    );
}

/// `0x2080a0a7`: a Tesla M10 [O], as on the three boards here [E]; and a GTX 950M [E], which has P5.
#[test]
fn the_pstate_list_is_that_of_stock() {
    let two = [
        (0, 2),
        (4, 9),
        (8, 0x20),
        (0xc, 1),
        (0x10, 0x100),
        (0x14, 0x80),
        (0x18, 0x1_0000),
        (0x588, 1),
        (0x58c, 1),
        (0x590, 0x80),
        (0x594, 0x1_0301),
    ];
    let mut three = two.to_vec();
    (three[1].1, three[10].1) = (0xb, 0x1_0302);
    three.extend([(0x1e0, 1), (0x1e4, 0x20), (0x1e8, 0x80), (0x1ec, 0x1_0101)]);
    for (board, stock) in [
        (gtx_750_ti(), &two[..]),
        (gtx_750(), &two),
        (quadro_k2200(), &two),
        (gtx_950m(), &three),
    ] {
        let mut reply = std::vec![0xa5; 14_988];
        assert_eq!(pstates_info(&read(&board), &mut reply), status::OK);
        assert_eq!(reply, words(14_988, stock));
    }
}

/// `0x2080a060`: stock's words 4, 8, 0x10 and 0x18, on a Tesla M10 too [O]. The others keep the older
/// answer: 0 (stock 0x27, M10 0x37), 0xc (stock 3, M10 1) and 0x14 (stock 5, the voltage rails). Bit
/// 0x40 of word 0x10 is set on stock's desktop boards and not on the M10.
#[test]
fn the_masks_name_what_the_other_replies_have() {
    for board in [gtx_750_ti(), gtx_750(), quadro_k2200()] {
        let mut reply = std::vec![0; 28];
        assert_eq!(pstates_summary(&read(&board), &mut reply), status::OK);
        let want = [0x27, 0x101, 0xe00, 0xa, 0x9_d010, 0, 0x1010];
        assert!((0..7).all(|i| get(&reply, i * 4) == want[i]), "{reply:x?}");
    }
    // Stock's word 8 of a GTX 950M is 0xae0f: its VBIOS names more virtual P-states.
    let mut reply = std::vec![0; 28];
    assert_eq!(pstates_summary(&read(&gtx_950m()), &mut reply), status::OK);
    assert_eq!((get(&reply, 4), get(&reply, 8)), (0x121, 0xe00));
}

/// `0x2080a0a0` and `0x2080a0be`, GTX 750 Ti. The voltage words of a step are left out.
#[test]
fn the_steps_of_the_graphics_clock_are_those_of_stock() {
    let ti = read(&gtx_750_ti());
    // The two ranges and one unused row here; the VBIOS has two unused rows, so stock says 4.
    let mut counts = std::vec![5; 8];
    assert_eq!(step_counts(&ti, &mut counts), status::OK);
    assert_eq!((get(&counts, 0), get(&counts, 4)), (3, 65));

    let mut reply = words(17_348, &[(0, 3), (0xff4, 65)]);
    for i in 0..3 {
        put(&mut reply, 4 + i * 16, i as u32);
    }
    for i in 0..65 {
        put(&mut reply, 0xff8 + i * 0x34, i as u32);
        put(&mut reply, 0xff8 + i * 0x34 + 0x18, 7);
    }
    let ask = reply.clone();
    assert_eq!(clock_steps(&ti, &mut reply), status::OK);
    let row = |at: usize| [4, 8, 12, 16].map(|word| get(&reply, at + word));
    let ranges = [0, 1, 2].map(|i| row(4 + i * 16)[..3].to_vec());
    assert_eq!(ranges[0], [0x100, 0x1000, 0]);
    assert_eq!(ranges[1], [1, 0x1000, 0x3f01]);
    assert_eq!(ranges[2], [0x1_0000, 0, 0]);
    let step = |i: usize| row(0xff8 + i * 0x34);
    for (i, stock) in [
        (0, [810_000, 1, 2, 1]),
        (1, [540_000, 1, 2, 1]),
        (2, [628_000, 26_000, 1, 1]),
        (3, [648_000, 0, 2, 1]),
        (4, [784_000, 26_000, 1, 1]),
        (5, [810_000, 0, 2, 1]),
        (6, [1_098_000, 0, 1, 1]),
        (63, [2_587_000, 0, 1, 1]),
        (64, [0, 0, 0, 1]),
    ] {
        assert_eq!(step(i), stock, "step {i}");
    }
    assert!((0..65).all(|i| (0x14..0x34)
        .step_by(4)
        .all(|at| get(&reply, 0xff8 + i * 0x34 + at) == 0)));
    // The upper part of the list that nvidia-smi prints on a real GTX 750 Ti at 2700 MHz [O].
    const SHOWN: [u32; 58] = [
        1293, 1280, 1267, 1254, 1241, 1228, 1215, 1202, 1189, 1176, 1163, 1150, 1137, 1124, 1110,
        1097, 1084, 1071, 1058, 1045, 1032, 1019, 1006, 993, 980, 967, 954, 941, 928, 915, 901,
        888, 875, 862, 849, 836, 823, 810, 797, 784, 771, 758, 745, 732, 719, 705, 692, 679, 666,
        653, 640, 627, 614, 601, 588, 575, 562, 549,
    ];
    assert!((6..=63).rev().map(|i| step(i)[0] / 2000).eq(SHOWN));

    // A number that the board does not have refuses the request.
    for (at, number) in [(4, 3), (0xff8, 65), (0, 256), (0xff4, 256)] {
        let mut bad = ask.clone();
        put(&mut bad, at, number);
        let want = bad.clone();
        assert_eq!(clock_steps(&ti, &mut bad), status::INVALID_ARGUMENT);
        assert!(bad == want);
    }
}

#[test]
fn the_offset_reply_writes_one_byte() {
    let mut reply = std::vec![0xa5; 904];
    assert_eq!(clock_offsets(&mut reply), status::OK);
    assert!(reply[0] == 0xff && reply[1..].iter().all(|&byte| byte == 0xa5));
}

/// Without a table, with a form that no GM107 image has, or on another chip there is no result.
#[test]
fn unknown_tables_are_refused() {
    let good = rom(&gtx_750_ti());
    assert!(read_rom(GM107, &good).is_some());
    let p0 = 0x421 + 0x20 + 9 * 4;
    for (what, at, byte) in [
        ("no P-state table", 0x301, 0),
        ("P-state table 5.0", 0x400, 0x50),
        ("no BOOST table", 0x331, 0),
        ("no CSTEP table", 0x335, 0),
        ("no Virtual P-state table", 0x339, 0),
        ("P5 without a BOOST row", 0x421, 10),
        ("P-state 12", 0x421, 3),
        ("two rows for P0", 0x421, 15),
        ("no P0", p0, 0xff),
        ("memory clock of 16 GHz", p0 + 0x20 + 3 * 4 + 1, 0x3f),
        ("more steps than there is room for", 0x605, 73),
        ("another kind of step", 0x607 + 3 * 8 + 3, 3),
        ("a range of another domain", 0x607 + 2 * 8, 1),
        ("0x400 names a row in P8", 0x817, 7),
    ] {
        let mut bad = good.clone();
        assert_ne!(bad[at], byte, "{what}");
        bad[at] = byte;
        assert_eq!(read_rom(GM107, &bad), None, "{what}");
    }
    // The unused row 2 names steps of P5, which this board does not have: 64 is the last step.
    for (range, ok) in [([64, 64], true), ([65, 65], false), ([1, 0], false)] {
        let mut rom = good.clone();
        rom[0x617..0x61b].copy_from_slice(&[0x40, 1, range[0], range[1]]);
        assert_eq!(read_rom(GM107, &rom).is_some(), ok, "{range:?}");
    }
    // GM108, GM204, GP104, GV100.
    for chip in [[0x110, 8], [0x120, 4], [0x130, 4], [0x140, 0]] {
        assert_eq!(read_rom(chip, &good), None);
    }
    let mut clocks = read(&gtx_750_ti());
    assert!(!read_prom_gm107_clocks(GM107, |_| None, &mut clocks));
}

/// BOOST rows with a limit that is no clock. Row 0 is P8, row 1 is P0.
#[test]
fn limits_that_are_no_clock_are_refused() {
    let good = rom(&gtx_750_ti());
    let p0 = 0x506 + 12;
    for (what, at, len) in [
        ("P8 graphics minimum", 0x508, 2),
        ("P8 graphics minimum and limit", 0x508, 4),
        ("P0 graphics minimum", p0 + 2, 2),
        ("P0 graphics minimum and limit", p0 + 2, 4),
        ("P0 video minimum and limit", p0 + 8, 4),
    ] {
        let mut bad = good.clone();
        bad[at..at + len].fill(0);
        assert_eq!(read_rom(GM107, &bad), None, "{what}");
    }
}

/// The word that the bus gives for a failed read is not a clock. Before the BIT header it does no harm,
/// because the search passes over that part.
#[test]
fn a_bus_error_in_a_table_is_refused() {
    const BUS_ERROR: u32 = 0xbadf_5040;
    const BIT: u64 = 0x30_01b0;
    let rom = rom(&gtx_750_ti());
    let good = read_rom(GM107, &rom).unwrap();
    let word = |at: u64| {
        let at = at as usize - 0x30_0000;
        rom.get(at..at + 4).map_or(0, |b| get(b, 0))
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut clocks = Gm107Clocks::EMPTY;
    let look = |at| {
        seen.insert(at);
        Some(word(at))
    };
    assert!(read_prom_gm107_clocks(GM107, look, &mut clocks));
    let tables: Vec<u64> = seen.into_iter().filter(|&at| at >= BIT).collect();
    // The memory clock of P0.
    assert!(tables.contains(&0x30_0490));
    let mut with_error = |bad: u64| {
        let read = |at| Some(if at == bad { BUS_ERROR } else { word(at) });
        read_prom_gm107_clocks(GM107, read, &mut clocks).then_some(clocks)
    };
    for at in tables {
        assert_eq!(with_error(at), None, "{at:#x}");
    }
    assert_eq!(with_error(0x30_0100), Some(good));
}

/// Every read of the GM107 clock readers is needed.
#[test]
fn each_failed_read_leaves_the_gm107_clocks_unknown() {
    use crate::rmapi::nvml_ctrl::{
        read_prom_max_clocks, read_prom_no_customer_boost, read_prom_perf_points,
    };
    let rom = rom(&gtx_750_ti());
    let readers: [&dyn Fn(&mut dyn FnMut(u64) -> Option<u32>) -> bool; 4] = [
        &|read| read_prom_gm107_clocks(GM107, read, &mut Gm107Clocks::EMPTY.clone()),
        &|read| read_prom_max_clocks(GM107, read).is_some(),
        &|read| read_prom_no_customer_boost(GM107, read).is_some(),
        &|read| read_prom_perf_points(GM107, read).is_some(),
    ];
    for (which, reader) in readers.iter().enumerate() {
        let known = |fail: usize| {
            let mut reads = 0;
            let known = reader(&mut |at| {
                reads += 1;
                let at = at as usize - 0x30_0000;
                (reads != fail).then(|| rom.get(at..at + 4).map_or(0, |b| get(b, 0)))
            });
            (known, reads)
        };
        let (true, reads) = known(0) else {
            panic!("reader {which}")
        };
        for fail in 1..=reads {
            assert!(!known(fail).0, "reader {which}, read {fail} of {reads}");
        }
    }
}

/// A virtual P-state that the VBIOS does not name is not an error of the table.
#[test]
fn a_virtual_pstate_can_be_missing() {
    let mut rom = rom(&gtx_750_ti());
    rom[0x811] = 0xff;
    let clocks = read_rom(GM107, &rom).unwrap();
    let mut reply = words(532, &[(0, 0x800)]);
    assert_eq!(
        virtual_pstate_info(&clocks, &mut reply),
        status::NOT_SUPPORTED
    );
    let mut masks = std::vec![0; 28];
    assert_eq!(pstates_summary(&clocks, &mut masks), status::OK);
    assert_eq!(get(&masks, 8), 0x600);
}
