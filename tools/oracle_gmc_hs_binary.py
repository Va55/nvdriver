#!/usr/bin/env python3
"""Record NVIDIA's `EXEC_HS_BINARY` handler (`kgspLoadAndExecuteHsBinary_GA102`) for `gsp_gmc.rs`.

`kgspLoadAndExecuteHsBinary_GA102`, `s_dmaTransfer_GA102`, `s_dmaPoll_GA102`, `s_dmaPollCondFunc` and
`_kgspSetupPkcParams` are cut out of `src/kernel/gpu/gsp/arch/ampere/kernel_gsp_falcon_ga102.c`, and
`kflcnDisableCtxReq_TU102` out of `src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c` (the AD10x HAL), of
NVIDIA's open kernel modules at a GMCAPI release tag, and compiled with the tree's flags and register headers (the
harness is `oracle_gmc_falcon.py`'s, plus `kflcnRiscvRegWrite_TU102`: `riscvRegisterBase + offset`); the GSP falcon is
configured as `kgspConfigureFalcon_GA102` does. `gpuTimeoutCondWait` checks its condition up to three times.

Scenarios: IMEM/DMEM sizes that are and are not block multiples, a DMEM VA and `FLCN_DMEM_VA_INVALID`, addresses
above 4 GiB and over the 41-bit `DMATRFBASE1` range, ucode IDs over 8 bits, each composite step failing, and DMA
queues that are full for a while or for good. Output: `src/nvidia/src/profile/v<release>/vectors/hs_binary.rs`,
replayed by `gsp_gmc_tests.rs` against `exec_hs_binary`.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_hs_binary.py [--check]
"""
import re
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import oracle_gmc_falcon as falcon  # noqa: E402
from oracle_gmc_static_info import function  # noqa: E402

INVALID = 0xFFFFFFFF

# (name, params, failing step ("" = none), DMATRFCMD read pattern ("idle" | "busy2" | "stuck"))
# params: imemPA64, dmemPA64, imemVA, imemPA, imemSize, dmemVA, dmemPA, dmemSize, sigAddr, engMask, ucodeId
BASE = (0x1_2345_6700, 0x1_2345_9a00, 0x100, 0x0, 0x400, 0x0, 0x0, 0x200, 0x10, 0x4, 0x9)
CASES = [
    ("typical", BASE, "", "idle"),
    ("dmem_va_invalid", BASE[:5] + (INVALID,) + BASE[6:], "", "idle"),
    ("dmem_va_set", BASE[:5] + (0x800,) + BASE[6:], "", "idle"),
    ("partial_blocks", BASE[:4] + (0x301, 0x40, 0x80, 0x1ff) + BASE[8:], "", "idle"),
    ("high_addresses", (0x1ff_ffff_ff00, 0xffff_ffff_ffff_ff00, 0xfffe00, 0x123456, 0x200, 0xffffff00, 0x1000000,
                        0x300, 0xffffffff, 0xffffffff, 0x1ff), "", "idle"),
    ("zero_sizes", BASE[:4] + (0,) + BASE[5:7] + (0,) + BASE[8:], "", "idle"),
    ("queue_busy", BASE, "", "busy2"),
    ("queue_stuck", BASE, "", "stuck"),
    ("suspend_fails", BASE, "SUSPEND", "idle"),
    ("reset_fails", BASE, "RESET", "idle"),
    ("halt_fails", BASE, "HALT", "idle"),
    ("resume_fails", BASE, "RESUME", "idle"),
]


HEADERS = '''#include "rmgspseq.h"
#include "published/ampere/ga102/dev_falcon_v4.h"
#include "published/ampere/ga102/dev_falcon_second_pri.h"
#include "published/ampere/ga102/dev_fbif_v4.h"'''

STATE = """static const char *dmaMode = "idle";
static int dmaReads;"""

RD_FILTER = """    if (a == 0x110118) {               /* DMATRFCMD: FULL bit 0, IDLE bit 1 */
        dmaReads++;
        if (!strcmp(dmaMode, "idle")) v = 2;
        else if (!strcmp(dmaMode, "busy2")) v = (dmaReads % 3 == 0) ? 2 : 1;
        else v = 1;
    }"""

MACROS = r"""#undef NV_CHECK_OK_OR_RETURN
#define NV_CHECK_OK_OR_RETURN(l, e) do { NV_STATUS s_ = (e); if (s_ != NV_OK) return s_; } while (0)
#undef kflcnRiscvRegWrite_HAL
#define kflcnRiscvRegWrite_HAL(g, f, o, v) wr((f)->riscvRegisterBase + (o), (v))
#undef gpuTimeoutCondWait
#define gpuTimeoutCondWait(g, fn, data, t) condWait(g, fn, data)
static NV_STATUS condWait(OBJGPU *g, GpuWaitConditionFunc *fn, void *data)
{
    int i;
    for (i = 0; i < 3; i++)
        if (fn(g, data)) return NV_OK;
    return NV_ERR_TIMEOUT;
}"""

MAIN = """    GspLoadExecHsBinaryParams p;
    NV_STATUS s;
    flcn.registerBase = 0x110000;
    flcn.riscvRegisterBase = 0x111000;
    flcn.fbifBase = 0x110600;
"""


def c_case(name, params, fail, mode):
    names = ["imemPhysAddr", "dmemPhysAddr", "ucodeImemVA", "ucodeImemPA", "ucodeImemSize", "ucodeDmemVA",
             "ucodeDmemPA", "ucodeDmemSize", "hsSigDmemAddr", "engineIdMask", "ucodeId"]
    sets = " ".join(f"p.{n} = {v:#x}ull;" for n, v in zip(names, params, strict=True))
    return (f'    memset(regFile, 0, sizeof(regFile)); regFile[0x600 / 4] = 0xffffffffu; regFile[0x624 / 4] = 0x5a5a5a5a; '
            f'memset(&p, 0, sizeof(p)); {sets} failStep = "{fail}"; dmaMode = "{mode}"; dmaReads = 0; '
            f'printf("case {name}\\n"); s = kgspLoadAndExecuteHsBinary_GA102(NULL, NULL, &p); '
            'printf("-> %u\\n", (unsigned)s);')


def record(root: Path) -> str:
    rm = root / "src/nvidia"
    src = (rm / "src/kernel/gpu/gsp/arch/ampere/kernel_gsp_falcon_ga102.c").read_text()
    flcn = (rm / "src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c").read_text()
    m = re.search(r"^typedef struct \{\s*KernelFalcon \*pKernelFlcn;[\s\S]*?\} DmaPollCondData;", src, re.MULTILINE)
    funcs = [function(flcn, "kflcnDisableCtxReq_TU102"), m.group(0)]
    funcs += [function(src, n) for n in ("s_dmaPollCondFunc", "s_dmaPoll_GA102", "s_dmaTransfer_GA102",
                                        "_kgspSetupPkcParams", "kgspLoadAndExecuteHsBinary_GA102")]
    text = falcon.harness(root, {"HEADERS": HEADERS, "STATE": STATE, "RD_FILTER": RD_FILTER, "MACROS": MACROS,
                                 "FUNCS": "\n\n".join(funcs), "MAIN": MAIN + "\n".join(c_case(*c) for c in CASES)})
    return falcon.run(root, text, "hs_ref")


def render(trace: str, version: str) -> str:
    lines = [
        falcon.header("oracle_gmc_hs_binary.py", version, "kernel_gsp_falcon_ga102.c, kernel_falcon_tu102.c"),
        "/// (name, [imemPhysAddr, dmemPhysAddr, ucodeImemVA, ucodeImemPA, ucodeImemSize, ucodeDmemVA, ucodeDmemPA,",
        "/// ucodeDmemSize, hsSigDmemAddr, engineIdMask, ucodeId], failing step, DMATRFCMD pattern)",
        "#[rustfmt::skip]",
        "pub(super) const CASES: &[(&str, [u64; 11], &str, &str)] = &[",
        *[f'    ("{n}", [{", ".join(hex(v) for v in p)}], "{f}", "{m}"),' for n, p, f, m in CASES],
        "];",
        *falcon.trace_lines(trace),
    ]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    raise SystemExit(falcon.main(__doc__, "hs_binary", "hs binary", record, render))
