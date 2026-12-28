#!/usr/bin/env python3
"""Exact580 NBSI STRING wrapper and constructed NULL-slot instructions, no native calls."""
import argparse,hashlib,json,struct,warnings
from _binary_path import resolve_580_binary
from pathlib import Path
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
parser=argparse.ArgumentParser();parser.add_argument('--check',action='store_true');options=parser.parse_args()
R=Path(__file__).resolve().parents[1]
P=resolve_580_binary(verify=True)
TEXT=0x10000000;RO=0x18000000;DATA=0x30000000;STACK=0x40000000;STUB=0x50000000;STOP=0x60000000
GPU=DATA;MMU=DATA+0x10000;FAMILY=DATA+0x20000;BUS=DATA+0x30000;INSTANCE=DATA+0x40000;LEVELS=DATA+0x50000;DESC=DATA+0x60000;FMT64=DATA+0x70000;FMT128=DATA+0x71000
names=['_nv046529rm','_nv051104rm','_nv037439rm','_nv029337rm','_nv046528rm','_nv029338rm','_nv028858rm','_nv028861rm'];hooks={}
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
 for name in ['_nv047869rm','_nv046745rm']:
  hooks[TEXT+defined[name]['st_value']]=name
u=Uc(UC_ARCH_X86,UC_MODE_64)
for base,size in [(TEXT,len(text)),(RO,len(ro)),(DATA,0x80000),(STACK,0x10000),(STUB,0x10000),(STOP,4096)]:u.mem_map(base,(size+4095)&~4095)
u.mem_write(TEXT,bytes(text));u.mem_write(RO,ro)
descriptor_address=0;descriptor_aperture=0;descriptor_volatile=0

def put(address,value):u.mem_write(address,struct.pack('<Q',value))
def ret(value):
 sp=u.reg_read(UC_X86_REG_RSP);ip=struct.unpack('<Q',u.mem_read(sp,8))[0];u.reg_write(UC_X86_REG_RSP,sp+8);u.reg_write(UC_X86_REG_RAX,value);u.reg_write(UC_X86_REG_RIP,ip)
def hook(_,address,size,user):
 name=hooks.get(address)
 if not name:return
 if name in ['_nv047869rm','_nv046745rm']:ret(0)
 else:raise AssertionError('unexpected external '+name)
u.hook_add(UC_HOOK_CODE,hook)
def call(name,args):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
 for reg,value in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],args,strict=False):u.reg_write(reg,value)
 u.reg_write(UC_X86_REG_RSP,STACK+0xfff8);put(STACK+0xfff8,STOP);u.reg_write(UC_X86_REG_RBP,STACK+0x8000)
 u.emu_start(TEXT+functions[name][0],STOP,count=10000);assert u.reg_read(UC_X86_REG_RIP)==STOP
 return u.reg_read(UC_X86_REG_RAX)
put(STUB+0x8000,BUS);put(BUS+0x210,FAMILY)
u.mem_write(FAMILY,bytes(0x1000));assert call('_nv051104rm',[FAMILY])==0
image=bytes(u.mem_read(FAMILY+0x58,0x384))
expected=bytearray(0x384);expected[0]=1
for offset in [4,8,12]:struct.pack_into('<I',expected,offset,0x811c9dc5)
for index in range(32):struct.pack_into('<H',expected,0x40+index*2,0x3b)
assert image==expected
rows=[]
for key in ['', 'SuppressClassList', 'SUPPRESSCLASSLIST', 'x'*63]:
 for index in [0,2,31,32,0xffffffff]:
  for pm in [False,True]:
   for length in [0,1,16,256]:
    u.mem_write(LEVELS,key.encode()+b'\0');u.mem_write(GPU+0xc9c,struct.pack('<I',index));u.mem_write(GPU+0x90b,bytes([pm]));u.mem_write(DESC,bytes([0xa5])*256);u.mem_write(FMT64,struct.pack('<I',length))
    status=call('_nv046529rm',[GPU,LEVELS,DESC,FMT64])&0xffffffff
    assert status==(0x56 if index<32 else 0xffff),(key,index,pm,length,status)
    assert bytes(u.mem_read(DESC,256))==bytes([0xa5])*256
    assert struct.unpack('<I',u.mem_read(FMT64,4))[0]==length
    rows.append([key,index,pm,length,status])
lines=['// Actual original046529→029338 constructed NBSI string path.','pub const STRING_READS: &[(&str,u32,bool,u32,u32)] = &[']
for key,index,pm,length,status in rows:lines.append('('+json.dumps(key)+','+str(index)+','+str(pm).lower()+','+str(length)+','+str(status)+'),')
lines.append('];');generated='\n'.join(lines)+'\n';path=R/'src/nvidia/kernel/registry_string_vectors.rs'
if options.check:
 if not path.exists() or path.read_text()!=generated:raise SystemExit('STRING generated vectors differ')
else:path.write_text(generated)
(R/'reports/registry-string-nbsi-oracle.json').write_text(json.dumps(dict(passed=True,artifact_sha256=hashlib.sha256(P.read_bytes()).hexdigest(),functions=names,cases=rows,scope='Actual046529/029338/hash and actual051104/037439 constructed NULL-slot body; only log diagnostics intercepted; later table ownership remains mandatory'),indent=2)+'\n')
print(len(rows),'original NBSI STRING cases passed')
