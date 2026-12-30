import importlib.util
from pathlib import Path
import io
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

try:
 from .git_isolation import fixture_env
except ImportError:
 from git_isolation import fixture_env

SCRIPT=Path(__file__).resolve().parents[2]/'tools/bench_mmu_arena_zero.py'
spec=importlib.util.spec_from_file_location('bench',SCRIPT)
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def _assert_pid_stopped(self,pid,label,timeout=2.0):
  pid_int=int(pid)
  deadline=time.monotonic()+timeout
  while time.monotonic()<deadline:
   try:
    os.kill(pid_int,0)
   except ProcessLookupError:
    return True
   except PermissionError:
    pass
   else:
    try:
     stat=Path(f'/proc/{pid_int}/stat').read_text(encoding='utf-8')
    except (FileNotFoundError,ProcessLookupError):
     return True
    rparen=stat.rfind(')')
    if rparen!=-1:
     fields=stat[rparen+2:].split()
     if fields and fields[0] in ('Z','X','x'):
      return True
   time.sleep(0.02)
  self.fail(f'{label} {pid_int} survived')
 def test_failed_build_removes_only_its_baseline_worktree(self):
  def record_git(cmd, **kwargs):
   if cmd[2] == 'add':
    (Path(cmd[4]) / 'src/nvidia').mkdir(parents=True)

  with (
   patch.object(sys, 'argv', ['bench_mmu_arena_zero.py', 'HEAD']),
   patch.object(mod.os, 'sched_getaffinity', create=True, return_value={0}),
   patch.object(mod.subprocess, 'check_output', return_value='base'),
   patch.object(mod, 'run_process_group', side_effect=record_git) as git,
   patch.object(mod, '_run_cargo_build', side_effect=RuntimeError('test build failure')),
   self.assertRaisesRegex(RuntimeError, 'test build failure'),
  ):
   mod.main()
  self.assertEqual(git.call_count, 2)
  add, remove = [call.args[0] for call in git.call_args_list]
  self.assertEqual(add[:4], ['git', 'worktree', 'add', '--detach'])
  self.assertEqual(remove, ['git', 'worktree', 'remove', '--force', add[4]])
 def test_checkout_timeout_removes_initialization_locked_worktree(self):
  timeout=subprocess.TimeoutExpired('git worktree add',1)
  with patch.object(mod,'run_process_group',side_effect=[timeout,None]) as git:
   with self.assertRaises(subprocess.TimeoutExpired) as raised:
    with mod.baseline_worktree('HEAD'):
     self.fail('checkout timed out')
  self.assertIs(raised.exception,timeout)
  add,remove=[call.args[0] for call in git.call_args_list]
  self.assertEqual(remove,['git','worktree','remove','--force','--force',add[4]])
  self.assertFalse(Path(add[4]).parent.exists())
 def _isolated_git_env(self):
  env={k:v for k,v in fixture_env().items() if k!='GIT_CONFIG_PARAMETERS'}
  env.update({'GIT_CONFIG_NOSYSTEM':'1','GIT_CONFIG_GLOBAL':os.devnull,'GIT_CONFIG_COUNT':'0'})
  return env
 def test_checkout_timeout_stops_real_git_hook_descendant(self):
  with tempfile.TemporaryDirectory() as tmp:
   root=Path(tmp)/'repo'
   workspace=Path(tmp)/'bench'
   pid_file=Path(tmp)/'worker.pid'
   tmp_pid=Path(tmp)/'worker.pid.tmp'
   with patch.dict(os.environ,self._isolated_git_env(),clear=True):
    subprocess.run(['git','init','-q',str(root)],check=True,timeout=10)
    def git(*args):
     return subprocess.run(['git',*args],cwd=root,check=True,capture_output=True,timeout=10)
    hooks=root/'.git/hooks'
    git('config','core.hooksPath',str(hooks))
    git('-c','user.name=Fixture','-c','user.email=fixture@example.invalid','-c','commit.gpgsign=false',
        'commit','--allow-empty','-qm','fixture')
    hook=hooks/'post-checkout'
    hook.write_text(f"""#!{sys.executable}
import os, subprocess, sys
from pathlib import Path
worker=subprocess.Popen([sys.executable,'-c','import time; time.sleep(8)'])
Path({str(tmp_pid)!r}).write_text(str(worker.pid))
os.replace({str(tmp_pid)!r}, {str(pid_file)!r})
worker.wait()
""")
    hook.chmod(0o700)
    workspace.mkdir()
    real_popen=subprocess.Popen
    def popen_wait_ready(argv,*args,**kwargs):
     proc=real_popen(argv,*args,**kwargs)
     if isinstance(argv,list) and argv[:3]==['git','worktree','add']:
      try:
       ready_deadline=time.monotonic()+5.0
       while time.monotonic()<ready_deadline:
        if pid_file.exists():
         break
        if proc.poll() is not None:
         raise AssertionError(
          f'git worktree add exited with {proc.returncode} before writing worker.pid'
         )
        time.sleep(0.02)
       else:
        raise AssertionError('post-checkout hook did not write worker.pid before timeout started')
      except BaseException:
       if proc.returncode is None:
        try:
         os.killpg(proc.pid,signal.SIGKILL)
        except ProcessLookupError:
         pass
       for stream in (proc.stdin,proc.stdout,proc.stderr):
        if stream is not None:
         stream.close()
       if proc.returncode is None:
        try:
         proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
         pass
       raise
     return proc
    pid=None
    confirmed_gone=False
    try:
     with (
      patch.object(mod,'ROOT',root),
      patch.object(mod,'GIT_TIMEOUT',1),
      patch.object(mod.tempfile,'mkdtemp',return_value=str(workspace)),
      patch.object(subprocess,'Popen',side_effect=popen_wait_ready),
      self.assertRaises(subprocess.TimeoutExpired),
     ):
      with mod.baseline_worktree('HEAD'):
       self.fail('checkout timed out')
     self.assertFalse(workspace.exists())
     self.assertNotIn(os.fsencode(workspace),git('worktree','list','--porcelain').stdout)
     pid=pid_file.read_text().strip()
     confirmed_gone=self._assert_pid_stopped(pid,'descendant')
    finally:
     if not confirmed_gone:
      if pid is None and pid_file.exists():
       text=pid_file.read_text().strip()
       if text.isdigit():
        pid=text
      if pid is not None and pid.isdigit():
       try:
        os.kill(int(pid),signal.SIGKILL)
       except ProcessLookupError:
        pass
 def test_unregistered_worktree_failure_removes_temp_dir(self):
  with tempfile.TemporaryDirectory() as tmp:
   root=Path(tmp)/'repo'
   workspace=Path(tmp)/'bench'
   with patch.dict(os.environ,self._isolated_git_env(),clear=True):
    subprocess.run(['git','init','-q',str(root)],check=True,timeout=10)
    blob=subprocess.run(
     ['git','hash-object','-w','--stdin'],cwd=root,input=b'blob\n',check=True,capture_output=True,timeout=10
    ).stdout.decode().strip()
    workspace.mkdir()
    with (
     patch.object(mod,'ROOT',root),
     patch.object(mod.tempfile,'mkdtemp',return_value=str(workspace)),
     self.assertRaises(subprocess.CalledProcessError),
    ):
     with mod.baseline_worktree(blob):
      self.fail('blob id cannot be checked out as a worktree')
    self.assertFalse(workspace.exists())
 def test_removal_failure_keeps_path_and_primary_error(self):
  timeout=subprocess.TimeoutExpired('git worktree remove',1)
  for primary in (None,ValueError('build failed')):
   with self.subTest(primary=primary), tempfile.TemporaryDirectory() as root:
    workspace=Path(root)/'private'
    workspace.mkdir()
    stderr=io.StringIO()
    with (
     patch.object(mod.tempfile,'mkdtemp',return_value=str(workspace)),
     patch.object(mod,'run_process_group',side_effect=[None,timeout]),
     patch.object(sys,'stderr',stderr),
     self.assertRaises(ValueError if primary else RuntimeError) as raised,
    ):
     with mod.baseline_worktree('HEAD'):
      if primary:
       raise primary
    self.assertTrue(workspace.exists())
    if primary:
     self.assertIs(raised.exception,primary)
     self.assertIn(str(workspace/'baseline'),stderr.getvalue())
    else:
     self.assertIn(str(workspace/'baseline'),str(raised.exception))
 def test_sigterm_during_build_stops_detached_child_group(self):
  with tempfile.TemporaryDirectory() as tmp:
   pid_file=Path(tmp)/'pids'
   tmp_pid=Path(tmp)/'pids.tmp'
   fake_cargo=Path(tmp)/'fake_cargo.py'
   fake_cargo.write_text(
    'import os, subprocess, sys\n'
    'from pathlib import Path\n'
    'worker = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])\n'
    f'Path({str(tmp_pid)!r}).write_text(f"{{os.getpid()}} {{worker.pid}}\\n")\n'
    f'os.replace({str(tmp_pid)!r}, {str(pid_file)!r})\n'
    'worker.wait()\n',
    encoding='utf-8',
   )
   runner=(
    'import importlib.util, signal, sys\n'
    'signal.signal(signal.SIGTERM, signal.SIG_DFL)\n'
    f'spec = importlib.util.spec_from_file_location("bench", {str(SCRIPT)!r})\n'
    'mod = importlib.util.module_from_spec(spec)\n'
    'spec.loader.exec_module(mod)\n'
    f'mod._run_cargo_build([sys.executable, {str(fake_cargo)!r}], None)\n'
   )
   proc=subprocess.Popen(
    [sys.executable,'-c',runner],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    start_new_session=True,
   )
   pids=[]
   stopped=set()
   try:
    ready_deadline=time.monotonic()+5.0
    while time.monotonic()<ready_deadline:
     if pid_file.exists():
      break
     if proc.poll() is not None:
      _,stderr=proc.communicate(timeout=2)
      self.fail(f'runner exited early with {proc.returncode}: {stderr}')
     time.sleep(0.02)
    else:
     self.fail('fake cargo did not write pids before timeout')
    pids=[int(p) for p in pid_file.read_text(encoding='utf-8').split()]
    self.assertEqual(len(pids),2)
    os.killpg(proc.pid,signal.SIGTERM)
    _,stderr=proc.communicate(timeout=5)
    self.assertEqual(proc.returncode,128+signal.SIGTERM,stderr)
    for pid in pids:
     self._assert_pid_stopped(pid,'build group pid')
     stopped.add(pid)
   finally:
    if proc.returncode is None:
     try:
      os.killpg(proc.pid,signal.SIGKILL)
     except ProcessLookupError:
      pass
     try:
      proc.communicate(timeout=5)
     except subprocess.TimeoutExpired:
      pass
    for stream in (proc.stdout,proc.stderr):
     if stream is not None:
      stream.close()
    if not pids and pid_file.exists():
     pids=[int(p) for p in pid_file.read_text(encoding='utf-8').split() if p.isdigit()]
    for pid in pids:
     if pid not in stopped:
      try:
       os.kill(pid,signal.SIGKILL)
      except ProcessLookupError:
       pass
 def test_counts(self):
  self.assertEqual(mod.validated_counts({(64,4096,1)}),(64,4096,1))
  for counts in [set(),{(1,1,1),(2,1,1)}]:
   with self.assertRaises(ValueError):mod.validated_counts(counts)
 def test_reduction(self):
  a={'tables':1,'bytes':4096,'writes':64};b={**a,'writes':1};mod.validate_reduction(a,b)
  for bad in [{**b,'tables':2},{**b,'bytes':2},{**b,'writes':2}]:
   with self.assertRaises(ValueError):mod.validate_reduction(a,bad)
