#!/usr/bin/env python3
"""Unicorn binary oracle for GP104 NVDEC0 (0xc2b0) IRQ service and helpers.

Executes the stock NVIDIA 580.178.04 `nv-kernel.o_binary` machine code for:
  - `_nv046983rm`: GP104 OBJBSP interrupt dispatcher (instance + 0x41 check,
    disabled/missing check, instance -> ROBUST_CHANNEL_NVDEC*_ERROR mapping,
    tail-call to `_nv028741rm`).
  - `_nv028741rm`: Falcon `flcnService` wrapper (event zeroing, `[flcn+0x70]`
    service call, NVDEC error-flag clear, RC error call `_nv053789rm`,
    tail-call to `_nv028510rm` -> `_nv028663rm` secondary readback).
  - `_nv028510rm` / `_nv028663rm`: host-routed pending word
    (`IRQSTAT & IRQMASK & IRQDEST`) from Falcon offsets `+0x08`, `+0x18`, `+0x1c`.
  - `_nv028543rm`: `is_interrupt_pending` (`(IRQSTAT & IRQMASK) != 0`).
  - `_nv046476rm`: `check_scrub_mailbox` (`MAILBOX0` `+0x40`: `0xfeed_0000`
    in progress, `0xfeed_0001` complete, else `0x40` `INVALID_STATE`).

Fixture-supplied (hooked): diagnostics (`_nv047869rm`, `_nv046745rm`),
`_nv052705rm` (zero-fill), `_nv053907rm` (BAR0 32-bit read), `_nv028672rm`
(Falcon register read), `_nv053789rm` (RC error notifier), `[objbsp+0x228]`
(missing/disabled check), `[flcn+0x70]` (Falcon HW service HAL modeling
`_nv028663rm` + `IRQSCLR`), `[flcn+0x168]`, and `[flcn+0x2f8]`.
No hardware is touched.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from _binary_path import REFERENCE_580_SHA256, resolve_580_binary, verify_580_binary  # noqa: E402
from _stock_oracle import DATA, STOP, StockOracle  # noqa: E402

GP104_NVDEC_BASE = 0x84000
FALCON_IRQSCLR, FALCON_IRQSTAT, FALCON_IRQMASK, FALCON_IRQDEST = 0x04, 0x08, 0x18, 0x1C
FALCON_MAILBOX0 = 0x40

IRQ_HALT, IRQ_EXTERR, IRQ_SWGEN0, IRQ_SWGEN1 = 1 << 4, 1 << 5, 1 << 6, 1 << 7
IRQ_ERROR_MASK = IRQ_HALT | IRQ_EXTERR

MC_ENGINE_IDX_NVDEC0 = 0x41
RC_ERROR_NVDEC0 = 0x44
NVDEC_ENGINE_DESC = 0x8F99E100
SCRUB_IN_PROGRESS, SCRUB_COMPLETE = 0xFEED0000, 0xFEED0001
STATUS_OK, STATUS_INVALID_ARGUMENT, STATUS_INVALID_STATE = 0x00, 0x1F, 0x40

GPU, OBJBSP, IFACE, FLCN = DATA, DATA + 0x5000, DATA + 0x6000, DATA + 0x7000
CHAN_OBJ, CHAN_OWNER = DATA + 0x8000, DATA + 0x9000
ENGINE_IDX_PTR, SCRUB_OUT_PTR = DATA + 0xA000, DATA + 0xA100
OBJBSP_228, FLCN_70, FLCN_2F8, FLCN_168 = (
    STOP + 0x200, STOP + 0x300, STOP + 0x400, STOP + 0x500,
)

ROOTS = ("_nv046983rm", "_nv028741rm", "_nv028510rm", "_nv028663rm", "_nv028543rm", "_nv046476rm")
HOOKED = ("_nv047869rm", "_nv046745rm", "_nv052705rm", "_nv053907rm", "_nv053789rm", "_nv028672rm")


class OracleHarness(StockOracle):
    def __init__(self, binary_path: Path) -> None:
        super().__init__(
            binary_path,
            ROOTS,
            HOOKED,
            (
                (OBJBSP_228, "OBJBSP_228"), (FLCN_70, "FLCN_70"),
                (FLCN_2F8, "FLCN_2F8"), (FLCN_168, "FLCN_168"),
            ),
        )

    def reset_state(self) -> None:
        self.state = {
            "bar0": {}, "bar0_reads": [], "bar0_writes": [],
            "diagnostics": [], "rc_errors": [], "calls": [],
            "engine_missing": False, "sim_irq_write_sclr": False,
            "post_clear_irqstat": None, "initial_pending": None,
        }
        self.cpu.mem_write(DATA, bytes(0xB000))
        self.q(GPU + 0x2100, DATA + 0x1000)
        self.cpu.mem_write(GPU + 0x915, b"\x01")
        self.q(OBJBSP + 0x1A0, IFACE)
        self.q(OBJBSP + 0x228, OBJBSP_228)
        self.q(IFACE + 0x18, FLCN)
        self.q(FLCN + 0x70, FLCN_70)
        self.q(FLCN + 0x168, FLCN_168)
        self.q(FLCN + 0x2F8, FLCN_2F8)
        self.d(FLCN + 0x548, GP104_NVDEC_BASE)
        self.cpu.mem_write(FLCN + 0x581, b"\x01\x01")
        self.cpu.mem_write(FLCN + 0x584, b"\x01")
        self.d(FLCN + 0x5EC, NVDEC_ENGINE_DESC)
        self.q(CHAN_OBJ + 0x188, CHAN_OWNER)
        self.d(CHAN_OBJ + 0x190, 1)
        self.d(CHAN_OWNER + 0x270, 0x0A)
        self.d(CHAN_OWNER + 0x274, 0x01)

    def _make_hook(self, name: str):
        def run(emu, _address, _size, _unused) -> None:
            args = [emu.reg_read(r) for r in self.arg_regs]
            ret = 0
            if name == "_nv047869rm":
                self.state["diagnostics"].append(("log", args[0] & 0xFFFFFFFF, args[1] & 0xFFFFFFFF))
            elif name == "_nv046745rm":
                self.state["diagnostics"].append(("assert", args[0] & 0xFFFFFFFF))
            elif name == "_nv052705rm":
                emu.mem_write(args[0], bytes([args[1] & 0xFF]) * (args[2] & 0xFFFFFFFF))
            elif name == "_nv053907rm":
                ret = self._read_bar0(args[3])
            elif name == "_nv028672rm":
                ret = self._read_bar0(self.u32(FLCN + 0x548) + (args[2] & 0xFFFFFFFF))
            elif name == "_nv053789rm":
                self.state["rc_errors"].append(args[4] & 0xFFFFFFFF)
            elif name == "OBJBSP_228":
                self.state["calls"].append("OBJBSP_228")
                ret = 1 if self.state["engine_missing"] else 0
            elif name == "FLCN_70":
                # Model HW Falcon service callback without re-entrant `emu_start`.
                self.state["calls"].append("FLCN_70")
                pending = (
                    self._read_bar0(GP104_NVDEC_BASE + FALCON_IRQSTAT)
                    & self._read_bar0(GP104_NVDEC_BASE + FALCON_IRQMASK)
                    & self._read_bar0(GP104_NVDEC_BASE + FALCON_IRQDEST)
                )
                self.state["initial_pending"] = pending
                if pending != 0:
                    self.state["bar0_writes"].append((GP104_NVDEC_BASE + FALCON_IRQSCLR, pending))
                    if self.state["sim_irq_write_sclr"]:
                        cur = self.state["bar0"].get(GP104_NVDEC_BASE + FALCON_IRQSTAT, 0)
                        self.state["bar0"][GP104_NVDEC_BASE + FALCON_IRQSTAT] = cur & ~pending
                    if pending & IRQ_ERROR_MASK:
                        # `_nv028741rm` zeroes flcn+0x590..0x5c8 before calling FLCN_70,
                        # so the HW callback populates flcn+0x5ac/0x5b8/0x5c0.
                        self.d(FLCN + 0x5AC, 2)
                        self.d(FLCN + 0x5B8, 0)
                        self.q(FLCN + 0x5C0, CHAN_OBJ)
                    if self.state["post_clear_irqstat"] is not None:
                        self.state["bar0"][GP104_NVDEC_BASE + FALCON_IRQSTAT] = self.state["post_clear_irqstat"]
            elif name in ("FLCN_2F8", "FLCN_168"):
                self.state["calls"].append(name)
            else:
                raise AssertionError(f"unexpected hook: {name}")
            self._leave(emu, ret)

        return run


def run_checks(h: OracleHarness) -> int:
    passed = 0

    def check(label: str, cond: bool, detail: str = "") -> None:
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL [{label}]: {detail}")
        passed += 1

    # 1. _nv046983rm input guards (NULL flcn, NULL idx ptr, bad mc_engine_idx, missing engine)
    h.reset_state()
    h.q(IFACE + 0x18, 0)
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
    rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
    check("null_flcn", rc == 0 and ("assert", 0x72) in h.state["diagnostics"] and not h.state["bar0_reads"])

    h.reset_state()
    rc = h.call("_nv046983rm", GPU, OBJBSP, 0)
    check("null_idx_ptr", rc == 0 and ("assert", 0x73) in h.state["diagnostics"] and not h.state["bar0_reads"])

    for bad_idx in (0x0E, 0x40, 0x42):
        h.reset_state()
        h.h(ENGINE_IDX_PTR, bad_idx)
        rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
        check(
            f"bad_mc_idx_{bad_idx:#x}",
            rc == 0 and ("assert", 0x74) in h.state["diagnostics"] and not h.state["bar0_reads"],
        )

    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
    h.state["engine_missing"] = True
    rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
    check("engine_missing", rc == 0 and h.state["calls"] == ["OBJBSP_228"] and not h.state["bar0_reads"])

    # 2. _nv046983rm instance -> ROBUST_CHANNEL_NVDEC*_ERROR mapping
    for inst, expected_err in {0: 0x44, 1: 0x53, 2: 0x54, 3: 0x58, 4: 0x59, 5: 0x60}.items():
        h.reset_state()
        h.d(OBJBSP + 0x4A0, inst)
        h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0 + inst)
        h.state["bar0"] = {
            GP104_NVDEC_BASE + off: IRQ_HALT for off in (FALCON_IRQSTAT, FALCON_IRQMASK, FALCON_IRQDEST)
        }
        h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
        check(
            f"rc_error_id_inst_{inst}",
            h.state["rc_errors"] == [expected_err],
            f"got {h.state['rc_errors']} expected {[expected_err]}",
        )

    # 3. _nv028543rm (`is_interrupt_pending`): (IRQSTAT & IRQMASK) != 0
    for label, stat, mask, expected in (
        ("idle", 0, 0xFF, 0),
        ("pending_swgen0", IRQ_SWGEN0, IRQ_SWGEN0, 1),
        ("masked_out", IRQ_SWGEN0, IRQ_SWGEN1, 0),
        ("partial_overlap", IRQ_HALT | IRQ_SWGEN0, IRQ_HALT, 1),
    ):
        h.reset_state()
        h.state["bar0"] = {
            GP104_NVDEC_BASE + FALCON_IRQSTAT: stat,
            GP104_NVDEC_BASE + FALCON_IRQMASK: mask,
        }
        got = h.call("_nv028543rm", GPU, FLCN)
        check(
            f"is_pending_{label}",
            got == expected and h.state["bar0_reads"] == [
                GP104_NVDEC_BASE + FALCON_IRQSTAT, GP104_NVDEC_BASE + FALCON_IRQMASK,
            ],
            f"got={got} reads={[hex(x) for x in h.state['bar0_reads']]}",
        )

    # 4. _nv028663rm (host-routed pending word): IRQSTAT & IRQMASK & IRQDEST
    expected_reads = [GP104_NVDEC_BASE + off for off in (FALCON_IRQSTAT, FALCON_IRQMASK, FALCON_IRQDEST)]
    for label, stat, mask, dest, expected in (
        ("zero", 0, 0xFFFFFFFF, 0xFFFFFFFF, 0),
        ("swgen0", IRQ_SWGEN0, 0xFF, IRQ_SWGEN0, IRQ_SWGEN0),
        ("swgen1", IRQ_SWGEN1, 0xFF, IRQ_SWGEN1, IRQ_SWGEN1),
        ("halt_exterr", IRQ_ERROR_MASK, IRQ_ERROR_MASK, IRQ_ERROR_MASK, IRQ_ERROR_MASK),
        ("non_host_routed", IRQ_SWGEN0 | IRQ_SWGEN1, 0xFF, IRQ_SWGEN0, IRQ_SWGEN0),
        ("all_masked", IRQ_HALT | IRQ_SWGEN0, 0, 0xFFFFFFFF, 0),
        ("dest_zero", IRQ_HALT | IRQ_SWGEN0, 0xFFFFFFFF, 0, 0),
        # Stock _nv028663rm returns raw masked bus-loss/PRI words; Rust adds read32_checked.
        ("raw_bus_loss", 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF, 0xFFFFFFFF),
        ("raw_pri_fault", 0xBADF1000, 0xFFFFFFFF, 0xFFFFFFFF, 0xBADF1000),
    ):
        h.reset_state()
        h.state["bar0"] = {
            GP104_NVDEC_BASE + FALCON_IRQSTAT: stat,
            GP104_NVDEC_BASE + FALCON_IRQMASK: mask,
            GP104_NVDEC_BASE + FALCON_IRQDEST: dest,
        }
        got = h.call("_nv028663rm", GPU, FLCN)
        check(
            f"host_pending_{label}",
            got == expected and h.state["bar0_reads"] == expected_reads,
            f"got={got:#x} expected={expected:#x}",
        )

    # 5a. Full path: IRQSTAT = 0 -> no IRQSCLR write, no RC error, secondary readback 0
    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
    h.state["bar0"] = {
        GP104_NVDEC_BASE + FALCON_IRQSTAT: 0,
        GP104_NVDEC_BASE + FALCON_IRQMASK: 0xFFFFFFFF,
        GP104_NVDEC_BASE + FALCON_IRQDEST: 0xFFFFFFFF,
    }
    rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
    check(
        "full_idle",
        rc == 0 and h.state["initial_pending"] == 0 and not h.state["bar0_writes"]
        and not h.state["rc_errors"] and h.state["bar0_reads"] == expected_reads * 2,
    )

    # 5b. SWGEN0 | SWGEN1 with masked + non-host-routed bits left untouched
    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
    h.state["sim_irq_write_sclr"] = True
    h.state["bar0"] = {
        GP104_NVDEC_BASE + FALCON_IRQSTAT: IRQ_SWGEN0 | IRQ_SWGEN1 | IRQ_HALT | IRQ_EXTERR,
        GP104_NVDEC_BASE + FALCON_IRQMASK: IRQ_SWGEN0 | IRQ_SWGEN1 | IRQ_HALT,
        GP104_NVDEC_BASE + FALCON_IRQDEST: IRQ_SWGEN0 | IRQ_SWGEN1,
    }
    rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
    check(
        "full_swgen_clear_only_host_routed",
        rc == 0
        and h.state["bar0_writes"] == [(GP104_NVDEC_BASE + FALCON_IRQSCLR, IRQ_SWGEN0 | IRQ_SWGEN1)]
        and not h.state["rc_errors"]
        and h.state["bar0"][GP104_NVDEC_BASE + FALCON_IRQSTAT] == (IRQ_HALT | IRQ_EXTERR),
    )

    # 5c. HALT / EXTERR trigger RC error 0x44 (distinct from notifier 0x0e)
    for err_bits in (IRQ_HALT, IRQ_EXTERR, IRQ_HALT | IRQ_EXTERR):
        h.reset_state()
        h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
        h.state["sim_irq_write_sclr"] = True
        h.state["bar0"] = {
            GP104_NVDEC_BASE + FALCON_IRQSTAT: err_bits,
            GP104_NVDEC_BASE + FALCON_IRQMASK: 0xFFFFFFFF,
            GP104_NVDEC_BASE + FALCON_IRQDEST: 0xFFFFFFFF,
        }
        rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
        check(
            f"full_err_{err_bits:#x}",
            rc == 0 and h.state["bar0_writes"] == [(GP104_NVDEC_BASE + FALCON_IRQSCLR, err_bits)]
            and h.state["rc_errors"] == [RC_ERROR_NVDEC0] and h.u32(FLCN + 0x5AC) == 2,
        )

    # 5d. Secondary IRQSTAT readback returns newly raised pending bit
    h.reset_state()
    h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
    h.state["sim_irq_write_sclr"] = True
    h.state["post_clear_irqstat"] = IRQ_SWGEN1
    h.state["bar0"] = {
        GP104_NVDEC_BASE + FALCON_IRQSTAT: IRQ_SWGEN0,
        GP104_NVDEC_BASE + FALCON_IRQMASK: 0xFFFFFFFF,
        GP104_NVDEC_BASE + FALCON_IRQDEST: 0xFFFFFFFF,
    }
    rc = h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
    check(
        "full_secondary_readback",
        rc == IRQ_SWGEN1 and h.state["initial_pending"] == IRQ_SWGEN0
        and h.state["bar0_writes"] == [(GP104_NVDEC_BASE + FALCON_IRQSCLR, IRQ_SWGEN0)],
    )

    # 5e. NVDEC desc 0x8f99e1xx with flcn+0x650 in (2, 3) clears flcn+0x582 & routes _nv028510rm to FLCN_168
    for mode, expected_special in ((1, False), (2, True), (3, True), (4, False)):
        h.reset_state()
        h.h(ENGINE_IDX_PTR, MC_ENGINE_IDX_NVDEC0)
        h.d(FLCN + 0x650, mode)
        h.state["bar0"] = {
            GP104_NVDEC_BASE + off: IRQ_HALT for off in (FALCON_IRQSTAT, FALCON_IRQMASK, FALCON_IRQDEST)
        }
        h.call("_nv046983rm", GPU, OBJBSP, ENGINE_IDX_PTR)
        check(
            f"nvdec_582_clear_mode_{mode}",
            h.u8(FLCN + 0x582) == (0 if expected_special else 1)
            and ("FLCN_168" in h.state["calls"]) == expected_special,
            f"flcn+0x582={h.u8(FLCN + 0x582)} calls={h.state['calls']}",
        )

    # 6. _nv046476rm (`check_scrub_mailbox`)
    for label, mbox0, expected_status, expected_done in (
        ("in_progress", SCRUB_IN_PROGRESS, STATUS_OK, 0),
        ("complete", SCRUB_COMPLETE, STATUS_OK, 1),
        ("zero", 0, STATUS_INVALID_STATE, 0xAA),
        ("garbage", 0xDEADBEEF, STATUS_INVALID_STATE, 0xAA),
        ("pri_fault", 0xBADF1000, STATUS_INVALID_STATE, 0xAA),
        ("bus_loss", 0xFFFFFFFF, STATUS_INVALID_STATE, 0xAA),
    ):
        h.reset_state()
        h.cpu.mem_write(SCRUB_OUT_PTR, b"\xaa")
        h.state["bar0"] = {GP104_NVDEC_BASE + FALCON_MAILBOX0: mbox0}
        status = h.call("_nv046476rm", GPU, OBJBSP, SCRUB_OUT_PTR)
        check(
            f"scrub_mailbox_{label}",
            status == expected_status and h.u8(SCRUB_OUT_PTR) == expected_done
            and h.state["bar0_reads"] == [GP104_NVDEC_BASE + FALCON_MAILBOX0],
            f"status={status:#x} done={h.u8(SCRUB_OUT_PTR):#x}",
        )

    h.reset_state()
    status = h.call("_nv046476rm", GPU, OBJBSP, 0)
    check("scrub_mailbox_null_out", status == STATUS_INVALID_ARGUMENT and not h.state["bar0_reads"])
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
    print(f"OK: {passed} GP104 NVDEC0 (0xc2b0) Unicorn oracle checks passed against {binary.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
