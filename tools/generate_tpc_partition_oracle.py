#!/usr/bin/env python3
"""Run the TPC partition mode code of 580.178.04 for a GV100 in Unicorn and record what it does.

`NV0080_CTRL_CMD_GR_SET_TPC_PARTITION_MODE` (0x00801108) goes `_nv022242rm` -> 0x00802003 `_nv022228rm` -> 0x00900101 on
the channel group -> `Graphics+0x1160`, which is `_nv031756rm` on a GV100 (`reports/native-gr-hal-selection.json`). That
function, the slots +0x1168, +0x1170 and +0x1178 (`_nv033681rm`, `_nv031764rm`, `_nv033684rm`) and the state lookups run
as original instructions. Fixtures stand in for the FIFO, the patch buffer writer `_nv033833rm`, and the heap.

No GPU is used and no stock module is loaded.
"""
from __future__ import annotations

import argparse
import itertools
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

from _gr_rm_oracle_elf import require, write_or_check_text  # noqa: E402

OUTPUT = ROOT / "src/nvidia/src/gpu/tpc_partition_vectors.txt"
FNV_BASIS, FNV_PRIME = 0xCBF29CE484222325, 0x100000001B3
STOP_FAILS, RESUME_FAILS, ALLOC_FAILS = 1001, 1002, 1003


def digest(words) -> int:
    value = FNV_BASIS
    for word in words:
        for byte in (word & 0xFFFFFFFF).to_bytes(4, "little"):
            value = ((value ^ byte) * FNV_PRIME) & 0xFFFFFFFFFFFFFFFF
    return value


def table_entries(kind: str, tpcs: int) -> list[tuple[int, int]]:
    """(enabled, SM id) for each TPC of a prepared table."""
    if kind == "full":
        return [(1, i) for i in range(tpcs)]
    if kind == "odd":
        return [(i & 1, (3 * i + 0x101) & 0xFFFF if i & 1 else 0) for i in range(tpcs)]
    return [(0, 0)] * tpcs


class Stock:
    def __init__(self):
        from rmapi_binary_emulator import Emulator

        self.emu = emu = Emulator()
        self.slots = {}
        zero = lambda _args: 0  # noqa: E731
        for name in ("_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv052701rm", "_nv031390rm"):
            emu.install(name, zero)
        emu.install("_nv052705rm", self._memset)
        emu.install("_nv052687rm", self._malloc)
        emu.install("_nv026836rm", lambda _args: self.fifo)
        emu.install("_nv030608rm", lambda _args: self.kernel_fifo)
        emu.install("_nv033792rm", self._context_of_group)
        emu.install("_nv043255rm", lambda args: self.records.get(args[1] & 0xFFFFFFFF, 0))
        emu.install("_nv013615rm", self._stop)
        emu.install("_nv033833rm", self._patch)
        # Indirect call targets that belong to other objects: one fixture address each.
        for number, handler in enumerate((self._resume, lambda _a: self.max_subcontexts,
                                          lambda _a: self.tpcs, self._find_share)):
            address = 0x4D000200 + 16 * number
            emu.install(address, handler)
            self.slots[number] = address

    def _memset(self, args):
        self.emu.write(args[0], bytes([args[1] & 0xFF]) * args[2])
        return args[0]

    def _malloc(self, args):
        return 0 if self.fail == ALLOC_FAILS else self.emu.allocate(args[0], 0xA5)

    def _context_of_group(self, args):
        require(args[0] == self.group, "another group was looked up")
        self.emu.wq(args[1], self.context)
        return 0

    def _stop(self, args):
        require(args[2] == self.group, "another group was stopped")
        self.ops += [1, 0, 0]
        return 0x65 if self.fail == STOP_FAILS else 0

    def _resume(self, args):
        require(args[2] == self.group, "another group was resumed")
        self.ops += [2, 0, 0]
        return 0x62 if self.fail == RESUME_FAILS else 0

    def _patch(self, args):
        require(args[1] == self.context and args[5] & 0xFF == 1, "unexpected patch target")
        self.patches += 1
        self.ops += [3, args[3], args[4]]
        return 0x1A if self.fail == self.patches else 0

    def _find_share(self, args):
        return self.shares.get(args[1] & 0xFFFFFFFF, 0)

    def prepare(self, case):
        emu = self.emu
        emu.reset()
        (self.current, self.pending, all_tpcs, loaded, legacy, self.tpcs, self.max_subcontexts, shares, self.fail) = case
        self.ops, self.patches, self.records, self.shares = [], 0, {}, {}
        resume, count, tpcs, find = (self.slots[i] for i in range(4))
        self.gpu, self.gr, self.context = (emu.allocate(n) for n in (0x5000, 0x2000, 0x400))
        self.fifo, self.kernel_fifo, self.group = (emu.allocate(n) for n in (0x1000, 0x1000, 0x400))
        emu.wq(self.fifo + 0x648, resume)
        emu.wb(self.kernel_fifo + 0x44D, 1)
        emu.wq(self.kernel_fifo + 0x180, count)
        emu.wq(self.gr + 0xC90, tpcs)
        for slot, name in ((0x1160, "_nv031756rm"), (0x1168, "_nv033681rm"),
                           (0x1170, "_nv031764rm"), (0x1178, "_nv033684rm")):
            emu.wq(self.gr + slot, emu.by_name[name])
        shared, heap = emu.allocate(0x200), emu.allocate(0x100)
        self.state = emu.allocate(0x200)
        emu.wq(self.context + 0x178, shared)
        emu.wq(shared + 0x98, self.state)
        emu.wd(self.state, loaded)
        emu.wd(self.state + 0x94, self.current)
        emu.wd(self.state + 0x98, self.pending)
        emu.wb(self.state + 0x9C, all_tpcs)
        emu.wb(self.group + 0x191, legacy)
        emu.wq(self.group + 0x148, heap)
        emu.wq(heap + 0x40, find)
        bitmap = 0
        for veid, dirty, kind in shares:
            bitmap |= 1 << veid
            record, node, share = emu.allocate(0x60), emu.allocate(0x100), emu.allocate(0x100)
            emu.wd(record, veid)
            emu.wb(record + 0x20, dirty)
            if kind != "none":
                table = emu.allocate(4 * max(self.tpcs, 1))
                for i, (on, smid) in enumerate(table_entries(kind, self.tpcs)):
                    emu.wd(table + 4 * i, on | smid << 16)
                emu.wq(record + 0x28, table)
            emu.wq(node + 0x80, share)
            emu.wq(share + 0xB0, self.group)
            emu.wd(share + 0xB8, veid)
            self.records[veid], self.shares[veid] = record, node
        emu.wq(self.state + 0xB0, bitmap)

    def result(self, status):
        emu = self.emu
        tables = []
        for veid, record in self.records.items():
            table = emu.q(record + 0x28)
            tables += [veid, emu.b(record + 0x20), int(table != 0)]
            for i in range(self.tpcs if table else 0):
                on, smid = emu.b(table + 4 * i), emu.d(table + 4 * i) >> 16
                # An SM id counts only while its TPC is on.
                tables += [on, smid if on else 0]
        return (status & 0xFFFFFFFF, emu.d(self.state + 0x94), emu.d(self.state + 0x98), emu.b(self.state + 0x9C),
                len(self.ops) // 3, digest(self.ops), digest(tables))

    def set_mode(self, case, mode, all_tpcs):
        self.prepare(case)
        return self.result(self.emu.call("_nv031756rm", self.gpu, self.gr, self.context, self.group, mode, 1,
                                         stack=(all_tpcs,)))

    def set_table(self, case, veid, entries):
        self.prepare(case)
        request = 0
        if entries is not None:
            request = self.emu.allocate(4 + 4 * 0x120)
            count, pairs = entries
            self.emu.wd(request, count)
            for i, (tpc, smid) in enumerate(pairs):
                self.emu.write(request + 2 + 4 * i, tpc.to_bytes(2, "little") + smid.to_bytes(2, "little"))
        share = self.emu.q(self.shares[veid] + 0x80)
        return self.result(self.emu.call("_nv033681rm", self.gpu, self.gr, self.context, share, request, 1))

    def check_route(self):
        """The two forwarders: what the MPS server's 32 bytes become."""
        emu = self.emu
        emu.reset()
        seen = []
        target = 0x4D000300
        hook = emu.install(target, lambda args: seen.append(args[:4]) or 0x1234)
        resource, table, params = emu.allocate(0x300), emu.allocate(0x400), emu.allocate(32)
        emu.wq(resource, table)
        emu.wq(table + 0x298, target)
        require(emu.call("_nv022242rm", resource, params) == 0x1234, "0x801108 changed the status")
        require(seen == [[resource, 0x802003, params, 32]], f"0x801108 forwards {seen}")
        emu.cpu.hook_del(hook)

        def control(args):
            seen.append((args[1], args[2], args[3], emu.d(args[4]), emu.b(args[4] + 4), args[5]))
            return 0x56

        seen.clear()
        hook = emu.install(target, control)
        api, call, client_ref, client = (emu.allocate(0x200) for _ in range(4))
        emu.wq(api + 0x38, target)
        emu.wq(resource + 0x110, call)
        emu.wq(call + 0x48, client_ref)
        emu.wq(client_ref, client)
        emu.wd(client + 0x48, 0xC1D00001)
        for offset, value in ((0, 0xA06C0001), (4, 2), (8, 1)):
            emu.wd(params + offset, value)
        interface = emu.install("_nv054239rm", lambda _args: api)
        require(emu.call("_nv022228rm", resource, params) & 0xFFFFFFFF == 0x56, "0x802003 changed the status")
        require(seen == [(0xC1D00001, 0xA06C0001, 0x900101, 2, 1, 8)], f"0x802003 sends {seen}")
        emu.cpu.hook_del(hook)
        emu.cpu.hook_del(interface)


def mode_cases():
    three = ((0, 0, "none"), (5, 1, "odd"), (63, 0, "full"))
    for current, pending, loaded, mode, all_tpcs in itertools.product((0, 1, 2), (0, 1, 2), (0, 1), (0, 1, 2, 3), (0, 1)):
        yield (current, pending, 0, loaded, 0, 40, 64, three, 0), mode, all_tpcs
    for current, mode, all_tpcs in itertools.product((0, 1, 2), (0, 1, 2), (0, 1)):
        yield (current, current, 0, 1, 1, 40, 64, three, 0), mode, all_tpcs
        for fail in (1, 2, 3, 4, 7, 9, STOP_FAILS, RESUME_FAILS, ALLOC_FAILS):
            yield (current, current, 0, 1, 0, 40, 4, three, fail), mode, all_tpcs
        for tpcs in (0, 1, 4, 31, 32, 33, 42):
            yield (current, current, 1, 1, 0, tpcs, 2, three, 0), mode, all_tpcs
    for mode in (1, 2):
        yield (0, 0, 1, 1, 0, 42, 0, (), 0), mode, 1
        yield (0, 0, 1, 1, 0, 42, 0, (), 0), mode, 0


def table_cases():
    lists = (None, (0, ()), (2, ((3, 0), (39, 0))), (3, ((0, 7), (3, 0x1FF), (3, 9))), (2, ((1, 4), (40, 0))),
             (41, ()), (0x100, ()), (0x101, ()))
    for current, pending, loaded, entries, kind, dirty in itertools.product(
            (0, 1, 2), (0, 1, 2), (0, 1), lists, ("none", "odd"), (0, 1)):
        if dirty and kind == "none":
            continue  # Stock marks a subcontext only after it has a table.
        yield (current, pending, 0, loaded, 0, 40, 64, ((5, dirty, kind),), 0), 5, entries
    one = ((5, 0, "none"),)
    for all_tpcs, legacy, tpcs in ((1, 0, 40), (1, 1, 40), (0, 1, 40), (0, 0, 0), (0, 1, 0)):
        yield (2, 2, all_tpcs, 1, legacy, tpcs, 64, one, 0), 5, lists[2]
    for current, fail in itertools.product((1, 2), (1, 2, 3, STOP_FAILS, RESUME_FAILS, ALLOC_FAILS)):
        yield (current, 1, 0, 1, 0, 40, 64, one, fail), 5, lists[2]


def render(stock: Stock) -> str:
    def line(op, case, argument, result):
        *fields, shares, fail = case
        shares = ",".join(f"{v}:{d}:{k}" for v, d, k in shares) or "-"
        status, current, pending, all_tpcs, count, ops, tables = result
        return (f"{op} {' '.join(map(str, fields))} {shares} {fail} {argument} = "
                f"{status:#x} {current} {pending} {all_tpcs} {count} {ops:016x} {tables:016x}")

    lines = [
        "# Generated by tools/generate_tpc_partition_oracle.py from NVIDIA 580.178.04 instructions (GV100). Do not edit.",
        "# op current pending all loaded legacy tpcs max_subcontexts shares(veid:dirty:table) fail argument =",
        "#    status current pending all operations fnv64(operations) fnv64(tables)",
    ]
    for case, mode, all_tpcs in mode_cases():
        lines.append(line("mode", case, f"{mode}:{all_tpcs}", stock.set_mode(case, mode, all_tpcs)))
    for case, veid, entries in table_cases():
        if entries is None:
            argument = "-"
        else:
            argument = f"{entries[0]}" + "".join(f",{tpc}:{smid}" for tpc, smid in entries[1])
        lines.append(line("table", case, argument, stock.set_table(case, veid, entries)))
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="compare with the recorded vectors, write nothing")
    parser.add_argument("--rm-object", help="path of the 580.178.04 nv-kernel.o_binary")
    options = parser.parse_args(argv)
    if options.rm_object:
        os.environ["NV_RS_RM_OBJECT"] = str(Path(options.rm_object).resolve())
    stock = Stock()
    stock.check_route()
    write_or_check_text(OUTPUT, render(stock), options.check, "TPC partition vectors")
    return 0


if __name__ == "__main__":
    sys.exit(main())
