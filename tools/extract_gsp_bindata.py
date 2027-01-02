#!/usr/bin/env python3
"""Rebuild the SEC2 Booter and generic falcon bootloader images in src/nvidia/src/gpu/ucode/ from NVIDIA's
MIT-licensed open-gpu-kernel-modules checkout at tag 580.178.04 (src/nvidia/generated/g_bindata_*.c).

Booters are written as nvfw_bin_hdr + nvfw_hs_header_v2 + nvfw_hs_load_header_v2 with the production image and
signatures (the layout nouveau and linux-firmware use, and ga10x_gsp::parse_booter reads). --check compares
instead of writing; the GA102 images already in the tree reproduce byte for byte.

The images in ucode/ come from tag 580.178.04. --release 580.196.07 writes the Booters of a checkout of that tag
into ucode/580.196.07/ (its bootloaders are byte-identical to 580.178.04's, so they are not duplicated). A later
OGKM release whose Turing Booters equal a bundled set is admitted by content match (byte equality), not by copying the
same bytes under ucode/<release>/.

    python3 tools/extract_gsp_bindata.py --ogkm ~/open-gpu-kernel-modules [--release 580.196.07] [--check]
"""
from __future__ import annotations

import argparse
import pathlib
import re
import struct
import sys
import zlib

UCODE = pathlib.Path(__file__).resolve().parent.parent / "src/nvidia/src/gpu/ucode"
BOOTERS = {
    "booter_load_ga102.bin": "BooterLoadUcode_GA102",
    "booter_unload_ga102.bin": "BooterUnloadUcode_GA102",
    "booter_load_tu102.bin": "BooterLoadUcode_TU102",
    "booter_unload_tu102.bin": "BooterUnloadUcode_TU102",
    "booter_load_tu116.bin": "BooterLoadUcode_TU116",
    "booter_unload_tu116.bin": "BooterUnloadUcode_TU116",
}
# Turing Booter Load/Unload only: the profile gate keys on these four.
TURING_BOOTERS = tuple(name for name in BOOTERS if "_tu1" in name)
# a label's array: NvU8 bytes (580), or 8-byte aligned NvU64 words (615 on) whose stored length is the compressed
# size, or for an uncompressed label the data size
ENTRY = re.compile(
    r'// FUNCTION: \w+\("(\w+)"\)\n(?://.*\n)*?// COMPRESSION: (\w+)\n(?://.*\n)*?'
    r'// DATA SIZE \(bytes\): (\d+)\n// COMPRESSED SIZE \(bytes\): (\S+)\n(?://.*\n)*?'
    r'static BINDATA_CONST (NvU8|NV_DECLARE_ALIGNED\(NvU64, 8\)) \w+\[\] = \s*\{([^}]*)\}'
)


def labels(path):
    out = {}
    for m in ENTRY.finditer(path.read_text()):
        name, compressed, size, csize, kind, body = m.groups()
        if name in out:
            raise ValueError(f"{path}: duplicate bindata label {name}")
        if kind == "NvU8":
            raw = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})", body))
        else:
            raw = b"".join(struct.pack("<Q", int(x, 16)) for x in re.findall(r"0x([0-9a-fA-F]+)ULL", body))
            raw = raw[:int(csize if compressed == "YES" else size)]
        out[name] = zlib.decompress(raw, -15) if compressed == "YES" else raw
    if not out:
        raise ValueError(f"{path}: no bindata labels found")
    return out


def booter(path):
    b = labels(path)
    tail_labels = ("BINDATA_LABEL_PATCH_LOC", "BINDATA_LABEL_PATCH_SIG", "BINDATA_LABEL_PATCH_META",
                   "BINDATA_LABEL_NUM_SIGS", "BINDATA_LABEL_HEADER_PROD")
    required = ("BINDATA_LABEL_SIG_PROD", *tail_labels, "BINDATA_LABEL_IMAGE_PROD")
    missing = [label for label in required if label not in b]
    if missing:
        raise ValueError(f"{path}: missing booter labels: {', '.join(missing)}")
    sig = b["BINDATA_LABEL_SIG_PROD"]
    tail = [b[k] for k in tail_labels]
    offs, o = [], 0x18 + 0x24 + len(sig)
    for t in tail:
        offs.append(o)
        o += len(t)
    image = b["BINDATA_LABEL_IMAGE_PROD"]
    hs = struct.pack("<9I", 0x3c, len(sig), offs[0], offs[1], offs[2], len(tail[2]), offs[3], offs[4], len(tail[4]))
    size = o + len(image)
    hdr = struct.pack("<6I", 0x10DE, 1, (size + 0xFF) & ~0xFF, 0x18, o, len(image))
    return hdr + hs + sig + b"".join(tail) + image


# The Turing Booter sets the driver bundles (`BooterSet` in src/nvidia/src/profile.rs; driver_profile.py
# rust_tu_booters): root `ucode/` is 580.178.04's. A local `ucode/<ver>/` the driver does not compile in is not one.
BUNDLED_BOOTER_SETS = {"580.178.04": UCODE, "580.196.07": UCODE / "580.196.07"}


def bundled_turing_booter_sets():
    """Yield `(GspFwRelease dir name, {name: bytes})` for each bundled Turing Booter set."""
    for ver, d in BUNDLED_BOOTER_SETS.items():
        yield ver, {name: (d / name).read_bytes() for name in TURING_BOOTERS}


def ogkm_turing_booters(ogkm) -> dict:
    """TU102/TU116 Booter Load/Unload packed images from an open-gpu-kernel-modules checkout."""
    gen = pathlib.Path(ogkm) / "src/nvidia/generated"
    return {
        name: booter(gen / f"g_bindata_kgspGetBinArchive{BOOTERS[name]}.c")
        for name in TURING_BOOTERS
    }


def turing_booters_match(ogkm) -> str | None:
    """Bundled set (`GspFwRelease` dir) whose Turing Booters equal `ogkm`'s byte for byte, or None."""
    target = ogkm_turing_booters(ogkm)
    return next((ver for ver, files in bundled_turing_booter_sets() if files == target), None)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ogkm", required=True, type=pathlib.Path)
    ap.add_argument("--release", help="write the Booters into ucode/<release>/")
    ap.add_argument("--check", action="store_true")
    a = ap.parse_args()
    gen = a.ogkm / "src/nvidia/generated"
    images = {name: booter(gen / f"g_bindata_kgspGetBinArchive{src}.c") for name, src in BOOTERS.items()}
    out = UCODE / a.release if a.release else UCODE
    if not a.release:
        bl = labels(gen / "g_bindata_ksec2GetBinArchiveBlUcode_TU102.c")
        images["falcon_bl_tu102.bin"] = bl["BINDATA_LABEL_UCODE_IMAGE"]
        # GA100 Booters: 580.178.04 only
        for name, src in (("booter_load_ga100.bin", "BooterLoadUcode_GA100"),
                          ("booter_unload_ga100.bin", "BooterUnloadUcode_GA100")):
            images[name] = booter(gen / f"g_bindata_kgspGetBinArchive{src}.c")
        rm_boot = labels(gen / "g_bindata_kgspGetBinArchiveGspRmBoot_GA100.c")
        images["gsp_rm_boot_ga100.bin"] = rm_boot["BINDATA_LABEL_UCODE_IMAGE"]
    if not a.check:
        out.mkdir(exist_ok=True)
    bad = 0
    for name, data in images.items():
        path = out / name
        if a.check:
            same = path.exists() and path.read_bytes() == data
            print(("ok   " if same else "DIFF ") + name)
            bad += not same
        else:
            path.write_bytes(data)
            print(f"wrote {name} ({len(data)} bytes)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
