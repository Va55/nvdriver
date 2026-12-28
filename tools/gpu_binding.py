#!/usr/bin/env python3
"""Release one NVIDIA GPU from the original driver and restore it afterwards.

  status                 record every NVIDIA display function and its driver
  release <bdf>          unbind an idle GPU from the original `nvidia` driver
  restore <bdf>          rebind to `nvidia`, unloading nvidia_rs only if no peers use it
  restore <bdf> <bdf>..  rebind GPUs that share nvidia_rs: unbind all, unload once, rebind each
  cycle <bdf>            release then restore, as a recovery rehearsal

`release` refuses a GPU that has compute processes or allocated memory, or whose
/dev/nvidia<minor> a process holds open (a monitor, nvidia-persistenced), and
refuses when nvidia_rs is already loaded. `restore` checks that unloading
would not remove another GPU, then verifies the target through nvidia-smi. `restore`
and `cycle` refuse a GPU that dual_gpu_parity.py marked as dirty in this boot. While
dual_gpu_parity.py or dev_reload.sh runs on this host, `release` and `cycle` refuse and
`restore` waits for up to 10 minutes. Nothing here loads the replacement driver. Run
with sudo.
"""
import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import time

DEV = Path("/dev")
DEVICES = Path("/sys/bus/pci/devices")
ORIGINAL = Path("/sys/bus/pci/drivers/nvidia")
REPLACEMENT = Path("/sys/module/nvidia_rs")
# The marks of dual_gpu_parity.py. Every checkout on the host sees them here, only root writes here, and a
# reboot clears them. Older versions of that tool kept a mark in the checkout, with the boot id in it.
RUN_DIR = Path("/run")
OLD_MARK_DIR = Path(__file__).resolve().parents[1] / "target/stage8b"
# The lock of dev_reload.sh, one for the whole host, because nvidia_rs loads only once.
HOST_LOCK = Path("/run/nv-rs-dev-reload.lock")
LOCK_WAIT = 600  # seconds
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def functions():
    found = {}
    for device in sorted(DEVICES.iterdir()):
        try:
            if (device / "vendor").read_text().strip() != "0x10de":
                continue
            if int((device / "class").read_text(), 16) >> 16 != 3:
                continue
        except OSError:
            continue
        driver = device / "driver"
        found[device.name] = driver.resolve().name if driver.exists() else None
    return found


BDF_RE = re.compile(r"^([0-9a-fA-F]{1,8}):([0-9a-fA-F]{2}):([0-9a-fA-F]{2})\.([0-7])$")


def normalize_bdf(text):
    m = BDF_RE.fullmatch(text.strip())
    if not m:
        return None
    dom = int(m.group(1), 16)
    return f"{dom:04x}:{m.group(2).lower()}:{m.group(3).lower()}.{m.group(4)}"


def dirty_sentinel(bdf):
    return RUN_DIR / f"nv-rs-dirty-{bdf}"


def dirty_marks(bdf):
    """The files which say that a run in this boot left the GPU dirty."""
    sentinel = dirty_sentinel(bdf)
    marks = [sentinel] if sentinel.exists() else []
    old = OLD_MARK_DIR / f"{'b3' if bdf == '0000:b3:00.0' else bdf}_dirty_boot_id"
    if old.exists() and old.read_text().strip() == Path("/proc/sys/kernel/random/boot_id").read_text().strip():
        marks.append(old)
    return marks


def refuse_dirty(bdf):
    if marks := dirty_marks(bdf):
        raise SystemExit(f"{bdf} had an unclean GR unload in this boot ({marks[0]}); "
                         "reboot before rebinding stock nvidia")


def lock_host(restore=()):
    """Take HOST_LOCK until this process and the rmmod that inherits it are over, or refuse.

    `restore`, the GPUs to restore, waits for the lock: they can be without a driver, and the tool that
    released them does not try again. A GPU that got a driver during the wait belongs to somebody else now."""
    before = functions() if restore else {}
    lock = os.open(HOST_LOCK, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    busy = f"dual_gpu_parity.py, dev_reload.sh or this tool is already running ({HOST_LOCK})"
    give_up = None
    try:
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                # Another tool can finish between the first snapshot and our first flock.
                now = functions() if restore else {}
                taken = [f"{bdf} is now bound to {now[bdf]}" for bdf in restore
                         if now.get(bdf) and now[bdf] != before.get(bdf)]
                if taken:
                    raise SystemExit(f"{', '.join(taken)}: another tool took it while this restore waited for "
                                     f"{HOST_LOCK}; nothing was changed")
                os.set_inheritable(lock, True)
                return lock
            except BlockingIOError:
                if not restore:
                    raise SystemExit(f"{busy}; nothing was changed") from None
            if give_up is None:
                give_up = time.monotonic() + LOCK_WAIT
                print(f"{busy}; waiting for up to {LOCK_WAIT} s", file=sys.stderr, flush=True)
            elif time.monotonic() >= give_up:
                again = shlex.join(["sudo", "python3", str(Path(__file__).resolve()), "restore", *restore])
                raise SystemExit(f"{busy}; gave up after {LOCK_WAIT} s, nothing was changed. Repeat: {again}")
            time.sleep(1)
    except BaseException:
        os.close(lock)
        raise


@contextlib.contextmanager
def no_interrupt():
    """Ctrl-C, SIGTERM and SIGHUP wait until the block is over."""
    before = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, before)  # One that waited arrives here.


def blocked_nvidia_task():
    result = subprocess.run(["ps", "-eo", "stat,comm"], check=False, capture_output=True, text=True, timeout=15)
    if result.returncode != 0:
        detail = result.stderr.strip() or f"exit status {result.returncode}"
        raise SystemExit(f"failed to inspect process list via ps ({detail}); refusing to touch /dev/nvidia*")
    for line in result.stdout.splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2 and parts[0].startswith("D") and ("nv_open_q" in parts[1] or "nvidia" in parts[1]):
            return line.strip()
    return None


def check_no_d_state():
    task = blocked_nvidia_task()
    if task:
        raise SystemExit(f"D-state NVIDIA kernel task detected ({task}); refusing to touch /dev/nvidia*")


def smi(*query):
    result = subprocess.run(["nvidia-smi", *query], check=False, capture_output=True, text=True, timeout=120)
    return result.returncode, result.stdout.strip(), result.stderr.strip()


def parse_smi_row(out, bdf):
    want = normalize_bdf(bdf)
    if want is None:
        return None
    for line in out.splitlines():
        if "," not in line:
            continue
        fields = [field.strip() for field in line.split(",", 2)]
        if len(fields) != 3:
            continue
        bus, used, name = fields
        if normalize_bdf(bus) == want:
            try:
                used_mib = int(used)
            except ValueError:
                used_mib = None
            return {"memory_used_mib": used_mib, "memory_used_raw": used, "name": name}
    return None


def smi_row(bdf, allow_error=False):
    code, out, error = smi("--query-gpu=pci.bus_id,memory.used,name", "--format=csv,noheader,nounits")
    if code != 0:
        if allow_error:
            return None
        raise SystemExit(f"nvidia-smi failed: {error or out}")
    return parse_smi_row(out, bdf)


def compute_processes(bdf):
    want = normalize_bdf(bdf)
    code, out, error = smi("--query-compute-apps=gpu_bus_id,pid,process_name",
                           "--format=csv,noheader")
    if code != 0:
        raise SystemExit(f"nvidia-smi failed: {error or out}")
    matches = []
    for line in out.splitlines():
        if not line.strip():
            continue
        bus = line.split(",", 1)[0].strip()
        if want is not None and normalize_bdf(bus) == want:
            matches.append(line)
    return matches


def open_holders(bdf):
    """Processes that hold this GPU's own /dev/nvidia<minor> open, as (pid, name, node)."""
    tools = Path(__file__).resolve().parent
    sys.path[:0] = [str(tools), str(tools / "vm")]
    try:
        from probe_fb_stats import device_minor
        from run_vfio_guest import find_nvidia_dev_holders
    finally:
        del sys.path[:2]
    minor = device_minor(bdf)
    if minor is None:
        raise SystemExit(f"cannot tell which /dev/nvidia<minor> belongs to {bdf}: "
                         "/proc/driver/nvidia/gpus does not give its Device Minor")
    node = DEV / f"nvidia{minor}"
    try:
        return find_nvidia_dev_holders(node=str(node))
    except RuntimeError as error:
        # Only the cause: the scanner's own text recommends --force-unbind, which its other callers have.
        raise SystemExit(f"cannot tell who has {node} open: {error.__cause__ or error}. "
                         "Try again as root of the host, not of a container: every "
                         "/proc/<pid>/fd and /proc/<pid>/task must be readable") from error


def write(path, text):
    with open(path, "w") as handle:
        handle.write(text)


def release(bdf, report):
    check_no_d_state()
    before = functions()
    if before.get(bdf) != "nvidia":
        raise SystemExit(f"{bdf} is bound to {before.get(bdf)}, not the original driver")
    if REPLACEMENT.exists():
        raise SystemExit("nvidia_rs is already loaded; restore first")
    row = smi_row(bdf)
    if row is None:
        raise SystemExit(f"nvidia-smi does not list {bdf}")
    busy = compute_processes(bdf)
    if busy or row["memory_used_mib"] != 0:
        raise SystemExit(f"{bdf} is in use: {busy or row}")
    # A monitor shows up neither as a compute process nor as used memory. The original driver
    # waits in its remove path until every open file of the GPU is closed, so the unbind would hang.
    holders = open_holders(bdf)
    if holders:
        raise SystemExit(f"{bdf} is held open by " + ", ".join(
            f"{name} (pid {pid})" for pid, name, _ in holders) + "; stop it first")
    # Not before this line: without `released`, run_hardware_first_open.py knows that nothing was changed.
    report["released"] = {"device": row, "bindings_before": before}
    write(ORIGINAL / "unbind", bdf)
    after = functions()
    report["released"]["bindings_after"] = after
    changed = {name for name in before if before[name] != after.get(name)}
    if after.get(bdf) is not None or changed != {bdf}:
        raise SystemExit(f"unexpected bindings after release: {after}")


def restore_group(bdfs, report):
    """Restore several GPUs that share nvidia_rs: unbind all of them, unload once, rebind each.

    Refuses, before touching anything, when a GPU outside the list still uses nvidia_rs."""
    check_no_d_state()
    before = functions()
    for bdf in bdfs:
        if before.get(bdf, "missing") not in (None, "nvidia", "nvidia_rs"):
            raise SystemExit(f"{bdf} is bound to {before.get(bdf, 'missing')}; nothing was changed")
    replacement = ORIGINAL.parent / "nvidia_rs"
    if REPLACEMENT.exists():
        try:
            bound = sorted(dev.name for dev in replacement.iterdir() if BDF_RE.fullmatch(dev.name))
        except OSError as error:
            raise SystemExit(f"cannot inspect nvidia_rs bindings: {error}") from error
        peers = [name for name in bound if name not in bdfs]
        if peers:
            raise SystemExit(f"cannot unload nvidia_rs; also bound to {', '.join(peers)}")
        # Leave the last one bound: restore() unbinds it, unloads the module and rebinds it.
        report["group_unbound"] = []
        for name in bound[:-1]:
            try:
                write(replacement / "unbind", name)
            except OSError as error:
                raise SystemExit(f"could not unbind {name} from nvidia_rs: {error}") from error
            report["group_unbound"].append(name)
        bdfs = bound[-1:] + [name for name in bdfs if name not in bound[-1:]]
    report["restored_each"] = {}
    failures = []
    for bdf in bdfs:
        part = report["restored_each"][bdf] = {}
        try:
            restore(bdf, part)
        except (OSError, subprocess.TimeoutExpired, SystemExit) as error:
            part["error"] = str(error)
            failures.append(f"{bdf}: {error}")
        if REPLACEMENT.exists():
            # The first restore() unloads the module. No GPU goes to nvidia while it is still loaded.
            failures.append("nvidia_rs is still loaded, no further GPU was bound to nvidia; "
                            "run the same restore again once it can be unloaded")
            break
    if failures:
        raise SystemExit("; ".join(failures))


def restore(bdf, report):
    check_no_d_state()
    # Shared with the report, so every failure below keeps the steps done so far.
    steps = report["restore_steps"] = []
    before = functions()
    if bdf not in before:
        raise SystemExit(f"{bdf} is not an inventoried NVIDIA display function")
    current = before[bdf]
    if current not in (None, "nvidia", "nvidia_rs"):
        raise SystemExit(f"{bdf} is held by {current}; unbind that driver first")
    if REPLACEMENT.exists():
        # Inspect the driver's own bindings, including functions outside the
        # display-class inventory, before any module-wide removal.
        try:
            peers = sorted(dev.name for dev in (ORIGINAL.parent / "nvidia_rs").iterdir()
                           if dev.name != bdf and BDF_RE.fullmatch(dev.name))
        except OSError as error:
            raise SystemExit(f"cannot inspect nvidia_rs bindings: {error}") from error
        if peers and current == "nvidia_rs":
            raise SystemExit(f"cannot unload nvidia_rs for {bdf}; also bound to {', '.join(peers)}")
        if not peers:
            if current == "nvidia_rs":
                # Once nvidia_rs has enabled DMA it pins its own module ("DMA ownership pins
                # nvidia_rs; unbind this GPU before unloading", pci_adapter.c), so rmmod fails
                # with "in use" while the GPU is still bound. Unbind it first.
                try:
                    write(ORIGINAL.parent / "nvidia_rs" / "unbind", bdf)
                except OSError as error:
                    raise SystemExit(f"could not unbind {bdf} from nvidia_rs: {error}") from error
                steps.append("unbound from nvidia_rs")
            with no_interrupt():  # Else rmmod could go on after this process and its lock.
                result = subprocess.run(["rmmod", "nvidia_rs"], check=False, capture_output=True, text=True, timeout=120,
                                        close_fds=False)
            steps.append({"rmmod_nvidia_rs": result.returncode, "stderr": result.stderr.strip()})
            if result.returncode != 0:
                # After the unbind above the GPU is no longer with nvidia_rs: say where it is now.
                now = functions().get(bdf)
                where = f"bound to {now}" if now else "unbound"
                raise SystemExit(f"could not unload nvidia_rs; {bdf} is {where}")
    current_bindings = functions()
    if bdf not in current_bindings or current_bindings[bdf] not in (None, "nvidia"):
        raise SystemExit(f"{bdf} is no longer available for restore: {current_bindings.get(bdf)}")
    override = DEVICES / bdf / "driver_override"
    if override.exists() and override.read_text().strip() not in ("", "(null)"):
        write(override, "\n")
        steps.append("cleared driver_override")
    if current_bindings[bdf] is None:
        refuse_dirty(bdf)
        write(ORIGINAL / "bind", bdf)
        steps.append("bound to nvidia")
    row = None
    for _ in range(30):
        row = smi_row(bdf, allow_error=True)
        if row is not None:
            break
        time.sleep(1)
    after = functions()
    del report["restore_steps"]
    report["restored"] = {"steps": steps, "bindings": after, "device": row,
                          "all_original": all(driver == "nvidia" for driver in after.values())}
    if after.get(bdf) != "nvidia" or row is None:
        raise SystemExit(f"restore did not complete: {report['restored']}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("action", choices=("status", "release", "restore", "cycle"))
    parser.add_argument("bdf", nargs="*",
                        help="one GPU; restore also takes several that share nvidia_rs")
    parser.add_argument("--report")
    parser.add_argument("--lock-held", action="store_true",
                        help="only for dual_gpu_parity.py, which holds the lock of this host already")
    arguments = parser.parse_args(argv)
    report = {"action": arguments.action, "kernel": os.uname().release,
              "replacement_loaded_before": REPLACEMENT.exists()}
    if arguments.action == "status":
        report["bindings"] = functions()
    else:
        if os.geteuid() != 0:
            raise SystemExit("run with sudo")
        if not arguments.bdf or not all(
                re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", bdf)
                for bdf in arguments.bdf):
            parser.error("a lowercase domain:bus:device.function is required")
        if len(arguments.bdf) > 1 and arguments.action != "restore":
            parser.error("only restore takes more than one GPU")
        if len(set(arguments.bdf)) != len(arguments.bdf):
            parser.error("each GPU may be given once")
        bdf = arguments.bdf[0]
        report["bdf"] = bdf if len(arguments.bdf) == 1 else arguments.bdf
        failure = None
        lock = None
        try:
            if not arguments.lock_held:
                lock = lock_host(arguments.bdf if arguments.action == "restore" else ())
            for name in arguments.bdf if arguments.action != "release" else ():
                refuse_dirty(name)
            if arguments.action in ("release", "cycle"):
                release(bdf, report)
            if len(arguments.bdf) > 1:
                restore_group(arguments.bdf, report)
            elif arguments.action in ("restore", "cycle"):
                restore(bdf, report)
        except (SystemExit, OSError, subprocess.TimeoutExpired) as error:
            failure = str(error) or type(error).__name__
            print(failure, file=sys.stderr)  # run_stage8b.sh does not show the report
        finally:
            try:
                report["bindings_final"] = functions()
            finally:
                if lock is not None:
                    os.close(lock)
        report["error"] = failure
        report["passed"] = failure is None
    text = json.dumps(report, indent=2) + "\n"
    if arguments.report:
        Path(arguments.report).write_text(text)
    sys.stdout.write(text)
    return 0 if report.get("passed", True) else 1


if __name__ == "__main__":
    raise SystemExit(main())
