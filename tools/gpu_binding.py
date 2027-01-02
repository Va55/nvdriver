#!/usr/bin/env python3
"""Release one NVIDIA GPU from the original driver and restore it afterwards.

  status                 record every NVIDIA display function and its driver
  health                 change nothing and open no GPU, but fail when AGENTS.md forbids GPU work now
  check <bdf>            change nothing, but refuse a GPU that `nvidia` does not have or could not get back
  release <bdf>          unbind an idle GPU from the original `nvidia` driver
  restore <bdf>          rebind to `nvidia`, unloading nvidia_rs only if no peers use it
  restore <bdf> <bdf>..  rebind GPUs that share nvidia_rs: unbind all, unload once, rebind each
  cycle <bdf>            release then restore, as a recovery rehearsal
  mark <bdf>, unmark <bdf>
                         only for the tools that load nvidia_rs: set the dirty mark of a run, take it away again

`health` fails after a kernel oops in this boot, while an NVIDIA kernel task is blocked, and when either cannot be told.
`check`, `release`, `restore` and `cycle` refuse for the same reasons, `restore` also between its steps.
`release` refuses a GPU that has compute processes or allocated memory, or whose
/dev/nvidia<minor> a process holds open (a monitor, nvidia-persistenced), and
refuses when nvidia_rs is already loaded. `restore` checks that unloading
would not remove another GPU, then verifies the target through nvidia-smi. `restore`
`cycle` and `check` refuse a GPU that dual_gpu_parity.py, run_hardware_first_open.py or
run_stage8b.sh marked as dirty in this boot. While nvidia_rs_dma_retention may hold a
retained PCI claim, `restore` binds nothing, and `cycle` and `check` refuse. While
dual_gpu_parity.py, run_hardware_first_open.py, run_stage8b.sh, run_live_control.py or
dev_reload.sh runs on this host, `release`, `cycle` and `check` refuse and `restore` waits for up to 10 minutes. Nothing here loads the replacement driver. Run
with sudo.
"""
import argparse
import contextlib
import errno
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import signal
import stat
import subprocess
import sys
import time
import uuid

if __package__:
    from . import dma_retention
else:
    import dma_retention

DEV = Path("/dev")
DEVICES = Path("/sys/bus/pci/devices")
ORIGINAL = Path("/sys/bus/pci/drivers/nvidia")
REPLACEMENT = Path("/sys/module/nvidia_rs")
# The marks of the tools that put a GPU on nvidia_rs. Every checkout on the host sees them here, only root writes here, and a
# reboot clears them. Older versions of dual_gpu_parity.py kept a mark in the checkout, with the boot id in it.
RUN_DIR = Path("/run")
OLD_MARK_DIR = Path(__file__).resolve().parents[1] / "target/stage8b"
# The lock of dev_reload.sh, one for the whole host, because nvidia_rs loads only once.
HOST_LOCK = Path("/run/nv-rs-dev-reload.lock")
LOCK_WAIT = 600  # seconds
TAINTED = Path("/proc/sys/kernel/tainted")
TAINT_DIE_BIT = 1 << 7  # the kernel has oopsed in this boot
# What `timeout -k` returns when the time was over: 137 when it had to send SIGKILL. No GPU goes back to nvidia after that.
# run_stage8b_locked.sh has the same two numbers.
TIMED_OUT = (124, 137)
# The same as exceptions. TimeoutError is an OSError with ETIMEDOUT.
TIMEOUTS = (subprocess.TimeoutExpired, TimeoutError)
KILL_TIMEOUT = 10  # seconds that a process gets to end after SIGKILL
LOCK_MARKER = b"L"  # what take_host_lock.py sends with the lock
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


class HostStop(SystemExit):
    """A refusal or a failure after which no GPU of this host may be touched, not only the one it was about."""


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


TOKEN_RE = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}")
BDF_RE = re.compile(r"^([0-9a-fA-F]{1,8}):([0-9a-fA-F]{2}):([0-9a-fA-F]{2})\.([0-7])$")


def normalize_bdf(text):
    m = BDF_RE.fullmatch(text.strip())
    if not m:
        return None
    dom = int(m.group(1), 16)
    return f"{dom:04x}:{m.group(2).lower()}:{m.group(3).lower()}.{m.group(4)}"


def lexists(path):
    """os.path.lexists(), which calls a path absent whatever goes wrong. Here an error is an error."""
    try:
        os.lstat(path)
    except FileNotFoundError:
        return False
    return True


def dirty_sentinel(bdf):
    return RUN_DIR / f"nv-rs-dirty-{bdf}"


def dirty_marks(bdf):
    """The files which say that a run in this boot left the GPU dirty."""
    sentinel = dirty_sentinel(bdf)
    marks = [sentinel] if lexists(sentinel) else []  # whatever it is
    old = OLD_MARK_DIR / f"{'b3' if bdf == '0000:b3:00.0' else bdf}_dirty_boot_id"
    try:
        boot = old.read_text().strip()
    except FileNotFoundError:  # any other error is one here too
        return marks
    if boot == Path("/proc/sys/kernel/random/boot_id").read_text().strip():
        marks.append(old)
    return marks


def refuse_dirty(bdf, own_mark=False):
    """`own_mark`: the mark in /run is that of the run which gives the GPU back now, so only an older one counts."""
    if marks := [mark for mark in dirty_marks(bdf) if not own_mark or mark != dirty_sentinel(bdf)]:
        raise SystemExit(f"{bdf} had an unclean GR unload in this boot ({marks[0]}); "
                         "reboot before rebinding stock nvidia")


def refuse_claim(nvidia_rs_stays=False):
    """Refuse unless it is certain that nvidia_rs_dma_retention holds no PCI claim. It does not say for which GPU.

    `nvidia_rs_stays`: nvidia_rs is loaded for other GPUs, so it may use that module. Any other user is a refusal."""
    if problem := dma_retention.problem(REPLACEMENT.with_name(dma_retention.NAME), (REPLACEMENT.name,) if nvidia_rs_stays else ()):
        raise SystemExit(f"{problem}, so a GPU may still do DMA for nvidia_rs; reboot before rebinding stock nvidia")


def refuse_replacement():
    if REPLACEMENT.exists():
        raise SystemExit("nvidia_rs is already loaded; restore first")


def refuse_override(bdf, fits=("nvidia",)):
    """For a tool that gives a GPU back by itself, before the release and before the bind: a driver_override that it did
    not set keeps every driver away but the one it names. The kernel compares the whole text, also spaces."""
    override = DEVICES / bdf / "driver_override"
    wanted = override.read_text().removesuffix("\n") if override.exists() else ""
    if wanted not in ("", "(null)", *fits):
        raise SystemExit(f"the driver_override of {bdf} is {wanted!r}, which is not from this run; it stays as it is")


def run_token(text):
    """The token of a run, a UUID as Python and /proc/sys/kernel/random/uuid write it."""
    if not TOKEN_RE.fullmatch(text):
        raise argparse.ArgumentTypeError(f"{text!r} is not the token of a run")
    return text


def set_mark(bdf, token):
    """Mark the GPU as dirty, or fail when anything has that name already. `token` tells this run from every other one."""
    mark = os.open(dirty_sentinel(bdf), os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o644)
    with open(mark, "wb") as handle:
        handle.write(f"{token}\n".encode())


def refuse_foreign_mark(bdf, token):
    """Refuse unless the mark is a plain file that holds `token` and a line feed, and nothing else."""
    path, own = dirty_sentinel(bdf), f"{token}\n".encode()
    try:
        # Only a plain file is opened, because opening anything else can block or have an effect.
        if stat.S_ISREG(os.lstat(path).st_mode):
            with open(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as mark:
                content, now = mark.read(len(own) + 1), os.fstat(mark.fileno())
                if stat.S_ISREG(now.st_mode) and content == own and os.path.samestat(now, os.lstat(path)):
                    return
    except FileNotFoundError:
        raise SystemExit(f"{path} is missing, so this is not the end of a run; nothing was changed") from None
    raise SystemExit(f"{path} is not the mark of this run and stays; nothing was changed. "
                     "Reboot before rebinding stock nvidia")


def take_mark(bdf, token):
    """Take away the mark that set_mark() made with `token`, and no other one."""
    refuse_foreign_mark(bdf, token)
    dirty_sentinel(bdf).unlink()


def refuse_rival(bdf, driver, token):
    """For the restore after a teardown, whose run left the GPU without a driver and marked it with `token`, and unloaded
    nvidia_rs. The mark of any other run stays: nobody knows whether that one ended with a clean teardown."""
    if REPLACEMENT.exists() or driver is not None:
        raise SystemExit(f"nvidia_rs was loaded or {bdf} was bound again after the teardown (now: {driver}); "
                         "nothing was changed")
    refuse_foreign_mark(bdf, token)
    refuse_override(bdf)


def open_lock(path, create=True):
    """A lock file: a plain file of this user that nobody else can open, or an error. Without `create`, None when it is missing."""
    try:
        lock = os.open(path, os.O_RDONLY | (os.O_CREAT if create else 0) | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)  # not blocked by a FIFO
    except FileNotFoundError:
        if create:
            raise
        return None
    try:
        found = os.fstat(lock)
        if not stat.S_ISREG(found.st_mode) or found.st_uid != os.geteuid():
            raise OSError(errno.EPERM, "not a plain file of this user", str(path))
        os.fchmod(lock, 0o600)
    except BaseException:
        os.close(lock)
        raise
    return lock


def new_run(lock):
    """Put a new token into HOST_LOCK, which `lock` holds: --lock-held and with_child_lock.py want that of their run."""
    # Not through `lock`, which is only for reading: a tool that is not root gets it.
    Path(f"/proc/self/fd/{lock}").write_text(str(uuid.uuid4()))


def lock_run(lock):
    """The token in HOST_LOCK, by an open file of it."""
    return os.pread(lock, 64, 0).decode(errors="replace")


def refuse_other_run(run):
    """Under the second lock: refuse unless the run with the token `run` still has HOST_LOCK.

    A run can be killed before the command that it started takes the second lock, for example while sudo waits for a password.
    Then the next run did not see that command. It writes its token before it looks at the second lock (lock_host()), so
    either that look finds the command or the command finds another token."""
    lock = open_lock(HOST_LOCK, create=False)
    if lock is not None:
        try:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            if lock_run(lock) == run:
                return
        finally:
            os.close(lock)
    raise SystemExit(f"the run that this belongs to does not have {HOST_LOCK} any more; nothing was changed")


def child_lock():
    """The second lock of this host. sudo closes the descriptor of HOST_LOCK, so a command that outlives a run would not
    keep that one. With --lock-held, this process and its children share the second one until they are over."""
    return Path(f"{HOST_LOCK}.child")


def lock_child(run):
    """Share the second lock for the run with the token `run`, or refuse."""
    if not TOKEN_RE.fullmatch(run):
        raise SystemExit(f"{run!r} is not the token of a run; nothing was changed")
    lock = open_lock(child_lock())
    try:
        fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        refuse_other_run(run)
        os.set_inheritable(lock, True)
    except BaseException:
        os.close(lock)
        raise
    return lock


def refuse_child():
    """Under HOST_LOCK: BlockingIOError while a command that outlived its run is still there."""
    lock = open_lock(child_lock(), create=False)
    if lock is None:
        return
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    finally:
        os.close(lock)


def lock_host(restore=()):
    """Take HOST_LOCK until this process and the rmmod that inherits it are over, or refuse.

    `restore`, the GPUs to restore, waits for the lock: they can be without a driver, and the tool that
    released them does not try again. A GPU that got a driver during the wait belongs to somebody else now."""
    before = functions() if restore else {}
    lock = open_lock(HOST_LOCK)
    busy = ("dual_gpu_parity.py, run_hardware_first_open.py, run_stage8b.sh, run_live_control.py, dev_reload.sh "
            f"or gpu_binding.py is already running, or a command of such a run ({HOST_LOCK})")
    give_up = None
    try:
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                new_run(lock)  # before the look at the second lock, see refuse_other_run()
                refuse_child()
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
    """Ctrl-C, SIGTERM and SIGHUP wait until the block is over. It gets the signal mask from before."""
    before = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
    try:
        yield before
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, before)  # One that waited arrives here.


def waiting_stops():
    """The names of the stop signals that arrive at the end of the no_interrupt() block this is called in."""
    return sorted(stop.name for stop in signal.sigpending() if stop in STOP_SIGNALS and signal.getsignal(stop) != signal.SIG_IGN)


@contextlib.contextmanager
def stops_like_ctrl_c():
    """SIGTERM and a closed terminal end the block like Ctrl-C does, with its cleanup. nohup stays in force."""
    changed = [stop for stop in STOP_SIGNALS if signal.getsignal(stop) == signal.SIG_DFL]
    for stop in changed:
        signal.signal(stop, signal.default_int_handler)
    try:
        yield
    finally:
        for stop in changed:
            signal.signal(stop, signal.SIG_DFL)


def run_bounded(command, timeout, close_fds=False, **options):
    """subprocess.run() with the output captured, that returns or raises in a limited time.

    SIGKILL does not end a call that the kernel works on. So the process can still be there after an exception, which has
    it as `process`. It inherits the lock of the host and outlives the tool as long as it works on the GPU or a module.
    `close_fds` is for a command that does neither."""
    process = subprocess.Popen(command, stdout=subprocess.PIPE, close_fds=close_fds, **options)
    try:
        output, errors = process.communicate(timeout=timeout)
    except BaseException as error:
        error.process = process
        # None of these may replace what ended the wait. With text=True the output can be no UTF-8.
        with contextlib.suppress(OSError, subprocess.TimeoutExpired, UnicodeDecodeError):
            process.kill()
            process.communicate(timeout=KILL_TIMEOUT)
        raise
    return subprocess.CompletedProcess(command, process.returncode, output, errors)


def become(command):
    """Replace this process by the command. It keeps the inheritable open files."""
    for ignored in (signal.SIGPIPE, signal.SIGXFSZ):  # by Python, and an exec keeps that
        signal.signal(ignored, signal.SIG_DFL)
    os.execvp(command[0], command)


def blocked_nvidia_task():
    result = run_bounded(["ps", "-eLo", "stat=,comm="], timeout=15, close_fds=True, stderr=subprocess.PIPE, text=True)
    tasks = result.stdout.splitlines()
    if result.returncode != 0 or not tasks:
        raise OSError(f"ps lists no tasks: {result.stderr.strip() or f'exit status {result.returncode}'}")
    for line in tasks:
        # A state of ps(1), or P for a parked kernel thread, with its flags. Then the name, which a program can make empty.
        if not re.fullmatch(r"[DIPRSTtWXZ][<NLsl+]*(\s.*)?", line):
            raise OSError(f"ps lists something that is not a task: {line!r}")
        parts = line.split(None, 1)
        if line.startswith("D") and len(parts) < 2:
            raise OSError("ps lists a blocked task without a name")
        if len(parts) == 2 and parts[0].startswith("D") and ("nv_open_q" in parts[1] or "nvidia" in parts[1]):
            return line.strip()
    return None


def kernel_health():
    """The taint value, and why nothing may touch a GPU or the original driver now (AGENTS.md, machine safety rules).

    The reason is None on a healthy host. A check that fails is a reason. A taint that cannot be read is None."""
    tainted = None
    try:
        task = blocked_nvidia_task()
        text = TAINTED.read_bytes()  # after the listing, which takes longer: an oops meanwhile counts
        if not re.fullmatch(rb"[0-9]+\n?", text):
            raise ValueError(f"{TAINTED} says {text!r}")
        tainted = int(text)
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        return tainted, f"cannot tell whether the kernel is healthy ({error})"
    if tainted & TAINT_DIE_BIT:
        return tainted, f"the kernel has oopsed in this boot (tainted={tainted})"
    return tainted, f"D-state NVIDIA kernel task detected ({task})" if task else None


def refuse_unhealthy():
    if problem := kernel_health()[1]:
        raise HostStop(f"{problem}; refusing to touch /dev/nvidia*. Stop all GPU work")


def smi(*query):
    result = run_bounded(["nvidia-smi", *query], timeout=120, stderr=subprocess.PIPE, text=True)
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


def with_stock(bdf, absent=None):
    """The bindings, or a refusal when the GPU is not with the original driver. `absent` is how a GPU that is not there
    is named."""
    before = functions()
    if before.get(bdf) != "nvidia":
        raise SystemExit(f"{bdf} is bound to {before.get(bdf, absent)}, not the original driver")
    return before


def release(bdf, report):
    refuse_unhealthy()
    before = with_stock(bdf)
    refuse_replacement()
    row = smi_row(bdf)
    if row is None:
        raise SystemExit(f"nvidia-smi does not list {bdf}")
    refuse_unhealthy()  # again after each use of the driver
    busy = compute_processes(bdf)
    if busy or row["memory_used_mib"] != 0:
        raise SystemExit(f"{bdf} is in use: {busy or row}")
    refuse_unhealthy()  # before the look at the open files, which has to be the last one before the unbind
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

    Refuses, before touching anything, when a GPU outside the list still uses nvidia_rs. A GPU that cannot be bound does
    not keep the others from it, but a HostStop or a timeout does."""
    refuse_unhealthy()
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
            refuse_unhealthy()
        bdfs = bound[-1:] + [name for name in bdfs if name not in bound[-1:]]
    report["restored_each"] = {}
    failures, stop = [], False
    for bdf in bdfs:
        part = report["restored_each"][bdf] = {}
        try:
            restore(bdf, part)
        except (OSError, subprocess.TimeoutExpired, SystemExit) as error:
            part["error"] = str(error)
            failures.append(f"{bdf}: {error}")
            if isinstance(error, (HostStop, *TIMEOUTS)):
                failures.append("no further GPU was touched. Stop all GPU work")
                stop = True
        if REPLACEMENT.exists():
            # The first restore() unloads the module. No GPU goes to nvidia while it is still loaded.
            failures.append("nvidia_rs is still loaded, no further GPU was bound to nvidia; "
                            "run the same restore again once it can be unloaded")
            stop = True
        if stop:
            break
    if failures:
        raise SystemExit("; ".join(failures))


def restore(bdf, report, after_teardown=None):
    """`after_teardown`: for a run that took nvidia_rs off this GPU and unloaded it, under the lock and with its mark still
    set. It is the token which that run wrote into the mark. A driver or an nvidia_rs that is there now belongs to somebody
    else. So the bind is the only write, and the mark stays when it is refused. The mark says that the teardown is not
    confirmed, not that the GPU has no driver: it is gone before the bind and does not come back when the bind fails, so
    that a restore by hand can try again."""
    refuse_unhealthy()
    # Shared with the report, so every failure below keeps the steps done so far.
    steps = report["restore_steps"] = []
    before = functions()
    if bdf not in before:
        raise SystemExit(f"{bdf} is not an inventoried NVIDIA display function")
    current = before[bdf]
    if current not in (None, "nvidia", "nvidia_rs"):
        raise SystemExit(f"{bdf} is held by {current}; unbind that driver first")
    if after_teardown:
        refuse_rival(bdf, current, after_teardown)
    peers = []
    if REPLACEMENT.exists() and not after_teardown:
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
                refuse_unhealthy()
            with no_interrupt():  # Else rmmod could go on after this process and its lock.
                result = run_bounded(["rmmod", "nvidia_rs"], timeout=120, stderr=subprocess.PIPE, text=True)
            steps.append({"rmmod_nvidia_rs": result.returncode, "stderr": result.stderr.strip()})
            if result.returncode != 0:
                # After the unbind above the GPU is no longer with nvidia_rs: say where it is now.
                now = functions().get(bdf)
                where = f"bound to {now}" if now else "unbound"
                raise SystemExit(f"could not unload nvidia_rs; {bdf} is {where}")
    refuse_unhealthy()  # the unbind or the rmmod can have ended in an oops. It takes a while, so the looks below come after it
    current_bindings = functions()
    if bdf not in current_bindings or current_bindings[bdf] not in (None, "nvidia"):
        raise SystemExit(f"{bdf} is no longer available for restore: {current_bindings.get(bdf)}")
    override = DEVICES / bdf / "driver_override"
    if after_teardown:
        refuse_rival(bdf, current_bindings[bdf], after_teardown)  # somebody can have been faster since the first look
    elif override.exists() and override.read_text().strip() not in ("", "(null)"):
        write(override, "\n")
        steps.append("cleared driver_override")
    if current_bindings[bdf] is None:
        refuse_dirty(bdf, bool(after_teardown))
        refuse_claim(bool(peers))
        if after_teardown:
            take_mark(bdf, after_teardown)  # looks at the mark once more, right before the bind
        write(ORIGINAL / "bind", bdf)
        steps.append("bound to nvidia")
    row = None
    for _ in range(30):
        refuse_unhealthy()  # nvidia-smi opens the GPU
        row = smi_row(bdf, allow_error=True)
        if row is not None:
            break
        time.sleep(1)
    after = functions()
    del report["restore_steps"]
    report["restored"] = {"steps": steps, "bindings": after, "device": row,
                          "all_original": all(driver == "nvidia" for driver in after.values())}
    if after.get(bdf) != "nvidia" or row is None:
        raise (HostStop if row is None else SystemExit)(f"restore did not complete: {report['restored']}")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("action", choices=("status", "health", "check", "release", "restore", "cycle", "mark", "unmark"))
    parser.add_argument("bdf", nargs="*",
                        help="one GPU; restore also takes several that share nvidia_rs")
    parser.add_argument("--report")
    parser.add_argument("--lock-held", metavar="RUN", type=run_token,
                        help="only for the tools that hold the lock of this host already: the token that is in it")
    parser.add_argument("--token", type=run_token, help="for mark and unmark: the token of the run, a UUID")
    parser.add_argument("--after-teardown", metavar="TOKEN", type=run_token,
                        help="only for the tools that loaded nvidia_rs: restore one GPU after a clean teardown, take the "
                             "dirty mark of that run away, and refuse when nvidia_rs is loaded again or the mark does "
                             "not have the TOKEN of that run")
    arguments = parser.parse_args(argv)
    marking = arguments.action in ("mark", "unmark")
    if marking != bool(arguments.token) or marking and (len(arguments.bdf) != 1 or not arguments.lock_held):
        parser.error("mark and unmark are for one GPU with --lock-held and --token, which nothing else takes")
    if arguments.after_teardown and (arguments.action != "restore" or len(arguments.bdf) != 1 or not arguments.lock_held):
        parser.error("--after-teardown is for restore of one GPU with --lock-held")
    report = {"action": arguments.action, "kernel": os.uname().release}
    if arguments.action == "status":
        report["replacement_loaded_before"] = REPLACEMENT.exists()
        report["bindings"] = functions()
    elif arguments.action == "health":
        report["tainted"], report["error"] = kernel_health()
        report["passed"] = report["error"] is None
        if not report["passed"]:
            print(report["error"], file=sys.stderr)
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
        report["replacement_loaded_before"] = REPLACEMENT.exists()
        report["bdf"] = bdf if len(arguments.bdf) == 1 else arguments.bdf
        failure = None
        lock = None
        try:
            if arguments.lock_held:
                lock = lock_child(arguments.lock_held)
            else:
                lock = lock_host(arguments.bdf if arguments.action == "restore" else ())
            for name in arguments.bdf if arguments.action in ("check", "restore", "cycle") else ():
                refuse_dirty(name, bool(arguments.after_teardown))
            if arguments.action in ("check", "cycle"):  # before the release: the GPU could not go back
                refuse_replacement()
                refuse_claim()
            if marking:
                (set_mark if arguments.action == "mark" else take_mark)(bdf, arguments.token)
            if arguments.action == "check":
                refuse_unhealthy()
                with_stock(bdf, absent="missing")
                refuse_override(bdf)  # cycle clears it
            if arguments.action in ("release", "cycle"):
                release(bdf, report)
            if len(arguments.bdf) > 1:
                restore_group(arguments.bdf, report)
            elif arguments.action in ("restore", "cycle"):
                restore(bdf, report, arguments.after_teardown)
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
