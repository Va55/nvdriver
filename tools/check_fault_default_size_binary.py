#!/usr/bin/env python3
"""Execute exact selected fault-buffer HAL instructions; mock only MMIO/memset/logging."""
import argparse,hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
parser=argparse.ArgumentParser();parser.add_argument('--check',action='store_true');args=parser.parse_args()
R=Path(__file__).resolve().parents[1]
P=resolve_580_binary()
TEXT=0x10000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
GPU=DATA;FB=DATA+0x10000;DESCRIPTOR=DATA+0x20000;BUFFER=DATA+0x30000
names=['_nv040937rm'];hooks={}
with P.open('rb') as f:
 e=ELFFile(f);syms=list(e.get_section_by_name('.symtab').iter_symbols());defined={s.name:s for s in syms};text=bytearray(e.get_section_by_name('.text').data());ti=e.get_section_index('.text');functions={n:(defined[n]['st_value'],defined[n]['st_size']) for n in names};undef={}
 for rel in e.get_section_by_name('.rela.text').iter_relocations():
  o=rel['r_offset']
  if not any(a<=o<a+z for a,z in functions.values()):continue
  sym=syms[rel['r_info_sym']];kind=rel['r_info_type']
  if sym['st_shndx']==ti:target=TEXT+sym['st_value']
  elif sym['st_shndx']=='SHN_UNDEF':target=undef.setdefault(sym.name,STUB+0x100+len(undef)*16);hooks[target]=sym.name
  else:target=STUB+0x8000
  assert kind in (2,4,11)
  value=target+rel['r_addend']-(TEXT+o) if kind in (2,4) else target+rel['r_addend'];struct.pack_into('<i',text,o,value)
 for n in ['_nv053907rm','_nv053912rm','_nv047869rm','_nv046745rm']:hooks[TEXT+defined[n]['st_value']]=n
u=Uc(UC_ARCH_X86,UC_MODE_64)
for a,z in [(TEXT,(len(text)+4095)&~4095),(DATA,0x40000),(STACK,0x10000),(STUB,0x10000),(STOP,4096)]:u.mem_map(a,z)
u.mem_write(TEXT,bytes(text));events=[]
def ret(value):
 sp=u.reg_read(UC_X86_REG_RSP);ip=struct.unpack('<Q',u.mem_read(sp,8))[0];u.reg_write(UC_X86_REG_RSP,sp+8);u.reg_write(UC_X86_REG_RAX,value);u.reg_write(UC_X86_REG_RIP,ip)
def hook(_,address,size,user):
 name=hooks.get(address)
 if not name:return
 args=[u.reg_read(r) for r in [UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8]]
 if name=='_nv053907rm':
  value=registers.get(args[3],0);events.append(('read',args[3],value));ret(value)
 elif name=='_nv053912rm':
  offset,value=args[3],args[4]&0xffffffff;events.append(('write',offset,value))
  assert offset==0x100e34
  if value&0x40000000:value=(value&0xfff00000)|default_capacity
  registers[offset]=value;ret(0)
 elif name in ['_nv047869rm','_nv046745rm']:events.append(('diagnostic',name));ret(0)
 else:raise AssertionError(name)
u.hook_add(UC_HOOK_CODE,hook)
def put(a,v):u.mem_write(a,struct.pack('<Q',v))
def call(name,args):
 events.clear()
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
 for reg,val in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8],args,strict=False):u.reg_write(reg,val)
 u.reg_write(UC_X86_REG_RSP,STACK+0xfff8);put(STACK+0xfff8,STOP);u.reg_write(UC_X86_REG_RBP,STACK+0x8000)
 u.emu_start(TEXT+functions[name][0],STOP,count=10000);assert u.reg_read(UC_X86_REG_RIP)==STOP
 return u.reg_read(UC_X86_REG_RAX)&0xffffffff

rows=[]
put(GPU+0x1e60,FB)
for flags in range(8):
 u.mem_write(FB+0x54,bytes([bool(flags&1)]));u.mem_write(GPU+0x90e,bytes([bool(flags&2)]));u.mem_write(GPU+0x4de2,bytes([bool(flags&4)]))
 for initial in [0,0x10000001,0x2000ffff,0x40000000,0x60012345]:
  for default_capacity in [1,4,128,0xfffff]:
   registers={0x100e34:initial}
   actual_bytes=call('_nv040937rm',[GPU,0,0]);capacity=actual_bytes>>5
   custom=bool((flags&3)==3 or flags&4)
   assert capacity==(0x2800 if custom else default_capacity)
   reads=[v for kind,offset,v in events if kind=='read'];writes=[v for kind,offset,v in events if kind=='write']
   assert len(reads)==(3 if custom else 2) and len(writes)==(2 if custom else 1)
   rows.append({'flags':flags,'initial':initial,'hardware_default':default_capacity,'capacity':capacity,'events':events.copy()})
report={'passed':True,'artifact_sha256':hashlib.sha256(P.read_bytes()).hexdigest(),'cases':rows,'scope':'Original040937 whole instructions, all8 real policy flag combinations,5 disabled size states and4 modeled hardware capacities. Only register read/write and logging mocked; SET_DEFAULT hardware count behavior modeled explicitly. No GPU, BAR2 mapping, IRQ, producer setup or hardware default-capacity proof.'}
lines=['// Generated from original040937 whole instruction execution.','pub struct Vector {\n    pub flags: u8,\n    pub reads: [u32; 3],\n    pub writes: [u32; 2],\n    pub count: u32,\n    pub custom: bool,\n}','#[rustfmt::skip]','pub const VECTORS:&[Vector]=&[']
for row in rows:
 reads=[v for kind,_,v in row['events'] if kind=='read'];writes=[v for kind,_,v in row['events'] if kind=='write'];custom=len(writes)==2
 reads+= [0]*(3-len(reads));writes+=[0]*(2-len(writes))
 lines.append('Vector{flags:%d,reads:%s,writes:%s,count:%d,custom:%s},'%(row['flags'],str(reads),str(writes),row['capacity'],str(custom).lower()))
lines.append('];')
outputs={R/'reports/fault-default-size-binary.json':json.dumps(report,indent=2)+'\n',R/'src/nvidia/src/mmu/fault_setup_vectors.rs':'\n'.join(lines)+'\n'}
for path,content in outputs.items():
 if args.check:
  if not path.exists() or path.read_text()!=content:raise SystemExit('Generated output differs: '+str(path))
 else:path.write_text(content)
print(len(rows),'original default-size cases passed')
