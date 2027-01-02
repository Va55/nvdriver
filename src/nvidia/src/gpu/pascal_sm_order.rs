// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Pascal SM numbering: which TPC gets which SM id, and how a TPC is named in each table.
//!
//! Covers `ppc_nr` PES groups per GPC (`1..=3`: 1 on GP107, 2 on GP100, 3 on
//! GP102/GP104/GP106).
//!
//! The PES masks each GPC reports (`GPC 0x0c30 + 4 * pes`, `gr_gpc0_gpm_pd_pes_tpc_id_mask`)
//! name a GPC's active TPCs in a *PES-aware* numbering interleaved across PES units (for
//! example, a full 5-TPC GP102 GPC reads `0x09`, `0x12`, `0x04`; a full GP100 GPC reads
//! `0x15`, `0x0a`). The per-TPC register space (`TPC 0x504000 + 0x800 * tpc`, and
//! `GPC 0x0c10 + 4 * tpc`) is addressed *non-PES-aware*: all TPCs of PES 0 first, then PES 1,
//! then PES 2 (nouveau `gv100_gr_nonpes_aware_tpc`). That register index is `localTpcId` in
//! `NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER` (`0x2080121b`); the PES-aware bit position is
//! `virtualTpcId` and the TPC number in the work distributor tables (`0x405b60..` and
//! `0x405ba0..`).
//!
//! The SM order follows nouveau's `gv100_gr_oneinit_sm_id` with `gv100_gr_scg_estimate_perf`
//! (ties to the first candidate): each SM id goes to the TPC whose removal from the remaining
//! set yields the highest estimated performance. When there is a single PES per GPC and all
//! GPCs have the same contiguous TPC count (no fused TPCs, as on GP107), `logical_tpc` is the
//! identity and `sm_order` reduces to round-robin across GPCs.

/// Maximum Pascal GPCs (GP100/GP102/GP104 `gpc_nr`).
pub const MAX_GPCS: usize = 6;
/// Maximum PES (PPC) units per Pascal GPC (GP102/GP104/GP106 `ppc_nr`).
pub const MAX_PES_PER_GPC: usize = 3;
/// Maximum TPCs per Pascal GPC (GP100/GP102/GP104/GP106 `tpc_nr`).
pub const MAX_TPCS_PER_GPC: u32 = 5;
/// Maximum active TPCs across a Pascal chip.
pub const MAX_TPCS: usize = MAX_GPCS * MAX_TPCS_PER_GPC as usize;
/// Number of `u32` words in the `0x405b60..` distributor table (`ceil(MAX_TPCS / 4)`).
pub const MAX_DIST_WORDS: usize = MAX_TPCS.div_ceil(4);
/// Number of `u32` words in the `0x405ba0..` GPC/TPC SM-id table.
pub const MAX_GPC_ID_WORDS: usize = 16;

/// Per-GPC, per-PES TPC masks as hardware reports them (`GPC 0x0c30 + 4 * pes`, PES-aware).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PesMasks {
    /// Active GPC count (`1..=MAX_GPCS`).
    pub gpcs: u8,
    /// PES slots per GPC (`1..=MAX_PES_PER_GPC`).
    pub ppc_nr: u8,
    /// Per-GPC PES TPC bitmasks (unused slots `>= ppc_nr` must be zero).
    pub masks: [[u8; MAX_PES_PER_GPC]; MAX_GPCS],
}

/// One SM of the order: its GPC and the PES-aware bit index of its TPC (one SM per TPC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmSlot {
    pub gpc: u8,
    pub pes_tpc: u8,
}

/// SM ids `0..len()` in order, packed `gpc << 4 | pes_tpc` (33 bytes, fits in registers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmOrder {
    count: u8,
    slots: [u8; 32],
}

/// Work distributor tables built from a Pascal SM order (`0x405b60..` and `0x405ba0..`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DistributorTables {
    /// Total active SMs (`1..=MAX_TPCS`).
    pub sm_count: u8,
    /// `0x405b60 + 4 * i`: packed `(gpc << 4 | pes_tpc)` per SM (4 SMs per word).
    pub dist: [u32; MAX_DIST_WORDS],
    /// `0x405ba0 + 4 * i`: SM id at `gpc + gpc_stride * (pes_tpc / 4)`, byte `pes_tpc % 4`.
    pub gpc_ids: [u32; MAX_GPC_ID_WORDS],
}

impl DistributorTables {
    /// The populated prefix of `0x405b60..` (`ceil(sm_count / 4)` words).
    pub fn dist_words(&self) -> &[u32] {
        let words = usize::from(self.sm_count).div_ceil(4).min(MAX_DIST_WORDS);
        &self.dist[..words]
    }
}

impl SmOrder {
    pub fn len(&self) -> usize {
        usize::from(self.count)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, sm: usize) -> Option<SmSlot> {
        (sm < self.len() && sm < self.slots.len()).then(|| SmSlot {
            gpc: self.slots[sm] >> 4,
            pes_tpc: self.slots[sm] & 0xf,
        })
    }

    /// Populates the distributor tables (`0x405b60..` and `0x405ba0..`) in place so kernel
    /// callers do not return a large struct by value.
    ///
    /// `gpc_stride` is the chip's architectural `gpc_nr` (Nouveau `gf100_gr_func.gpc_nr`: 2 on GP107, 6 on
    /// GP100/GP102/GP104/GP106). Returns `false` if any slot or table index is out of range, or if
    /// a GPC is not below the stride: its ids would land in the bytes of another GPC.
    #[inline(never)]
    pub fn fill_distributor_tables(
        &self,
        gpc_stride: u32,
        dist: &mut [u32; MAX_DIST_WORDS],
        gpc_ids: &mut [u32; MAX_GPC_ID_WORDS],
    ) -> bool {
        if gpc_stride == 0 || self.len() > MAX_TPCS {
            return false;
        }
        // `black_box` keeps LLVM loop-idiom from lowering zeroing to a kernel-forbidden memset.
        let mut i = 0;
        while i < dist.len() {
            dist[i] = core::hint::black_box(0);
            i += 1;
        }
        let mut i = 0;
        while i < gpc_ids.len() {
            gpc_ids[i] = core::hint::black_box(0);
            i += 1;
        }
        for sm in 0..self.len() {
            let Some(slot) = self.get(sm) else {
                return false;
            };
            let gpc = usize::from(slot.gpc);
            let pes_tpc = u32::from(slot.pes_tpc);
            if gpc >= MAX_GPCS || gpc >= gpc_stride as usize || pes_tpc >= MAX_TPCS_PER_GPC {
                return false;
            }
            let Some(table) = (gpc_stride as usize)
                .checked_mul((pes_tpc / 4) as usize)
                .and_then(|base| base.checked_add(gpc))
            else {
                return false;
            };
            if table >= gpc_ids.len() {
                return false;
            }
            dist[sm / 4] |= ((gpc as u32) << 4 | pes_tpc) << (8 * (sm % 4));
            gpc_ids[table] |= (sm as u32) << (8 * (pes_tpc % 4));
        }
        true
    }
}

impl PesMasks {
    /// All active TPCs of `gpc` (PES-aware bitmask), or `0` if `gpc` is out of range.
    pub fn tpc_mask(&self, gpc: usize) -> u32 {
        let gpcs = usize::from(self.gpcs).min(MAX_GPCS);
        if gpc >= gpcs {
            return 0;
        }
        let ppc_nr = usize::from(self.ppc_nr).min(MAX_PES_PER_GPC);
        let mut union = 0u32;
        let mut pes = 0;
        while pes < ppc_nr {
            union |= u32::from(self.masks[gpc][pes]);
            pes += 1;
        }
        union
    }

    pub fn tpc_count(&self, gpc: usize) -> u32 {
        self.tpc_mask(gpc).count_ones()
    }

    pub fn tpc_total(&self) -> u32 {
        let gpcs = usize::from(self.gpcs).min(MAX_GPCS);
        let mut total = 0u32;
        let mut gpc = 0;
        while gpc < gpcs {
            total += self.tpc_count(gpc);
            gpc += 1;
        }
        total
    }

    /// Packed bring-up note value for one GPC: `pes0 | (pes1 << 8) | (pes2 << 16)`.
    pub fn packed_gpc_note(&self, gpc: usize) -> u32 {
        if gpc >= MAX_GPCS {
            return 0;
        }
        u32::from(self.masks[gpc][0])
            | (u32::from(self.masks[gpc][1]) << 8)
            | (u32::from(self.masks[gpc][2]) << 16)
    }

    /// Whether the masks describe a valid Pascal topology: `1..=6` GPCs, `1..=3` PES slots per
    /// GPC, `1..=5` TPCs per active GPC (all bits `< 5`), disjoint PES masks within each GPC,
    /// and zero in unused PES slots `>= ppc_nr`.
    pub fn valid(&self) -> bool {
        let gpcs = usize::from(self.gpcs);
        let ppc_nr = usize::from(self.ppc_nr);
        if !(1..=MAX_GPCS).contains(&gpcs) || !(1..=MAX_PES_PER_GPC).contains(&ppc_nr) {
            return false;
        }
        let mut gpc = 0;
        while gpc < gpcs {
            let mut seen = 0u32;
            let mut pes = 0;
            while pes < ppc_nr {
                let bits = u32::from(self.masks[gpc][pes]);
                if seen & bits != 0 {
                    return false;
                }
                seen |= bits;
                pes += 1;
            }
            while pes < MAX_PES_PER_GPC {
                if self.masks[gpc][pes] != 0 {
                    return false;
                }
                pes += 1;
            }
            if seen == 0 || seen >> MAX_TPCS_PER_GPC != 0 {
                return false;
            }
            gpc += 1;
        }
        true
    }

    /// `gv100_gr_nonpes_aware_tpc`: the register index (`0..tpc_count(gpc)`) of the TPC with
    /// PES-aware bit number `pes_tpc` (TPCs of earlier PES first, then its rank inside its PES).
    pub fn logical_tpc(&self, gpc: usize, pes_tpc: u32) -> Option<u32> {
        let gpcs = usize::from(self.gpcs).min(MAX_GPCS);
        if gpc >= gpcs || pes_tpc >= 8 {
            return None;
        }
        let ppc_nr = usize::from(self.ppc_nr).min(MAX_PES_PER_GPC);
        let mut before = 0u32;
        let mut pes = 0;
        while pes < ppc_nr {
            let mask = u32::from(self.masks[gpc][pes]);
            if (mask >> pes_tpc) & 1 != 0 {
                return Some(before + (mask & ((1u32 << pes_tpc) - 1)).count_ones());
            }
            before += mask.count_ones();
            pes += 1;
        }
        None
    }

    /// The SM order (`gv100_gr_oneinit_sm_id`), or `None` when the masks are invalid.
    /// Out of line so kernel callers keep small stack frames.
    #[inline(never)]
    pub fn sm_order(&self) -> Option<SmOrder> {
        if !self.valid() {
            return None;
        }
        let gpcs = usize::from(self.gpcs);
        let mut left = [0u32; MAX_GPCS];
        let mut total = 0usize;
        for (gpc, mask) in left.iter_mut().enumerate().take(gpcs) {
            *mask = self.tpc_mask(gpc);
            total += mask.count_ones() as usize;
        }
        if total == 0 || total > MAX_TPCS {
            return None;
        }
        let mut order = SmOrder {
            count: 0,
            slots: [0; 32],
        };
        for sm in 0..total {
            let mut best: Option<(u32, usize, u32)> = None;
            for gpc in 0..gpcs {
                for tpc in 0..MAX_TPCS_PER_GPC {
                    if (left[gpc] >> tpc) & 1 == 0 {
                        continue;
                    }
                    let perf = self.estimate_perf(&left, gpc, tpc)?;
                    // nouveau: "nvgpu does >= here, but this gets us RM's numbers".
                    let better = match best {
                        Some((max, _, _)) => perf > max,
                        None => true,
                    };
                    if better {
                        best = Some((perf, gpc, tpc));
                    }
                }
            }
            let (_, gpc, tpc) = best?;
            left[gpc] &= !(1u32 << tpc);
            order.slots[sm] = ((gpc as u8) << 4) | (tpc as u8);
            order.count += 1;
        }
        Some(order)
    }

    /// Computes `sm_order()` and builds the work distributor tables (`0x405b60..`, `0x405ba0..`).
    #[inline(never)]
    pub fn distributor_tables(&self, gpc_stride: u32) -> Option<DistributorTables> {
        let order = self.sm_order()?;
        let mut tables = DistributorTables {
            sm_count: order.count,
            dist: [0; MAX_DIST_WORDS],
            gpc_ids: [0; MAX_GPC_ID_WORDS],
        };
        if !order.fill_distributor_tables(gpc_stride, &mut tables.dist, &mut tables.gpc_ids) {
            return None;
        }
        Some(tables)
    }

    /// Maps each `(gpc, reg_tpc)` per-TPC register slot (`GPC 0xc10 + 4*tpc`, `TPC 0x698`,
    /// `TPC 0x088`) to its assigned SM id (`0xff` for absent TPCs).
    #[inline(never)]
    pub fn reg_sm_ids(
        &self,
        order: &SmOrder,
    ) -> Option<[[u8; MAX_TPCS_PER_GPC as usize]; MAX_GPCS]> {
        if !self.valid() || order.len() != self.tpc_total() as usize {
            return None;
        }
        let mut out = [[0xffu8; MAX_TPCS_PER_GPC as usize]; MAX_GPCS];
        for sm in 0..order.len() {
            let slot = order.get(sm)?;
            let gpc = usize::from(slot.gpc);
            let reg_tpc = self.logical_tpc(gpc, u32::from(slot.pes_tpc))? as usize;
            if gpc >= usize::from(self.gpcs)
                || reg_tpc >= self.tpc_count(gpc) as usize
                || out[gpc][reg_tpc] != 0xff
            {
                return None;
            }
            out[gpc][reg_tpc] = sm as u8;
        }
        Some(out)
    }

    /// `gv100_gr_scg_estimate_perf`: estimated performance of `left` without `dis_tpc` of
    /// `dis_gpc` (fx23.9: pixel throughput in `[29:20]`, surviving PES in `[19:10]`, balance in
    /// `[9:0]`).
    #[inline(never)]
    fn estimate_perf(&self, left: &[u32; MAX_GPCS], dis_gpc: usize, dis_tpc: u32) -> Option<u32> {
        const SCALE: u32 = 512;
        let gpcs = usize::from(self.gpcs);
        let ppc_nr = usize::from(self.ppc_nr);
        if !(1..=MAX_GPCS).contains(&gpcs) || !(1..=MAX_PES_PER_GPC).contains(&ppc_nr) {
            return None;
        }
        let mut num = [0u32; MAX_GPCS];
        let mut sum = 0u32;
        let mut max_tpc = 0u32;
        let mut min_pix = SCALE;
        let mut pes_alive = 0u32;
        let mut pes_total = 0u32;
        let mut removed = false;
        for gpc in 0..gpcs {
            let gpc_tpcs = self.tpc_count(gpc);
            if gpc_tpcs == 0 {
                return None;
            }
            let mut mask = left[gpc];
            if gpc == dis_gpc && dis_tpc < MAX_TPCS_PER_GPC && (mask >> dis_tpc) & 1 != 0 {
                mask &= !(1u32 << dis_tpc);
                removed = true;
            }
            num[gpc] = mask.count_ones();
            sum += num[gpc];
            max_tpc = max_tpc.max(num[gpc]);
            min_pix = min_pix.min(SCALE * num[gpc] / gpc_tpcs);
            for &pes in &self.masks[gpc][..ppc_nr] {
                if pes == 0 {
                    continue;
                }
                pes_total += 1;
                if u32::from(pes) & mask != 0 {
                    pes_alive += 1;
                }
            }
        }
        if !removed || pes_total == 0 {
            return None;
        }
        if max_tpc == 0 {
            return Some(0);
        }
        let world = SCALE * pes_alive / pes_total;
        let average = (SCALE * sum / gpcs as u32) as i32;
        let mut dev_sum = 0u32;
        for &n in &num[..gpcs] {
            dev_sum += (average - (SCALE * n) as i32).unsigned_abs();
        }
        let deviation = dev_sum / gpcs as u32;
        let norm_deviation = deviation / max_tpc;
        if norm_deviation > SCALE || world > SCALE || min_pix > SCALE {
            return None;
        }
        let balance = SCALE - norm_deviation;
        Some((1u32 << 20) * min_pix + (1u32 << 10) * world + balance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    /// GTX 1080 Ti (GP102, 6 GPCs, 3 PES/GPC, TPCs 4,4,5,5,5,5) from stock mmiotrace
    /// (`GPC 0x0c30/34/38`).
    const GTX_1080_TI: PesMasks = PesMasks {
        gpcs: 6,
        ppc_nr: 3,
        masks: [
            [0x01, 0x0a, 0x04],
            [0x01, 0x0a, 0x04],
            [0x09, 0x12, 0x04],
            [0x09, 0x12, 0x04],
            [0x09, 0x12, 0x04],
            [0x09, 0x12, 0x04],
        ],
    };

    /// A Tesla P100 (GP100, 6 GPCs, 2 PES/GPC; GPC 0 & 1 have 4 TPCs, GPC 1 has 3 in PES 0).
    /// Read from `GPC 0x0c30 + 4 * pes` with graphics running.
    const P100_A: PesMasks = PesMasks {
        gpcs: 6,
        ppc_nr: 2,
        masks: [
            [0x05, 0x0a, 0],
            [0x0d, 0x02, 0],
            [0x15, 0x0a, 0],
            [0x15, 0x0a, 0],
            [0x15, 0x0a, 0],
            [0x15, 0x0a, 0],
        ],
    };

    /// A second Tesla P100 (GPC 1 & 2 have 4 TPCs).
    const P100_B: PesMasks = PesMasks {
        gpcs: 6,
        ppc_nr: 2,
        masks: [
            [0x15, 0x0a, 0],
            [0x05, 0x0a, 0],
            [0x05, 0x0a, 0],
            [0x15, 0x0a, 0],
            [0x15, 0x0a, 0],
            [0x15, 0x0a, 0],
        ],
    };

    fn listed(pes: &PesMasks) -> (String, Vec<u8>) {
        let order = pes.sm_order().unwrap();
        let mut text = Vec::new();
        let mut virt = Vec::new();
        for sm in 0..order.len() {
            let slot = order.get(sm).unwrap();
            let tpc = pes
                .logical_tpc(usize::from(slot.gpc), u32::from(slot.pes_tpc))
                .unwrap();
            text.push(std::format!("{}.{}", slot.gpc, tpc));
            virt.push(slot.pes_tpc);
        }
        (text.join(" "), virt)
    }

    fn reg_rows(pes: &PesMasks) -> Vec<Vec<u8>> {
        let order = pes.sm_order().unwrap();
        let reg = pes.reg_sm_ids(&order).unwrap();
        (0..usize::from(pes.gpcs))
            .map(|g| reg[g][..pes.tpc_count(g) as usize].to_vec())
            .collect()
    }

    #[test]
    fn gtx_1080_ti_matches_stock_tables_and_sm_ids() {
        let tables = GTX_1080_TI.distributor_tables(6).unwrap();
        assert_eq!(tables.sm_count, 28);
        assert_eq!(
            tables.dist_words(),
            &[
                0x5040_3020,
                0x3121_1101,
                0x1000_5141,
                0x5242_3222,
                0x3323_1202,
                0x1303_5343,
                0x5444_3424,
            ]
        );
        assert_eq!(
            tables.gpc_ids,
            [
                0x1610_040a,
                0x1711_050b,
                0x120c_0600,
                0x130d_0701,
                0x140e_0802,
                0x150f_0903,
                0,
                0,
                0x18,
                0x19,
                0x1a,
                0x1b,
                0,
                0,
                0,
                0,
            ]
        );
        assert_eq!(
            reg_rows(&GTX_1080_TI),
            std::vec![
                std::vec![0x0a, 0x04, 0x16, 0x10],
                std::vec![0x0b, 0x05, 0x17, 0x11],
                std::vec![0x00, 0x12, 0x06, 0x18, 0x0c],
                std::vec![0x01, 0x13, 0x07, 0x19, 0x0d],
                std::vec![0x02, 0x14, 0x08, 0x1a, 0x0e],
                std::vec![0x03, 0x15, 0x09, 0x1b, 0x0f],
            ]
        );

        // PES-aware -> register index mapping on 4-TPC and 5-TPC GPCs.
        let map_4: Vec<u32> = (0..4)
            .map(|t| GTX_1080_TI.logical_tpc(0, t).unwrap())
            .collect();
        assert_eq!(map_4, [0, 1, 3, 2]);
        assert_eq!(GTX_1080_TI.logical_tpc(0, 4), None);
        let map_5: Vec<u32> = (0..5)
            .map(|t| GTX_1080_TI.logical_tpc(2, t).unwrap())
            .collect();
        assert_eq!(map_5, [0, 2, 4, 1, 3]);

        // 0x2080121b order (`gpcId.localTpcId` and `virtualTpcId`).
        let expected_order = "2.0 3.0 4.0 5.0 0.1 1.1 2.2 3.2 4.2 5.2 0.0 1.0 2.4 3.4 4.4 5.4 \
                              0.3 1.3 2.1 3.1 4.1 5.1 0.2 1.2 2.3 3.3 4.3 5.3";
        let expected_virtual: [u8; 28] = [
            0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 0, 0, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4,
        ];
        let expected_text: Vec<&str> = expected_order.split_whitespace().collect();
        assert_eq!(
            listed(&GTX_1080_TI),
            (expected_text.join(" "), expected_virtual.to_vec())
        );

        // Bring-up note packing (`pes0 | pes1<<8 | pes2<<16`).
        assert_eq!(GTX_1080_TI.packed_gpc_note(0), 0x0004_0a01);
        assert_eq!(GTX_1080_TI.packed_gpc_note(1), 0x0004_0a01);
        for gpc in 2..6 {
            assert_eq!(GTX_1080_TI.packed_gpc_note(gpc), 0x0004_1209);
        }
    }

    #[test]
    fn two_tesla_p100s_match_stock_order_and_tables() {
        // Recorded on both cards: stock 580.178.04's answers to 0x2080121b, and its register
        // writes (mmiotrace).
        let stock_a = "2.0 3.0 4.0 5.0 0.0 1.0 2.3 3.3 4.3 5.3 0.2 1.1 2.1 3.1 4.1 5.1 \
                        0.1 1.3 2.4 3.4 4.4 5.4 0.3 1.2 2.2 3.2 4.2 5.2";
        let stock_a_virt: [u8; 28] = [
            0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 1, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4,
        ];
        let stock_b = "0.0 3.0 4.0 5.0 1.0 2.0 0.3 3.3 4.3 5.3 1.2 2.2 0.1 3.1 4.1 5.1 \
                        1.1 2.1 0.4 3.4 4.4 5.4 0.2 1.3 2.3 3.2 4.2 5.2";
        let stock_b_virt: [u8; 28] = [
            0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 4, 3, 3, 4, 4, 4,
        ];

        for (pes, stock, virt) in [
            (P100_A, stock_a, stock_a_virt),
            (P100_B, stock_b, stock_b_virt),
        ] {
            let expected: Vec<&str> = stock.split_whitespace().collect();
            assert_eq!(listed(&pes), (expected.join(" "), virt.to_vec()));
        }

        let ta = P100_A.distributor_tables(6).unwrap();
        assert_eq!(
            ta.dist_words(),
            &[
                0x5040_3020,
                0x3121_1000,
                0x1201_5141,
                0x5242_3222,
                0x3323_1102,
                0x1303_5343,
                0x5444_3424,
            ]
        );
        assert_eq!(
            &ta.gpc_ids[..12],
            &[
                0x1610_0a04,
                0x170b_1105,
                0x120c_0600,
                0x130d_0701,
                0x140e_0802,
                0x150f_0903,
                0,
                0,
                0x18,
                0x19,
                0x1a,
                0x1b,
            ]
        );
        assert_eq!(
            reg_rows(&P100_A),
            std::vec![
                std::vec![4, 0x10, 0x0a, 0x16],
                std::vec![5, 0x0b, 0x17, 0x11],
                std::vec![0, 0x0c, 0x18, 6, 0x12],
                std::vec![1, 0x0d, 0x19, 7, 0x13],
                std::vec![2, 0x0e, 0x1a, 8, 0x14],
                std::vec![3, 0x0f, 0x1b, 9, 0x15],
            ]
        );

        let tb = P100_B.distributor_tables(6).unwrap();
        assert_eq!(
            tb.dist_words(),
            &[
                0x5040_3000,
                0x3101_2010,
                0x2111_5141,
                0x5242_3202,
                0x3303_2212,
                0x1304_5343,
                0x5444_3423,
            ]
        );
        assert_eq!(
            &tb.gpc_ids[..12],
            &[
                0x120c_0600,
                0x1710_0a04,
                0x1811_0b05,
                0x130d_0701,
                0x140e_0802,
                0x150f_0903,
                0x16,
                0,
                0,
                0x19,
                0x1a,
                0x1b,
            ]
        );
        assert_eq!(
            reg_rows(&P100_B),
            std::vec![
                std::vec![0, 0x0c, 0x16, 6, 0x12],
                std::vec![4, 0x10, 0x0a, 0x17],
                std::vec![5, 0x11, 0x0b, 0x18],
                std::vec![1, 0x0d, 0x19, 7, 0x13],
                std::vec![2, 0x0e, 0x1a, 8, 0x14],
                std::vec![3, 0x0f, 0x1b, 9, 0x15],
            ]
        );
    }

    /// Reference: SM ids handed out round-robin across GPCs by TPC register index.
    fn round_robin(
        gpcs: usize,
        tpcs_per_gpc: u32,
        gpc_stride: u32,
    ) -> ([u32; MAX_DIST_WORDS], [u32; MAX_GPC_ID_WORDS], Vec<Vec<u8>>) {
        let mut dist = [0u32; MAX_DIST_WORDS];
        let mut gpc_ids = [0u32; MAX_GPC_ID_WORDS];
        let mut reg = std::vec![std::vec![0xffu8; tpcs_per_gpc as usize]; gpcs];
        let mut sm = 0u32;
        for tpc in 0..tpcs_per_gpc {
            for (gpc, row) in reg.iter_mut().enumerate() {
                row[tpc as usize] = sm as u8;
                dist[(sm / 4) as usize] |= ((gpc as u32) << 4 | tpc) << (8 * (sm % 4));
                let slot = gpc + (gpc_stride * (tpc / 4)) as usize;
                gpc_ids[slot] |= sm << (8 * (tpc % 4));
                sm += 1;
            }
        }
        (dist, gpc_ids, reg)
    }

    #[test]
    fn single_pes_no_fuse_equals_round_robin_exactly() {
        // Proves GP107 (2 GPCs x 3 TPCs, ppc_nr = 1, gpc_stride = 2) and every uniform
        // single-PES Pascal topology produce bit-for-bit identical tables and per-TPC SM ids.
        for gpcs in 1..=MAX_GPCS {
            for tpcs in 1..=MAX_TPCS_PER_GPC {
                let mask = ((1u32 << tpcs) - 1) as u8;
                let mut masks = [[0u8; MAX_PES_PER_GPC]; MAX_GPCS];
                for dst in masks.iter_mut().take(gpcs) {
                    dst[0] = mask;
                }
                let gpc_stride = if gpcs <= 2 { 2 } else { 6 };
                let (old_dist, old_gpc_ids, old_reg) = round_robin(gpcs, tpcs, gpc_stride);

                for ppc_nr in [1u8, 3u8] {
                    let pes = PesMasks {
                        gpcs: gpcs as u8,
                        ppc_nr,
                        masks,
                    };
                    let order = pes.sm_order().unwrap();
                    assert_eq!(order.len(), gpcs * tpcs as usize);
                    for gpc in 0..gpcs {
                        for t in 0..tpcs {
                            assert_eq!(pes.logical_tpc(gpc, t), Some(t));
                        }
                    }
                    let tables = pes.distributor_tables(gpc_stride).unwrap();
                    assert_eq!(tables.dist, old_dist);
                    assert_eq!(tables.gpc_ids, old_gpc_ids);
                    assert_eq!(reg_rows(&pes), old_reg);
                }
            }
        }
    }

    #[test]
    fn max_sizes_full_30_sms_two_and_three_pes() {
        let full_gp100 = PesMasks {
            gpcs: 6,
            ppc_nr: 2,
            masks: [[0x15, 0x0a, 0]; MAX_GPCS],
        };
        let order = full_gp100.sm_order().unwrap();
        assert_eq!(order.len(), MAX_TPCS);
        for sm in 0..MAX_TPCS {
            let slot = order.get(sm).unwrap();
            assert_eq!((slot.gpc, slot.pes_tpc), ((sm % 6) as u8, (sm / 6) as u8));
        }
        assert_eq!(order.get(MAX_TPCS), None);
        let tables = full_gp100.distributor_tables(6).unwrap();
        assert_eq!(tables.sm_count, 30);
        assert_eq!(tables.dist_words().len(), MAX_DIST_WORDS);

        // Full GP102 (Titan Xp): 6 GPCs x 5 TPCs across 3 PES = 30 SMs.
        let full_gp102 = PesMasks {
            gpcs: 6,
            ppc_nr: 3,
            masks: [[0x09, 0x12, 0x04]; MAX_GPCS],
        };
        let order_102 = full_gp102.sm_order().unwrap();
        assert_eq!(order_102.len(), MAX_TPCS);
        let tables_102 = full_gp102.distributor_tables(6).unwrap();
        assert_eq!(tables_102.sm_count, 30);
        assert_eq!(tables_102.dist_words().len(), MAX_DIST_WORDS);
        // Stock 580.178.04 on a Tesla P40, which has all 30 SMs (greg-a-atkinson's capture, #2323).
        assert_eq!(
            tables_102.dist,
            [
                0x3020_1000,
                0x1101_5040,
                0x5141_3121,
                0x3222_1202,
                0x1303_5242,
                0x5343_3323,
                0x3424_1404,
                0x0000_5444,
            ]
        );
        assert_eq!(
            tables_102.gpc_ids,
            [
                0x120c_0600,
                0x130d_0701,
                0x140e_0802,
                0x150f_0903,
                0x1610_0a04,
                0x1711_0b05,
                0x18,
                0x19,
                0x1a,
                0x1b,
                0x1c,
                0x1d,
                0,
                0,
                0,
                0,
            ]
        );
        let reg_102 = full_gp102.reg_sm_ids(&order_102).unwrap();
        for (gpc, row) in (0u8..).zip(&reg_102[..6]) {
            assert_eq!(row[..5], [0, 0x12, 6, 0x18, 0x0c].map(|id| gpc + id));
        }
        let mut seen = [false; MAX_TPCS];
        for row in &reg_102[..6] {
            for &sm in &row[..5] {
                let sm = sm as usize;
                assert!(sm < MAX_TPCS && !seen[sm]);
                seen[sm] = true;
            }
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn edge_cases_empty_pes_fused_gpc_and_invalid_masks() {
        // Empty PES slots (PES 0 empty, PES 1 empty, PES 1&2 empty) are valid as long as every
        // active GPC retains at least one TPC.
        let empty_pes = PesMasks {
            gpcs: 3,
            ppc_nr: 3,
            masks: [
                [0x00, 0x05, 0x02], // PES 0 empty; PES 1={0,2}, PES 2={1} -> logical: 0->0, 1->2, 2->1
                [0x05, 0x00, 0x02], // PES 1 empty; PES 0={0,2}, PES 2={1} -> logical: 0->0, 1->2, 2->1
                [0x07, 0x00, 0x00], // PES 1 & 2 empty -> identity
                [0; 3],
                [0; 3],
                [0; 3],
            ],
        };
        assert!(empty_pes.valid());
        assert_eq!(empty_pes.logical_tpc(0, 0), Some(0));
        assert_eq!(empty_pes.logical_tpc(0, 1), Some(2));
        assert_eq!(empty_pes.logical_tpc(0, 2), Some(1));
        assert_eq!(empty_pes.logical_tpc(1, 0), Some(0));
        assert_eq!(empty_pes.logical_tpc(1, 1), Some(2));
        assert_eq!(empty_pes.logical_tpc(1, 2), Some(1));
        let order = empty_pes.sm_order().unwrap();
        assert_eq!(order.len(), 9);
        assert!(empty_pes.distributor_tables(6).is_some());
        assert!(empty_pes.reg_sm_ids(&order).is_some());

        // A GPC with all TPCs fused off must be rejected cleanly (no divide-by-zero).
        let mut fused_gpc = GTX_1080_TI;
        fused_gpc.masks[5] = [0, 0, 0];
        assert!(!fused_gpc.valid());
        assert_eq!(fused_gpc.sm_order(), None);
        assert_eq!(fused_gpc.distributor_tables(6), None);

        // Overlapping PES masks within a GPC.
        let mut overlap_01 = GTX_1080_TI;
        overlap_01.masks[2] = [0x09, 0x13, 0x04];
        assert_eq!(overlap_01.sm_order(), None);
        let mut overlap_02 = GTX_1080_TI;
        overlap_02.masks[2] = [0x09, 0x12, 0x05];
        assert_eq!(overlap_02.sm_order(), None);

        // Bit >= MAX_TPCS_PER_GPC (bit 5).
        let mut wide = GTX_1080_TI;
        wide.masks[0][0] = 0x21;
        assert_eq!(wide.sm_order(), None);

        // Non-zero mask beyond ppc_nr.
        let mut extra_pes = P100_A;
        extra_pes.masks[0][2] = 0x04;
        assert!(!extra_pes.valid());
        assert_eq!(extra_pes.sm_order(), None);

        // Invalid counts.
        assert_eq!(
            PesMasks {
                gpcs: 0,
                ppc_nr: 1,
                masks: [[0; 3]; 6]
            }
            .sm_order(),
            None
        );
        assert_eq!(
            PesMasks {
                gpcs: 7,
                ppc_nr: 1,
                masks: [[1, 0, 0]; 6]
            }
            .sm_order(),
            None
        );
        assert_eq!(
            PesMasks {
                gpcs: 1,
                ppc_nr: 0,
                masks: [[1, 0, 0]; 6]
            }
            .sm_order(),
            None
        );
        assert_eq!(
            PesMasks {
                gpcs: 1,
                ppc_nr: 4,
                masks: [[1, 0, 0]; 6]
            }
            .sm_order(),
            None
        );

        // Out-of-bounds logical_tpc and distributor table bounds/overflow.
        assert_eq!(GTX_1080_TI.logical_tpc(6, 0), None);
        assert_eq!(GTX_1080_TI.logical_tpc(0, 8), None);
        assert_eq!(GTX_1080_TI.distributor_tables(0), None);
        assert_eq!(GTX_1080_TI.distributor_tables(u32::MAX), None);
        // gpc_stride = 12 puts GPC 5, pes_tpc 4 at slot 5 + 12 = 17 >= 16.
        assert_eq!(GTX_1080_TI.distributor_tables(12), None);
        // A stride below the GPC count would put two SM ids into one byte.
        for gpc_stride in 1..6 {
            assert_eq!(GTX_1080_TI.distributor_tables(gpc_stride), None);
        }
    }
}
