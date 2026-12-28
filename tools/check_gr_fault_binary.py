#!/usr/bin/env python3
"""Original instance/GFID channel search with deterministic descriptor/iterator services."""
import hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
ROOT=Path(__file__).resolve().parents[1];ARTIFACT=resolve_580_binary(verify=True)
TEXT=0x10000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
GPU=DATA;CONTEXT=DATA+0x10000;NODE=DATA+0x12000;UNICAST=DATA+0x20000;PARSED=DATA+0x30000
names=['_nv041138rm','_nv041124rm','_nv040797rm'];hooks={}
with ARTIFACT.open('rb') as stream:
 elf=ELFFile(stream);symbols=list(elf.get_section_by_name('.symtab').iter_symbols());defined={s.name:s for s in symbols};text=bytearray(elf.get_section_by_name('.text').data());ti=elf.get_section_index('.text');functions={name:(defined[name]['st_value'],defined[name]['st_size']) for name in names};undef={}
 for rel in elf.get_section_by_name('.rela.text').iter_relocations():
  offset=rel['r_offset']
  if not any(start<=offset<start+size for start,size in functions.values()):continue
  sym=symbols[rel['r_info_sym']];kind=rel['r_info_type']
  if sym['st_shndx']==ti:target=TEXT+sym['st_value']
  elif sym['st_shndx']=='SHN_UNDEF':target=undef.setdefault(sym.name,STUB+0x100+len(undef)*16);hooks[target]=sym.name
  else:target=STUB+0x8000
  assert kind in (2,4,11)
  value=target+rel['r_addend']-(TEXT+offset) if kind in (2,4) else target+rel['r_addend'];struct.pack_into('<i',text,offset,value)
 for name in ['_nv031448rm','_nv047869rm','_nv046745rm','_nv046747rm']:hooks[TEXT+defined[name]['st_value']]=name


uc=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,(len(text)+4095)&~4095),(DATA,0x50000),(STACK,0x20000),(STUB,0x10000),(STOP,4096)]:uc.mem_map(base,size)
uc.mem_write(TEXT,bytes(text));gpu_index=0;diagnostics=[]
def put(address,value,width=8):uc.mem_write(address,value.to_bytes(width,'little'))
def get(address):return struct.unpack('<Q',uc.mem_read(address,8))[0]
def ret(value):
 sp=uc.reg_read(UC_X86_REG_RSP);addr=get(sp);uc.reg_write(UC_X86_REG_RAX,value);uc.reg_write(UC_X86_REG_RSP,sp+8);uc.reg_write(UC_X86_REG_RIP,addr)
def hook(emu,address,size,user):
 if address==STOP:emu.emu_stop();return
 name=hooks.get(address)
 if not name:return
 if name=='_nv031448rm':ret(gpu_index)
 elif name in ['_nv047869rm','_nv046745rm','_nv046747rm']:diagnostics.append(name);ret(0)
 else:raise AssertionError(name)
uc.hook_add(UC_HOOK_CODE,hook)
def run(name,args):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:uc.reg_write(reg,0)
 uc.reg_write(UC_X86_REG_RSP,STACK+0x1fff8);put(STACK+0x1fff8,STOP);uc.reg_write(UC_X86_REG_RBP,STACK+0x10000)
 for reg,val in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],args,strict=False):uc.reg_write(reg,val)
 uc.emu_start(TEXT+functions[name][0],STOP,count=10000);assert uc.reg_read(UC_X86_REG_RIP)==STOP
 return uc.reg_read(UC_X86_REG_RAX)&0xffffffff
rows=[];invalid=[]
for head in range(5):
 for tail in range(5):
  for flags in range(16):
   gpu_index=(head+tail)&1;diagnostics=[];uc.mem_write(DATA,bytes(0x50000));put(CONTEXT+0x178,NODE);put(NODE+0x98,UNICAST)
   location=UNICAST+gpu_index*0x5e8+0x598
   initial=bytearray(80)
   for i in range(4):struct.pack_into('<QII',initial,8+i*16,0x1000*(i+1),i,i+1)
   struct.pack_into('<II',initial,72,head,tail);uc.mem_write(location,bytes(initial))
   fault_type=0x1234+flags;access=flags+16;address=0x123456788000+flags*4096;client=0x91+flags;client_type=flags&1;gpc=flags+16
   fields=[fault_type,access,0x1ab,client,client_type,gpc]
   for i,value in enumerate(fields):put(PARSED+32+i*4,value,4)
   put(PARSED+56,flags,1)
   info=run('_nv040797rm',[0,PARSED]);run('_nv041138rm',[GPU,CONTEXT,info,address,fault_type,access]);after=list(uc.mem_read(location,80));assert bytes(uc.mem_read(UNICAST+(1-gpu_index)*0x5e8+0x598,80))==bytes(80)
   row={'head':head,'tail':tail,'flags':flags,'gpu_index':gpu_index,'fields':fields,'address':address,'info':info,'initial':list(initial),'after':after,'diagnostics':len(diagnostics)}
   if head<4 and tail<4:assert not diagnostics;rows.append(row)
   else:assert diagnostics and after[0]==1;invalid.append(row)
report={'passed':True,'artifact_sha256':hashlib.sha256(ARTIFACT.read_bytes()).hexdigest(),'valid_cases':len(rows),'malformed_index_cases':len(invalid),'unicast_stride':'0x5e8','scope':'Original040797 packing and041138 recording plus041124 per-GPU unicast selection instructions. GPU index and diagnostics mocked; no GPU/GR reset or context allocation. Original invalid indices still mutate latest valid/info before asserting; safe Rust rejects malformed snapshots before recording.'}
(ROOT/'reports/gr-fault-binary.json').write_text(json.dumps(report,indent=2)+'\n')
lines=['// Original GR metadata instructions with GPU index/log mocks.','pub type Vector = ([u8; 80], [u32; 6], u8, u64, u32, [u8; 80]);','#[rustfmt::skip]','pub const VECTORS: &[Vector] = &[']
for row in rows:lines.append('(%s,%s,%d,%d,%d,%s),'%(str(row['initial']),str(row['fields']),row['flags'],row['address'],row['info'],str(row['after'])))
lines.append('];');(ROOT/'src/nvidia/src/mmu/gr_fault_vectors.rs').write_text('\n'.join(lines)+'\n');print(len(rows),'original GR metadata cases;',len(invalid),'malformed-index observations passed')
