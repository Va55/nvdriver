#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Mock contiguity benchmark. No kernel/GPU timing or mapping claims."""
import argparse,json,os,pathlib,subprocess,sys,tempfile
_TOOLS_DIR = str(pathlib.Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
 sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import BENCH_TIMEOUT, COMPILE_TIMEOUT, GIT_TIMEOUT, TOOL_TIMEOUT, run_in_process_group  # noqa: E402
p=argparse.ArgumentParser(description=__doc__);p.add_argument('--pairs',type=int,default=16);a=p.parse_args()
if a.pairs<16 or a.pairs%2: p.error('at least 16 balanced pairs')
root=pathlib.Path(__file__).resolve().parents[1]
# Inherit one allowed CPU; never change clocks or host-wide affinity.
cpu=min(os.sched_getaffinity(0));os.sched_setaffinity(0,{cpu})
with tempfile.TemporaryDirectory() as t:
 exe=pathlib.Path(t)/'bench';run_in_process_group(['rustc','--edition','2024','-O','-C','overflow-checks=yes',str(root/'tools/bench_uvm_cached_prefix.rs'),'-o',str(exe)],timeout=COMPILE_TIMEOUT)
 cases=[]
 for mode in ('warm','cold_first','cold_late','all_cold','cold_pair','cold_sparse','bad_first','bad_late','null_first'):
  pairs=[]; locks={}
  for i in range(a.pairs):
   pair={}
   for side in ('baseline','candidate') if i%2==0 else ('candidate','baseline'):
    r=json.loads(subprocess.check_output([str(exe),mode,side],text=True,timeout=BENCH_TIMEOUT));pair[side]=r['ns'];locks[side]=r['locks']
   pairs.append(pair)
  cases.append({'mode':mode,'locks':locks,'pairs':pairs})
 print(json.dumps({'base':subprocess.check_output(['git','merge-base','HEAD','origin/master'],cwd=root,text=True,timeout=GIT_TIMEOUT).strip(),'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=root,text=True,timeout=GIT_TIMEOUT).strip(),'cpu':cpu,'rustc':subprocess.check_output(['rustc','--version'],text=True,timeout=TOOL_TIMEOUT).strip(),'cases':cases,'scope':'Same executable legacy loop vs actual new core helper; std::Mutex, cold DMA mapping simulated, 20ms calibrated batches; no GPU or kernel mutex speed claim.'},indent=2))
