#!/usr/bin/env python3
"""Build and compare pinned native program preparation implementations with a mock VM."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import statistics
import subprocess
import tempfile

ROOT=Path(__file__).resolve().parents[1]
HARNESS=ROOT/'tools/bench_native_program.rs'
SRC='src/nvidia/kernel/native_program.rs'
GIT_TIMEOUT = 60
CARGO_BUILD_TIMEOUT = 300
BENCH_TIMEOUT = 120
TOOL_TIMEOUT = 30

def sha(x):return hashlib.sha256(x).hexdigest()
def validate_oracle(proof):
 if proof['baseline']!=proof['candidate'] or len(proof['baseline'].splitlines())!=40:
  raise ValueError('differential oracle output mismatch or incomplete coverage')
def validated_counts(counts):
 if len(counts)!=1:raise ValueError('inconsistent operation counts')
 return next(iter(counts))
def validate_counts(b,c,baseline_writes):
 if b['bytes']!=c['bytes']:raise ValueError('byte count mismatch')
 if b['writes']!=baseline_writes or c['writes']!=14:raise ValueError('unexpected baseline or candidate write count')


def _run_cargo_build(cmd, cwd):
 proc = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.DEVNULL, start_new_session=True)
 try:
  proc.communicate(timeout=CARGO_BUILD_TIMEOUT)
 except BaseException:
  try:
   os.killpg(proc.pid, signal.SIGTERM)
  except ProcessLookupError:
   pass
  try:
   proc.communicate(timeout=5)
  except subprocess.TimeoutExpired:
   pass
  try:
   os.killpg(proc.pid, signal.SIGKILL)
  except ProcessLookupError:
   pass
  if proc.poll() is None:
   proc.communicate()
  raise
 if proc.returncode != 0:
  raise subprocess.CalledProcessError(proc.returncode, cmd)


def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=9);p.add_argument('--baseline-writes',type=int,default=234);a=p.parse_args();base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();head=subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();cpu=min(os.sched_getaffinity(0));cases=[]
 with tempfile.TemporaryDirectory(prefix='nvdriver-compute-bench-') as tmp:
  d=Path(tmp);old=d/'baseline';bins={}
  try:
   subprocess.run(['git','worktree','add','--detach',str(old),base],cwd=ROOT,check=True,stdout=subprocess.DEVNULL,timeout=GIT_TIMEOUT)
   for name,src in [('baseline',old),('candidate',ROOT)]:
    target=d/f'target-{name}'
    example=src/'src/nvidia/examples/bench_native_program.rs';example.parent.mkdir(exist_ok=True)
    if example.exists():raise RuntimeError('benchmark example path already exists')
    example.write_bytes(HARNESS.read_bytes())
    try:
     _run_cargo_build(['cargo','build','-p','nv-rs-core','--release','--example','bench_native_program','--target-dir',str(target)],cwd=src)
     b=d/name if name!='baseline' else d/'baseline-bin'
     shutil.copy2(target/'release/examples/bench_native_program',b);bins[name]=b
    finally:example.unlink()
   os.sched_setaffinity(0,{cpu})
   proof={name:subprocess.check_output([str(b),'verify'],timeout=BENCH_TIMEOUT) for name,b in bins.items()}
   validate_oracle(proof)
   for n in [0,1,7]:
    pairs=[]
    for i in range(a.pairs):
     row={}
     for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
      row[name]=[[float(z) if j==0 else int(z) for j,z in enumerate(x.split(','))] for x in subprocess.check_output([str(bins[name]),str(n)],text=True,timeout=BENCH_TIMEOUT).splitlines()]
     pairs.append(row)
    summary={}
    for name in bins:
     xs=[v for pair in pairs for v in pair[name]];times=sorted(v[0] for v in xs);counts={tuple(v[1:]) for v in xs};writes,byte_count=validated_counts(counts);summary[name]={'median_ns':statistics.median(times),'p99_batch_mean_ns':times[(99*len(times)+99)//100-1],'writes':writes,'bytes':byte_count}
    b,c=(summary[k] for k in ('baseline','candidate'));validate_counts(b,c,a.baseline_writes);cases.append({'subchannel':n,'pairs':pairs,'summary':summary})
  finally:
   subprocess.run(['git','worktree','remove','--force',str(old)],cwd=ROOT,check=False,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=GIT_TIMEOUT)
   subprocess.run(['git','worktree','prune'],cwd=ROOT,check=False,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=GIT_TIMEOUT)
 print(json.dumps({'base':base,'candidate_head':head,'base_source_sha256':sha(subprocess.check_output(['git','show',f'{base}:{SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT)),'candidate_source_sha256':sha((ROOT/SRC).read_bytes()),'harness_sha256':sha(HARNESS.read_bytes()),'script_sha256':sha(Path(__file__).read_bytes()),'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'oracle_comparisons':40,'oracle_sha256':sha(proof['baseline']),'method':'actual native program preparation, mock VM, byte-for-byte result and failure at every write; no hardware execution','cases':cases},indent=2))
if __name__=='__main__':main()
