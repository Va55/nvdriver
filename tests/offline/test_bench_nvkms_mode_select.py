import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_nvkms_mode_select.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_rustc_exit_status(self):
  mod._run_rustc([sys.executable, '-c', 'pass'])
  with self.assertRaises(subprocess.CalledProcessError) as raised:
   mod._run_rustc([sys.executable, '-c', 'raise SystemExit(7)'])
  self.assertEqual(raised.exception.returncode, 7)
 def test_rustc_timeout_kills_group_and_bounds_reap(self):
  cmd = ['rustc']
  timeout = subprocess.TimeoutExpired(cmd, mod.COMPILE_TIMEOUT)
  proc = Mock(pid=1234, returncode=None, stdin=None, stdout=None, stderr=None)
  proc.poll.return_value = None
  proc.communicate.side_effect = [timeout, subprocess.TimeoutExpired(cmd, 5), AssertionError('unbounded reap')]
  proc.wait.side_effect = subprocess.TimeoutExpired(cmd, 1)
  with (
   patch.object(subprocess, 'Popen', return_value=proc) as popen,
   patch.object(os, 'waitid', create=True),
   patch.object(os, 'killpg') as kill,
   self.assertRaises(subprocess.TimeoutExpired) as raised,
  ):
   mod._run_rustc(cmd)
  self.assertIs(raised.exception, timeout)
  self.assertTrue(popen.call_args.kwargs['start_new_session'])
  kill.assert_called_once_with(1234, signal.SIGKILL)
  proc.wait.assert_called_once_with(timeout=1)
 def test_oracle(self):
  good=b'x\n'*32768;mod.validate_oracle({'baseline':good,'candidate':good})
  for a,b in [(good,good+b'wrong'),(b'',b'')]:
   with self.assertRaises(ValueError):mod.validate_oracle({'baseline':a,'candidate':b})

 def test_current_fixture(self):
  source=(mod.ROOT/mod.SRC).read_bytes()
  fixture=mod.base_fixture('HEAD',source)
  self.assertEqual(bytes(fixture[:8]),bytes.fromhex('00 ff ff ff ff ff ff 00'))
  self.assertEqual(len(fixture),128)
  self.assertEqual(sum(fixture) % 256,0)

 def test_historical_embedded_fixture(self):
  data=[1,255]+[0]*126
  literal=', '.join(f'0x{x:02x}' for x in data)
  source=f'const VIRTUAL_EDID: [u8; 128] = [{literal}];'.encode()
  self.assertEqual(mod.base_fixture('unused',source),data)
