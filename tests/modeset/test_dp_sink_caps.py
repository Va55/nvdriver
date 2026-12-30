#!/usr/bin/env python3
"""Host test for the pure DP sink-cap decisions in dp_sink_caps.h.

The ceiling is the sink-or-fake value, then min'd with the GPU. An empty slot
is the fake DPCD (HBR3 x4), never the GPU maximum passed in by the caller.
"""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "tests/vm") not in sys.path:
    sys.path.insert(0, str(ROOT / "tests/vm"))
from cc_helper import cc_cmd, run_probe  # noqa: E402

HEADER = ROOT / "kernel-open/nvidia-modeset/dp_sink_caps.h"

C_MAIN = r"""
#include <assert.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include "dp_sink_caps.h"

int main(void) {
    struct kms_dp_ceiling c;

    assert(kms_dp_ext_block_present(0x80U));
    assert(kms_dp_ext_block_present(0xffU));
    assert(!kms_dp_ext_block_present(0x7fU));
    assert(!kms_dp_ext_block_present(0x00U));

    assert(kms_dp_exact_link_bw(0x06U) == 0x06U);
    assert(kms_dp_exact_link_bw(0x0aU) == 0x0aU);
    assert(kms_dp_exact_link_bw(0x14U) == 0x14U);
    assert(kms_dp_exact_link_bw(0x1eU) == 0x1eU);
    assert(kms_dp_exact_link_bw(0x00U) == 0x0aU);
    assert(kms_dp_exact_link_bw(0x1fU) == 0x0aU);

    assert(kms_dp_exact_lanes(0x00U) == 0U);
    assert(kms_dp_exact_lanes(0x01U) == 1U);
    assert(kms_dp_exact_lanes(0x02U) == 2U);
    assert(kms_dp_exact_lanes(0x84U) == 4U);
    assert(kms_dp_exact_lanes(0x08U) == 4U);
    assert(kms_dp_exact_lanes(0x03U) == 1U);

    assert(kms_dp_map_phy_repeater(0x00U) == 0U);
    assert(kms_dp_map_phy_repeater(0x80U) == 1U);
    assert(kms_dp_map_phy_repeater(0x40U) == 2U);
    assert(kms_dp_map_phy_repeater(0x20U) == 3U);
    assert(kms_dp_map_phy_repeater(0x10U) == 4U);
    assert(kms_dp_map_phy_repeater(0x08U) == 5U);
    assert(kms_dp_map_phy_repeater(0x04U) == 6U);
    assert(kms_dp_map_phy_repeater(0x02U) == 0U);
    assert(kms_dp_map_phy_repeater(0x01U) == 0U);

    /* Empty or failed: fake HBR3 x4, then min with the GPU. GPU RBR does not
     * become the sink. */
    c = kms_dp_ceiling(KMS_DP_SINK_EMPTY, 0x06U, 1U, 0x06U, 4U);
    assert(c.fake && c.bw == 0x06U && c.lanes == 4U);
    c = kms_dp_ceiling(KMS_DP_SINK_FAKE, 0x06U, 1U, 0x1eU, 4U);
    assert(c.fake && c.bw == KMS_DP_FAKE_LINK_BW && c.lanes == KMS_DP_FAKE_LANES);
    c = kms_dp_ceiling(KMS_DP_SINK_LIVE, 0x14U, 4U, 0x1eU, 4U);
    assert(!c.fake && c.bw == 0x14U && c.lanes == 4U);
    c = kms_dp_ceiling(KMS_DP_SINK_LIVE, 0x1eU, 8U, 0x1eU, 0U);
    assert(c.bw == 0x1eU && c.lanes == 8U);
    c = kms_dp_ceiling(KMS_DP_SINK_LIVE, 0x0aU, 0U, 0x1eU, 4U);
    assert(!c.fake && c.bw == 0x0aU && c.lanes == 0U);

    /* Margin is strict <. 4K120 (28.512 Gbps) fits neither HBR3 nor HBR2. */
    assert(kms_dp_uncomp_fits(25764480000ULL - 1ULL, 0x1eU, 4U));
    assert(!kms_dp_uncomp_fits(25764480000ULL, 0x1eU, 4U));
    assert(!kms_dp_uncomp_fits(28512000000ULL, 0x1eU, 4U));
    assert(!kms_dp_uncomp_fits(28512000000ULL, 0x14U, 4U));
    assert(kms_dp_uncomp_fits(17176320000ULL - 1ULL, 0x14U, 4U));
    assert(!kms_dp_uncomp_fits(17176320000ULL, 0x14U, 4U));
    assert(kms_dp_uncomp_fits(20000000000ULL, 0x1eU, 4U));
    assert(!kms_dp_uncomp_fits(20000000000ULL, 0x14U, 4U));
    assert(!kms_dp_uncomp_fits(1ULL, 0x0aU, 0U));
    assert(!kms_dp_uncomp_fits(1ULL, 0x05U, 4U));

    /* DPCD revision comparison and DP 1.0 power-state guard (dp_configcaps.cpp:1841). */
    assert(kms_dp_rev_at_least(0x11U, 1U, 1U));
    assert(kms_dp_rev_at_least(0x14U, 1U, 1U));
    assert(kms_dp_rev_at_least(0x20U, 1U, 4U));
    assert(!kms_dp_rev_at_least(0x10U, 1U, 1U));
    assert(!kms_dp_rev_at_least(0x12U, 1U, 4U));

    assert(!kms_dp_supports_power_state(KMS_DP_SINK_LIVE, 0x10U));
    assert(kms_dp_supports_power_state(KMS_DP_SINK_LIVE, 0x11U));
    assert(kms_dp_supports_power_state(KMS_DP_SINK_LIVE, 0x14U));
    assert(kms_dp_supports_power_state(KMS_DP_SINK_LIVE, 0x00U));
    assert(kms_dp_supports_power_state(KMS_DP_SINK_FAKE, 0x10U));
    assert(kms_dp_supports_power_state(KMS_DP_SINK_EMPTY, 0x10U));

    /* Extended DPRX sleep/wake timeout request (DPCD 0x2211) and D0/D3 clamping. */
    assert(kms_dp_parse_wake_timeout_ms(0U) == 1U);
    assert(kms_dp_parse_wake_timeout_ms(1U) == 20U);
    assert(kms_dp_parse_wake_timeout_ms(5U) == 100U);
    assert(kms_dp_power_timeout_ms(true, 0U) == 2U);
    assert(kms_dp_power_timeout_ms(true, 1U) == 2U);
    assert(kms_dp_power_timeout_ms(true, 60U) == 60U);
    assert(kms_dp_power_timeout_ms(false, 60U) == 2U);

    /* Stock EDID disableDpcdPowerOff WAR (dp_wardatabase.cpp:250,273,395,401). */
    {
        uint8_t edid[16];
        memset(edid, 0, sizeof(edid));
        assert(!kms_dp_edid_bypass_dpcd_power_off(NULL, 16U));
        assert(!kms_dp_edid_bypass_dpcd_power_off(edid, 11U));
        assert(!kms_dp_edid_bypass_dpcd_power_off(edid, 16U));

        /* AUO (0xAF06): ManufID = (edid[9] << 8) | edid[8] */
        edid[8] = 0x06U; edid[9] = 0xAFU;
        edid[10] = 0x9BU; edid[11] = 0x10U; /* 0x109B */
        assert(kms_dp_edid_bypass_dpcd_power_off(edid, sizeof(edid)));
        edid[10] = 0x9BU; edid[11] = 0x11U; /* 0x119B */
        assert(kms_dp_edid_bypass_dpcd_power_off(edid, sizeof(edid)));
        edid[10] = 0x3CU; edid[11] = 0x10U; /* AUO 0x103C: unrelated WAR */
        assert(!kms_dp_edid_bypass_dpcd_power_off(edid, sizeof(edid)));

        /* HP (0xF022): ProductID 0x192F */
        edid[8] = 0x22U; edid[9] = 0xF0U;
        edid[10] = 0x2FU; edid[11] = 0x19U;
        assert(kms_dp_edid_bypass_dpcd_power_off(edid, sizeof(edid)));
        edid[10] = 0x30U; edid[11] = 0x19U;
        assert(!kms_dp_edid_bypass_dpcd_power_off(edid, sizeof(edid)));

        /* kms_dp_sink_apply_edid records both WAR bit and 8-byte EDID sink identity. */
        struct nv_rs_kms_dp_sink slot;
        memset(&slot, 0, sizeof(slot));
        edid[8] = 0x06U; edid[9] = 0xAFU; edid[10] = 0x9BU; edid[11] = 0x10U;
        edid[12] = 0x12U; edid[13] = 0x34U; edid[14] = 0x56U; edid[15] = 0x78U;
        kms_dp_sink_apply_edid(&slot, edid, 12U);
        assert(slot.edid_war_valid == 1U && slot.bypass_dpcd_off == 1U && slot.edid_id_valid == 0U);
        kms_dp_sink_apply_edid(&slot, edid, sizeof(edid));
        assert(slot.edid_id_valid == 1U && memcmp(slot.edid_id, edid + 8, 8) == 0);

        /* kms_dp_sink_identity_matches requires LIVE state, same aux_rd/ext_block, and all 16 bytes. */
        uint8_t blk[16];
        for (uint32_t i = 0U; i < 16U; i++)
            blk[i] = (uint8_t)(0x10U + i);
        memset(&slot, 0, sizeof(slot));
        slot.state = KMS_DP_SINK_LIVE;
        slot.aux_rd = 0x80U;
        slot.ext_block = 1U;
        memcpy(slot.cap_block, blk, sizeof(blk));
        assert(kms_dp_sink_identity_matches(&slot, 0x80U, 1U, blk));
        assert(!kms_dp_sink_identity_matches(&slot, 0x00U, 1U, blk));
        assert(!kms_dp_sink_identity_matches(&slot, 0x80U, 0U, blk));
        blk[0] = 0x12U;
        assert(!kms_dp_sink_identity_matches(&slot, 0x80U, 1U, blk));
        blk[0] = 0x10U;
        blk[15] ^= 0x01U;
        assert(!kms_dp_sink_identity_matches(&slot, 0x80U, 1U, blk));
        blk[15] ^= 0x01U;
        slot.state = KMS_DP_SINK_FAKE;
        assert(!kms_dp_sink_identity_matches(&slot, 0x80U, 1U, blk));
    }
    return 0;
}
"""


class DpSinkCaps(unittest.TestCase):
    def test_cache_and_fallback_decisions(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "t.c"
            exe = Path(tmp) / "t"
            src.write_text(C_MAIN)
            subprocess.run(
                [*cc_cmd(), "-std=c11", "-Wall", "-Werror",
                 f"-I{HEADER.parent}", "-o", str(exe), str(src)],
                check=True,
                timeout=60,
            )
            run_probe(exe, "dp_sink_caps", cwd=tmp)


if __name__ == "__main__":
    unittest.main()
