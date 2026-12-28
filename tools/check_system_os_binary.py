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
names=['_nv006676rm','_nv005738rm','_nv003389rm','_nv021635rm','_nv049714rm'];hooks={}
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
 for name in ['_nv005671rm','_nv052705rm']:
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
 if name=='_nv005671rm':
  assert u.reg_read(UC_X86_REG_RSI)==0x58
  put(u.reg_read(UC_X86_REG_RDX),INSTANCE);put(u.reg_read(UC_X86_REG_RCX),INSTANCE);ret(0)
 elif name=='_nv052705rm':u.mem_write(u.reg_read(UC_X86_REG_RDI),bytes(u.reg_read(UC_X86_REG_RDX)));ret(0)
 else:raise AssertionError('unexpected external '+name)
u.hook_add(UC_HOOK_CODE,hook)
def call(name,args):
 for reg in [UC_X86_REG_RAX,UC_X86_REG_RBX,UC_X86_REG_RCX,UC_X86_REG_RDX,UC_X86_REG_RSI,UC_X86_REG_RDI,UC_X86_REG_R8,UC_X86_REG_R9,UC_X86_REG_R12,UC_X86_REG_R13,UC_X86_REG_R14,UC_X86_REG_R15]:u.reg_write(reg,0)
 for reg,value in zip([UC_X86_REG_RDI,UC_X86_REG_RSI,UC_X86_REG_RDX,UC_X86_REG_RCX,UC_X86_REG_R8,UC_X86_REG_R9],args,strict=False):u.reg_write(reg,value)
 u.reg_write(UC_X86_REG_RSP,STACK+0xfff8);put(STACK+0xfff8,STOP);u.reg_write(UC_X86_REG_RBP,STACK+0x8000)
 u.emu_start(TEXT+functions[name][0],STOP,count=10000);assert u.reg_read(UC_X86_REG_RIP)==STOP
 return u.reg_read(UC_X86_REG_RAX)
u.mem_write(INSTANCE,bytes([0xa5])*0x58)
assert call('_nv006676rm',[DESC,0,1])==0
assert struct.unpack('<Q',u.mem_read(DESC,8))[0]==INSTANCE
before=bytes(u.mem_read(INSTANCE+0x48,16));assert before==bytes(16)
assert call('_nv021635rm',[INSTANCE])==0
after=bytes(u.mem_read(INSTANCE+0x48,16));expected=bytearray(16)
for n in [3,6,7]:expected[n]=1
assert after==expected
report={'passed':True,'artifact_sha256':hashlib.sha256(P.read_bytes()).hexdigest(),'class':'OBJOS','class_id':'aa1d70','bytes':0x58,'constructor':'006676','constructor_mode':'detached Object parent flags1; actual scalar constructor shared with SYS attached form','initializer':'021635 ->049714','before_properties':list(before),'after_properties':list(after),'scope':'Whole original constructor with real base-init005738/003389 and actual021635/049714; only allocation/zero callbacks modeled. Rust SYS/PF parent lifetime replaces NVOC intrusive Object linkage, not a native object ABI provider.'}
content='// Whole original006676 ->021635 ->049714 Linux OBJOS property bytes.\n#[rustfmt::skip]\npub const PROPERTIES: [u8;16] = '+str(list(after))+';\n'
outputs={R/'reports/system-os-binary.json':json.dumps(report,indent=2)+'\n',R/'src/nvidia/src/mmu/system_os_vectors.rs':content}
for path,content in outputs.items():
 if options.check:
  if not path.exists() or path.read_text()!=content:raise SystemExit('Generated output differs: '+str(path))
 else:path.write_text(content)
print('Original OBJOS constructor and Linux initializer bytes passed')
