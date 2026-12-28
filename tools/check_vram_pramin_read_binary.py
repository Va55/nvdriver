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
names=['_nv039508rm','_nv039556rm','_nv039394rm'];hooks={}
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
 for name in ['_nv043705rm','_nv043721rm','_nv053907rm','_nv053912rm','_nv047869rm','_nv046745rm']:
  hooks[TEXT+defined[name]['st_value']]=name
u=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,len(text)),(RO,len(ro)),(DATA,0x80000),(STACK,0x10000),(STUB,0x10000),(STOP,4096)]:u.mem_map(base,(size+4095)&~4095)
u.mem_write(TEXT,bytes(text));u.mem_write(RO,ro)

SOURCE=DATA+0x72000
REGISTER=0x1700;PRAMIN=0x700000

def put(address,value):u.mem_write(address,struct.pack('<Q',value))
def ret(value):
 sp=u.reg_read(UC_X86_REG_RSP);ip=struct.unpack('<Q',u.mem_read(sp,8))[0];u.reg_write(UC_X86_REG_RSP,sp+8);u.reg_write(UC_X86_REG_RAX,value);u.reg_write(UC_X86_REG_RIP,ip)
def hook(_,address,size,user):
 global raw
 name=hooks.get(address)
 if not name:return
 if name=='__x86_indirect_thunk_rax':u.reg_write(UC_X86_REG_RIP,u.reg_read(UC_X86_REG_RAX))
 elif name=='_nv043705rm':ret(2)
 elif name=='_nv043721rm':ret(physical)
 elif name=='_nv053912rm':
  off=u.reg_read(UC_X86_REG_RCX);value=u.reg_read(UC_X86_REG_R8)&0xffffffff
  assert off==REGISTER or PRAMIN<=off<PRAMIN+0x100000,(hex(off),name)
  events.append((off,value))
  if off==REGISTER:raw=value
  ret(0)
 elif name=='_nv053907rm':
  off=u.reg_read(UC_X86_REG_RCX);assert off==REGISTER or PRAMIN<=off<PRAMIN+0x100000,hex(off);events.append((off,None));ret(raw if off==REGISTER else ((off*17)^0xdeadbeef)&0xffffffff)
 else:raise AssertionError('unexpected external '+name)
u.hook_add(UC_HOOK_CODE,hook)
rows=[]
for base in [0,0x20,0xffff,0xffffff]:
 for physical in [0x100000,0x20fff8,0xfffef0000]:
  for length in [4,16,64]:
   raw=0xa0000000|base;events=[]
   u.mem_write(GPU,bytes(0x6000));u.mem_write(GPU+0x915,b'\x01');u.mem_write(BUS,bytes(0xb000))
   for off,name in [(0x3e0,'_nv039556rm'),(0x3e8,'_nv039394rm')]:put(BUS+off,TEXT+defined[name]['st_value'])
   u.mem_write(SOURCE,bytes((i*13+7)&255 for i in range(length)))
   for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
   for reg,value in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],[GPU,BUS,SOURCE,DESC,0,length],strict=True):u.reg_write(reg,value)
   u.reg_write(UC_X86_REG_RSP,STACK+0xfff8);put(STACK+0xfff8,STOP);u.reg_write(UC_X86_REG_RBP,STACK+0x8000)
   u.emu_start(TEXT+defined['_nv039508rm']['st_value'],STOP,count=100000)
   assert u.reg_read(UC_X86_REG_RIP)==STOP and u.reg_read(UC_X86_REG_RAX)==0
   assert raw==0xa0000000|base,hex(raw)
   values=struct.unpack('<'+'I'*(length//4),u.mem_read(SOURCE,length));assert values==tuple((((PRAMIN+(physical&0xffff)+i*4)*17)^0xdeadbeef)&0xffffffff for i in range(length//4))
   rows.append((0xa0000000|base,physical,length,list(events)))
code='// Original580039508 +039556 +039394  instructions.\n'
code+='pub type Vector = (u32,u64,usize,&\'static [(u32,Option<u32>)]);\npub const VECTORS:&[Vector]=&[\n'
for raw,address,length,events in rows:
 code+=f'    (0x{raw:x},0x{address:x},{length},&['+','.join(f'(0x{o:x},'+('None' if v is None else f'Some(0x{v:x})')+')' for o,v in events)+']),\n'
code+='];\n'
report={'passed':True,'source_sha256':hashlib.sha256(P.read_bytes()).hexdigest(),'cases':len(rows),'functions':names,'read_scope':'Actual039508 framebuffer-to-CPU word loop and window restoration; no extra PRAMIN flush Owned singleGPU physical/access conditions supplied to test memory, not inferred from bootID.','limits':'Original instructions in isolated synthetic memory only. No actual GPU, physicalVRAM reservation, CPU mapping or memory-controller readiness established.'}
for path,data in [(R/'src/nvidia/src/mmu/pramin_read_vectors.rs',code),(R/'reports/native-vram-pramin-read-oracle.json',json.dumps(report,indent=2)+'\n')]:
 if options.check:
  assert path.read_text()==data,'Stale '+str(path)
 else:path.write_text(data)
print(len(rows),'original PRAMIN window/copy/flush traces')
