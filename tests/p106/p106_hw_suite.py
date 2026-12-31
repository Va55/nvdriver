#!/usr/bin/env python3
"""P106 (GP106) hardware test kit — orchestration, health gate and static plan.

Subcommands:
  plan       Print the full 3-card P106 test matrix (no hardware touched).
  health     Pre-flight safety gate: reports tainted bits, D-state NVIDIA tasks
             and /dev/nvidia* holders (the holder scan is reported, not part of
             ok). Exit 3 on STOP. Never opens a GPU node. baseline and three-card
             additionally require verified absence of holders (exit 3).
  inventory  Read-only sysfs inventory of the NVIDIA GPUs (calls p106_inventory.py).
  offline    Pre-hardware offline gate: `tools/validate_all.sh --offline`, build
             cuda-parity-suite, check the sm_61 PTX, build the RMAPI probe.
  baseline   Stock-driver baseline on P106 cards: nvidia-smi -q -x per card and
             p106_cuda_bench.py (3 runs) via the stock driver, saved as JSON.
  self-test  Fixture checks for the parsers, taint decoder and plan; no hardware.

The live bring-up (VFIO guests, bare-metal swap, CUDA/clocks/3-card stress) is
deliberately operator-driven: the exact commands are in `plan` and
tests/p106/README.md, and every command that opens /dev/nvidia* carries its own
`timeout` and follows docs/GPU_BRINGUP_GUIDE.md.
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import p106_inventory as inv  # noqa: E402  (same directory, stdlib-only helper)

BENCH = HERE / "p106_cuda_bench.py"
NATIVE_PTX = HERE / "native_hello.sm61.ptx"
PARITY_SUITE_SRC = ROOT / "tools/cuda_parity_suite.c"
PARITY_SUITE_BIN = ROOT / "target/hardware-hello/cuda-parity-suite"
PROBE_MANIFEST = ROOT / "src/tools/nv-rs-rmapi-probe/Cargo.toml"
PROBE_TARGET_DIR = ROOT / "target"
PROBE_BIN = PROBE_TARGET_DIR / "debug/nv-rs-rmapi-probe"
REPORT_ROOT = ROOT / "target/p106-hw"

# Linux taint flags (kernel.h). OOT/UNSIGNED are expected while nvidia modules
# are loaded; DIE/MACHINE_CHECK/BAD_PAGE/SOFTLOCKUP are stop conditions.
TAINT_BITS = {
    0: "PROPRIETARY_MODULE", 1: "FORCED_MODULE", 2: "CPU_OUT_OF_SPEC",
    3: "FORCED_RMMOD", 4: "MACHINE_CHECK", 5: "BAD_PAGE", 6: "USER",
    7: "DIE", 8: "OVERRIDDEN_ACPI_TABLE", 9: "WARN", 10: "CRAP",
    11: "FIRMWARE_WORKAROUND", 12: "OOT_MODULE", 13: "UNSIGNED_MODULE",
    14: "SOFTLOCKUP", 15: "LIVEPATCH", 16: "AUX", 17: "RANDSTRUCT", 18: "TEST",
}
FATAL_TAINT_BITS = frozenset({4, 5, 7, 14})

P106_BDFS = ("0000:01:00.0", "0000:02:00.0", "0000:04:00.0")

# SIGTERM is turned into SystemExit so run_cmd and cmd_three_card kill their
# session-isolated child groups. Around child spawn + registration SIGTERM and
# Ctrl-C are deferred so a child created by Popen cannot escape cleanup before it
# is recorded; a pending signal is raised when the outermost window closes.
_TERM_SIGNAL = None
_TERM_DEFERRED = 0


def _on_sigterm(signum, _frame):
    global _TERM_SIGNAL
    if _TERM_DEFERRED:
        _TERM_SIGNAL = signum
        return
    raise _signal_exit(signum)


def _signal_exit(signum) -> BaseException:
    return KeyboardInterrupt() if signum == signal.SIGINT else SystemExit(128 + signum)


class _DeferSigterm:
    def __enter__(self):
        global _TERM_DEFERRED
        _TERM_DEFERRED += 1

    def __exit__(self, *_exc):
        global _TERM_DEFERRED
        _TERM_DEFERRED -= 1
        if not _TERM_DEFERRED:
            raise_pending_sigterm()
        return False


def defer_sigterm() -> _DeferSigterm:
    return _DeferSigterm()


def raise_pending_sigterm() -> None:
    global _TERM_SIGNAL
    if _TERM_SIGNAL is not None:
        signum, _TERM_SIGNAL = _TERM_SIGNAL, None
        raise _signal_exit(signum)


def bench_release_timeout(timeout: int, open_timeout: int, cards: int) -> int:
    """Derived --release-timeout for the benchmark, clamped to its accepted range.

    The benchmark accepts 1..=3600 s; the default three-card configuration
    (120 + 30 * 3 + 60) still produces 270.
    """
    return min(3600, timeout + open_timeout * max(1, cards) + 60)

STAGES = (
    {
        "id": "0-offline",
        "title": "Offline gate — no GPU, quiet tree",
        "when": "before any hardware run, and after every code change",
        "commands": [
            "sh tools/validate_all.sh --offline",
            "python3 tests/p106/p106_hw_suite.py offline --no-gate",
            "python3 tests/p106/p106_hw_suite.py self-test",
        ],
    },
    {
        "id": "1-health+inventory",
        "title": "Health gate and read-only inventory of all three P106 cards",
        "when": "on arrival, stock nvidia bound and healthy",
        "commands": [
            "python3 tests/p106/p106_hw_suite.py health --out target/p106-hw/arrival/health.json",
            "python3 tests/p106/p106_inventory.py --with-smi --out target/p106-hw/arrival/inventory.json",
        ],
    },
    {
        "id": "2-stock-baseline",
        "title": "Stock 580 baseline per card (nvidia-smi XML + 3-run CUDA micro-bench)",
        "when": "stock nvidia bound, all P106 idle, no /dev/nvidia* holders",
        "commands": [
            "# baseline needs root (holder scan is fail-closed): sudo",
            "sudo python3 tests/p106/p106_hw_suite.py baseline --out-dir target/p106-hw/arrival/stock --runs 3",
        ],
    },
    {
        "id": "3-vfio-guest",
        "title": "Per-card disposable VFIO guest: stock arm and nvidia_rs arm",
        "when": "IOMMU groups are isolated; preferred first live bring-up",
        "commands": [
            "sudo python3 tools/vm/run_vfio_guest.py --bdf <BDF> --driver stock --timeout 180 "
            "--cmd 'timeout 15 nvidia-smi && timeout 180 /repo/target/hardware-hello/cuda-parity-suite "
            "/repo/tests/p106/native_hello.sm61.ptx \"$GPU_BDF\"'",
            "sudo python3 tools/vm/run_vfio_guest.py --bdf <BDF> --driver rust --timeout 240 "
            "--modparams 'driver_version=580.178.04' "
            "--cmd 'timeout 15 nvidia-smi && timeout 180 /repo/target/hardware-hello/cuda-parity-suite "
            "/repo/tests/p106/native_hello.sm61.ptx \"$GPU_BDF\"'",
            "sudo python3 tools/vm/run_vfio_guest.py --bdf " + " --bdf ".join(P106_BDFS) +
            " --driver rust --timeout 600 --modparams 'driver_version=580.178.04' "
            "--cmd 'timeout 15 nvidia-smi'",
        ],
    },
    {
        "id": "4-bare-metal-bringup",
        "title": "Bare-metal single-card bring-up and clean unload",
        "when": "only after the VFIO arm passes (or when no IOMMU); one card at a time",
        "commands": [
            "# health gate first: python3 tests/p106/p106_hw_suite.py health (exit 3 = STOP)",
            "# per card BDF: stop nvidia-persistenced, udevadm settle, guard udev exec queue with a"
            " trap that always restarts it, rmmod nvidia_uvm nvidia_drm nvidia_modeset nvidia, then:",
            "sudo insmod kernel-open/nvidia_rs.ko pci_target=<BDF> driver_version=580.178.04 "
            "runtime_engines=1",
            "timeout 15 target/debug/nv-rs-rmapi-probe",
            "grep -c 'nv_rs_gpu_owner\\|bringup note' <(dmesg)  # inspect this run's notes, no oops",
            "# session node from /proc/driver/nvidia/gpus/<BDF>/information 'Device Minor', then:",
            "timeout 90 python3 tools/rmapi_namespace_launcher.py "
            "--gpu-node 0=/dev/nvidia-rs-rmapi-gpu<MINOR> --bdf 0=<BDF> -- "
            "python3 tests/p106/p106_cuda_bench.py --runs 3",
            "timeout 120 python3 tools/rmapi_namespace_launcher.py "
            "--gpu-node 0=/dev/nvidia-rs-rmapi-gpu<MINOR> --bdf 0=<BDF> -- "
            "target/hardware-hello/cuda-parity-suite tests/p106/native_hello.sm61.ptx <BDF>",
            "echo <BDF> | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind; sudo rmmod nvidia_rs",
        ],
    },
    {
        "id": "5-clocks+telemetry",
        "title": "Clock / telemetry parity (P8 idle, P0 boost, MCLK P8<->P0)",
        "when": "nvidia_rs bound with the P106 runtime stack (gp107_pmu_runtime_clock_control=1)",
        "commands": [
            "for f in pstate gpc_clock_mhz mem_clock_mhz in0_input power1_average power1_cap "
            "temp1_input temp1_max temp1_crit temp1_crit_hyst; do "
            "cat /sys/class/hwmon/hwmon*/$f 2>/dev/null; done",
            "# compare against stage 2 stock XML and the P106-090 reference "
            "(P8 405 MHz, P0 ~1874 MHz SM / ~4007 MHz MEM, power cap 75 W)",
            "REA_PYTHON=${REA_PYTHON:-python3} bash tools/gp106/check.sh mclk  # SKIP without oracle",
            "cargo test -p nv-rs-core --lib gp106_mclk",
        ],
    },
    {
        "id": "6-three-card",
        "title": "Three-card matrix: simultaneous load, isolation, stress",
        "when": "all three cards individually pass stages 3-5",
        "commands": [
            "# guest: all three BDFs passed at once (see stage 3 last command)",
            "# bare metal: fresh run directory, node per card resolved from its BDF's",
            "# current 'Device Minor'; opens are sequenced (each card must report its",
            "# open/context via --ready-file before the next launcher starts) and any",
            "# failure/timeout kills every running launcher group and skips remaining",
            "# cards; the verdict needs exactly one passing log per expected BDF:",
            "sudo python3 tests/p106/p106_hw_suite.py three-card --runs 3 "
            "--expect-bdf " + " --expect-bdf ".join(P106_BDFS) + " --open-timeout 30 --timeout 120",
            "# standalone verdict over an explicit directory (default target/p106-hw):",
            "python3 tests/p106/p106_hw_suite.py verdict --dir target/p106-hw/<RUN> --count 3",
            "# per-card boot/teardown cycles and host health after each cycle:",
            "python3 tests/p106/p106_hw_suite.py health",
        ],
    },
    {
        "id": "7-evidence+acceptance",
        "title": "Evidence bundle and acceptance verdict",
        "when": "after all runs; reports keep stock and rust arms separate",
        "commands": [
            "# save logs under reports/p106-hw-<date>/: inventory.json, health.json, stock baseline.json,"
            " VFIO report.json + serial.log per arm, bench logs, hwmon snapshot, dmesg slice",
            "# mark every statement [O] (live P106) / [A] / [D] / [E]; a stock pass is a baseline only",
        ],
    },
)


def sha256_file(path: Path) -> str | None:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()
    except OSError:
        return None


def now_stamp() -> str:
    return time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())


def decode_taint(value: int) -> dict:
    bits = [name for bit, name in TAINT_BITS.items() if value & (1 << bit)]
    fatal = [name for bit, name in TAINT_BITS.items() if bit in FATAL_TAINT_BITS and value & (1 << bit)]
    return {"raw": value, "bits": bits, "fatal": fatal, "ok": not fatal}


def read_taint() -> tuple[int | None, str | None]:
    try:
        return int(Path("/proc/sys/kernel/tainted").read_text().strip()), None
    except (OSError, ValueError) as exc:
        return None, f"{type(exc).__name__}: {exc}"


def d_state_tasks() -> dict:
    """NVIDIA kernel tasks in uninterruptible sleep, exactly as gpu_binding.py checks them."""
    try:
        # -L lists one row per thread: a blocked non-leader NVIDIA worker thread
        # would be missed by `ps -eo` (leader-only).
        result = subprocess.run(["ps", "-eLo", "stat,comm"], capture_output=True, text=True,
                                check=False, timeout=15)
    except (OSError, subprocess.SubprocessError) as exc:
        return {"ok": False, "error": f"{type(exc).__name__}: {exc}", "tasks": []}
    if result.returncode != 0:
        return {"ok": False, "error": result.stderr.strip() or f"ps exit {result.returncode}", "tasks": []}
    tasks = []
    for line in result.stdout.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and parts[0].startswith("D") and ("nv_open_q" in parts[1] or "nvidia" in parts[1]):
            tasks.append(line.strip())
    return {"ok": True, "tasks": tasks}


def holders_check(dev_root: Path = Path("/dev"), euid: int | None = None) -> dict:
    euid = os.geteuid() if euid is None else euid
    paths = sorted(set(
        glob.glob(str(dev_root / "nvidia*")) + glob.glob(str(dev_root / "dri/card*"))
        + glob.glob(str(dev_root / "dri/renderD*"))
        + glob.glob(str(dev_root / "nvidia-caps/*"))
    ))
    if not paths:
        return {"verified": True, "has_holders": False, "paths": [], "rc": None, "detail": "no device nodes"}
    if euid != 0:
        return {"verified": False, "has_holders": None, "paths": paths, "rc": None,
                "detail": "root required: sudo fuser -v /dev/nvidia* /dev/dri/card* /dev/dri/renderD*"}
    try:
        result = subprocess.run(["fuser", *paths], capture_output=True, text=True, check=False, timeout=15)
    except (OSError, subprocess.SubprocessError) as exc:
        return {"verified": False, "has_holders": None, "paths": paths, "rc": None,
                "detail": f"{type(exc).__name__}: {exc}"}
    detail = (result.stdout + result.stderr).strip()[:2000]
    stderr_note = result.stderr.strip()
    if result.returncode == 0:
        return {"verified": True, "has_holders": True, "paths": paths,
                "rc": result.returncode, "detail": detail}
    if result.returncode == 1 and not stderr_note:
        # psmisc fuser also exits 1 with "Cannot stat ..." on stderr when a path
        # cannot be examined (e.g. a node removed between globbing and the probe,
        # or a dangling symlink held open through a stale fd). Only a silent exit 1
        # is verified absence; any diagnostic leaves the scan incomplete.
        return {"verified": True, "has_holders": False, "paths": paths,
                "rc": result.returncode, "detail": detail}
    return {"verified": False, "has_holders": None, "paths": paths, "rc": result.returncode,
            "detail": detail or f"fuser exit {result.returncode}"}


def health_report() -> dict:
    taint_raw, taint_err = read_taint()
    taint = decode_taint(taint_raw) if taint_raw is not None else {
        "raw": None, "bits": [], "fatal": [], "ok": False}
    if taint_err:
        taint["error"] = taint_err
    d_state = d_state_tasks()
    holders = holders_check()
    ok = bool(taint.get("ok") and d_state.get("ok") and not d_state.get("tasks"))
    safe_to_swap = bool(ok and holders.get("verified") and not holders.get("has_holders")
                        and not Path("/sys/module/nvidia_rs").exists())
    return {
        "schema": "p106-hw-health-v1",
        "generated_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "taint": taint,
        "d_state": d_state,
        "holders": holders,
        "nvidia_rs_loaded": Path("/sys/module/nvidia_rs").exists(),
        "ok": ok,
        "safe_to_swap": safe_to_swap,
    }


def parse_validate_all_output(text: str) -> dict:
    passed, failed, skipped = [], [], []
    for line in text.splitlines():
        m = re.match(r"^(PASS|FAIL|SKIP) (\S+)", line)
        if not m:
            continue
        (passed if m.group(1) == "PASS" else failed if m.group(1) == "FAIL" else skipped).append(m.group(2))
    return {"passed": passed, "failed": failed, "skipped": skipped}


def parse_last_json(stdout: str) -> dict | None:
    for line in reversed(stdout.strip().splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if isinstance(value, dict):
                return value
    return None


def _decode_output(value) -> str:
    """Decode captured process output: `TimeoutExpired.stdout/stderr` may be bytes
    even when the child was opened with `text=True`, so never return them raw."""
    if value is None:
        return ""
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="replace")
    return value


def run_cmd(cmd: list[str], timeout: int, cwd: Path = ROOT, env: dict | None = None) -> dict:
    started = time.monotonic()
    proc = None
    try:
        # Own process group: on timeout the whole group must die, not just the
        # direct child (cargo/shell children would keep running and writing).
        with defer_sigterm():
            proc = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, env=env, start_new_session=True)
    except OSError as exc:
        return {"command": cmd, "rc": None, "stdout": "", "stderr": f"{type(exc).__name__}: {exc}",
                "timed_out": False, "seconds": round(time.monotonic() - started, 1)}
    except BaseException as exc:
        # A pending signal surfaced right after Popen: reap the session child, then
        # report Ctrl-C like one during the run (rc=130) and propagate any other exit.
        if proc is not None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
            try:
                proc.communicate(timeout=10)
            except Exception:
                proc.kill()
        if isinstance(exc, KeyboardInterrupt):
            return {"command": cmd, "rc": 130, "stdout": "", "stderr": "", "timed_out": False,
                    "interrupted": True, "seconds": round(time.monotonic() - started, 1)}
        raise
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
        return {"command": cmd, "rc": proc.returncode, "stdout": stdout or "",
                "stderr": stderr or "", "timed_out": False,
                "seconds": round(time.monotonic() - started, 1)}
    except subprocess.TimeoutExpired as exc:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            stdout, stderr = proc.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = None, None
        return {"command": cmd, "rc": None,
                "stdout": _decode_output(stdout if stdout is not None else exc.stdout),
                "stderr": _decode_output(stderr if stderr is not None else exc.stderr),
                "timed_out": True, "seconds": round(time.monotonic() - started, 1)}
    except KeyboardInterrupt:
        # Terminal interrupt: the child runs in its own session (outside the
        # terminal's foreground group), so the runner must kill the whole group
        # and reap it here; report the command as interrupted (rc=130) so the
        # caller stops the hardware session and still writes its partial report.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            stdout, stderr = proc.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = None, None
        return {"command": cmd, "rc": 130, "stdout": _decode_output(stdout),
                "stderr": _decode_output(stderr), "timed_out": False, "interrupted": True,
                "seconds": round(time.monotonic() - started, 1)}
    except BaseException:
        # Any other abort (SystemExit): never leave the session-isolated child
        # group running unsupervised.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            proc.communicate(timeout=10)
        except Exception:
            proc.kill()
        raise


def cmd_plan(args) -> int:
    if args.json:
        print(json.dumps({"stages": STAGES, "root": str(ROOT)}, indent=2))
        return 0
    print(f"P106 hardware test plan ({ROOT})")
    for stage in STAGES:
        print(f"\n== {stage['id']}: {stage['title']}")
        print(f"   when: {stage['when']}")
        for command in stage["commands"]:
            print(f"   $ {command}")
    print("\nFull notes and stop conditions: tests/p106/README.md")
    return 0


def cmd_health(args) -> int:
    report = health_report()
    out = Path(args.out) if args.out else REPORT_ROOT / "latest/health.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        t = report["taint"]
        print(f"taint: {t['raw']} {', '.join(t['bits']) or '(none)'} fatal={t['fatal'] or 'none'}")
        print(f"D-state NVIDIA tasks: {report['d_state'].get('tasks') or 'none'}")
        h = report["holders"]
        print(f"/dev/nvidia* holders: verified={h['verified']} has_holders={h['has_holders']} "
              f"({h.get('detail') or 'ok'})")
        print(f"nvidia_rs loaded: {report['nvidia_rs_loaded']}")
        print(f"HEALTH: {'OK' if report['ok'] else 'STOP'}  safe_to_swap={report['safe_to_swap']}")
    return 0 if report["ok"] else 3


def cmd_inventory(args) -> int:
    report = inv.collect(with_smi=args.with_smi, lspci=not args.no_lspci)
    out = Path(args.out) if args.out else REPORT_ROOT / now_stamp() / "inventory.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    smi_error = inv.smi_failure(report)
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(inv.format_summary(report))
        print(f"inventory written: {out}")
    if smi_error:
        print(f"STOP: {smi_error}", file=sys.stderr)
        return 1
    return 0


def cmd_offline(args) -> int:
    stamp = args.stamp or now_stamp()
    out_dir = REPORT_ROOT / stamp
    out_dir.mkdir(parents=True, exist_ok=True)
    report: dict = {"schema": "p106-hw-offline-v1", "generated_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    ok = True

    def save(passed: bool) -> None:
        report["passed"] = bool(passed)
        (out_dir / "offline.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    def stop_interrupted(result: dict) -> bool:
        if not result.get("interrupted"):
            return False
        report["interrupted"] = True
        print("INTERRUPTED: partial offline report written", file=sys.stderr)
        save(False)
        return True

    if not args.no_gate:
        gate = run_cmd(["bash", "tools/validate_all.sh", "--offline"], timeout=args.gate_timeout)
        (out_dir / "validate_all_offline.log").write_text(
            gate["stdout"] + "\n--- stderr ---\n" + gate["stderr"], encoding="utf-8")
        parsed = parse_validate_all_output(gate["stdout"])
        gate_ok = gate["rc"] == 0 and not gate["timed_out"]
        report["gate"] = {"rc": gate["rc"], "timed_out": gate["timed_out"],
                          "seconds": gate["seconds"], "counts": {k: len(v) for k, v in parsed.items()},
                          "failed": parsed["failed"], "skipped": parsed["skipped"], "ok": gate_ok}
        ok &= gate_ok
        print(f"validate_all --offline: rc={gate['rc']} pass={len(parsed['passed'])} "
              f"fail={len(parsed['failed'])} skip={len(parsed['skipped'])}")
        if stop_interrupted(gate):
            return 130
    else:
        report["gate"] = {"skipped_by_flag": True, "ok": True}

    suite = {"src": str(PARITY_SUITE_SRC), "bin": str(PARITY_SUITE_BIN), "ok": False}
    if args.no_build:
        suite["skipped_by_flag"] = True
        suite["ok"] = PARITY_SUITE_BIN.is_file()
    elif PARITY_SUITE_SRC.is_file():
        PARITY_SUITE_BIN.parent.mkdir(parents=True, exist_ok=True)
        build = run_cmd(["cc", "-O2", "-Wall", "-Wextra", str(PARITY_SUITE_SRC), "-ldl",
                         "-o", str(PARITY_SUITE_BIN)], timeout=120)
        suite.update({"rc": build["rc"], "stderr": build["stderr"][-2000:], "ok": build["rc"] == 0})
        if build.get("interrupted"):
            report["parity_suite"] = suite
            stop_interrupted(build)
            return 130
    else:
        suite["error"] = "missing tools/cuda_parity_suite.c"
    suite["sha256"] = sha256_file(PARITY_SUITE_BIN)
    report["parity_suite"] = suite
    ok &= suite["ok"]
    print(f"cuda-parity-suite build: ok={suite['ok']} sha256={suite.get('sha256')}")

    ptx = {"path": str(NATIVE_PTX), "ok": False}
    ptx_text = inv.read_text(NATIVE_PTX) or ""
    # Keep this PTX check local so this command works without p106_cuda_bench.py.
    directives = re.sub(r"//[^\n]*|/\*[\s\S]*?\*/", " ", ptx_text)
    targets = re.findall(r"(?m)^[ \t]*\.target[ \t]+([^,\s]+)", directives)
    ptx["ok"] = targets == ["sm_61"] and bool(re.search(
        r"(?m)^[ \t]*(?:\.visible[ \t]+)?\.entry[ \t]+native_hello\s*\([^()]*\)\s*\{",
        directives,
    ))
    ptx["sha256"] = sha256_file(NATIVE_PTX)
    report["native_ptx"] = ptx
    ok &= ptx["ok"]
    print(f"native_hello.sm61.ptx: ok={ptx['ok']} sha256={ptx.get('sha256')}")

    probe = {"manifest": str(PROBE_MANIFEST), "ok": None}
    if PROBE_MANIFEST.is_file():
        build = run_cmd(
            ["cargo", "build", "-p", "nv-rs-rmapi-probe", "--target-dir", str(PROBE_TARGET_DIR),
             "--message-format=json-render-diagnostics"],
            timeout=args.probe_timeout,
        )
        reported_probe = False
        if build["rc"] == 0:
            for line in build["stdout"].splitlines():
                if not line.startswith("{"):
                    continue
                message = json.loads(line)
                if message.get("reason") == "compiler-artifact" and message.get("executable"):
                    if Path(message["executable"]).resolve() == PROBE_BIN.resolve():
                        reported_probe = True
                        break
        probe.update({"rc": build["rc"], "timed_out": build["timed_out"],
                      "stderr": build["stderr"][-2000:], "binary": str(PROBE_BIN),
                      "ok": reported_probe and PROBE_BIN.is_file()})
        if build["rc"] == 0 and not probe["ok"]:
            probe["status"] = (
                f"Cargo did not produce {PROBE_BIN}; use the default host target "
                "(check CARGO_BUILD_TARGET and build.target)."
            )
        if probe["ok"] is False:
            ok = False
        if build.get("interrupted"):
            report["rmapi_probe"] = probe
            stop_interrupted(build)
            return 130
    else:
        probe["status"] = "absent (probe crate not in this tree)"
    report["rmapi_probe"] = probe
    print(f"nv-rs-rmapi-probe: {probe.get('status') or ('ok=' + str(probe['ok']))}")

    save(ok)
    print(f"OFFLINE: {'PASS' if ok else 'FAIL'} ({out_dir / 'offline.json'})")
    return 0 if ok else 1


def cmd_baseline(args) -> int:
    health = health_report()
    if not health["ok"]:
        print("STOP: health gate failed (run `p106_hw_suite.py health`)", file=sys.stderr)
        return 3
    if Path("/sys/module/nvidia_rs").exists():
        print("STOP: nvidia_rs is loaded; baseline needs the stock nvidia driver", file=sys.stderr)
        return 3
    # Stage 2 needs an idle host: /dev/nvidia* holders must be verified absent
    # (holder state is not part of health["ok"], so gate on it explicitly).
    holders = health["holders"]
    if not (holders.get("verified") and holders.get("has_holders") is False):
        print("STOP: /dev/nvidia* holders not verified absent "
              f"(verified={holders.get('verified')} has_holders={holders.get('has_holders')}); "
              "the stock baseline needs an idle host", file=sys.stderr)
        return 3
    requested = [inv.normalize_bdf(b) for b in args.bdf] if args.bdf else None
    if requested is not None and any(b is None for b in requested):
        print("STOP: invalid --bdf", file=sys.stderr)
        return 2
    if requested is not None:
        requested = list(dict.fromkeys(requested))
    # The explicit card selection also filters the first live operation: the
    # inventory's nvidia-smi query is limited to the requested BDFs.
    inventory = inv.collect(with_smi=True, lspci=False, smi_bdfs=requested)
    by_bdf = {g["bdf"]: g for g in inventory["gpus"]}
    bdfs = requested if requested is not None else list(inventory["p106_cards"])
    if not bdfs:
        print("STOP: no P106 cards found (10de:1c09 / 10de:1c07)", file=sys.stderr)
        return 2
    out_dir = Path(args.out_dir) if args.out_dir else REPORT_ROOT / now_stamp() / "baseline-stock"
    out_dir.mkdir(parents=True, exist_ok=True)
    smi_rows = inventory.get("smi", {}).get("by_bdf", {})
    report: dict = {
        "schema": "p106-hw-stock-baseline-v1",
        "generated_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "health": health,
        "cards": {},
    }
    passed = True
    # AGENTS.md: a timeout/failure is a stop signal — after a failed XML query or
    # benchmark no further GPU command is issued (same card or next card); the
    # partial report is still written.
    stopped_after = None
    for bdf in bdfs:
        card = by_bdf.get(bdf)
        entry: dict = {"bdf": bdf}
        report["cards"][bdf] = entry
        if stopped_after is not None:
            entry["skipped"] = f"hardware session stopped after: {stopped_after}"
            passed = False
            continue
        if card is None or card.get("driver") != "nvidia":
            entry["error"] = f"card not bound to stock nvidia (driver={card.get('driver') if card else 'absent'})"
            passed = False
            print(f"{bdf}: STOP {entry['error']}")
            continue
        smi = smi_rows.get(bdf)
        if not smi or not smi.get("uuid"):
            entry["error"] = "nvidia-smi did not list this card with a UUID"
            passed = False
            print(f"{bdf}: STOP {entry['error']}")
            continue
        entry["smi"] = smi
        xml = run_cmd(["nvidia-smi", "-i", smi["uuid"], "-q", "-x"], timeout=30)
        (out_dir / f"{bdf}-smi.xml").write_text(xml["stdout"] or xml["stderr"], encoding="utf-8")
        entry["smi_xml"] = {"rc": xml["rc"], "timed_out": xml["timed_out"],
                            "bytes": len(xml["stdout"] or ""), "ok": xml["rc"] == 0 and not xml["timed_out"]}
        if xml.get("interrupted"):
            report["interrupted"] = True
        if not entry["smi_xml"]["ok"]:
            passed = False
            stopped_after = (f"{bdf}: nvidia-smi -q -x failed "
                             f"(rc={xml['rc']}, timed_out={xml['timed_out']})")
            entry["stopped_after"] = stopped_after
            print(f"{bdf}: STOP nvidia-smi -q -x failed; bench and remaining cards skipped")
            continue
        bench_passed = None
        if not args.no_bench:
            bench = run_cmd([sys.executable, str(BENCH), "--bdf", bdf, "--runs", str(args.runs)],
                            timeout=args.bench_timeout)
            (out_dir / f"{bdf}-bench.log").write_text(
                bench["stdout"] + "\n--- stderr ---\n" + bench["stderr"], encoding="utf-8")
            parsed = parse_last_json(bench["stdout"])
            entry["bench"] = {"rc": bench["rc"], "timed_out": bench["timed_out"],
                              "seconds": bench["seconds"], "passed": bool(parsed and parsed.get("passed")),
                              "result": parsed}
            if bench.get("interrupted"):
                report["interrupted"] = True
            bench_passed = entry["bench"]["passed"]
            if not (bench["rc"] == 0 and not bench["timed_out"] and parsed
                    and parsed.get("passed") and parsed.get("bdf_verified")):
                passed = False
                stopped_after = (f"{bdf}: bench failed (rc={bench['rc']}, "
                                 f"timed_out={bench['timed_out']})")
                entry["stopped_after"] = stopped_after
                print(f"{bdf}: STOP bench failed; remaining cards skipped")
                continue
        print(f"{bdf}: smi_xml_ok={entry['smi_xml']['ok']} "
              f"bench={bench_passed} uuid={smi['uuid']}")
    if stopped_after is not None:
        report["stopped_after"] = stopped_after
    report["passed"] = passed
    (out_dir / "baseline.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"BASELINE: {'PASS' if passed else 'FAIL'} ({out_dir / 'baseline.json'})")
    if report.get("interrupted"):
        print("INTERRUPTED: partial report written", file=sys.stderr)
        return 130
    return 0 if passed else 1


def positive_int(text: str) -> int:
    """argparse type: an integer >= 1 (--count 0 would pass vacuously)."""
    try:
        value = int(text)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"not an integer: {text!r}") from exc
    if value < 1:
        raise argparse.ArgumentTypeError(f"must be >= 1 (got {value})")
    return value


def verdict_from_dir(log_dir: Path, count: int, pattern: str = "card-*.log",
                     expect_bdf: list[str] | None = None) -> dict:
    """Aggregate per-card bench JSON logs into a verdict report.

    Every matched log must carry a benchmark JSON result: a matched log without
    one (a failed or timed-out attempt) is a problem, never silently dropped, so
    three older passing logs cannot hide a failed current card. The directory
    must match exactly `count` logs, each `passed: true` with a verified BDF
    readback (`bdf_verified`), `count` distinct BDFs and UUIDs and - when
    `expect_bdf` is given - exactly that BDF set. A fresh output directory per run
    (see `three-card`) keeps an interrupted run from mixing old and new logs.

    This establishes enumeration, per-card launches and each card's own data
    checks; it does not by itself prove per-card memory/context isolation between
    cards (a cross-card leak would surface as a bench data mismatch, see
    tests/p106/README.md).
    """
    files = sorted(log_dir.glob(pattern)) if log_dir.is_dir() else []
    results: list[dict] = []
    problems: list[str] = []
    if count < 1:
        problems.append(f"--count must be >= 1 (got {count})")
    expected = sorted(b.lower() for b in (expect_bdf or []))
    for path in files:
        parsed = parse_last_json(path.read_text(encoding="utf-8", errors="replace"))
        if parsed is None:
            problems.append(f"{path}: matched log has no benchmark JSON result")
        else:
            results.append({"log": str(path), **parsed})
    if len(files) != count:
        problems.append(f"{len(files)} matched logs in {log_dir}, expected exactly {count}")
    bdfs, uuids = set(), set()
    for entry in results:
        if not entry.get("passed"):
            problems.append(f"{entry['log']}: passed={entry.get('passed')}")
        if not entry.get("bdf_verified"):
            problems.append(f"{entry['log']}: bdf_verified={entry.get('bdf_verified')}")
        if not entry.get("uuid"):
            problems.append(f"{entry['log']}: uuid missing")
        for key, bucket in (("bdf", bdfs), ("uuid", uuids)):
            value = (entry.get(key) or "").lower()
            if value and value in bucket:
                problems.append(f"{entry['log']}: duplicate {key} {value}")
            if value:
                bucket.add(value)
    if expected and bdfs != set(expected):
        problems.append(f"BDF set {sorted(bdfs)} does not match expected {expected}")
    ok = (count >= 1 and not problems and len(files) == count
          and len(bdfs) == count and len(uuids) == count
          and (not expected or bdfs == set(expected)))
    return {
        "schema": "p106-hw-three-card-verdict-v1",
        "dir": str(log_dir),
        "expected": count,
        "expected_bdfs": expected,
        "matched_logs": len(files),
        "cards": [{k: entry.get(k) for k in (
            "log", "passed", "bdf", "bdf_verified", "uuid", "d2d_verified",
            "memset_verified", "fma_nonzero", "fma_finite", "release_observed")} for entry in results],
        "bdfs": sorted(bdfs),
        "uuids": sorted(uuids),
        "problems": problems,
        "passed": ok,
    }


def cmd_verdict(args) -> int:
    report = verdict_from_dir(Path(args.dir), args.count, args.pattern,
                              getattr(args, "expect_bdf", None))
    print(json.dumps(report, indent=2, sort_keys=True))
    print(f"VERDICT: {'PASS' if report['passed'] else 'FAIL'}")
    return 0 if report["passed"] else 1


def device_minor_for_bdf(bdf: str, proc_root: Path = Path("/proc")) -> int | None:
    """The card's current nvidia_rs character-device minor from the driver's
    /proc/driver/nvidia/gpus/<BDF>/information ('Device Minor: <n>'). The minor
    line may be tab/space padded, so it is parsed, never treated as shell text."""
    try:
        text = (proc_root / "driver/nvidia/gpus" / bdf / "information").read_text(encoding="utf-8")
    except OSError:
        return None
    for line in text.splitlines():
        if "Device Minor" in line:
            _, _, value = line.partition(":")
            value = value.strip()
            if value.isdigit():
                return int(value)
    return None


def cmd_three_card(args) -> int:
    """Run the per-card benchmarks concurrently behind one namespace launcher
    each while enforcing the host-wide stop rule between GPU opens.

    Nodes are resolved from each card's BDF (`Device Minor`), never positional.
    A card's launcher is started only after the previous card's bench wrote its
    `--ready-file`; the bench then holds its live CUDA context until the runner
    writes that card's `--release-file`, which happens only once every card
    reported ready and every launcher is still alive. If a launcher fails or
    its open does not report within `--open-timeout`, every running launcher
    group is killed and no further card is opened. A fresh `--out-dir` is
    required (a new timestamped directory by default), the run requires
    verified absence of `/dev/nvidia*` holders, and the verdict needs exactly
    one passing log per expected BDF with distinct BDFs and UUIDs, each
    reporting the release handshake (`release_observed`). All launchers share
    one fixed post-open deadline, and the run fails if a card is no longer open
    when the last card reports ready.
    """
    health = health_report()
    if not health["ok"]:
        print("STOP: health gate failed (run `p106_hw_suite.py health`)", file=sys.stderr)
        return 3
    holders = health["holders"]
    if not (holders.get("verified") and holders.get("has_holders") is False):
        print("STOP: /dev/nvidia* holders not verified absent "
              f"(verified={holders.get('verified')} has_holders={holders.get('has_holders')}); "
              "three-card needs an idle host", file=sys.stderr)
        return 3
    if args.expect_bdf:
        bdfs = [b.lower() for b in args.expect_bdf]
    else:
        inventory = inv.collect(with_smi=False, lspci=False)
        bdfs = list(inventory["p106_cards"])
    if len(bdfs) < 2:
        print("STOP: need at least two P106 cards for the three-card matrix", file=sys.stderr)
        return 2
    if len(set(bdfs)) != len(bdfs):
        print("STOP: duplicate --expect-bdf values", file=sys.stderr)
        return 2
    release_timeout = bench_release_timeout(args.timeout, args.open_timeout, len(bdfs))
    if not 1 <= release_timeout <= 3600:
        print(f"STOP: derived --release-timeout {release_timeout} is outside 1..=3600",
              file=sys.stderr)
        return 2
    out_dir = (Path(args.out_dir) if args.out_dir else REPORT_ROOT / now_stamp() / "three-card").resolve()
    try:
        out_dir.mkdir(parents=True, exist_ok=False)
    except FileExistsError:
        print(f"STOP: output directory already exists: {out_dir} "
              "(use a fresh --out-dir)", file=sys.stderr)
        return 2
    nodes: dict[str, str] = {}
    for bdf in bdfs:
        minor = device_minor_for_bdf(bdf)
        if minor is None:
            print(f"STOP: no 'Device Minor' for {bdf} under /proc/driver/nvidia/gpus "
                  "(is the nvidia_rs driver bound?)", file=sys.stderr)
            return 3
        nodes[bdf] = f"/dev/nvidia-rs-rmapi-gpu{minor}"
    report: dict = {
        "schema": "p106-hw-three-card-v1",
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "bdfs": bdfs,
        "nodes": nodes,
        "health": health,
        "cards": {},
        "overlap_established": None,
        "passed": False,
    }
    procs: list[tuple[str, subprocess.Popen, object]] = []
    launcher = ROOT / "tools/rmapi_namespace_launcher.py"
    launched_all = True
    all_rc_ok = False
    overlap_established = None
    stop_reason = None
    interrupted = False
    run_deadline = None

    def kill_group(proc: subprocess.Popen) -> None:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass

    try:
        for bdf in bdfs:
            entry: dict = {"bdf": bdf, "node": nodes[bdf]}
            report["cards"][bdf] = entry
            if not launched_all:
                entry["skipped"] = "hardware session stopped before this card's open"
                continue
            # Check every already-started launcher before opening another card.
            failed_prior = None
            for pbdf, pproc, _ in procs:
                rc = pproc.poll()
                if rc is not None:
                    failed_prior = (pbdf, rc)
                    break
            if failed_prior is not None:
                pbdf, rc = failed_prior
                stop_reason = f"{pbdf}: launcher exited rc={rc} before all cards were open"
                report["cards"][pbdf].setdefault("error", stop_reason)
                entry["skipped"] = f"hardware session stopped after: {stop_reason}"
                launched_all = False
                for _, pproc, _ in procs:
                    kill_group(pproc)
                continue
            ready = out_dir / f"card-{bdf}.ready"
            release = out_dir / f"card-{bdf}.release"
            log_path = out_dir / f"card-{bdf}.log"
            cmd = [sys.executable, str(launcher),
                   "--gpu-node", f"0={nodes[bdf]}", "--bdf", f"0={bdf}", "--",
                   sys.executable, str(BENCH), "--bdf", bdf, "--runs", str(args.runs),
                   "--ready-file", str(ready), "--release-file", str(release),
                   "--release-timeout", str(release_timeout)]
            log = log_path.open("w", encoding="utf-8")
            started = time.monotonic()
            try:
                # Register the child in `procs` before a deferred signal can
                # exit: the finally cleanup must see every spawned pid.
                with defer_sigterm():
                    proc = subprocess.Popen(cmd, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT,
                                            start_new_session=True)
                    procs.append((bdf, proc, log))
                    entry["pid"] = proc.pid
            except OSError as exc:
                log.close()
                entry["error"] = f"cannot start launcher: {type(exc).__name__}: {exc}"
                stop_reason = entry["error"]
                launched_all = False
                for _, pproc, _ in procs:
                    kill_group(pproc)
                continue
            except SystemExit:
                raise
            open_deadline = started + args.open_timeout
            while not ready.exists() and time.monotonic() < open_deadline:
                failed = None
                for pbdf, pproc, _ in procs:
                    rc = pproc.poll()
                    if rc is not None and not (out_dir / f"card-{pbdf}.ready").exists():
                        failed = (pbdf, rc)
                        break
                if failed is not None:
                    pbdf, rc = failed
                    stop_reason = f"{pbdf}: launcher exited rc={rc} before the card reported open"
                    report["cards"][pbdf].setdefault("error", stop_reason)
                    entry["error"] = f"hardware session stopped after: {stop_reason}"
                    launched_all = False
                    for _, pproc, _ in procs:
                        kill_group(pproc)
                    break
                time.sleep(0.2)
            if not launched_all:
                continue
            if not ready.exists():
                rc = proc.poll()
                if rc is None:
                    # Open did not report within the bound (possibly wedged in the
                    # kernel): kill the group and open no further card.
                    kill_group(proc)
                    entry["error"] = f"no open reported within {args.open_timeout}s"
                else:
                    entry["error"] = f"launcher exited rc={rc} before the card reported open"
                stop_reason = entry["error"]
                launched_all = False
                for _, pproc, _ in procs:
                    kill_group(pproc)
                continue
        if launched_all and procs:
            # Stage 6 is a simultaneous-load test: every card must still be open
            # once the last one reports ready, otherwise success would not prove
            # concurrent execution. Each bench holds its live CUDA context until
            # it sees its release file, so liveness here is a live context;
            # release is written only after this check.
            overlap_established = all(proc.poll() is None for _, proc, _ in procs)
            if not overlap_established:
                stop_reason = "not all launchers remained open concurrently after the last card opened"
                report["overlap_error"] = stop_reason
                launched_all = False
            else:
                try:
                    for pbdf, _, _ in procs:
                        (out_dir / f"card-{pbdf}.release").write_text("1\n", encoding="utf-8")
                except OSError as exc:
                    stop_reason = f"cannot write release handshake: {exc}"
                    launched_all = False
            run_deadline = time.monotonic() + args.timeout
        all_rc_ok = launched_all
        for bdf, proc, _ in procs:
            entry = report["cards"][bdf]
            entry.setdefault("timed_out", False)
            if not launched_all:
                kill_group(proc)
                try:
                    proc.wait(timeout=10)
                except Exception:
                    pass
                entry["rc"] = proc.poll()
                all_rc_ok = False
                continue
            # One fixed deadline for all launchers: an earlier wait must not
            # grant a later launcher a fresh full timeout.
            remaining = max(0.0, (run_deadline or time.monotonic()) - time.monotonic())
            try:
                rc = proc.wait(timeout=remaining)
            except subprocess.TimeoutExpired:
                kill_group(proc)
                try:
                    rc = proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    rc = None
                entry["timed_out"] = True
                stop_reason = stop_reason or f"{bdf}: launcher timed out"
            entry["rc"] = rc
            if rc != 0 or entry["timed_out"]:
                all_rc_ok = False
                stop_reason = stop_reason or f"{bdf}: launcher failed (rc={rc})"
    except KeyboardInterrupt:
        interrupted = True
        launched_all = False
        all_rc_ok = False
        stop_reason = "interrupted (Ctrl-C)"
    finally:
        for _, proc, log in procs:
            kill_group(proc)
            try:
                proc.wait(timeout=10)
            except Exception:
                pass
            try:
                log.close()
            except Exception:
                pass
    verdict = verdict_from_dir(out_dir, len(bdfs), "card-*.log", bdfs)
    report["verdict"] = verdict
    # A live context at the overlap check is only proven when every card's
    # bench then acknowledges the release handshake it received afterwards.
    release_ok = bool(verdict["cards"]) and all(
        entry.get("release_observed") for entry in verdict["cards"])
    report["release_observed"] = release_ok
    report["overlap_established"] = bool(overlap_established and release_ok)
    if stop_reason:
        report["stopped_after"] = stop_reason
    if interrupted:
        report["interrupted"] = True
    report["passed"] = bool(not interrupted and launched_all and all_rc_ok
                            and report["overlap_established"] is True and verdict["passed"])
    report["verdict"]["launch_ok"] = bool(not interrupted and launched_all and all_rc_ok)
    report["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    (out_dir / "three-card.json").write_text(
        json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2, sort_keys=True))
    print(f"THREE-CARD: {'PASS' if report['passed'] else 'FAIL'} ({out_dir / 'three-card.json'})")
    if interrupted:
        print("INTERRUPTED: partial report written", file=sys.stderr)
        return 130
    return 0 if report["passed"] else 1

def self_test() -> int:
    checks = 0

    def check(cond: bool, message: str) -> None:
        nonlocal checks
        checks += 1
        if not cond:
            raise AssertionError(message)

    t = decode_taint(12288)
    check(t["bits"] == ["OOT_MODULE", "UNSIGNED_MODULE"], t)
    check(t["ok"] and not t["fatal"], "OOT+UNSIGNED must not be fatal")
    die = decode_taint(1 << 7)
    check(die["ok"] is False and die["fatal"] == ["DIE"], die)
    mce = decode_taint((1 << 4) | (1 << 12))
    check(mce["fatal"] == ["MACHINE_CHECK"], mce)
    check(decode_taint(0)["ok"], "clean taint")

    text = ("PASS fmt\nPASS clippy\nFAIL modules\ntest result: 1 failed\nSKIP gp106_oracles\n"
            "PASS test\n")
    parsed = parse_validate_all_output(text)
    check(parsed == {"passed": ["fmt", "clippy", "test"], "failed": ["modules"],
                     "skipped": ["gp106_oracles"]}, parsed)

    b = parse_last_json('progress\n{"passed": true, "d2d_gbps": 79.53}\n')
    check(b == {"passed": True, "d2d_gbps": 79.53}, b)
    check(parse_last_json("no json here") is None, "missing json")
    check(parse_last_json('{"passed": false}\n') == {"passed": False}, "failed json")

    ids = {s["id"] for s in STAGES}
    check({"0-offline", "1-health+inventory", "2-stock-baseline", "3-vfio-guest",
           "4-bare-metal-bringup", "5-clocks+telemetry", "6-three-card", "7-evidence+acceptance"} <= ids, ids)
    all_cmds = "\n".join(c for s in STAGES for c in s["commands"])
    for needle in ("p106_inventory.py", "run_vfio_guest.py", "p106_cuda_bench.py",
                   "native_hello.sm61.ptx", "nv-rs-rmapi-probe", "--bdf " + P106_BDFS[0]):
        check(needle in all_cmds, f"plan is missing {needle!r}")
    check(NATIVE_PTX.is_file() and (inv.read_text(NATIVE_PTX) or "").count(".target sm_61") == 1, "ptx file")

    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        empty_dev = Path(tmp) / "dev"
        empty_dev.mkdir()
        h = holders_check(dev_root=empty_dev, euid=1000)
        check(h["verified"] and h["has_holders"] is False, h)

        # run_cmd: timeout returns decoded strings and kills the child's group.
        timed = run_cmd(["bash", "-c", "echo partial; sleep 30"], timeout=1, cwd=Path(tmp))
        check(timed["timed_out"] is True and isinstance(timed["stdout"], str)
              and isinstance(timed["stderr"], str), timed)
        check(_decode_output(b"raw") == "raw" and _decode_output(None) == ""
              and _decode_output("text") == "text", "decode output")

        from unittest import mock
        # holders_check fixture: an explicit fuser exit 1 with stderr ("Cannot
        # stat ...") is NOT verified absence; a silent exit 1 is.
        one_dev = Path(tmp) / "dev1"
        one_dev.mkdir()
        (one_dev / "nvidia0").write_text("")
        with mock.patch("subprocess.run") as run:
            run.return_value = subprocess.CompletedProcess(
                ["fuser"], 1, stdout="", stderr="Cannot stat /dev/nvidia0: No such file")
            hh = holders_check(dev_root=one_dev, euid=0)
            check(hh["verified"] is False and hh["has_holders"] is None, hh)
            run.return_value = subprocess.CompletedProcess(["fuser"], 1, stdout="", stderr="")
            hh = holders_check(dev_root=one_dev, euid=0)
            check(hh["verified"] is True and hh["has_holders"] is False, hh)

        # Device Minor parsing tolerates tabs/spaces and rejects non-numbers.
        proc_root = Path(tmp) / "proc"
        info = proc_root / "driver/nvidia/gpus/0000:02:00.0/information"
        info.parent.mkdir(parents=True)
        info.write_text("Model: NVIDIA P106-090\nDevice Minor:\t3\n")
        check(device_minor_for_bdf("0000:02:00.0", proc_root) == 3, "minor parse")
        check(device_minor_for_bdf("0000:03:00.0", proc_root) is None, "missing minor")

        # --with-smi failure reporting.
        check(inv.smi_failure({"smi": {"returncode": 0, "stderr": "warn"}}) is None, "smi ok")
        check(bool(inv.smi_failure({"smi": {"returncode": 1, "stderr": "boom"}})), "smi rc")
        check(bool(inv.smi_failure({"smi": {"returncode": None, "stderr": "OSError: x"}})),
              "smi exception")
        check(inv.smi_failure({}) is None, "smi absent")

        # Three-card verdict: exactly count matched logs, each with JSON; three
        # passing logs with distinct BDF/UUID pass; a duplicate UUID, a matched
        # log without JSON, a zero count or an unexpected BDF set fails.
        verdict_dir = Path(tmp) / "verdict"
        verdict_dir.mkdir()

        def write_log(name: str, payload: dict | None, directory: Path | None = None) -> None:
            path = (directory or verdict_dir) / name
            body = "progress\n" + (json.dumps(payload) + "\n" if payload is not None else "")
            path.write_text(body, encoding="utf-8")

        bdf_rows = (("0000:01:00.0", "aaaa"), ("0000:02:00.0", "bbbb"),
                    ("0000:04:00.0", "cccc"))
        for bdf, uuid in bdf_rows:
            write_log(f"card-{bdf}.log", {
                "passed": True, "bdf": bdf, "bdf_verified": True, "uuid": uuid,
                "d2d_verified": True, "memset_verified": True,
                "fma_nonzero": True, "fma_finite": True})
        verdict = argparse.Namespace(dir=str(verdict_dir), count=3, pattern="card-*.log",
                                     expect_bdf=[])
        import contextlib
        import io
        with contextlib.redirect_stdout(io.StringIO()):
            check(cmd_verdict(verdict) == 0, "three distinct card logs must pass verdict")
            mismatched = argparse.Namespace(
                dir=str(verdict_dir), count=3, pattern="card-*.log",
                expect_bdf=[bdf_rows[0][0]])
            check(cmd_verdict(mismatched) == 1, "unexpected BDF set must fail verdict")
            zero = argparse.Namespace(dir=str(verdict_dir), count=0, pattern="card-*.log",
                                      expect_bdf=[])
            check(cmd_verdict(zero) == 1, "zero count must fail verdict")
        write_log("card-0000:04:00.0.log", {
            "passed": True, "bdf": "0000:04:00.0", "bdf_verified": True,
            "uuid": "aaaa"})
        with contextlib.redirect_stdout(io.StringIO()):
            check(cmd_verdict(verdict) == 1, "duplicate uuid must fail verdict")
        bad_dir = Path(tmp) / "verdict-bad"
        bad_dir.mkdir()
        for bdf, uuid in bdf_rows[:2]:
            write_log(f"card-{bdf}.log", {
                "passed": True, "bdf": bdf, "bdf_verified": True, "uuid": uuid},
                directory=bad_dir)
        write_log(f"card-{bdf_rows[2][0]}.log", None, directory=bad_dir)
        bad_report = verdict_from_dir(bad_dir, 3, "card-*.log", [b for b, _ in bdf_rows])
        check(bad_report["passed"] is False
              and any("no benchmark JSON result" in p for p in bad_report["problems"]),
              bad_report["problems"])

        # Derived release timeout stays in the benchmark's accepted range.
        check(bench_release_timeout(120, 30, 3) == 270, "default release timeout")
        check(bench_release_timeout(3600, 30, 3) == 3600, "clamped release timeout")
        check(bench_release_timeout(1, 1, 2) == 63, "small release timeout")

        # Deferred SIGTERM: remembered inside the spawn window, raised after.
        global _TERM_SIGNAL, _TERM_DEFERRED
        _TERM_SIGNAL, _TERM_DEFERRED = None, 0
        window = defer_sigterm()
        window.__enter__()
        _on_sigterm(signal.SIGTERM, None)
        check(_TERM_SIGNAL == signal.SIGTERM, "SIGTERM must be deferred inside window")
        try:
            window.__exit__(None, None, None)
            check(False, "pending SIGTERM must raise when the window closes")
        except SystemExit as exc:
            check(exc.code == 128 + signal.SIGTERM, exc.code)
        check(_TERM_SIGNAL is None, "pending SIGTERM must be cleared")
        # Ctrl-C while the child is being spawned: the child is reaped, rc=130.
        spawned = []
        real_popen = subprocess.Popen

        def popen_then_interrupt(*popen_args, **popen_kwargs):
            spawned.append(real_popen(*popen_args, **popen_kwargs))
            _on_sigterm(signal.SIGINT, None)
            return spawned[-1]
        subprocess.Popen = popen_then_interrupt
        try:
            stopped = run_cmd(["sleep", "30"], timeout=20, cwd=Path(tmp))
        finally:
            subprocess.Popen = real_popen
        check(stopped["rc"] == 130 and stopped.get("interrupted") is True, stopped)
        check(spawned[0].poll() == -signal.SIGKILL, "interrupted child must be reaped")
    print(f"PASS p106_hw_suite self-test ({checks} checks)")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="command", required=True)

    p = sub.add_parser("plan", help="print the P106 test matrix")
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_plan)

    p = sub.add_parser("health", help="pre-flight health gate (read-only, no GPU open)")
    p.add_argument("--out")
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_health)

    p = sub.add_parser("inventory", help="read-only sysfs NVIDIA GPU inventory")
    p.add_argument("--with-smi", action="store_true")
    p.add_argument("--no-lspci", action="store_true")
    p.add_argument("--out")
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_inventory)

    p = sub.add_parser("offline", help="offline gate: validate_all, workloads, probe")
    p.add_argument("--no-gate", action="store_true", help="skip tools/validate_all.sh --offline")
    p.add_argument("--no-build", action="store_true", help="do not compile cuda-parity-suite")
    p.add_argument("--gate-timeout", type=int, default=3600)
    p.add_argument("--probe-timeout", type=int, default=900)
    p.add_argument("--stamp", help="report directory name under target/p106-hw/")
    p.set_defaults(func=cmd_offline)

    p = sub.add_parser("baseline", help="stock nvidia baseline per P106 card")
    p.add_argument("--bdf", action="append", default=[], help="restrict to a card (repeatable)")
    p.add_argument("--out-dir")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--bench-timeout", type=int, default=240)
    p.add_argument("--no-bench", action="store_true")
    p.set_defaults(func=cmd_baseline)

    p = sub.add_parser("verdict", help="aggregate per-card bench logs into a verdict")
    p.add_argument("--dir", default=str(REPORT_ROOT),
                   help="directory holding the card-*.log bench logs (a fresh run dir)")
    p.add_argument("--count", type=positive_int, default=3)
    p.add_argument("--pattern", default="card-*.log")
    p.add_argument("--expect-bdf", action="append", default=[],
                   help="required BDF set (repeatable); default: accept any distinct BDFs")
    p.set_defaults(func=cmd_verdict)

    p = sub.add_parser("three-card",
                       help="concurrent per-card benches with the stop rule between GPU opens")
    p.add_argument("--expect-bdf", action="append", default=[],
                   help="card BDFs to include (repeatable; default: P106 cards from inventory)")
    p.add_argument("--out-dir", help="fresh directory for card-*.log (default: timestamped under target/p106-hw)")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--open-timeout", type=int, default=30,
                   help="seconds a card may take to report its open before the session stops")
    p.add_argument("--timeout", type=int, default=120,
                   help="seconds each launcher may run after all opens were reported")
    p.set_defaults(func=cmd_three_card)

    p = sub.add_parser("self-test", help="fixture checks; no hardware")
    p.set_defaults(func=lambda args: self_test())

    args = ap.parse_args(argv)
    # Turn SIGTERM into SystemExit so run_cmd and cmd_three_card kill their
    # session-isolated child groups instead of leaving them running on the GPU.
    signal.signal(signal.SIGTERM, _on_sigterm)
    signal.signal(signal.SIGINT, _on_sigterm)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
