"""Pass EDID and DisplayID timings through the Rust parser and the C NvModeTimings encoder."""

from pathlib import Path
import subprocess
import tempfile
import unittest

if __package__:
    from .cc_helper import cc_cmd, run_probe
    from .test_drm_wayland_syncobj import extract_function
else:
    from cc_helper import cc_cmd, run_probe
    from test_drm_wayland_syncobj import extract_function


ROOT = Path(__file__).resolve().parents[2]
DRIVER = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"
MODES = ROOT / "src/nvidia/src/nvkms/modes.rs"
C_TYPES = """
#include <stdint.h>
#include <string.h>
typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
"""
RUST_PROBE = """
use std::io::{Read, Write};
const EINVAL: i32 = -22;
#[allow(dead_code)]
mod le;
#[allow(dead_code)]
mod modes;

// SAFETY: this signature matches the test wrapper below.
unsafe extern "C" {
    fn encode(dst: *mut u8, timing: &modes::NvkmsModeTiming, version: *const std::ffi::c_char);
}

fn main() {
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data).unwrap();
    let timing = if data.len() == 18 {
        modes::parse_dtd(&data, 520, 320, true).unwrap()
    } else {
        let mut mode = modes::NvkmsModeTiming::default();
        assert_eq!(modes::validate_mode_index_from_edid(&data, 0, &mut mode), 0);
        mode
    };
    for version in [c"580.178.04", c"615.71.09", c"620.85.02"] {
        let mut wire = [0xffu8; 48];
        // SAFETY: wire covers all 48 bytes and is disjoint from the live timing and C string.
        unsafe { encode(wire.as_mut_ptr(), &timing, version.as_ptr()) };
        std::io::stdout().write_all(&wire).unwrap();
    }
}
"""


class DetailedTimingImageSizeTest(unittest.TestCase):
    def test_stock_wire_records(self):
        source = DRIVER.read_text()
        struct = source.index("struct nv_rs_nvkms_mode_timing {")
        releases = "\n".join(line for line in source.splitlines() if line.startswith("#define NV_RS_KMS_CLIENT_"))
        c = "\n".join([
            C_TYPES, releases,
            source[struct:source.index("\n};", struct) + 3],
            extract_function(source, "static u32 nv_rs_kms_client_abi("),
            extract_function(source, "static void nv_rs_modeset_encode_nv_mode_timings("),
            """
void encode(u8 dst[48], const struct nv_rs_nvkms_mode_timing *mt, const char *version)
{
    nv_rs_modeset_encode_nv_mode_timings(dst, mt, nv_rs_kms_client_abi(version));
}
""",
        ])
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "le.rs").symlink_to(MODES.parent.parent / "le.rs")
            (tmp / "modes.rs").symlink_to(MODES)
            (tmp / "probe.rs").write_text(RUST_PROBE)
            subprocess.run([*cc_cmd(), "-std=c11", "-Wall", "-Werror", "-fPIC", "-c", "-x", "c", "-",
                            "-o", "encoder.o"], cwd=tmp, input=c, text=True, check=True, timeout=60)
            subprocess.run(["rustc", "--edition=2024", tmp / "probe.rs", "-C",
                            f"link-arg={tmp / 'encoder.o'}", "-o", tmp / "probe"],
                           cwd=ROOT, check=True, timeout=60)

            # 148.5 MHz, 1920x1080p60. Stock 580.178.04 _nv003335kms decodes
            # DTD bytes 12-14. _nv000614kms returns this 48-byte NvModeTimings.
            dtd = bytearray.fromhex("02 3a 80 18 71 38 2d 40 58 2c 45 00 00 00 00 00 00 1e")
            wire = bytearray.fromhex(
                "20 ee d9 08 00 00 00 00 60 ea 00 00 80 07 d8 07 "
                "04 08 98 08 00 00 38 04 3c 04 41 04 65 04 00 00 "
                "00 00 00 00 01 00 01 00 00 00 00 00 00 00 00 00"
            )
            def check(label, descriptor, expected):
                with self.subTest(case=label):
                    res = run_probe(tmp / "probe", f"stock_wire_records[{label}]",
                                    input=bytes(descriptor), capture_output=True)
                    self.assertEqual(res.stdout, bytes(expected) * 3)

            for image, size_mm in [
                ("01 00 00", "01 00 00 00"),
                ("02 00 00", "02 00 00 00"),
                ("03 00 00", "03 00 00 00"),
                ("04 00 00", "04 00 00 00"),
                ("10 09 00", "00 00 00 00"),  # Exact 16:9 pair
                ("20 12 00", "20 00 12 00"),  # 32 x 18 mm
                ("4b 4a 21", "4b 02 4a 01"),  # 587 x 330 mm
            ]:
                dtd[12:15] = bytes.fromhex(image)
                wire[30:34] = bytes.fromhex(size_mm)
                check(image, dtd, wire)

            # Same converter with 540-line fields. Both 1080i DTDs use
            # 562 whole lines per field and report vTotal 1124 at +28.
            for rate, descriptor, expected in [
                (60, "01 1d 80 18 71 1c 16 20 58 2c 25 00 0f 28 21 00 00 9e",
                 "10 f7 6c 04 00 00 00 00 60 ea 00 00 80 07 d8 07 "
                 "04 08 98 08 00 00 38 04 3c 04 46 04 64 04 0f 02 "
                 "28 01 01 00 01 00 01 00 00 00 00 00 00 00 00 00"),
                (50, "01 1d 80 d0 72 1c 16 20 10 2c 25 80 10 09 00 00 00 9e",
                 "10 f7 6c 04 00 00 00 00 50 c3 00 00 80 07 90 09 "
                 "bc 09 50 0a 00 00 38 04 3c 04 46 04 64 04 00 00 "
                 "00 00 01 00 01 00 01 00 00 00 00 00 00 00 00 00"),
            ]:
                check(f"1080i{rate}", bytes.fromhex(descriptor), bytes.fromhex(expected))

            # DisplayID Type VII has a 1 kHz clock. R580 _nv003325kms
            # computes refresh before rounding to 10 kHz. _nv000614kms
            # also preserves the exact VGA clock via _nv000578kms.
            # NVT_TIMINGtoNvModeTimings uses the R580 units on 615.71.09
            # and preserves the 1 kHz clock at +0 on 620.85.02.
            edid = bytearray(256)
            edid[:8] = bytes.fromhex("00 ff ff ff ff ff ff 00")
            edid[18:20] = bytes([1, 4])
            edid[38:54] = bytes([1] * 16)
            edid[126] = 1
            edid[127] = -sum(edid[:127]) & 255
            edid[128:136] = bytes([0x70, 0x20, 23, 0, 0, 0x22, 1, 20])
            for clock, tail, hz_legacy, mhz in [
                (1187996, "04ff0e2f02af8057006f08590007000900", 1188000000, 120000),
                (148494, "047f07170157802b0037042c0003800400", 148490000, 59998),
                (148495, "047f07170157802b0037042c0003800400", 148500000, 59998),
                (25175, "047f029f000f005f00df012c0009000100", 25175000, 59940),
                (25176, "047f029f000f005f00df012c0009000100", 25180000, 59943),
            ]:
                edid[136:156] = (clock - 1).to_bytes(3, "little") + bytes.fromhex(tail)
                edid[156] = -sum(edid[129:156]) & 255
                edid[255] = -sum(edid[128:255]) & 255
                with self.subTest(clock=clock):
                    res = run_probe(tmp / "probe", f"displayid[{clock}]",
                                    input=bytes(edid), capture_output=True)
                    r580, r615, r620 = res.stdout[:48], res.stdout[48:96], res.stdout[96:]
                    self.assertEqual(r580[:12], hz_legacy.to_bytes(8, "little") + mhz.to_bytes(4, "little"))
                    self.assertEqual(r615, r580)
                    self.assertEqual(r620[:8], (clock * 1000).to_bytes(8, "little"))
                    self.assertEqual(r620[8:], r580[8:])


if __name__ == "__main__":
    unittest.main()
