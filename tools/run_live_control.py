#!/usr/bin/env python3
"""Load only the isolated empty-target control module (and its helper module) and record actual exits."""
from pathlib import Path
import stat
import subprocess, json, hashlib, os, sys
import tempfile

import dma_retention
import gpu_binding

R = Path(__file__).resolve().parent.parent
SYS = Path('/sys')
CONTROL_NODE = Path('/dev/nvidia-rsctl')


def bindings():
    d = {}
    pci_root = SYS / 'bus/pci/devices'
    if not pci_root.is_dir():
        raise RuntimeError(f'PCI device inventory unavailable: {pci_root} is not a directory')
    for f in pci_root.iterdir():
        try:
            if (f / 'vendor').read_text(encoding='utf-8').strip() == '0x10de' and int((f / 'class').read_text(encoding='utf-8'), 16) >> 16 == 3:
                d[f.name] = {
                    'driver': (f / 'driver').resolve().name if (f / 'driver').exists() else None,
                    'device': (f / 'device').read_text(encoding='utf-8').strip(),
                }
        except (OSError, ValueError):
            pass
    return d


def execute(command, **options):
    # The command inherits the lock of main(): when this process is killed, the command keeps it until it is over.
    return gpu_binding.run_bounded(command, timeout=30, stderr=subprocess.PIPE, text=True, **options)


def main():
    if os.geteuid() != 0:
        raise SystemExit('Run with sudo; test node is root-only')
    # No other tool loads nvidia_rs or gives a GPU back to its driver meanwhile.
    lock = gpu_binding.lock_host()
    try:
        with gpu_binding.stops_like_ctrl_c():
            return run()
    finally:
        os.close(lock)


def run():
    module = R / 'kernel-open/nvidia_rs.ko'
    module_sys = SYS / 'module/nvidia_rs'
    helper = dma_retention.beside(module)
    for ko in (module, helper):
        if not ko.is_file():
            raise SystemExit(f'Missing built kernel module: {ko}')
    if module_sys.exists():
        raise SystemExit('Refusing to replace an already loaded module')
    helper_sys = SYS / 'module' / dma_retention.NAME
    if problem := dma_retention.problem(helper_sys):
        raise SystemExit(f'{problem}: it may hold a retained PCI claim; reboot first')
    compat_bin = R / 'target/compat32-rust-driver'
    if not compat_bin.is_file():
        raise SystemExit(f'Missing compat32 test binary: {compat_bin}')

    before = bindings()
    runs = []
    loaded = []
    staging = None
    stuck = None  # the process of a command that broke off: SIGKILL may not have ended it
    failure = 'the run broke off'  # until it is over, or the reason is known
    report = {
        'scope': 'Live isolated control tests with empty pci_target. No GPU binding or DMA activation.',
        'module_sha256': hashlib.sha256(module.read_bytes()).hexdigest(),
        'helper_file_sha256': hashlib.sha256(helper.read_bytes()).hexdigest(),
        'helper_already_loaded': dma_retention.loaded(SYS),
        'pci_before': before,
    }

    def fail(reason):
        nonlocal failure
        failure = f'{failure}; {reason}' if failure else reason

    def look_at_process(error):
        nonlocal stuck
        while error is not None:
            stuck = getattr(error, 'process', stuck)
            error = error.__context__  # a Ctrl-C can replace the exception that has the process

    def insmod(ko):
        r = execute(['insmod', str(ko), *(['pci_target='] if ko == module else [])])
        runs.append({'command': 'insmod', 'module': ko.stem, 'exit_code': r.returncode, 'stderr': r.stderr})
        r.check_returncode()

    def rmmod(name):
        try:
            r = execute(['rmmod', name])
            runs.append({'command': 'rmmod', 'module': name, 'exit_code': r.returncode, 'stderr': r.stderr})
        except (OSError, subprocess.TimeoutExpired) as e:
            look_at_process(e)
            runs.append({'command': 'rmmod', 'module': name, 'exit_code': -1, 'stderr': str(e)})
            fail(f'rmmod failed: {e}')
        return runs[-1]['exit_code'] == 0

    try:
        with gpu_binding.no_interrupt():  # Ctrl-C waits until `loaded` says what is loaded
            dma_retention.load(module, insmod, loaded, SYS)
        pci_target = (module_sys / 'parameters/pci_target').read_text(encoding='utf-8').strip()
        report['pci_target'] = pci_target
        if pci_target != '':
            raise RuntimeError(f'expected empty pci_target parameter, got {pci_target!r}')
        device_file = SYS / 'class/misc/nvidia-rsctl/dev'
        major, minor = map(int, device_file.read_text(encoding='ascii').strip().split(':'))
        device = os.makedev(major, minor)
        if not CONTROL_NODE.exists():
            # Keep a private link to the inode so udev cannot recycle it during the probes.
            staging = tempfile.TemporaryDirectory(dir=CONTROL_NODE.parent)
            private = Path(staging.name) / CONTROL_NODE.name
            os.mknod(private, stat.S_IFCHR | 0o600, device)
            try:
                os.link(private, CONTROL_NODE)
            except FileExistsError:
                pass  # udev won the race.
            else:
                report['staged_node'] = True
        info = CONTROL_NODE.lstat()
        if not stat.S_ISCHR(info.st_mode) or info.st_rdev != device:
            raise RuntimeError(f'{CONTROL_NODE} does not match {device_file}')
        py = sys.executable
        for command in [
            [str(compat_bin)],
            [py, str(R / 'tools/live_control_test.py')],
            [py, str(R / 'tools/probe_original_clients.py'), '/dev/nvidia-rsctl'],
            [py, str(R / 'tools/probe_original_software_controls_replay.py')],
        ]:
            r = execute(command, env={**os.environ, 'NV_RS_NODE': '/dev/nvidia-rsctl'})
            runs.append({'command': command, 'exit_code': r.returncode, 'stdout': r.stdout, 'stderr': r.stderr})
            if command[-1].endswith('live_control_test.py') and r.returncode == 0:
                indeterminate = json.loads(r.stdout).get('indeterminate', [])
                if indeterminate:
                    # a pass that did not certify everything: reported apart from a verified pass
                    report['indeterminate'] = indeterminate
                    print(f'warning: live control passed with indeterminate checks: {indeterminate}', file=sys.stderr)
            if command[-1].endswith('probe_original_software_controls_replay.py') and r.returncode == 0:
                payload = json.loads(r.stdout)
                out_path = R / 'reports/software-controls-rust-live.json'
                out_path.parent.mkdir(parents=True, exist_ok=True)
                out_path.write_text(json.dumps(payload, indent=2) + '\n', encoding='utf-8')
            r.check_returncode()
        failure = None
    except BaseException as e:
        look_at_process(e)
        failure = str(e) or type(e).__name__
    finally:
        # Ctrl-C waits until everything is cleaned up and reported.
        with gpu_binding.no_interrupt():
            if staging is not None:
                try:
                    try:
                        if report.get('staged_node') and os.path.samestat(private.lstat(), CONTROL_NODE.lstat()):
                            CONTROL_NODE.unlink()
                    except FileNotFoundError:
                        pass
                    finally:
                        staging.cleanup()
                except OSError as e:
                    fail(f'could not remove staged {CONTROL_NODE}: {e}')
            # The unload order is the shared one in dma_retention.unload(). This tool keeps its own runs list and report.
            # Nothing is unloaded under a command that still works in the kernel.
            if stuck is None or stuck.poll() is not None:
                dma_retention.unload(loaded, rmmod)
            if stuck is not None and stuck.poll() is None:
                fail(f'process {stuck.pid} ({stuck.args[0]}) is still there after SIGKILL')
            # Also for a helper that was there before, which is not in `loaded`.
            if problem := dma_retention.problem(helper_sys):
                fail(f'{problem} after the run')
            report.update(runs=runs, pci_after=bindings(), module_unloaded=not module_sys.exists())
            # The last look before the verdict. A signal that waits ends the run below, after the report; one that comes
            # while the report is printed is only in the exit status.
            if stops := gpu_binding.waiting_stops():
                fail(f'interrupted by {", ".join(stops)} during the cleanup')
            report['error'] = failure
            report['passed'] = (
                failure is None
                and all(r['exit_code'] == 0 for r in runs)
                and report['module_unloaded']
                and report['pci_before'] == report['pci_after']
            )
            print(json.dumps(report, indent=2))
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
