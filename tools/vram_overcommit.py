#!/usr/bin/env python3
"""What programs get when they want more video memory than the card has.

Stock refuses the allocation. Run this on stock for the baseline, then on a driver that spills or evicts. It fills the
card's memory for a few seconds: other programs, the desktop included, may be refused memory meanwhile.

  vram_overcommit.py [--out FILE] [--only NAME] [--beside CMD [--hold MIB]]

Scenarios: one program alone (cuda, vk, gl), two programs that want 60 % each (cuda+cuda, cuda+vk, vk+cuda, vk+gl,
gl+vk), and with --beside a program that holds 60 % (or --hold) while CMD (a game, llama.cpp) runs. A program alone asks for one
and a half times the card's memory. NVIDIA's OpenGL library is never refused: it places what does not fit in system
memory itself, seen as slow chunks. Spilling can exhaust system RAM. Each helper also needs a 64 MiB scratch
allocation on the GPU before it can fill test chunks. Use a single NVIDIA GPU; all backends must match its UUID.
"""
import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import threading

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group  # noqa: E402

SOURCE = pathlib.Path(__file__).with_suffix(".c")
TIMEOUT = 60  # seconds for one step of a program
COMPILE_TIMEOUT = 120
BESIDE_TIMEOUT = 600  # seconds for a --beside workload
SMI = ["name", "driver_version", "memory.total", "memory.reserved", "memory.used", "memory.free", "pcie.link.gen.max",
       "pcie.link.width.current"]


def output(*cmd):
    return subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=20).stdout


def environment():
    match = re.fullmatch(r"GPU \d+: .* \(UUID: (GPU-[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12})\)",
                         output("nvidia-smi", "-L").strip(), re.I | re.ASCII)
    if not match or match[1][4:] == "00000000-0000-0000-0000-000000000000":
        sys.exit("this test needs exactly one NVIDIA GPU with a UUID")
    gpu = match[1]
    row = output("nvidia-smi", "-i", gpu, f"--query-gpu={','.join(SMI)}", "--format=csv,noheader,nounits")
    env = dict(zip(SMI, (v.strip() for v in row.split(",")), strict=True), uuid=gpu)
    bar1 = output("nvidia-smi", "-i", gpu, "-q", "-d", "MEMORY").split("BAR1 Memory Usage", 1)[1]
    env["bar1_total"] = bar1.split("Total", 1)[1].splitlines()[0].strip(" :")
    env["module"] = pathlib.Path("/proc/driver/nvidia/version").read_text().splitlines()[0]
    env["kernel"] = os.uname().release
    return env


class Program:
    """One vram_overcommit process: filled on return, checked by check(), its memory freed by finish()."""

    def __init__(self, binary, api, seed, limit, gpu):
        cmd = [binary, api, "-w", "-s", str(seed), "-u", gpu[4:].lower().replace("-", "")]
        if limit is not None:
            cmd += ["-l", str(limit)]
        self.process = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            self.result = self.line()
        except BaseException:
            self.stop()
            raise

    def line(self):
        # readline has no timeout: killing the program ends it
        timer = threading.Timer(TIMEOUT, self.process.kill)
        timer.start()
        try:
            text = self.process.stdout.readline()
        finally:
            timer.cancel()
        if not text:
            raise RuntimeError(f"{self.process.args} ended with {self.process.wait(TIMEOUT)}")
        return json.loads(text)

    def go_on(self):
        try:
            self.process.stdin.write("\n")
            self.process.stdin.flush()
        except BrokenPipeError:
            raise RuntimeError(f"{self.process.args} ended with {self.process.wait(TIMEOUT)}") from None

    def check(self):
        self.go_on()
        checked = self.line()
        count = checked.get("bad_chunks") if isinstance(checked, dict) else None
        if type(count) is not int or count < 0 or checked.get("event") != "checked":
            raise RuntimeError("helper did not report a valid data check")
        self.result |= checked
        del self.result["event"]

    def finish(self):
        self.go_on()
        self.result["exit"] = self.process.wait(TIMEOUT)
        return self.result

    def stop(self):
        self.process.kill()
        self.process.wait(TIMEOUT)


def _run_beside(beside, timeout=BESIDE_TIMEOUT):
    return run_process_group(beside, shell=True, stdout=sys.stderr, check=False, timeout=timeout).returncode


def together(binary, apis, limit=None, beside=None, *, gpu):
    """Fills one program after the other, then checks them all while all hold their memory."""
    programs = []
    result = {}
    try:
        for seed, api in enumerate(apis, 1):
            programs.append(Program(binary, api, seed, limit, gpu))
        if beside:
            if not programs[0].result["held_mib"]:
                result["error"] = "skipped --beside: no test chunks held"
            else:
                status = _run_beside(beside)
                result["beside"] = {"command": beside, "exit": status}
        for p in programs:
            p.check()
        result["programs"] = [p.finish() for p in programs]
        return result
    except (OSError, RuntimeError, subprocess.TimeoutExpired, json.JSONDecodeError) as e:
        return {**result, "error": str(e), "programs": [p.result for p in programs]}
    finally:
        for p in programs:
            status = p.process.poll()
            if status is None:
                p.stop()
            else:
                p.result.setdefault("exit", status)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", type=pathlib.Path, help="also write the results as JSON to this file")
    parser.add_argument("--only", help="run the scenario with this name")
    parser.add_argument("--beside", help="foreground shell command; the shell must wait for the workload "
                        "and return its exit status. Memory is checked and released when the shell exits.")
    parser.add_argument("--hold", type=int, help="test chunk limit in MiB for --beside, plus 64 MiB of scratch")
    args = parser.parse_args()
    if args.hold is not None and not 2 <= args.hold <= 1 << 30:
        parser.error("--hold must be between 2 and 1073741824 MiB")

    results = {"environment": environment()}
    print(json.dumps(results["environment"], indent=1))
    limit = int(results["environment"]["memory.total"]) * 6 // 10
    scenarios = {api: ([api],) for api in ("cuda", "vk", "gl")}
    for pair in ("cuda+cuda", "cuda+vk", "vk+cuda", "vk+gl", "gl+vk"):
        scenarios[pair] = (pair.split("+"), limit)
    if args.beside:
        scenarios["beside"] = (["cuda"], limit if args.hold is None else args.hold, args.beside)
    if args.only:
        if args.only not in scenarios:
            parser.error(f"no scenario {args.only}, there are {', '.join(scenarios)}")
        scenarios = {args.only: scenarios[args.only]}

    failed = False
    with tempfile.TemporaryDirectory() as tmp:
        binary = f"{tmp}/vram_overcommit"
        run_process_group(
            ["cc", "-O2", "-Wall", "-Wextra", SOURCE, "-o", binary, "-lcuda", "-lvulkan", "-lEGL", "-lOpenGL"],
            check=True,
            timeout=COMPILE_TIMEOUT,
        )
        for name, scenario in scenarios.items():
            r = results[name] = together(binary, *scenario, gpu=results["environment"]["uuid"])
            failed |= (
                "error" in r
                or any(p["exit"] or p["bad_chunks"] for p in r["programs"])
                or r.get("beside", {}).get("exit", 0) != 0
            )
            print(name, json.dumps(r), flush=True)
    if args.out:
        args.out.write_text(json.dumps(results, indent=1) + "\n")
    return failed


if __name__ == "__main__":
    sys.exit(main())
