#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 PF nonstall interrupt services.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv037625rm` (`Intr+0x118`, `pending`): NULL out-ptr (`0x1f`), rail-gated
    (`0x11`), `PMC_INTR_NONSTALL` (`0x104`) read, `reporting_enabled` check
    (`[gpu+0x911]`), route-table iteration via `_nv060220rm`/`_nv060218rm`/
    `_nv060226rm`/`_nv060225rm`, and `_nv017897rm` engine-mask population.
  - `_nv037734rm` (`Intr+0x120`, `service`): device-state guards (`[gpu+0x911]`,
    `+0x915`, `+0x917`, `+0x918`, `+0x926`), fresh `0x104` read, route-table
    iteration calling `_nv037736rm`, aggregating `0xffff` on any leaf error while
    continuing to service remaining routes.
  - `_nv037736rm` (`dispatch`): `IntrService*` lookup at `intr + idx*0x18 + 0x458`,
    NULL-entry error (`0xffff`), `vtable[0x30]` call, error propagation (`0xffff`),
    and deferred notification trigger (`_nv026827rm(gpu, 0x32)`).
  - `_nv028247rm` (FIFO nonstall, engine 4): `PFIFO_INTR_0` (`0x2100`) read,
    bit-30 runlist-event gate (`[gpu+0x93b] == 0` on GP104), and bit-31
    (`0x80000000`) ack + `_nv026827rm(gpu, 0x32)`.
  - `_nv040918rm` (SW engine nonstall, engine 46): returns `0` with no MMIO.
  - `_nv033323rm` (GR0 nonstall, engine 84): `PGRAPH_NONSTALL_INTR` (`0x400120`)
    read via `[gr+0x17a8]->vtable[0x28]`, ack `0x2` via `vtable[0x40]` when bit 1
    is set or when readback is `0xffffffff` (after diagnostic/assert `0xa6d`).
    Note: Rust `gp104_nonstall.rs` diverges by failing closed with
    `INVALID_STATE` on `0xffffffff`/`0xbadf5xxx` without acking.
  - `_nv039825rm` (CE0..CE3 nonstall, engines 15..=18): reads `0x104410 + 0x80*i`
    and `0x10440c + 0x80*i`; acks `0x2` if `status & enable & 2 != 0` (no
    PRI-fault/bus-loss guard); else reads `0x104` and logs diagnostic `0x721100`.
  - `_nv028543rm` / `_nv028663rm` (Falcon IRQ helpers across GP104 NVENC0/1,
    SEC2, NVDEC0 bases): `IRQSTAT & IRQMASK` and `IRQSTAT & IRQMASK & IRQDEST`.

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`,
`_nv046747rm`), `_nv052705rm` (zero-fill), `_nv053907rm`/`_nv053912rm` (BAR0
read/write), `_nv026827rm` (event notify), `_nv031391rm` (FIFO guard),
`_nv037572rm` (route table getter), `_nv060474rm`/`_nv060506rm` (alternate
GSP/PMU paths), `gr->vtable[0x28/0x40]`, `fifo[0x278]`, and `IntrService` leaves.
No hardware is touched.
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, STOP, StockOracle  # noqa: E402

PMC_INTR_NONSTALL = 0x104
PFIFO_INTR_0 = 0x2100
PFIFO_RUNLIST_EVENT_BIT = 1 << 31
PFIFO_BIT30 = 1 << 30
PGRAPH_NONSTALL_INTR = 0x400120
CE_INTR_STATUS_BASE = 0x104410
CE_INTR_ENABLE_BASE = 0x10440C
CE_INTR_STRIDE = 0x80
NONSTALL_BIT = 0x2

FALCON_IRQSTAT, FALCON_IRQMASK, FALCON_IRQDEST = 0x08, 0x18, 0x1C
FALCON_IRQ_SWGEN0, FALCON_IRQ_SWGEN1 = 1 << 6, 1 << 7
FALCON_BASES = (
    ("NVENC0", 0x1C8000),
    ("NVENC1", 0x1CC000),
    ("SEC2", 0x87000),
    ("NVDEC0", 0x84000),
)

ENG_FIFO, ENG_CE0, ENG_NVENC0, ENG_NVENC1 = 4, 15, 38, 39
ENG_SW, ENG_SEC2, ENG_NVDEC0, ENG_GR0 = 46, 47, 65, 84

STATUS_OK = 0x00
STATUS_NOT_SUPPORTED = 0x0F
STATUS_NOT_READY = 0x10
STATUS_RAIL_GATED = 0x11  # Observed _nv037625rm return when [gpu+0x69e4] != 0 (not rmapi INVALID_STATE 0x40)
STATUS_INVALID_ARGUMENT = 0x1F
STATUS_INVALID_DATA = 0x56
STATUS_ERR_GENERIC = 0xFFFF

GPU, INTR, TABLE, ENGINES = DATA, DATA + 0x7000, DATA + 0x9000, DATA + 0xA000
FIFO, GR, GR_REG, GR_VTBL = DATA + 0xB000, DATA + 0xB800, DATA + 0xD200, DATA + 0xD400
CE, FLCN, SVC_OBJ, SVC_VTBL, ROUTE_VEC = (
    DATA + 0xD800, DATA + 0xDC00, DATA + 0xE400, DATA + 0xE500, DATA + 0xE600,
)
THREAD = DATA + 0xF000
GR_READ32, GR_WRITE32, FIFO_BIT30_CB, SVC_LEAF = (
    STOP + 0x200, STOP + 0x300, STOP + 0x400, STOP + 0x500,
)

# Vector layout matches _nv060220rm/_nv060218rm/_nv060226rm/_nv060225rm:
# header <QQIII { u64 data; u64 _pad0; u32 elem_size; u32 _pad1; u32 count; }
ROUTE_STRIDE = 16
GP104_ROUTES = (
    (ENG_GR0, 1 << 12),
    (ENG_CE0 + 0, 1 << 16),
    (ENG_CE0 + 1, 1 << 17),
    (ENG_CE0 + 2, 1 << 18),
    (ENG_CE0 + 3, 1 << 19),
    (ENG_NVENC0, 1 << 20),
    (ENG_NVENC1, 1 << 21),
    (ENG_SEC2, 1 << 22),
    (ENG_NVDEC0, 1 << 23),
)

ROOTS = (
    "_nv037625rm", "_nv037734rm", "_nv037736rm", "_nv028247rm",
    "_nv040918rm", "_nv033323rm", "_nv039825rm", "_nv028543rm", "_nv028663rm",
)
HOOKED = (
    "_nv047869rm", "_nv046745rm", "_nv046747rm", "_nv052705rm",
    "_nv053907rm", "_nv053912rm", "_nv026827rm", "_nv031391rm",
    "_nv037572rm", "_nv060474rm", "_nv060506rm",
)


class OracleHarness(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        super().__init__(
            binary_path,
            ROOTS,
            HOOKED,
            (
                (GR_READ32, "GR_READ32"), (GR_WRITE32, "GR_WRITE32"),
                (FIFO_BIT30_CB, "FIFO_BIT30_CB"), (SVC_LEAF, "SVC_LEAF"),
            ),
        )

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [],
            "diagnostics": [], "events": [], "calls": [],
            "leaf_calls": [], "leaf_returns": {}, "fifo_guard_ret": 0,
        }
        self.cpu.mem_write(DATA, bytes(0x10000))
        # Default armed PF device flags matching gp104_nonstall::ARMED_PF.
        self.cpu.mem_write(GPU + 0x911, b"\x01")  # reporting_enabled
        self.cpu.mem_write(GPU + 0x915, b"\x01")  # connected
        self.cpu.mem_write(GPU + 0x917, b"\x00")  # access_blocked
        self.cpu.mem_write(GPU + 0x918, b"\x00\x00")  # lost (u16)
        self.cpu.mem_write(GPU + 0x926, b"\x00")  # disabled
        self.cpu.mem_write(GPU + 0x93B, b"\x00")  # GP104 has no per-runlist notify
        self.d(GPU + 0x69E4, 0)  # not rail-gated
        self.q(FIFO + 0x278, FIFO_BIT30_CB)
        self.q(GR + 0x17A8, GR_REG)
        self.q(GR_REG, GR_VTBL)
        self.q(GR_VTBL + 0x28, GR_READ32)
        self.q(GR_VTBL + 0x40, GR_WRITE32)
        self.q(SVC_OBJ, SVC_VTBL)
        self.q(SVC_VTBL + 0x30, SVC_LEAF)
        self.cpu.mem_write(FLCN + 0x581, b"\x01")
        self.set_routes(GP104_ROUTES)

    def set_routes(self, routes: tuple[tuple[int, int], ...]) -> None:
        buf = bytearray()
        for eng_idx, pmc_mask in routes:
            buf.extend(struct.pack("<HxxIII", eng_idx, pmc_mask, 0, 0))
            slot = INTR + eng_idx * 0x18
            self.q(slot + 0x458, SVC_OBJ)
            self.cpu.mem_write(slot + 0x460, b"\x00")
        self.cpu.mem_write(TABLE, bytes(buf))
        self.cpu.mem_write(
            ROUTE_VEC,
            struct.pack("<QQIII", TABLE, 0, ROUTE_STRIDE, 0, len(routes)),
        )

    def engine_bits(self) -> int:
        words = struct.unpack("<QQQ", self.cpu.mem_read(ENGINES, 24))
        return words[0] | (words[1] << 64) | (words[2] << 128)

    def _write_bar0(self, offset: int, value: int) -> None:
        offset &= 0xFFFFFFFF
        value &= 0xFFFFFFFF
        self.state["bar0_writes"].append((offset, value))
        self.state["bar0"][offset] = value

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF, args[2] & 0xFFFFFFFF, args[3] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv046747rm":
                self.state["diagnostics"].append(("assert_status", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv052705rm":
                emu.mem_write(args[0], bytes([args[1] & 0xFF]) * (args[2] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "_nv053912rm":
                self._write_bar0(args[3], args[4])
            elif name == "_nv026827rm":
                self.state["events"].append(args[1] & 0xFFFFFFFF)
            elif name == "_nv031391rm":
                self.state["calls"].append("_nv031391rm")
                ret = self.state["fifo_guard_ret"]
            elif name == "_nv037572rm":
                self.q(args[2], ROUTE_VEC)
            elif name in ("_nv060474rm", "_nv060506rm"):
                self.state["calls"].append(name)
            elif name == "GR_READ32":
                ret = self._read_bar0(args[1])
            elif name == "GR_WRITE32":
                self._write_bar0(args[1], args[2])
            elif name == "FIFO_BIT30_CB":
                self.state["calls"].append("FIFO_BIT30_CB")
            elif name == "SVC_LEAF":
                eng_idx = struct.unpack("<H", emu.mem_read(args[2] + 8, 2))[0]
                self.state["leaf_calls"].append(eng_idx)
                ret = self.state["leaf_returns"].get(eng_idx, 0)
            else:
                raise RuntimeError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise RuntimeError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv037625rm (pending): input/state guards and PMC_INTR_NONSTALL matching
    h.reset_state()
    rc = h.call("_nv037625rm", GPU, INTR, 0, THREAD)
    check("pending_null_out", rc == STATUS_INVALID_ARGUMENT and not h.state["bar0_reads"], f"rc={rc:#x}")

    h.reset_state()
    h.d(GPU + 0x69E4, 3)
    rc = h.call("_nv037625rm", GPU, INTR, ENGINES, THREAD)
    check("pending_rail_gated", rc == STATUS_RAIL_GATED and h.engine_bits() == 0 and not h.state["bar0_reads"], f"rc={rc:#x}")

    h.reset_state()
    h.cpu.mem_write(GPU + 0x911, b"\x00")
    h.state["bar0"][PMC_INTR_NONSTALL] = 1 << 12
    rc = h.call("_nv037625rm", GPU, INTR, ENGINES, THREAD)
    check("pending_reporting_disabled", rc == STATUS_INVALID_DATA and h.engine_bits() == 0 and h.state["bar0_reads"] == [PMC_INTR_NONSTALL], f"rc={rc:#x}")

    all_gp104_mask = sum(mask for _, mask in GP104_ROUTES)
    all_gp104_engines = sum(1 << idx for idx, _ in GP104_ROUTES)
    for label, pmc1, expected_bits in (
        ("idle", 0, 0),
        ("gr0_only", 1 << 12, 1 << ENG_GR0),
        ("ce0_only", 1 << 16, 1 << ENG_CE0),
        ("all_gp104", all_gp104_mask, all_gp104_engines),
        # Stock _nv037625rm does not filter 0xffffffff bus-loss before bit matching.
        ("raw_bus_loss", 0xFFFFFFFF, all_gp104_engines),
    ):
        h.reset_state()
        h.state["bar0"][PMC_INTR_NONSTALL] = pmc1
        rc = h.call("_nv037625rm", GPU, INTR, ENGINES, THREAD)
        check(
            f"pending_{label}",
            rc == STATUS_OK and h.engine_bits() == expected_bits and h.state["bar0_reads"] == [PMC_INTR_NONSTALL],
            f"rc={rc:#x} bits={h.engine_bits():#x} expected={expected_bits:#x}",
        )

    # 2. _nv037734rm (service): state guards, multi-engine dispatch, partial failure
    for label, offset, data, expected_rc in (
        ("reporting_disabled", 0x911, b"\x00", STATUS_OK),
        ("disconnected", 0x915, b"\x00", STATUS_NOT_SUPPORTED),
        ("lost", 0x918, b"\x01", STATUS_NOT_SUPPORTED),
        ("blocked", 0x917, b"\x01", STATUS_NOT_READY),
        ("disabled", 0x926, b"\x01", STATUS_NOT_READY),
    ):
        h.reset_state()
        h.cpu.mem_write(GPU + offset, data)
        h.state["bar0"][PMC_INTR_NONSTALL] = all_gp104_mask
        rc = h.call("_nv037734rm", GPU, INTR, ENGINES, THREAD)
        check(f"service_guard_{label}", rc == expected_rc and not h.state["leaf_calls"] and not h.state["bar0_reads"], f"rc={rc:#x}")

    h.reset_state()
    h.state["bar0"][PMC_INTR_NONSTALL] = (1 << 12) | (1 << 16) | (1 << 23)
    rc = h.call("_nv037734rm", GPU, INTR, ENGINES, THREAD)
    check(
        "service_multi_engine",
        rc == STATUS_OK and h.state["leaf_calls"] == [ENG_GR0, ENG_CE0, ENG_NVDEC0]
        and h.engine_bits() == ((1 << ENG_GR0) | (1 << ENG_CE0) | (1 << ENG_NVDEC0)),
        f"rc={rc:#x} calls={h.state['leaf_calls']}",
    )

    h.reset_state()
    h.state["bar0"][PMC_INTR_NONSTALL] = (1 << 12) | (1 << 16) | (1 << 23)
    h.state["leaf_returns"][ENG_CE0] = 0x40
    rc = h.call("_nv037734rm", GPU, INTR, ENGINES, THREAD)
    check(
        "service_partial_leaf_failure",
        rc == STATUS_ERR_GENERIC and h.state["leaf_calls"] == [ENG_GR0, ENG_CE0, ENG_NVDEC0],
        f"rc={rc:#x} calls={h.state['leaf_calls']}",
    )

    # 3. _nv037736rm (dispatch): NULL IntrService, error propagation, notify gate
    h.reset_state()
    h.q(INTR + ENG_GR0 * 0x18 + 0x458, 0)
    rc = h.call("_nv037736rm", GPU, INTR, ENG_GR0, THREAD)
    check("dispatch_null_service", rc == STATUS_ERR_GENERIC and ("assert", 0x4BF) in h.state["diagnostics"], f"rc={rc:#x}")

    h.reset_state()
    h.state["leaf_returns"][ENG_GR0] = 0x1F
    rc = h.call("_nv037736rm", GPU, INTR, ENG_GR0, THREAD)
    check("dispatch_leaf_error", rc == STATUS_ERR_GENERIC and ("assert", 0x4C9) in h.state["diagnostics"], f"rc={rc:#x}")

    for notify_global, notify_suppress, expect_event in ((0, 0, False), (1, 0, True), (1, 1, False)):
        h.reset_state()
        h.cpu.mem_write(INTR + 0x1568, bytes([notify_global]))
        h.cpu.mem_write(INTR + ENG_GR0 * 0x18 + 0x460, bytes([notify_suppress]))
        rc = h.call("_nv037736rm", GPU, INTR, ENG_GR0, THREAD)
        check(
            f"dispatch_notify_g{notify_global}_s{notify_suppress}",
            rc == STATUS_OK and h.state["events"] == ([0x32] if expect_event else []),
            f"rc={rc:#x} events={h.state['events']}",
        )

    # 4. _nv028247rm (FIFO nonstall, engine 4)
    for label, intr0, runlist_flag, expect_writes, expect_events, expect_cb in (
        ("idle", 0, 0, [], [], False),
        ("gp104_bit30_ignored", PFIFO_BIT30, 0, [], [], False),
        ("bit30_enabled", PFIFO_BIT30, 1, [], [], True),
        ("bit31_ack", PFIFO_RUNLIST_EVENT_BIT, 0, [(PFIFO_INTR_0, PFIFO_RUNLIST_EVENT_BIT)], [0x32], False),
        ("gp104_bit30_31", PFIFO_BIT30 | PFIFO_RUNLIST_EVENT_BIT, 0, [(PFIFO_INTR_0, PFIFO_RUNLIST_EVENT_BIT)], [0x32], False),
    ):
        h.reset_state()
        h.cpu.mem_write(GPU + 0x93B, bytes([runlist_flag]))
        h.state["bar0"][PFIFO_INTR_0] = intr0
        rc = h.call("_nv028247rm", GPU, FIFO, 0, THREAD)
        check(
            f"fifo_{label}",
            rc == STATUS_OK and h.state["bar0_writes"] == expect_writes
            and h.state["events"] == expect_events
            and ("FIFO_BIT30_CB" in h.state["calls"]) == expect_cb,
            f"rc={rc:#x} writes={h.state['bar0_writes']} events={h.state['events']} calls={h.state['calls']}",
        )

    # 5. _nv040918rm (SW engine, engine 46)
    h.reset_state()
    rc = h.call("_nv040918rm", GPU, 0, 0, THREAD)
    check("sw_engine_noop", rc == STATUS_OK and not h.state["bar0_reads"] and not h.state["bar0_writes"], f"rc={rc:#x}")

    # 6. _nv033323rm (GR0 nonstall, engine 84)
    for label, val, expect_writes, expect_assert in (
        ("idle", 0, [], False),
        ("other_bit", 1, [], False),
        ("pending", NONSTALL_BIT, [(PGRAPH_NONSTALL_INTR, NONSTALL_BIT)], False),
        ("mixed", 0x12, [(PGRAPH_NONSTALL_INTR, NONSTALL_BIT)], False),
        # Divergence: stock asserts 0xa6d and STILL writes 0x2 to 0x400120 on 0xffffffff.
        ("stock_bus_loss_acks", 0xFFFFFFFF, [(PGRAPH_NONSTALL_INTR, NONSTALL_BIT)], True),
    ):
        h.reset_state()
        h.state["bar0"][PGRAPH_NONSTALL_INTR] = val
        h.call("_nv033323rm", GPU, GR, THREAD)  # void return
        has_assert = ("assert", 0xA6D) in h.state["diagnostics"]
        check(
            f"gr0_{label}",
            h.state["bar0_writes"] == expect_writes and has_assert == expect_assert,
            f"writes={h.state['bar0_writes']} diag={h.state['diagnostics']}",
        )

    # 7. _nv039825rm (CE0..CE3 nonstall, engines 15..=18)
    for inst in range(4):
        status_reg = CE_INTR_STATUS_BASE + CE_INTR_STRIDE * inst
        enable_reg = CE_INTR_ENABLE_BASE + CE_INTR_STRIDE * inst
        for label, stat, ena, expect_ack in (
            ("ack", NONSTALL_BIT, NONSTALL_BIT, True),
            ("masked", NONSTALL_BIT, 0, False),
            ("idle", 0, NONSTALL_BIT, False),
            ("stock_bus_loss_acks", 0xFFFFFFFF, 0xFFFFFFFF, True),
        ):
            h.reset_state()
            h.d(CE + 0x230, inst)
            h.state["bar0"] = {status_reg: stat, enable_reg: ena, PMC_INTR_NONSTALL: 1 << (16 + inst)}
            h.call("_nv039825rm", GPU, CE, THREAD)
            if expect_ack:
                ok = h.state["bar0_writes"] == [(status_reg, NONSTALL_BIT)] and h.state["bar0_reads"] == [status_reg, enable_reg]
            else:
                ok = not h.state["bar0_writes"] and h.state["bar0_reads"] == [status_reg, enable_reg, PMC_INTR_NONSTALL]
            check(f"ce{inst}_{label}", ok, f"reads={[hex(x) for x in h.state['bar0_reads']]} writes={h.state['bar0_writes']}")

    # 8. _nv028543rm / _nv028663rm across GP104 Falcon engines (NVENC0/1, SEC2, NVDEC0)
    for name, base in FALCON_BASES:
        for label, stat, mask, dest, expect_any, expect_host in (
            ("swgen1", FALCON_IRQ_SWGEN1, 0xFF, FALCON_IRQ_SWGEN1, 1, FALCON_IRQ_SWGEN1),
            ("masked", FALCON_IRQ_SWGEN1, 0, FALCON_IRQ_SWGEN1, 0, 0),
            ("non_host", FALCON_IRQ_SWGEN1, 0xFF, FALCON_IRQ_SWGEN0, 1, 0),
            ("raw_bus_loss", 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF, 1, 0xFFFFFFFF),
            ("raw_pri_fault", 0xBADF1000, 0xFFFFFFFF, 0xFFFFFFFF, 1, 0xBADF1000),
        ):
            h.reset_state()
            h.d(FLCN + 0x548, base)
            h.state["bar0"] = {
                base + FALCON_IRQSTAT: stat,
                base + FALCON_IRQMASK: mask,
                base + FALCON_IRQDEST: dest,
            }
            got_any = h.call("_nv028543rm", GPU, FLCN) & 0xFF
            got_host = h.call("_nv028663rm", GPU, FLCN)
            check(
                f"flcn_{name}_{label}",
                got_any == expect_any and got_host == expect_host,
                f"any={got_any} host={got_host:#x} expected=({expect_any}, {expect_host:#x})",
            )

    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, default=None, help="Path to stock 580.178.04 nv-kernel.o_binary.")
    parser.add_argument("--skip-if-missing", action="store_true", help="Exit 0 if nv-kernel.o_binary is absent.")
    args = parser.parse_args()

    binary = args.binary if args.binary is not None else resolve_580_binary()
    if not binary.is_file():
        msg = f"reference 580.178.04 binary not found: {binary}"
        if args.skip_if_missing and args.binary is None:
            print(f"SKIP: {msg}")
            return 0
        print(f"ERROR: {msg}", file=sys.stderr)
        return 1

    verify_580_binary(binary, REFERENCE_580_SHA256)
    passed = run_checks(OracleHarness(binary))
    print(f"OK: {passed} GP104 nonstall Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
