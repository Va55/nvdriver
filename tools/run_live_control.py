#!/usr/bin/env python3
"""Load only the isolated empty-target control module and record actual exits."""
from pathlib import Path
import stat
import subprocess, json, hashlib, os, sys
import tempfile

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


def main():
    if os.geteuid() != 0:
        raise SystemExit('Run with sudo; test node is root-only')
    module = R / 'kernel-open/nvidia_rs.ko'
    module_sys = SYS / 'module/nvidia_rs'
    if not module.is_file():
        raise SystemExit(f'Missing built kernel module: {module}')
    if module_sys.exists():
        raise SystemExit('Refusing to replace an already loaded module')
    compat_bin = R / 'target/compat32-rust-driver'
    if not compat_bin.is_file():
        raise SystemExit(f'Missing compat32 test binary: {compat_bin}')

    before = bindings()
    runs = []
    loaded = False
    staging = None
    failure = None
    report = {
        'scope': 'Live isolated control tests with empty pci_target. No GPU binding or DMA activation.',
        'module_sha256': hashlib.sha256(module.read_bytes()).hexdigest(),
        'pci_before': before,
    }
    try:
        r = subprocess.run(
            ['insmod', str(module), 'pci_target='],
            check=False,
            capture_output=True,
            text=True,
            timeout=30,
        )
        runs.append({'command': 'insmod', 'exit_code': r.returncode, 'stderr': r.stderr})
        r.check_returncode()
        loaded = True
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
            r = subprocess.run(
                command,
                check=False,
                capture_output=True,
                text=True,
                timeout=30,
                env={**os.environ, 'NV_RS_NODE': '/dev/nvidia-rsctl'},
            )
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
    except BaseException as e:
        failure = str(e)
    finally:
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
                cleanup_failure = f'could not remove staged {CONTROL_NODE}: {e}'
                failure = f'{failure}; {cleanup_failure}' if failure else cleanup_failure
        if loaded:
            try:
                r = subprocess.run(
                    ['rmmod', 'nvidia_rs'],
                    check=False,
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                runs.append({'command': 'rmmod', 'exit_code': r.returncode, 'stderr': r.stderr})
            except (OSError, subprocess.TimeoutExpired) as e:
                runs.append({'command': 'rmmod', 'exit_code': -1, 'stderr': str(e)})
                failure = f'{failure}; rmmod failed: {e}' if failure else f'rmmod failed: {e}'
        report.update(runs=runs, error=failure, pci_after=bindings(), module_unloaded=not module_sys.exists())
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
