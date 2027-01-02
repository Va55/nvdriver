use super::*;
use crate::gpu::maxwell_rail::tests::{Rom, CSTEP};
use crate::gpu::rom_bit::BitTokenId;
extern crate std;
use std::vec::Vec;

fn perf<R: FnMut(u32) -> Option<u32>>(image: &mut VbiosImage<R>) -> Token {
    image.token(BitTokenId::Perf, 2..=2, 0x38).unwrap()
}

#[test]
fn cstep_header_and_row_sizes() {
    for (header, index_size, entry_size) in [(6, 4, 5), (7, 8, 5), (8, 8, 8), (9, 13, 9)] {
        let mut rom = Rom::new();
        rom.put(CSTEP, &[0x10, header, index_size, 2, entry_size, 3]);
        let mut image = rom.image();
        let perf = perf(&mut image);
        let cstep = cstep10(&mut image, &perf).unwrap();
        let rows = CSTEP as u32 + u32::from(header);
        let steps = rows + 2 * u32::from(index_size);
        assert_eq!(cstep.ranges.entry(1), Some(rows + u32::from(index_size)));
        assert_eq!(
            cstep.steps.entry(2),
            Some(steps + 2 * u32::from(entry_size))
        );
        assert_eq!(cstep.steps.entry(3), None);
    }
    for (bytes, error) in [
        ([0x11, 7, 4, 1, 5, 1], VbiosError::Version),
        ([0x10, 5, 4, 1, 5, 1], VbiosError::Version),
        ([0x10, 7, 3, 1, 5, 1], VbiosError::Version),
        ([0x10, 7, 4, 1, 4, 1], VbiosError::Version),
    ] {
        let mut rom = Rom::new();
        rom.put(CSTEP, &bytes);
        let mut image = rom.image();
        let perf = perf(&mut image);
        let got = cstep10(&mut image, &perf).map(|_| ());
        assert_eq!(got, Err(error), "{bytes:?}");
    }
}

#[test]
fn a_row_is_that_of_the_domain_0_of_its_pstate() {
    let mut rom = Rom::new();
    // Domain 0 of P0, domain 1 of P8, and domain 0 of P8 with bits above the key set.
    rom.cstep(
        &[(15 << 5, 0, 0), (7 << 5 | 1, 0, 0), (7 << 5 | 0x400, 0, 0)],
        &[],
    );
    let mut image = rom.image();
    let perf = perf(&mut image);
    let ranges = cstep10(&mut image, &perf).unwrap().ranges;
    assert_eq!(gpc_row(&mut image, ranges, 15), Ok(CSTEP as u32 + 7));
    assert_eq!(gpc_row(&mut image, ranges, 7), Ok(CSTEP as u32 + 15));
    assert_eq!(gpc_row(&mut image, ranges, 8), Err(VbiosError::Absent));
}

fn unhex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// The key byte stock makes of bits 9:5 of a row (`_nv000178rm`).
fn key_byte(word: u16) -> u8 {
    match (word >> 5 & 0x1f) as u8 {
        high @ 0..=15 => 15 - high,
        16 => 16,
        _ => 0xff,
    }
}

/// The 28-byte record stock's `_nv000249rm` writes for a step (`0x063f1400`-`0x063f14cb`).
fn stock_step_record([low, high, step, flags, map]: [u8; 5]) -> [u8; 28] {
    let mut record = [0u8; 28];
    let khz = u32::from(u16::from_le_bytes([low, high])) * 1000;
    let step = u32::from(step) * if step <= 1 { 1 } else { 1000 };
    let flags = u32::from(flags & 3) % 3;
    record[0..4].copy_from_slice(&khz.to_le_bytes());
    record[4..8].copy_from_slice(&step.to_le_bytes());
    record[8..12].copy_from_slice(&flags.to_le_bytes());
    record[0x0d] = 1;
    record[0x14] = 2;
    record[0x15] = map;
    record
}

/// Compares the rows the readers find with the original parsers' executed output on locally
/// supplied images. `NV_RS_CSTEP_ORACLE` names a file written by
/// `tools/maxwell_cstep_private_oracle.py`; it is never committed (it holds table bytes of the
/// images). Skipped when unset.
#[test]
fn private_oracle_matches_stock_parser_output() {
    let Ok(path) = std::env::var("NV_RS_CSTEP_ORACLE") else {
        return;
    };
    let text = std::fs::read_to_string(path).unwrap();
    let (mut images, mut records) = (0, 0);
    for block in text.split("image ").skip(1) {
        let label = block.lines().next().unwrap();
        let field = |k: &str| -> Vec<&str> {
            block
                .lines()
                .filter_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
                .collect()
        };
        let cstep_bytes = unhex(field("cstep_table")[0]);
        let boost_bytes = unhex(field("boost_table")[0]);
        let (stock_index, stock_entries, stock_boost) =
            (field("index"), field("entry"), field("boost"));
        let mut rom = Rom::new();
        rom.0.resize(0x2_0000, 0);
        rom.put(CSTEP, &cstep_bytes);
        let boost_at = 0x1_0000;
        rom.put(boost_at, &boost_bytes);
        rom.put(0x200 + 0x30, &(boost_at as u32).to_le_bytes());
        let mut image = rom.image();
        let perf = perf(&mut image);
        images += 1;
        if cstep_bytes.is_empty() {
            assert!(
                stock_index.is_empty() && stock_entries.is_empty(),
                "{label}: CSTEP records without a CSTEP table"
            );
        } else {
            let cstep = cstep10(&mut image, &perf).unwrap();
            let count = if cstep.ranges.count == 0 {
                0
            } else {
                usize::from(cstep.steps.count)
            };
            assert_eq!(count, stock_entries.len(), "{label}");
            for (at, stock) in cstep.steps.entries().zip(&stock_entries) {
                let step = image.bytes(at).unwrap();
                assert_eq!(stock_step_record(step).as_slice(), unhex(stock), "{label}");
            }
            let mut found: Vec<(u8, u8, u8)> = Vec::new();
            for at in cstep.ranges.entries() {
                let word = image.u16(at).unwrap();
                let [first, last] = image.bytes(at + 2).unwrap();
                found.push(if word & 0x1f == 0x10 {
                    (0x81, 0, 1)
                } else {
                    (key_byte(word), first, last.wrapping_add(1))
                });
            }
            if count == 0 {
                found.clear();
            }
            let mut stock: Vec<(u8, u8, u8)> = stock_index
                .iter()
                .map(|h| {
                    let b = unhex(h);
                    (b[1], b[4], b[5])
                })
                .collect();
            found.sort_unstable();
            stock.sort_unstable();
            assert_eq!(found, stock, "{label}");
            records += stock_entries.len() + stock_index.len();
        }
        if boost_bytes.is_empty() {
            assert!(
                stock_boost.is_empty(),
                "{label}: BOOST records without a BOOST table"
            );
        } else if boost_bytes[0] == 0x10 {
            // Stock also takes BOOST 1.0. None of our Kepler and Maxwell images has it, so no reader.
            let refused = boost11(&mut image, &perf).err();
            assert_eq!(refused, Some(VbiosError::Version), "{label}");
        } else {
            let table = boost11(&mut image, &perf).unwrap().whole().unwrap();
            let mut found: Vec<(u8, u32, u32)> = Vec::new();
            for at in table.entries() {
                let word = image.u16(at).unwrap();
                if word & 0x1f != 0x10 {
                    let min = u32::from(image.u16(at + 2).unwrap()) * 1000;
                    let max = u32::from(image.u16(at + 4).unwrap()) * 1000;
                    found.push((key_byte(word), min, max));
                }
            }
            for h in &stock_boost {
                let b = unhex(h);
                let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
                let row = (b[1], word(4), word(8));
                let at = found.iter().position(|d| *d == row);
                found.remove(at.unwrap_or_else(|| panic!("{label}: stock row {row:?}")));
            }
            records += stock_boost.len();
        }
    }
    assert!(images > 0);
    assert!(
        records > 0,
        "configured private oracle contains no compared records"
    );
    std::eprintln!("private oracle: {images} images, {records} records compared");
}
