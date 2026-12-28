"""Shared stdlib ELF64 loader and Unicorn harness for LSF binary oracles."""
import hashlib
import json
import os
from pathlib import Path
import struct
import warnings

ROOT = Path(__file__).resolve().parents[1]
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
TEXT = 0x10000000
RO = 0x18000000
DATA = 0x21000000
BSS = 0x22000000
GPU = 0x24000000
STACK = 0x40000000
STUB = 0x50000000
STOP = 0x60000000
SHN_UNDEF = 0
SHN_ABS = 0xFFF1

OBJECT = GPU + 0x810000
SELECTOR = GPU + 0x820000
ENGINE = GPU + 0x830000
FALCON = GPU + 0x840000
SYSTEM = GPU + 0x850000
LSFM = GPU + 0x860000
RESULT = GPU + 0x870000
CODE = GPU + 0x880000
DATA_IMAGE = GPU + 0x8A0000
RUNTIME = GPU + 0x8C0000
ACR = GPU + 0x8D0000

ENGINE_SPECS = (
    ("FECS", "_nv005875rm", "_nv005777rm", "_nv027605rm", (464, 29251), (29720, 4940)),
    ("GPCCS", "_nv005879rm", "_nv005781rm", "_nv029864rm", (34664, 14592), (49256, 2372)),
)


def discover_rm_object(explicit=None) -> Path:
    if explicit is not None:
        return Path(explicit).expanduser().resolve()
    candidates = []
    for var in ("NV_RS_RM_OBJECT", "NV_KERNEL_O_BINARY"):
        val = os.environ.get(var)
        if val:
            candidates.append(Path(val).expanduser())
    env_kernel = os.environ.get("NV_RS_KERNEL_SRC")
    if env_kernel:
        candidates.append(Path(env_kernel).expanduser() / "nvidia/nv-kernel.o_binary")
    env_analysis = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_analysis:
        candidates.append(
            Path(env_analysis).expanduser() / "extracted/kernel/nvidia/nv-kernel.o_binary"
        )
    candidates.extend(
        [
            Path.home()
            / "nvidia-driver/analysis-580.178.04/extracted/kernel/nvidia/nv-kernel.o_binary",
            Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
            Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
        ]
    )
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    return candidates[0].resolve()


def retain_bytes(path: Path, data: bytes, check: bool) -> None:
    if check:
        if not path.is_file() or path.read_bytes() != data:
            raise SystemExit(f"original LSF evidence drift: {path}")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def _strip_checkout_root(path_str: str) -> str:
    norm = path_str.replace("\\", "/")
    root_prefix = str(ROOT).replace("\\", "/").rstrip("/") + "/"
    if norm.startswith(root_prefix):
        return norm[len(root_prefix) :]
    for anchor in ("/analysis/lsf-580/", "/analysis/", "/reports/", "/src/", "/tests/"):
        idx = norm.rfind(anchor)
        if idx >= 0:
            return norm[idx + 1 :]
    return norm


def _normalize_report_paths(obj):
    if isinstance(obj, dict):
        out = {}
        for k, v in obj.items():
            if k in ("image_file", "layout_file") and isinstance(v, str):
                out[k] = _strip_checkout_root(v)
            else:
                out[k] = _normalize_report_paths(v)
        return out
    if isinstance(obj, list):
        return [_normalize_report_paths(item) for item in obj]
    return obj


def _canonical_json(obj) -> str:
    return json.dumps(_normalize_report_paths(obj), sort_keys=True, separators=(",", ":"))


def retain_json(path: Path, report: dict, check: bool) -> None:
    if check:
        if not path.is_file():
            raise SystemExit(f"original LSF evidence drift (missing): {path}")
        try:
            existing = json.loads(path.read_text())
        except json.JSONDecodeError as exc:
            raise SystemExit(f"original LSF evidence drift (invalid JSON): {path}: {exc}") from exc
        if _canonical_json(existing) != _canonical_json(report):
            raise SystemExit(f"original LSF evidence drift: {path}")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(report, indent=2) + "\n")


def load_relocated_rm_object(rm_object: Path) -> dict:
    """Verify SHA-256 and relocate `.text`, `.rodata`, `.data` using stdlib ELF64 only."""
    if not rm_object.is_file():
        raise SystemExit(
            f"Missing 580.178.04 nv-kernel.o_binary: {rm_object} "
            "(set NV_RS_RM_OBJECT, NV_RS_KERNEL_SRC, NV_RS_ANALYSIS_ROOT, or --rm-object)"
        )
    raw = rm_object.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    if digest != DIGEST:
        raise SystemExit(f"SHA-256 mismatch for {rm_object}: expected {DIGEST}, got {digest}")

    if len(raw) < 64 or raw[:4] != b"\x7fELF" or raw[4] != 2 or raw[5] != 1:
        raise SystemExit("RM object is not a little-endian ELF64 file")
    e_shoff = struct.unpack_from("<Q", raw, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", raw, 58)
    sh0 = struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff)
    if e_shnum == 0:
        e_shnum = sh0[5]
    if e_shstrndx == 0xFFFF:
        e_shstrndx = sh0[6]
    headers = [
        struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff + i * e_shentsize)
        for i in range(e_shnum)
    ]
    _, _, _, _, shstr_off, shstr_size, _, _, _, _ = headers[e_shstrndx]
    shstr = raw[shstr_off : shstr_off + shstr_size]

    idx_by_name = {}
    sec_data = {}
    for number, hdr in enumerate(headers):
        sh_name, sh_type, _flags, _addr, sh_offset, sh_size, *_rest = hdr
        end = shstr.find(b"\0", sh_name)
        name = shstr[sh_name : end if end != -1 else len(shstr)].decode("utf-8", errors="replace")
        idx_by_name[name] = number
        sec_data[name] = b"" if sh_type == 8 else raw[sh_offset : sh_offset + sh_size]

    strtab = sec_data[".strtab"]
    symbols = []
    for name_off, info, _other, shndx, value, size in struct.iter_unpack(
        "<IBBHQQ", sec_data[".symtab"]
    ):
        end = strtab.find(b"\0", name_off)
        name = strtab[name_off : end if end != -1 else len(strtab)].decode("utf-8", errors="replace")
        symbols.append((name, info, shndx, value, size))

    text_idx = idx_by_name[".text"]
    bases = {
        text_idx: TEXT,
        idx_by_name[".rodata"]: RO,
        idx_by_name[".data"]: DATA,
        idx_by_name[".bss"]: BSS,
    }
    defined = {name: value for name, _info, _shndx, value, _size in symbols if name}
    funcs = {
        TEXT + value: name
        for name, info, shndx, value, _size in symbols
        if shndx == text_idx and (info & 0xF) == 2
    }
    buffers = {name: bytearray(sec_data[name]) for name in (".text", ".rodata", ".data")}
    undefined = {}
    hooks = {}
    targets = {}
    mask64 = (1 << 64) - 1

    for name, buf in buffers.items():
        base = bases[idx_by_name[name]]
        for off, r_info, r_addend in struct.iter_unpack("<QQq", sec_data[".rela" + name]):
            sym_idx = r_info >> 32
            kind = r_info & 0xFFFFFFFF
            if sym_idx not in targets:
                sym_name, _sinfo, sym_shndx, sym_val, _ssize = symbols[sym_idx]
                target = bases.get(sym_shndx)
                if target is not None:
                    target += sym_val
                elif sym_shndx == SHN_UNDEF:
                    target = undefined.setdefault(sym_name, STUB + 0x100 + len(undefined) * 16)
                    hooks[target] = sym_name
                elif sym_shndx == SHN_ABS:
                    target = sym_val
                else:
                    raise SystemExit(f"Unsupported relocation section {sym_shndx} for {sym_name!r}")
                targets[sym_idx] = target
            target = targets[sym_idx]
            value = target + r_addend - (base + off) if kind in (2, 4) else target + r_addend
            if kind == 1:
                struct.pack_into("<Q", buf, off, value & mask64)
            elif kind in (2, 4, 10, 11):
                struct.pack_into("<I", buf, off, value & 0xFFFFFFFF)
            else:
                raise SystemExit(f"Unsupported relocation kind {kind} in {name}")

    return {
        "digest": digest,
        "defined": defined,
        "funcs": funcs,
        "buffers": {k: bytes(v) for k, v in buffers.items()},
        "bases_by_name": {".text": TEXT, ".rodata": RO, ".data": DATA},
        "hooks": hooks,
    }


class LsfUnicornHarness:
    def __init__(self, loaded: dict, *, custom_handler=None):
        warnings.filterwarnings("ignore", category=UserWarning, module="unicorn")
        try:
            from unicorn import (
                UC_ARCH_X86,
                UC_HOOK_CODE,
                UC_HOOK_MEM_INVALID,
                UC_HOOK_MEM_WRITE,
                UC_MODE_64,
                Uc,
            )
            from unicorn import x86_const as x86
        except ImportError as exc:
            raise SystemExit("Unicorn (`unicorn`) is required to run this LSF oracle") from exc

        self.x86 = x86
        self.loaded = loaded
        self.defined = loaded["defined"]
        self.funcs = loaded["funcs"]
        self.custom_handler = custom_handler
        self.visited: set[str] = set()
        self.stores: list[tuple[int, int, int]] = []
        self.allocations = 0
        self.alloc_fail = 99
        self.alloc_next = GPU + 0x10000

        self.hooks = dict(loaded["hooks"])
        self.hooks[TEXT + self.defined["_nv052687rm"]] = "allocate_leaf"
        self.hooks[TEXT + self.defined["_nv052701rm"]] = "free_leaf"
        self.hooks[TEXT + self.defined["_nv049765rm"]] = "process_context_leaf"
        for name in ("_nv047869rm", "_nv046745rm", "_nv046747rm"):
            self.hooks[TEXT + self.defined[name]] = "diagnostic_leaf"
        self.hooks[TEXT + self.defined["_nv000333rm"]] = "system_fixture"

        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        for sec_name, buf in loaded["buffers"].items():
            base = loaded["bases_by_name"][sec_name]
            self.uc.mem_map(base, (len(buf) + 4095) & ~4095)
            self.uc.mem_write(base, buf)
        for base, size in (
            (BSS, 0x200000),
            (GPU, 0x10000),
            (GPU + 0x10000, 0x800000),
            (STACK, 0x10000),
            (STACK + 0x10000, 4096),
            (STUB, 0x10000),
            (STOP, 4096),
            (OBJECT, 0x3000),
            (SELECTOR, 0x2000),
            (ENGINE, 0x2000),
            (FALCON, 0x2000),
            (SYSTEM, 0x4000),
            (LSFM, 0x2000),
            (RESULT, 0x2000),
            (CODE, 0x20000),
            (DATA_IMAGE, 0x20000),
            (RUNTIME, 0x2000),
        ):
            self.uc.mem_map(base, size)

        self.uc.hook_add(UC_HOOK_CODE, self._on_code)
        self.uc.hook_add(UC_HOOK_MEM_WRITE, self._on_write)
        self.uc.hook_add(UC_HOOK_MEM_INVALID, self._on_invalid)

        self.uc.mem_write(SELECTOR + 0x10, struct.pack("<H", 35))
        self.uc.mem_write(RUNTIME + 0x10, struct.pack("<H", 2))
        self.call("_nv005835rm", [LSFM, RUNTIME, SELECTOR])
        if bytes(self.uc.mem_read(LSFM + 0x190, 1)) != b"\0":
            raise SystemExit("Expected LSFM+0x190 == 0 after _nv005835rm")
        self.uc.mem_write(GPU + 0x2310, struct.pack("<Q", LSFM))
        self.uc.mem_write(ENGINE + 0x18, struct.pack("<Q", FALCON))
        self.uc.mem_write(FALCON + 0x650, struct.pack("<I", 1))

    def ret(self, value: int = 0) -> None:
        sp = self.uc.reg_read(self.x86.UC_X86_REG_RSP)
        target = int.from_bytes(self.uc.mem_read(sp, 8), "little")
        self.uc.reg_write(self.x86.UC_X86_REG_RAX, value)
        self.uc.reg_write(self.x86.UC_X86_REG_RSP, sp + 8)
        self.uc.reg_write(self.x86.UC_X86_REG_RIP, target)

    def _on_code(self, emu, address, size, user):
        if address == STOP:
            emu.emu_stop()
            return
        if address in self.funcs:
            self.visited.add(self.funcs[address])
        name = self.hooks.get(address)
        if name is None:
            return
        if name.startswith("__x86_indirect_thunk_"):
            reg_id = getattr(self.x86, "UC_X86_REG_" + name.split("_")[-1].upper())
            emu.reg_write(self.x86.UC_X86_REG_RIP, emu.reg_read(reg_id))
            return
        if name == "system_fixture":
            self.ret(SYSTEM)
            return
        if self.custom_handler is not None and self.custom_handler(self, emu, name):
            return
        if name in ("diagnostic_leaf", "free_leaf", "process_context_leaf"):
            self.ret()
            return
        if name == "allocate_leaf":
            index = self.allocations
            self.allocations += 1
            if index == self.alloc_fail:
                self.ret()
                return
            result = self.alloc_next
            self.alloc_next += (emu.reg_read(self.x86.UC_X86_REG_RDI) + 15) & ~15
            self.ret(result)
            return
        if name == "os_mem_set":
            addr = emu.reg_read(self.x86.UC_X86_REG_RDI)
            emu.mem_write(
                addr,
                bytes([emu.reg_read(self.x86.UC_X86_REG_RSI) & 255])
                * emu.reg_read(self.x86.UC_X86_REG_RDX),
            )
            self.ret(addr)
            return
        if name == "os_mem_copy":
            addr = emu.reg_read(self.x86.UC_X86_REG_RDI)
            emu.mem_write(
                addr,
                bytes(
                    emu.mem_read(
                        emu.reg_read(self.x86.UC_X86_REG_RSI),
                        emu.reg_read(self.x86.UC_X86_REG_RDX),
                    )
                ),
            )
            self.ret(addr)
            return
        if name in ("os_log", "os_dbg_breakpoint", "os_debug_breakpoint"):
            self.ret()
            return
        raise RuntimeError(f"Unexpected external service {name!r} at {address:#x}")

    def _on_write(self, emu, access, address, size, value, user):
        if GPU <= address < GPU + 0x6E70:
            self.stores.append((address - GPU, size, value & ((1 << (size * 8)) - 1)))

    def _on_invalid(self, emu, access, address, size, value, user):
        pc = emu.reg_read(self.x86.UC_X86_REG_RIP)
        nearest = max((a for a in self.funcs if a <= pc), default=0)
        print(
            "INVALID",
            hex(address),
            "PC",
            hex(pc),
            self.funcs.get(nearest),
            hex(pc - nearest),
            "RBP",
            hex(emu.reg_read(self.x86.UC_X86_REG_RBP)),
            flush=True,
        )
        return False

    def call(self, name: str, args: list[int]) -> int:
        x86 = self.x86
        for reg in (
            x86.UC_X86_REG_RAX,
            x86.UC_X86_REG_RBX,
            x86.UC_X86_REG_RCX,
            x86.UC_X86_REG_RDX,
            x86.UC_X86_REG_R8,
            x86.UC_X86_REG_R9,
            x86.UC_X86_REG_R10,
            x86.UC_X86_REG_R11,
            x86.UC_X86_REG_R12,
            x86.UC_X86_REG_R13,
            x86.UC_X86_REG_R14,
            x86.UC_X86_REG_R15,
        ):
            self.uc.reg_write(reg, 0)
        for reg, value in zip(
            (
                x86.UC_X86_REG_RDI,
                x86.UC_X86_REG_RSI,
                x86.UC_X86_REG_RDX,
                x86.UC_X86_REG_RCX,
                x86.UC_X86_REG_R8,
                x86.UC_X86_REG_R9,
            ),
            args,
            strict=False,
        ):
            self.uc.reg_write(reg, value)
        self.uc.mem_write(STACK, bytes(0x10000))
        self.uc.reg_write(x86.UC_X86_REG_RBP, STACK + 0x8000)
        self.uc.reg_write(x86.UC_X86_REG_RSP, STACK + 0xFFF8)
        self.uc.mem_write(STACK + 0xFFF8, struct.pack("<Q", STOP))
        for i, value in enumerate(args[6:]):
            self.uc.mem_write(STACK + 0x10000 + i * 8, struct.pack("<Q", value))
        self.uc.emu_start(TEXT + self.defined[name], STOP, count=100000000)
        if self.uc.reg_read(x86.UC_X86_REG_RIP) != STOP:
            raise SystemExit(f"Execution of {name} did not reach STOP")
        return self.uc.reg_read(x86.UC_X86_REG_RAX) & 0xFFFFFFFF

    def run_engine_image(self, engine, setter, initializer, body, code_region, data_region, netlist, out_dir, check):
        self.uc.mem_write(OBJECT, bytes(0x3000))
        self.call(setter, [OBJECT, SELECTOR])
        self.call(initializer, [OBJECT, SELECTOR])
        self.uc.mem_write(OBJECT + 0x58, struct.pack("<Q", ENGINE))
        self.uc.mem_write(RESULT, bytes(0x2000))
        code = netlist[code_region[0] : sum(code_region)]
        data_image = netlist[data_region[0] : sum(data_region)]
        self.uc.mem_write(CODE, code)
        self.uc.mem_write(DATA_IMAGE, data_image)
        if engine == "FECS":
            self.uc.mem_write(OBJECT + 0x1C8, struct.pack("<I", 3))
            self.uc.mem_write(OBJECT + 0x1D0, struct.pack("<Q", CODE))
            self.uc.mem_write(OBJECT + 0x1D8, struct.pack("<II", (len(code) + 3) & ~3, len(code)))
            self.uc.mem_write(OBJECT + 0x1E0, struct.pack("<Q", DATA_IMAGE))
            self.uc.mem_write(
                OBJECT + 0x1E8, struct.pack("<II", (len(data_image) + 3) & ~3, len(data_image))
            )
            image_offset, descriptor_offset = 0x208, 0x200
        else:
            self.uc.mem_write(OBJECT + 0x1F8, struct.pack("<I", 3))
            self.uc.mem_write(OBJECT + 0x1D8, struct.pack("<Q", CODE))
            self.uc.mem_write(OBJECT + 0x1E0, struct.pack("<II", (len(code) + 3) & ~3, len(code)))
            self.uc.mem_write(OBJECT + 0x1E8, struct.pack("<Q", DATA_IMAGE))
            self.uc.mem_write(
                OBJECT + 0x1F0, struct.pack("<II", (len(data_image) + 3) & ~3, len(data_image))
            )
            image_offset, descriptor_offset = 0x210, 0x208
        self.allocations = 0
        self.alloc_fail = 99999
        self.alloc_next = GPU + 0x10000
        self.visited.clear()
        status = self.call(body, [GPU, OBJECT, RESULT])
        if status != 0:
            raise SystemExit(f"LSF whole-image build failed for {engine}: status={status:#x}")
        image_ptr = int.from_bytes(self.uc.mem_read(OBJECT + image_offset, 8), "little")
        desc_ptr = int.from_bytes(self.uc.mem_read(OBJECT + descriptor_offset, 8), "little")
        size = int.from_bytes(self.uc.mem_read(RESULT + 0x28, 4), "little")
        image = bytes(self.uc.mem_read(image_ptr, size))
        descriptor = bytes(self.uc.mem_read(desc_ptr, 0x28C))
        sig = int.from_bytes(self.uc.mem_read(RESULT + 0xD8, 8), "little")
        mapped_sig = sig - RO + 0x0111D660
        img_path = out_dir / f"{engine.lower()}-original-image.bin"
        lay_path = out_dir / f"{engine.lower()}-original-layout.bin"
        retain_bytes(img_path, image, check)
        retain_bytes(lay_path, descriptor, check)
        rec = {
            "engine": engine,
            "body": body,
            "netlist_slot": 3,
            "lsfm_190": 0,
            "falcon_650": 1,
            "signature_descriptor": hex(mapped_sig),
            "image_bytes": size,
            "image_sha256": hashlib.sha256(image).hexdigest(),
            "image_file": str(img_path),
            "layout_file": str(lay_path),
            "layout_words": list(struct.unpack("<163I", descriptor)),
            "original_functions_entered": sorted(self.visited),
            "allocations": self.allocations,
        }
        print(engine, size, hex(mapped_sig), rec["image_sha256"], flush=True)
        return rec
