#!/usr/bin/env python3
"""Capture the stock GV100 ADC preparation and one-shot LUT load requests.

Reuse the traced PMU Load harness. Link the sealed b3-bar0.txt from
reports/original-mmiotrace-b3-first/ at target/trace/b3-bar0.txt, as the
Load harness expects. Point NV_RS_580_BINARY at the reference object.

Unicorn runs the RM request builders. The transport records the request and
returns a fixture status. No firmware command or MMIO reaches a device.
"""
import argparse
from pathlib import Path
from struct import pack_into

from _gpu_pmu_oracle_check import require, write_or_check_json

HERE = Path(__file__).resolve()
REPORT = HERE.parents[1] / "reports/gpu-pmu-clock-prepare-original.json"
FUNCTIONS = {
    "_nv020697rm": (0x18AF50, 2, 0x18),  # ADC calibration and timer
    "_nv020702rm": (0x18AE60, 1, 0x01),  # One-shot LUT load
}
CASES = {"not_ready": (0, 0x65), "success": (1, 0), "transport_error": (1, 0x65)}
READY_OFFSET = 0x583
TRANSPORT = "_nv052461rm"
# RPC byte count, arguments 5 and 6, low-priority queue selector.
TRANSPORT_WORDS = (0x20, 0, 0, 1)


def check_request(request: bytes, selector: int, control: int) -> None:
    expected = bytearray(TRANSPORT_WORDS[0])
    expected[1:3] = b"\x0d\x0a"
    pack_into("<II", expected, 0x10, selector, control)
    require(request == expected, f"unexpected request for selector {selector}: {request.hex()}")


def capture() -> dict:
    from unicorn.x86_const import UC_X86_REG_RSP  # Optional host dependency.

    start = HERE.with_name("check_gpu_pmu_ls_start_binary.py")
    source = start.read_text()
    marker = 'if "--traced" in sys.argv:'
    require(source.count(marker) == 1, "PMU Load harness boundary changed")
    env = {"__file__": str(start), "__name__": "__main__"}
    exec(compile(source[:source.index(marker)], str(start), "exec", optimize=0), env)  # noqa: S102

    cpu, call, hook = (env[key] for key in ("cpu", "call", "hook"))
    gpu, falcon = env["GPU"], env["F_PMU"]
    snapshot = env["pmu_snapshot"]()
    requests = []
    transport_status = 0

    @hook(TRANSPORT)
    def record(args, low):
        selector = env["pointer"](cpu.reg_read(UC_X86_REG_RSP) + 8)
        words = (*low[3:6], selector)
        require(args[0] == gpu and args[1] == env["TRANSPORT"] + 8, "unexpected PMU transport owner")
        require(words == TRANSPORT_WORDS, f"unexpected transport arguments: {words}")
        requests.append(bytes(cpu.mem_read(args[2], low[3])))
        return transport_status

    functions = {}
    for name, (offset, selector, control) in FUNCTIONS.items():
        require(env["sym"](name) - env["TEXT"] == offset, f"{name}: original symbol moved")
        returns = {}
        frames = set()
        for case, (ready, transport_status) in CASES.items():
            env["pmu_restore"](snapshot)
            env["b"](falcon + READY_OFFSET, ready)
            requests.clear()
            status = call(name, gpu)
            require(len(requests) == ready, f"{name} {case}: unexpected request count")
            require(status == (transport_status if ready else 0), f"{name} {case}: status {status:#x}")
            for request in requests:
                check_request(request, selector, control)
                frames.add(request)
            returns[case] = status
        require(len(frames) == 1, f"{name}: request changed with transport reply")
        functions[name] = {
            "text_offset": f"{offset:#x}",
            "request_hex": frames.pop().hex(),
            "return_status": returns,
        }
    return {
        "original_sha256": env["DIGEST"],
        "chip_hal": "0x23",
        "rm_hal": 2,
        "falcon_ready_offset": f"{READY_OFFSET:#x}",
        "transport": TRANSPORT,
        "transport_words": list(TRANSPORT_WORDS),
        "functions": functions,
    }


def main(argv=None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare the generated report without writing")
    check = parser.parse_args(argv).check
    result = capture()
    write_or_check_json(REPORT, result, check=check)
    print(f"Verified {len(result['functions'])} stock builders across {len(CASES)} cases each.")


if __name__ == "__main__":
    main()
