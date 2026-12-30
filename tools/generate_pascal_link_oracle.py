#!/usr/bin/env python3
"""Run the PCIe link-speed change of 580.178.04 for Pascal in Unicorn and record its register writes.

For each Pascal chip the original binders `_nv005948rm` and `_nv005949rm` fill the OBJBIF slots, with the chip index
of `_nv006052rm`. The function in slot +470 (`_nv017105rm`) then runs against a small model of the link: a link-change directive in
`0x8c040` stays busy for some reads, then the speed in `0x88088` changes or not. The slots +528, +530, +4a0 and +4a8 run
as original code too. Fixtures stand in for the register access functions, the timer, and the ASPM policy lookups.

No GPU is used and no stock module is loaded.
"""
from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

from _gr_rm_oracle_elf import require, write_or_check_text  # noqa: E402

OUTPUT = ROOT / "src/nvidia/src/gpu/pcie_bif_link_vectors.txt"
# Architecture 0x13: GP100, GP102, GP104, GP106, GP107, GP108.
IMPLEMENTATIONS = (0, 2, 4, 6, 7, 8)
RM_INDEX = 2  # RmHalspecOwner of a bare-metal or passthrough CPU-RM.
SLOTS = {0x470: "_nv017105rm", 0x528: "_nv017318rm", 0x530: "_nv017323rm", 0x4A0: "_nv017290rm", 0x4A8: "_nv017297rm"}
LINK, CONFIG, HOLD, POWER = 0x88088, 0x8C040, 0x8B8C0, 0x88150
FIXTURE = 0x4D000200


class Stock:
    def __init__(self):
        from rmapi_binary_emulator import Emulator

        self.emu = emu = Emulator()
        for name in ("_nv047869rm", "_nv046745rm", "_nv017424rm", "_nv017430rm", "_nv059509rm", "_nv059505rm"):
            emu.install(name, lambda _args: 0)
        emu.install("_nv053907rm", lambda args: self.read(args[3] & 0xFFFFFFFF))
        emu.install("_nv049698rm", lambda args: self.read(args[1] & 0xFFFFFFFF))
        emu.install("_nv053912rm", lambda args: self.write(args[3] & 0xFFFFFFFF, args[4] & 0xFFFFFFFF))
        emu.install(FIXTURE, self.read_config)
        emu.install(FIXTURE + 16, lambda _args: 0)

    def read_config(self, args):
        self.emu.wd(args[2], self.read(0x88000 + (args[1] & 0xFFFFFFFF)))
        return 0

    def read(self, register):
        if register == CONFIG and self.busy:
            self.busy -= 1
            if not self.busy:
                self.regs[CONFIG] &= ~0x1F
                self.attempts += 1
                if self.attempts >= self.succeeds_at:
                    speed = {0: 3, 1: 2, 2: 1}[self.regs[CONFIG] >> 18 & 3]
                    self.regs[LINK] = self.regs[LINK] & ~0xF0000 | min(speed, self.cap) << 16
        return self.regs[register]

    def write(self, register, value):
        require(register in self.regs, f"write to {register:#x}")
        if register == CONFIG:
            self.writes.append(value)
            if self.lost:
                self.lost -= 1
                return 0
            if value & 0x1F:
                self.busy = 2
        self.regs[register] = value
        return 0

    def bind(self, implementation):
        emu = self.emu
        emu.reset()
        self.gpu, self.bif = emu.allocate(0x8000), emu.allocate(0x4000)
        chip, rm = emu.allocate(0x40), emu.allocate(0x40)
        emu.call("_nv006052rm", chip + 0x10, 0x13, implementation, 0)
        emu.wd(rm + 0x10, RM_INDEX)
        for binder in ("_nv005948rm", "_nv005949rm"):
            emu.call(binder, self.bif, chip, rm)
        for slot, name in SLOTS.items():
            require(emu.q(self.bif + slot) == emu.by_name[name], f"GP10{implementation} +{slot:x} is not {name}")
        # Stock's ASPM policy follows the saved bits: the platform allows both states.
        pointer = emu.by_name["_nv017297rm"] + 0x70
        require(emu.read(pointer, 3) == b"\x48\x8b\x05", "the policy pointer load has moved")
        pointer += 7 + int.from_bytes(emu.read(pointer + 3, 4), "little", signed=True)
        system, chipset = emu.allocate(0x400), emu.allocate(0x100)
        emu.wq(pointer, system)
        emu.wq(system + 0x208, chipset)
        emu.wb(chipset + 0x55, 1)
        emu.wq(self.bif + 0x728, FIXTURE + 16)
        emu.wq(self.gpu + 0x210, FIXTURE)
        for flag in (0x954, 0x955):
            emu.wb(self.bif + flag, 1)

    def change(self, case):
        lanes, before, target, self.cap, self.succeeds_at, self.lost, config, hold, power = case
        self.regs = {LINK: 0x10000000 | lanes << 20 | before << 16, CONFIG: config, HOLD: hold, POWER: power}
        self.writes, self.busy, self.attempts = [], 0, 0
        status = self.emu.call(self.emu.q(self.bif + 0x470), self.gpu, self.bif, target) & 0xFFFFFFFF
        speed = self.regs[LINK] >> 16 & 15
        require(status == (0 if speed == target else 0xFFFF), f"{case}: status {status:#x} at speed {speed}")
        require((self.regs[HOLD], self.regs[POWER]) == (hold, power), f"{case}: a control was not restored")
        return status, speed, self.writes


def cases():
    for lanes in (1, 2, 4, 8, 16):
        for before, target in ((1, 2), (1, 3), (2, 3), (3, 2), (3, 1), (2, 1)):
            yield lanes, before, target, 3, 1, 0, 0x00080000, 0, 0
            yield lanes, before, target, 3, 3, 2, 0xF37BFFE0, 0x80000001, 0x180
    for succeeds_at in (2, 11, 12):
        yield 16, 1, 3, 3, succeeds_at, 0, 0x00780040, 4, 0x80
    yield 8, 1, 3, 2, 1, 0, 0x00080000, 0, 0x100


def render(stock: Stock) -> str:
    recorded = []
    for implementation in IMPLEMENTATIONS:
        stock.bind(implementation)
        recorded.append([(case, stock.change(case)) for case in cases()])
    require(all(chip == recorded[0] for chip in recorded), "the Pascal chips differ")
    lines = [
        "# Generated by tools/generate_pascal_link_oracle.py from NVIDIA 580.178.04 instructions. Do not edit.",
        "# The same for GP100, GP102, GP104, GP106, GP107 and GP108.",
        "# lanes before target cap succeeds_at lost_writes 8c040 8b8c0 88150 = status speed writes_to_8c040",
    ]
    for case, (status, speed, writes) in recorded[0]:
        given = " ".join(map(str, case[:6])) + "".join(f" {value:08x}" for value in case[6:])
        lines.append(f"{given} = {status:x} {speed} {','.join(f'{value:08x}' for value in writes)}")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="compare with the recorded vectors, write nothing")
    parser.add_argument("--rm-object", help="path of the 580.178.04 nv-kernel.o_binary")
    options = parser.parse_args(argv)
    if options.rm_object:
        os.environ["NV_KERNEL_O_BINARY"] = str(Path(options.rm_object).resolve())
    write_or_check_text(OUTPUT, render(Stock()), options.check, "Pascal link vectors")
    return 0


if __name__ == "__main__":
    sys.exit(main())
