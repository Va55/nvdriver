#!/usr/bin/env python3
"""Capture the stock PERF clock notice with a synthetic rank and clock query."""
import argparse
from struct import pack

from _binary_path import resolve_580_binary
from _falcon_acr_oracle_elf import GPU, ROOT, TEXT, OracleUnicornHarness, load_relocated_rm_object
from _gpu_pmu_oracle_check import require, write_or_check_text

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
args = parser.parse_args()
loaded = load_relocated_rm_object(resolve_580_binary())
require(loaded["defined"]["_nv015019rm"] == 0x867270)
requests = []

def leaf(h, uc, name):
    at = uc.reg_read(h.x86.UC_X86_REG_RDX)
    if name == "_nv050315rm":
        uc.mem_write(at + 0x248, pack("<I", 1))
        for slot in range(10):
            uc.mem_write(at + 8 + 12 * slot, pack("<I", 600_000 + slot * 15_000))
    elif name == "_nv052461rm":
        require(uc.reg_read(h.x86.UC_X86_REG_RCX) == 212)
        requests.append(bytes(uc.mem_read(at, 212)))
    else:
        return False
    h.ret()
    return True

h = OracleUnicornHarness(loaded, custom_handler=leaf, step_limit=50_000)
h.hooks.update({TEXT + loaded["defined"][name]: name for name in ("_nv050315rm", "_nv052461rm")})
for off, ptr in ((0x2120, 0x4000), (0x2058, 0x5000), (0x64b8, 0x7000)):
    h.uc.mem_write(GPU + off, pack("<Q", GPU + ptr))
h.uc.mem_write(GPU + 0x471a, b"\x01")
h.uc.mem_write(GPU + 0x7170, b"\x0a")
h.call("_nv015019rm", [GPU])
require(len(requests) == 1 and requests[0][:3] == b"\x03\x13\x0a")
write_or_check_text(ROOT / "src/nvidia/src/gpu/pmu_clock_notice.hex", requests[0].hex() + "\n", check=args.check)
print("Verified 212-byte stock clock notice.")
