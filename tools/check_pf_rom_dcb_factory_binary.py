#!/usr/bin/env python3
"""Original PCI-ROM getter/comparison and formatted reader in isolated RAM."""
from pathlib import Path
from _binary_path import resolve_580_binary
import hashlib,json,struct,warnings
warnings.filterwarnings('ignore',category=UserWarning,module='unicorn')
from elftools.elf.elffile import ELFFile
from unicorn import Uc,UC_ARCH_X86,UC_MODE_64,UC_HOOK_CODE
from unicorn.x86_const import *
R=Path(__file__).resolve().parents[1]
P=resolve_580_binary()
SHA='5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b';assert hashlib.sha256(P.read_bytes()).hexdigest()==SHA
TEXT=0x10000000;DATA=0x30000000;STACK=0x40000000;RODATA=0x50000000;STOP=0x60000000
names=['_nv006252rm','_nv006631rm','_nv005718rm','_nv005958rm','_nv005815rm']
with P.open('rb') as f:
 e=ELFFile(f);symbols=list(e.get_section_by_name('.symtab').iter_symbols());syms={s.name:s for s in symbols};text=bytearray(e.get_section_by_name('.text').data());rodata=e.get_section_by_name('.rodata').data();tx=e.get_section_index('.text');rd=e.get_section_index('.rodata')
 spans=[(syms[n]['st_value'],syms[n]['st_size']) for n in names]

 for rel in e.get_section_by_name('.rela.text').iter_relocations():
  off=rel['r_offset']
  if not any(a<=off<a+size for a,size in spans):continue
  sym=symbols[rel['r_info_sym']]
  if sym.name=='__x86_indirect_thunk_rax':value=STOP+0x100+rel['r_addend']
  else:
   assert sym['st_shndx'] in (tx,rd),(sym.name,sym['st_shndx'])
   value=(TEXT if sym['st_shndx']==tx else RODATA)+sym['st_value']+rel['r_addend']
  if rel['r_info_type']==2:
   value-=TEXT+off
  else:assert rel['r_info_type']==11
  struct.pack_into('<i',text,off,value)
 uc=Uc(UC_ARCH_X86,UC_MODE_64);uc.mem_map(TEXT,(len(text)+4095)&~4095);uc.mem_write(TEXT,bytes(text));uc.mem_map(RODATA,(len(rodata)+4095)&~4095);uc.mem_write(RODATA,rodata)
 uc.mem_map(DATA,0x400000);uc.mem_map(STACK,0x10000);uc.mem_map(STOP,4096)
 address=lambda n:TEXT+syms[n]['st_value']
 def w32(a,v):uc.mem_write(a,struct.pack('<I',v))
 def w64(a,v):uc.mem_write(a,struct.pack('<Q',v))
 def ret(value):
  rsp=uc.reg_read(UC_X86_REG_RSP);rip=struct.unpack('<Q',uc.mem_read(rsp,8))[0]
  uc.reg_write(UC_X86_REG_RAX,value);uc.reg_write(UC_X86_REG_RSP,rsp+8);uc.reg_write(UC_X86_REG_RIP,rip)
 object_address=DATA+0x10000;parent=DATA+0x20000;rm=DATA+0x30000;chip=DATA+0x31000
 def hook(uc,pc,size,user):
  if pc==address('_nv005671rm'):
   assert uc.reg_read(UC_X86_REG_RSI)==0xb58;w64(uc.reg_read(UC_X86_REG_RDX),object_address);ret(0)
  elif pc==address('_nv052705rm'):
   dst=uc.reg_read(UC_X86_REG_RDI);value=uc.reg_read(UC_X86_REG_RSI)&255;count=uc.reg_read(UC_X86_REG_RDX);uc.mem_write(dst,bytes([value])*count);ret(dst)
  elif pc==address('_nv005245rm'):
   klass=uc.reg_read(UC_X86_REG_RSI)
   if klass==RODATA+syms['_nv003247rm']['st_value']:ret(rm)
   elif klass==RODATA+syms['_nv002957rm']['st_value']:ret(chip)
   else:assert klass==RODATA+syms['_nv003176rm']['st_value'];ret(parent)
  elif pc in (address('_nv049073rm'),address('_nv005738rm'),address('_nv003364rm')):ret(0)
 uc.hook_add(UC_HOOK_CODE,hook)
 reverse={address(s.name):s.name for s in symbols if s['st_info']['type']=='STT_FUNC'};rows=[]
 for chip_hal in range(96):
  for rm_hal in range(3):
   uc.mem_write(DATA,bytes(0x40000));uc.mem_write(rm+0x10,struct.pack('<H',rm_hal));uc.mem_write(chip+0x10,struct.pack('<H',chip_hal))
   uc.reg_write(UC_X86_REG_RDI,DATA+0x100);uc.reg_write(UC_X86_REG_RSI,parent);uc.reg_write(UC_X86_REG_RDX,0);uc.reg_write(UC_X86_REG_RSP,STACK+0xffe8);uc.reg_write(UC_X86_REG_RBP,STACK+0x8000);w64(STACK+0xffe8,STOP);uc.emu_start(address('_nv006252rm'),STOP,count=20000);assert uc.reg_read(UC_X86_REG_RIP)==STOP
   assert uc.reg_read(UC_X86_REG_RAX)==0;assert struct.unpack('<Q',uc.mem_read(DATA+0x100,8))[0]==object_address;assert struct.unpack('<Q',uc.mem_read(object_address+0xf8,8))[0]==object_address
   legacy=reverse[struct.unpack('<Q',uc.mem_read(object_address+0x100,8))[0]];bit=reverse[struct.unpack('<Q',uc.mem_read(object_address+0x108,8))[0]]
   flags={hex(off):uc.mem_read(object_address+off,1)[0] for off in [0x50,0x12c,0x12d,0x12e]}
   if chip_hal==35 and rm_hal==2:assert legacy=='_nv021800rm' and bit=='_nv021799rm' and flags=={'0x50':0,'0x12c':0,'0x12d':0,'0x12e':1}
   rows.append(dict(chip_hal=chip_hal,rm_hal=rm_hal,legacy=legacy,bit=bit,flags=flags,self_pointer_f8=True))
 klass=syms['_nv003092rm'];size,ident=struct.unpack('<II',rodata[klass['st_value']:klass['st_value']+8]);assert (size,ident)==(0xb58,0xf931d4)
 (R/'reports/gpu-pf-rom-dcb-factory-oracle.json').write_text(json.dumps({'artifact_sha256':SHA,'functions':names,'cases':len(rows),'class_id':ident,'bytes':size,'rows':rows,'interceptions':['owned CPUallocation and zero','NVOC class/parent resolutions to provided RM/chip owners','NVOC parentattach/base object bookkeeping only'],'limits':['No physical/native execution','Complete constructor prefix plus real HAL binder/property initialization; NVOC bookkeeping supplied, not complete lifecycle parity','Only GV100PF tuple promoted into current Rust factory, other rows are observedbindings']},indent=2)+'\n');print(len(rows),'original DCB constructor binding cases')
