#!/usr/bin/env python3
"""Paired host-only benchmark of actual product and PCI admission tables."""
import argparse,hashlib,json,os,platform,statistics,subprocess,sys,tempfile
from pathlib import Path
_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
 sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import BENCH_TIMEOUT, COMPILE_TIMEOUT, GIT_TIMEOUT, TOOL_TIMEOUT, run_in_process_group  # noqa: E402
ROOT=Path(__file__).resolve().parents[1]
SOURCES=['src/nvidia/src/hardware.rs','src/nvidia/src/hardware/generated.rs']
FLAGS=['--edition=2024','-C','opt-level=2','-C','overflow-checks=yes','-C','codegen-units=1']
HARNESS=r'''
mod hardware;
use std::{hint::black_box,time::Instant};
fn main(){let mode=std::env::args().nth(1).unwrap();let ids:[(u16,u16,u16);5]=[(0x1340,0x103c,0x2b2b),(0x1db5,0x10de,0x1249),(0x25a2,0x1028,0x0b19),(0x13bd,0x10de,0x1160),(0xffff,0,0)];let n=std::env::args().nth(2).unwrap().parse::<usize>().unwrap();let ops=65536;for sample in 0..12{let start=Instant::now();let mut sum=0;for i in 0..ops{let (d,v,s)=if n<5{ids[n]}else{ids[(i+sample)%5]};let d=black_box(d);let v=black_box(v);let s=black_box(s);sum+=if mode=="product"{hardware::product(d,v,s).map_or(0,|p|black_box(p.name.len()))}else{usize::from(hardware::pci_admitted(3,2,0x10de,d,v,s))};}let ns=start.elapsed().as_nanos();black_box(sum);if sample>0{println!("{}",ns as f64/ops as f64);}}}
'''
def sha(x):return hashlib.sha256(x).hexdigest()


def parse_samples(output, label):
    samples = output.split()
    if len(samples) != 11:  # The harness emits 12 batches minus one warmup.
        raise ValueError(f"{label}: expected 11 timing samples, got {len(samples)}")
    return [float(sample) for sample in samples]


def main():
 p=argparse.ArgumentParser(description=__doc__)
 p.add_argument('base')
 p.add_argument('--pairs',type=int,default=15)
 a=p.parse_args()
 if a.pairs < 1:
  p.error('--pairs must be at least 1')
 base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();old=[subprocess.check_output(['git','show',f'{base}:{s}'],cwd=ROOT,timeout=GIT_TIMEOUT) for s in SOURCES];new=[(ROOT/s).read_bytes() for s in SOURCES];cpu=min(os.sched_getaffinity(0));os.sched_setaffinity(0,{cpu});cases=[]
 with tempfile.TemporaryDirectory() as tmp:
  bins={}
  for name,src in [('baseline',old),('candidate',new)]:
   d=Path(tmp)/name;(d/'hardware').mkdir(parents=True);(d/'hardware.rs').write_bytes(src[0]);(d/'hardware/generated.rs').write_bytes(src[1]);(d/'bench.rs').write_text(HARNESS);b=d/'bench';run_in_process_group(['rustc',*FLAGS,'-A','dead_code',str(d/'bench.rs'),'-o',str(b)],timeout=COMPILE_TIMEOUT);bins[name]=b
  for mode in ['product','admission']:
   for n in range(6):
    pairs=[]
    for i in range(a.pairs):
     row={}
     for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):
      output = subprocess.check_output([str(bins[name]), mode, str(n)], text=True, timeout=BENCH_TIMEOUT)
      row[name] = parse_samples(output, f"{name} {mode} case {n} pair {i + 1}")
     pairs.append(row)
    summary={}
    for name in bins:
     x=sorted(v for p in pairs for v in p[name]);summary[name]={'median_ns':statistics.median(x),'p99_batch_mean_ns':x[(99*len(x)+99)//100-1]}
    cases.append({'mode':mode,'case':n,'pairs':pairs,'summary':summary})
 print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_sha256':[sha(s) for s in old],'candidate_sha256':[sha(s) for s in new],'script_sha256':sha(Path(__file__).read_bytes()),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'cases':cases},indent=2,allow_nan=False))
if __name__=='__main__':main()
