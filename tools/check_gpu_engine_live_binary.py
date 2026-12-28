#!/usr/bin/env python3
"""Run chosen engine callbacks as original code inside the original stage passes over a
constructed GV100, and write an oracle of what each one does.

This extends tools/check_gpu_engine_dispatch_binary.py (imported unchanged; the RM API
emulator behind it is imported unchanged too). The GPU object and every engine object are
the ones the original's core init, probe and gpumgrAttachGpu build. The original passes
_nv031220rm (PreInit), _nv031215rm (Init) and _nv031217rm (Load with PostLoad) then run
from their entries. As in the dispatch oracle every non-default stage slot is a recorder
that returns 0, except the callbacks selected for a case: those run as original instructions,
in their place in the walk, with the lock state the original dispatcher gives them. Survey
cases select the target callback and its earlier non-default callbacks of the same class in
stock lifecycle order.

Two things are written per case:

0. The header lines of the dispatch oracle for this GPU (`defaults`, `list`, `absent`,
   `missing`, `default-present`, `class`), and at the end its `observe` and `callback` lines.

1. `construct` lines: the construction-time value of every field the Rust engine states
   (`gpu/engine_bodies.rs::States`, `gpu/engine_bodies_more.rs`) and their arguments hold,
   read from the constructed objects before any pass runs. `construct-pointer` lines give a
   pointer field the Rust constructor states (`gpu/timer/construct.rs`) as `null`, an offset
   into its own object, or `outside`.

2. Per live callback, a `live` block:
     live <descriptor> <slot> <wrapper> <body> <locked>
     r <offset> <value> <source>     production read in master's format
     survey reads add <provenance> <detail> for the isolated worker record
     w <offset> <value>              register write at body level
     call <name> <args> = <result>   a callee the body reaches that is not part of the body
     registry <key> = <status>       _nv049786rm; the fixture has no key
     out <name> <value>              a value the callee left behind (see LEFT_BEHIND)
     in r/w ...                      register access inside that callee (not the body's)
     mem body|call <Object>+<offset> <old> <new>
                                     bytes of the GPU object and of every engine object that
                                     changed outside / inside callees, as hex strings
     status <value>

   The boundary between a body and its callees is `TRANSPARENT`: the functions the Rust body
   reproduces itself (named in the Rust module of each body). Every other function entered
   from the body or from a transparent function is a callee: it runs as original code (or as
   the fixture the emulator has for it), and is recorded with its result.

Register values. Reads in the BAR2 BAR0 window return an emulated BAR2 value after a prior
write. Otherwise a declared fixture is used only when the transcript has no history for the
offset; missing transcript and fixture values stop the harness. Reads consume transcript
values before the pass floor, then the first transcript read. Provenance and the selected rule
are recorded per read. Writes to 0x1700
select the BAR0 window; writes in 0x700000-0x800000 update emulated BAR2 state, and only
translated framebuffer offsets in 0x7fff0e000-0x7fff0f000 also update the two BAR2 memory
aliases; other writes are recorded without affecting later reads.

What this proves: on the GPU the original constructs in emulation, with the earlier
callbacks of the surveyed class run in stock order and all other non-default callbacks
replaced by recorders, what the target body reads, writes, calls and stores, and its status.
What it does not prove: that a recorded callee has a Rust producer; that the state these bodies
see equals a physical first open's, where the earlier callbacks and pre-stage steps of
_nv000790rm ran; anything about hardware.
"""
import difflib
import hashlib
import json
import os
import sys
from pathlib import Path

if str(Path(__file__).resolve().parent) not in sys.path:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from _gpu_bar1_engine_oracle_check import require, write_or_check_json, write_or_check_text  # noqa: E402

from _survey_inputs import (digest_fd, parse_transcript,
                                    READ_PROVENANCE_RULES, WRITE_EFFECT_RULES,
                                    bar2_write_effect, register_read_value,
                                    resolve_survey_transcript, survey_stop_fields,
                                    transcript_snapshot, verify_sealed_fd,
                                    incomplete_worker_result)  # noqa: E402

READ_POLICY_TEXT = "; ".join(f"{name}: {rule}"
                              for name, rule in READ_PROVENANCE_RULES.items())
WRITE_POLICY_TEXT = "; ".join(f"{name}: {rule}"
                               for name, rule in WRITE_EFFECT_RULES.items())
CALLBACK_CLASS_IDS = {"OBJMC": 0x9aad0e, "KernelMc": 0x3827ff,
                      "OBJTMR": 0x9ddede, "OBJBUS": 0xcc4c31, "OBJACR": 0xdb32a1}

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/gpu-stage"
SPINE = json.loads((ROOT / "analysis/closed-driver-580/first-open-spine.json").read_text())
CHILDREN = {child["class_id"]: child for child in SPINE["children"]}
D = R = E = world = None
ARGS = BASES = CONTINUE = EXT = STACK = None
UC_HOOK_BLOCK = UC_HOOK_CODE = UC_HOOK_MEM_WRITE = None
UC_X86_REG_RIP = UC_X86_REG_RSI = UC_X86_REG_RSP = None
# Stock dispatcher sequence, as named by the pass entry points and confirmed by the
# callback events in original-engine-live.txt. Unlocked/locked slots are dispatched within
# the same PreInit or Init pass; they are not automatically prerequisites for one another.
STAGE_PASSES = (
    ("_nv031220rm", ("PreInitUnlocked", "PreInitLocked")),
    ("_nv031215rm", ("InitUnlocked", "InitLocked")),
    ("_nv031217rm", ("PreLoad", "Load", "PostLoad")),
)
LIVE_STUBS = 0x09200000
BAR0_PHYS, BAR0_SIZE = 0xa9000000, 0x1000000
BAR2_PHYS, BAR2_SIZE = 0x387400000000, 0x2000000
BAR2_VA = 0x50000000
BAR2_VRAM = {}
BAR0_WIN = [0x7fff0 << 16]
READ_FIXTURES = {
    "ptimer_hi": {"offset": 0x9410, "value": 0x0,
                  "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "ptimer_lo": {"offset": 0x9400, "value": 0x1000,
                  "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "untraced_8b980": {"offset": 0x8b980, "value": 0x0,
                        "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    # V100 per-GPC TPC values were forced in the known lost-event gap; see the
    # original trace references in reports/gpu-graphics-load-original.json.
    "v100_tpc_0x502608": {"offset": 0x502608, "value": 0x40007,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "v100_tpc_0x50a608": {"offset": 0x50a608, "value": 0x40007,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "v100_tpc_0x512608": {"offset": 0x512608, "value": 0x40007,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "v100_tpc_0x51a608": {"offset": 0x51a608, "value": 0x40006,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "v100_tpc_0x522608": {"offset": 0x522608, "value": 0x40007,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "v100_tpc_0x52a608": {"offset": 0x52a608, "value": 0x40006,
                           "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    # Late Graphics InitLocked reads from the same lost-event gap; see
    # tools/check_gpu_graphics_init_binary.py.
    "gr_init_0x1070": {"offset": 0x1070, "value": 0x0,
                        "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "gr_init_0x40960c": {"offset": 0x40960c, "value": 0x0,
                          "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
    "gr_init_0x500920": {"offset": 0x500920, "value": 0x0,
                          "source": "tools/check_gpu_engine_live_binary.py::READ_FIXTURES"},
}
READ_FIXTURES_BY_OFFSET = {item["offset"]: (name, item["value"])
                           for name, item in READ_FIXTURES.items()}
READ_FIXTURE_SOURCES = {
    "bar2_vram_state": {
        "source": "tools/check_gpu_engine_live_binary.py::_bar2_mem_write/register_write",
        "value": "dynamic: value previously written by the instruction emulator",
    },
    **READ_FIXTURES,
}


def _bar2_mem_write(uc, access, addr, size, val, user):
    off = addr - BAR2_VA
    if 0xfa9000 <= off < 0xfaa000:
        BAR2_VRAM[0x7fff0e000 + (off - 0xfa9000)] = val & 0xffffffff
    elif 0 <= off < 0x1000:
        BAR2_VRAM[0x7fff0e000 + off] = val & 0xffffffff



OBJMC, KERNEL_MC, INTR, OBJTMR, OBJBUS = (
    CALLBACK_CLASS_IDS["OBJMC"], CALLBACK_CLASS_IDS["KernelMc"],
    0xc06e44, CALLBACK_CLASS_IDS["OBJTMR"], CALLBACK_CLASS_IDS["OBJBUS"])
KERNEL_FIFO, OBJDPAUX = 0xf3e155, 0xfd2ab9
HSHUB_MANAGER, VIRT_MEM_ALLOCATOR, OBJSEC2 = 0xbb32b9, 0x899e48, 0x28c408

# Functions that only carry a register access, a fill or a copy: the access macros with
# their bookkeeping (_nv030477rm, _nv031156rm, _nv013539rm, _nv031155rm around a read;
# _nv031157rm, _nv030927rm; _nv031395rm, _nv031426rm, _nv031390rm, _nv031478rm, _nv053913rm,
# _nv031338rm, _nv031391rm, _nv031447rm, _nv013540rm around a write), the port-layer fill
# and copy, the bit-vector helpers _nv017883rm.._nv017898rm, and _nv059479rm, which only
# returns a global word (REA listing: `mov eax, [global]; ret`).
PLUMBING = {"_nv053907rm", "_nv015884rm", "_nv053912rm", "_nv015885rm", "_nv049612rm",
            "_nv049615rm", "_nv030477rm", "_nv031156rm", "_nv013539rm", "_nv031155rm",
            "_nv031395rm", "_nv031426rm", "_nv031390rm", "_nv031478rm", "_nv053913rm",
            "_nv031157rm", "_nv030927rm", "_nv031338rm", "_nv031391rm", "_nv031447rm",
            "_nv013540rm", "_nv052705rm", "_nv052695rm", "os_mem_set", "os_mem_copy",
            "_nv017883rm", "_nv017885rm", "_nv017887rm", "_nv017890rm", "_nv017897rm",
            "_nv017898rm", "_nv059479rm"}
# The access macros count in the GPU object (GPU+4120..+413f); those bytes are left out of
# the `mem` lines.
IO_BOOKKEEPING = ("GPU", 0x4120, 0x4140)
# Per body (symbol number): the functions the Rust body reproduces itself.
TRANSPARENT = {
    43631: (),
    # _nv049734rm returns its second argument (gpu/mc_init.rs).
    43629: ("_nv049734rm",),
    # _nv043627rm is the tail of InitLocked (gpu/mc_init.rs::init_locked).
    43628: ("_nv043627rm",),
    # HAL body _nv043573rm and the engine-2 reset leaf (gpu/mc_load.rs).
    43630: ("_nv043573rm", "_nv043634rm", "_nv043619rm", "_nv041568rm", "_nv043639rm"),
    41564: (),
    41565: (),
    # _nv037667rm with the entry count _nv037608rm and the vector length _nv060224rm
    # (gpu/intr_init.rs::init_interrupt_table); _nv052705rm is the table fill.
    37777: ("_nv037667rm", "_nv037608rm", "_nv060224rm", "_nv052705rm"),
    37773: (),
    # Bit-vector helpers over 0xb3 bits (gpu/intr_init.rs::init_locked).
    37772: (),
    37775: (),
    # HAL +190 _nv059661rm (gpu/timer/init.rs::program_time).
    59663: ("_nv059661rm",),
    59665: (),
    # HAL +300 _nv018541rm (gpu/bus_stage.rs::pre_init_locked).
    18656: ("_nv018541rm",),
    18653: (),
    # HAL +188 _nv018574rm, +1a8 _nv018683rm, +220 _nv018640rm with +210 _nv018450rm,
    # +370 _nv018468rm, +230 _nv018641rm, +228 _nv018636rm, +458 _nv018539rm
    # (gpu/bus_stage.rs::load).
    18654: ("_nv018574rm", "_nv018683rm", "_nv018640rm", "_nv018450rm", "_nv018468rm",
            "_nv018641rm", "_nv018636rm", "_nv018539rm"),
    # _nv045390rm returns 0 and HAL +308 _nv018459rm is empty (gpu/bus_stage.rs::post_load).
    18655: ("_nv045390rm", "_nv018459rm"),
    40425: (),
    26431: (),
    59666: (),
    59664: (),
    35792: (),
    42134: (),
    26119: (),
    55934: (),
    41689: (),
    34705: (),
    26118: ("_nv026109rm", "_nv039138rm"),
    43154: (),
    42120: (),
    42121: (),
    29564: (),
    17796: (),
    51784: (),
    44121: (),
    46909: (),
    47700: (),
    60193: (),
    41692: (),
    52516: (),
    43151: (),
    60810: (),
    27312: (),
    26428: (),
    39254: (),
    46207: (),
    39252: (),
    27165: (),
    39600: (),
    41881: (),
    41067: (),
    39835: (),
    19107: (),
    19420: (),
    35860: (),
    45883: (),
    27308: (),
    46438: (),
    55926: (),
    29252: (),
    35861: (),
    39596: (),
    46443: (),
    45894: (),
    44122: (),
    29251: (),
    34083: (),
    47702: (),
    27306: (),
    18407: (),
    19113: (),
    34708: (),
    43238: (),
    51861: (),
    39599: (),
    43239: (),
    16955: (),
    40424: (),
    29563: (),
    18410: (),
    36574: (),
    43152: (),
    33667: (),
    21153: (),
    21152: (),
    51782: (),
    59396: (),
    45897: (),
    45895: (),
    19109: (),
    34082: (),
    27162: (),
    37346: (),
    43155: (),
    50988: (),
    41066: (),
    46437: (),
    18405: (),
    41551: (),
    59806: (),
    39837: (),
    44123: (),
    45882: (),
    36573: (),
    21154: (),
    51783: (),
    47699: (),
    40959: (),
    37348: (),
    28310: (),
    16961: (),
    17792: (),
    41688: (),
    44120: (),
    29562: (),
    40957: (),
    43236: (),
    39251: (),
    41690: (),
    50986: (),
    28307: (),
    39595: (),
    51858: (),
    17793: (),
    59397: (),
    40958: (),
    27311: (),
    50987: (),
    17795: (),
    39597: (),
    40427: (),
    33663: (),
    33665: (),
    55933: (),
    28309: (),
}
CLOCK_MANAGER = 0xbcadd3
FAN = 0xadd018
GCX = 0x4507c4
GRAPHICS = 0xd334df
GRAPHICS_MANAGER = 0x2f465a
HSHUB = 0x5b3331
KERNEL_BIF = 0xdbe523
KERNEL_BUS = 0xd2ac57
KERNEL_CE = 0x242aca
KERNEL_GMMU = 0x29362f
KERNEL_GRAPHICS = 0xea3fa9
KERNEL_HWPM = 0xc8c00f
KERNEL_MEMORY_SYSTEM = 0x7faff1
KERNEL_MIG_MANAGER = 0x1c1bf
KERNEL_NVLINK = 0xce6818
KERNEL_PERF = 0xc53a57
KERNEL_PMU = 0xab9d7d
LPWR = 0x112230
MEMORY_MANAGER = 0x22ad47
MEMORY_SYSTEM = 0x174e21
MIG_MANAGER = 0xfd75d0
NV_DEBUG_DUMP = 0x7e80a2
NVLINK = 0x790a3c
OBJACR = CALLBACK_CLASS_IDS["OBJACR"]
OBJBIF = 0xd1c956
OBJBSP = 0x8f99e1
OBJCE = 0x793ceb
OBJCIPHER = 0x8dd911
OBJFBFLCN = 0x8a20bf
OBJFIFO = 0xb02365
OBJGMMU = 0xd7a41d
OBJHDACODEC = 0xa576e2
OBJHWPM = 0x97e43b
OBJINFOROM = 0xe1639
OBJLSFM = 0x9a25e4
OBJMSENC = 0xe97b6c
OBJUVM = 0xf9a17d
OBJVBIOS = 0x5dc772
OBJVOLT = 0xa68120
PERF = 0xed0b65
PMGR = 0x894574
PMU = 0xf3d722
THERM = 0x6c1e56
# The callbacks that run as original code: (class id, slot) -> body symbol number.
LIVE = {
    (OBJMC, "PreInitUnlocked"): 43631, (OBJMC, "InitUnlocked"): 43629,
    (OBJMC, "InitLocked"): 43628, (OBJMC, "Load"): 43630,
    (KERNEL_MC, "InitLocked"): 41564, (KERNEL_MC, "Load"): 41565,
    (INTR, "PreInitLocked"): 37777, (INTR, "InitUnlocked"): 37773,
    (INTR, "InitLocked"): 37772, (INTR, "Load"): 37775,
    (OBJTMR, "InitLocked"): 59663, (OBJTMR, "Load"): 59665,
    (OBJBUS, "PreInitLocked"): 18656, (OBJBUS, "InitLocked"): 18653,
    (OBJBUS, "Load"): 18654, (OBJBUS, "PostLoad"): 18655,
    (KERNEL_FIFO, "Load"): 40425, (KERNEL_MEMORY_SYSTEM, "Load"): 41689,
    (OBJDPAUX, "Load"): 26431,
    (OBJTMR, "PreInitLocked"): 59666, (OBJTMR, "InitUnlocked"): 59664,
    (LPWR, "PreInitLocked"): 43154,
    (OBJHDACODEC, "InitLocked"): 34705,
    (HSHUB_MANAGER, "InitLocked"): 35792, (KERNEL_PMU, "InitLocked"): 42134,
    (KERNEL_PERF, "InitLocked"): 42120, (KERNEL_PERF, "Load"): 42121,
    (OBJGMMU, "PostLoad"): 29564,
    (OBJBIF, "PreInitLocked"): 17796, (PMGR, "PreInitLocked"): 51784,
    (MEMORY_MANAGER, "Load"): 44121, (NV_DEBUG_DUMP, "InitLocked"): 46909,
    (NVLINK, "PostLoad"): 47700,
    (OBJVBIOS, "PreInitLocked"): 60193, (KERNEL_MEMORY_SYSTEM, "PreLoad"): 41692,
    (PMU, "PreInitLocked"): 52516, (LPWR, "Load"): 43151,
    (OBJVOLT, "Load"): 60810, (OBJFBFLCN, "PostLoad"): 27312,
    (OBJDPAUX, "InitLocked"): 26428, (KERNEL_BIF, "PostLoad"): 39254,
    (MIG_MANAGER, "InitLocked"): 46207, (KERNEL_BIF, "Load"): 39252,
    (FAN, "Load"): 27165,
    (KERNEL_BUS, "PreLoad"): 39600, (KERNEL_MIG_MANAGER, "InitLocked"): 41881,
    (KERNEL_GRAPHICS, "Load"): 41067, (KERNEL_CE, "InitLocked"): 39835,
    (OBJCE, "InitUnlocked"): 19107,
    (OBJCIPHER, "PreInitUnlocked"): 19420,
    (HSHUB, "InitLocked"): 35860, (HSHUB, "Load"): 35861,
    (MEMORY_SYSTEM, "InitUnlocked"): 45883, (MEMORY_SYSTEM, "PostLoad"): 45894,
    (OBJFBFLCN, "InitUnlocked"): 27308,
    (OBJMSENC, "InitUnlocked"): 46438, (OBJMSENC, "Load"): 46443,
    (OBJSEC2, "InitUnlocked"): 55926,
    (GCX, "PreLoad"): 29252, (GCX, "PostLoad"): 29251,
    (KERNEL_BUS, "Load"): 39596,
    (MEMORY_MANAGER, "PostLoad"): 44122,
    (GRAPHICS_MANAGER, "PostLoad"): 34083,
    (NVLINK, "PreInitLocked"): 47702,
    (OBJFBFLCN, "InitLocked"): 27306,
    (OBJBSP, "InitUnlocked"): 18407,
    (OBJCE, "PreLoad"): 19113,
    (OBJHDACODEC, "Load"): 34708,
    (OBJLSFM, "Load"): 43238,
    (PMU, "PostLoad"): 51861,
    (KERNEL_BUS, "PreInitLocked"): 39599,
    (OBJLSFM, "PreInitLocked"): 43239,
    (OBJACR, "InitLocked"): 16955,
    (KERNEL_FIFO, "InitLocked"): 40424,
    (OBJGMMU, "Load"): 29563,
    (OBJBSP, "Load"): 18410,
    (OBJHWPM, "Load"): 36574,
    (LPWR, "PostLoad"): 43152,
    (GRAPHICS, "PreInitLocked"): 33667,
    (CLOCK_MANAGER, "InitUnlocked"): 21153,
    (CLOCK_MANAGER, "InitLocked"): 21152,
    (PMGR, "InitLocked"): 51782,
    (THERM, "InitLocked"): 59396,
    (MEMORY_SYSTEM, "PreInitUnlocked"): 45897,
    (MEMORY_SYSTEM, "PreInitLocked"): 45895,
    (OBJCE, "PreInitLocked"): 19109,
    (GRAPHICS_MANAGER, "InitLocked"): 34082,
    (FAN, "InitLocked"): 27162,
    (OBJINFOROM, "Load"): 37346,
    (LPWR, "PreLoad"): 43155,
    (KERNEL_GRAPHICS, "InitLocked"): 41066,
    (OBJMSENC, "InitLocked"): 46437,
    (OBJBSP, "InitLocked"): 18405,
    (KERNEL_HWPM, "InitUnlocked"): 41551,
    (OBJUVM, "InitUnlocked"): 59806,
    (KERNEL_CE, "Load"): 39837,
    (PERF, "PostLoad"): 50988,
    (VIRT_MEM_ALLOCATOR, "InitLocked"): 26118,
    (VIRT_MEM_ALLOCATOR, "PostLoad"): 26119,
    (OBJSEC2, "PostLoad"): 55934,
    (KERNEL_MEMORY_SYSTEM, "PreInitLocked"): 41691,
    (MEMORY_MANAGER, "PreInitLocked"): 44123,
    (MEMORY_SYSTEM, "InitLocked"): 45882,
    (OBJHWPM, "InitUnlocked"): 36573,
    (CLOCK_MANAGER, "Load"): 21154,
    (PMGR, "Load"): 51783,
    (NVLINK, "Load"): 47699,
    (KERNEL_GMMU, "PostLoad"): 40959,
    (OBJINFOROM, "PostLoad"): 37348,
    (OBJFIFO, "PostLoad"): 28310,
    (OBJACR, "PreInitLocked"): 16961,
    (OBJBIF, "InitLocked"): 17792,
    (KERNEL_MEMORY_SYSTEM, "InitLocked"): 41688,
    (MEMORY_MANAGER, "InitLocked"): 44120,
    (OBJGMMU, "InitLocked"): 29562,
    (KERNEL_GMMU, "InitLocked"): 40957,
    (OBJLSFM, "InitLocked"): 43236,
    (KERNEL_BIF, "InitLocked"): 39251,
    (KERNEL_MEMORY_SYSTEM, "PostLoad"): 41690,
    (PERF, "InitLocked"): 50986,
    (OBJFIFO, "InitLocked"): 28307,
    (KERNEL_BUS, "InitLocked"): 39595,
    (PMU, "InitLocked"): 51858,
    (OBJBIF, "Load"): 17793,
    (THERM, "Load"): 59397,
    (KERNEL_GMMU, "Load"): 40958,
    (OBJFBFLCN, "Load"): 27311,
    (PERF, "Load"): 50987,
    (OBJBIF, "PostLoad"): 17795,
    (KERNEL_BUS, "PostLoad"): 39597,
    (KERNEL_FIFO, "PostLoad"): 40427,
    (GRAPHICS, "InitLocked"): 33663,
    (GRAPHICS, "Load"): 33665,
    (OBJSEC2, "Load"): 55933,
    (OBJFIFO, "Load"): 28309,
}
WORKER_TIMEOUT_SECONDS = 240
# Production register selection inherited from the master live walk. These callback
# transcript windows control the emulated reads; they are not callback-attribution output.
WINDOWS = {
    (OBJBUS, "PreInitLocked"): (37591, 37603),
    (OBJACR, "PreInitLocked"): (37713, 37722),
    (OBJMC, "InitLocked"): (48161, 48181),
    (OBJTMR, "InitLocked"): (48182, 48184),
    (OBJBUS, "InitLocked"): (107714, 107727),
    (OBJMC, "Load"): (139243, 139246),
    (KERNEL_MC, "Load"): (139247, 139248),
    (OBJTMR, "Load"): (139250, 139259),
    (OBJBUS, "Load"): (140573, 140587),
}
# Transcript floor for each pass, using the repository's transcript input.
PASS_START = {"_nv031220rm": 37296, "_nv031215rm": 47967, "_nv031217rm": 138803}
# Callees whose result is also a value they leave behind: name -> (argument index, bytes).
LEFT_BEHIND = {"_nv030645rm": (1, 4), "_nv049684rm": ((0, 4), (1, 4)), "_nv031094rm": (2, 4),
               "_nv019282rm": (3, 1), "_nv019141rm": (3, 1)}

# Construction-time fields: (object, offset, bytes). Objects are "GPU", a class name, or
# "<class>@<name>" for a field of another engine a body reads or writes.
FIELDS = (
    # gpu/mc_init.rs::State
    ("OBJMC", 0x1b8, 1), ("OBJMC", 0x1b9, 1), ("OBJMC", 0x1bb, 1), ("OBJMC", 0x1c4, 1),
    ("OBJMC", 0x1c5, 1), ("OBJMC", 0x1c6, 1), ("OBJMC", 0x1c7, 1),
    ("GPU", 0x98d, 1), ("GPU", 0x99c, 1), ("GPU", 0x99e, 1),
    # gpu/kernel_mc.rs::State (InitLocked stores both)
    ("KernelMc", 0x108, 1), ("KernelMc", 0x10c, 4),
    # gpu/intr_init.rs::State and the service table
    ("Intr", 0x3f0, 1), ("Intr", 0x3f5, 1), ("Intr", 0x3f6, 1), ("Intr", 0x3f7, 1),
    ("Intr", 0x448, 4), ("Intr", 0x1518, 40), ("Intr", 0x1540, 40), ("Intr", 0x1608, 56),
    ("Intr", 0x1640, 1), ("Intr", 0x1668, 8), ("Intr", 0x1670, 8), ("Intr", 0x1678, 4),
    ("Intr", 0x1684, 4), ("Intr", 0x1688, 24), ("Intr", 0x16b8, 4), ("Intr", 0x16c8, 4),
    ("Intr", 0x16cc, 1), ("GPU", 0xdec, 4), ("Intr", 0x450, 0x10c8),
    # gpu/timer/init.rs::{InitState, Selection}; the two list heads and the callback kind
    # gpu/timer/load.rs reads
    ("OBJTMR", 0x2518, 4), ("OBJTMR", 0x24e, 1), ("OBJTMR", 0x248, 4), ("OBJTMR", 0x250, 8),
    ("OBJTMR", 0x258, 8),
    ("GPU", 0x90b, 1), ("GPU", 0x998, 1), ("GPU", 0x69e4, 4), ("GPU", 0xe01, 1),
    # gpu/bus_stage.rs::State
    ("OBJBUS", 0x460, 1), ("OBJBUS", 0x461, 1), ("OBJBUS", 0x467, 1), ("OBJBUS", 0x469, 1),
    ("OBJBUS", 0x5e4, 4), ("OBJBUS", 0x5e8, 1), ("OBJBUS", 0x5f0, 1), ("OBJBUS", 0x664, 4),
    ("OBJBUS", 0x668, 4), ("GPU", 0x4dd8, 4),
    # gpu/engine_bodies.rs::Arguments
    ("GPU", 0x90f, 1), ("GPU", 0xe00, 1), ("GPU", 0x52fc, 1), ("GPU", 0x6d29, 1),
    # OBJHDACODEC InitLocked (_nv034705rm) & VirtMemAllocator InitLocked (_nv026118rm)
    ("OBJHDACODEC", 0x218, 4),
    ("VirtMemAllocator", 0x120, 4),
    # GCX PreLoad (_nv029252rm)
    ("GCX", 0x1f8, 1),
    ("GCX", 0x1fb, 1),
    # OBJCE PreLoad (_nv019113rm)
    *[pair for i in range(9) for pair in ((f"OBJCE[{i}]", 0x485, 1), (f"OBJCE[{i}]", 0x489, 1))],
    # OBJBSP Load (_nv018410rm) & OBJHWPM Load (_nv036574rm)
    ("OBJBSP[0]", 0x448, 4),
    ("OBJHWPM", 0x82c, 4),
    # Graphics PreInitLocked (_nv033667rm) & Therm InitLocked (_nv059396rm)
    ("GraphicsManager", 0x650, 1),
    ("Therm", 0x708e, 1),
    # MemorySystem PreInitUnlocked (_nv045897rm) & PreInitLocked (_nv045895rm)
    ("MemorySystem", 0x8cb5, 1),
    ("MemorySystem", 0x8bfc, 4),
    ("MemorySystem", 0x8c11, 1),
    ("MemorySystem", 0x8c15, 1),
    ("MemorySystem", 0x13e8, 8),
    ("MemorySystem", 0x3f58, 8),
    ("MemorySystem", 0x8cf1, 1),
    ("MemorySystem", 0x8c48, 1),
    # Fan InitLocked (_nv027162rm), Lpwr PreLoad (_nv043155rm), OBJINFOROM Load (_nv037346rm)
    ("Fan", 0x14c, 4),
    ("Fan", 0x154, 4),
    ("Fan", 0x178, 24),
    ("Lpwr", 0x1208, 8),
    ("OBJINFOROM", 0x1f80, 1),
)
# State fields added to the connected engine bodies after the original
# construction snapshot was defined. Capture the actual constructed bytes;
# do not infer initial values from the later lifecycle writes.
FIELDS += (
    ("KernelMemorySystem", 0x290, 4), ("KernelMemorySystem", 0x298, 8),
    ("KernelGraphics[0]", 0x1e0, 8), ("OBJBSP[0]", 0x4b8, 8),
    *((f"OBJMSENC[{i}]", 0x308, 8) for i in range(3)),
    ("KernelCE[0]", 0x24c, 1), ("KernelCE[0]", 0x238, 8),
    ("OBJUVM", 0x230, 8), ("OBJUVM", 0x218, 8),
    ("KernelHwpm", 0x118, 4), ("KernelHwpm", 0x11c, 4), ("KernelHwpm", 0x124, 4),
    *(("KernelHwpm", off, 8) for off in (0x130, 0x138, 0x140, 0x148)),
    ("OBJHWPM", 0x8a0, 9 * 8),
    *(("Nvlink", off, 8) for off in (0xc70, 0xc88, 0xc90, 0x30700)),
    ("Nvlink", 0x30740, 4),
    *(("Nvlink", 0xd30 + i * 0x14d8, 1) for i in range(6)),
    ("OBJBIF", 0xa54, 0x144), ("OBJBIF", 0xbcb, 1),
    ("MemoryManager", 0x460, 8), ("MemoryManager", 0xbc0, 4), ("MemoryManager", 0xcfc, 4),
    ("KernelGmmu", 0x490, 8), ("OBJLSFM", 0x194, 4),
    *(("Perf", off, 1) for off in (0x35d, 0x35f)),
    ("Perf", 0x1b64, 4), ("Perf", 0x8e0c8, 24),
    ("Perf", 0x8e0e4, 8), ("Perf", 0x8f210, 8), ("Perf", 0x881ec, 4),
    *(("Therm", off, 1) for off in (0x348, 0x34b, 0x34c, 0x648, 0x708c, 0x708d)),
    *(("Therm", off, 4) for off in (0x6eb0, 0x6eb4, 0x6ebc, 0x6ec0, 0x6ec4, 0x6ecc,
                                    0x705c, 0x7064, 0x7114, 0x7124)),
    ("Therm", 0x7180, 8), ("Therm", 0x7788, 8),
    ("Graphics[0]", 0x1589, 2), ("Graphics[0]", 0x1604, 4),
    ("Graphics[0]", 0x1620, 4), ("Graphics[0]", 0x162c, 4),
)
# OBJTMR ConstructEngine _nv059547rm with _nv049710rm (gpu/timer/construct.rs): the
# property byte it tests, the words it stores, and the two bytes of every alarm-pool entry.
FIELDS += (
    ("OBJTMR", 0x24b, 1), ("OBJTMR", 0x251c, 1), ("OBJTMR", 0x2510, 8),
    ("OBJTMR", 0x2520, 8), ("OBJTMR", 0x2068, 8),
) + tuple(("OBJTMR", 0x268 + 0x50 * entry + field, 1)
          for entry in range(96) for field in (0x20, 0x30))
# Pointer fields it stores, written as `construct-pointer <label>+<offset> <target>`: `null`,
# `+<offset>` into the same object, or `outside` (the spinlock). The free-list heads, the next
# link of every entry of both pools, and the event +24f8 (null unless OBJTMR+24b is set).
OBJECT_POINTERS = (
    ("OBJTMR", 0x2500), ("OBJTMR", 0x260), ("OBJTMR", 0x2070), ("OBJTMR", 0x24f8),
) + tuple(("OBJTMR", 0x268 + 0x50 * entry + 0x48) for entry in range(96)) \
  + tuple(("OBJTMR", 0x2078 + 0x20 * entry + 0x18) for entry in range(36))
# Fields of other engines' objects: (label, GPU child offset, offset in that object, bytes).
FOREIGN = (
    ("gpu_2068_337", 0x2068, 0x337, 1), ("gpu_1ec0_4384", 0x1ec0, 0x4384, 4),
    ("gpu_1f90_4a0", 0x1f90, 0x4a0, 4), ("gpu_1f70_190a", 0x1f70, 0x190a, 1),
    ("gpu_22c8_11d8", 0x22c8, 0x11d8, 8),
    ("gpu_22c8_11c0", 0x22c8, 0x11c0, 8),
    ("gpu_1e90_334", 0x1e90, 0x334, 1), ("gpu_1e90_344", 0x1e90, 0x344, 4),
)
# Child pointers whose presence the bodies test.
POINTERS = (0x1ec0, 0x20e8, 0x2120, 0x22f8, 0x1f90, 0x1f70, 0x1fb8, 0x1f80, 0x22c8, 0x2068)

live = {}
transcript = []
_transcript_identity = None


def reset_transcript_caches():
    """Drop per-process path caches before a new survey invocation."""
    global _transcript_identity
    transcript.clear()
    _transcript_identity = None
    if R is not None:
        R._first_reads.clear()
        R._first_reads_identity = None


def inherited_snapshot_fd():
    """Return the worker descriptor when configured; an empty value is unset."""
    return os.environ.get("NV_RS_SURVEY_SNAPSHOT_FD") or None


def load_transcript():
    global _transcript_identity
    data = R.TRANSCRIPT.read_bytes()
    identity = hashlib.sha256(data).hexdigest()
    if _transcript_identity != identity:
        transcript[:] = parse_transcript(data)
        _transcript_identity = identity
    return transcript


def validate_worker_payload(entry):
    """Validate every worker field consumed during comparison and report aggregation."""
    if "target_callbacks" in entry:
        callbacks = entry["target_callbacks"]
        if not isinstance(callbacks, list):
            return "target_callbacks is not a list"
        for index, callback in enumerate(callbacks):
            if not isinstance(callback, dict):
                return f"target_callbacks[{index}] is not an object"
            if callback.get("status") is not None and not isinstance(
                    callback.get("status"), str):
                return f"target_callbacks[{index}].status is not a string or null"
    if "statuses" in entry and (not isinstance(entry["statuses"], list)
                                or any(not isinstance(status, str)
                                       for status in entry["statuses"])):
        return "statuses is not a list of strings"
    if "register_accesses" in entry or entry.get("completed"):
        accesses = entry.get("register_accesses")
        if not isinstance(accesses, list):
            return "register_accesses is not a list"
        for index, access in enumerate(accesses):
            if (not isinstance(access, dict) or access.get("op") not in ("R", "W")
                    or not isinstance(access.get("offset"), str)
                    or not isinstance(access.get("value"), str)):
                return f"register_accesses[{index}] has invalid op/offset/value"
            try:
                int(access["offset"], 16)
                int(access["value"], 16)
            except ValueError:
                return f"register_accesses[{index}] has non-hex offset/value"
            for field in ("provenance", "detail"):
                if field in access and not isinstance(access[field], str):
                    return f"register_accesses[{index}].{field} is not a string"
    for field in ("reads", "writes"):
        if field in entry and (type(entry[field]) is not int or entry[field] < 0):
            return f"{field} is not a nonnegative integer"
    if "register_writes" in entry:
        writes = entry["register_writes"]
        if (not isinstance(writes, list) or any(
                not isinstance(item, list) or len(item) != 2
                or any(not isinstance(value, str) for value in item)
                for item in writes)):
            return "register_writes has invalid shape"
        try:
            for offset, value in writes:
                int(offset, 16)
                int(value, 16)
        except ValueError:
            return "register_writes has non-hex offset/value"
    if "read_provenance_counts" in entry:
        counts = entry["read_provenance_counts"]
        if (not isinstance(counts, dict) or any(
                not isinstance(key, str) or type(value) is not int or value < 0
                for key, value in counts.items())):
            return "read_provenance_counts has invalid shape"
    for field in ("worker_result_state", "context_state"):
        if field in entry and entry[field] is not None and not isinstance(entry[field], str):
            return f"{field} is not a string"
    if "stopped" in entry and not isinstance(entry["stopped"], str):
        return "stopped is not a string"
    if "stopped_in" in entry:
        stopped_in = entry["stopped_in"]
        if (not isinstance(stopped_in, dict) or not isinstance(stopped_in.get("slot"), str)
                or (stopped_in.get("body") is not None
                    and type(stopped_in.get("body")) is not int)):
            return "stopped_in is not an object with a string slot and optional integer body"
    if "incomplete" in entry and not isinstance(entry["incomplete"], bool):
        return "incomplete is not a boolean"
    return None


class Registers:
    """Answers reads from the transcript as the module text describes."""

    def __init__(self):
        self.lines = load_transcript()
        self.reads = {}
        for number, kind, offset, value in self.lines:
            if kind == "R":
                self.reads.setdefault(offset, []).append((number, value))
        self.window = None
        self.floor = 0
        self.used = {}

    def enter(self, window, floor):
        self.window, self.floor, self.used = window, floor, {}

    def read(self, offset):
        history = self.reads.get(offset)
        result = register_read_value(offset, history, self.floor,
                                     READ_FIXTURES_BY_OFFSET, BAR0_WIN[0], BAR2_VRAM,
                                     self.window, self.used)
        require(result is not None, f"register {offset:#x} has no transcript value")
        return result


def objects():
    """Label -> (address, size) of the GPU object and every engine object, with the size of
    the allocation each lies in."""
    gpu = world["gpu"]
    found = {"GPU": gpu}
    for child in SPINE["children"]:
        for instance in range(child["slots"]):
            pointer = E.q(gpu + child["gpu_offset"] + 8 * instance)
            if pointer:
                name = child["name"] or f"class{child['class_id']:x}"
                found[name if child["slots"] == 1 else f"{name}[{instance}]"] = pointer
    result = {}
    blocks = sorted(live["allocations"])
    for label, pointer in found.items():
        block = max((entry for entry in blocks if entry[0] <= pointer), default=None)
        require(block and pointer < block[0] + block[1], f"{label} is in no allocation")
        result[label] = (pointer, block[0] + block[1] - pointer)
    return result


def snapshot():
    return {label: E.read(pointer, size) for label, (pointer, size) in live["objects"].items()}


def difference(before, after):
    """Changed byte runs as (label, offset, old, new)."""
    runs = []
    for label, old in before.items():
        new = after[label]
        if old == new:
            continue
        offset, size = 0, len(old)
        while offset < size:
            if old[offset] == new[offset]:
                offset += 1
                continue
            end = offset
            while end < size and old[end] != new[end]:
                end += 1
            if not (label == IO_BOOKKEEPING[0]
                    and IO_BOOKKEEPING[1] <= offset < IO_BOOKKEEPING[2]):
                runs.append((label, offset, old[offset:end], new[offset:end]))
            offset = end
    return runs


def render(value):
    """A register argument: an object-relative name where it is a pointer the oracle knows."""
    if STACK <= value < STACK + 0x100000:
        return "stack"
    for label, (pointer, size) in live["objects"].items():
        if pointer <= value < pointer + size:
            return label if value == pointer else f"{label}+{value - pointer:x}"
    if BASES[".rodata"] <= value < BASES[".rodata"] + 0x8000000:
        return f"rodata+{value - BASES['.rodata']:x}"
    if BASES[".text"] <= value < BASES[".text"] + 0x8000000:
        return D.symbol(value)
    if 0x40000000 <= value < 0x4c000000:
        return "heap"
    return f"{value:x}"


def emit(text):
    live["lines"].append(text)


def body_delta():
    now = snapshot()
    for label, offset, old, new in difference(live["snapshot"], now):
        emit(f"mem {live['scope']} {label}+{offset:x} {old.hex()} {new.hex()}")
    live["snapshot"] = now


def function_entry(emu, address, size, unused):
    """Block hook over .text and the externals: finds the callees of a live body."""
    if live.get("active") is None or live["callee"] is not None:
        return
    name = E.entry_names.get(address) or live["external_names"].get(address)
    if name is None or name in live["transparent"] or name.startswith("__x86_indirect_thunk"):
        return
    arguments = [emu.reg_read(register) for register in ARGS]
    rsp = emu.reg_read(UC_X86_REG_RSP)
    return_address = E.q(rsp)
    body_delta()
    live["callee"] = name
    live["scope"] = "call"
    if name == "_nv049786rm":
        header = f"registry {E.text(arguments[1])}"
    else:
        header = f"call {name} " + " ".join(render(value) for value in arguments)
    position = len(live["lines"])
    emit(header)

    def after(value):
        result = value & 0xffffffff if value >> 32 in (0, 0xffffffff) else value
        live["lines"][position] = f"{header} = {render(result)}"
        spec = LEFT_BEHIND.get(name)
        if spec:
            for index, width in ((spec,) if isinstance(spec[0], int) else spec):
                data = E.read(arguments[index], width)
                emit(f"out {name} {int.from_bytes(data, 'little'):x}")
        body_delta()
        live["callee"] = None
        live["scope"] = "body"
        emu.reg_write(UC_X86_REG_RIP, return_address)
        return None

    E.wq(rsp, CONTINUE)
    E.continuations.append(after)


def register_read(a):
    offset = a[2] & 0xffffffff
    value, provenance, detail = live["registers"].read(offset)
    if live.get("active") is not None:
        if live.get("production_walk"):
            live["accesses"].append(("R", offset, value))
            if provenance.startswith("transcript:"):
                source = "t" + provenance.removeprefix("transcript:")
            elif provenance.startswith("transcript-fallback:"):
                prefix = "f" if detail == "first-in-transcript" else "p"
                source = prefix + provenance.removeprefix("transcript-fallback:")
            elif provenance == "fixture:bar2_vram_state":
                source = "vram"
            elif provenance.startswith("fixture:v100_tpc_0x"):
                source = "v100_tpc_" + provenance.removeprefix("fixture:v100_tpc_0x")
            elif provenance.startswith("fixture:gr_init_0x"):
                source = "gr_init_" + provenance.removeprefix("fixture:gr_init_0x")
            else:
                source = provenance.removeprefix("fixture:")
            emit(("in " if live["callee"] else "")
                 + f"r {offset:x} {value:x} {source}")
        else:
            live["accesses"].append(("R", offset, value, provenance, detail))
            emit(("in " if live["callee"] else "")
                 + f"r {offset:x} {value:x} {provenance} {detail}")
    return value


def register_write(a):
    offset, value = a[2] & 0xffffffff, a[3] & 0xffffffff
    if offset == 0x1700:
        BAR0_WIN[0] = (value & 0xffffff) << 16
    else:
        effect = bar2_write_effect(offset, BAR0_WIN[0])
        if effect is not None:
            fb, aliases = effect
            BAR2_VRAM[fb] = value
            for alias in aliases:
                E.wd(BAR2_VA + alias, value)
    if live.get("active") is not None:
        live["accesses"].append(("W", offset, value))
        emit(("in " if live["callee"] else "") + f"w {offset:x} {value:x}")
    return 0


def compare_with_transcript(key):
    """Compare the production callback's accesses with its master transcript window."""
    window = WINDOWS.get(key)
    if window is None:
        return "transcript - " + ("none" if not live["accesses"] else
                                  f"no-window {len(live['accesses'])}")
    physical = [(kind, offset, value) for number, kind, offset, value in load_transcript()
                if window[0] <= number <= window[1]]
    emulated = [(entry[0], entry[1], entry[2]) for entry in live["accesses"]]
    mine = [f"{kind}{offset:x}" for kind, offset, _value in emulated]
    theirs = [f"{kind}{offset:x}" for kind, offset, _value in physical]
    if mine == theirs:
        differing = [f"{offset:x}:{value:x}/{other:x}"
                     for (_kind, offset, value), (_k, _o, other)
                     in zip(emulated, physical, strict=True) if value != other]
        verdict = ("same-accesses-other-values " + " ".join(differing) if differing
                   else "equal")
    else:
        notes = []
        for tag, i1, i2, j1, j2 in difflib.SequenceMatcher(
                None, mine, theirs, autojunk=False).get_opcodes():
            if tag in ("delete", "replace"):
                notes += ["+" + entry for entry in mine[i1:i2]]
            if tag in ("insert", "replace"):
                notes += ["-" + entry for entry in theirs[j1:j2]]
        verdict = f"differs emulated={len(mine)} physical={len(theirs)} " + " ".join(notes)
    return f"transcript {window[0]}-{window[1]} {verdict}"


def live_hook(emu, address, size, unused):
    table, slot, target = live["stubs"][(address - LIVE_STUBS) // 16]
    engstate = emu.reg_read(UC_X86_REG_RSI)
    descriptor = world["engstates"][engstate]
    body = D.class_body(engstate, target)[0]
    number = D.number(D.symbol(body))
    key = (descriptor >> 8, slot)
    expected = live["selected"][key]
    require(expected in (None, number), f"{descriptor:x} {slot} dispatches to {number}")
    emit(f"live {descriptor:x} {slot} {D.number(D.symbol(target))} {number} "
         f"{int(world['locked'])}")
    # Survey workers select one target and context slots and keep their pass-floor-only
    # behavior. The no-argument production walk uses master's callback windows.
    window = WINDOWS.get(key) if live.get("production_walk") else None
    live["registers"].enter(window, PASS_START[live["pass"]])
    live["transparent"] = PLUMBING | set(TRANSPARENT.get(number, ())) | {D.symbol(body),
                                                                D.symbol(target)}
    live.update(active=key, active_body=number, callee=None, scope="body", accesses=[],
                snapshot=snapshot())
    world["events"].append(["callback", descriptor, slot, D.symbol(target), D.symbol(body),
                            int(world["locked"]), None])
    event = world["events"][-1]

    def after(value):
        require(live["callee"] is None, f"{live['callee']} did not return")
        body_delta()
        if live.get("production_walk"):
            emit(compare_with_transcript(key))
        emit(f"status {value & 0xffffffff:x}")
        event[6] = value & 0xffffffff
        live["last_callback"] = {"slot": slot, "body": number}
        live["active"] = None
        live["active_body"] = None
        return value

    E.nested(target, [emu.reg_read(register) for register in ARGS], after)


class EmulatorPrerequisiteError(RuntimeError):
    """The optional stock binary emulator cannot be initialized in this environment."""


def initialize_emulator():
    """Load the stock emulator only for commands that execute original instructions."""
    global D, R, E, world, ARGS, BASES, CONTINUE, EXT, STACK
    global UC_HOOK_BLOCK, UC_HOOK_CODE, UC_HOOK_MEM_WRITE
    global UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP
    if E is not None:
        return
    try:
        import check_gpu_engine_dispatch_binary as dispatch
        from rmapi_binary_emulator import ARGS as emulator_args
        from rmapi_binary_emulator import (BASES as emulator_bases,
                                           CONTINUE as emulator_continue,
                                           EXT as emulator_ext, STACK as emulator_stack)
        from unicorn import UC_HOOK_BLOCK as hook_block
        from unicorn import UC_HOOK_CODE as hook_code
        from unicorn import UC_HOOK_MEM_WRITE as hook_mem_write
        from unicorn.x86_const import (UC_X86_REG_RIP as reg_rip,
                                       UC_X86_REG_RSI as reg_rsi,
                                       UC_X86_REG_RSP as reg_rsp)
    except Exception as error:
        raise EmulatorPrerequisiteError(
            f"emulator prerequisites unavailable (pinned stock object, Unicorn, Capstone): {error}") from error
    D, R, E, world = dispatch, dispatch.R, dispatch.E, dispatch.world
    ARGS, BASES, CONTINUE, EXT, STACK = (emulator_args, emulator_bases, emulator_continue,
                                         emulator_ext, emulator_stack)
    UC_HOOK_BLOCK, UC_HOOK_CODE, UC_HOOK_MEM_WRITE = hook_block, hook_code, hook_mem_write
    UC_X86_REG_RIP, UC_X86_REG_RSI, UC_X86_REG_RSP = reg_rip, reg_rsi, reg_rsp
    try:
        E.cpu.mem_map(LIVE_STUBS, 0x100000)
        E.cpu.mem_map(R.BAR0 + 0x1000, BAR0_SIZE - 0x1000)
        E.cpu.mem_map(BAR2_VA, BAR2_SIZE)
        E.cpu.hook_add(UC_HOOK_MEM_WRITE, _bar2_mem_write,
                       begin=BAR2_VA, end=BAR2_VA + BAR2_SIZE - 1)
        E.cpu.hook_add(UC_HOOK_CODE, live_hook,
                       begin=LIVE_STUBS, end=LIVE_STUBS + 0xfffff)
        E.cpu.hook_add(UC_HOOK_BLOCK, function_entry, begin=BASES[".text"],
                       end=BASES[".text"] + 0x8000000)
        E.cpu.hook_add(UC_HOOK_BLOCK, function_entry, begin=EXT, end=EXT + 0x10000)
    except Exception as error:
        D = R = E = world = None
        raise EmulatorPrerequisiteError(
            f"emulator prerequisites unavailable (emulator setup failed): {error}") from error


def replace(name, handler):
    if name in R.HOOKS:
        E.cpu.hook_del(R.HOOKS.pop(name))
        E.handlers.pop(name, None)
    R.HOOKS[name] = E.install(name, handler)


def construct(selected):
    """A constructed GPU with recorders, and original code in the `selected` slots. Returns
    the `construct` lines."""
    allocations = []

    def allocate(a):
        size = a[1] & 0xffffffff
        status = R.allocate(a)
        allocations.append((E.q(a[0]), size))
        return status

    replace("os_alloc_mem", allocate)
    live.clear()
    live.update(allocations=allocations, stubs=[], lines=[], active=None, callee=None,
                selected=selected,
                external_names={address: name for name, address in E.externals.items()})
    lines = D.construct()
    replace("_nv049612rm", register_read)
    replace("_nv049615rm", register_write)
    for name, handler in R.STAGE_FIXTURES.items():
        replace(name, handler)
    E.wq(E.externals["os_page_size"], 0x1000)
    E.wq(E.externals["os_page_mask"], 0xfffffffffffff000)
    E.wq(E.externals["os_page_shift"], 12)
    pages_state = {"next": 1, "pages": {}}

    def alloc_pages(a):
        count, size, contiguous = a[1] & 0xffffffff, a[2], a[3] & 0xff
        table, private = E.stack_argument(2), E.stack_argument(3)
        index = pages_state["next"]
        pages_state["next"] += 1
        base = 0x100000000 + 0x10000000 * index
        for entry in range(1 if contiguous else count):
            E.wq(table + 8 * entry, base + entry * size)
        cookie = E.allocate(16)
        E.wq(cookie, index)
        E.wq(private, cookie)
        pages_state["pages"][cookie] = {"base": base, "bytes": count * size, "backing": None}
        return 0

    def free_pages(a):
        pages_state["pages"].pop(a[4], None)
        return 0

    def alloc_kernel_mapping(a):
        record = pages_state["pages"][a[1]]
        if record["backing"] is None:
            record["backing"] = E.allocate(record["bytes"])
        return record["backing"] + a[2] * 0x1000 + (a[3] & 0xffffffff)

    replace("nv_alloc_pages", alloc_pages)
    replace("nv_free_pages", free_pages)
    replace("nv_alloc_kernel_mapping", alloc_kernel_mapping)
    replace("nv_free_kernel_mapping", lambda a: 0)
    replace("nv_get_device_memory_config", lambda a: 0x56)
    replace("os_pat_supported", lambda a: 1)
    replace("os_flush_cpu_write_combine_buffer", lambda a: 0)
    BAR2_VRAM.clear()
    BAR0_WIN[0] = 0x7fff0 << 16
    mapped_other = {}

    def map_kernel_space(a):
        phys, size = a[0], a[1]
        if BAR0_PHYS <= phys < BAR0_PHYS + BAR0_SIZE:
            return R.BAR0 + (phys - BAR0_PHYS)
        if BAR2_PHYS <= phys < BAR2_PHYS + BAR2_SIZE:
            return BAR2_VA + (phys - BAR2_PHYS)
        if phys not in mapped_other:
            mapped_other[phys] = E.allocate(max(size, 0x1000))
        return mapped_other[phys]

    replace("os_map_kernel_space", map_kernel_space)
    mono_ns = [0]

    def monotonic_time_ns(a):
        mono_ns[0] += 1_000_000_000
        return mono_ns[0]

    replace("os_get_monotonic_time_ns", monotonic_time_ns)
    replace("os_get_monotonic_time_ns_hr", monotonic_time_ns)
    live["registers"] = Registers()
    live["registers"].enter(None, 0)
    live["objects"] = objects()
    gpu = world["gpu"]
    for table, slot, target in world["stubs"]:
        users = [descriptor for engstate, descriptor in world["engstates"].items()
                 if E.q(engstate) == table]
        if (users[0] >> 8, slot) in selected:
            E.wq(table + D.SLOT_OFFSET[slot], LIVE_STUBS + 16 * len(live["stubs"]))
            live["stubs"].append((table, slot, target))
    require(len(live["stubs"]) == len(selected), "a selected slot is not a non-default slot")
    for label, offset, width in FIELDS:
        pointer = live["objects"][label][0]
        lines.append(f"construct {label}+{offset:x} {E.read(pointer + offset, width).hex()}")
    for label, offset in OBJECT_POINTERS:
        pointer, size = live["objects"][label]
        value = E.q(pointer + offset)
        target = ("null" if value == 0 else
                  f"+{value - pointer:x}" if pointer <= value < pointer + size else "outside")
        lines.append(f"construct-pointer {label}+{offset:x} {target}")
    for label, child, offset, width in FOREIGN:
        pointer = E.q(gpu + child)
        lines.append(f"construct {label} " +
                     (E.read(pointer + offset, width).hex() if pointer else "absent"))
    lines.append("construct pointers " + " ".join(
        f"{offset:x}={int(E.q(gpu + offset) != 0)}" for offset in POINTERS))
    return lines


def case(name, selected):
    lines = [f"case {name}"] + construct(selected)
    live["production_walk"] = True
    R.state["diag"].clear()
    for entry, arguments in (("_nv031220rm", ()), ("_nv031215rm", ()), ("_nv031217rm", (0,))):
        live["pass"] = entry
        emit(f"pass {D.number(entry)}")
        status = D.run_pass(entry, *arguments)
        emit(f"pass-status {D.number(entry)} {status:x}")
        if status != 0:
            break
    lines += live["lines"]
    # The whole walk, as in the dispatch oracle: a live callback has its own status.
    for event in world["events"]:
        if event[0] == "observe":
            lines.append(f"observe {event[1]:x} {event[2]} {D.number(event[3])} {event[4]:x}")
        elif event[0] == "callback":
            _, descriptor, slot, wrapper, body, locked, status = event
            lines.append(f"callback {descriptor:x} {slot} {D.number(wrapper)} "
                         f"{D.number(body)} {locked} {status:x}")
    lines.append("diagnostics " + (" ".join(str(entry) for entry in R.state["diag"]) or "-"))
    lines.append("end")
    return lines


_SURVEY_ONE_CLEANUPS = []


def survey_one(class_id, slot, stage_alone=False):
    """Run a worker and release its transcript binding/snapshot in every exit path."""
    start = len(_SURVEY_ONE_CLEANUPS)
    try:
        return _survey_one_impl(class_id, slot, stage_alone)
    finally:
        while len(_SURVEY_ONE_CLEANUPS) > start:
            rm_module, original, snapshot, owned = _SURVEY_ONE_CLEANUPS.pop()
            if rm_module is not None:
                rm_module.TRANSCRIPT = original
                reset_transcript_caches()
            if owned and snapshot is not None:
                snapshot.close()


def _survey_one_impl(class_id, slot, stage_alone=False):
    """One target callback (every instance of the class) and, by default, its earlier
    same-class callbacks as original code. Prints the target callback's accesses and status.
    The constructed state still differs from a physical first open."""
    pass_stop = None
    constructed = False
    result = {"class_id": f"{class_id:x}", "slot": slot, "completed": False,
              "mode": "stage-alone" if stage_alone else "context",
              "transcript_sha256": None}
    snapshot = None
    snapshot_fd = None
    original_transcript = None
    try:
        initialize_emulator()
        original_transcript = R.TRANSCRIPT
        inherited_fd = inherited_snapshot_fd()
        if inherited_fd:
            snapshot_fd = int(inherited_fd)
            verify_sealed_fd(snapshot_fd)
            result["transcript_sha256"] = digest_fd(snapshot_fd)
            R.TRANSCRIPT = Path(f"/proc/self/fd/{snapshot_fd}")
        else:
            selected_path = resolve_survey_transcript(ROOT)
            snapshot, snapshot_fd, digest = transcript_snapshot(selected_path)
            result["transcript_sha256"] = digest
            R.TRANSCRIPT = Path(f"/proc/self/fd/{snapshot_fd}")
        _SURVEY_ONE_CLEANUPS.append((R, original_transcript, snapshot,
                                    inherited_fd is None))
        reset_transcript_caches()
        selected = {(class_id, slot): None}
        if not stage_alone:
            # _nv031220rm, _nv031215rm and _nv031217rm are the PreInit, Init and
            # Load passes respectively (dispatch oracle header). Callbacks from earlier
            # pass stages are included as context; this does not assert they are all
            # prerequisites. InitUnlocked shares the Init pass with InitLocked and is
            # therefore not promoted ahead of it.
            available = CHILDREN[class_id].get("stage_slots", {})
            target_pass = next(i for i, (_entry, slots) in enumerate(STAGE_PASSES)
                               if slot in slots)
            prerequisites = [prior for _entry, prior_slots in STAGE_PASSES[:target_pass]
                             for prior in prior_slots]
            # The Load pass explicitly sequences PreLoad, Load and PostLoad.
            if target_pass == 2:
                load_slots = STAGE_PASSES[target_pass][1]
                prerequisites.extend(load_slots[:load_slots.index(slot)])
            for prior in prerequisites:
                if prior in available:
                    selected[(class_id, prior)] = None
        construct(selected)
        constructed = True
        R.state["diag"].clear()
        pass_stop = None
        live["last_callback"] = None
        for entry, arguments in (("_nv031220rm", ()), ("_nv031215rm", ()),
                                 ("_nv031217rm", (0,))):
            live["pass"] = entry
            status = D.run_pass(entry, *arguments)
            if status != 0:
                pass_stop = f"earlier pass {D.number(entry)} returned {status:#x}"
                break
    except Exception as error:  # the reason is the result
        result["stopped"] = str(error).split(" after [")[0][:300]
        if live.get("active") is not None:
            result["stopped_in"] = {"slot": live["active"][1],
                                    "body": live.get("active_body")}
        if not constructed:
            result.update(incomplete=True, worker_result_state="harness_error",
                          context_state="not_returned", earlier_callbacks_context=None,
                          target_callbacks=[], target_attempted=False,
                          target_dispatched=False, target_statuses=[],
                          target_error=result["stopped"])
            print("SURVEY " + json.dumps(result))
            return 1
    all_lines = live.get("lines", [])
    blocks, block = [], []
    for line in all_lines:
        if line.startswith("live "):
            if block:
                blocks.append(block)
            block = [line]
        elif block:
            block.append(line)
    if block:
        blocks.append(block)
    selected_class_blocks = [item for item in blocks
                             if int(item[0].split(" ")[1], 16) >> 8 == class_id]
    target_blocks = [item for item in selected_class_blocks
                     if item[0].split(" ")[2] == slot]
    lines = [line for item in target_blocks for line in item]
    def callback_record(callback):
        header = callback[0].split(" ")
        callback_reads, callback_writes, callback_accesses = [], [], []
        provenance_counts = {"transcript": 0, "transcript-fallback": 0,
                             "fixture": 0, "other": 0}
        callback_status = None
        for line in callback[1:]:
            access = line.split(" ")
            if access[0] == "in":
                access = access[1:]
            if access[0] == "r":
                provenance = access[3]
                detail = access[4] if len(access) > 4 else "unspecified"
                category = provenance.split(":", 1)[0]
                if category not in provenance_counts:
                    category = "other"
                provenance_counts[category] = provenance_counts.get(category, 0) + 1
                callback_reads.append({"offset": access[1], "value": access[2],
                                       "provenance": provenance, "detail": detail})
                callback_accesses.append({"op": "R", "offset": access[1],
                                          "value": access[2], "provenance": provenance,
                                          "detail": detail})
            elif access[0] == "w":
                callback_writes.append([access[1], access[2]])
                callback_accesses.append({"op": "W", "offset": access[1],
                                          "value": access[2]})
            elif access[0] == "status":
                callback_status = access[1]
        return {"descriptor": header[1], "slot": header[2],
                "wrapper": int(header[3]), "body": int(header[4]),
                "locked": header[5], "status": callback_status,
                "reads": len(callback_reads), "writes": len(callback_writes),
                "register_reads": callback_reads, "register_writes": callback_writes,
                "register_accesses": callback_accesses,
                "read_provenance_counts": provenance_counts}

    def context_record(callback):
        header = callback[0].split(" ")
        status = next((line.split(" ", 1)[1] for line in callback[1:]
                       if line.startswith("status ")), None)
        return {"slot": header[2], "executed": True,
                "completed": status is not None, "status": status}

    target_records = [callback_record(item) for item in target_blocks]
    result = survey_stop_fields(result, target_records, pass_stop,
                                live.get("last_callback"), slot,
                                expected_instances=CHILDREN[class_id]["gv100_instances"])
    reads, writes, callees, ordered_writes, ordered_accesses, detailed_reads = [], [], [], [], [], []
    provenance_counts = {"transcript": 0, "transcript-fallback": 0,
                         "fixture": 0, "other": 0}
    for line in lines:
        fields = line.split(" ")
        if fields[0] == "in":
            fields = fields[1:]
        if fields[0] == "r":
            reads.append(int(fields[1], 16))
            provenance = fields[3]
            detail = fields[4] if len(fields) > 4 else "unspecified"
            category = provenance.split(":", 1)[0]
            if category not in provenance_counts:
                category = "other"
            provenance_counts[category] = provenance_counts.get(category, 0) + 1
            read_record = {"offset": fields[1], "value": fields[2],
                           "provenance": provenance, "detail": detail}
            detailed_reads.append(read_record)
            ordered_accesses.append({"op": "R", **read_record})
        elif fields[0] == "w":
            writes.append(int(fields[1], 16))
            ordered_writes.append([int(fields[1], 16), int(fields[2], 16)])
            ordered_accesses.append({"op": "W", "offset": fields[1], "value": fields[2]})
        elif fields[0] in ("call", "registry"):
            callees.append(fields[1] if fields[0] == "call" else "registry:" + fields[1])
    result.update(
        instances=sum(line.startswith("live ") for line in lines),
        statuses=sorted({line.split(" ")[1] for line in lines if line.startswith("status ")}),
        body=target_records[0]["body"] if target_records else None,
        reads=len(reads), writes=len(writes),
        registers_read=[f"{offset:x}" for offset in sorted(set(reads))][:400],
        registers_written=[f"{offset:x}" for offset in sorted(set(writes))][:400],
        register_reads=detailed_reads,
        read_provenance_counts=provenance_counts,
        register_accesses=ordered_accesses,
        register_writes=[[f"{offset:x}", f"{value:x}"] for offset, value in ordered_writes],
        callee_calls=len(callees), callees=sorted(set(callees))[:60],
        body_state_changes=sum(line.startswith("mem body ") for line in lines),
        objects_changed=sorted({line.split(" ")[2].split("+")[0] for line in lines
                                if line.startswith("mem ")}),
        diagnostics=list(R.state["diag"])[:20])
    result["target_callbacks"] = target_records
    if snapshot_fd is not None and digest_fd(snapshot_fd) != result["transcript_sha256"]:
        result["completed"] = False
        result["incomplete"] = True
        result["worker_result_state"] = "harness_error"
        result["stopped"] = "transcript snapshot changed during worker reads"
    result["earlier_callbacks_context"] = [context_record(item)
                                            for item in selected_class_blocks
                                            if item[0].split(" ")[2] != slot]
    print("SURVEY " + json.dumps(result))


def _survey_with_snapshot(snapshot_fd, snapshot_digest):
    """Every non-default stage callback of the constructed GV100 with earlier same-class
    callbacks as context, each in its own
    process (a stopped emulation does not leak into the next). Writes
    reports/gv100-engine-callback-survey.json."""
    import concurrent.futures
    import subprocess
    original_transcript = R.TRANSCRIPT
    R.TRANSCRIPT = Path(f"/proc/self/fd/{snapshot_fd}")
    reset_transcript_caches()
    D.construct()
    wanted = []
    for table, slot, _target in world["stubs"]:
        if slot in D.RECORDED:
            descriptor = next(value for engstate, value in world["engstates"].items()
                              if E.q(engstate) == table)
            class_id = descriptor >> 8
            wanted.append((class_id, slot))

    def run(item):
        class_id, slot = item
        expected_from_spine = CHILDREN[class_id]["gv100_instances"]
        try:
            done = subprocess.run([sys.executable, __file__, "SURVEY-ONE", f"{class_id:x}", slot],
                                  check=False, capture_output=True, text=True,
                                  timeout=WORKER_TIMEOUT_SECONDS,
                                  pass_fds=(snapshot_fd,))
        except subprocess.TimeoutExpired:
            return incomplete_worker_result(
                class_id, slot, "timeout",
                f"no end within {WORKER_TIMEOUT_SECONDS} s; worker record not returned")
        records = [line[7:] for line in done.stdout.splitlines()
                   if line.startswith("SURVEY ")]
        if done.returncode != 0 or len(records) != 1:
            return incomplete_worker_result(
                class_id, slot, "harness_error",
                f"worker exit {done.returncode}; expected one SURVEY record, got {len(records)}")
        try:
            entry = json.loads(records[0])
        except (TypeError, ValueError) as error:
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            f"invalid SURVEY JSON: {error}")
        if (not isinstance(entry, dict) or entry.get("class_id") != f"{class_id:x}"
                or entry.get("slot") != slot or not isinstance(entry.get("completed"), bool)):
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "SURVEY record has invalid callback identity/schema")
        payload_error = validate_worker_payload(entry)
        if payload_error:
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "SURVEY record has invalid worker payload: " +
                                            payload_error)
        dispatched = entry.get("instances_dispatched")
        expected = entry.get("instances_expected")
        callbacks = entry.get("target_callbacks")
        statuses = entry.get("statuses")
        if (type(dispatched) is not int or type(expected) is not int
                or expected < 1 or dispatched < 0 or dispatched > expected
                or expected != expected_from_spine
                or not isinstance(callbacks, list) or len(callbacks) != dispatched
                or not isinstance(statuses, list)
                or any(not isinstance(status, str) for status in statuses)
                or any(not isinstance(callback, dict) for callback in callbacks)):
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "SURVEY record has invalid callback counts/statuses")
        returned_statuses = [callback.get("status") for callback in callbacks]
        if entry["completed"] and (dispatched != expected
                                   or any(not isinstance(status, str)
                                          for status in returned_statuses)
                                   or statuses != sorted(set(returned_statuses))):
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "completed SURVEY record lacks every instance status")
        worker_digest = entry.get("transcript_sha256")
        if worker_digest is None:
            entry.update(completed=False, incomplete=True,
                         worker_result_state="missing_identity", context_state="unknown",
                         transcript_identity_verified=False)
            entry.setdefault("stopped", "worker transcript identity was not returned")
            return entry
        if not isinstance(worker_digest, str):
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "worker transcript identity has invalid type")
        if worker_digest != snapshot_digest:
            return incomplete_worker_result(class_id, slot, "harness_error",
                                            "worker transcript identity differs from snapshot")
        if entry.get("incomplete") is True or entry.get("worker_result_state") not in (None, "returned"):
            entry.update(completed=False, incomplete=True,
                         worker_result_state=entry.get("worker_result_state") or "harness_error",
                         context_state=entry.get("context_state") or "not_returned",
                         transcript_identity_verified=False)
            entry.setdefault("stopped", "worker marked its result incomplete")
            return entry
        return entry

    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(run, wanted))
    verified_worker_transcripts = 0
    for entry in results:
        worker_digest = entry.pop("transcript_sha256", None)
        if worker_digest is not None and isinstance(worker_digest, str):
            require(worker_digest == snapshot_digest,
                    f"worker transcript {worker_digest} differs from snapshot {snapshot_digest}")
            verified_worker_transcripts += 1
            entry["transcript_identity_verified"] = True
            if not entry.get("incomplete"):
                entry["incomplete"] = False
                entry["worker_result_state"] = "returned"
                entry["context_state"] = "returned"
        elif entry.get("worker_result_state") is None:
            entry["transcript_identity_verified"] = False
            entry["incomplete"] = True
            entry["worker_result_state"] = "missing_identity"
            entry["context_state"] = "unknown"
    names = {child["class_id"]: child["name"] for child in SPINE["children"]}
    for entry in results:
        entry["class"] = names.get(int(entry["class_id"], 16))
        reads = entry.get("read_provenance_counts", {})
        entry["completed_with_fixtures"] = bool(
            entry["completed"] and reads.get("fixture", 0) > 0)
    provenance_totals = {kind: sum(entry.get("read_provenance_counts", {}).get(kind, 0)
                                   for entry in results if entry["completed"])
                         for kind in ("transcript", "transcript-fallback", "fixture", "other")}
    completion_totals = {
        "callbacks": len(results),
        "completed": sum(entry["completed"] for entry in results),
        "completed_ok": sum(entry["completed"] and entry.get("statuses") == ["0"]
                            for entry in results),
        "completed_with_fixtures": sum(entry["completed_with_fixtures"] for entry in results),
    }
    report = {
        "evidence_category": "instruction emulation of the original object; planning evidence",
        "tool": "tools/check_gpu_engine_live_binary.py SURVEY",
        "method": "per (class, slot): callbacks of that class from earlier stock passes "
                  "run as context in dispatcher order, plus preceding slots in the Load pass "
                  "(PreLoad before Load before PostLoad); this context is not an assertion "
                  "that each callback is a prerequisite. Unlocked/locked callbacks in the same "
                  "PreInit or Init pass are not promoted ahead of the target. Then the original passes "
                  "_nv031220rm, _nv031215rm, "
                  "_nv031217rm over the GPU the original constructs, with that one callback "
                  "and its earlier same-class context callbacks executed as original code and "
                  "every remaining non-default callback a recorder returning 0. Register-read "
                  "selection rules: " + READ_POLICY_TEXT + ". Write effects: " +
                  WRITE_POLICY_TEXT + ".",
        "limits": "the state each callback sees is the constructed one, not a first open's; "
                  "a completed callback with no register access is not thereby a constant; "
                  "on returned records, `stopped` names the harness condition that ended "
                  "emulation; on timeout/harness-error records it names only the worker "
                  "outcome, and internal callback progress is unknown.",
        "last_callback_policy": "last_callback is the last callback that returned before a target was not dispatched; it is context, not an established cause.",
        "incomplete_worker_policy": "A timeout or harness failure has no returned context or verified worker transcript identity. It is incomplete.",
        "read_provenance_policy": READ_POLICY_TEXT,
        "selected_transcript_sha256": snapshot_digest,
        "worker_transcript_sha256": snapshot_digest,
        "workers_transcript_identity_verified": verified_worker_transcripts,
        "register_read_fixture_sources": READ_FIXTURE_SOURCES,
        "read_provenance_totals_completed": provenance_totals,
        "completion_totals": completion_totals,
        "worker_result_totals": {"requested": len(results),
            "returned_identity_verified": verified_worker_transcripts,
            "timed_out": sum(entry.get("worker_result_state") == "timeout" for entry in results),
            "harness_error": sum(entry.get("worker_result_state") == "harness_error" for entry in results),
            "missing_identity": sum(entry.get("worker_result_state") == "missing_identity"
                                     for entry in results),
            "incomplete": sum(bool(entry.get("incomplete")) for entry in results),
            "completed": completion_totals["completed"],
            "timeout_seconds_per_job": WORKER_TIMEOUT_SECONDS,
            "timeout_cause": "unknown; no partial worker diagnostics are returned"},
        "stage_order_evidence": "tools/check_gpu_engine_dispatch_binary.py identifies "
                  "_nv031220rm as PreInit, _nv031215rm as Init and _nv031217rm as Load; "
                  "the dispatcher events put those passes in that order, and the Load pass "
                  "runs PreLoad, Load, then PostLoad. The spine stage_slots maps available "
                  "class callbacks. InitUnlocked and InitLocked share one pass, so the "
                  "survey does not infer a prerequisite edge between them.",
        "callbacks": results,
    }
    incomplete_jobs = [{"class": entry["class"], "slot": entry["slot"],
                        "state": entry.get("worker_result_state"),
                        "stopped": entry.get("stopped")}
                       for entry in results if entry.get("incomplete")]
    summary = {"report": "reports/gv100-engine-callback-survey.json",
               "report_status": "current" if "--check" in sys.argv else "written",
               "run_completeness": "incomplete" if incomplete_jobs else "complete",
               "incomplete_jobs": incomplete_jobs,
               "completion_totals": completion_totals,
               "worker_result_totals": report["worker_result_totals"]}
    try:
        write_or_check_json(
            ROOT / "reports/gv100-engine-callback-survey.json",
            report,
            check="--check" in sys.argv,
            indent=1,
        )
    except SystemExit as error:
        summary["report_status"] = "not_current"
        summary["report_error"] = str(error)
        print(json.dumps(summary))
        raise
    finally:
        R.TRANSCRIPT = original_transcript
    print(json.dumps(summary))
    return (1 if any(entry.get("incomplete") for entry in results)
            and "--allow-incomplete" not in sys.argv else 0)


def survey():
    """Run workers from one sealed transcript snapshot and always restore process state."""
    initialize_emulator()
    original_transcript = R.TRANSCRIPT
    previous_fd = os.environ.get("NV_RS_SURVEY_SNAPSHOT_FD")
    snapshot = None
    snapshot_fd = None
    try:
        selected_path = resolve_survey_transcript(ROOT)
        try:
            snapshot, snapshot_fd, digest = transcript_snapshot(selected_path)
        except (OSError, RuntimeError) as error:
            raise EmulatorPrerequisiteError(str(error)) from error
        R.TRANSCRIPT = Path(f"/proc/self/fd/{snapshot_fd}")
        os.environ["NV_RS_SURVEY_SNAPSHOT_FD"] = str(snapshot_fd)
        reset_transcript_caches()
        return _survey_with_snapshot(snapshot_fd, digest)
    finally:
        R.TRANSCRIPT = original_transcript
        reset_transcript_caches()
        if previous_fd is None:
            os.environ.pop("NV_RS_SURVEY_SNAPSHOT_FD", None)
        else:
            os.environ["NV_RS_SURVEY_SNAPSHOT_FD"] = previous_fd
        if snapshot is not None:
            snapshot.close()


def main():
    if "SURVEY-ONE" in sys.argv:
        position = sys.argv.index("SURVEY-ONE")
        return survey_one(int(sys.argv[position + 1], 16), sys.argv[position + 2],
                          "--stage-alone" in sys.argv)
    if "SURVEY" in sys.argv:
        try:
            return survey()
        except EmulatorPrerequisiteError as error:
            if "--check" in sys.argv:
                print(f"SKIP (survey report not checked): {error}")
                return 2
            raise
    try:
        initialize_emulator()
    except EmulatorPrerequisiteError as error:
        if "--check" in sys.argv:
            print(f"SKIP (live oracle not checked): {error}")
            return 2
        raise
    lines = case("first-open-live", dict(LIVE))
    if "PRINT" in sys.argv:
        print("\n".join(lines))
    text = "\n".join(lines) + "\n"
    write_or_check_text(OUT / "original-engine-live.txt", text, check="--check" in sys.argv)
    print(json.dumps({"oracle": "target/gpu-stage/original-engine-live.txt",
                      "sha256": hashlib.sha256(text.encode()).hexdigest(),
                      "live_callbacks": sum(line.startswith("live ") for line in lines),
                      "lines": len(lines)}))


if __name__ == "__main__":
    sys.exit(main())
