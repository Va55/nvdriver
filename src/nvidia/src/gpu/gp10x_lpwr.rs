//! Pascal GP102 Tesla P40 (`10de:1b38`) PMU LPWR (`0x06`), PG (`0x03`), and PERF (`0x13`)
//! RPC wire builders and post-GR-init idle-gating state machine (`gp10x_lpwr`).
//!
//! Standalone `no_std` core module decoupled from runtime PMU wiring so the stock 580.178.04
//! LPWR/PG wire framing and the live-verified post-GR ordering state machine can land and be
//! verified independently before runtime integration (see `docs/STOCK_DIVERGENCES.md`).
//! Stock divergence SD-4778: deferred post-GR idle entry in `LpwrGateController`.
//!
//! Evidence classes:
//! - Stock 580.178.04 GP102 Tesla P40 (`10de:1b38`, VBIOS `86.02.4E.00.01`) PMU HPQ/LPQ RPC
//!   wire formats captured verbatim in the 2026-12-27 stock mmiotrace:
//!   - `LPWR_INIT` (`u=0x06 fn=0x00`, `0x28` B), `LPWR_PRE_INIT_19` (`u=0x06 fn=0x19`, `0x18` B),
//!     `LPWR_PG_CTRL_INIT` (`u=0x06 fn=0x13`, `0x28` B), `LPWR_POST_INIT` (`u=0x06 fn=0x01`,
//!     `0x38` B), `LPWR_MS_INIT` (`u=0x06 fn=0x20`, `0x1c` B), `LPWR_LOADIN` (`u=0x06 fn=0x02`,
//!     `0x14` B)
//!   - `PG_CTRL_ALLOW` (`u=0x03 fn=0x04`, `0x14` B), `PG_CTRL_DISALLOW` (`u=0x03 fn=0x05`,
//!     `0x14` B), `PG_CTRL_THRESHOLD` (`u=0x03 fn=0x06`, `0x24` B), `PG_CTRL_IDLE_MASK`
//!     (`u=0x03 fn=0x09`, `0x18` B), `PG_SUBFEATURE_STATE` (`u=0x03 fn=0x12`, `0xb0` B)
//!   - `PERF_STATE_NOTIFY` (`u=0x13 fn=0x0a`, `0xd4` B, P8 and P0 clock/PCIe tables)
//! - Live Tesla P40 (`10de:1b38`) verification under Stage B v3.6.3a-v3.6.8:
//!   - Issuing P8 idle / `PG_CTRL_ALLOW` during early PMU session bring-up (before GR/FECS/GPCCS,
//!     golden image, BLCG/SLCG, CE, events, and MCLK SEQ1 finish) prevented P40 bring-up;
//!     deferring idle entry until the first post-GR idle tick (`LpwrGateController`) restored
//!     clean wake/sleep and 0-Xid inference across v3.6.3a-v3.6.8.

/// `RM_PMU_UNIT_PG` (`0x03`).
pub const UNIT_PG: u8 = 0x03;
/// `RM_PMU_UNIT_LPWR` (`0x06`).
pub const UNIT_LPWR: u8 = 0x06;
/// `RM_PMU_UNIT_PERF` (`0x13`).
pub const UNIT_PERF: u8 = 0x13;

/// `RM_PMU_PG_ELPG_ENGINE_ID_GRAPHICS` (GR / GR-RPPG on GP102).
pub const CTRL_GR: u32 = 0;
/// `RM_PMU_PG_ELPG_ENGINE_ID_MS` (Memory System Clock Gating, MSCG).
pub const CTRL_MS: u32 = 4;

/// Stock 580.178.04 GP102 P40 GR idle mask (`NV_PPWR_PMU_IDLE_STATUS` bits).
pub const GR_IDLE_MASK: u32 = 0x0124_022c;
/// Stock 580.178.04 GP102 P40 MSCG init idle mask (`PG_CTRL_INIT`).
pub const MS_INIT_IDLE_MASK: u32 = 0x000a_44a3;
/// Stock 580.178.04 GP102 P40 MSCG active idle mask (`PG_CTRL_IDLE_MASK_SET`).
pub const MS_ACTIVE_IDLE_MASK: u32 = 0x000a_04a3;

/// Stock 580.178.04 idle threshold (`54,000` cycles = `100 us` at 540 MHz) and PPU threshold.
pub const IDLE_THRESHOLD_CYCLES: u32 = 0x0000_d2f0;
pub const PPU_THRESHOLD_CYCLES: u32 = 0x202f_bf00;

/// Stock 580.178.04 `LPWR_INIT` parameters (`u=0x06 fn=0x00`).
const LPWR_INIT_ARCH_FLAGS: u32 = 1;
const LPWR_INIT_SUPPORT_MASK: u32 = 0x10;
const LPWR_INIT_PARAM_20: u32 = 0x01f9;
const LPWR_INIT_PARAM_24: u32 = 0x01f4;

/// Stock 580.178.04 `LPWR_LOADIN` state word (`u=0x06 fn=0x02`).
pub const LPWR_LOADIN_STATE: u32 = 5;

/// Stock 580.178.04 `0x03/0x12` subfeature enable/disable flags.
const SUBFEATURE_FLAGS: [u8; 9] = [0, 1, 1, 0, 1, 1, 1, 1, 1];

/// Bitmask constants for selecting active P40 LPWR controllers.
pub const MASK_GR: u8 = 1 << 0;
pub const MASK_MS: u8 = 1 << 1;
pub const MASK_ALL: u8 = MASK_GR | MASK_MS;

/// RPC function IDs.
pub const FUNC_LPWR_INIT: u8 = 0x00;
pub const FUNC_LPWR_POST_INIT: u8 = 0x01;
pub const FUNC_LPWR_LOADIN: u8 = 0x02;
pub const FUNC_LPWR_PG_CTRL_INIT: u8 = 0x13;
pub const FUNC_LPWR_PRE_INIT_19: u8 = 0x19;
pub const FUNC_LPWR_MS_INIT: u8 = 0x20;

pub const FUNC_PG_CTRL_ALLOW: u8 = 0x04;
pub const FUNC_PG_CTRL_DISALLOW: u8 = 0x05;
pub const FUNC_PG_CTRL_THRESHOLD: u8 = 0x06;
pub const FUNC_PG_CTRL_IDLE_MASK: u8 = 0x09;
pub const FUNC_PG_SUBFEATURE_STATE: u8 = 0x12;
pub const FUNC_PERF_STATE_NOTIFY: u8 = 0x0a;

/// Wire payload length of `u=0x03 fn=0x12` (`elem_sz=0xc4`, `0xb0` bytes).
pub const PG_SUBFEATURE_STATE_BYTES: usize = 0xb0;
/// Wire payload length of `u=0x13 fn=0x0a` (`elem_sz=0xe8`, `0xd4` bytes).
pub const PERF_STATE_NOTIFY_BYTES: usize = 0xd4;

/// GP102 PMU DMEM size (`64 KiB`) and `RM_PMU_PG_STAT` record footprint (`24` bytes = 6 dwords).
const PMU_DMEM_BYTES: u32 = 0x1_0000;
const PG_STAT_RECORD_BYTES: u32 = 24;

fn init_rpc_header(buf: &mut [u8], unit: u8, func: u8) {
    buf[1] = unit;
    buf[2] = func;
}

fn init_rpc<const N: usize>(unit: u8, func: u8) -> [u8; N] {
    let mut rpc = [0u8; N];
    init_rpc_header(&mut rpc, unit, func);
    rpc
}

/// `u=0x06 fn=0x00` (`elem_sz=0x3c`, payload `0x28` bytes).
pub fn build_lpwr_init_rpc() -> [u8; 0x28] {
    let mut rpc = init_rpc(UNIT_LPWR, FUNC_LPWR_INIT);
    crate::le::set::u32(&mut rpc, 0x10, LPWR_INIT_ARCH_FLAGS);
    crate::le::set::u32(&mut rpc, 0x14, LPWR_INIT_SUPPORT_MASK);
    crate::le::set::u32(&mut rpc, 0x20, LPWR_INIT_PARAM_20);
    crate::le::set::u32(&mut rpc, 0x24, LPWR_INIT_PARAM_24);
    rpc
}

/// `u=0x06 fn=0x19` (`elem_sz=0x2c`, payload `0x18` bytes).
pub fn build_lpwr_pre_init_19_rpc() -> [u8; 0x18] {
    init_rpc(UNIT_LPWR, FUNC_LPWR_PRE_INIT_19)
}

/// `u=0x06 fn=0x13` (`elem_sz=0x3c`, payload `0x28` bytes).
pub fn build_pg_ctrl_init_rpc(ctrl_id: u32, idle_mask: u32) -> [u8; 0x28] {
    let mut rpc = init_rpc(UNIT_LPWR, FUNC_LPWR_PG_CTRL_INIT);
    crate::le::set::u32(&mut rpc, 0x20, idle_mask);
    crate::le::set::u32(&mut rpc, 0x24, ctrl_id);
    rpc
}

/// `u=0x03 fn=0x06` (`elem_sz=0x38`, payload `0x24` bytes).
pub fn build_pg_ctrl_threshold_rpc(ctrl_id: u32) -> [u8; 0x24] {
    let mut rpc = init_rpc(UNIT_PG, FUNC_PG_CTRL_THRESHOLD);
    crate::le::set::u32(&mut rpc, 0x10, ctrl_id);
    crate::le::set::u32(&mut rpc, 0x14, IDLE_THRESHOLD_CYCLES);
    crate::le::set::u32(&mut rpc, 0x18, PPU_THRESHOLD_CYCLES);
    rpc
}

/// `u=0x03 fn=0x09` (`elem_sz=0x2c`, payload `0x18` bytes).
pub fn build_pg_ctrl_idle_mask_rpc(ctrl_id: u32, idle_mask: u32) -> [u8; 0x18] {
    let mut rpc = init_rpc(UNIT_PG, FUNC_PG_CTRL_IDLE_MASK);
    crate::le::set::u32(&mut rpc, 0x10, idle_mask);
    crate::le::set::u32(&mut rpc, 0x14, ctrl_id);
    rpc
}

/// `u=0x06 fn=0x01` (`elem_sz=0x4c`, payload `0x38` bytes).
pub fn build_lpwr_post_init_rpc() -> [u8; 0x38] {
    init_rpc(UNIT_LPWR, FUNC_LPWR_POST_INIT)
}

/// `u=0x06 fn=0x20` (`elem_sz=0x30`, payload `0x1c` bytes).
pub fn build_lpwr_ms_init_rpc() -> [u8; 0x1c] {
    init_rpc(UNIT_LPWR, FUNC_LPWR_MS_INIT)
}

/// Populate `u=0x03 fn=0x12` (`elem_sz=0xc4`, payload `0xb0` bytes) without emitting `memset`.
///
/// Enable places the 9-byte subfeature vector at `+0x10`; disable places it at `+0x60`.
fn init_rpc_slice(rpc: &mut [u8], len: usize, unit: u8, func: u8) -> Option<&mut [u8]> {
    if rpc.len() < len {
        return None;
    }
    let out = &mut rpc[..len];
    crate::le::idx::zero(out);
    init_rpc_header(out, unit, func);
    Some(out)
}

pub fn write_pg_subfeature_state_rpc(rpc: &mut [u8], enable: bool) -> bool {
    let Some(out) = init_rpc_slice(
        rpc,
        PG_SUBFEATURE_STATE_BYTES,
        UNIT_PG,
        FUNC_PG_SUBFEATURE_STATE,
    ) else {
        return false;
    };
    let base = if enable { 0x10 } else { 0x60 };
    crate::le::idx::copy(
        &mut out[base..base + SUBFEATURE_FLAGS.len()],
        &SUBFEATURE_FLAGS,
    );
    true
}

/// `u=0x06 fn=0x02` (`elem_sz=0x28`, payload `0x14` bytes).
pub fn build_lpwr_loadin_rpc() -> [u8; 0x14] {
    let mut rpc = init_rpc(UNIT_LPWR, FUNC_LPWR_LOADIN);
    crate::le::set::u32(&mut rpc, 0x10, LPWR_LOADIN_STATE);
    rpc
}

fn build_pg_ctrl_toggle_rpc(func_id: u8, ctrl_id: u32) -> [u8; 0x14] {
    let mut rpc = init_rpc(UNIT_PG, func_id);
    crate::le::set::u32(&mut rpc, 0x10, ctrl_id);
    rpc
}

/// `u=0x03 fn=0x04` (`elem_sz=0x28`, payload `0x14` bytes).
pub fn build_pg_ctrl_allow_rpc(ctrl_id: u32) -> [u8; 0x14] {
    build_pg_ctrl_toggle_rpc(FUNC_PG_CTRL_ALLOW, ctrl_id)
}

/// `u=0x03 fn=0x05` (`elem_sz=0x28`, payload `0x14` bytes).
pub fn build_pg_ctrl_disallow_rpc(ctrl_id: u32) -> [u8; 0x14] {
    build_pg_ctrl_toggle_rpc(FUNC_PG_CTRL_DISALLOW, ctrl_id)
}

/// Extract `statsDmemOffset` returned at `+0x10` of a completed `0x06/0x13` (`PG_CTRL_INIT`) RPC.
///
/// Rejects zero, unaligned, and out-of-range offsets where the 24-byte `RM_PMU_PG_STAT` record
/// would extend past the 64 KiB GP102 PMU DMEM window.
pub fn parse_pg_ctrl_init_stats_dmem_offset(reply: &[u8]) -> Option<u32> {
    let off = crate::le::get::u32(reply, 0x10)?;
    if off == 0 || (off & 3) != 0 || off > PMU_DMEM_BYTES - PG_STAT_RECORD_BYTES {
        return None;
    }
    Some(off)
}

/// Populate stock 580.178.04 P40 `u=0x13 fn=0x0a` (`PERF` P8/P0 state notification, `0xd4` bytes)
/// in-place without emitting `memset`.
///
/// Stock sends this on `Queue::Low` immediately before `ALLOW` (P8: `p0 = false`) and after
/// `DISALLOW` when raising to P0 (`p0 = true`).
pub fn write_perf_state_notify_rpc(rpc: &mut [u8], p0: bool) -> bool {
    let Some(out) = init_rpc_slice(
        rpc,
        PERF_STATE_NOTIFY_BYTES,
        UNIT_PERF,
        FUNC_PERF_STATE_NOTIFY,
    ) else {
        return false;
    };
    let (pstate, gpc2, xbar2, mclk, sys2, pcie_gen) = if p0 {
        (1, 2_607_000, 2_505_000, 3_615_000, 2_328_000, 3)
    } else {
        (0, 1_088_000, 1_088_000, 405_000, 1_088_000, 1)
    };
    crate::le::set::u32(out, 0x10, pstate);
    crate::le::set::u32(out, 0x14, gpc2);
    crate::le::set::u32(out, 0x20, xbar2);
    crate::le::set::u32(out, 0x2c, mclk);
    crate::le::set::u32(out, 0x38, sys2);
    crate::le::set::u32(out, 0x44, 810_000); // HUB2CLK
    crate::le::set::u32(out, 0x50, 600_000); // DISPCLK
    crate::le::set::u32(out, 0x5c, 540_000); // PWRCLK
    crate::le::set::u32(out, 0x68, 405_000); // UTILSCLK
    crate::le::set::u32(out, 0x74, pcie_gen);
    true
}

/// Action emitted by [`LpwrGateController::plan_idle_tick`] for the runtime PMU worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LpwrIdleAction {
    /// No LPWR or P8-idle work needed on this tick (either GR is not ready yet, the transport
    /// failed, or the active mask already matches the desired mask).
    None,
    /// Enter P8 idle clocks/voltage and, when `allow_mask != 0`, arm those LPWR controllers.
    /// Complete with [`LpwrGateController::commit_idle_entered`].
    EnterP8Idle { allow_mask: u8 },
    /// While already at P8 idle, disallow `disallow_mask` and then allow `allow_mask` to match
    /// an updated policy bitmask. Complete with [`LpwrGateController::commit_resync`].
    ResyncMask { disallow_mask: u8, allow_mask: u8 },
    /// Clocks are raised (leaving P8 idle) or P8 entry failed while controllers remain armed;
    /// execute `PG_CTRL_DISALLOW` for each bit in `disallow_mask` (if nonzero) and complete with
    /// `commit_disallowed(true)` so the next idle tick re-enters P8 cleanly before re-arming.
    DisallowAndLeaveIdle { disallow_mask: u8 },
}

/// Ordering and fail-closed state machine for GP102 P8 idle and P40 LPWR/PG gating.
///
/// Enforces the live-verified bring-up ordering invariant (stock divergence SD-4778):
/// 1. P8 idle entry and `PG_CTRL_ALLOW` are deferred until `mark_gr_ready()` signals that
///    GR/FECS/GPCCS, golden image, BLCG/SLCG, CE, events, and MCLK SEQ1 initialization are
///    complete. Calling `ALLOW` during early PMU session bring-up caused the P40 to fail
///    bring-up on live hardware.
/// 2. Any MCLK P0 switch, P0 raise, or runtime teardown calls [`Self::pending_disallow_mask`]
///    to obtain the exact mask that must be disallowed before changing clocks or stopping PMU.
/// 3. Committed state (`allowed_mask`, `init_failed`) is updated only after hardware RPCs finish,
///    and an init failure latches fail-closed so subsequent idle ticks never re-arm gating.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LpwrGateController {
    gr_ready: bool,
    at_p8_idle: bool,
    allowed_mask: u8,
    init_failed: bool,
}

impl LpwrGateController {
    pub const fn new() -> Self {
        Self {
            gr_ready: false,
            at_p8_idle: false,
            allowed_mask: 0,
            init_failed: false,
        }
    }

    /// Signals that GR/FECS/GPCCS, golden image, BLCG/SLCG, CE, events, and MCLK SEQ1
    /// bring-up have completed, permitting P8 idle entry on the next idle tick.
    pub fn mark_gr_ready(&mut self) {
        self.gr_ready = true;
    }

    pub const fn is_gr_ready(&self) -> bool {
        self.gr_ready
    }

    pub const fn is_at_p8_idle(&self) -> bool {
        self.at_p8_idle
    }

    pub const fn allowed_mask(&self) -> u8 {
        self.allowed_mask
    }

    pub const fn init_failed(&self) -> bool {
        self.init_failed
    }

    /// Computes the action for an idle service tick without mutating committed hardware state.
    pub const fn plan_idle_tick(
        &self,
        desired_mask: u8,
        raised: bool,
        transport_failed: bool,
    ) -> LpwrIdleAction {
        if !self.gr_ready || transport_failed {
            return LpwrIdleAction::None;
        }
        if (raised && (self.at_p8_idle || self.allowed_mask != 0))
            || (!self.at_p8_idle && self.allowed_mask != 0)
        {
            return LpwrIdleAction::DisallowAndLeaveIdle {
                disallow_mask: self.allowed_mask,
            };
        }
        if raised {
            return LpwrIdleAction::None;
        }
        let effective = if self.init_failed {
            0
        } else {
            desired_mask & MASK_ALL
        };
        if !self.at_p8_idle {
            return LpwrIdleAction::EnterP8Idle {
                allow_mask: effective,
            };
        }
        if effective == self.allowed_mask {
            return LpwrIdleAction::None;
        }
        LpwrIdleAction::ResyncMask {
            disallow_mask: self.allowed_mask,
            allow_mask: effective,
        }
    }

    fn apply_mask_outcome(&mut self, allowed_mask: u8, init_failed: bool) {
        // Always retain every controller that hardware actually armed so a partial failure
        // (e.g. GR allowed before MS init failed) still disallows GR on wake or teardown.
        self.allowed_mask = allowed_mask & MASK_ALL;
        if init_failed {
            self.init_failed = true;
        }
    }

    /// Records the hardware outcome of [`LpwrIdleAction::EnterP8Idle`].
    pub fn commit_idle_entered(&mut self, entered_p8: bool, allowed_mask: u8, init_failed: bool) {
        self.at_p8_idle = entered_p8;
        self.apply_mask_outcome(allowed_mask, init_failed);
    }

    /// Records the hardware outcome of [`LpwrIdleAction::ResyncMask`].
    pub fn commit_resync(&mut self, allowed_mask: u8, init_failed: bool) {
        self.apply_mask_outcome(allowed_mask, init_failed);
    }

    /// Returns the bitmask of LPWR controllers that must be disallowed before an MCLK P0 switch,
    /// P0 raise, or runtime teardown. Call [`Self::commit_disallowed`] once `DISALLOW` completes.
    pub const fn pending_disallow_mask(&self) -> u8 {
        self.allowed_mask
    }

    /// Records that `DISALLOW` completed and the device is leaving P8 idle (for an active clock
    /// raise, MCLK switch, or teardown).
    pub fn commit_disallowed(&mut self, leaving_p8_idle: bool) {
        self.allowed_mask = 0;
        if leaving_p8_idle {
            self.at_p8_idle = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_rpc<const N: usize>(unit: u8, func: u8, words: &[(usize, u32)]) -> [u8; N] {
        let mut want = [0u8; N];
        want[1] = unit;
        want[2] = func;
        for &(off, val) in words {
            want[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
        want
    }

    #[test]
    fn lpwr_init_matches_stock_p40_wire_bytes() {
        assert_eq!(
            build_lpwr_init_rpc(),
            expected_rpc::<0x28>(
                0x06,
                0x00,
                &[(0x10, 1), (0x14, 0x10), (0x20, 0x01f9), (0x24, 0x01f4)],
            )
        );
        assert_eq!(
            build_lpwr_pre_init_19_rpc(),
            expected_rpc::<0x18>(0x06, 0x19, &[])
        );
        assert_eq!(
            build_lpwr_post_init_rpc(),
            expected_rpc::<0x38>(0x06, 0x01, &[])
        );
        assert_eq!(
            build_lpwr_ms_init_rpc(),
            expected_rpc::<0x1c>(0x06, 0x20, &[])
        );
    }

    #[test]
    fn pg_ctrl_init_and_threshold_match_stock_p40_wire_bytes() {
        assert_eq!(
            build_pg_ctrl_init_rpc(CTRL_GR, GR_IDLE_MASK),
            expected_rpc::<0x28>(0x06, 0x13, &[(0x20, 0x0124_022c), (0x24, 0)])
        );
        assert_eq!(
            build_pg_ctrl_init_rpc(CTRL_MS, MS_INIT_IDLE_MASK),
            expected_rpc::<0x28>(0x06, 0x13, &[(0x20, 0x000a_44a3), (0x24, 4)])
        );
        assert_eq!(
            build_pg_ctrl_threshold_rpc(CTRL_MS),
            expected_rpc::<0x24>(
                0x03,
                0x06,
                &[(0x10, 4), (0x14, 0x0000_d2f0), (0x18, 0x202f_bf00)],
            )
        );
    }

    #[test]
    fn subfeature_state_enable_and_disable_match_stock_offsets() {
        let mut short = [0u8; PG_SUBFEATURE_STATE_BYTES - 1];
        assert!(!write_pg_subfeature_state_rpc(&mut short, true));

        let mut want_en = [0u8; PG_SUBFEATURE_STATE_BYTES];
        want_en[1] = 0x03;
        want_en[2] = 0x12;
        want_en[0x10..0x19].copy_from_slice(&[0, 1, 1, 0, 1, 1, 1, 1, 1]);
        let mut en = [0xffu8; PG_SUBFEATURE_STATE_BYTES];
        assert!(write_pg_subfeature_state_rpc(&mut en, true));
        assert_eq!(en, want_en);

        let mut want_dis = [0u8; PG_SUBFEATURE_STATE_BYTES];
        want_dis[1] = 0x03;
        want_dis[2] = 0x12;
        want_dis[0x60..0x69].copy_from_slice(&[0, 1, 1, 0, 1, 1, 1, 1, 1]);
        let mut dis = [0xffu8; PG_SUBFEATURE_STATE_BYTES];
        assert!(write_pg_subfeature_state_rpc(&mut dis, false));
        assert_eq!(dis, want_dis);
    }

    #[test]
    fn allow_disallow_idle_mask_and_loadin_match_stock_wire_bytes() {
        assert_eq!(
            build_pg_ctrl_idle_mask_rpc(CTRL_GR, GR_IDLE_MASK),
            expected_rpc::<0x18>(0x03, 0x09, &[(0x10, 0x0124_022c), (0x14, 0)])
        );
        assert_eq!(
            build_pg_ctrl_idle_mask_rpc(CTRL_MS, MS_ACTIVE_IDLE_MASK),
            expected_rpc::<0x18>(0x03, 0x09, &[(0x10, 0x000a_04a3), (0x14, 4)])
        );
        assert_eq!(
            build_pg_ctrl_allow_rpc(CTRL_MS),
            expected_rpc::<0x14>(0x03, 0x04, &[(0x10, 4)])
        );
        assert_eq!(
            build_pg_ctrl_disallow_rpc(CTRL_GR),
            expected_rpc::<0x14>(0x03, 0x05, &[(0x10, 0)])
        );
        assert_eq!(
            build_pg_ctrl_disallow_rpc(CTRL_MS),
            expected_rpc::<0x14>(0x03, 0x05, &[(0x10, 4)])
        );
        assert_eq!(
            build_lpwr_loadin_rpc(),
            expected_rpc::<0x14>(0x06, 0x02, &[(0x10, 5)])
        );
    }

    #[test]
    fn perf_state_notify_and_stats_offset_match_stock_p40() {
        let mut short = [0u8; PERF_STATE_NOTIFY_BYTES - 1];
        assert!(!write_perf_state_notify_rpc(&mut short, false));

        let mut p8 = [0xffu8; PERF_STATE_NOTIFY_BYTES];
        assert!(write_perf_state_notify_rpc(&mut p8, false));
        assert_eq!(
            p8,
            expected_rpc::<PERF_STATE_NOTIFY_BYTES>(
                0x13,
                0x0a,
                &[
                    (0x10, 0),
                    (0x14, 1_088_000),
                    (0x20, 1_088_000),
                    (0x2c, 405_000),
                    (0x38, 1_088_000),
                    (0x44, 810_000),
                    (0x50, 600_000),
                    (0x5c, 540_000),
                    (0x68, 405_000),
                    (0x74, 1),
                ],
            )
        );

        let mut p0 = [0xffu8; PERF_STATE_NOTIFY_BYTES];
        assert!(write_perf_state_notify_rpc(&mut p0, true));
        assert_eq!(
            p0,
            expected_rpc::<PERF_STATE_NOTIFY_BYTES>(
                0x13,
                0x0a,
                &[
                    (0x10, 1),
                    (0x14, 2_607_000),
                    (0x20, 2_505_000),
                    (0x2c, 3_615_000),
                    (0x38, 2_328_000),
                    (0x44, 810_000),
                    (0x50, 600_000),
                    (0x5c, 540_000),
                    (0x68, 405_000),
                    (0x74, 3),
                ],
            )
        );

        let mut gr_reply = [0u8; 0x28];
        crate::le::set::u32(&mut gr_reply, 0x10, 0x3850);
        assert_eq!(
            parse_pg_ctrl_init_stats_dmem_offset(&gr_reply),
            Some(0x3850)
        );
        assert_eq!(parse_pg_ctrl_init_stats_dmem_offset(&[0u8; 0x28]), None);
        assert_eq!(parse_pg_ctrl_init_stats_dmem_offset(&[0u8; 0x10]), None);
        // Reject unaligned or out-of-DMEM-window offsets.
        crate::le::set::u32(&mut gr_reply, 0x10, 0x3852);
        assert_eq!(parse_pg_ctrl_init_stats_dmem_offset(&gr_reply), None);
        crate::le::set::u32(&mut gr_reply, 0x10, 0xfff0);
        assert_eq!(parse_pg_ctrl_init_stats_dmem_offset(&gr_reply), None);
        crate::le::set::u32(&mut gr_reply, 0x10, 0xffe8);
        assert_eq!(
            parse_pg_ctrl_init_stats_dmem_offset(&gr_reply),
            Some(0xffe8)
        );
    }

    #[test]
    fn lpwr_gate_controller_defers_until_post_gr_and_latches_failure() {
        let mut ctrl = LpwrGateController::new();
        assert!(!ctrl.is_gr_ready());
        assert!(!ctrl.is_at_p8_idle());

        // Pre-GR idle ticks must never enter P8 idle or issue ALLOW.
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::None
        );

        // Once GR/FECS/golden/BLCG/CE/events/SEQ1 finish, first idle tick enters P8 + ALLOW.
        ctrl.mark_gr_ready();
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL | 0xf0, false, false),
            LpwrIdleAction::EnterP8Idle {
                allow_mask: MASK_ALL
            }
        );
        // Raised or transport-failed ticks suppress idle transitions.
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, true, false),
            LpwrIdleAction::None
        );
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, true),
            LpwrIdleAction::None
        );

        ctrl.commit_idle_entered(true, MASK_ALL, false);
        assert!(ctrl.is_at_p8_idle());
        assert_eq!(ctrl.allowed_mask(), MASK_ALL);
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::None
        );
        // Raising clocks while LPWR is still armed requests DisallowAndLeaveIdle, and
        // committing `commit_disallowed(true)` forces a fresh EnterP8Idle on the next idle tick.
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, true, false),
            LpwrIdleAction::DisallowAndLeaveIdle {
                disallow_mask: MASK_ALL
            }
        );
        ctrl.commit_disallowed(true);
        assert!(!ctrl.is_at_p8_idle());
        assert_eq!(ctrl.allowed_mask(), 0);
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::EnterP8Idle {
                allow_mask: MASK_ALL
            }
        );
        ctrl.commit_idle_entered(true, MASK_ALL, false);

        // Dynamic mask change while idle disallows previous mask and allows new mask.
        assert_eq!(
            ctrl.plan_idle_tick(MASK_MS, false, false),
            LpwrIdleAction::ResyncMask {
                disallow_mask: MASK_ALL,
                allow_mask: MASK_MS
            }
        );
        ctrl.commit_resync(MASK_MS, false);
        assert_eq!(ctrl.allowed_mask(), MASK_MS);

        // Before MCLK P0 switch / P0 raise / teardown, disallow active mask and leave P8 idle.
        assert_eq!(ctrl.pending_disallow_mask(), MASK_MS);
        ctrl.commit_disallowed(true);
        assert!(!ctrl.is_at_p8_idle());
        assert_eq!(ctrl.allowed_mask(), 0);

        // Partial-success failure during idle entry (GR armed before MS failed) must preserve
        // MASK_GR in pending_disallow_mask while latching init_failed so future ticks disarm
        // GR and never re-arm gating.
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::EnterP8Idle {
                allow_mask: MASK_ALL
            }
        );
        ctrl.commit_idle_entered(true, MASK_GR, true);
        assert!(ctrl.init_failed());
        assert_eq!(ctrl.pending_disallow_mask(), MASK_GR);
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::ResyncMask {
                disallow_mask: MASK_GR,
                allow_mask: 0
            }
        );
        ctrl.commit_disallowed(true);
        assert_eq!(ctrl.pending_disallow_mask(), 0);
        assert_eq!(
            ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::EnterP8Idle { allow_mask: 0 }
        );

        // Partial-success failure during resync preserves any still-armed controller mask.
        let mut resync_ctrl = LpwrGateController::new();
        resync_ctrl.mark_gr_ready();
        resync_ctrl.commit_idle_entered(true, MASK_GR, false);
        assert_eq!(
            resync_ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::ResyncMask {
                disallow_mask: MASK_GR,
                allow_mask: MASK_ALL
            }
        );
        resync_ctrl.commit_resync(MASK_GR, true);
        assert!(resync_ctrl.init_failed());
        assert_eq!(resync_ctrl.pending_disallow_mask(), MASK_GR);
        assert_eq!(
            resync_ctrl.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::ResyncMask {
                disallow_mask: MASK_GR,
                allow_mask: 0
            }
        );

        // Failed P8 entry with GR still armed requests DisallowAndLeaveIdle before any new idle attempt.
        let mut failed_entry = LpwrGateController::new();
        failed_entry.mark_gr_ready();
        failed_entry.commit_idle_entered(false, MASK_GR, true);
        assert!(!failed_entry.is_at_p8_idle());
        assert!(failed_entry.init_failed());
        assert_eq!(failed_entry.pending_disallow_mask(), MASK_GR);
        assert_eq!(
            failed_entry.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::DisallowAndLeaveIdle {
                disallow_mask: MASK_GR
            }
        );
        failed_entry.commit_disallowed(true);
        assert_eq!(
            failed_entry.plan_idle_tick(MASK_ALL, false, false),
            LpwrIdleAction::EnterP8Idle { allow_mask: 0 }
        );

        // Disallowing without leaving P8 clears allowed_mask while keeping at_p8_idle set so
        // the next idle tick does not issue a redundant P8 entry.
        let mut stay_p8 = LpwrGateController::new();
        stay_p8.mark_gr_ready();
        stay_p8.commit_idle_entered(true, MASK_MS, false);
        stay_p8.commit_disallowed(false);
        assert!(stay_p8.is_at_p8_idle());
        assert_eq!(stay_p8.pending_disallow_mask(), 0);
        assert_eq!(
            stay_p8.plan_idle_tick(0, false, false),
            LpwrIdleAction::None
        );
        assert_eq!(
            stay_p8.plan_idle_tick(MASK_MS, false, false),
            LpwrIdleAction::ResyncMask {
                disallow_mask: 0,
                allow_mask: MASK_MS
            }
        );

        // Raising clocks while at P8 idle with zero controllers armed must still leave P8 idle
        // so the subsequent unraised tick requests EnterP8Idle rather than ResyncMask.
        let mut zero_mask_wake = LpwrGateController::new();
        zero_mask_wake.mark_gr_ready();
        zero_mask_wake.commit_idle_entered(true, 0, false);
        assert_eq!(
            zero_mask_wake.plan_idle_tick(MASK_MS, true, false),
            LpwrIdleAction::DisallowAndLeaveIdle { disallow_mask: 0 }
        );
        zero_mask_wake.commit_disallowed(true);
        assert!(!zero_mask_wake.is_at_p8_idle());
        assert_eq!(
            zero_mask_wake.plan_idle_tick(MASK_MS, false, false),
            LpwrIdleAction::EnterP8Idle {
                allow_mask: MASK_MS
            }
        );
    }
}
