#!/usr/bin/env python3
"""Host-side paired benchmark of real FIFO registry reserve/release."""
import argparse, hashlib, json, math, os, platform, statistics, subprocess, sys, tempfile
from pathlib import Path
_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
 sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import BENCH_TIMEOUT, COMPILE_TIMEOUT, GIT_TIMEOUT, TOOL_TIMEOUT, run_in_process_group  # noqa: E402
ROOT=Path(__file__).resolve().parents[1]
SRC='src/nvidia/src/fifo/ids.rs'
FLAGS=['--edition=2024','-C','opt-level=2','-C','overflow-checks=yes','-C','codegen-units=1']
HARNESS=r'''
#[path="ids.rs"] mod ids;
use ids::Registry;
use std::{hint::black_box,time::Instant};
fn main(){
 let n:usize=std::env::args().nth(1).unwrap().parse().unwrap();
 let mut r=Registry::EMPTY;r.initialize(4096).unwrap();
 let mut held=Vec::new();for i in 0..n {let t=r.reserve_pair().unwrap();assert_eq!(t.channel() as usize,i);held.push(t);}
 let ops=65536;
 for sample in 0..12 {
  let start=Instant::now();let mut sum=0usize;
  for _ in 0..ops {let t=black_box(&mut r).reserve_pair().unwrap();sum+=black_box(t.channel() as usize);assert_eq!(t.group() as usize,n);black_box(&mut r).release_pair(t).ok().unwrap();}
  let ns=start.elapsed().as_nanos();assert_eq!(sum,n*ops);assert_eq!(r.live_count(),n);if sample>0 {println!("{}",ns as f64/ops as f64);}
 }
 for t in held {r.release_pair(t).ok().unwrap();}assert_eq!(r.live_count(),0);
}
'''
def sha(x):return hashlib.sha256(x).hexdigest()

def parse_timing_samples(output, label):
 samples=output.splitlines()
 if len(samples)!=11:  # The harness omits the first of twelve batches.
  raise ValueError(f'{label}: expected 11 timing rows, got {len(samples)}')
 values=[float(sample) for sample in samples]
 if any(not math.isfinite(value) or value<0 for value in values):
  raise ValueError(f'{label}: timing values must be finite and nonnegative')
 return values

def parse_samples(output):
    samples = [float(value) for value in output.split()]
    # The harness emits 12 batches minus the warm-up.
    if len(samples) != 11 or any(not math.isfinite(value) or value <= 0 for value in samples):
        raise ValueError("expected 11 finite, positive FIFO timing samples")
    return samples


def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=15);a=p.parse_args();base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();old=subprocess.check_output(['git','show',f'{base}:{SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT);new=(ROOT/SRC).read_bytes();cpu=min(os.sched_getaffinity(0));os.sched_setaffinity(0,{cpu});cases=[]
 with tempfile.TemporaryDirectory() as tmp:
  bins={}
  for name,src in [('baseline',old),('candidate',new)]:
   d=Path(tmp)/name;d.mkdir();(d/'ids.rs').write_bytes(src);(d/'bench.rs').write_text(HARNESS);b=d/'bench';run_in_process_group(['rustc',*FLAGS,'-A','dead_code',str(d/'bench.rs'),'-o',str(b)],timeout=COMPILE_TIMEOUT);bins[name]=b
  for n in [0,1,8,64,512,1024,2047]:
   pairs=[]
   for i in range(a.pairs):
    row={}
    for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
     output=subprocess.check_output([str(bins[name]),str(n)],text=True,timeout=BENCH_TIMEOUT)
     row[name]=parse_timing_samples(output,f'{name} occupied={n} pair {i+1}')
    pairs.append(row)
   summary={}
   for name in bins:
    x=sorted(v for p in pairs for v in p[name]);summary[name]={'median_ns':statistics.median(x),'p99_batch_mean_ns':x[(99*len(x)+99)//100-1]}
   cases.append({'occupied':n,'pairs':pairs,'summary':summary})
 print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_sha256':sha(old),'candidate_sha256':sha(new),'script_sha256':sha(Path(__file__).read_bytes()),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'cases':cases},indent=2))
if __name__=='__main__':main()
