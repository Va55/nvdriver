#!/usr/bin/env python3
"""Capture stock GV100 PMU controller pause/resume and clock/rail commit requests.
Reuse check_gpu_pmu_fbq_binary.py through INIT (_nv052461rm -> _nv051833rm -> _nv052441rm).
"""
import argparse
from pathlib import Path
from struct import pack, pack_into

from _gpu_pmu_oracle_check import require, write_or_check_json

HERE = Path(__file__).resolve()
REPORT = HERE.parents[1] / "reports/gpu-pmu-clock-change-original.json"
TRANSPORT, QUEUE_POST, READY_OFFSET = "_nv052461rm", "_nv052441rm", 0x583
TRANSPORT_TAIL = (0, 0, 1)  # Arguments 5 and 6, low-priority queue selector.
OFFSETS = {"_nv020700rm": 0x18ABB0, "_nv020896rm": 0x1FDD20}
PAUSE_REQUESTS = {"pause_hold4": (0, 4), "resume_hold4": (1, 4), "pause_hold0": (0, 0), "resume_hold0": (1, 0)}
# Table order (clk_which, domain_bit, freq_khz, queued); ring 0 -> 2 -> 1 -> 0 visits NVD before GPC.
CLOCK_NODES = ((0x03, 0x000004, 1_312_500, False), (0x01, 0x000001, 1_380_000, True), (0x14, 0x100000, 1_312_500, True))
EMITTED_CLOCKS = tuple((domain_bit, khz, 0) for _, domain_bit, khz, queued in CLOCK_NODES if queued)
RAILS = ((0, 806_250, 750_000), (1, 850_000, 850_000))  # LOGIC and SRAM (primary, second uV).


def _pack_rails(buf: bytearray, count_off: int, items_off: int, rails) -> None:
    buf[count_off] = len(rails)
    for index, (rail, uv, second_uv) in enumerate(rails):
        pack_into("<III", buf, items_off + 24 * index, rail, uv, second_uv)


def check_pause_request(request: bytes, resume: int, hold_bit: int) -> None:
    expected = bytearray(0x20)
    expected[1:3] = b"\x0d\x0a"
    pack_into("<II", expected, 0x10, 3, 2 if resume else 0)
    expected[0x1C] = hold_bit
    require(request == expected, f"unexpected 0d/0a sel 3 request ({resume}, {hold_bit}): {request.hex()}")


def check_commit_request(request: bytes, clocks=EMITTED_CLOCKS, rails=RAILS) -> None:
    expected = bytearray(0xD8)
    expected[1:3] = b"\x0d\x0b"
    expected[0x10] = len(clocks)
    for index, (domain_bit, khz, flags) in enumerate(clocks):
        pack_into("<IIB", expected, 0x14 + 12 * index, domain_bit, khz, flags)
    _pack_rails(expected, 0xA4, 0xA8, rails)
    require(request == expected, f"unexpected 0d/0b request: {request.hex()}")


def capture() -> dict:
    from unicorn.x86_const import UC_X86_REG_RSP  # Optional host dependency.

    fbq = HERE.with_name("check_gpu_pmu_fbq_binary.py")
    source = fbq.read_text()
    marker = "# ------------------------------------------------------------------- INIT"
    require(source.count(marker) == 1, "PMU queue harness boundary changed")
    env = {"__file__": str(fbq), "__name__": "__main__"}
    exec(compile(source[:source.index(marker)], str(fbq), "exec", optimize=0), env)  # noqa: S102

    cpu, call, hook, conditional = (env[k] for k in ("cpu", "call", "hook", "conditional"))
    gpu, falcon, text = env["GPU"], env["F_PMU"], env["TEXT"]
    b, d, q, sym, pointer = (env[k] for k in ("b", "d", "q", "sym", "pointer"))
    for name, offset in OFFSETS.items():
        require(sym(name) - text == offset, f"{name}: original symbol moved")

    clk_obj, ctx, dom_tbl, rail_tbl = env["fixture"](0x2000), env["fixture"](0x1000), env["fixture"](0x200), env["fixture"](0x100)
    nodes = [env["fixture"](0x100) for _ in CLOCK_NODES]
    raw_rails = bytearray(4 + 24 * len(RAILS))
    _pack_rails(raw_rails, 0, 4, RAILS)
    cpu.mem_write(rail_tbl, bytes(raw_rails))
    d(dom_tbl, len(CLOCK_NODES))
    q(ctx + 0x820, dom_tbl)
    q(ctx + 0x828, rail_tbl)
    for index, (clk_which, domain_bit, khz, _) in enumerate(CLOCK_NODES):
        d(dom_tbl + 8 + 36 * index, clk_which)
        cpu.mem_write(nodes[index] + 0x48, pack("<QI20xQIIQ", gpu, khz, nodes[(2, 0, 1)[index]], clk_which, domain_bit, ctx))

    b(gpu + 0xC98, 1)
    require(env["byte"](falcon + READY_OFFSET) == 0, "unexpected ready flag before INIT")
    not_ready = env["pmu_snapshot"]()
    env["STARTED"] = not_ready
    require(env["init_case"]() == 0 and env["byte"](falcon + READY_OFFSET) == 1, "PMU INIT failed")
    b(gpu + 0xC98, 1)
    ready = env["pmu_snapshot"]()

    requests, posts, state = [], [], {"bytes": 0, "status": 0}

    def on_transport(args):
        low = [x & 0xFFFFFFFF for x in args]
        require(args[0] == gpu and args[1] == env["TRANSPORT"] + 8, "unexpected PMU transport owner")
        require((*low[3:6], pointer(cpu.reg_read(UC_X86_REG_RSP) + 8)) == (state["bytes"], *TRANSPORT_TAIL), "unexpected transport words")
        requests.append(bytes(cpu.mem_read(args[2], low[3])))
        return None

    conditional(TRANSPORT, on_transport)
    hook("_nv049674rm", "_nv059509rm")(lambda args, low: 0)

    @hook(QUEUE_POST)
    def on_queue_post(args, low):
        require(args[0] == gpu and args[1] == env["TRANSPORT"] and low[3:6] == [state["bytes"], 0, 1], "unexpected queue post")
        stamped = bytearray(requests[-1])
        stamped[4] = 0x1B
        require(bytes(cpu.mem_read(args[2], low[3])) == stamped, "queue post payload mismatch")
        posts.append(low[3])
        return state["status"]

    def invoke(label, snap, size, pstat, counts, frames, check_fn, setup, fn, *fn_args) -> int:
        d(dom_tbl, 0)  # Verify every snapshot restores fixtures past INIT allocations.
        env["pmu_restore"](snap)
        setup()
        del requests[:], posts[:]
        state.update(bytes=size, status=pstat)
        status = call(fn, *fn_args)
        require((len(requests), len(posts), status) == counts, f"{fn} {label}: {(len(requests), len(posts), status)}")
        for req in requests:
            check_fn(req)
            frames.add(req)
        return status

    pause_hex, pause_returns = {}, {}
    for label, (resume, hold_bit) in PAUSE_REQUESTS.items():
        frames = set()
        for case, snap, clk_en, pstat, counts in (
            ("not_ready", not_ready, 1, 0x65, (0, 0, 0)),
            ("controllers_disabled", ready, 0, 0x65, (0, 0, 0)),
            ("success", ready, 1, 0, (1, 1, 0)),
            ("transport_error", ready, 1, 0x65, (1, 1, 0x65)),
        ):
            check_fn = lambda req, r=resume, h=hold_bit: check_pause_request(req, r, h)  # noqa: E731
            pause_returns[case] = invoke(f"{label}:{case}", snap, 0x20, pstat, counts, frames, check_fn, lambda en=clk_en: b(clk_obj + 0x1690, en), "_nv020700rm", gpu, clk_obj, resume, hold_bit)
        require(len(frames) == 1, f"_nv020700rm {label}: frame drift")
        pause_hex[label] = frames.pop().hex()

    commit_frames, commit_returns, commit_callbacks = set(), {}, {}
    for case, snap, arm, pstat, counts, want_cb in (
        ("not_ready", not_ready, True, 0x65, (1, 0, 0x55), "_nv020872rm"),
        ("no_queued_clocks", ready, False, 0x65, (0, 0, 0), "_nv020879rm"),
        ("success", ready, True, 0, (1, 1, 0), "_nv020879rm"),
        ("transport_error", ready, True, 0x65, (1, 1, 0x65), "_nv020872rm"),
    ):
        setup = lambda a=arm: [q(n + 0x30, sym("_nv020887rm" if (a and qd) else "_nv020879rm")) for n, (*_, qd) in zip(nodes, CLOCK_NODES)]  # noqa: E731
        commit_returns[case] = invoke(case, snap, 0xD8, pstat, counts, commit_frames, check_commit_request, setup, "_nv020896rm", nodes[0])
        for index, (*_, queued) in enumerate(CLOCK_NODES):
            cb = env["entries"].get(pointer(nodes[index] + 0x30) - text)
            require(cb == (want_cb if queued else "_nv020879rm"), f"_nv020896rm {case} node {index}: {cb}")
        commit_callbacks[case] = want_cb
    require(len(commit_frames) == 1, "_nv020896rm: frame drift")

    return {
        "original_sha256": env["DIGEST"], "chip_hal": "0x23", "rm_hal": 2,
        "falcon_ready_offset": f"{READY_OFFSET:#x}", "transport": TRANSPORT,
        "queue_post": QUEUE_POST, "transport_tail": list(TRANSPORT_TAIL),
        "functions": {
            "_nv020700rm": {"text_offset": f"{OFFSETS['_nv020700rm']:#x}", "rpc_bytes": 0x20, "requests_hex": pause_hex, "return_status": pause_returns},
            "_nv020896rm": {"text_offset": f"{OFFSETS['_nv020896rm']:#x}", "rpc_bytes": 0xD8, "request_hex": commit_frames.pop().hex(), "queued_callback": commit_callbacks, "return_status": commit_returns},
        },
    }


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="compare the generated report without writing")
    mode.add_argument("--write", action="store_true", help="write the generated report (default)")
    args = parser.parse_args(argv)
    write_or_check_json(REPORT, capture(), check=args.check)
    print(f"Verified {len(OFFSETS)} stock GV100 clock-change builders.")


if __name__ == "__main__":
    main()
