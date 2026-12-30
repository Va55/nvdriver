"""Check indexed descriptions across the Rust selector and the C reply writer."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
    from .test_drm_wayland_syncobj import extract_function
    from .test_nvkms_mode_image_size import C_TYPES, DRIVER, MODES, ROOT
else:
    from cc_helper import cc_cmd, run_probe
    from test_drm_wayland_syncobj import extract_function
    from test_nvkms_mode_image_size import C_TYPES, DRIVER, MODES, ROOT


PROBE = """
use std::io::{Read, Write};
const EINVAL: i32 = -22;
#[allow(dead_code)]
mod le;
#[allow(dead_code)]
mod modes;

// SAFETY: the C wrapper takes a pointer to a full reply and the shared timing record.
unsafe extern "C" {
    fn build_reply(reply: *mut u8, timing: &modes::NvkmsModeTiming, accepted: bool);
}

fn main() {
    let mut edid = Vec::new();
    std::io::stdin().read_to_end(&mut edid).unwrap();
    let mut timing = modes::NvkmsModeTiming::default();
    for index in 0.. {
        if modes::validate_mode_index_from_edid(&edid, index, &mut timing) != 0 {
            break;
        }
        for accepted in [false, true] {
            let mut reply = [0u8; 512];
            // SAFETY: the full reply and initialized timing are live and disjoint.
            unsafe { build_reply(reply.as_mut_ptr(), &timing, accepted) };
            assert_eq!(reply[1], u8::from(accepted));
            std::io::stdout().write_all(&reply[237..301]).unwrap();
        }
    }
}
"""


def compile_probe(tmp):
    source = DRIVER.read_text()
    struct = source.index("struct nv_rs_nvkms_mode_timing {")
    handler = extract_function(source, "static long nv_rs_modeset_validate_mode_index(")
    start = handler.index("if (mrc == 0)")
    end = handler.index("return nv_rs_modeset_validate_finish(", start)
    code = C_TYPES + source[struct:source.index("\n};", struct) + 3] + r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#define scnprintf snprintf
#define NVKMS_VAL_IDX_REP_VALID_SYNCS 88u
#define nv_rs_modeset_validate_alloc_info(...) 0
#define nvkms_fill_valid_syncs(...) ((void)0)
#define nvkms_fill_validate_reply_tail(...) ((void)0)
#define nv_rs_modeset_check_mode_validation(mv, syncs, mtp, pclk, rrz, h3d, rsn) \
    ((void)(mv), (void)(syncs), (void)(mtp), (void)(pclk), (void)(rrz), (void)(h3d), (void)(rsn), accepted)
#define nv_rs_modeset_encode_nv_mode_timings(dst, mtp, a) \
    ((void)(mtp), (void)(a), memset((dst), 0, 48))
static int build_reply_impl(u8 *reply, const struct nv_rs_nvkms_mode_timing *timing, bool accepted) {
    struct nv_rs_nvkms_mode_timing mt = *timing;
    u8 req_buf[256] = { 0 };
    u8 wire_timings[48] = { 0 };
    struct { u8 *reply, *req_buf; } ctx = { .reply = reply, .req_buf = req_buf };
    int mrc = 0;
    bool color_ok = true;
    u32 abi = 0;
""" + handler[start:end] + """
    return 0;
}
void build_reply(u8 *reply, const struct nv_rs_nvkms_mode_timing *timing, bool accepted) {
    assert(build_reply_impl(reply, timing, accepted) == 0);
}
"""
    (tmp / "le.rs").symlink_to(MODES.parent.parent / "le.rs")
    (tmp / "modes.rs").symlink_to(MODES)
    (tmp / "probe.rs").write_text(PROBE)
    subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-fPIC", "-c", "-x", "c", "-",
                    "-o", "reply.o"], cwd=tmp, input=code, text=True, check=True, timeout=60)
    subprocess.run(["rustc", "--edition=2024", tmp / "probe.rs", "-C",
                    f"link-arg={tmp / 'reply.o'}", "-o", tmp / "probe"],
                   cwd=ROOT, check=True, timeout=60)


class ModeDescriptionTest(unittest.TestCase):
    def test_cta_descriptions(self):
        edid = bytearray(256)
        edid[:8] = bytes.fromhex("00 ff ff ff ff ff ff 00")
        edid[18:20] = bytes([1, 4])
        edid[38:54] = bytes([1] * 16)
        edid[54:72] = bytes.fromhex("02 3a 80 18 71 38 2d 40 58 2c 45 00 00 00 00 00 00 1e")
        edid[126] = 1
        edid[127] = -sum(edid[:127]) & 255
        data = bytes([0x48, 1, 3, 2, 5, 0x90, 97, 193, 219])
        data += bytes.fromhex("6b 03 0c 00 10 00 00 00 20 00 20 01")
        edid[128:132] = bytes([2, 3, 4 + len(data), 0])
        edid[132:132 + len(data)] = data
        edid[-1] = -sum(edid[128:]) & 255

        # 580.178.04 _nv003297kms and _nv003280kms. The first of two
        # identical rasters keeps its VIC. The native bit is not part of it.
        descriptions = [
            b"", b"",  # base DTD, VGA
            b"CTA-861G:#  3:  720x 480x 59.940Hz/P",
            b"CTA-861G:#  5: 1920x1080x 59.940Hz/I",
            b"CTA-861G:# 16: 1920x1080x 59.940Hz/P",
            b"CTA-861G:# 97: 3840x2160x 59.940Hz/P",
            b"CTA-861G:#193: 5120x2160x120.000Hz/P",
            b"CTA-861G:#219: 4096x2160x119.880Hz/P",
            b"",  # HDMI vendor timing
        ]
        with tempfile.TemporaryDirectory() as work:
            tmp = Path(work)
            compile_probe(tmp)
            result = run_probe(tmp / "probe", "cta_descriptions", input=bytes(edid), capture_output=True)
            self.assertEqual(result.stdout, b"".join(s.ljust(64, b"\0") * 2 for s in descriptions))


if __name__ == "__main__":
    unittest.main()
