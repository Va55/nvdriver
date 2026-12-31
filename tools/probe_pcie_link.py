#!/usr/bin/env python3
"""Compare R580 BUS_GET_INFO_V2 with read-only PCIe endpoint config samples.

Run after validation and the health checks in AGENTS.md on a dedicated guest
with a single Quadro RTX 6000 or RTX 4090 at 0000:01:00.0. Requires pciutils
and probe_fb_stats.py. Use a separate foreground timeout for each capture.

    timeout -k 5 30 python3 tools/probe_pcie_link.py --capture tu102 > reference.json

Stop on failure or timeout. A timeout cannot recover a task stuck in state D.
Repeat under the other driver on the same card after a successful capture.
Each phase brackets each RM request with two setpci reads. A changed bracket
is inconclusive. Compare stable samples at the same current link speed before
attributing a change in L0s exit latency to the driver. Exit 0 means a complete
capture, including any mismatches. No link retraining or settings changes.
"""
import argparse
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
import time

import probe_fb_stats as rm


BDF = "0000:01:00.0"
DEVICES = {"tu102": "0x1e30", "ad102": "0x2684"}
VERSION = b"580.178.04"
SETPCI = ("/usr/bin/setpci", "-s", BDF, "CAP_EXP+0c.L", "CAP_EXP+10.L")
# First list from cuda_nvdec_nvenc_nvlink_parity.c. The second exercises
# the link aliases, DMA flags and GART size resolved by cpu_rm_info.rs.
MIXED = (0, 2, 3, 6, 7, 11, 15, 16, 44, 45)
HOST = (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 22, 23, 50)


def read_endpoint():
    result = subprocess.run(SETPCI, capture_output=True, timeout=2, check=True)
    if result.stderr or not re.fullmatch(rb"(?:[0-9a-fA-F]{8}\n){2}", result.stdout):
        raise RuntimeError("invalid setpci output")
    caps, status = (int(line, 16) for line in result.stdout.splitlines())
    if not 1 <= caps & 15 <= 4 or not 1 <= (status >> 16) & 15 <= caps & 15:
        raise RuntimeError("invalid endpoint link speed")
    return {"lnkcap": hex(caps), "lnkctl_sta": hex(status),
            "l0s_exit_code": (caps >> 12) & 7, "gen": (status >> 16) & 15}


def sample(ctl, client, sub, indices):
    request = bytearray(420)
    struct.pack_into("<I", request, 0, len(indices))
    for pos, index in enumerate(indices):
        struct.pack_into("<I", request, 4 + pos * 8, index)
    before = read_endpoint()
    status, reply = rm.control(ctl, client, sub, 0x20801823, 420, bytes(request))
    if status or len(reply) != 420 or reply[:4] != request[:4]:
        raise RuntimeError(f"invalid BUS_GET_INFO_V2 reply, status {status:#x}")
    end = 4 + 8 * len(indices)
    pairs = list(struct.iter_unpack("<II", reply[4:end]))
    if tuple(k for k, _ in pairs) != indices or any(reply[end:]):
        raise RuntimeError("changed BUS_GET_INFO_V2 indices or unused bytes")
    after = read_endpoint()
    values = dict(pairs)
    row = {"before": before, "after": after, "status": status}
    if indices == MIXED:
        # Do not publish the guest's PCI address.
        row["location_matches"] = (values.pop(44), values.pop(15), values.pop(16)) == (0, 1, 0)
    row["values"] = {hex(k): hex(v) for k, v in values.items()}
    if before != after:
        row["comparison"] = "unstable"
    else:
        # Only compare endpoint aliases. Root port and downstream words differ.
        matches = all(hex(values[k]) == before["lnkcap"] for k in (3, 5, 22) if k in values)
        matches &= all(hex(values[k]) == before["lnkctl_sta"] for k in (7, 9, 23) if k in values)
        # PCIE_GEN_INFO encodes Gen1 as zero. RM can clamp the current
        # generation to the configured speed, so report it separately.
        if 45 in values:
            row["rm_gen"] = ((values[45] >> 16) & 15) + 1
            row["generation_matches"] = row["rm_gen"] == before["gen"]
            matches &= row["generation_matches"]
        row["comparison"] = "match" if matches else "mismatch"
    return row


def link_queries(ctl, client, sub, out):
    for phase in ("immediate", "settled"):
        if phase == "settled":
            time.sleep(3)
        out[phase] = [sample(ctl, client, sub, indices) for indices in (MIXED, HOST)]
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument("--capture", required=True, choices=DEVICES, help="open the sole matching GPU")
    args = parser.parse_args(argv)
    out = {}
    try:
        slot = Path("/sys/bus/pci/devices") / BDF
        if ((slot / "vendor").read_text().strip(), (slot / "device").read_text().strip()) != (
            "0x10de", DEVICES[args.capture]
        ):
            raise RuntimeError("unexpected PCI device")
        if rm.run_subdevice_probe(None, out, link_queries, required_version=VERSION, required_bdf=BDF):
            raise RuntimeError("RM setup failed")
    except (OSError, RuntimeError, struct.error, subprocess.SubprocessError) as error:
        print(f"probe_pcie_link: {error}", file=sys.stderr)
        return 1
    print(json.dumps({k: out[k] for k in ("rm_api_version", "immediate", "settled")}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
