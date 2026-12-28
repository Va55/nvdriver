#!/usr/bin/env python3
"""GP106 MCLK host clock-latch oracle; original instructions, no GPU access.

Executes the stock driver's P8->P0 clock-latch leaves in Unicorn with modeled
BAR0 register I/O and services, and records the exact write/poll sequence. The
witness is the stock 580.196.07 P106-090 mmiotrace (P8 405 MHz -> P0 4004 MHz),
extracted directly by this script. Evidence class [E].

Reference binary: set NV_RS_GP106_MCLK_BINARY (or NV_RS_ORIGINAL) to an
uncompressed stock nvidia.ko / nv-kernel.o_binary. The default path is
target/reference-580.196.07-nvidia.ko. NV_RS_ORIGINAL and NV_RS_580_BINARY are
shared with the 580.178.04 oracles, so a binary from them is accepted only when
it carries the 580.196.07 version string. Use the shared variables for standalone
runs of this oracle only: carrying NV_RS_ORIGINAL into validate_all.sh makes the
legacy GM200/GV100 clock-gating checks select this 580.196.07 object and fail on
their pinned 580.178.04 digest; for a full validation run pass this oracle's own
NV_RS_GP106_MCLK_BINARY and leave the legacy variables for the 580.178.04 object.
NV_RS_GP106_MCLK_WITNESS=1 additionally verifies the stock mmiotrace witness
(../mmiotrace-p106-p0/mmiotrace.txt): an unreadable capture is SKIP (2), a
truncated or malformed one is a mismatch (1). Without the variable the file's
presence does not gate the run. Exit status 2 means prerequisites are
missing (validate_all reports SKIP), 1 means a real oracle mismatch.
"""
import hashlib
import json
import os
from pathlib import Path
import struct
import sys
import warnings

warnings.filterwarnings("ignore", category=UserWarning)


class MissingPrerequisite(Exception):
    """The reference asset cannot be used; the oracle reports SKIP (exit 2)."""


class OracleMismatch(Exception):
    """The emulated original diverges from the expected sequence (exit 1)."""


try:
    from elftools.common.exceptions import ELFError  # noqa: E402
    from elftools.elf.elffile import ELFFile  # noqa: E402
    from unicorn import UC_ARCH_X86, UC_HOOK_CODE, UC_MODE_64, Uc, UcError  # noqa: E402
    from unicorn.x86_const import (  # noqa: E402
        UC_X86_REG_RAX, UC_X86_REG_RBP, UC_X86_REG_RBX, UC_X86_REG_RCX,
        UC_X86_REG_RDI, UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSI,
        UC_X86_REG_RSP, UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_R10,
        UC_X86_REG_R11, UC_X86_REG_R12, UC_X86_REG_R13, UC_X86_REG_R14,
        UC_X86_REG_R15,
    )
except ImportError as _import_error:  # handled as SKIP in main
    ELFError = None
    ELFFile = None
    Uc = None
    _MISSING_IMPORT = str(_import_error)
    ARGS = ()
    THUNKS = {}
else:
    _MISSING_IMPORT = None
    ARGS = (UC_X86_REG_RDI, UC_X86_REG_RSI, UC_X86_REG_RDX, UC_X86_REG_RCX,
            UC_X86_REG_R8, UC_X86_REG_R9)
    THUNKS = {"rax": UC_X86_REG_RAX, "rbx": UC_X86_REG_RBX, "rcx": UC_X86_REG_RCX,
              "rdx": UC_X86_REG_RDX, "rsi": UC_X86_REG_RSI, "r8": UC_X86_REG_R8,
              "r9": UC_X86_REG_R9, "r10": UC_X86_REG_R10, "r11": UC_X86_REG_R11,
              "r12": UC_X86_REG_R12, "r13": UC_X86_REG_R13, "r14": UC_X86_REG_R14,
              "r15": UC_X86_REG_R15}

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_BINARY = ROOT / "target/reference-580.196.07-nvidia.ko"
BASES = {".text": 0x10000000, ".data": 0x20000000, ".rodata": 0x30000000, ".bss": 0x38000000}
EXT, HEAP, OBJ, STACK, STOP = 0x08000000, 0x40000000, 0x48000000, 0x4c000000, 0x4d000000
HEAP_SIZE, OBJ_SIZE = 0x200000, 0x200000
# Each section must end below the next mapping.
SECTION_LIMIT = {name: min(other for other in (*BASES.values(), HEAP) if other > base) - base
                 for name, base in BASES.items()}
MASK64 = (1 << 64) - 1


REFERENCE_VERSION = b"580.196.07"
CASE_ENTRIES = ("_nv017311rm", "_nv017076rm", "_nv017835rm", "_nv017821rm")
# Upper bound for one emulated stock call (instructions); a looping entry stops
# at this limit and fails the STOP-sentinel check instead of blocking.
EMU_INSTRUCTION_LIMIT = 5_000_000


def find_binary():
    """Resolve the reference binary and whether it came from a shared override.

    NV_RS_GP106_MCLK_BINARY names this oracle's own reference and is used as
    given. NV_RS_ORIGINAL and NV_RS_580_BINARY are shared with the 580.178.04
    oracles (the all-run gate resolves its object through them), so a binary
    from them must carry the 580.196.07 version string. Scope those shared
    variables to standalone runs of this oracle; a full validation run should
    set NV_RS_GP106_MCLK_BINARY here and keep the shared variables pointing at
    the 580.178.04 object for the legacy checks.
    """
    explicit = os.environ.get("NV_RS_GP106_MCLK_BINARY")
    if explicit:
        return Path(explicit), False
    shared = os.environ.get("NV_RS_ORIGINAL") or os.environ.get("NV_RS_580_BINARY")
    if shared:
        return Path(shared), True
    return DEFAULT_BINARY, False


def has_version_string(path, version=REFERENCE_VERSION, chunk=1 << 20):
    """True when the file contains the driver version string (streamed)."""
    tail = b""
    with path.open("rb") as stream:
        while True:
            block = stream.read(chunk)
            if not block:
                return False
            window = tail + block
            if version in window:
                return True
            tail = window[-(len(version) - 1):]


def load_elf(path):
    raw = path.read_bytes()
    try:
        with path.open("rb") as stream:
            elf = ELFFile(stream)
            index = {section.name: number for number, section in enumerate(elf.iter_sections())}
            sections = {}
            for name in BASES:
                sec = elf.get_section_by_name(name)
                if sec is None:
                    raise MissingPrerequisite(f"{path}: missing ELF section {name}")
                if sec["sh_size"] > SECTION_LIMIT[name]:
                    raise MissingPrerequisite(f"{path}: {name} of {sec['sh_size']:#x} bytes does not fit its mapping")
                data = bytearray(sec.data()) if name != ".bss" else bytearray(sec["sh_size"])
                if not data:
                    raise MissingPrerequisite(f"{path}: empty ELF section {name}")
                sections[name] = data
            symbol_bytes = None
            strings = None
            for name in (".symtab", ".strtab"):
                sec = elf.get_section_by_name(name)
                if sec is None:
                    raise MissingPrerequisite(f"{path}: missing ELF section {name}")
                if name == ".symtab":
                    symbol_bytes = sec.data()
                else:
                    strings = sec.data()
            relocations = {}
            for name in (".text", ".data", ".rodata"):
                sec = elf.get_section_by_name(".rela" + name)
                relocations[name] = sec.data() if sec is not None else b""
        section_base = {index[name]: base for name, base in BASES.items()}
        symbols, by_name, externals, functions = [], {}, {}, []
        for name_offset, info, _other, section, value, size in struct.iter_unpack("<IBBHQQ", symbol_bytes):
            name = strings[name_offset:strings.index(b"\0", name_offset)].decode()
            address = None
            if section == 0 and name:
                address = externals.setdefault(name, EXT + 0x100 + 16 * len(externals))
            elif section in section_base:
                address = section_base[section] + value
                if name:
                    by_name.setdefault(name, address)
                if info & 15 == 2 and section == index[".text"]:
                    functions.append((address, size, name))
            symbols.append(address)
        functions.sort()
        starts = [entry[0] for entry in functions]
        for name, blob in relocations.items():
            data, base = sections[name], BASES[name]
            for offset, info, addend in struct.iter_unpack("<QQq", blob):
                kind, target = info & 0xffffffff, symbols[info >> 32]
                if kind == 0:
                    continue
                if kind not in (1, 2, 4, 10, 11, 24):
                    raise SystemExit(f"unsupported relocation {kind} in {name}")
                if target is None:
                    continue
                if kind == 1:
                    struct.pack_into("<Q", data, offset, (target + addend) & MASK64)
                elif kind in (2, 4):
                    struct.pack_into("<i", data, offset, target + addend - (base + offset))
                elif kind == 10:
                    struct.pack_into("<I", data, offset, target + addend)
                elif kind == 11:
                    struct.pack_into("<i", data, offset, target + addend)
                else:  # 24: R_X86_64_PC64
                    struct.pack_into("<q", data, offset, target + addend - (base + offset))
    except ELFError as error:
        raise MissingPrerequisite(f"{path}: {error}") from error
    except (IndexError, struct.error, UnicodeDecodeError, ValueError) as error:
        # A truncated or inconsistent symbol/relocation table is an unusable
        # reference, not an oracle mismatch: report it as a prerequisite gap.
        raise MissingPrerequisite(f"{path}: malformed reference: {error}") from error
    return raw, sections, symbols, by_name, externals, functions, starts


class Oracle:
    def __init__(self, path):
        self.path = path
        (self.raw, self.sections, self.symbols, self.by_name, self.externals,
         self.functions, self.starts) = load_elf(path)
        self.cpu = Uc(UC_ARCH_X86, UC_MODE_64)
        for name, base in BASES.items():
            self.cpu.mem_map(base, (len(self.sections[name]) + 0xfff) & ~0xfff)
            self.cpu.mem_write(base, bytes(self.sections[name]))
        for base, size in ((EXT, 0x10000), (HEAP, HEAP_SIZE), (OBJ, OBJ_SIZE),
                           (STACK, 0x100000), (STOP, 0x1000)):
            self.cpu.mem_map(base, size)
        self.regs = {}
        self.trace = []
        self.poll_clear = True
        self.timer_status = 0
        self.logs = []
        self.gpu = OBJ + 0x1000
        self.system = OBJ + 0x4000
        self.platform = OBJ + 0x5000
        # _nv029077rm is an 8-byte global holding the global RM/system pointer.
        # Reject a reference whose symbol points outside every mapped section
        # before the first mem_write: that is an unusable reference (SKIP/2),
        # not an Unicorn failure escaping the prerequisite handler.
        global_address = self.by_name.get("_nv029077rm")
        if global_address is None:
            raise MissingPrerequisite(f"{self.path}: missing _nv029077rm symbol")
        if not any(base <= global_address and global_address + 8 <= base + len(self.sections[name])
                   for name, base in BASES.items()):
            raise MissingPrerequisite(
                f"{self.path}: _nv029077rm at {global_address:#x} is outside the mapped sections")
        self.cpu.mem_write(global_address, struct.pack("<Q", self.system))
        self.cpu.mem_write(self.system + 0x208, struct.pack("<Q", self.platform))
        self.cpu.mem_write(self.platform + 0x65, b"\x01")
        self.install_handlers()
        for name, address in self.externals.items():
            if name.startswith("__x86_indirect_thunk_"):
                register = THUNKS[name.rsplit("_", 1)[1]]
                self.cpu.hook_add(UC_HOOK_CODE, lambda emu, pc, size, reg: emu.reg_write(
                    UC_X86_REG_RIP, emu.reg_read(reg)), register, begin=address, end=address)

    def q(self, address):
        return struct.unpack("<Q", self.cpu.mem_read(address, 8))[0]

    def wq(self, address, value):
        self.cpu.mem_write(address, struct.pack("<Q", value & MASK64))

    def leave(self, value=0):
        rsp = self.cpu.reg_read(UC_X86_REG_RSP)
        self.cpu.reg_write(UC_X86_REG_RSP, rsp + 8)
        self.cpu.reg_write(UC_X86_REG_RAX, value & MASK64)
        self.cpu.reg_write(UC_X86_REG_RIP, self.q(rsp))

    def install(self, name, handler):
        address = self.externals.get(name) or self.by_name[name]
        def run(emu, pc, size, unused, handler=handler):
            value = handler([emu.reg_read(register) for register in ARGS])
            if value is not None:
                self.leave(value)
        self.cpu.hook_add(UC_HOOK_CODE, run, begin=address, end=address)

    def read32(self, args):
        offset = args[3] & 0xffffffff
        value = self.regs.get(offset, 0)
        if offset == 0x88A20 and (value & 1) and self.poll_clear:
            value &= ~1
            self.regs[offset] = value
        self.trace.append(["R", offset, value])
        return value

    def write32(self, args):
        offset, value = args[3] & 0xffffffff, args[4] & 0xffffffff
        self.regs[offset] = value
        self.trace.append(["W", offset, value])
        return 0

    def write32_pll(self, args):
        offset, value = args[1] & 0xffffffff, args[2] & 0xffffffff
        self.regs[offset] = value
        self.trace.append(["W", offset, value])
        return 0

    def install_handlers(self):
        handlers = {
            "_nv053913rm": self.read32,
            "_nv053918rm": self.write32,
            "_nv056278rm": self.write32_pll,
            "_nv047875rm": lambda a: (self.logs.append([a[0] & 0xffffffff, a[1] & 0xffffffff]), 0)[1],
            "_nv059516rm": lambda a: 0,
            "_nv059512rm": lambda a: self.timer_status,
            "_nv054332rm": lambda a: 0,
        }
        for name, handler in handlers.items():
            self.install(name, handler)

    def call(self, name, *arguments):
        for register, argument in zip(ARGS, arguments, strict=False):
            self.cpu.reg_write(register, argument & MASK64)
        rsp = STACK + 0xf0000
        rsp -= 8
        self.cpu.reg_write(UC_X86_REG_RSP, rsp)
        self.cpu.reg_write(UC_X86_REG_RBP, STACK + 0x80000)
        self.wq(rsp, STOP)
        try:
            # Bound the emulated call so a looping case entry returns control to the
            # checker instead of blocking; the sentinel check below still rejects any
            # call that stopped at the instruction limit rather than at STOP.
            self.cpu.emu_start(self.by_name[name], STOP, 0, EMU_INSTRUCTION_LIMIT)
        except UcError as error:
            pc = self.cpu.reg_read(UC_X86_REG_RIP)
            raise OracleMismatch((str(error), hex(pc), name)) from error
        if self.cpu.reg_read(UC_X86_REG_RIP) != STOP:
            raise OracleMismatch(f"{name}: emulation did not reach the stop sentinel")
        return self.cpu.reg_read(UC_X86_REG_RAX) & MASK64

    def run_case(self, name, regs, call, *, platform=True, poll_clear=True,
                 timer_status=0):
        self.regs = dict(regs)
        self.trace = []
        self.logs = []
        self.poll_clear = poll_clear
        self.timer_status = timer_status
        self.cpu.mem_write(self.platform + 0x65, bytes([1 if platform else 0]))
        result = call()
        return result, list(self.trace), list(self.logs)


def witness_from_trace(path):
    """Extract the stock P8->P0 clock-latch host accesses from mmiotrace.

    Returns `(rows, complete, well_formed)`: `complete` is True only when the
    closing SEQ trigger write (`0x137300`) was seen and `well_formed` is False
    when an in-window access line could not be parsed (it is never skipped
    silently). A truncated or malformed capture is not a full witness block.
    """
    import re
    pat = re.compile(r"^([RW]) 4 (\d+(?:\.\d+)?) \d+ (0x[0-9a-fA-F]+) (0x[0-9a-fA-F]+)(?=\s|$)")
    # Any width token is recognized by the filters so an in-window access of
    # another or a corrupted width cannot slip through the width-4 strict parser unnoticed.
    access = re.compile(r"^[RW] \S+\s")
    # Address-only parse for an access line whose strict width, value or map-ID
    # token is malformed: the window check must run before deciding the line
    # makes the witness bad. The map-ID field is accepted as any token so a bad
    # map ID cannot hide an in-window address from this check.
    address_only = re.compile(r"^[RW] \S+\s+\S+\s+\S+\s+(0x[0-9a-fA-F]+)\b")
    phase = None
    rows = []
    complete = False
    well_formed = True
    offsets = {0x88150, 0x8b980, 0x8b900, 0x88a10, 0x88a20}
    # Decode errors must not be dropped: "ignore" could glue bytes into a valid
    # looking value; "replace" leaves a marker that fails the strict parser.
    with path.open(errors="replace") as stream:
        for line in stream:
            if line.startswith("MARK "):
                if "workload start" in line:
                    phase = "workload"
                    # A block that ended before its trigger is no part of this one.
                    rows, well_formed = [], True
                elif "workload end" in line:
                    phase = "post"
                continue
            if phase != "workload":
                continue
            m = pat.match(line)
            if not m:
                if access.match(line):
                    # An in-window access line the strict parser does not accept:
                    # reject the witness instead of skipping it and matching a
                    # subset of rows. Out-of-window records are excluded first, so
                    # their unrelated value formatting cannot fail the witness.
                    loose = address_only.match(line)
                    if loose:
                        address = int(loose.group(1), 16)
                        if 0x81000000 <= address < 0x82000000:
                            well_formed = False
                continue
            rw, ts, addr, value = m.groups()
            address = int(addr, 16)
            if not 0x81000000 <= address < 0x82000000:
                continue
            offset = address - 0x81000000
            # The first SEQ trigger (0x137300) closes the latch block; check it
            # before the latch-offset filter, which does not include that register.
            if rw == "W" and offset == 0x137300:
                complete = True
                break
            if offset in offsets:
                rows.append([rw, offset, int(value, 16)])
    return rows, complete, well_formed


def main():
    if _MISSING_IMPORT:
        print(f"SKIP: {_MISSING_IMPORT}", file=sys.stderr)
        return 2
    binary, shared_override = find_binary()
    try:
        # The file status and version scan touch the reference path; keep both
        # inside the prerequisite handler so an unreadable override (missing,
        # permission error) is a SKIP, not a traceback.
        if not binary.is_file():
            print(f"SKIP: reference stock nvidia.ko not found at {binary} "
                  "(set NV_RS_GP106_MCLK_BINARY)", file=sys.stderr)
            return 2
        if shared_override and not has_version_string(binary):
            print(f"SKIP: {binary} is not the 580.196.07 reference "
                  "(set NV_RS_GP106_MCLK_BINARY to run)", file=sys.stderr)
            return 2
        oracle = Oracle(binary)
        # Every case entry point must exist before any case runs: a missing symbol
        # is a prerequisite gap (SKIP/2), not a KeyError traceback or OracleMismatch.
        missing = [name for name in CASE_ENTRIES if name not in oracle.by_name]
        if missing:
            raise MissingPrerequisite(
                f"{binary} lacks case entry symbols: {', '.join(missing)}")
        text = range(BASES[".text"], BASES[".text"] + len(oracle.sections[".text"]))
        outside = [name for name in CASE_ENTRIES if oracle.by_name[name] not in text]
        if outside:
            raise MissingPrerequisite(
                f"{binary}: case entry symbols outside .text: {', '.join(outside)}")
    except (ImportError, OSError, KeyError, MissingPrerequisite) as error:
        print(f"SKIP: {error}", file=sys.stderr)
        return 2
    cases = []

    def case(name, regs, call, expected_return, expected_accesses, **options):
        result, trace, logs = oracle.run_case(name, regs, call, **options)
        accesses = [[op, off, val] for op, off, val in trace]
        ok = result == expected_return and accesses == expected_accesses
        cases.append({"name": name, "result": result, "accesses": accesses,
                      "writes": [[op, off, val] for op, off, val in accesses if op == "W"],
                      "ok": ok, "logs": logs})
        if not ok:
            raise OracleMismatch(
                (name, hex(result), [[op, hex(off), hex(val)] for op, off, val in accesses]))

    # _nv017311rm(..., edx=0) clears bits 25-26 in 0x88150 (stock P8->P0).
    case("88150_clear_transition_gate",
         {0x88150: 0xE0000195},
         lambda: oracle.call("_nv017311rm", oracle.gpu, 0, 0),
         0, [["R", 0x88150, 0xE0000195], ["W", 0x88150, 0xE0000195]])
    # _nv017076rm(..., edx!=0) clears bits 16..23 in 0x8b980 (stock writes same).
    case("8b980_keep_enabled_gate",
         {0x8B980: 0x0200A043},
         lambda: oracle.call("_nv017076rm", oracle.gpu, 0, 1),
         0, [["R", 0x8B980, 0x0200A043], ["W", 0x8B980, 0x0200A043]])
    # _nv017076rm(..., edx=0) clears bits 16..23 and sets bit 17.
    case("8b980_set_link_gate",
         {0x8B980: 0x0200A043},
         lambda: oracle.call("_nv017076rm", oracle.gpu, 0, 0),
         0, [["R", 0x8B980, 0x0200A043], ["W", 0x8B980, 0x0202A043]])
    # _nv017835rm fallback (mode byte +0xa42 clear) programs bits 26..31 of 0x8b900.
    case("8b900_latch_mode",
         {0x8B900: 0x53FF0000},
         lambda: oracle.call("_nv017835rm", oracle.gpu, OBJ + 0x8000, 0xA, 2, 0),
         0, [["R", 0x8B900, 0x53FF0000], ["W", 0x8B900, 0xABFF0000]])
    # _nv017821rm programs substate timing 30/2/30/2 and polls bit 0 of 0x88a20.
    case("88a10_timing_and_88a20_poll",
         {0x88A10: 0x08640864, 0x88A20: 0x00000600},
         lambda: oracle.call("_nv017821rm", oracle.gpu, 0, 30, 2, 30, 2),
         0, [["R", 0x88A10, 0x08640864], ["W", 0x88A10, 0x081E081E],
             ["R", 0x88A20, 0x00000600], ["W", 0x88A20, 0x00000601],
             ["R", 0x88A20, 0x00000600]],
         )
    # Timeout of the substate poll returns the original 0x65 and logs line 0x2a3.
    case("88a20_poll_timeout",
         {0x88A10: 0x08640864, 0x88A20: 0x00000600},
         lambda: oracle.call("_nv017821rm", oracle.gpu, 0, 30, 2, 30, 2),
         0x65, [["R", 0x88A10, 0x08640864], ["W", 0x88A10, 0x081E081E],
                ["R", 0x88A20, 0x00000600], ["W", 0x88A20, 0x00000601],
                ["R", 0x88A20, 0x00000601]],
         poll_clear=False, timer_status=0x65)

    # Stock trace witness: verified only when explicitly selected
    # (NV_RS_GP106_MCLK_WITNESS=1). The mere presence of a capture beside the
    # checkout must not make the whole gate depend on its contents; when selected,
    # an unreadable capture is a prerequisite gap (SKIP/2) and a truncated or
    # malformed one is a real mismatch (exit 1).
    trace_path = ROOT.parent / "mmiotrace-p106-p0/mmiotrace.txt"
    witness = {"path": str(trace_path),
               "selected": os.environ.get("NV_RS_GP106_MCLK_WITNESS", "") == "1"}
    if witness["selected"]:
        try:
            available = trace_path.is_file()
            witness["available"] = available
            if not available:
                print(f"SKIP: witness trace not found at {trace_path} "
                      "(NV_RS_GP106_MCLK_WITNESS=1)", file=sys.stderr)
                return 2
            rows, complete, well_formed = witness_from_trace(trace_path)
            witness["accesses"] = rows
            witness["complete"] = complete
            witness["well_formed"] = well_formed
            expected = [
                ["R", 0x88150, 0xE0000195], ["W", 0x88150, 0xE0000195],
                ["R", 0x8B980, 0x0200A043], ["W", 0x8B980, 0x0200A043],
                ["R", 0x88150, 0xE0000195], ["W", 0x88150, 0xE0000195],
                ["R", 0x8B900, 0x53FF0000], ["W", 0x8B900, 0xABFF0000],
                ["R", 0x88A10, 0x08640864], ["W", 0x88A10, 0x081E081E],
                ["R", 0x88A20, 0x00000600], ["W", 0x88A20, 0x00000601],
                ["R", 0x88A20, 0x00000600],
            ]
            # A truncated (no SEQ trigger) or malformed capture is not a
            # complete witness, even if the rows seen so far match the prefix.
            witness["matches"] = complete and well_formed and rows == expected
            if not witness["matches"]:
                raise OracleMismatch(("trace witness", complete, well_formed, rows))
        except OSError as error:
            print(f"SKIP: cannot read witness trace {trace_path}: {error}",
                  file=sys.stderr)
            return 2

    output = ROOT / "target/gp106-mclk"
    output.mkdir(parents=True, exist_ok=True)
    report = {
        "binary": str(binary),
        "binary_sha256": hashlib.sha256(oracle.raw).hexdigest(),
        "cases": cases,
        "trace_witness": witness,
        "passed": True,
    }
    (output / "original-mclk-latch.json").write_text(
        json.dumps(report, indent=1) + "\n")
    print(f"gp106 mclk oracle: {len(cases)} cases passed"
          + ("; stock trace witness matched" if witness.get("matches") else ""))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except OracleMismatch as error:
        print(f"FAIL: gp106 mclk oracle: {error}", file=sys.stderr)
        raise SystemExit(1) from error
