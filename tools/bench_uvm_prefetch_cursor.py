#!/usr/bin/env python3
"""Host-only prefetch lookup benchmark: original production predicate vs actual cursor."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import sys
import tempfile

_TOOLS_DIR = str(Path(__file__).resolve().parent)
if _TOOLS_DIR not in sys.path:
 sys.path.insert(0, _TOOLS_DIR)
from _bench_subprocess import BENCH_TIMEOUT, COMPILE_TIMEOUT, GIT_TIMEOUT, TOOL_TIMEOUT, run_in_process_group  # noqa: E402

ROOT=Path(__file__).resolve().parents[1]
BASE_SRC='src/nvidia/kernel/uvm_node.rs'
CURSOR='src/nvidia/src/uvm/range_cursor.rs'
FLAGS=['--edition=2024','-C','opt-level=2','-C','overflow-checks=yes','-C','codegen-units=1']
HARNESS=r'''
#[path="cursor.rs"] mod cursor;
use std::{hint::black_box,time::Instant};
const PAGE_4K:u64=4096;
#[derive(Clone,Copy)] struct ManagedRange {active:bool,owner:usize,base:u64,pages:u32}
fn main(){
 let n:usize=std::env::args().nth(1).unwrap().parse().unwrap();
 let pages:usize=std::env::args().nth(2).unwrap().parse().unwrap();
 let tree_owner=black_box(1usize);
 let table:Vec<_>=(0..n).map(|i|ManagedRange{active:true,owner:1,base:(i as u64+1)*4096*1024,pages:1024}).collect();
 let repeats=if n*pages>100000 {16} else if pages>1 {128} else {8192};
 for sample in 0..12 {
  let t=Instant::now();let mut sum=0u64; let mut expected=0u64;
  for k in 0..repeats {
   let idx=(k*7919+sample*17)%n;let base=table[idx].base;
   SINGLE
   INIT
   for _ in 0..2 {
    for i in 0..pages {
     let va=black_box(base+i as u64*PAGE_4K);
     let r=LOOKUP.unwrap();sum+=black_box(r.base);
    }
   }
   END
   expected+=base*pages as u64*2;
  }
  let ns=t.elapsed().as_nanos();assert_eq!(sum,expected);black_box(sum);
  if sample>0 {println!("{}",ns as f64/(2*repeats*pages) as f64);}
 }
}
'''

def sha(x): return hashlib.sha256(x).hexdigest()
def validate_sources(matches,candidate_source):
 if len(matches)!=2 or matches[0]!=matches[1]:
  raise ValueError('baseline lookup predicates do not match')
 if b'cursor.find(va)' not in candidate_source:
  raise ValueError('candidate lookup path missing')

def main():
 p=argparse.ArgumentParser(description=__doc__);p.add_argument('base');p.add_argument('--pairs',type=int,default=9);a=p.parse_args()
 base=subprocess.check_output(['git','rev-parse',a.base],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip();old=subprocess.check_output(['git','show',f'{base}:{BASE_SRC}'],cwd=ROOT,timeout=GIT_TIMEOUT);new=(ROOT/CURSOR).read_bytes()
 section=old.decode().split('fn managed_prefetch_gpu(',1)[1].split('fn managed_unmap_gpu(',1)[0]
 matches=re.findall(r'table\.iter\(\)\.find\(\|r\| \{.*?\}\)',section,re.S)
 candidate_source=(ROOT/BASE_SRC).read_bytes();validate_sources(matches,candidate_source)
 cpu=min(os.sched_getaffinity(0));os.sched_setaffinity(0,{cpu});cases=[]
 with tempfile.TemporaryDirectory() as tmp:
  d=Path(tmp);(d/'cursor.rs').write_bytes(new);bins={}
  init='let mut cursor=cursor::RangeCursor::new(black_box(&table),|r:&ManagedRange| (r.active && (tree_owner==0 || r.owner==tree_owner)).then(||(r.base,r.base.saturating_add(u64::from(r.pages)*PAGE_4K))));'
  single='if pages==1 {let r='+matches[0].replace('va >=','base >=').replace('va <','base <')+'.unwrap();sum+=black_box(r.base);sum+=black_box(r.base);}else{'
  for name,ini,lookup,one,end in [('baseline','',matches[0],'',''),('candidate',init,'cursor.find(va)',single,'}')]:
   source=HARNESS.replace('INIT',ini).replace('LOOKUP',lookup).replace('SINGLE',one).replace('END',end).replace('table.iter().find(', 'black_box(&table).iter().find(');(d/f'{name}.rs').write_text(source);b=d/name;run_in_process_group(['rustc',*FLAGS,'-A','dead_code',str(d/f'{name}.rs'),'-o',str(b)],timeout=COMPILE_TIMEOUT);bins[name]=b
  for n,pages in [(1,1),(1,16),(1,256),(8,1),(8,16),(64,1),(64,256),(1024,1),(1024,256),(4096,256)]:
   pairs=[]
   for i in range(a.pairs):
    row={}
    for name in (['baseline','candidate'] if i%2==0 else ['candidate','baseline']):row[name]=list(map(float,subprocess.check_output([str(bins[name]),str(n),str(pages)],text=True,timeout=BENCH_TIMEOUT).split()))
    pairs.append(row)
   summary={}
   for name in bins:
    xs=sorted(x for pair in pairs for x in pair[name]);summary[name]={'median_ns':statistics.median(xs),'p99_batch_mean_ns':xs[(99*len(xs)+99)//100-1]}
   cases.append({'ranges':n,'pages':pages,'pairs':pairs,'summary':summary})
 print(json.dumps({'base':base,'candidate_head':subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True,timeout=GIT_TIMEOUT).strip(),'baseline_source_sha256':sha(old),'candidate_source_sha256':sha(candidate_source),'cursor_sha256':sha(new),'script_sha256':sha(Path(__file__).read_bytes()),'flags':FLAGS,'cpu':cpu,'host':platform.platform(),'rustc':subprocess.check_output(['rustc','--version','--verbose'],text=True,timeout=TOOL_TIMEOUT),'method':'two passes per request, exact original predicate extracted from base, no DMA or page-table writes; p99 of batch means','cases':cases},indent=2))
if __name__=='__main__':main()
