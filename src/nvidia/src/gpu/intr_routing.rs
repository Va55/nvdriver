//! PMC interrupt routing of GR and the copy engines from the device table (`NV_PTOP_DEVICE_INFO`),
//! and the rate counter of the interrupt handlers. GP100, GP102 and GV100 share them.
use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::mmu::engine_discovery::Chain;

pub const MAX_LCE: usize = 9;

/// PMC bits of GR and the LCEs. `u32::MAX`: not in the table, or masked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routing {
    pub gr_bit: u32,
    /// Index = hardware LCE number.
    pub ce_bit: [u32; MAX_LCE],
}

/// Why there is no routing. A table without GR and LCEs is no error (`Ok(Routing::NONE)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtopError {
    /// A read failed or gave all ones or a PRI fault word.
    Bar0Failed,
    /// The 64 words end inside a record.
    IncompleteChain,
}

impl Routing {
    pub const NONE: Self = Self {
        gr_bit: u32::MAX,
        ce_bit: [u32::MAX; MAX_LCE],
    };

    /// Decodes the 64 words of `NV_PTOP_DEVICE_INFO` (`read(i)` = word `i`), keeping only the LCEs
    /// in `ce_present` (bit `i` = LCE `i`).
    pub fn from_ptop(
        mut read: impl FnMut(u32) -> Option<u32>,
        ce_present: u32,
    ) -> Result<Self, PtopError> {
        let mut out = Self::NONE;
        let mut current = Chain::EMPTY;
        for index in 0..64u32 {
            let word = read(index).ok_or(PtopError::Bar0Failed)?;
            if is_pri_fault_word(word) {
                return Err(PtopError::Bar0Failed);
            }
            let Some(chain) = current.push(word) else {
                continue;
            };
            let Some(enumeration) = chain.enumeration else {
                continue;
            };
            if enumeration & 8 == 0 {
                continue;
            }
            let Some(data) = chain.data else { continue };
            // Keep GP102's existing acceptance rule: DATA bit 30 identifies non-instance data.
            if data & 0x4000_0000 != 0 {
                continue;
            }
            let instance = (data >> 26) & 0xf;
            let interrupt = (enumeration >> 15) & 0x1f;
            match chain.device_type {
                Some(0) if instance == 0 => out.gr_bit = interrupt,
                Some(0x13)
                    if (instance as usize) < MAX_LCE && ce_present & (1 << instance) != 0 =>
                {
                    out.ce_bit[instance as usize] = interrupt
                }
                _ => {}
            }
        }
        if !current.empty() {
            return Err(PtopError::IncompleteChain);
        }
        Ok(out)
    }

    /// The PMC bits of the event slots in `slots`: bit 0 = GR0, bit `1 + i` = LCE `i`.
    pub fn bits_for_slots(&self, slots: u32) -> u32 {
        let mut mask = if slots & 1 != 0 {
            self.gr_stall_mask()
        } else {
            0
        };
        for (index, &bit) in self.ce_bit.iter().enumerate() {
            if bit < 32 && slots & (1 << (index + 1)) != 0 {
                mask |= 1 << bit;
            }
        }
        mask
    }
    /// The PMC non-stall bits to enable.
    pub fn nonstall_mask(&self) -> u32 {
        self.bits_for_slots(u32::MAX)
    }
    /// The PMC stall bit of GR (0 when not decoded).
    pub fn gr_stall_mask(&self) -> u32 {
        if self.gr_bit < 32 {
            1 << self.gr_bit
        } else {
            0
        }
    }
}

pub mod flags {
    pub const TRIPPED: u32 = 1;
    pub const STALL_PARKED: u32 = 2;
    pub const POST_DEFERRED: u32 = 4;
    pub const STALL_LOCK_BUSY: u32 = 8;
    pub const STALL_STORM: u32 = 16;
}

/// `note::SEEN`.
pub fn pack_seen(slots: u32, registered: u32) -> u32 {
    (slots & 0xffff) | registered.min(0xffff) << 16
}

pub fn sat(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}
pub fn errno_note(rc: i32) -> u32 {
    0x8000_0000 | rc.unsigned_abs()
}

/// One event counted against the window `[start, start + window_ns)`. Returns the new window start,
/// the count and whether more than `limit` events fell into the window. An event at or after the end
/// of the window, or before its start, starts a new one.
pub fn rate_tick(start: u64, count: u32, now: u64, window_ns: u64, limit: u32) -> (u64, u32, bool) {
    if count == 0 || now < start || now - start >= window_ns {
        return (now, 1, limit == 0);
    }
    let next = count.saturating_add(1);
    (start, next, count >= limit)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    #[allow(dead_code)]
    mod engine_cache_vectors {
        include!("../mmu/engine_cache_vectors.rs");
    }

    // Retained GP100 decoder for parity checks on well-formed PTOP tables.
    fn old_gp100(words: &[u32; 64], ce_present: u32) -> Routing {
        let mut out = Routing::NONE;
        let (mut kind, mut instance, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for &word in words {
            if word == u32::MAX {
                break;
            }
            match word & 3 {
                0 => continue,
                1 => instance = (word >> 26) & 0xf,
                2 if word & 8 != 0 => intr = (word >> 15) & 0x1f,
                2 => {}
                _ => kind = (word >> 2) & 0x1fff_ffff,
            }
            if word & 0x8000_0000 != 0 {
                continue;
            }
            if kind == 0 && intr < 32 {
                out.gr_bit = intr
            } else if kind == 0x13
                && (instance as usize) < MAX_LCE
                && intr < 32
                && ce_present & (1 << instance) != 0
            {
                out.ce_bit[instance as usize] = intr;
            }
            kind = u32::MAX;
            instance = 0;
            intr = u32::MAX;
        }
        out
    }

    // Retained GV100 decoder for parity checks on well-formed PTOP tables.
    fn old_gv100(words: &[u32; 64]) -> Routing {
        let mut out = Routing::NONE;
        let (mut kind, mut instance, mut intr) = (u32::MAX, 0u32, u32::MAX);
        for &word in words {
            match word & 3 {
                0 => continue,
                1 => instance = (word >> 26) & 0xf,
                2 if word & 8 != 0 => intr = (word >> 15) & 0x1f,
                2 => {}
                _ => kind = (word >> 2) & 0x1fff_ffff,
            }
            if word & 0x8000_0000 != 0 {
                continue;
            }
            if kind == 0 && intr < 32 {
                out.gr_bit = intr
            } else if kind == 0x13 && instance < 9 && intr < 32 {
                out.ce_bit[instance as usize] = intr;
            }
            kind = u32::MAX;
            instance = 0;
            intr = u32::MAX;
        }
        out
    }

    fn new(words: &[u32; 64], ce_present: u32) -> Routing {
        Routing::from_ptop(|i| Some(words[i as usize]), ce_present).expect("valid PTOP table")
    }

    #[test]
    fn old_gp100_and_gv100_decoders_match_fixtures_and_generated_valid_tables() {
        let mut fixtures = Vec::<[u32; 64]>::new();
        for copy_engines in [5u32, 6u32] {
            let mut words = [0u32; 64];
            let mut next = 0;
            for (kind, instance, intr) in core::iter::once((0, 0, 12))
                .chain((0..copy_engines).map(|i| (0x13, i, [5, 6, 7, 10, 11, 13][i as usize])))
            {
                words[next] = kind << 2 | 3 | 0x8000_0000;
                next += 1;
                words[next] = instance << 26 | 1 | 0x8000_0000;
                next += 1;
                words[next] = intr << 15 | 8 | 2;
                next += 1;
            }
            words[next] = 0x0e << 2 | 3 | 0x8000_0000;
            next += 1;
            words[next] = 1 | 0x8000_0000;
            next += 1;
            words[next] = 2;
            fixtures.push(words);
        }

        let mut seed = 0x713a_29c5u32;
        for _ in 0..256 {
            let mut words = [0u32; 64];
            let records = (seed as usize % 20) + 1;
            for index in 0..records {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let kind = match seed % 3 {
                    0 => 0,
                    1 => 0x13,
                    _ => 0x0e,
                };
                let instance = if kind == 0 { 0 } else { (seed >> 4) % 9 };
                let intr = (seed >> 12) % 32;
                let base = index * 3;
                words[base] = kind << 2 | 3 | 0x8000_0000;
                words[base + 1] = instance << 26 | 1 | 0x8000_0000;
                words[base + 2] = intr << 15 | 8 | 2;
            }
            fixtures.push(words);
        }

        for words in fixtures {
            let decoded = new(&words, u32::MAX);
            assert_eq!(decoded, old_gp100(&words, u32::MAX));
            assert_eq!(decoded, old_gv100(&words));
            assert_eq!(new(&words, 0x07), old_gp100(&words, 0x07));
        }
    }

    #[test]
    fn old_decoders_match_on_the_tables_of_real_cards() {
        // The nonzero words from a Tesla P100, as in `legacy_hal::pascal_copy_runlists_match_next_p100_and_p104`.
        let p100 = [
            0x8006183e, 0x80000003, 0x400005, 0x98c28c3e, 0x8000004f, 0x1040ad, 0x9ce30e3e,
            0x8000004f, 0x41040b5, 0xac03aa3e, 0x8000004f, 0x81040dd, 0x84289e3e, 0x80000043,
            0x84015, 0x8c679c3e, 0x80000037, 0x87095, 0x8848243e, 0x8000003b, 0x1c80cd, 0x9080a63e,
            0x8000003b, 0x41cc08d, 0xa1052c3e, 0x8000004f, 0xc1040e5, 0xa525ae3e, 0x8000004f,
            0x101040ed, 0xa941303e, 0x8000004f, 0x141040f5, 0x94a2083e, 0x8000003b, 0x81d00a5,
            0x800b320e, 0x8000004b, 0xa00001,
        ];
        let mut words = [0u32; 64];
        words[..p100.len()].copy_from_slice(&p100);
        let decoded = new(&words, u32::MAX);
        assert_eq!(decoded.gr_bit, 12);
        assert_eq!(decoded.ce_bit.iter().filter(|&&bit| bit < 32).count(), 6);
        assert_eq!(decoded, old_gp100(&words, u32::MAX));
        assert_eq!(new(&words, 0x07), old_gp100(&words, 0x07));

        // Register snapshot of a Tesla V100.
        let mut words = [0u32; 64];
        let v100 = engine_cache_vectors::V100.2;
        words[..v100.len()].copy_from_slice(v100);
        let decoded = new(&words, u32::MAX);
        assert_eq!(decoded.gr_bit, 12);
        assert!(decoded.ce_bit.iter().any(|&bit| bit < 32));
        assert_eq!(decoded, old_gv100(&words));
    }

    #[test]
    fn a_failed_read_or_an_open_record_gives_no_routing() {
        let mut words = [0u32; 64];
        words[..3].copy_from_slice(&[3 | 0x8000_0000, 1 | 0x8000_0000, 12 << 15 | 8 | 2]);
        for bad in 0..64u32 {
            for word in [None, Some(u32::MAX), Some(0xbadf_1100), Some(0xbad0_0000)] {
                let read = |i| {
                    if i == bad {
                        word
                    } else {
                        Some(words[i as usize])
                    }
                };
                assert_eq!(
                    Routing::from_ptop(read, u32::MAX),
                    Err(PtopError::Bar0Failed)
                );
            }
        }
        words[63] = 3 | 0x8000_0000;
        let read = |i: u32| Some(words[i as usize]);
        assert_eq!(
            Routing::from_ptop(read, u32::MAX),
            Err(PtopError::IncompleteChain)
        );
    }

    #[test]
    fn a_record_without_a_data_word_gives_no_routing() {
        let mut words = [0u32; 64];
        words[..2].copy_from_slice(&[3 | 0x8000_0000, 12 << 15 | 8 | 2]);
        assert_eq!(old_gp100(&words, u32::MAX).gr_bit, 12);
        assert_eq!(old_gv100(&words).gr_bit, 12);
        assert_eq!(new(&words, u32::MAX), Routing::NONE);
    }

    #[test]
    fn old_decoders_differ_on_well_formed_but_non_gr0_chains() {
        for data in [
            1 | 0x8000_0000 | (1 << 26),   // GR instance 1
            1 | 0x8000_0000 | 0x4000_0000, // non-instance DATA type
        ] {
            let mut words = [0u32; 64];
            words[0] = 3 | 0x8000_0000;
            words[1] = data;
            words[2] = 12 << 15 | 8 | 2;
            let old_gp100 = old_gp100(&words, u32::MAX);
            let old_gv100 = old_gv100(&words);
            let shared = new(&words, u32::MAX);
            assert_eq!(old_gp100.gr_bit, 12);
            assert_eq!(old_gv100.gr_bit, 12);
            assert_eq!(shared.gr_bit, u32::MAX);
        }
    }
}
