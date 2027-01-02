#!/usr/bin/env python3
"""Run the real first-open script with all device/process I/O replaced by fixtures."""
import contextlib
import errno
import hashlib
import io
import itertools
import json
import os
from pathlib import Path
import re
import runpy
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'tools/run_hardware_first_open.py'
sys.path.insert(0, str(ROOT / 'tools'))
import dma_retention  # noqa: F401  (patched below)
import gpu_binding


class FirstOpenVerdict(unittest.TestCase):
    def exercise(self, runtime=False, bringup=0, open_errno=None, restore_error=False, inventory=True,
                 stock_driver=True, python_executable=None, log='nvidia_rs 0000:ee:00.0: inventory 000a00 140000a1\n',
                 failed_release=None, helper_there=False, refused=None, claim=None,
                 missing=None, dirty=False, override='(null)', rival=False, at_unbind=None, ends=SystemExit, times_out=None, no_node=False, open_hangs=None,
                 foreign_mark=False, unbind_failed=False, health=((0, None),), answer=None, stop=None, link_error=None, mark_error=None,
                 step_stuck=False, report_errors=()):
        # `refused` is an insmod or rmmod of a module that fails, or the unbind, `times_out` one that is ended after its time. `claim` says since when the helper
        # module holds a retained PCI claim: 'before' the run or from the 'unbind' on. `rival`: another tool loads
        # nvidia_rs 'before' the run, or for this GPU first, 'late' so that only the driver of the GPU shows it, or
        # 'later', right after the teardown looked for it. `restore_error`: the restore is 'refused' and keeps the mark, or
        # its 'bind' fails, its 'verify' fails with the GPU bound, or it raises that exception, all after it took the mark away.
        # An OSError is raised instead of a start. `at_unbind` is called in the unbind, `ends` is what the script ends with.
        # `no_node`: the device node never appears. `open_hangs`: the first open is over only after SIGKILL ('killable') or not
        # even then ('stuck'). `foreign_mark`: the mark changed in the release.
        # `health`: what kernel_health() says after the release, after the load, before the first open and before the teardown;
        # the last one stays. self.trace has these looks and what is done with the opener between the self.steps. `answer`: status and output of the process of the first open
        # instead of its own. `stop`: the step in which a signal arrives, or 'open', or 'health 1' for the first look
        # at the health and so on, and that signal.
        # `link_error`, `mark_error`: what a look at the driver of the GPU raises, and a look at the mark after the restore.
        # `step_stuck`: SIGKILL does not end a step that timed out, or cannot be sent when it is 'kill'.
        # `report_errors`: for each write of the report what it raises, or None, and when: 'create', 'write' or 'replace'.
        # `unbind_failed`: the release that failed after its first write left the GPU with the original driver.
        # No real child process, device open, sysfs access or file write is allowed.
        expected_python = python_executable or sys.executable
        core, helper = 'nvidia_rs', 'nvidia_rs_dma_retention'
        state = {'driver': 'nvidia', 'modules': [helper] * helper_there + [core] * (rival == 'before'), 'claim': claim == 'before',
                 'logs': 0, 'calls': [], 'report': None, 'new': {}, 'writes': 0}
        mark = gpu_binding.dirty_sentinel('0000:ee:00.0')
        trace = self.trace = []
        self.marks, looks = {mark} if dirty else set(), list(health)
        tokens = []

        def set_mark(bdf, token):
            self.assertEqual((bdf, self.marks), ('0000:ee:00.0', set()))
            self.assertRegex(token, '^[0-9a-f-]{36}$')
            self.marks.add(mark)
            tokens.append(token)
        node = Path('/dev/nvidia-rs-0000:ee:00.0')
        link = Path('/sys/bus/pci/devices/0000:ee:00.0/driver')
        def read_text(path, *args, **kwargs):
            if str(path) == '/proc/driver/nvidia/version':
                if not stock_driver:
                    raise FileNotFoundError(2, 'No such file or directory', str(path))
                return 'fixture stock version'
            if str(path) == '/sys/module/nvidia_rs/parameters/runtime_engines':
                return 'Y\n' if runtime else 'N\n'
            if str(path) == '/sys/module/nvidia_rs/parameters/bringup':
                return f'{bringup}\n'
            if path == link.with_name('driver_override'):
                return f'{override}\n'
            if path == gpu_binding.OLD_MARK_DIR / '0000:ee:00.0_dirty_boot_id':
                raise FileNotFoundError(2, 'No such file or directory', str(path))
            raise AssertionError(f'unexpected read: {path}')
        def read_bytes(path):
            self.assertIn(path, (ROOT / 'kernel-open/nvidia_rs.ko', ROOT / 'kernel-open/nvidia_rs_dma_retention.ko'))
            if path.name == missing:
                raise FileNotFoundError(2, 'No such file or directory', str(path))
            return b'fixture module'
        readlink = os.readlink
        def fake_readlink(path, *args, **kwargs):
            if path != link:
                return readlink(path, *args, **kwargs)
            bound = state['driver']
            if state.pop('later', False):
                state['modules'].append(core)
                state['driver'] = core
            if link_error:
                raise link_error
            if bound is None:
                raise FileNotFoundError(2, 'No such file or directory', str(path))
            return f'/fake/{bound}'
        def kernel_health():
            trace.append('health')
            if stop and stop[0] == f"health {trace.count('health')}":
                signal.raise_signal(stop[1])
            return looks.pop(0) if len(looks) > 1 else looks[0]
        def exists(path):
            if path == node:
                return not no_node
            return path == link.with_name('driver_override') or path.parent == Path('/sys/module') and path.name in state['modules']
        def write_text(path, text, *args, **kwargs):
            if path == Path('/dev/kmsg'):
                state['marker'] = text.strip()
                return len(text)
            self.fail(f'unexpected write: {path}')
        def fail_report(step):
            error, when = (*report_errors, *[(None, '')] * 2)[state['writes'] - 1]
            if when == step:
                raise error
        def mkstemp(dir, prefix):
            self.assertEqual((dir, prefix), (ROOT / 'reports', '.first-open-'))
            state['writes'] += 1
            fail_report('create')
            handle, name = os.memfd_create('report'), f"{dir}/{prefix}{state['writes']}"
            state['new'][name] = open(os.dup(handle), 'rb')
            return handle, name
        def fchmod(_handle, _mode):
            fail_report('write')
        def replace(new, path):
            self.assertEqual(path, ROOT / 'reports/hardware-first-open-fixture.json')
            fail_report('replace')
            with state['new'].pop(new) as file:
                file.seek(0)
                state['report'] = json.load(file)
        def unlink(new):
            state['new'].pop(new).close()  # only what this write made
        def run(command, **kwargs):
            command = list(command)
            state['calls'].append(command)
            if command[0] in ('insmod', 'rmmod', 'sh'):
                trace.append('unbind' if command[0] == 'sh' else f'{command[0]} {Path(command[1]).stem}')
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
            elif command[0] in ('insmod', 'rmmod'):
                name = Path(command[1]).stem
                # DMA ownership pins a bound nvidia_rs, a claim or nvidia_rs the helper.
                in_use = state['driver'] == core if name == core else state['claim'] or core in state['modules']
                if rival and command[0] == 'insmod' and name == core:
                    state['later'] = rival == 'later'
                    if rival is True:
                        state['modules'].append(core)
                    if rival != 'later':
                        state['driver'] = core
                    return subprocess.CompletedProcess(command, 1, '', 'insmod: ERROR: File exists')
                self.assertTrue(self.marks)
                if stop and stop[0] == f'{command[0]} {name}':
                    signal.raise_signal(stop[1])
                if f'{command[0]} {name}' == times_out:
                    raise subprocess.TimeoutExpired(command, kwargs['timeout'])
                rc = int(f'{command[0]} {name}' == refused or command[0] == 'rmmod' and in_use)
                if rc == 0:
                    (state['modules'].append if command[0] == 'insmod' else state['modules'].remove)(name)
                    if command[0] == 'insmod' and name == core:
                        state['driver'] = core
            elif command[0] == 'sh':
                self.assertEqual(command[1:], ['-c', 'echo "$0" > /sys/bus/pci/drivers/nvidia_rs/unbind', '0000:ee:00.0'])
                self.assertEqual(state['driver'], core)
                if at_unbind:
                    at_unbind()
                rc = int(refused == 'unbind')
                if rc == 0:
                    state['driver'] = None
                    state['claim'] = state['claim'] or claim == 'unbind'
            elif command[:2] == [expected_python, str(ROOT / 'tools/gpu_binding.py')]:
                self.assertIn(command[2], ('release', 'restore'))
                self.assertEqual(command[4:], ['--lock-held', 'RUN', *(['--after-teardown', *tokens] if command[2] == 'restore' else [])])
                self.assertEqual((self.locked, self.marks), (True, {mark}))
                self.assertGreater(kwargs['timeout'], gpu_binding.LOCK_WAIT + 120)  # a restore can wait, then rmmod
                rc = int(bool(restore_error) and command[2] == 'restore')
                output = '{"error": "the restore was refused"}' if rc else '{}'
                if command[2] == 'restore' and isinstance(restore_error, OSError):
                    raise restore_error
                if command[2] == 'restore' and restore_error == 'verify':
                    state['driver'] = 'nvidia'
                if command[2] == 'restore' and restore_error != 'refused':
                    self.marks.clear()
                if command[2] == 'restore' and isinstance(restore_error, Exception):
                    raise restore_error
                if command[2] == 'release' and stop and stop[0] == 'release':
                    signal.raise_signal(stop[1])
                if command[2] == 'release' and failed_release is not None:
                    if isinstance(failed_release, Exception):
                        state['driver'] = 'nvidia' if unbind_failed else None
                        raise failed_release
                    rc, output = 1, failed_release
                    if '"released"' in output and not unbind_failed:
                        state['driver'] = None
                elif rc == 0:
                    state['driver'] = None if command[2] == 'release' else 'nvidia'
            else:
                raise AssertionError(f'unexpected command: {command}')
            return subprocess.CompletedProcess(command, rc, output, '')
        def open_device(path, flags):
            self.assertEqual(path, str(node))
            if open_errno is not None:
                raise OSError(open_errno, 'fixture error')
            return 12345
        class Child:
            """A step: its result is that of run()."""
            pid, returncode, killed = 4343, None, False

            def __init__(child, command, **kwargs):
                self.assertIs(kwargs['close_fds'], False)  # it has the lock as long as it lives
                self.assertGreaterEqual(signal.pthread_sigmask(signal.SIG_BLOCK, ()), set(gpu_binding.STOP_SIGNALS))
                child.command = command

            def communicate(child, timeout):
                if not child.killed:
                    result = run(child.command, timeout=timeout)
                    child.returncode = result.returncode
                    return result.stdout, result.stderr
                self.assertLessEqual(timeout, 60)
                if step_stuck:
                    raise subprocess.TimeoutExpired(child.command, timeout)
                child.returncode = -9
                return '', ''

            def kill(child):
                child.killed = True
                if step_stuck == 'kill':
                    raise PermissionError(1, 'kill')

            def poll(child):
                return child.returncode
        class Opener(Child):
            pid = 4242

            def __init__(opener, command, **kwargs):
                super().__init__(command, **kwargs)
                self.assertEqual((command[:2], command[3:]), ([expected_python, '-c'], [str(node)]))
                trace.append('open')
                self.assertFalse(kwargs.get('text'))

            def communicate(opener, timeout):
                trace.append('communicate')
                self.assertLessEqual(timeout, 60)
                if stop and stop[0] == 'open' and not opener.killed:
                    signal.raise_signal(stop[1])
                if answer:
                    opener.returncode, output = answer
                    return output, None
                if open_hangs and (not opener.killed or open_hangs == 'stuck'):
                    raise subprocess.TimeoutExpired(opener.command, timeout)
                opener.returncode, output = -9 if opener.killed else 0, io.StringIO()
                if not opener.killed:
                    with patch('sys.argv', ['-c', *opener.command[3:]]), contextlib.redirect_stdout(output):
                        exec(opener.command[2], {})
                return output.getvalue().encode(), None
        def lexists(path):
            if mark_error and any(call[2:3] == ['restore'] for call in state['calls']):
                raise mark_error
            return path in self.marks
        def take_mark(bdf, token):
            self.assertEqual((bdf, [token]), ('0000:ee:00.0', tokens))
            if foreign_mark:
                raise SystemExit('is not the mark of this run')
            self.marks.remove(mark)
        self.calls, self.locked = state['calls'], False
        argv = [str(SCRIPT), '--pci', '0000:ee:00.0', '--confirm', '0000:ee:00.0', '--label', 'fixture']
        if bringup:
            argv += ['--bringup', str(bringup)]
        if runtime:
            argv += ['--module-param', 'runtime_engines=1']
        with contextlib.ExitStack() as stack:
            for target, replacement in (
                ('sys.argv', argv), ('sys.executable', expected_python), ('os.geteuid', lambda: 0), ('subprocess.run', run),
                ('subprocess.Popen', lambda command, **kwargs: (Opener if command[1] == '-c' and command[0] != 'sh' else Child)(command, **kwargs)), ('time.sleep', lambda seconds: None), ('gpu_binding.lexists', lexists),
                ('os.open', open_device), ('os.close', lambda fd: self.assertEqual(fd, 12345)),
                ('pathlib.Path.read_text', read_text), ('pathlib.Path.read_bytes', read_bytes),
                ('pathlib.Path.write_text', write_text), ('pathlib.Path.write_bytes', lambda *a: self.fail('unexpected write')),
                ('pathlib.Path.exists', exists), ('os.readlink', fake_readlink),
                ('gpu_binding.set_mark', set_mark),
                ('gpu_binding.kernel_health', kernel_health),
                ('gpu_binding.take_mark', take_mark), ('pathlib.Path.unlink', lambda *a, **k: self.fail('unexpected unlink')),
                ('tempfile.mkstemp', mkstemp), ('os.fchmod', fchmod), ('os.replace', replace), ('os.unlink', unlink),
                ('gpu_binding.lock_host', lambda: setattr(self, 'locked', True)), ('gpu_binding.lock_run', lambda _lock: 'RUN'),
                ('dma_retention.state', lambda *_: 'retained' if state['claim'] and helper in state['modules'] else 'free'),
            ):
                stack.enter_context(patch(target, replacement))
            stdout = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            for stopping in gpu_binding.STOP_SIGNALS:  # whatever goes wrong
                stack.callback(signal.signal, stopping, signal.getsignal(stopping))
            stderr = stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
            handlers = [signal.getsignal(stopping) for stopping in gpu_binding.STOP_SIGNALS]
            with self.assertRaises(ends) as result:
                runpy.run_path(str(SCRIPT), run_name='__main__')
            self.assertEqual([signal.getsignal(stopping) for stopping in gpu_binding.STOP_SIGNALS], handlers)
        self.stderr, self.stdout, self.report = stderr.getvalue(), stdout.getvalue(), state['report']
        self.assertEqual(state['new'], {})  # nothing is left beside the report
        self.steps = [step for step in trace if step.startswith(('unbind', 'insmod ', 'rmmod '))]
        self.restored = [str(ROOT / 'tools/gpu_binding.py'), 'restore'] in [call[1:3] for call in state['calls']]
        self.assertLessEqual(self.marks, {mark})
        self.modules, self.driver = state['modules'], state['driver']
        if report_errors:
            return result.exception
        if claim == 'before' or rival == 'before' or dirty or override != '(null)' or ends not in (SystemExit, KeyboardInterrupt):
            self.assertIsNone(state['report'])
            return result.exception
        self.assertIsNotNone(state['report'])
        if ends is KeyboardInterrupt:  # the report from before the evaluation
            self.assertEqual((state['report']['passed'], state['report']['driver_final']), (False, self.driver))
            self.assertTrue(state['report']['error'])
            self.assertEqual('NOT RESTORED: ' in state['report']['error'], 'NOT RESTORED: ' in self.stderr)
            return state['report']
        if failed_release is not None:
            self.assertEqual(self.steps, [])
            self.assertEqual(bool(self.marks), foreign_mark or 'NOT RESTORED: ' in state['report']['error'])
        elif refused is None and times_out is None and not no_node and not open_hangs and health == ((0, None),) and not answer and open_errno != errno.ETIMEDOUT and claim is None and not rival:
            helpers = [] if helper_there else [helper]
            self.assertEqual(self.steps, [*(f'insmod {name}' for name in (*helpers, core)), 'unbind',
                                          *(f'rmmod {name}' for name in (core, *helpers))])
            self.assertTrue(self.restored)
            self.assertEqual(bool(self.marks), restore_error == 'refused' or isinstance(restore_error, OSError))
        self.assertEqual(result.exception.code, 0 if state['report']['passed'] else 1)
        return state['report']

    def test_runtime_success_is_not_a_failure(self):
        report = self.exercise(runtime=True)
        self.assertTrue(report['passed'])
        self.assertEqual(report['helper_file_sha256'], hashlib.sha256(b'fixture module').hexdigest())

    def test_a_report_that_cannot_be_written_fails_the_run_and_keeps_the_earlier_one(self):
        self.usual_stops()
        full = OSError(errno.ENOSPC, 'No space left on device')
        for when in ('create', 'write', 'replace'):
            with self.subTest(when=when):
                # The first one: the evaluation still runs, and its report says so.
                ended = self.exercise(runtime=True, report_errors=((full, when),))
                self.assertEqual((ended.code, self.report['passed'], self.restored), (1, False, True))
                self.assertIn('module_loaded_final', self.report)
                for said in (self.report['error'], self.stderr):
                    self.assertIn('No space left on device', said)
                # Only the second one.
                ended = self.exercise(runtime=True, report_errors=((None, ''), (full, when)))
                self.assertEqual((ended.code, self.report['error']), (1, 'the run ended before its evaluation'))
                self.assertIn('No space left on device', self.stdout)
                # Both, and a Ctrl-C in the second one.
                self.assertEqual(self.exercise(runtime=True, report_errors=((full, when), (full, when))).code, 1)
                self.assertIsNone(self.report)
                self.assertEqual(self.stdout.count('cannot write'), 2)
                self.exercise(runtime=True, report_errors=((None, ''), (KeyboardInterrupt(), when)), ends=KeyboardInterrupt)
                self.assertEqual((self.report['passed'], self.report['error']), (False, 'the run ended before its evaluation'))

    def test_a_helper_module_that_was_there_stays(self):
        report = self.exercise(runtime=True, helper_there=True)
        self.assertTrue(report['passed'])
        self.assertTrue(report['helper_already_loaded'])

    def test_a_refused_load_fails_the_run_and_still_restores(self):
        load_helper, load_core = 'insmod nvidia_rs_dma_retention', 'insmod nvidia_rs'
        for refused, steps in ((load_helper, [load_helper]),
                               (load_core, [load_helper, load_core, 'rmmod nvidia_rs_dma_retention'])):
            with self.subTest(refused=refused):
                report = self.exercise(runtime=True, refused=refused)
                self.assertFalse(report['passed'])
                self.assertIn(f'{refused}.ko failed', report['error'])
                self.assertEqual((self.steps, self.modules), (steps, []))
                self.assertTrue(self.restored)
                self.assertFalse(self.marks)

    def test_a_command_that_timed_out_keeps_the_gpu_from_the_original_driver(self):
        load_helper, load_core = 'insmod nvidia_rs_dma_retention', 'insmod nvidia_rs'
        for times_out, steps in ((load_helper, []), (load_core, [load_helper, 'rmmod nvidia_rs_dma_retention'])):
            with self.subTest(times_out=times_out):
                report = self.exercise(runtime=True, times_out=times_out)
                self.assertFalse(report['passed'])
                self.assertIn('NOT RESTORED: a step timed out', report['error'])
                self.assertEqual(([step for step in self.steps if step != times_out], self.modules), (steps, []))
                self.assertEqual((self.restored, self.driver), (False, None))
                self.assert_restore_by_hand_is_refused()

    def test_nothing_is_torn_down_while_a_step_that_timed_out_is_still_there(self):
        load_helper, load_core = 'insmod nvidia_rs_dma_retention', 'insmod nvidia_rs'
        for (times_out, steps, ours), step_stuck in itertools.product((
                (load_helper, [load_helper], 'nothing'), (load_core, [load_helper, load_core], 'nvidia_rs_dma_retention')), (True, 'kill')):
            with self.subTest(times_out=times_out, step_stuck=step_stuck):
                self.exercise(runtime=True, times_out=times_out, step_stuck=step_stuck)
                self.assertEqual((self.steps, self.restored), (steps, False))
                self.assertIn('NOT RESTORED: process 4343 of a step that timed out is still there, so nothing was torn down '
                              f'(loaded by this run: {ours})', self.stderr)
                self.assert_restore_by_hand_is_refused()
        # In the teardown and the restore the run ends as well, with its report.
        report = self.exercise(runtime=True, times_out='rmmod nvidia_rs', step_stuck=True)
        self.assertIn('NOT RESTORED: the teardown broke off', report['error'])
        self.exercise(runtime=True, restore_error=subprocess.TimeoutExpired(['gpu_binding.py', 'restore'], 900), step_stuck=True)
        self.assertIn('RESTORE FAILED: ', self.stderr)

    def test_a_first_open_that_timed_out_keeps_the_gpu_from_the_original_driver(self):
        torn_down = ['insmod nvidia_rs_dma_retention', 'insmod nvidia_rs', 'unbind', 'rmmod nvidia_rs', 'rmmod nvidia_rs_dma_retention']
        for options, said, steps in (({'open_errno': errno.ETIMEDOUT}, 'ETIMEDOUT', torn_down),
                                     ({'no_node': True}, 'did not appear', torn_down),
                                     ({'open_hangs': 'killable'}, 'timed out after 60 seconds', torn_down),
                                     # Killed by somebody else, or an answer that is none.
                                     *(({'answer': answer}, 'it is not known how the first open ended', torn_down)
                                       for answer in ((-9, b''), (-9, b'0\n'), (1, b''), (0, b''), (0, b'0'), (0, b'x\n'), (0, b'0\n0\n'),
                                                     (0, b'99999\n'), (0, b'4096\n'), (0, b'01\n'), (0, b'00\n'), (0, b'0\r\n'), (0, b'0\r'),
                                                     (0, b'-5\n'), (0, b' 5\n'), (0, '\u0665\n'.encode()))),
                                     # Nothing may take the GPU away under an open that goes on.
                                     ({'open_hangs': 'stuck'}, 'process 4242 of a step that timed out is still there, so nothing was torn down', torn_down[:2])):
            for runtime in (True, False):
                with self.subTest(options=options, runtime=runtime):
                    report = self.exercise(runtime=runtime, **options)
                    self.assertFalse(report['passed'])
                    self.assertIn('NOT RESTORED: ', report['error'])
                    self.assertIn(said, report['error'])
                    self.assertEqual((self.steps, self.restored), (steps, False))
                    self.assertEqual(self.driver, None if steps == torn_down else 'nvidia_rs')
                    self.assert_restore_by_hand_is_refused()

    def test_nothing_touches_the_gpu_of_a_host_that_is_not_healthy(self):
        self.usual_stops()
        ok, loads = (0, None), ['insmod nvidia_rs_dma_retention', 'insmod nvidia_rs']
        opens = ['open', 'communicate']
        whole = ['health', *loads, 'health', 'health', *opens, 'health', 'unbind', 'rmmod nvidia_rs', 'rmmod nvidia_rs_dma_retention']
        for runtime in (True, False):
            self.exercise(runtime=runtime)
            self.assertEqual((self.trace, self.restored), (whole, True))
        both = 'nvidia_rs_dma_retention, nvidia_rs'
        for reason in ((128, 'the kernel has oopsed'), (0, 'D-state NVIDIA kernel task detected (D nv_open_q)'),
                       (None, 'cannot tell whether the kernel is healthy')):
            # The look that is bad, all that was done up to it, the modules of this run, and what else goes wrong. Each later look
            # is good again, which changes nothing.
            for bad, when, trace, ours, options in (
                    (0, 'after the release', whole[:1], 'nothing', {}),
                    (1, 'after the load', whole[:4], both, {}),
                    (1, 'after the load', whole[:4], both, {'no_node': True}),
                    *((1, 'after the load', whole[:4], both, {'stop': ('insmod nvidia_rs', stop), 'ends': KeyboardInterrupt})
                      for stop in gpu_binding.STOP_SIGNALS),
                    (1, 'before the teardown', whole[:3], 'nvidia_rs_dma_retention', {'refused': 'insmod nvidia_rs'}),
                    (1, 'a step timed out; before the teardown', whole[:3], 'nvidia_rs_dma_retention', {'times_out': 'insmod nvidia_rs'}),
                    (1, 'before the teardown', whole[:2], 'nothing', {'refused': 'insmod nvidia_rs_dma_retention'}),
                    (2, 'before the first open', whole[:5], both, {}),
                    (2, 'a step timed out; before the teardown', whole[:5], both, {'no_node': True}),
                    (3, 'before the teardown', whole[:8], both, {}),
                    (3, 'before the teardown', whole[:8], both, {'open_errno': errno.EIO}),
                    (3, 'it is not known how the first open ended; before the teardown', whole[:8], both, {'answer': (-9, b'')}),
                    (3, 'a step timed out; before the teardown', [*whole[:7], 'communicate', 'health'], both, {'open_hangs': 'stuck'})):
                for runtime in (True, False):
                    with self.subTest(reason=reason, bad=bad, options=options, runtime=runtime):
                        self.exercise(runtime=runtime, health=(*[ok] * bad, reason, ok), **options)
                        want = trace if trace[-1] == 'health' else [*trace, 'health']
                        self.assertEqual((self.trace, self.restored), (want, False))
                        first, _, look = when.rpartition('; ')
                        self.assertIn(f"NOT RESTORED: {first + '; ' if first else ''}{reason[1]} {look}, so nothing was torn down "
                                      f'(loaded by this run: {ours})', self.stderr)
                        self.assert_restore_by_hand_is_refused()

    def test_a_stop_signal_during_a_bad_look_at_the_health_does_not_hide_it(self):
        self.usual_stops()
        ok, bad = (0, None), (0, 'D-state NVIDIA kernel task detected (D nv_open_q)')
        whens = ('after the release', 'after the load', 'before the first open', 'before the teardown')
        for (look, when), stop in itertools.product(enumerate(whens, 1), gpu_binding.STOP_SIGNALS):
            with self.subTest(when=when, stop=stop.name):
                self.exercise(runtime=True, health=(*[ok] * (look - 1), bad, ok), stop=(f'health {look}', stop), ends=KeyboardInterrupt)
                self.assertEqual((self.trace.count('open'), self.restored), (int(look == 4), False))
                self.assertEqual(self.steps, ['insmod nvidia_rs_dma_retention', 'insmod nvidia_rs'] if look > 1 else [])
                self.assertIn(f"NOT RESTORED: {bad[1]} {when}, so nothing was torn down (loaded by this run: "
                              f"{'nvidia_rs_dma_retention, nvidia_rs' if look > 1 else 'nothing'})", self.stderr)
                self.assert_restore_by_hand_is_refused()
            with self.subTest(when=when, stop=stop.name, health='good'):  # then everything goes back
                self.exercise(runtime=True, stop=(f'health {look}', stop), ends=KeyboardInterrupt)
                self.assertEqual((self.restored, self.driver, self.modules, self.marks), (True, 'nvidia', [], set()))

    def test_a_restore_that_failed_is_told_before_a_stop_signal_ends_the_run(self):
        self.usual_stops()
        timeout = subprocess.TimeoutExpired(['gpu_binding.py', 'restore'], 900)
        io_error = OSError(errno.EIO, 'Input/output error')
        for stop in (None, *gpu_binding.STOP_SIGNALS):
            for restore_error, said, bound, left, options in (
                    ('refused', 'the restore was refused', None, 'still there', {}), ('bind', 'the restore was refused', None, 'gone', {}),
                    ('verify', 'the restore was refused', 'nvidia', 'gone', {}), (timeout, 'timed out after 900 seconds', None, 'gone', {}),
                    (OSError(errno.EAGAIN, 'no process'), 'no process', None, 'still there', {}),
                    ('refused', 'the restore was refused', None, 'unknown ([Errno 5] Input/output error)', {'mark_error': io_error})):
                with self.subTest(stop=stop, restore_error=restore_error, left=left):
                    if stop:
                        options = {**options, 'stop': ('rmmod nvidia_rs', stop), 'ends': KeyboardInterrupt}
                    self.exercise(runtime=True, restore_error=restore_error, **options)
                    mark = gpu_binding.dirty_sentinel('0000:ee:00.0')
                    self.assertRegex(self.stderr, f'RESTORE FAILED: .*{said}\n0000:ee:00.0 is bound to {bound} now, and {mark} is {re.escape(left)}\n')
                    self.assertEqual(bool(self.marks), left != 'gone')
        # A driver that cannot be told is not "None".
        report = self.exercise(runtime=True, link_error=io_error, refused='rmmod nvidia_rs')
        self.assertIn('0000:ee:00.0 is bound to unknown ([Errno 5] Input/output error) now', report['error'])
        # The failure before it stays the first one.
        report = self.exercise(runtime=True, open_errno=errno.EIO, restore_error='bind')
        self.assertEqual(report['error'], 'unexpected first open result EIO')
        self.assertIn('RESTORE FAILED: ', self.stderr)

    def test_a_stop_signal_does_not_hide_a_timeout_or_skip_the_cleanup(self):
        self.usual_stops()
        for stop in gpu_binding.STOP_SIGNALS:
            for options, last, said in (({'open_hangs': 'killable'}, 'rmmod nvidia_rs_dma_retention', 'a step timed out'),
                                        ({'open_hangs': 'stuck'}, 'insmod nvidia_rs', 'process 4242 of a step that timed out is still there'),
                                        ({'answer': (-9, b'')}, 'rmmod nvidia_rs_dma_retention', 'it is not known how')):
                with self.subTest(stop=stop.name, options=options):
                    self.exercise(runtime=True, stop=('open', stop), ends=KeyboardInterrupt, **options)
                    self.assertEqual((self.steps[-1], self.restored), (last, False))
                    self.assertIn(f'NOT RESTORED: {said}', self.stderr)
                    self.assert_restore_by_hand_is_refused()
            # During the load, or an open that ends well: everything goes back.
            for at in ('insmod nvidia_rs_dma_retention', 'insmod nvidia_rs', 'open', 'rmmod nvidia_rs'):
                with self.subTest(stop=stop.name, at=at):
                    self.exercise(runtime=True, stop=(at, stop), ends=KeyboardInterrupt)
                    self.assertEqual((self.restored, self.driver, self.modules, self.marks), (True, 'nvidia', [], set()))
        # nohup stays in force.
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        self.assertTrue(self.exercise(runtime=True, stop=('open', signal.SIGHUP))['passed'])

    def test_a_release_that_timed_out_keeps_the_mark_and_recommends_no_restore(self):
        self.usual_stops()
        timeout = subprocess.TimeoutExpired(['gpu_binding.py', 'release'], 900)
        for unbind_failed, step_stuck, stop in itertools.product((True, False), (True, False), (None, *gpu_binding.STOP_SIGNALS)):
            with self.subTest(unbind_failed=unbind_failed, step_stuck=step_stuck, stop=stop):
                ended = self.exercise(runtime=True, failed_release=timeout, unbind_failed=unbind_failed, step_stuck=step_stuck,
                                      **({'stop': ('release', stop), 'ends': KeyboardInterrupt} if stop else {}))
                self.assertIn('NOT RESTORED: a step timed out', ended['error'])  # in the report
                if not stop:
                    self.assertIn('timed out after 900 seconds', ended['error'])  # not after the wait for the killed process
                self.assertEqual((self.steps, self.restored, self.trace), ([], False, []))
                self.assertIn('NOT RESTORED: a step timed out, and it is not known whether the release changed anything. '
                              f"0000:ee:00.0 is bound to {'nvidia' if unbind_failed else None} now. Do not bind it", self.stderr)
                self.assertNotIn('gpu_binding.py restore', self.stderr)
                self.assert_restore_by_hand_is_refused()

    def test_a_stop_signal_waits_for_the_answer_of_the_release(self):
        self.usual_stops()
        for stop in gpu_binding.STOP_SIGNALS:
            for options, restored in (({}, True), ({'failed_release': '{"error": "busy"}'}, False)):
                with self.subTest(stop=stop.name, options=options):
                    self.exercise(runtime=True, stop=('release', stop), ends=KeyboardInterrupt, **options)
                    self.assertEqual((self.restored, self.driver, self.modules, self.marks), (restored, 'nvidia', [], set()))
                    self.assertNotIn('NOT RESTORED', self.stderr)

    def test_a_mark_that_changed_during_a_refused_release_stays(self):
        report = self.exercise(runtime=True, failed_release='{"error": "busy"}', foreign_mark=True)
        self.assertIn('release refused, nothing was changed: busy; is not the mark of this run', report['error'])
        self.assert_restore_by_hand_is_refused()

    def test_the_original_driver_does_not_get_the_gpu_back_after_an_unresolved_teardown(self):
        loads = ['insmod nvidia_rs_dma_retention', 'insmod nvidia_rs']
        unloads = ['unbind', 'rmmod nvidia_rs', 'rmmod nvidia_rs_dma_retention']
        for options, steps, said, driver, left in (
                ({'refused': 'unbind'}, loads + unloads[:1], 'the unbind from nvidia_rs failed', 'nvidia_rs', 2),
                ({'refused': 'rmmod nvidia_rs'}, loads + unloads[:2], 'rmmod nvidia_rs failed', None, 2),
                ({'refused': 'rmmod nvidia_rs_dma_retention'}, loads + unloads, 'rmmod nvidia_rs_dma_retention failed', None, 1),
                ({'claim': 'unbind'}, loads + unloads, 'rmmod nvidia_rs_dma_retention failed', None, 1),
                # Nothing tries to unload a helper that was there, so only the claim itself shows.
                ({'claim': 'unbind', 'helper_there': True}, [loads[1], *unloads[:2]],
                 'the state of nvidia_rs_dma_retention is retained', None, 1),
                # Another tool was faster: its module and its GPU stay as they are.
                ({'rival': True}, loads, 'nvidia_rs is loaded, but not known to be from this run', 'nvidia_rs', 2),
                ({'rival': 'late'}, loads, 'nvidia_rs is loaded, but not known to be from this run', 'nvidia_rs', 1),
                # It uses the helper of this run now.
                ({'rival': 'later'}, [*loads, unloads[2]], 'rmmod nvidia_rs_dma_retention failed', 'nvidia_rs', 2)):
            with self.subTest(options=options):
                report = self.exercise(runtime=True, **options)
                self.assertFalse(report['passed'])
                self.assertIn(f'NOT RESTORED: {said}', report['error'])
                self.assertEqual((self.steps, len(self.modules)), (steps, left))
                self.assertFalse(self.restored)
                self.assertEqual(report['driver_final'], driver)
                self.assert_restore_by_hand_is_refused()

    def usual_stops(self):
        """The handlers of a tool that is started in a terminal, until the test is over."""
        for stop in gpu_binding.STOP_SIGNALS:
            before = signal.signal(stop, signal.default_int_handler if stop == signal.SIGINT else signal.SIG_DFL)
            self.addCleanup(signal.signal, stop, before)

    def assert_restore_by_hand_is_refused(self):
        with tempfile.TemporaryDirectory() as old, patch('gpu_binding.OLD_MARK_DIR', Path(old)), \
                patch('gpu_binding.lexists', lambda path: path in self.marks), \
                self.assertRaisesRegex(SystemExit, 'reboot before rebinding'):
            gpu_binding.refuse_dirty('0000:ee:00.0')

    def test_a_gpu_that_could_not_go_back_stops_the_run_before_anything_changes(self):
        reboot = 'reboot before rebinding stock nvidia'
        for options, said in (({'helper_there': True, 'claim': 'before'}, reboot), ({'dirty': True}, reboot),
                              ({'rival': 'before'}, 'nvidia_rs is already loaded'),
                              *(({'override': name}, f"the driver_override of 0000:ee:00.0 is '{name}'")
                                for name in ('vfio-pci', 'nvidia', ' '))):
            with self.subTest(options=options):
                ended = self.exercise(runtime=True, **options)
                self.assertIn(said, ended.code)
                self.assertEqual((self.steps, self.restored, self.driver), ([], False, 'nvidia'))
                self.assertEqual(bool(self.marks), 'dirty' in options)

    def test_a_run_that_is_killed_in_the_teardown_leaves_the_mark(self):
        class Killed(BaseException):
            pass

        def kill():
            raise Killed

        self.exercise(runtime=True, at_unbind=kill, ends=Killed)
        self.assertFalse(self.restored)
        self.assert_restore_by_hand_is_refused()

    def test_ctrl_c_in_the_teardown_waits_until_the_gpu_is_back(self):
        before = signal.signal(signal.SIGINT, signal.default_int_handler)
        self.addCleanup(signal.signal, signal.SIGINT, before)
        self.exercise(runtime=True, at_unbind=lambda: signal.raise_signal(signal.SIGINT), ends=KeyboardInterrupt)
        self.assertEqual((self.steps[-3:], self.modules), (['unbind', 'rmmod nvidia_rs', 'rmmod nvidia_rs_dma_retention'], []))
        self.assertEqual((self.restored, self.driver, self.marks), (True, 'nvidia', set()))

    def test_a_missing_helper_file_stops_before_anything_changes(self):
        for missing in ('nvidia_rs.ko', 'nvidia_rs_dma_retention.ko'):
            with self.subTest(missing=missing), self.assertRaisesRegex(FileNotFoundError, missing):
                self.exercise(runtime=True, missing=missing)
            self.assertFalse([call for call in self.calls if call[0] != 'modinfo'])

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
        for restore_error in ('refused', 'bind'):
            report = self.exercise(runtime=True, restore_error=restore_error)
            self.assertEqual((report['passed'], report['error']), (False, 'restore failed'))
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
