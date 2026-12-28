#!/usr/bin/env python3
"""Original selected format/levels/default getter and complete BAR2 instance bytes.
Private Unicorn execution only. Address/aperture/volatility getters are explicit
owned-descriptor models; no native driver, MMIO, root bind or TLB runs.
"""
import argparse,hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
parser=argparse.ArgumentParser();parser.add_argument('--check',action='store_true');options=parser.parse_args()
R=Path(__file__).resolve().parents[1]
P=resolve_580_binary()
TEXT=0x10000000;RO=0x18000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
GPU=DATA;MMU=DATA+0x10000;FAMILY=DATA+0x20000;BUS=DATA+0x30000;INSTANCE=DATA+0x40000;LEVELS=DATA+0x50000;DESC=DATA+0x60000;FMT64=DATA+0x70000;FMT128=DATA+0x71000
names=['_nv040639rm','_nv040663rm','_nv040941rm','_nv040947rm','_nv040949rm','_nv018613rm'];hooks={}
with P.open('rb') as stream:
 elf=ELFFile(stream);syms=list(elf.get_section_by_name('.symtab').iter_symbols());defined={s.name:s for s in syms}
 text=bytearray(elf.get_section_by_name('.text').data());ro=elf.get_section_by_name('.rodata').data();ti=elf.get_section_index('.text');ri=elf.get_section_index('.rodata')
 functions={n:(defined[n]['st_value'],defined[n]['st_size']) for n in names};undefined={}
 for rel in elf.get_section_by_name('.rela.text').iter_relocations():
  offset=rel['r_offset']
  if not any(start<=offset<start+size for start,size in functions.values()):continue
  symbol=syms[rel['r_info_sym']];kind=rel['r_info_type']
  if symbol['st_shndx']==ti:target=TEXT+symbol['st_value']
  elif symbol['st_shndx']==ri:target=RO+symbol['st_value']
  elif symbol['st_shndx']=='SHN_UNDEF':
   target=undefined.setdefault(symbol.name,STUB+0x100+len(undefined)*16);hooks[target]=symbol.name
  else:target=STUB+0x8000
  assert kind in(2,4,11)
  value=target+rel['r_addend']-(TEXT+offset) if kind in(2,4) else target+rel['r_addend'];struct.pack_into('<i',text,offset,value)
 for name in ['_nv059492rm','_nv059509rm','_nv059505rm','_nv049819rm','_nv053907rm','_nv053912rm','_nv047869rm','_nv046764rm','_nv046747rm','_nv046745rm']:
  hooks[TEXT+defined[name]['st_value']]=name
u=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,len(text)),(RO,len(ro)),(DATA,0x80000),(STACK,0x10000),(STUB,0x10000),(STOP,4096)]:u.mem_map(base,(size+4095)&~4095)
u.mem_write(TEXT,bytes(text));u.mem_write(RO,ro)
descriptor_address=0;descriptor_aperture=0;descriptor_volatile=0

def put(address,value):u.mem_write(address,struct.pack('<Q',value))
def ret(value):
 sp=u.reg_read(UC_X86_REG_RSP);ip=struct.unpack('<Q',u.mem_read(sp,8))[0];u.reg_write(UC_X86_REG_RSP,sp+8);u.reg_write(UC_X86_REG_RAX,value);u.reg_write(UC_X86_REG_RIP,ip)
def hook(_,address,size,user):
 global read_count,check_count
 name=hooks.get(address)
 if not name:return
 if name=='__x86_indirect_thunk_rax':u.reg_write(UC_X86_REG_RIP,u.reg_read(UC_X86_REG_RAX))
 elif name=='_nv053912rm':events.append(('write',u.reg_read(UC_X86_REG_RCX),u.reg_read(UC_X86_REG_R8)&0xffffffff));ret(0)
 elif name=='_nv053907rm':
  value=statuses[min(read_count,len(statuses)-1)];read_count+=1;events.append(('read',u.reg_read(UC_X86_REG_RCX),value));ret(value)
 elif name=='_nv059509rm':events.append(('set',));ret(0)
 elif name=='_nv059505rm':
  value=checks[min(check_count,len(checks)-1)];check_count+=1;events.append(('check',u.reg_read(UC_X86_REG_RDX),value));ret(value)
 elif name=='_nv059492rm':events.append(('thread_mark',));ret(0x40)
 elif name=='_nv049819rm':ret(0)
 elif name in ['_nv047869rm','_nv046764rm','_nv046747rm','_nv046745rm']:events.append(('diagnostic',name));ret(0)
 else:raise AssertionError('unexpected external '+name)
u.hook_add(UC_HOOK_CODE,hook)
def call(name,args):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
 for reg,value in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],args,strict=False):u.reg_write(reg,value)
 u.reg_write(UC_X86_REG_RSP,STACK+0xfff8);put(STACK+0xfff8,STOP);u.reg_write(UC_X86_REG_RBP,STACK+0x8000)
 u.emu_start(TEXT+functions[name][0],STOP,count=10000);assert u.reg_read(UC_X86_REG_RIP)==STOP
 return u.reg_read(UC_X86_REG_RAX)

# Whole original leaves, private isolated memory; no physical GPU.
rows=[]
for name,complete,busy in [('_nv040639rm',0x10000,0),('_nv040663rm',0x8000,0),('_nv018613rm',0,3)]:
 for reset in [0,1,2,4]:
  for attached in [False,True]:
   for trail in [0,1,2,3,4]:
    statuses=[complete] if trail==0 else ([busy,complete] if trail in [1,2] else [busy,busy,complete])
    if trail==4:statuses=[busy,busy]
    checks=[0x65 if trail in [2,4] else (0x40 if trail==3 else 0)]
    u.mem_write(DATA,bytes(0x80000));u.mem_write(GPU+0x915,bytes([attached]));u.mem_write(GPU+0x917,bytes([reset==1]));u.mem_write(GPU+0x918,struct.pack('<H',0x100 if reset==2 else 0));u.mem_write(GPU+0x926,bytes([reset==4]))
    put(DESC+0x10,0x800000c3) # ALL_PDB avoids target callback in 040663.
    # 018613 timeout diagnostics reset callback (actual invocation preserved).
    put(GPU+0x1a0,STUB+0x9000);u.mem_write(STUB+0x9000,bytes.fromhex('31c0c3'))
    events=[];read_count=check_count=0
    result=call(name,[GPU,MMU,DESC])&0xffffffff
    expected=0
    if name=='_nv018613rm':
     if not reset and attached and trail==4:expected=0x65
    elif trail!=0:
     expected=0x10 if reset else (0xf if not attached else (checks[0] if checks[0] else 0))
    assert result==expected,(name,reset,attached,trail,result,expected)
    rows.append({'name':name,'reset':reset,'attached':attached,'trail':trail,'status':result,'reads':read_count,'checks':check_count,'events':events.copy()})
words=[]
for address in [0,0x100000,0x123456789000,0xfffffffffff000]:
 for target in [0,1]:
  u.mem_write(DATA,bytes(0x80000));put(DESC,address);put(DESC+8,target);put(DESC+16,0x80000001)
  statuses=[0];checks=[0];events=[];read_count=check_count=0
  call('_nv040941rm',[GPU,MMU,DESC]);n=call('_nv040947rm',[GPU,MMU,DESC]);assert n==2
  command=struct.unpack('<I',u.mem_read(DESC+16,4))[0];assert command==0x800000c1
  assert call('_nv040949rm',[GPU,MMU,2,DESC])==0x56
  assert events==[('write',0x100cb8,(((address>>12)<<4)|(target*2))&0xffffffff),('write',0x100cec,(address>>40)&0xfffff)]
  words.append({'address':address,'target':target,'writes':events,'command':command,'flushes':n})
report={'passed':True,'artifact_sha256':hashlib.sha256(P.read_bytes()).hexdigest(),'cases':rows,'words':words,'scope':'Whole original639/663/941/947/949/018613 instructions with explicit MMIO/timeout/threadmark/diagnostic models. No wrapper-global-state, actual IRQ or GPU runtime validation.'}
lines=['// Generated whole original selected RM leaf instruction cases.','#[derive(Clone, Copy)]','#[rustfmt::skip]','pub struct Vector { pub kind: u8, pub reset: u8, pub attached: bool, pub trail: u8, pub status: u32, pub reads: u32, pub checks: u32 }','#[rustfmt::skip]','pub const VECTORS: &[Vector] = &[']
for row in rows:
 kind=['_nv040639rm','_nv040663rm','_nv018613rm'].index(row['name'])
 lines.append('Vector {kind:%d,reset:%d,attached:%s,trail:%d,status:%d,reads:%d,checks:%d},'%(kind,row['reset'],str(row['attached']).lower(),row['trail'],row['status'],row['reads'],row['checks']))
lines.append('];')
outputs={R/'reports/bar2-tlb-binary.json':json.dumps(report,indent=2)+'\n',R/'src/nvidia/src/mmu/rm_tlb_vectors.rs':'\n'.join(lines)+'\n'}
for path,content in outputs.items():
 if options.check:
  if not path.exists() or path.read_text()!=content:raise SystemExit('Generated output differs: '+str(path))
 else:path.write_text(content)
print(len(rows),'original RM TLB/flush traces and',len(words),'target/command cases passed')
