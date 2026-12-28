#!/usr/bin/env python3
"""Capture stock GV100 PERF V/F load, class-5 status, and V/F evaluation rules."""
import argparse
from pathlib import Path
from struct import pack

from _gpu_pmu_oracle_check import require, write_or_check_json

HERE = Path(__file__).resolve()
REPORT = HERE.parents[1] / "reports/gpu-pmu-vf-curve-original.json"
TRANSPORT, READY_STATE_OFFSET, READY_STATE = "_nv052461rm", 0x80, 4
PERF_TRANSPORT, VF_STATUS_TRANSPORT = (0x14, 0, 0, 1), (0x14, 0x110, 0, 1)
VF_SET_WINDOW, VF_STATUS_WINDOW = (0x110, 0x8A370, 0x10110), (0x110, 0xB8C50, 0x50110)
VF_STATUS_META = (f"ready={READY_STATE_OFFSET:#x}:{READY_STATE},set={':'.join(f'{x:#x}' for x in VF_SET_WINDOW)},"
                  f"status={':'.join(f'{x:#x}' for x in VF_STATUS_WINDOW)},tx={':'.join(map(str, VF_STATUS_TRANSPORT))}")
NAFLL_PARAMS, GRID_MHZ = (405, 27, 1, 0), (0, 135, 1289, 1290, 1291, 1297, 1380, 1425, 1530)
SLAVE_RATIOS, SLAVE_CASES = ((1, 95), (2, 93), (3, 90)), ((1, 1225), (2, 1200), (3, 1170), (3, 1400), (9, 1000))
OUT_SENTINELS, SAMPLE_CURVE = (0xDEAD0001, 0xDEAD0002), ((1290, 718750), (1335, 768750), (1380, 768750), (1380, 806250), (1425, 837500))
FREQ_QUERIES, VOLT_QUERIES = (1200, 1290, 1297, 1380, 1425, 1432), (712500, 718750, 750000, 768750, 806250, 900000)
SYMBOLS = {
    "_nv015016rm": 0x874670, "_nv050799rm": 0x8675E0, "_nv020035rm": 0x1AF4F0, "_nv017936rm": 0x941EF0,
    "_nv012207rm": 0x941C80, "_nv051833rm": 0x9F6D20, "_nv052565rm": 0xA097C0, "_nv018065rm": 0x93D400,
    "_nv012721rm": 0x1CC890, "_nv014137rm": 0x1CC990, "_nv012738rm": 0x1AAEB0, "_nv020739rm": 0x1A9F00,
    "_nv012442rm": 0x19C8F0, "_nv012733rm": 0x1A9880, "_nv012445rm": 0x19CA80, "_nv012746rm": 0x1A96B0,
}


def check_rpc(frame: bytes, unit: int, func: int, b16: int, b17: int = 0) -> None:
    expected = bytearray(0x14)
    expected[1], expected[2], expected[0x10], expected[0x11] = unit, func, b16, b17
    require(frame == expected, f"unexpected RPC {unit:#x}/{func:#x}: {frame.hex()}")


def expected_c2_vectors() -> tuple[str, str, str, str]:
    inp, mdiv, step, b1x = NAFLL_PARAMS
    mul, ratios = (1 if b1x else 2) * mdiv * step, dict(SLAVE_RATIOS)

    def npt(m: int) -> tuple[int, int, int, int]:
        fn = max(1, (m * mul // inp) if ((m + 1) * mul) % inp == 0 else (((m + 1) * mul) // inp))
        cn = max(1, (m * mul + inp - 1) // inp)
        return fn, fn * inp // mul, cn, cn * inp // mul

    grid = ",".join(f"{m}={a}:{b}/{c}:{e}" for m in GRID_MHZ for a, b, c, e in (npt(m),))
    slaves = ",".join(f"{d}@{m}=0x1f:{m}" if d not in ratios
                      else f"{d}@{m}=0x0:{min(1530, npt((m * 100 + ratios[d] - 1) // ratios[d])[3])}" for d, m in SLAVE_CASES)
    f2v = [f"{q}={h[0]}:{h[1]}/{c[0]}:{c[1]}" for q in FREQ_QUERIES
           for h in (next(((f, v) for f, v in SAMPLE_CURVE if f >= q), (0, 0)),) for c in (SAMPLE_CURVE[-1] if h == (0, 0) else h,)]
    v2f = [f"{q}={h[0]}:{h[1]}/{c[0]}:{c[1]}" for q in VOLT_QUERIES
           for h in (([(v, f) for f, v in SAMPLE_CURVE if v <= q] or [(0, 0)])[-1],)
           for c in (((SAMPLE_CURVE[0][1], SAMPLE_CURVE[0][0]) if h == (0, 0) else h),)]
    return grid, slaves, ",".join(f2v), ",".join(v2f)


def capture() -> dict:
    from unicorn.x86_const import UC_X86_REG_RSP

    start = HERE.with_name("check_gpu_pmu_ls_start_binary.py")
    src, marker = start.read_text(), 'if "--traced" in sys.argv:'
    require(src.count(marker) == 1, "PMU Load harness boundary changed")
    env = {"__file__": str(start), "__name__": "__main__"}
    exec(compile(src[: src.index(marker)], str(start), "exec", optimize=0), env)  # noqa: S102
    cpu, call, hook, cond, fix = (env[k] for k in ("cpu", "call", "hook", "conditional", "fixture"))
    gpu, pmu, sym, stack = (env[k] for k in ("GPU", "PMU", "sym", "STACK"))
    b, d, q, byte, half, word, ptr = (env[k] for k in ("b", "d", "q", "byte", "half", "word", "pointer"))
    w, tx_snap = cpu.mem_write, bytes(cpu.mem_read(env["TRANSPORT"], 0x2080))
    for name, off in SYMBOLS.items():
        require(sym(name) - env["TEXT"] == off, f"{name}: symbol moved")
    require((word((c := sym("_nv020739rm")) + 0xA9), word(c + 0xB4)) == (sym("_nv012746rm") & 0xFFFFFFFF, sym("_nv012733rm") & 0xFFFFFFFF))
    reqs, syncs, prereqs, tx_rc = [], [], [], [0]
    cond("_nv052565rm", lambda a: syncs.append(f"{a[2] & 0xFFFFFFFF:#x}:{a[3] & 0xFFFFFFFF:#x}:{a[4] & 1}"))
    hook("_nv053003rm")(lambda a, lo: (prereqs.append(f"-{lo[1]}"), 0)[1])
    hook("_nv053004rm")(lambda a, lo: (prereqs.append(f"+{lo[1]}"), 0)[1])

    @hook(TRANSPORT)
    def _tx(args, lo):
        require(args[0] == gpu and args[1] == env["TRANSPORT"] + 8, "unexpected transport owner")
        reqs.append((bytes(cpu.mem_read(args[2], lo[3])), (*lo[3:6], ptr(cpu.reg_read(UC_X86_REG_RSP) + 8))))
        return tx_rc[0]

    def drain(exp_words, unit: int, func: int, b16: int, b17: int = 0) -> list[str]:
        for frame, words in reqs:
            require(words == exp_words, f"words {words}")
            check_rpc(frame, unit, func, b16, b17)
        return [frame.hex() for frame, _ in reqs]

    def insert(grp: int, obj: int, idx: int) -> None:
        w(obj + 2, b"\xff\xff")
        require(call("_nv018065rm", grp, obj, idx) == 0, "BOARDOBJ insert failed")

    clk, perf, vf_pts, progs, naflls, nsf, nafll = fix(0x2000), fix(0x8F000), fix(0x9000), fix(0x5000), fix(0x5000), fix(0x20), fix(0xA0)
    io, prog0, vfe, ratios, dom, vf_vt, delta = fix(0x40), fix(0x160), fix(0x20), fix(0x20), fix(0x240), fix(0x40), fix(0x20)
    w(clk, bytes(cpu.mem_read(env["CLK"], 0x400)))
    for grp in (vf_pts, progs, naflls):
        require(call("_nv017922rm", grp) == 0, "BOARDOBJGRP init failed")
    pmu_grp, perf_cases, perf_frames = vf_pts + 0x4168, [], {}
    w(delta, pack("<H", 0x4168))
    b(gpu + 0x52F3, 0)
    for addr, val in (
        (gpu + 0x2058, clk), (gpu + 0x2068, perf), (vf_pts + 0x20, vf_vt), (vf_vt, sym("_nv012885rm")), (pmu_grp, delta),
        (pmu_grp + 0xD0, fix(0x50200)), (pmu_grp + 0xF8, sym("_nv020907rm")), (clk + 0x14C0, progs), (clk + 0x14D8, vf_pts),
        (nsf + 8, naflls), (clk + 0x1670, nsf), (nafll + 0x68, sym("_nv014137rm")), (prog0 + 0x78, sym("_nv012730rm")),
        (prog0 + 0x88, sym("_nv020907rm")), (prog0 + 0xA0, vfe), (prog0 + 0xF0, sym("_nv012746rm")), (prog0 + 0xF8, sym("_nv012733rm")),
        (prog0 + 0x100, sym("_nv020907rm")), (prog0 + 0x130, ratios), (dom + 0x188, sym("_nv012469rm")),
        (dom + 0x1C8, sym("_nv012449rm")), (dom + 0x1D0, sym("_nv020907rm")), (dom + 0x220, sym("_nv020907rm")),
    ):
        q(addr, val)
    for label, load, gate, rc_in, exp in (
        ("blocked_gate", 1, 1, 0, (0x40, 0, 0, [])), ("load_error", 1, 0, 0x65, (0x65, 1, 0, [])),
        ("load_ok", 1, 0, 0, (0, 1, 1, ["+2"])), ("unload_error", 0, 0, 0x65, (0x65, 1, 0, ["-2"])),
        ("unload_ok", 0, 0, 0, (0, 1, 0, ["-2"])),
    ):
        reqs[:], prereqs[:], tx_rc[0] = (), (), rc_in
        b(perf + 0x366, gate)
        b(perf + 0x8E628, 1 - load)
        rc = call("_nv015016rm", gpu, load)
        require((rc, len(reqs), byte(perf + 0x8E628), prereqs) == exp, label)
        if reqs:
            perf_frames[load] = drain(PERF_TRANSPORT, 0x13, 0x02, load)[0]
        perf_cases.append(f"{label}={rc:#x}:{len(reqs)}:{byte(perf + 0x8E628)}:{'+'.join(prereqs) or '-'}")
    require(call("_nv020035rm", gpu, vf_pts) == 0, "_nv020035rm failed")
    require((byte(vf_pts + 3), byte(pmu_grp + 0xA0), byte(pmu_grp + 0xA2)) == (5, 0x0D, 0), "class-5 ids")
    require(((half(pmu_grp + 0xAA), word(pmu_grp + 0xAC), word(pmu_grp + 0xB0)),
             (half(pmu_grp + 0xC2), word(pmu_grp + 0xC4), word(pmu_grp + 0xC8))) == (VF_SET_WINDOW, VF_STATUS_WINDOW), "windows")
    kpmu, vf_cases, vf_frames = ptr(pmu + 0xB08) - 8, [], set()
    for label, populate, st, is_set, rc_in, exp_rc, exp_syncs in (
        ("empty_group", False, READY_STATE, 1, 0, 0x56, []), ("not_ready", True, 0, 1, 0, 0x6F, []),
        ("not_set", False, READY_STATE, 0, 0, 0x40, []),
        ("transport_error", False, READY_STATE, 1, 0x65, 0x65, ["0xb8c50:0x50110:0"]),
        ("success", False, READY_STATE, 1, 0, 0, ["0xb8c50:0x50110:0", "0xb8c50:0x50110:1"]),
    ):
        for idx, (fmhz, vuv) in enumerate(SAMPLE_CURVE if populate else ()):
            pt = fix(0x90)
            w(pt + 0x58, pack("<HHI", fmhz, 0, vuv))
            q(pt + 0x68, sym("_nv012832rm"))
            insert(vf_pts, pt, idx)
        reqs[:], syncs[:], tx_rc[0] = (), (), rc_in
        d(kpmu + READY_STATE_OFFSET, st)
        b(pmu_grp + 0xA1, is_set)
        rc = call("_nv017936rm", gpu, pmu_grp, 0, 0)
        require((rc, syncs, byte(pmu_grp + 0xC0)) == (exp_rc, exp_syncs, 0), label)
        vf_frames.update(drain(VF_STATUS_TRANSPORT, 0x0D, 0x00, 5, 1))
        vf_cases.append(f"{label}={rc:#x}:{len(reqs)}:{'+'.join(syncs) or '-'}")
    require(len(vf_frames) == 1, "class-5 request drift")
    require(call("_nv012721rm", clk, nafll, 1290, io, 1) == 0x1F, "zero NAFLL divisors")
    for addr, raw in (
        (clk + 0x7EF, b"\x01"), (progs + 0x9B0, bytes((len(SLAVE_RATIOS),))), (nafll + 0x3E, bytes((NAFLL_PARAMS[3],))),
        (dom + 0x28, pack("<I", 1)), (nafll + 0x21, pack("<BHH2xI", NAFLL_PARAMS[1], NAFLL_PARAMS[0], NAFLL_PARAMS[2], 1)),
        (prog0 + 0x60, pack("<BBH", 2, 0, 1530)), (vfe, pack("<HHH", 0, 0, len(SAMPLE_CURVE) - 1)),
        (ratios, bytes(x for pair in SLAVE_RATIOS for x in pair)),
    ):
        w(addr, raw)
    for grp, obj in ((naflls, nafll), (progs, prog0)):
        insert(grp, obj, 0)
    grid, slaves, f2v, v2f = [], [], [], []
    for mhz in GRID_MHZ:
        vals = []
        for fl in (1, 0):
            w(io, pack("<IIII", 0, 0, mhz, 0))
            require((call("_nv012721rm", clk, nafll, mhz, io, fl) | call("_nv014137rm", gpu, clk, nafll, 0, io + 8, fl)) == 0)
            vals.append(f"{word(io)}:{word(io + 8)}")
        grid.append(f"{mhz}={'/'.join(vals)}")
    for sdom, smhz in SLAVE_CASES:
        w(io, pack("<H", smhz))
        slaves.append(f"{sdom}@{smhz}={call('_nv012738rm', gpu, prog0, dom, sdom, io):#x}:{half(io)}")

    def run_lookup(fn: str, val: int, flags: int):
        w(io, pack("<II8xII8x", flags, val, *OUT_SENTINELS))
        w(stack + 0xFFF08, pack("<QQQ", io, io + 0x10, 0))
        return call(fn, gpu, dom, 0xFF, 0, 0, 0), word(io + 0x10), word(io + 0x14)

    require((z0 := run_lookup("_nv012442rm", 0, 0)) == (0x1F, *OUT_SENTINELS) == run_lookup("_nv012445rm", 0, 0), "zero lookup")
    for fn, queries, dst in (("_nv012442rm", FREQ_QUERIES, f2v), ("_nv012445rm", VOLT_QUERIES, v2f)):
        for val in queries:
            (rc0, a0, b0), (rc1, a1, b1) = run_lookup(fn, val, 0), run_lookup(fn, val, 1)
            require(rc0 == 0 == rc1, f"lookup {val}")
            dst.append(f"{val}={a0}:{b0}/{a1}:{b1}")
    require((got_c2 := (",".join(grid), ",".join(slaves), ",".join(f2v), ",".join(v2f))) == expected_c2_vectors(), got_c2)
    require(bytes(cpu.mem_read(env["TRANSPORT"], 0x2080)) == tx_snap, "TRANSPORT modified")
    return {
        "original_sha256": env["DIGEST"], "chip_hal": "0x23", "rm_hal": 2, "transport": TRANSPORT,
        "symbols": ",".join(f"{k}={v:#x}" for k, v in SYMBOLS.items()),
        "perf_transport_words": ":".join(map(str, PERF_TRANSPORT)),
        "perf_load_request_hex": perf_frames[1], "perf_unload_request_hex": perf_frames[0],
        "perf_cases": ",".join(perf_cases), "vf_status_meta": VF_STATUS_META,
        "vf_status_request_hex": vf_frames.pop(), "vf_status_cases": ",".join(vf_cases),
        "nafll_params": f"{':'.join(map(str, NAFLL_PARAMS))}:zero=0x1f", "nafll_points": got_c2[0],
        "slave_ratios": ",".join(f"{k}:{v}" for k, v in SLAVE_RATIOS), "slave_cases": got_c2[1],
        "vf_curve": f"{','.join(f'{f}:{v}' for f, v in SAMPLE_CURVE)}:zero={z0[0]:#x}:{z0[1]:#x}:{z0[2]:#x}",
        "vf_freq_to_volt": f"_nv012442rm->_nv012733rm:{got_c2[2]}", "vf_volt_to_freq": f"_nv012445rm->_nv012746rm:{got_c2[3]}",
    }


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare the generated report without writing")
    parser.add_argument("--write", action="store_true", help="regenerate the checked-in report")
    args = parser.parse_args(argv)
    require(not (args.check and args.write), "--check and --write are mutually exclusive")
    write_or_check_json(REPORT, capture(), check=args.check)
    print(f"Verified {len(SYMBOLS)} stock GV100 V/F symbols.")


if __name__ == "__main__":
    main()
