"""Exercise the two NVKMS frequency checks against stock-format range fields."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
else:
    from cc_helper import cc_cmd, run_probe

DRIVER = Path(__file__).resolve().parents[2] / 'kernel-open/nvidia-modeset/nvidia_rs_modeset.c'
MODESET_DIR = DRIVER.parent
MOCK = r'''
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
typedef uint32_t u32;
typedef uint64_t u64;
typedef uint8_t u8;
#define div_u64(n, d) ((n) / (d))
#define div64_u64(n, d) ((n) / (d))
#include "nvkms_mode_reply.h"
struct nv_rs_nvkms_mode_timing { u32 pixel_clock_khz, htotal, vtotal, flags, refresh_mhz; };
static int nv_rs_nvkms_mode_validate(const struct nv_rs_nvkms_mode_timing *mt,
                                    u32 w, u32 h, u32 clock) {
    (void)w;
    (void)h;
    assert(mt->htotal && mt->vtotal); /* The caller must reject zero totals first. */
    return mt->pixel_clock_khz <= clock ? 0 : -1;
}
struct ranges { u32 source, count; struct { u32 high, low; } range[8]; };
struct params { u8 verbose[4]; u32 stereo, overrides, ignore_edid; struct ranges h, v; u32 dsc, bpp, rest[2]; };
'''
TEST = r'''
int main(void) {
    struct params p = {0};
    struct nv_rs_nvkms_mode_timing m = { .pixel_clock_khz = 25175, .htotal = 800, .vtotal = 525, .refresh_mhz = 59940 };
    const u8 *syncs = (const u8 *)&p.ignore_edid;
    const u64 pclk_hz = (u64)m.pixel_clock_khz * 1000ULL;
    p.h.source = NVKMS_SYNC_SOURCE_CLIENT_BEFORE_EDID;
    p.h.count = 1; p.h.range[0].low = p.h.range[0].high = 31500;
    p.v.source = NVKMS_SYNC_SOURCE_CLIENT_BEFORE_EDID;
    p.v.count = 1; p.v.range[0].low = p.v.range[0].high = 60000;
    const char *reason = NULL;
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    m.refresh_mhz = 60599;
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    m.refresh_mhz = 60600; /* exactly at the exclusive 101% upper bound */
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    m.refresh_mhz = 59400; /* exactly at the exclusive 99% lower bound */
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    m.refresh_mhz = 59401;
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    p.h.range[0].low = p.h.range[0].high = 50000;
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    p.overrides = 1u << 2; /* bypass H only */
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    m.refresh_mhz = 30000;
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    p.overrides = 1u << 3; /* bypass V only */
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL)); /* H still fails */
    p.h.range[0].low = p.h.range[0].high = 31500;
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL)); /* V is bypassed */
    p.h.range[0].low = p.h.range[0].high = 50000;
    p.overrides |= 1u << 2; /* bypass both */
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
    assert(nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, true, &reason));
    assert(reason == NULL);
    m.flags = 0x10u; /* interlaced HDMI 3D unconditionally rejected */
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, true, &reason));
    assert(reason != NULL && strcmp(reason, "Interlaced frame packed HDMI 3D modes are not supported.") == 0);
    m.flags = 0;
    m.htotal = 0;
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, &reason));
    assert(reason == NULL);
    m.htotal = 800;
    m.vtotal = 0;
    assert(!nv_rs_modeset_check_mode_validation((u8 *)&p, syncs, &m, pclk_hz, m.refresh_mhz, false, NULL));
}
'''


class FrequencyRangeTests(unittest.TestCase):
    def test_explicit_ranges_and_overrides(self):
        c = DRIVER.read_text()
        start = c.index('/* Validate stock 580 NvKmsModeValidationParams')
        end = c.index('/* Encode nv_rs_nvkms_mode_timing', start)
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / 'probe'
            subprocess.run([*cc_cmd(), '-UNDEBUG', '-std=c11', '-Wall', '-Werror',
                            f'-I{MODESET_DIR}', '-x', 'c', '-', '-o', str(probe)],
                           input=MOCK + c[start:end] + TEST, text=True, check=True, timeout=60)
            run_probe(probe, 'explicit_ranges_and_overrides', cwd=tmp)


if __name__ == "__main__":
    unittest.main()
