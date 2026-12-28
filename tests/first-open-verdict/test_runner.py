#!/usr/bin/env python3
"""Run the real first-open script with all device/process I/O replaced by fixtures."""
import contextlib
import errno
import io
import json
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'tools/run_hardware_first_open.py'
sys.path.insert(0, str(ROOT / 'tools'))
import gpu_binding


class FirstOpenVerdict(unittest.TestCase):
    def exercise(self, runtime=False, bringup=0, open_errno=None, restore_error=False, inventory=True,
                 stock_driver=True, python_executable=None, log='nvidia_rs 0000:ee:00.0: inventory 000a00 140000a1\n',
                 failed_release=None):
        # No real child process, device open, sysfs access or file write is allowed.
        expected_python = python_executable or sys.executable
        state = {'loaded': False, 'logs': 0, 'calls': [], 'report': None}
        node = Path('/dev/nvidia-rs-0000:ee:00.0')
        link = Path('/sys/bus/pci/devices/0000:ee:00.0/driver')
        resolve = Path.resolve
        def fake_resolve(path, *args, **kwargs):
            if path == link:
                return Path('/fake/nvidia_rs' if state['loaded'] else '/fake/nvidia')
            return resolve(path, *args, **kwargs)
        def read_text(path, *args, **kwargs):
            if str(path) == '/proc/driver/nvidia/version':
                if not stock_driver:
                    raise FileNotFoundError(2, 'No such file or directory', str(path))
                return 'fixture stock version'
            if str(path) == '/sys/module/nvidia_rs/parameters/runtime_engines':
                return 'Y\n' if runtime else 'N\n'
            if str(path) == '/sys/module/nvidia_rs/parameters/bringup':
                return f'{bringup}\n'
            raise AssertionError(f'unexpected read: {path}')
        def read_bytes(path):
            self.assertEqual(path, ROOT / 'kernel-open/nvidia_rs.ko')
            return b'fixture module'
        def write_text(path, text, *args, **kwargs):
            if path == Path('/dev/kmsg'):
                state['marker'] = text.strip()
                return len(text)
            self.assertEqual(path, ROOT / 'reports/hardware-first-open-fixture.json')
            state['report'] = json.loads(text)
            return len(text)
        def run(command, **kwargs):
            command = list(command)
            state['calls'].append(command)
            output = ''; rc = 0
            if command[0] == 'modinfo':
                output = 'runtime_engines:runtime (bool)\n'
            elif command[0] == 'dmesg':
                state['logs'] += 1
                marker = state.get('marker')
                if marker:
                    output = marker + '\n'
                    if inventory:
                        output += log
                elif state['logs'] > 1 and inventory:
                    output = log
            elif command[0] == 'insmod':
                state['loaded'] = True
            elif command == ['rmmod', 'nvidia_rs']:
                state['loaded'] = False
            elif command[:2] == [expected_python, str(ROOT / 'tools/gpu_binding.py')]:
                self.assertIn(command[2], ('release', 'restore'))
                self.assertGreater(kwargs['timeout'], gpu_binding.LOCK_WAIT + 120)  # a restore can wait, then rmmod
                rc = int(bool(restore_error) and command[2] == 'restore')
                output = '{}'
                if command[2] == 'restore' and isinstance(restore_error, Exception):
                    raise restore_error
                if command[2] == 'release' and failed_release is not None:
                    if isinstance(failed_release, Exception):
                        raise failed_release
                    rc, output = 1, failed_release
            else:
                raise AssertionError(f'unexpected command: {command}')
            return subprocess.CompletedProcess(command, rc, output, '')
        def open_device(path, flags):
            self.assertEqual(path, node)
            if open_errno is not None:
                raise OSError(open_errno, 'fixture error')
            return 12345
        argv = [str(SCRIPT), '--pci', '0000:ee:00.0', '--confirm', '0000:ee:00.0', '--label', 'fixture']
        if bringup:
            argv += ['--bringup', str(bringup)]
        if runtime:
            argv += ['--module-param', 'runtime_engines=1']
        with contextlib.ExitStack() as stack:
            for target, replacement in (
                ('sys.argv', argv), ('sys.executable', expected_python), ('os.geteuid', lambda: 0), ('subprocess.run', run),
                ('os.open', open_device), ('os.close', lambda fd: self.assertEqual(fd, 12345)),
                ('pathlib.Path.read_text', read_text), ('pathlib.Path.read_bytes', read_bytes),
                ('pathlib.Path.write_text', write_text), ('pathlib.Path.write_bytes', lambda *a: self.fail('unexpected write')),
                ('pathlib.Path.exists', lambda path: path in (node, link)), ('pathlib.Path.resolve', fake_resolve),
            ):
                stack.enter_context(patch(target, replacement))
            stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
            with self.assertRaises(SystemExit) as result:
                runpy.run_path(str(SCRIPT), run_name='__main__')
        self.assertIsNotNone(state['report'])
        if failed_release is None:
            self.assertIn(['rmmod', 'nvidia_rs'], state['calls'])
            self.assertEqual(state['calls'][-2][2], 'restore')
        else:
            self.assertFalse({'insmod', 'rmmod'} & {call[0] for call in state['calls']})
        self.assertEqual(result.exception.code, 0 if state['report']['passed'] else 1)
        return state['report']

    def test_runtime_success_is_not_a_failure(self):
        self.assertTrue(self.exercise(runtime=True)['passed'])

    def test_clean_testbench_without_the_stock_driver_still_runs(self):
        # The gate must report what is missing, not abort on import because
        # /proc/driver/nvidia/version does not exist there.
        report = self.exercise(runtime=True, stock_driver=False)
        self.assertIsNone(report['original_version'])
        self.assertTrue(report['passed'])

    def test_runtime_refusal_is_not_success(self):
        self.assertFalse(self.exercise(runtime=True, open_errno=errno.EOPNOTSUPP)['passed'])

    def test_diagnostic_mode_still_expects_refusal(self):
        self.assertTrue(self.exercise(open_errno=errno.EOPNOTSUPP)['passed'])
        self.assertFalse(self.exercise()['passed'])

    def test_gsp_inventory_requires_the_level_zero_notes_for_this_chip(self):
        for boot42, family in [('16200000', 1), ('16700000', 2), ('17000000', 3),
                               ('17200000', 4), ('19200000', 5), ('18000000', 6),
                               ('1a000000', 8), ('1ab00000', 11), ('1b200000', 9),
                               ('1bb00000', 12), ('1bc00000', 12), ('1c000000', 9)]:
            with self.subTest(boot42=boot42):
                log = (f'nvidia_rs 0000:ee:00.0: inventory 000a00 {boot42}\n'
                       f'nvidia_rs 0000:ee:00.0: bringup note 47530002 {family:08x}\n'
                       'nvidia_rs 0000:ee:00.0: bringup note 47530001 00000001\n')
                self.assertTrue(self.exercise(open_errno=errno.EOPNOTSUPP, log=log)['passed'])

    def test_another_gpu_cannot_supply_the_inventory_or_mask_a_missing_stage(self):
        other = 'nvidia_rs 0000:ef:00.0: inventory 000a00 140000a1\n'
        target = 'nvidia_rs 0000:ee:00.0: inventory 000a00 19200000\n'
        notes = ('nvidia_rs 0000:ee:00.0: bringup note 47530002 00000005\n'
                 'nvidia_rs 0000:ee:00.0: bringup note 47530001 00000001\n')
        for log in [other + notes, other + target]:
            with self.subTest(log=log):
                self.assertFalse(self.exercise(open_errno=errno.EOPNOTSUPP, log=log)['passed'])
        mixed = other + target + notes.replace('ee:00.0', 'ef:00.0') + notes
        report = self.exercise(open_errno=errno.EOPNOTSUPP, log=mixed)
        self.assertTrue(report['passed'], report['error'])
        self.assertEqual(report['inventory'], {'000a00': '19200000'})
        self.assertEqual(report['bringup_notes'], ['47530002 00000005', '47530001 00000001'])
        self.assertIsNone(report['inventory_after_bringup'])

    def test_gsp_inventory_rejects_unconfirmed_refusal(self):
        inventory = 'nvidia_rs 0000:ee:00.0: inventory 000a00 19200000\n'
        family = 'nvidia_rs 0000:ee:00.0: bringup note 47530002 00000005\n'
        stage = 'nvidia_rs 0000:ee:00.0: bringup note 47530001 00000001\n'
        for notes in ['', family, stage, stage + family,
                      family.replace('00000005', '00000001') + stage,
                      (family + stage).replace('ee:00.0', 'ef:00.0'),
                      family + stage + stage.replace('00000001', '00000002')]:
            with self.subTest(notes=notes):
                report = self.exercise(open_errno=errno.EOPNOTSUPP, log=inventory + notes)
                self.assertFalse(report['passed'])
                self.assertIn('GSP', report['error'])
        self.assertTrue(self.exercise(runtime=True, log=inventory)['passed'])
        self.assertTrue(self.exercise(bringup=1, open_errno=errno.EOPNOTSUPP, log=inventory)['passed'])

    def test_positive_bringup_overrides_runtime_engines_to_expect_refusal(self):
        ok_rep = self.exercise(runtime=True, bringup=1, open_errno=errno.EOPNOTSUPP)
        self.assertTrue(ok_rep['passed'])
        self.assertTrue(ok_rep['runtime_engines'])
        self.assertFalse(ok_rep['effective_runtime_engines'])
        self.assertFalse(self.exercise(runtime=True, bringup=1)['passed'])

    def test_other_errors_restore_and_fail(self):
        for runtime in (False, True):
            self.assertFalse(self.exercise(runtime=runtime, open_errno=errno.EIO)['passed'])

    def test_runtime_success_does_not_bypass_other_gates(self):
        self.assertFalse(self.exercise(runtime=True, restore_error=True)['passed'])
        self.assertFalse(self.exercise(runtime=True, inventory=False)['passed'])

    def test_restore_that_times_out_keeps_the_report_and_the_first_failure(self):
        timeout = subprocess.TimeoutExpired(['gpu_binding.py', 'restore'], 900)
        report = self.exercise(runtime=True, restore_error=timeout)
        self.assertEqual((report['passed'], report['error']), (False, 'restore failed'))
        self.assertIn('timed out after 900 seconds', report['steps'][-1]['error'])
        report = self.exercise(runtime=True, open_errno=errno.EIO, restore_error=timeout)
        self.assertIn('unexpected first open result', report['error'])

    def test_uses_sys_executable_for_gpu_binding(self):
        # Non-FHS hosts (e.g. NixOS) do not have /usr/bin/python3; the helper
        # subprocess must reuse sys.executable.
        self.assertTrue(
            self.exercise(
                runtime=True,
                python_executable='/nix/store/fake-python3/bin/python3',
            )['passed']
        )


if __name__ == '__main__':
    unittest.main()
