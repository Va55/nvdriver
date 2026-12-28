"""Shared setup of the original-instruction harnesses for the GV100 PMU class.

Executed with exec() by tools/check_gpu_pmu_ls_start_binary.py and
tools/check_gpu_pmu_fbq_binary.py (it is not a program of its own).  It runs
tools/check_gpu_acr_load_binary.py unchanged up to the end of its traced V100
Load case and then adds the fixtures the PMU class needs.  See the docstrings
of the two harnesses for what is original code and what is fixture.
"""
import sys
from pathlib import Path

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _gpu_pmu_oracle_check import require  # noqa: E402

import unicorn.x86_const as X86

_ACR = Path(__file__).resolve().with_name("check_gpu_acr_load_binary.py")
_source = _ACR.read_text()
_marker = 'if "--traced" in sys.argv:'
require(_marker in _source)
_prefix = _source[:_source.index(_marker)]
_write_marker = '(ROOT / "target/gpu-stage").mkdir('
if _write_marker in _prefix:
    _prefix = _prefix[:_prefix.index(_write_marker)]
_PMU_ORIGINAL_ENV = True
_saved_file, __file__ = __file__, str(_ACR)
exec(compile(_prefix, str(_ACR), "exec"), globals())  # noqa: S102
__file__ = _saved_file

calls, asserts, diag = [], [], []
knobs = dict(freq=540000, clk_status=0, fuse_status=0x56, fuse_value=0, fs13=0, fs7=0)
pmu_vm = {"first": True}
irq = {"pending": [], "entry": None}
clock = [1000]


def _entered(emu, address, size, unused):
    name = entries.get(address - TEXT)
    if name:
        calls.append(name)


cpu.hook_add(UC_HOOK_BLOCK, _entered)


def sym(name):
    return address_of(by_name[name])


def fixture(size=0x1000):
    address = heap[0]
    heap[0] += (size + 0x3f) & ~0x1f
    require(heap[0] < HEAP + HEAP_BYTES)
    cpu.mem_write(address, bytes(size))
    return address


def vslot(target, offset):
    return entries.get(pointer(pointer(target) + offset) - TEXT)


def transcript_numbered(first, last):
    out = []
    for number in range(first, last + 1):
        kind, offset, value, unused = TRANSCRIPT_LINES[number - 1].split()
        if int(offset, 16) not in SERVICE_REGISTERS:
            out.append((number, f"{kind.lower()}:{int(offset, 16):x}:{int(value, 16):x}"))
    return out


def conditional(name, function):
    """A fixture that answers only some calls; the others run the original."""
    def handler(emu, address, size, unused):
        a = [emu.reg_read(register) for register in ARGUMENTS]
        result = function(a)
        if result is not None:
            leave(emu, result)
    cpu.hook_add(UC_HOOK_CODE, handler, begin=text(name), end=text(name))


def continue_in(emu, name, *arguments):
    """Leave a fixture by entering an original function with the fixture's return address."""
    for register, value in zip(ARGUMENTS, arguments, strict=False):
        emu.reg_write(register, value)
    emu.reg_write(UC_X86_REG_RIP, text(name))


# The fixture GPU has no class information: casts of it give the fixture's
# chip owner, RM owner or the GPU itself, as the original's casts would.
conditional("_nv005245rm", lambda a: None if a[0] != GPU else CHIP if a[1] == sym("_nv002957rm")
            else RM if a[1] == sym("_nv003247rm") else GPU)


@hook("_nv049086rm")
def ancestor(a, low):
    require(low[1] in (0x7ef3cb, 0x74bc71), hex(low[1]))
    return GPU


@hook("_nv053907rm")
def register_read(a, low):
    require((a[0], low[1], low[2]) == (GPU + 0x4120, 0, 0), a)
    values = state["reads"].get(low[3])
    require(values, f"unexpected read {low[3]:#x}")
    value = values.pop(0) if len(values) > 1 else values[0]
    emit(f"r:{low[3]:x}:{value:x}")
    return value


@hook("_nv028817rm")
def falcon_on_gpu(a, low):
    require(a[0] == GPU)
    return pointer(a[1] + 0x18)


@hook("_nv046744rm")
def assertion(a, low):
    asserts.append((function_at(pointer(cpu.reg_read(RSP))), low[0]))
    emit(f"as:{low[0]:x}")
    return 0


@hook("_nv047869rm", "_nv047868rm")
def diagnostic_record(a, low):
    diag.append((function_at(pointer(cpu.reg_read(RSP))), low[1]))
    diagnostics[0] += 1
    return 0


@hook("_nv031034rm")
def feature_state(a, low):
    value = knobs.get(f"fs{low[1]:x}", 0)
    emit(f"fs:{low[1]:x}:{low[2]:x}:{value:x}")
    return value


@hook("_nv043696rm")
def sub_descriptor(a, low):
    q(a[0], new_descriptor(a[4], 0, 1, 2, 0, 0, parent=a[1], offset=a[3]))
    emit(f"sd:{a[3]:x}:{a[4]:x}")
    return 0


@hook("_nv030645rm")
def child_iteration(a, low):
    emit(f"ci:{low[2]:x}")
    return 0


@hook("_nv053004rm")
def notification(a, low):
    emit(f"n:{low[1]:x}")
    return 0


@hook("_nv039553rm")
def bus_flush_all(a, low):
    emit("kf")
    return 0


@service("KernelBus+4a8")
def bus_4a8(a, low):
    emit(f"kb:{low[2]:x}")
    return 0


@service("GCX+258 object, vtable +30")
def gcx_child_30(a, low):
    emit("gx")
    return 0


@service("ClockManager+198")
def clock_198(a, low):
    emit(f"ck:{low[2]:x}:{knobs['clk_status']:x}:{knobs['freq']:x}")
    if not knobs["clk_status"]:
        d(a[3], knobs["freq"])
    return knobs["clk_status"]


@service("OBJFUSE+150")
def fuse_150(a, low):
    emit(f"fu:{knobs['fuse_status']:x}:{knobs['fuse_value']:x}")
    b(a[2], knobs["fuse_value"])
    return knobs["fuse_status"]


@service("PMU+308, executed earlier by the image harness")
def pmu_308(a, low):
    return 0


def _monotonic(a, low):
    clock[0] += 1000
    return clock[0]


hooks[address_of(by_name["os_get_monotonic_time_ns_hr"])] = ("os_get_monotonic_time_ns_hr",
                                                             _monotonic)

for _name in ("rbx", "rcx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"):
    _symbol = "__x86_indirect_thunk_" + _name
    if _symbol in by_name and address_of(by_name[_symbol]) not in installed:
        _address = address_of(by_name[_symbol])
        _register = getattr(X86, "UC_X86_REG_" + _name.upper())
        hooks[_address] = (_symbol, None)
        installed[_address] = cpu.hook_add(
            UC_HOOK_CODE, (lambda register: lambda emu, address, size, unused: emu.reg_write(
                UC_X86_REG_RIP, emu.reg_read(register)))(_register), begin=_address, end=_address)

_map_inner = hooks[text("_nv026096rm")][1]


def _address_space_map(emu, address, size, unused):
    a = [emu.reg_read(register) for register in ARGUMENTS]
    status = _map_inner(a, [value & 0xffffffff for value in a])
    if status == 0 and pmu_vm["first"] and descriptors[a[3]]["size"] == 0x207a00:
        pmu_vm["first"] = False
        emit("pin")
        continue_in(emu, "_nv052399rm", GPU, PMU, VASPACE, 1)
        return
    leave(emu, status)


def _interrupt_service(emu, address, size, unused):
    """One interrupt service pass; a case may make it deliver PMU messages.

    By default a delivering pass continues in the message function itself.
    A harness that sets irq["entry"] names the original function (and its
    arguments) such a pass continues in instead: the PMU class's interrupt
    service, as the interrupt dispatcher would call it."""
    emit("irq")
    if irq["pending"]:
        action = irq["pending"].pop(0)
        if action:
            action()
            if irq["entry"]:
                continue_in(emu, *irq["entry"]())
            else:
                continue_in(emu, "_nv052433rm", GPU, TRANSPORT, 0, 0)
            return
    leave(emu, 0)


unhook("_nv026096rm", "_nv043742rm", "_nv043743rm")
cpu.hook_add(UC_HOOK_CODE, _address_space_map, begin=text("_nv026096rm"),
             end=text("_nv026096rm"))
cpu.hook_add(UC_HOOK_CODE, _interrupt_service, begin=text("_nv037739rm"),
             end=text("_nv037739rm"))

GCX_CHILD = OBJ_22C0 + 0x1000
q(OBJ_22C0 + 0x258, GCX_CHILD)
q(GCX_CHILD, GCX_CHILD + 0x100)
q(GCX_CHILD + 0x130, gcx_child_30)
q(KBUS + 0x4a8, bus_4a8)
q(FUSE + 0x150, fuse_150)
SEQ, CLK, LPWR_GATING = fixture(0x400), fixture(0x400), fixture(0x200)
q(GPU + 0x1f48, SEQ)
q(GPU + 0x2058, CLK)
q(CLK + 0x198, clock_198)
TRANSPORT = 0


def construct_pmu():
    """The property initialiser with the owners in the constructor's order,
    then the class constructor.  The image harness configured the Falcon
    before; the two Falcon fields the constructor tests or resets are put back."""
    global TRANSPORT
    call("_nv005852rm", PMU, RM, CHIP)
    saved = byte(F_PMU + 0x511), word(F_PMU + 0x650)
    b(F_PMU + 0x511, 0)
    require(call("_nv051986rm", PMU, sym("_nv003201rm")) == 0)
    b(F_PMU + 0x511, saved[0])
    d(F_PMU + 0x650, saved[1])
    # _nv051821rm stores the kernel-side object here (cast of PMU+b08).
    q(PMUX + 0x18d0, pointer(PMU + 0xb08) - 8)
    TRANSPORT = pointer(PMU + 0xf68) - 8
    require(vslot(TRANSPORT, 0x68) == "_nv052433rm" and vslot(TRANSPORT, 0x60) == "_nv052441rm")


def construct_engine(location=0x30000000):
    """ConstructEngine _nv051982rm; GPU+5300 bits 28-29 place the instance block."""
    d(GPU + 0x5300, location)
    saved = pointer(PMU + 0x308)
    q(PMU + 0x308, pmu_308)
    status = call("_nv051982rm", GPU, PMU)
    q(PMU + 0x308, saved)
    return status


def pmu_snapshot():
    return loaded_state()


def pmu_restore(saved):
    restore_loaded(saved)


def _state_dump(a, low):
    """PMU vtable +508: the original's state dump after a failed wait."""
    emit(f"dump:{low[2]:x}")
    return 0


hooks[text(vslot(PMU, 0x508))] = (vslot(PMU, 0x508), _state_dump)


READ_BACK = set()


@hook("_nv053912rm")
def register_write(a, low):
    """Registers in READ_BACK read back the value last written (queue positions)."""
    require((a[0], low[1], low[2]) == (GPU + 0x4120, 0, 0), a)
    emit(f"w:{low[3]:x}:{low[4]:x}")
    if low[3] in READ_BACK:
        state["reads"][low[3]] = [low[4]]
    return 0
