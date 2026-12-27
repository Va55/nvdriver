use super::*;
use crate::gpu::gr_golden::{
    FECS_MAILBOX0, FECS_METHOD_BIND, FECS_METHOD_GOLDEN_SAVE, FECS_METHOD_PUSH, FECS_METHOD_SAVE,
    FE_BUNDLE_ADDR, FE_BUNDLE_DATA, FE_CTXSW_HALT_REG, FE_METHOD_ADDR, FE_METHOD_DATA,
    GR_CLK_GATE_CTRL, GR_CUR_CTX, PMC_ENABLE, PMC_ENABLE_GR,
};
extern crate std;
use std::vec::Vec;

fn words(list: &[u32]) -> Vec<u8> {
    list.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn netlist(regions: &[(u32, &[u8])]) -> Vec<u8> {
    let mut out = words(&[0, regions.len() as u32]);
    let (mut off, mut body) = (8 + regions.len() * 12, Vec::new());
    for &(id, b) in regions {
        out.extend_from_slice(&words(&[id, b.len() as u32, off as u32]));
        body.extend_from_slice(b);
        off += b.len();
    }
    out.extend_from_slice(&body);
    out
}

fn sample_regions() -> [(u32, Vec<u8>); 4] {
    [
        (REGION_SW_BUNDLE_INIT, words(&[4, 0xdead_beef])),
        (REGION_SW_CTX_LOAD, words(&[0x40_4000, 0, 0x1234_5678])),
        (REGION_SW_NONCTX, words(&[0x40_80a0, 7, 0x41_8000, 9])),
        (REGION_SW_METHOD_INIT, words(&[0x0080_902d, 0xcafe_babe])),
    ]
}

#[test]
fn parse_valid_netlist_and_reject_malformed_regions() {
    use NetlistError::*;
    let regs = sample_regions();
    let all: Vec<_> = regs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    let raw = netlist(&all);
    let p = NetlistInitLists::parse(&raw).unwrap();
    assert_eq!(
        (
            p.sw_bundle_init,
            p.sw_ctx_load,
            p.sw_nonctx,
            p.sw_method_init
        ),
        (all[0].1, all[1].1, all[2].1, all[3].1)
    );
    assert!(p.sw_veid_bundle_init.is_empty());

    let veid = words(&[0x20, 0x0102_0304]);
    let with_veid = netlist(&[all[0], all[1], all[2], all[3], (0x1c, &veid)]);
    assert_eq!(
        NetlistInitLists::parse(&with_veid)
            .unwrap()
            .sw_veid_bundle_init,
        veid.as_slice()
    );
    assert_eq!(
        NetlistInitLists::parse(&[0u8; 4]),
        Err(Parse(gr_netlist::Error::Header))
    );
    for (drop_idx, &(missing_id, _)) in regs.iter().enumerate() {
        let mut partial = all.clone();
        partial.remove(drop_idx);
        assert_eq!(
            NetlistInitLists::parse(&netlist(&partial)),
            Err(MissingRegion(missing_id))
        );
    }

    let (bnd, ctx, nctx, mth, ve) = (
        REGION_SW_BUNDLE_INIT,
        REGION_SW_CTX_LOAD,
        REGION_SW_NONCTX,
        REGION_SW_METHOD_INIT,
        REGION_SW_VEID_BUNDLE_INIT,
    );
    let bad: &[(u32, &[u32], NetlistError)] = &[
        (nctx, &[0x100, 1], InvalidNonCtx),
        (bnd, &[0x2_0000, 1], InvalidBundleInit),
        (ctx, &[0x40_4000, 0], InvalidRegionAlignment(ctx)),
        (ctx, &[0x100, 0, 1], InvalidCtxLoad),
        (ctx, &[0x40_4001, 0, 1], InvalidCtxLoad),
        (ctx, &[0x40_0500, 0, 1], InvalidCtxLoad),
        (ctx, &[0x40_4000, 1, 1], InvalidCtxLoad),
        (mth, &[0x1080_902d, 1], InvalidMethodInit),
        (mth, &[0x0080_c0c0, 1], InvalidMethodInit),
        (ve, &[1], InvalidRegionAlignment(ve)),
        (ve, &[0x2_0000, 1], InvalidBundleInit),
    ];
    for &(id, ws, expected) in bad {
        let bytes = words(ws);
        let mut r = all.clone();
        if let Some(slot) = r.iter_mut().find(|(rid, _)| *rid == id) {
            slot.1 = &bytes;
        } else {
            r.push((id, &bytes));
        }
        assert_eq!(NetlistInitLists::parse(&netlist(&r)), Err(expected));
    }
}

/// Tesla P4 (GP104) mock: 4 GPCs x 5 TPCs = 20 TPCs, 3 PPCs/GPC (2 + 2 + 1), 8 ROPs.
#[derive(Default)]
struct MockP4Gr {
    writes: Vec<(u32, u32)>,
    last_fecs_method: u32,
}

impl Io for MockP4Gr {
    fn read32(&mut self, offset: u32) -> u32 {
        match offset {
            FECS_MAILBOX0 => match self.last_fecs_method {
                FECS_METHOD_BIND => 0x10,
                FECS_METHOD_GOLDEN_SAVE | FECS_METHOD_SAVE => 1,
                _ => 0,
            },
            0x40_9604 => 0x0008_0004,
            0x12_006c | 0x10_0c80 | 0x10_0cc4 | 0x10_0cc8 | 0x10_0ccc | 0x10_0800 | 0x10_0804 => 8,
            0x40_0500 => 0x0001_0001,
            PMC_ENABLE => PMC_ENABLE_GR,
            GR_CUR_CTX => 0x8000_0100,
            FE_CTXSW_HALT_REG => 0x1800,
            GR_CLK_GATE_CTRL => 0xfe07_bfe7,
            0x41_9a3c => 0xff,
            0x40_8850 | 0x40_8958 => 0x1234,
            r if (0x50_0000..0x52_0000).contains(&r) => match (r - 0x50_0000) % 0x8000 {
                0x2608 => 5,
                0xc30 => 0x03,
                0xc34 => 0x0c,
                0xc38 => 0x10,
                0xc50 => 7,
                _ => 0,
            },
            _ => 0,
        }
    }
    fn write32(&mut self, offset: u32, value: u32) {
        self.writes.push((offset, value));
        if offset == FECS_METHOD_PUSH {
            self.last_fecs_method = value;
        }
    }
    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn init_gr_and_create_golden_complete_end_to_end_on_tesla_p4() {
    let regs = sample_regions();
    let all: Vec<_> = regs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    let raw = netlist(&all);
    let lists = NetlistInitLists::parse(&raw).unwrap();
    let cbs = global_ctx_buffers(0x1_0000_6000, 0x1_0020_0000, 0x1_0100_0000).unwrap();
    assert_eq!(
        (cbs.bundle_cb_size, cbs.attrib_cb_size),
        (0x3000, 0x62_7400)
    );

    let mut gr = MockP4Gr::default();
    let topo = init_gr(&mut gr, &lists).unwrap();
    assert_eq!((topo.gpc_count, topo.tpc_count, topo.rop_count), (4, 20, 8));
    assert_eq!(
        u32::from(topo.pascal.max_tpc_per_ppc),
        GP104_FAMILY.chip.id_1e
    );
    assert_eq!(topo.pascal.ppc_masks[0], 7);
    assert!(gr.writes.contains(&(0x40_80a0, 7)));

    let out = create_golden(&mut gr, 0x10_0000, &topo, &lists, &cbs);
    assert_eq!(
        (out.status, out.step, out.unload_failed),
        (NvStatus::OK, 7, false)
    );
    assert!(gr.writes.contains(&(0x40_4000, 0x1234_5678)));
    assert!(gr.writes.contains(&(FE_BUNDLE_DATA, 0xdead_beef)));
    assert!(gr.writes.contains(&(FE_BUNDLE_ADDR, 4)));
    assert!(gr.writes.contains(&(FE_METHOD_DATA, 0xcafe_babe)));
    assert!(gr.writes.contains(&(FE_METHOD_ADDR, 0x8080_902d)));
    assert!(gr.writes.contains(&(0x41_9a3c, 0xeb)));
    for gpc in 0..4u32 {
        for ppc in 0..3u32 {
            let ppc_cb = 0x50_0000 + gpc * 0x8000 + 0x3000 + ppc * 0x200 + 0xc0;
            assert!(gr.writes.iter().any(|&(reg, _)| reg == ppc_cb));
        }
    }
}
